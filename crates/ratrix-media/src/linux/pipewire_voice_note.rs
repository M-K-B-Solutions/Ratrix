#![forbid(unsafe_code)]

//! Linux PipeWire microphone capture for voice-note recording (`pipewire` 0.10).
//!
//! Creates a dedicated `StreamBox` (`node.name = "ratrix-voice-note-mic"`) on its own
//! OS thread (`ratrix-pw-voice-note`) and tears down stream, listener, context, and
//! mainloop deterministically on stop, cancel, or drop — leaving 0 lingering PipeWire nodes.

use std::{
    cell::RefCell,
    io::Cursor,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use pipewire as pw;
use pw::{
    context::ContextRc,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        param::{
            audio::{AudioFormat, AudioInfoRaw},
            format::{MediaSubtype, MediaType},
            format_utils, ParamType,
        },
        pod::{serialize::PodSerializer, Pod, Value as SpaValue},
        utils::SpaTypes,
    },
    stream::{StreamBox, StreamFlags, StreamState},
};

use crate::{
    audio::{convert_interleaved_channels, AudioChannels, LinearResampler},
    linux::pipewire_capture::{decode_pipewire_audio_bytes, ensure_pipewire_init},
    voice_note::{
        VoiceNoteCaptureBuffer, VoiceNoteCaptureStopper, VoiceNoteError,
        VOICE_NOTE_PIPEWIRE_NODE_NAME, VOICE_NOTE_SAMPLE_RATE_HZ,
    },
};

const PW_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

enum PwVoiceControl {
    Stop,
}

fn send_stop_once(
    ctrl_tx: &pw::channel::Sender<PwVoiceControl>,
    stop_flag: &AtomicBool,
    stop_sent: &AtomicBool,
) {
    stop_flag.store(true, Ordering::Release);
    if !stop_sent.swap(true, Ordering::AcqRel) {
        let _ = ctrl_tx.send(PwVoiceControl::Stop);
    }
}

