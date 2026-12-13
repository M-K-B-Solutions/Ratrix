#![forbid(unsafe_code)]

//! Windows WASAPI microphone capture for voice-note recording (`wasapi` 0.27).
//!
//! Runs COM MTA initialization and event-driven capture on a dedicated OS thread
//! (`ratrix-wasapi-voice-note`), stopping and joining deterministically on stop/cancel/drop.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use wasapi::{initialize_mta, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use crate::{
    audio::{
        convert_interleaved_channels, pcm_le_f32_bytes_to_vec, AudioChannels, LinearResampler,
    },
    voice_note::{
        VoiceNoteCaptureBuffer, VoiceNoteCaptureStopper, VoiceNoteError, VOICE_NOTE_SAMPLE_RATE_HZ,
    },
};

const WASAPI_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

struct WasapiVoiceNoteStopper {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl VoiceNoteCaptureStopper for WasapiVoiceNoteStopper {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn join(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn start_wasapi_voice_note_capture(
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
) -> Result<Box<dyn VoiceNoteCaptureStopper>, VoiceNoteError> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_thread = Arc::clone(&stop_flag);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let join_handle = thread::Builder::new()
        .name("ratrix-wasapi-voice-note".to_owned())
        .spawn(move || {
            run_wasapi_voice_note_loop(shared, stop_flag_thread, ready_tx);
        })
        .map_err(|err| {
            VoiceNoteError::CaptureFailed(format!("failed to spawn WASAPI capture thread: {err}"))
        })?;

    match ready_rx.recv_timeout(WASAPI_STARTUP_TIMEOUT) {
        Ok(Ok(())) => Ok(Box::new(WasapiVoiceNoteStopper {
            stop_flag,
            join_handle: Some(join_handle),
        })),
        Ok(Err(reason)) => {
            stop_flag.store(true, Ordering::Release);
            let _ = join_handle.join();
            Err(VoiceNoteError::CaptureFailed(reason))
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            let _ = join_handle.join();
            Err(VoiceNoteError::CaptureFailed(
                "WASAPI microphone capture timed out during startup".to_owned(),
            ))
        }
    }
}

fn run_wasapi_voice_note_loop(
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(err) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("WASAPI COM MTA init failed: {err}")));
        return;
    }

    let enumerator = match DeviceEnumerator::new() {
        Ok(e) => e,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI DeviceEnumerator failed: {err}")));
            return;
        }
    };
    let device = match enumerator.get_default_device(Direction::Capture) {
        Ok(d) => d,
        Err(err) => {
            let _ = ready_tx.send(Err(format!(
                "WASAPI default microphone endpoint unavailable: {err}"
            )));
            return;
        }
    };
    let mut audio_client = match device.get_iaudioclient() {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI get_iaudioclient failed: {err}")));
            return;
        }
    };
    let mix_format = match audio_client.get_mixformat() {
        Ok(f) => f,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI get_mixformat failed: {err}")));
            return;
        }
    };
    let src_rate = mix_format.get_samplespersec();
    let src_channels = mix_format.get_nchannels() as usize;
    let desired = WaveFormat::new(
        32,
        32,
        &SampleType::Float,
        src_rate as usize,
        src_channels,
        None,
    );
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 200_000,
    };
    if let Err(err) = audio_client.initialize_client(&desired, Direction::Capture, mode, None) {
        let _ = ready_tx.send(Err(format!("WASAPI initialize_client failed: {err}")));
        return;
    }

    let event_handle = match audio_client.set_get_eventhandle() {
        Ok(h) => h,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI event handle failed: {err}")));
            return;
        }
    };
    let capture_client = match audio_client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI get_audiocaptureclient failed: {err}")));
            return;
        }
    };
    if let Err(err) = audio_client.start_stream() {
        let _ = ready_tx.send(Err(format!("WASAPI start_stream failed: {err}")));
        return;
    }

    let mut resampler = if src_rate != VOICE_NOTE_SAMPLE_RATE_HZ {
        LinearResampler::new(AudioChannels::Mono, src_rate, VOICE_NOTE_SAMPLE_RATE_HZ).ok()
    } else {
        None
    };

    let _ = ready_tx.send(Ok(()));

    let mut deque: VecDeque<u8> = VecDeque::with_capacity(16_384);
    while !stop_flag.load(Ordering::Acquire) {
        let _ = event_handle.wait_for_event(50);
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        deque.clear();
        if capture_client
            .read_from_device_to_deque(&mut deque)
            .is_err()
        {
            continue;
        }
        if deque.is_empty() {
            continue;
        }

        let bytes = deque.make_contiguous();
        let Ok(samples) = pcm_le_f32_bytes_to_vec(bytes) else {
            continue;
        };
        let Ok(mono) = convert_interleaved_channels(&samples, src_channels, AudioChannels::Mono)
        else {
            continue;
        };
        let mono_16k = if src_rate == VOICE_NOTE_SAMPLE_RATE_HZ {
            mono
        } else if let Some(ref mut rs) = resampler {
            match rs.process(&mono) {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            continue;
        };
        if mono_16k.is_empty() {
            continue;
        }
        let reached_cap = {
            let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            guard.push_mono_16k_f32(&mono_16k)
        };
        if reached_cap {
            break;
        }
    }

    let _ = audio_client.stop_stream();
}