struct PipeWireVoiceNoteStopper {
    ctrl_tx: Arc<pw::channel::Sender<PwVoiceControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl VoiceNoteCaptureStopper for PipeWireVoiceNoteStopper {
    fn signal_stop(&self) {
        send_stop_once(&self.ctrl_tx, &self.stop_flag, &self.stop_sent);
    }

    fn join(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn start_pipewire_voice_note_capture(
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
) -> Result<Box<dyn VoiceNoteCaptureStopper>, VoiceNoteError> {
    let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwVoiceControl>();
    let ctrl_tx = Arc::new(ctrl_tx);
    let ctrl_tx_loop = Arc::clone(&ctrl_tx);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_loop = Arc::clone(&stop_flag);
    let stop_sent = Arc::new(AtomicBool::new(false));
    let stop_sent_loop = Arc::clone(&stop_sent);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let join_handle = thread::Builder::new()
        .name("ratrix-pw-voice-note".to_owned())
        .spawn(move || {
            run_voice_note_loop(
                shared,
                ctrl_rx,
                ctrl_tx_loop,
                stop_flag_loop,
                stop_sent_loop,
                ready_tx,
            );
        })
        .map_err(|err| {
            VoiceNoteError::CaptureFailed(format!("failed to spawn PipeWire thread: {err}"))
        })?;

    match ready_rx.recv_timeout(PW_STARTUP_TIMEOUT) {
        Ok(Ok(())) => Ok(Box::new(PipeWireVoiceNoteStopper {
            ctrl_tx,
            stop_flag,
            stop_sent,
            join_handle: Some(join_handle),
        })),
        Ok(Err(reason)) => {
            send_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = join_handle.join();
            Err(VoiceNoteError::CaptureFailed(reason))
        }
        Err(_) => {
            send_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = join_handle.join();
            Err(VoiceNoteError::CaptureFailed(
                "PipeWire microphone capture timed out during startup".to_owned(),
            ))
        }
    }
}

struct VoiceStreamState {
    info: AudioInfoRaw,
    negotiated: bool,
    resampler: Option<LinearResampler>,
    last_rate: u32,
}

fn run_voice_note_loop(
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
    ctrl_rx: pw::channel::Receiver<PwVoiceControl>,
    ctrl_tx: Arc<pw::channel::Sender<PwVoiceControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    ensure_pipewire_init();

    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoop failed: {err}")));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire Context failed: {err}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire connect failed: {err}")));
            return;
        }
    };

    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |msg| match msg {
            PwVoiceControl::Stop => mainloop.quit(),
        }
    });

    let stream = match StreamBox::new(
        &core,
        VOICE_NOTE_PIPEWIRE_NODE_NAME,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::NODE_NAME => VOICE_NOTE_PIPEWIRE_NODE_NAME,
        },
    ) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire StreamBox failed: {err}")));
            return;
        }
    };

    let state = Rc::new(RefCell::new(VoiceStreamState {
        info: AudioInfoRaw::new(),
        negotiated: false,
        resampler: None,
        last_rate: 0,
    }));
    let mainloop_err = mainloop.clone();
    let ctrl_tx_proc = Arc::clone(&ctrl_tx);
    let stop_flag_proc = Arc::clone(&stop_flag);
    let stop_sent_proc = Arc::clone(&stop_sent);

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            if let StreamState::Error(ref err) = new {
                tracing::warn!(%err, "PipeWire voice-note stream entered Error state");
                mainloop_err.quit();
            } else if matches!(old, StreamState::Streaming | StreamState::Paused)
                && matches!(new, StreamState::Unconnected)
            {
                mainloop_err.quit();
            }
        })
        .param_changed(move |_, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Audio || media_subtype != MediaSubtype::Raw {
                return;
            }
            let mut state = user_data.borrow_mut();
            if let Err(err) = state.info.parse(param) {
                tracing::warn!(
                    ?err,
                    "Failed to parse negotiated PipeWire voice-note AudioInfoRaw"
                );
                return;
            }
            let rate = state.info.rate().max(1);
            if rate != VOICE_NOTE_SAMPLE_RATE_HZ && rate != state.last_rate {
                state.resampler =
                    LinearResampler::new(AudioChannels::Mono, rate, VOICE_NOTE_SAMPLE_RATE_HZ).ok();
                state.last_rate = rate;
            } else if rate == VOICE_NOTE_SAMPLE_RATE_HZ {
                state.resampler = None;
                state.last_rate = rate;
            }
            state.negotiated = true;
        })
        .process(move |stream, user_data| {
            if stop_flag_proc.load(Ordering::Acquire) {
                send_stop_once(&ctrl_tx_proc, &stop_flag_proc, &stop_sent_proc);
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let mut state = user_data.borrow_mut();
            if !state.negotiated {
                return;
            }
            let src_channels = state.info.channels() as usize;
            let src_rate = state.info.rate();
            if src_channels == 0 || src_rate == 0 {
                return;
            }
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            if size == 0 {
                return;
            }
            let Some(raw) = data.data() else {
                return;
            };
            let Some(end) = offset.checked_add(size) else {
                return;
            };
            let Some(bytes) = raw.get(offset..end) else {
                return;
            };
            let Ok(samples) = decode_pipewire_audio_bytes(state.info.format(), bytes) else {
                return;
            };
            let Ok(mono) =
                convert_interleaved_channels(&samples, src_channels, AudioChannels::Mono)
            else {
                return;
            };
            let mono_16k = if src_rate == VOICE_NOTE_SAMPLE_RATE_HZ {
                mono
            } else if let Some(ref mut resampler) = state.resampler {
                match resampler.process(&mono) {
                    Ok(r) => r,
                    Err(_) => return,
                }
            } else {
                return;
            };
            if mono_16k.is_empty() {
                return;
            }
            let reached_cap = {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.push_mono_16k_f32(&mono_16k)
            };
            if reached_cap {
                send_stop_once(&ctrl_tx_proc, &stop_flag_proc, &stop_sent_proc);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire listener registration failed: {err}")));
            return;
        }
    };

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(48_000);
    audio_info.set_channels(1);
    let obj = pw::spa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let Ok((cursor, _)) = PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
    else {
        let _ = ready_tx.send(Err(
            "Failed to serialize PipeWire voice-note format Pod".to_owned()
        ));
        return;
    };
    let bytes = cursor.into_inner();
    let Some(pod) = Pod::from_bytes(&bytes) else {
        let _ = ready_tx.send(Err("Invalid PipeWire voice-note format Pod".to_owned()));
        return;
    };

    let mut params = [pod];
    if let Err(err) = stream.connect(
        pw::spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire stream.connect failed: {err}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));
    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }

    let _ = stream.set_active(false);
    let _ = stream.disconnect();
    drop(_listener);
    drop(stream);
    drop(_ctrl_listener);
    drop(core);
    drop(context);
    drop(mainloop);
}
