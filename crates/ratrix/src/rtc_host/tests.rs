use std::{future::Future, pin::Pin};

use ratrix_media::{
    encoder_tradeoff_description, software_fallback_encoder, AudioDeviceChangeEvent,
    AudioDeviceChangeKind, AudioDeviceDirection, AudioDeviceInfo, DecodedSoundClip, EncoderBackend,
    EncoderCapability, GpuClass, GpuInfo, GpuVendor, HardwareCapabilities, MediaError, PixelFormat,
    PttShortcutSpec, RawVideoFrame, VideoCodec,
};
#[cfg(target_os = "linux")]
use ratrix_media::{AppAudioCaptureSource, AppAudioTarget, PlatformAppAudioCapture};
use ratrix_rtc::{
    reconcile_hardware_with_runtime_encoders, CallE2eeStatus, CallTelemetry, ParticipantAudioState,
    ParticipantState, RtcState, VoiceProfile,
};
use ratrix_ui::{
    rtc_bridge::{UiAudioDeviceDirection, UiAudioDeviceNotice},
    UiEncoderBackend, UiPixelFormat, UiScreenshareConfig, UiVideoCodec,
};

use crate::prefs::coerce_persisted_prefs_for_hardware;

use super::*;

#[cfg(target_os = "windows")]
#[test]
fn audio_device_merge_marks_only_the_probed_default_on_windows() {
    use super::audio_and_ptt::merge_audio_device_lists;

    let dev = |name: &str, is_default: bool| AudioDeviceInfo {
        name: name.to_owned(),
        direction: AudioDeviceDirection::Output,
        is_default,
        node_name: None,
        is_virtual: false,
    };
    // WASAPI reports the communications default; cpal reports the console default.
    let merged = merge_audio_device_lists(
        vec![dev("USB Headset", true), dev("Speakers", false)],
        vec![dev("Speakers", true), dev("USB Headset", false)],
    );
    let defaults: Vec<&str> = merged
        .iter()
        .filter(|d| d.is_default)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(defaults, ["USB Headset"]);
    assert_eq!(merged.len(), 2);

    // If the probe fails, cpal's default still counts.
    let fallback = merge_audio_device_lists(Vec::new(), vec![dev("Speakers", true)]);
    assert!(fallback[0].is_default);
}

fn gtx_1650_super_raw_caps() -> HardwareCapabilities {
    let hw = |backend, codecs: Vec<VideoCodec>| EncoderCapability {
        backend,
        display_name: format!("{backend:?}"),
        gpu_id: Some("dgpu".to_owned()),
        gpu_class: Some(GpuClass::Discrete),
        supported_codecs: codecs,
        vram_fps_tradeoff: encoder_tradeoff_description(backend, Some(GpuClass::Discrete))
            .to_owned(),
        is_hardware: true,
        available: true,
    };
    HardwareCapabilities {
        encoders: vec![
            hw(EncoderBackend::Nvenc, vec![VideoCodec::H264]),
            hw(
                EncoderBackend::Vaapi,
                vec![VideoCodec::H264, VideoCodec::Vp9],
            ),
            software_fallback_encoder(),
        ],
        ..Default::default()
    }
}

fn counting_probe(
    backends: Vec<EncoderBackend>,
) -> (RuntimeEncoderProbeFn, Arc<std::sync::atomic::AtomicUsize>) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let probe: RuntimeEncoderProbeFn = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        backends.clone()
    });
    (probe, calls)
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

// P01 T1-1: the libwebrtc probe must not run at construction (startup) and must run at most
// once on demand, off the calling task via the blocking pool.
#[test]
fn lazy_runtime_encoder_probe_runs_at_most_once_on_demand() {
    let (probe, calls) = counting_probe(vec![EncoderBackend::Nvenc, EncoderBackend::Software]);
    let mut lazy = LazyRuntimeEncoders::new(probe);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "probe ran at construction");
    assert!(lazy.resolved().is_none());

    let rt = test_runtime();
    let first = rt.block_on(lazy.resolve_once());
    assert_eq!(
        first,
        Some(vec![EncoderBackend::Nvenc, EncoderBackend::Software])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for _ in 0..3 {
        assert_eq!(rt.block_on(lazy.resolve_once()), None);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "probe must be cached");
    assert_eq!(
        lazy.resolved(),
        Some(&[EncoderBackend::Nvenc, EncoderBackend::Software][..])
    );
}

#[test]
fn lazy_runtime_encoder_probe_panic_falls_back_to_software_once() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let mut lazy = LazyRuntimeEncoders::new(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        panic!("simulated libwebrtc probe failure");
    }));
    let rt = test_runtime();
    assert_eq!(
        rt.block_on(lazy.resolve_once()),
        Some(vec![EncoderBackend::Software])
    );
    assert_eq!(rt.block_on(lazy.resolve_once()), None);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// The lazy path must yield exactly what the former eager startup path produced
// (reconcile_hardware_with_runtime_encoders + coerce_persisted_prefs_for_hardware).
#[test]
fn lazy_reconciliation_matches_former_eager_startup_reconciliation() {
    let persisted = PersistedRtcPrefs {
        default_encoder_backend: Some(EncoderBackend::Vaapi),
        default_screenshare_codec: Some(VideoCodec::Av1),
        ..Default::default()
    };
    for runtime in [
        vec![EncoderBackend::Nvenc, EncoderBackend::Software],
        vec![EncoderBackend::Vaapi, EncoderBackend::Software],
        vec![EncoderBackend::Software],
    ] {
        let mut eager_prefs = persisted.clone();
        let eager_caps =
            reconcile_hardware_with_runtime_encoders(gtx_1650_super_raw_caps(), &runtime);
        let eager_changed = coerce_persisted_prefs_for_hardware(&mut eager_prefs, &eager_caps);

        let (probe, calls) = counting_probe(runtime.clone());
        let mut lazy = LazyRuntimeEncoders::new(probe);
        let backends = test_runtime()
            .block_on(lazy.resolve_once())
            .expect("first resolve");
        let mut lazy_prefs = persisted.clone();
        let (lazy_caps, lazy_changed) =
            reconcile_caps_and_prefs(gtx_1650_super_raw_caps(), &mut lazy_prefs, &backends);

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(lazy_caps, eager_caps, "runtime {runtime:?}");
        assert_eq!(lazy_prefs, eager_prefs, "runtime {runtime:?}");
        assert_eq!(lazy_changed, eager_changed);
        assert!(!lazy_caps.is_codec_selectable(VideoCodec::Av1));

        // Reconciling an already reconciled snapshot (e.g. after audio refresh) is stable.
        let mut again_prefs = lazy_prefs.clone();
        let (again_caps, again_changed) =
            reconcile_caps_and_prefs(lazy_caps.clone(), &mut again_prefs, &backends);
        assert_eq!(again_caps, lazy_caps);
        assert!(!again_changed);
    }
}

#[test]
fn only_encoder_dependent_view_commands_trigger_runtime_probe() {
    let cfg = UiScreenshareConfig::default();
    for cmd in [
        RtcViewCommand::StartScreenshare(cfg.clone()),
        RtcViewCommand::UpdateScreenshare(cfg),
        RtcViewCommand::RefreshCaptureTargets,
        RtcViewCommand::ProbeRuntimeEncoders,
    ] {
        assert!(view_command_needs_runtime_encoders(&cmd), "{cmd:?}");
    }
    for cmd in [
        RtcViewCommand::JoinCall {
            room_id: "!r:x".to_owned(),
        },
        RtcViewCommand::ForceJoinCall {
            room_id: "!r:x".to_owned(),
        },
        RtcViewCommand::LeaveCall,
        RtcViewCommand::SetMicMuted(true),
        RtcViewCommand::SetMicMeterStreaming(true),
        RtcViewCommand::RefreshAudioDevices,
        RtcViewCommand::StopScreenshare,
        RtcViewCommand::DismissError,
        RtcViewCommand::Shutdown,
    ] {
        assert!(!view_command_needs_runtime_encoders(&cmd), "{cmd:?}");
    }
}

// Regression guard: startup (`start_rtc_host`) must never invoke the libwebrtc probe eagerly.
#[test]
fn start_rtc_host_defers_libwebrtc_runtime_encoder_probe() {
    let src = include_str!("mod.rs");
    let start = src.find("pub fn start_rtc_host(").expect("start_rtc_host");
    let end = src
        .find("async fn run_rtc_host_loop(")
        .expect("run_rtc_host_loop");
    let body = &src[start..end];
    assert!(!body.contains("probe_livekit_runtime_encoders()"));
    assert!(!body.contains("reconcile_hardware_with_runtime_encoders("));
    assert!(body.contains("LazyRuntimeEncoders::new(Arc::new(probe_livekit_runtime_encoders))"));
}

#[test]
fn dto_conversions_preserve_hardware_telemetry_and_participants() {
    let caps = HardwareCapabilities {
        gpus: vec![
            GpuInfo {
                id: "igpu".to_owned(),
                name: "Intel UHD".to_owned(),
                vendor: GpuVendor::Intel,
                vendor_id: 0x8086,
                device_id: 0x9a49,
                class: GpuClass::Integrated,
                dedicated_vram_mb: None,
                driver_name: Some("i915".to_owned()),
                render_node: Some("/dev/dri/renderD128".to_owned()),
            },
            GpuInfo {
                id: "dgpu".to_owned(),
                name: "RTX 4070".to_owned(),
                vendor: GpuVendor::Nvidia,
                vendor_id: 0x10de,
                device_id: 0x2786,
                class: GpuClass::Discrete,
                dedicated_vram_mb: Some(12288),
                driver_name: Some("nvidia".to_owned()),
                render_node: None,
            },
        ],
        encoders: vec![
            EncoderCapability {
                backend: EncoderBackend::Vaapi,
                display_name: "Intel VA-API".to_owned(),
                gpu_id: Some("igpu".to_owned()),
                gpu_class: Some(GpuClass::Integrated),
                supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
                vram_fps_tradeoff: encoder_tradeoff_description(
                    EncoderBackend::Vaapi,
                    Some(GpuClass::Integrated),
                )
                .to_owned(),
                is_hardware: true,
                available: true,
            },
            software_fallback_encoder(),
        ],
        audio_inputs: vec![AudioDeviceInfo {
            name: "USB Studio Mic".to_owned(),
            direction: AudioDeviceDirection::Input,
            is_default: true,
            node_name: None,
            is_virtual: false,
        }],
        audio_outputs: vec![AudioDeviceInfo {
            name: "Studio Headphones".to_owned(),
            direction: AudioDeviceDirection::Output,
            is_default: true,
            node_name: None,
            is_virtual: false,
        }],
    };

    let ui_caps = from_hardware_caps(&caps);
    assert!(ui_caps.should_prompt_gpu_selection);
    assert_eq!(ui_caps.recommended_ui_gpu_id.as_deref(), Some("igpu"));
    assert_eq!(ui_caps.audio_inputs.len(), 1);
    assert_eq!(ui_caps.audio_inputs[0].name, "USB Studio Mic");
    assert_eq!(ui_caps.audio_outputs.len(), 1);
    assert_eq!(ui_caps.audio_outputs[0].name, "Studio Headphones");
    assert_eq!(
        ui_caps
            .available_encoders_for_codec(UiVideoCodec::Vp9)
            .len(),
        2
    );
    assert_eq!(
        ui_caps
            .available_encoders_for_codec(UiVideoCodec::Av1)
            .len(),
        0
    );

    let telemetry = CallTelemetry {
        video_codec: Some(VideoCodec::Vp9),
        audio_codec: "opus".to_owned(),
        resolution: Some((2560, 1440)),
        fps: 60.0,
        video_bitrate_kbps: 10_000,
        audio_bitrate_kbps: 96,
        rtt_ms: Some(18),
        packet_loss_pct: 0.2,
        encoder_backend: Some(EncoderBackend::Vaapi),
        encoder_implementation: Some("VAAPI".to_owned()),
        e2ee_status: CallE2eeStatus::Locked {
            cipher: "AES-GCM".to_owned(),
            peers_verified: 2,
        },
        sample_timestamp_ms: 42,
        ..CallTelemetry::default()
    };
    let ui_tel = from_call_telemetry(&telemetry);
    assert_eq!(ui_tel.video_codec, Some(UiVideoCodec::Vp9));
    assert_eq!(ui_tel.e2ee_status.tag(), "[E2EE: LOCKED]");
    assert_eq!(ui_tel.encoder_backend, Some(UiEncoderBackend::Vaapi));

    let part = ParticipantState {
        participant_id: "@bob:hs:DEV".to_owned(),
        user_id: "@bob:hs".to_owned(),
        device_id: "DEV".to_owned(),
        display_name: "Bob".to_owned(),
        audio: ParticipantAudioState {
            voice_volume: 1.4,
            voice_muted: false,
            stream_volume: 0.6,
            stream_muted: true,
        },
        voice_gain: 1.4,
        voice_locally_muted: false,
        screenshare_audio_gain: 0.6,
        screenshare_audio_locally_muted: true,
        soundboard_muted: true,
        is_speaking: true,
        mic_muted_remotely: false,
        has_screenshare_video: true,
        screenshare_video_track_ids: vec!["TR_BOB_1".to_owned()],
        screenshare_video_subscribed: true,
        has_screenshare_audio: true,
        screenshare_audio_track_ids: vec!["TR_BOB_AUD_1".to_owned()],
        screenshare_audio_subscribed: true,
        e2ee_key_installed: true,
        testing_mic: false,
    };
    let ui_part = from_participant_state(&part);
    assert_eq!(ui_part.audio.voice_volume, 1.4);
    assert_eq!(ui_part.voice_gain(), 1.4);
    assert!(!ui_part.voice_locally_muted());
    assert_eq!(ui_part.screenshare_audio_gain(), 0.6);
    assert!(ui_part.audio.stream_muted);
    assert!(ui_part.screenshare_audio_locally_muted());
    assert!(ui_part.audio.soundboard_muted);
    assert!(ui_part.e2ee_key_installed);
}

#[test]
fn decoded_clip_lru_evicts_by_entry_count_and_byte_budget() {
    let mut lru = DecodedClipLru::new(2, 1024);
    let mk = |floats: usize| {
        Arc::new(DecodedSoundClip {
            samples_48k_stereo: Arc::from(vec![0.1f32; floats]),
            duration_ms: 100,
        })
    };

    // 100 floats = 400 bytes each
    lru.insert("mxc://hs/1".to_owned(), mk(100));
    lru.insert("mxc://hs/2".to_owned(), mk(100));
    assert!(lru.get("mxc://hs/1").is_some()); // bumps 1 to MRU; 2 is LRU
    lru.insert("mxc://hs/3".to_owned(), mk(100)); // evicts 2 by max_entries=2
    assert!(lru.get("mxc://hs/2").is_none());
    assert!(lru.get("mxc://hs/1").is_some());

    // 200 floats = 800 bytes; 400 + 800 = 1200 > 1024 -> evicts LRU ("mxc://hs/3")
    lru.insert("mxc://hs/4".to_owned(), mk(200));
    assert!(lru.get("mxc://hs/3").is_none());
    assert!(lru.get("mxc://hs/4").is_some());
}

#[test]
fn raw_video_frame_converts_to_ui_video_frame_for_all_formats() {
    let nv12 = RawVideoFrame::from_planes(
        PixelFormat::Nv12,
        4,
        4,
        &[(&[16u8; 16], 4), (&[128u8; 8], 4)],
        11,
    )
    .unwrap();
    let ui_nv12 = convert_raw_video_frame(nv12).unwrap();
    assert_eq!(ui_nv12.format(), UiPixelFormat::Nv12);
    assert_eq!(ui_nv12.plane(0).unwrap().len(), 16);
    assert_eq!(ui_nv12.plane(1).unwrap().len(), 8);

    let i420 = RawVideoFrame::from_planes(
        PixelFormat::I420,
        4,
        4,
        &[(&[16u8; 16], 4), (&[128u8; 4], 2), (&[128u8; 4], 2)],
        22,
    )
    .unwrap();
    let ui_i420 = convert_raw_video_frame(i420).unwrap();
    assert_eq!(ui_i420.format(), UiPixelFormat::I420);
    assert_eq!(ui_i420.plane(2).unwrap().len(), 4);

    let bgra = RawVideoFrame::new(PixelFormat::Bgra, 3, 2, [12, 0, 0], vec![0x77; 24], 33).unwrap();
    let ui_bgra = convert_raw_video_frame(bgra).unwrap();
    assert_eq!(ui_bgra.format(), UiPixelFormat::Bgra);
    assert_eq!(ui_bgra.timestamp_us(), 33);
}

#[test]
fn convert_raw_video_frame_preserves_dimensions_and_planes_zero_copy() {
    let buf = vec![0xA5u8; 64 * 4 * 32];
    let orig_ptr = buf.as_ptr();
    let raw = RawVideoFrame::new(PixelFormat::Bgra, 64, 32, [64 * 4, 0, 0], buf, 777).unwrap();
    let ui = convert_raw_video_frame(raw).unwrap();
    assert_eq!(ui.width(), 64);
    assert_eq!(ui.height(), 32);
    assert_eq!(ui.stride(0), 64 * 4);
    assert_eq!(ui.timestamp_us(), 777);
    assert_eq!(ui.plane(0).unwrap().as_ptr(), orig_ptr);
}

#[test]
fn capture_target_discovery_starts_lazy_until_first_refresh() {
    let selection = StdMutex::new(CaptureSelectionState::default());
    assert!(needs_lazy_target_discovery(&selection));
    selection.lock().unwrap().targets_discovered = true;
    assert!(!needs_lazy_target_discovery(&selection));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_pipewire_init_and_audio_target_discovery_do_not_hit_webrtc_stubs() {
    ratrix_media::linux::ensure_pipewire_init();
    let targets = PlatformAppAudioCapture
        .list_targets()
        .await
        .expect("PipeWire audio target discovery should succeed cleanly");
    assert!(
        targets
            .iter()
            .any(|t| matches!(t.target, AppAudioTarget::SystemLoopback)),
        "SystemLoopback target must always be returned"
    );
}

#[test]
fn compute_preview_dimensions_preserves_aspect_even_yuv_and_guards_zero() {
    assert_eq!(compute_preview_dimensions(0, 1080, 1024, 576, true), None);
    assert_eq!(compute_preview_dimensions(1920, 0, 1024, 576, false), None);
    assert_eq!(compute_preview_dimensions(1920, 1080, 0, 576, false), None);
    assert_eq!(compute_preview_dimensions(1920, 1080, 1, 576, true), None);

    assert_eq!(
        compute_preview_dimensions(1920, 1080, 1024, 576, true),
        Some((1024, 576))
    );
    assert_eq!(
        compute_preview_dimensions(2560, 1440, 1024, 576, true),
        Some((1024, 576))
    );
    assert_eq!(
        compute_preview_dimensions(3440, 1440, 1024, 576, true),
        Some((1024, 428))
    );
    assert_eq!(
        compute_preview_dimensions(1920, 1200, 1024, 576, true),
        Some((922, 576))
    );
    assert_eq!(
        compute_preview_dimensions(1080, 1920, 1024, 576, true),
        Some((324, 576))
    );
    assert_eq!(
        compute_preview_dimensions(800, 450, 1024, 576, true),
        Some((800, 450))
    );
}

#[test]
fn convert_local_preview_frame_downscales_bgra_nv12_and_i420_with_padded_strides() {
    // 1. Padded 1920x1080 BGRA -> 1024x576 BGRA preserving pixel color.
    let bgra_stride = 1920 * 4 + 64;
    let mut bgra_buf = vec![0u8; bgra_stride * 1080];
    for row in 0..1080 {
        let row_slice = &mut bgra_buf[row * bgra_stride..row * bgra_stride + 1920 * 4];
        let (chunks, _) = row_slice.as_chunks_mut::<4>();
        for px in chunks {
            px.copy_from_slice(&[12, 34, 210, 0]);
        }
    }
    let bgra_raw = RawVideoFrame::new(
        PixelFormat::Bgra,
        1920,
        1080,
        [bgra_stride as u32, 0, 0],
        bgra_buf,
        101,
    )
    .unwrap();
    let bgra_ui = convert_local_preview_frame(bgra_raw).unwrap();
    assert_eq!((bgra_ui.width(), bgra_ui.height()), (1024, 576));
    assert_eq!(bgra_ui.stride(0), 1024 * 4);
    assert_eq!(bgra_ui.timestamp_us(), 101);
    assert_eq!(&bgra_ui.plane(0).unwrap()[0..4], &[12, 34, 210, 0]);

    // 2. Padded 1920x1080 NV12 -> 1024x576 NV12 preserving Y and UV planes.
    let nv12_y_stride = 2048usize;
    let nv12_uv_stride = 2048usize;
    let mut nv12_y = vec![0u8; nv12_y_stride * 1080];
    for r in 0..1080 {
        nv12_y[r * nv12_y_stride..r * nv12_y_stride + 1920].fill(63);
    }
    let mut nv12_uv = vec![0u8; nv12_uv_stride * 540];
    for r in 0..540 {
        let (pairs, _) =
            nv12_uv[r * nv12_uv_stride..r * nv12_uv_stride + 1920].as_chunks_mut::<2>();
        for pair in pairs {
            pair[0] = 102;
            pair[1] = 240;
        }
    }
    let nv12_raw = RawVideoFrame::from_planes(
        PixelFormat::Nv12,
        1920,
        1080,
        &[
            (&nv12_y, nv12_y_stride as u32),
            (&nv12_uv, nv12_uv_stride as u32),
        ],
        202,
    )
    .unwrap();
    let nv12_ui = convert_local_preview_frame(nv12_raw).unwrap();
    assert_eq!((nv12_ui.width(), nv12_ui.height()), (1024, 576));
    assert_eq!(nv12_ui.plane(0).unwrap().len(), 1024 * 576);
    assert_eq!(nv12_ui.plane(1).unwrap().len(), 1024 * 288);
    assert_eq!(nv12_ui.plane(0).unwrap()[0], 63);
    assert_eq!(&nv12_ui.plane(1).unwrap()[0..2], &[102, 240]);

    // 3. Padded 1920x1080 I420 -> 1024x576 I420.
    let i420_y_stride = 2048usize;
    let i420_uv_stride = 1024usize;
    let mut i420_y = vec![0u8; i420_y_stride * 1080];
    for r in 0..1080 {
        i420_y[r * i420_y_stride..r * i420_y_stride + 1920].fill(32);
    }
    let mut i420_u = vec![0u8; i420_uv_stride * 540];
    let mut i420_v = vec![0u8; i420_uv_stride * 540];
    for r in 0..540 {
        i420_u[r * i420_uv_stride..r * i420_uv_stride + 960].fill(240);
        i420_v[r * i420_uv_stride..r * i420_uv_stride + 960].fill(118);
    }
    let i420_raw = RawVideoFrame::from_planes(
        PixelFormat::I420,
        1920,
        1080,
        &[
            (&i420_y, i420_y_stride as u32),
            (&i420_u, i420_uv_stride as u32),
            (&i420_v, i420_uv_stride as u32),
        ],
        303,
    )
    .unwrap();
    let i420_ui = convert_local_preview_frame(i420_raw).unwrap();
    assert_eq!((i420_ui.width(), i420_ui.height()), (1024, 576));
    assert_eq!(i420_ui.plane(0).unwrap()[0], 32);
    assert_eq!(i420_ui.plane(1).unwrap()[0], 240);
    assert_eq!(i420_ui.plane(2).unwrap()[0], 118);

    // 4. <= 1024x576 passthrough remains zero-copy when Arc refcount == 1.
    let small = vec![0x5Au8; 640 * 4 * 360];
    let small_ptr = small.as_ptr();
    let small_raw =
        RawVideoFrame::new(PixelFormat::Bgra, 640, 360, [640 * 4, 0, 0], small, 404).unwrap();
    let small_ui = convert_local_preview_frame(small_raw).unwrap();
    assert_eq!((small_ui.width(), small_ui.height()), (640, 360));
    assert_eq!(small_ui.plane(0).unwrap().as_ptr(), small_ptr);
}

#[tokio::test]
async fn lazy_soundboard_state_stays_unopened_on_connect_opens_on_first_clip_and_handles_leave_race(
) {
    use std::sync::atomic::AtomicUsize;

    struct MockSoundboardLog {
        played: Arc<StdMutex<Vec<(u64, String)>>>,
        volume_bits: Arc<StdMutex<Vec<f32>>>,
        deafened_states: Arc<StdMutex<Vec<bool>>>,
        stopped: Arc<AtomicUsize>,
    }

    struct MockSoundboard {
        played: Arc<StdMutex<Vec<(u64, String)>>>,
        volume_bits: Arc<StdMutex<Vec<f32>>>,
        deafened_states: Arc<StdMutex<Vec<bool>>>,
        stopped: Arc<AtomicUsize>,
    }

    impl MockSoundboard {
        fn new() -> (Self, MockSoundboardLog) {
            let played = Arc::new(StdMutex::new(Vec::new()));
            let volume_bits = Arc::new(StdMutex::new(Vec::new()));
            let deafened_states = Arc::new(StdMutex::new(Vec::new()));
            let stopped = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    played: Arc::clone(&played),
                    volume_bits: Arc::clone(&volume_bits),
                    deafened_states: Arc::clone(&deafened_states),
                    stopped: Arc::clone(&stopped),
                },
                MockSoundboardLog {
                    played,
                    volume_bits,
                    deafened_states,
                    stopped,
                },
            )
        }
    }

    impl SoundboardOutputBackend for MockSoundboard {
        fn play_clip(&self, _clip: Arc<DecodedSoundClip>, sender_key: u64) {
            self.played
                .lock()
                .unwrap()
                .push((sender_key, "played".to_owned()));
        }
        fn mute_sender_now(&self, _sender_key: u64) {}
        fn stop_all(&self) {}
        fn set_master_volume(&self, volume: f32) {
            self.volume_bits.lock().unwrap().push(volume);
        }
        fn set_deafened(&self, deafened: bool) {
            self.deafened_states.lock().unwrap().push(deafened);
        }
        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let s = Arc::clone(&self.stopped);
            Box::pin(async move {
                s.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    let (evt_tx, evt_rx) = flume::bounded::<RtcViewEvent>(16);
    let mk_job = |uid: &str, shortcode: &str, is_local: bool| DecodedPlayJob {
        url: format!("mxc://hs/{shortcode}"),
        shortcode: shortcode.to_owned(),
        sender_participant_id: format!("{uid}:DEV"),
        sender_user_id: uid.to_owned(),
        is_local,
        clip: Arc::new(DecodedSoundClip {
            samples_48k_stereo: Arc::from(vec![0.0_f32; 96]),
            duration_ms: 10,
        }),
    };

    // 1. Connect -> Unopened; LeaveCall while Unopened is a clean no-op.
    let mut slot = LazySoundboardSlot::<MockSoundboard>::new(0.8, false, None);
    assert!(slot.needs_open());
    slot.reset().await;
    assert!(slot.needs_open());

    // 2. Changes while Unopened persist and apply when first clip opens.
    slot.set_deafened(true);
    slot.set_master_volume(0.35);
    assert!(!slot.update_output_device(Some("Headset".to_owned())).await);
    assert!(slot.needs_open());

    // First clip triggers Opening and queues both remote and local clips while opening.
    let (open_gen, vol, deaf, dev) = slot.begin_open().expect("transitions Unopened -> Opening");
    assert!((vol - 0.35).abs() < f32::EPSILON);
    assert!(deaf);
    assert_eq!(dev.as_deref(), Some("Headset"));
    assert!(!slot.needs_open());

    slot.enqueue_or_play(mk_job("@bob:hs", "airhorn", false), &evt_tx);
    slot.enqueue_or_play(mk_job("@alice:hs", "localpad", true), &evt_tx);

    let (mock1, log1) = MockSoundboard::new();
    let muted_users = std::collections::BTreeSet::new();
    let stale = slot.on_open_completed(open_gen, Ok(mock1), true, &muted_users, &evt_tx);
    assert!(stale.is_none());
    assert_eq!(log1.deafened_states.lock().unwrap().as_slice(), &[true]);
    assert_eq!(log1.volume_bits.lock().unwrap().as_slice(), &[0.35]);
    assert_eq!(log1.played.lock().unwrap().len(), 2);
    assert!(matches!(
        evt_rx.try_recv(),
        Ok(RtcViewEvent::SoundboardPlaybackStarted { .. })
    ));
    assert!(matches!(
        evt_rx.try_recv(),
        Ok(RtcViewEvent::SoundboardPlaybackStarted { .. })
    ));

    // LeaveCall stops Ready handle cleanly and reverts to Unopened.
    slot.reset().await;
    assert_eq!(log1.stopped.load(Ordering::SeqCst), 1);
    assert!(slot.needs_open());

    // 3. Race: LeaveCall occurs while Opening -> stale completed handle is returned for stop.
    let (stale_gen, _, _, _) = slot.begin_open().unwrap();
    slot.reset().await;
    let (mock2, log2) = MockSoundboard::new();
    let stale_handle = slot.on_open_completed(stale_gen, Ok(mock2), false, &muted_users, &evt_tx);
    assert!(stale_handle.is_some());
    assert!(log2.played.lock().unwrap().is_empty());
    stale_handle.unwrap().stop_async().await;
}

#[test]
fn merge_core_rtc_state_propagates_screenshare_audio_flags() {
    let caps = HardwareCapabilities::default();
    let prefs = PersistedRtcPrefs::default();
    let mut core = RtcState::new(caps.clone());
    core.local_screenshare_audio_active = true;
    core.participants.insert(
        "@bob:hs:BDEV".to_owned(),
        ParticipantState {
            participant_id: "@bob:hs:BDEV".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: "Bob".to_owned(),
            audio: ParticipantAudioState::default(),
            voice_gain: 1.0,
            voice_locally_muted: false,
            screenshare_audio_gain: 1.0,
            screenshare_audio_locally_muted: false,
            is_speaking: false,
            mic_muted_remotely: false,
            has_screenshare_video: true,
            screenshare_video_track_ids: Vec::new(),
            screenshare_video_subscribed: true,
            has_screenshare_audio: true,
            screenshare_audio_track_ids: Vec::new(),
            screenshare_audio_subscribed: true,
            e2ee_key_installed: true,
            soundboard_muted: false,
            testing_mic: false,
        },
    );

    let mut ui = UiRtcState::default();
    assert!(!ui.local_screenshare_audio_active);
    merge_core_rtc_state(&mut ui, &core, &caps, &prefs, &None);
    assert!(ui.local_screenshare_audio_active);
    assert!(ui.participants["@bob:hs:BDEV"].has_screenshare_audio);
}

#[tokio::test]
async fn sync_host_ptt_session_activates_on_join_and_connected_when_ptt_configured() {
    use std::sync::atomic::AtomicUsize;

    struct MockPttBackend {
        starts: AtomicUsize,
        stops: Arc<AtomicUsize>,
    }

    struct MockPttSession {
        bound: Option<String>,
        stops: Arc<AtomicUsize>,
    }

    impl HostPttSessionHandle for MockPttSession {
        fn bound_trigger(&self) -> Option<&str> {
            self.bound.as_deref()
        }

        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let stops = Arc::clone(&self.stops);
            Box::pin(async move {
                stops.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    impl HostPttBackend for MockPttBackend {
        type Session = MockPttSession;

        async fn start(&self, shortcut: PttShortcutSpec) -> Result<Self::Session, MediaError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(MockPttSession {
                bound: shortcut.preferred_trigger,
                stops: Arc::clone(&self.stops),
            })
        }
    }

    let backend = MockPttBackend {
        starts: AtomicUsize::new(0),
        stops: Arc::new(AtomicUsize::new(0)),
    };
    let mut ptt_config = UiPttConfig::default();
    let mut ptt_session = None;

    // VAD mode does not start PTT even when should_run = true.
    sync_host_ptt_session_with(
        &backend,
        VoiceInputMode::VoiceActivity {
            threshold_dbfs: -42.0,
            holdover_ms: 250,
            auto_sensitivity: true,
        },
        true,
        &mut ptt_config,
        &mut ptt_session,
    )
    .await;
    assert!(ptt_session.is_none());
    assert_eq!(backend.starts.load(Ordering::SeqCst), 0);
    assert_eq!(ptt_config.backend_status, "STANDBY");

    // JoinCall / Connected with PushToTalk activates PTT listener immediately.
    let ptt_mode = VoiceInputMode::PushToTalk {
        release_delay_ms: 120,
    };
    sync_host_ptt_session_with(&backend, ptt_mode, true, &mut ptt_config, &mut ptt_session).await;
    assert!(ptt_session.is_some());
    assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(ptt_config.backend_status, "ACTIVE");

    // Connected transition while already active does not double-start.
    sync_host_ptt_session_with(&backend, ptt_mode, true, &mut ptt_config, &mut ptt_session).await;
    assert_eq!(backend.starts.load(Ordering::SeqCst), 1);

    // LeaveCall / mode switch stops PTT cleanly.
    sync_host_ptt_session_with(&backend, ptt_mode, false, &mut ptt_config, &mut ptt_session).await;
    assert!(ptt_session.is_none());
    assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
    assert_eq!(ptt_config.backend_status, "STANDBY");
}

#[tokio::test]
async fn lazy_soundboard_slot_resets_when_ready_handle_dies() {
    struct DyingSoundboard {
        alive: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    impl SoundboardOutputBackend for DyingSoundboard {
        fn play_clip(&self, _clip: Arc<DecodedSoundClip>, _sender_key: u64) {}
        fn mute_sender_now(&self, _sender_key: u64) {}
        fn stop_all(&self) {}
        fn set_master_volume(&self, _volume: f32) {}
        fn set_deafened(&self, _deafened: bool) {}
        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }
        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let s = Arc::clone(&self.stopped);
            Box::pin(async move {
                s.store(true, Ordering::Release);
            })
        }
    }

    let (evt_tx, _evt_rx) = flume::bounded::<RtcViewEvent>(8);
    let mut slot = LazySoundboardSlot::<DyingSoundboard>::new(0.8, false, None);
    let (open_gen, _, _, _) = slot.begin_open().unwrap();
    let alive = Arc::new(AtomicBool::new(true));
    let stopped = Arc::new(AtomicBool::new(false));
    let handle = DyingSoundboard {
        alive: Arc::clone(&alive),
        stopped: Arc::clone(&stopped),
    };
    let muted = std::collections::BTreeSet::new();
    assert!(slot
        .on_open_completed(open_gen, Ok(handle), true, &muted, &evt_tx)
        .is_none());
    assert!(!slot.needs_open());
    assert!(slot.reset_if_dead().is_none());

    // Simulate audio device disconnect killing the background soundboard thread.
    alive.store(false, Ordering::Release);
    let mut dead = slot
        .reset_if_dead()
        .expect("dead Ready handle must reset slot to Unopened");
    assert!(slot.needs_open());
    dead.stop_async().await;
    assert!(stopped.load(Ordering::Acquire));
}

#[test]
fn portal_restore_token_cleared_on_fresh_start_and_stop_but_preserved_for_update() {
    let selection = Arc::new(StdMutex::new(CaptureSelectionState {
        restore_token: Some("tok-window-1".to_owned()),
        reuse_restore_token_once: false,
        ..Default::default()
    }));
    let (tok_tx, _tok_rx) = flume::bounded(4);
    let provider = PlatformScreenshareProvider::new(Arc::clone(&selection), tok_tx);

    // 1. Fresh StartScreenshare (reuse_restore_token_once == false) must NOT reuse stale token
    //    so the Wayland portal picker opens for window <-> monitor switching.
    let (_, tok_fresh, is_qs) = provider.resolve_video_target();
    assert_eq!(tok_fresh, None);
    assert!(!is_qs);

    // 2. Mid-share UpdateScreenshare arms reuse_restore_token_once -> consumes token once.
    lock_unpoisoned(&selection).reuse_restore_token_once = true;
    let (_, tok_update, _) = provider.resolve_video_target();
    assert_eq!(tok_update.as_deref(), Some("tok-window-1"));
    // Subsequent resolve without re-arming returns None.
    let (_, tok_after, _) = provider.resolve_video_target();
    assert_eq!(tok_after, None);

    // 3. Explicit StopScreenshare / external portal detach clears cached token completely.
    lock_unpoisoned(&selection).reuse_restore_token_once = true;
    clear_portal_restore_token(&selection);
    let (_, tok_cleared, _) = provider.resolve_video_target();
    assert_eq!(tok_cleared, None);
    assert!(lock_unpoisoned(&selection).restore_token.is_none());
}

#[test]
fn force_disconnect_transition_always_clears_wayland_portal_restore_token() {
    let selection = Arc::new(StdMutex::new(CaptureSelectionState {
        restore_token: Some("tok-wayland-portal-secret".to_owned()),
        reuse_restore_token_once: true,
        ..Default::default()
    }));

    // Simulate ForceDisconnectCall while a screenshare was active (`was_active = true`,
    // `is_active = false`): previously skipped `clear_portal_restore_token` in `else if` (S6).
    cleanup_capture_selection_on_state_transition(true, false, true, &selection);
    {
        let guard = lock_unpoisoned(&selection);
        assert!(
            guard.restore_token.is_none(),
            "ForceDisconnectCall must clear Wayland portal restore_token"
        );
        assert!(
            !guard.reuse_restore_token_once,
            "ForceDisconnectCall must clear reuse_restore_token_once"
        );
    }

    // Also verify when active_screenshare_is_none is false during an abrupt inactive transition.
    {
        let mut guard = lock_unpoisoned(&selection);
        guard.restore_token = Some("tok-wayland-2".to_owned());
        guard.reuse_restore_token_once = true;
    }
    cleanup_capture_selection_on_state_transition(true, false, false, &selection);
    assert!(lock_unpoisoned(&selection).restore_token.is_none());
}

#[test]
fn convert_local_preview_frame_with_pool_reuses_buffers_across_formats_and_drops_cleanly() {
    let pool = LocalPreviewBufferPool::new();

    // 1920x1080 BGRA -> 1024x576
    let bgra_raw = RawVideoFrame::new(
        PixelFormat::Bgra,
        1920,
        1080,
        [1920 * 4, 0, 0],
        vec![0x40u8; 1920 * 4 * 1080],
        1,
    )
    .unwrap();
    let bgra_ui = convert_local_preview_frame_with_pool(bgra_raw, Some(&pool)).unwrap();
    let ptr = bgra_ui.plane(0).unwrap().as_ptr();
    drop(bgra_ui);
    assert_eq!(pool.pooled_len(), 1);

    // 1920x1080 NV12 -> 1024x576 reuses same buffer pointer
    let nv12_y = vec![0x50u8; 1920 * 1080];
    let nv12_uv = vec![0x60u8; 1920 * 540];
    let nv12_raw = RawVideoFrame::from_planes(
        PixelFormat::Nv12,
        1920,
        1080,
        &[(&nv12_y, 1920), (&nv12_uv, 1920)],
        2,
    )
    .unwrap();
    let nv12_ui = convert_local_preview_frame_with_pool(nv12_raw, Some(&pool)).unwrap();
    assert_eq!(
        nv12_ui.plane(0).unwrap().as_ptr(),
        ptr,
        "NV12 preview must reuse pooled BGRA buffer"
    );
    drop(nv12_ui);
    assert_eq!(pool.pooled_len(), 1);

    // 1920x1080 I420 -> 1024x576 reuses same buffer pointer
    let i420_y = vec![0x70u8; 1920 * 1080];
    let i420_u = vec![0x80u8; 960 * 540];
    let i420_v = vec![0x90u8; 960 * 540];
    let i420_raw = RawVideoFrame::from_planes(
        PixelFormat::I420,
        1920,
        1080,
        &[(&i420_y, 1920), (&i420_u, 960), (&i420_v, 960)],
        3,
    )
    .unwrap();
    let i420_ui = convert_local_preview_frame_with_pool(i420_raw, Some(&pool)).unwrap();
    assert_eq!(
        i420_ui.plane(0).unwrap().as_ptr(),
        ptr,
        "I420 preview must reuse pooled buffer"
    );
    drop(i420_ui);
    assert_eq!(pool.pooled_len(), 1);

    // Cap = 2.
    let mut live = Vec::new();
    for _ in 0..4 {
        let raw = RawVideoFrame::new(
            PixelFormat::Bgra,
            1920,
            1080,
            [1920 * 4, 0, 0],
            vec![0u8; 1920 * 4 * 1080],
            4,
        )
        .unwrap();
        live.push(convert_local_preview_frame_with_pool(raw, Some(&pool)).unwrap());
    }
    drop(live);
    assert_eq!(pool.pooled_len(), LOCAL_PREVIEW_POOL_MAX_BUFFERS);

    // Drop cleanup.
    let weak = Arc::downgrade(&pool.buffers);
    drop(pool);
    assert!(weak.upgrade().is_none());
}

#[test]
fn audio_device_watch_state_handles_default_pinned_fallback_and_return() {
    let dev = |name: &str, is_default: bool, direction: AudioDeviceDirection| AudioDeviceInfo {
        name: name.to_owned(),
        direction,
        is_default,
        node_name: None,
        is_virtual: false,
    };
    let alpha_and_default = vec![
        dev("Alpha Mic", false, AudioDeviceDirection::Input),
        dev("Zeta EasyEffects", true, AudioDeviceDirection::Input),
    ];
    assert_eq!(
        default_device_name(&alpha_and_default).as_deref(),
        Some("Zeta EasyEffects")
    );
    let dummy_and_real = vec![
        AudioDeviceInfo {
            name: "Dummy Output".to_owned(),
            direction: AudioDeviceDirection::Output,
            is_default: true,
            node_name: Some("auto_null".to_owned()),
            is_virtual: true,
        },
        dev("USB Speakers", false, AudioDeviceDirection::Output),
    ];
    assert_eq!(
        default_device_name(&dummy_and_real).as_deref(),
        Some("USB Speakers")
    );
    let initial_out = vec![
        dev("Speakers", true, AudioDeviceDirection::Output),
        dev("USB Headset", false, AudioDeviceDirection::Output),
    ];
    let mut state = AudioDeviceWatchState::from_devices(&[], &initial_out);

    // 0. Repeating a DefaultChanged event for the same already-active default emits no notice.
    let noop_same_default = state.evaluate(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DefaultChanged,
            device_id: Some("Speakers".to_owned()),
        },
        None,
        None,
        &[],
        &initial_out,
    );
    assert!(noop_same_default.is_empty());

    // 1. System Default auto-switches immediately and carries previous_device for [Revert].
    let switched_out = vec![
        dev("Speakers", false, AudioDeviceDirection::Output),
        dev("USB Headset", true, AudioDeviceDirection::Output),
    ];
    let actions = state.evaluate(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DefaultChanged,
            device_id: Some("USB Headset".to_owned()),
        },
        None,
        None,
        &[],
        &switched_out,
    );
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].rebind_to, Some(None));
    assert_eq!(
        actions[0].notice,
        Some(UiAudioDeviceNotice::AutoSwitched {
            direction: UiAudioDeviceDirection::Output,
            new_device: "USB Headset".to_owned(),
            previous_device: Some("Speakers".to_owned()),
        })
    );

    // 2. Pinned healthy device prompts without rebinding when OS default changes.
    let back_to_speakers = vec![
        dev("Speakers", true, AudioDeviceDirection::Output),
        dev("USB Headset", false, AudioDeviceDirection::Output),
    ];
    let actions = state.evaluate(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DefaultChanged,
            device_id: Some("Speakers".to_owned()),
        },
        None,
        Some("USB Headset"),
        &[],
        &back_to_speakers,
    );
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].rebind_to, None);
    assert_eq!(
        actions[0].notice,
        Some(UiAudioDeviceNotice::DefaultChangedPrompt {
            direction: UiAudioDeviceDirection::Output,
            new_device: "Speakers".to_owned(),
        })
    );

    // 3. Pinned device removed -> immediate fallback to live default + [OK] / [Audio Settings].
    let only_speakers = vec![dev("Speakers", true, AudioDeviceDirection::Output)];
    let actions = state.evaluate(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DevicesChanged,
            device_id: Some("USB Headset".to_owned()),
        },
        None,
        Some("USB Headset"),
        &[],
        &only_speakers,
    );
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].rebind_to, Some(None));
    assert!(
        !actions[0].persist_rebind,
        "temporary unplug fallback must not overwrite saved prefs on disk"
    );
    assert_eq!(
        actions[0].notice,
        Some(UiAudioDeviceNotice::Fallback {
            direction: UiAudioDeviceDirection::Output,
            fallback_device: "Speakers".to_owned(),
            missing_device: "USB Headset".to_owned(),
        })
    );

    // 4. Prior pinned device returns -> offers [Switch back] / [Keep].
    let actions = state.evaluate(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DevicesChanged,
            device_id: Some("USB Headset".to_owned()),
        },
        None,
        None,
        &[],
        &back_to_speakers,
    );
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].rebind_to, None);
    assert_eq!(
        actions[0].notice,
        Some(UiAudioDeviceNotice::PinnedReturned {
            direction: UiAudioDeviceDirection::Output,
            device_name: "USB Headset".to_owned(),
        })
    );

    // 5. Linux native PipeWire auto-follows OS default: skip stream rebuild on DefaultChanged,
    //    but still rebuild on DeviceDisconnected.
    let pw_default_switch = state.evaluate_with_routing(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DefaultChanged,
            device_id: Some("USB Headset".to_owned()),
        },
        None,
        None,
        &[],
        &switched_out,
        true,
    );
    assert_eq!(pw_default_switch.len(), 1);
    assert_eq!(pw_default_switch[0].rebind_to, None);
    assert!(matches!(
        pw_default_switch[0].notice,
        Some(UiAudioDeviceNotice::AutoSwitched { .. })
    ));

    let pw_disconnected = state.evaluate_with_routing(
        &AudioDeviceChangeEvent {
            direction: AudioDeviceDirection::Output,
            kind: AudioDeviceChangeKind::DeviceDisconnected,
            device_id: None,
        },
        None,
        None,
        &[],
        &switched_out,
        true,
    );
    assert_eq!(pw_disconnected.len(), 1);
    assert_eq!(pw_disconnected[0].rebind_to, Some(None));
}

#[test]
fn voice_profile_sync_updates_audio_selection_aec_enabled() {
    let sel = StdMutex::new(AudioDeviceSelection::default());
    assert!(!lock_unpoisoned(&sel).aec_enabled);

    sync_audio_selection_voice_profile(&sel, VoiceProfile::Balanced);
    assert!(lock_unpoisoned(&sel).aec_enabled);

    sync_audio_selection_voice_profile(&sel, VoiceProfile::StudioPure);
    assert!(!lock_unpoisoned(&sel).aec_enabled);
}

#[tokio::test]
async fn platform_screenshare_provider_uses_synthetic_capture_when_armed_and_stops_cleanly() {
    use ratrix_rtc::{
        FrameRatePreset, ResolutionPreset, ResolvedScreensharePlan, ScreenshareCaptureProvider,
        ScreenshareConfig,
    };

    assert!(view_command_needs_runtime_encoders(
        &RtcViewCommand::StartSyntheticScreenshare {
            config: UiScreenshareConfig::default(),
            width: 1920,
            height: 1080,
            fps: 60,
        }
    ));

    let selection = Arc::new(StdMutex::new(CaptureSelectionState::default()));
    set_synthetic_capture(
        &selection,
        SyntheticCaptureConfig {
            width: 320,
            height: 180,
            fps: 60,
            queue_capacity: 4,
        },
    );
    let (tok_tx, _tok_rx) = flume::bounded(4);
    let provider = PlatformScreenshareProvider::new(Arc::clone(&selection), tok_tx);

    let plan = ResolvedScreensharePlan {
        config: ScreenshareConfig {
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps60,
            include_system_audio: false,
            ..Default::default()
        },
        selected_encoder: ratrix_media::software_fallback_encoder(),
        fallback_reason: None,
    };

    let mut streams = provider
        .start_capture(&plan)
        .await
        .expect("synthetic capture start");
    assert!(
        lock_unpoisoned(&selection).synthetic_capture.is_none(),
        "synthetic capture override must be consumed once on start"
    );

    let f0 = tokio::time::timeout(std::time::Duration::from_secs(2), streams.video.recv())
        .await
        .expect("first synthetic frame")
        .expect("frame present");
    let f1 = tokio::time::timeout(std::time::Duration::from_secs(2), streams.video.recv())
        .await
        .expect("second synthetic frame")
        .expect("frame present");
    assert_eq!(f0.format(), PixelFormat::Bgra);
    assert_eq!(f0.width(), 320);
    assert_eq!(f0.height(), 180);
    assert_ne!(f0.as_bytes(), f1.as_bytes());

    if let Some(mut stopper) = streams.stopper.take() {
        stopper.stop_async().await;
    }
}

#[tokio::test]
async fn synthetic_1080p60_configures_true_1920x1080_preserve_resolution_and_telemetry() {
    use ratrix_core::{AuthState, SyncLifecycle};
    use ratrix_rtc::{
        build_screenshare_video_publish_options, FrameRatePreset, ResolutionPreset,
        ResolvedScreensharePlan, ScreenshareCaptureProvider,
    };
    use ratrix_ui::{
        perf_state::build_perf_state_snapshot, shell::build_perf_screenshare_config,
        UiCallConnectionState, UiCallTelemetry, UiEncoderBackend, UiFrameRatePreset,
        UiResolutionPreset, UiResolvedScreensharePlan, UiRtcState,
    };

    // 1. Coordinator builds a 1080p@60 preserve_resolution config for synthetic 1920x1080@60.
    let mut ui_rtc = UiRtcState {
        connection: UiCallConnectionState::Connected,
        ..Default::default()
    };
    let ui_cfg = build_perf_screenshare_config(1920, 1080, 60, true, &ui_rtc);
    assert_eq!(ui_cfg.resolution, UiResolutionPreset::P1080);
    assert_eq!(ui_cfg.fps, UiFrameRatePreset::Fps60);
    assert_eq!(ui_cfg.max_bitrate_bps, 6_500_000);
    assert!(
        ui_cfg.preserve_resolution,
        "synthetic perf share must set preserve_resolution so WebRTC never downscales to 720p"
    );

    // 2. Host conversion preserves 1080p@60 + preserve_resolution into ScreenshareConfig and
    //    LiveKit publish options select MaintainFramerateAndResolution (never 720p).
    let rtc_cfg = to_screenshare_config(&ui_cfg);
    assert_eq!(rtc_cfg.resolution, ResolutionPreset::P1080);
    assert_eq!(rtc_cfg.fps, FrameRatePreset::Fps60);
    assert_eq!(rtc_cfg.max_bitrate_bps, 6_500_000);
    assert!(rtc_cfg.preserve_resolution);

    let plan = ResolvedScreensharePlan {
        config: rtc_cfg,
        selected_encoder: ratrix_media::software_fallback_encoder(),
        fallback_reason: None,
    };
    let pub_opts = build_screenshare_video_publish_options(&plan);
    let enc = pub_opts.video_encoding.expect("video encoding present");
    assert_eq!(enc.max_bitrate, 6_500_000);
    assert!((enc.max_framerate - 60.0).abs() < f64::EPSILON);
    assert_eq!(
        format!("{:?}", pub_opts.degradation_preference),
        "Some(MaintainFramerateAndResolution)"
    );

    // 3. Synthetic capture armed at 1920x1080@60 produces true 1920x1080 BGRA frames.
    let selection = Arc::new(StdMutex::new(CaptureSelectionState::default()));
    set_synthetic_capture(
        &selection,
        SyntheticCaptureConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            queue_capacity: 2,
        },
    );
    let (tok_tx, _tok_rx) = flume::bounded(4);
    let provider = PlatformScreenshareProvider::new(Arc::clone(&selection), tok_tx);
    let mut streams = provider
        .start_capture(&plan)
        .await
        .expect("start 1080p60 synthetic capture");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), streams.video.recv())
        .await
        .expect("first 1080p60 synthetic frame")
        .expect("frame present");
    assert_eq!(frame.width(), 1920);
    assert_eq!(frame.height(), 1080);
    drop(frame);
    if let Some(mut stopper) = streams.stopper.take() {
        stopper.stop_async().await;
    }

    // 4. Both call banner (format_compact_summary) and PerfStateSnapshot.local_share_res
    //    report the true live stream resolution from OutboundRtp telemetry.
    ui_rtc.active_screenshare = Some(UiResolvedScreensharePlan {
        config: ui_cfg,
        selected_encoder_backend: UiEncoderBackend::Software,
        selected_encoder_name: "Software".to_owned(),
        fallback_reason: None,
    });
    let live_telemetry = UiCallTelemetry {
        resolution: Some((1920, 1080)),
        fps: 60.0,
        ..Default::default()
    };
    assert_eq!(live_telemetry.format_compact_summary(), "1920x1080 · 60fps");
    let snap = build_perf_state_snapshot(
        &AuthState::LoggedOut,
        SyncLifecycle::Offline,
        true,
        &ui_rtc,
        Some(&live_telemetry),
        0,
        false,
        false,
        false,
        false,
    );
    assert!(snap.local_share_active);
    assert_eq!(snap.local_share_res.as_deref(), Some("1080p"));
    assert_eq!(snap.local_share_fps, Some(60));
}

#[test]
fn in_call_call_cue_triggers_route_to_call_playback_without_opening_soundboard() {
    struct RecordingCueSink {
        played: std::sync::Mutex<Vec<(usize, f32, bool)>>,
    }

    impl InCallCueSink for RecordingCueSink {
        fn play_local_cue(
            &self,
            samples_48k_stereo: Arc<[f32]>,
            gain: f32,
            bypass_deafen: bool,
        ) -> bool {
            self.played
                .lock()
                .unwrap()
                .push((samples_48k_stereo.len(), gain, bypass_deafen));
            true
        }
    }

    struct UnusedSoundboard;
    impl SoundboardOutputBackend for UnusedSoundboard {
        fn play_clip(&self, _clip: Arc<DecodedSoundClip>, _sender_key: u64) {
            panic!("soundboard output must not be used for in-call CallCue triggers");
        }
        fn mute_sender_now(&self, _sender_key: u64) {}
        fn stop_all(&self) {}
        fn set_master_volume(&self, _volume: f32) {}
        fn set_deafened(&self, _deafened: bool) {}
        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    let soundboard_slot = LazySoundboardSlot::<UnusedSoundboard>::new(0.8, false, None);
    let cue_sink = RecordingCueSink {
        played: std::sync::Mutex::new(Vec::new()),
    };
    let settings = CallCueSettings::default();
    let mut tracker = CallCueTracker::new();
    let now = Instant::now();

    let join = tracker
        .on_local_connected(now, false, &settings)
        .expect("UserJoin decision on connect");
    assert!(play_in_call_cue(join, &cue_sink));

    let mute =
        CallCueTracker::on_local_mic_muted_changed(true, &settings).expect("MicMute decision");
    assert!(play_in_call_cue(mute, &cue_sink));

    let deaf_on =
        CallCueTracker::on_local_deafened_changed(true, &settings).expect("DeafenOn decision");
    assert!(play_in_call_cue(deaf_on, &cue_sink));

    let played = cue_sink.played.lock().unwrap();
    assert_eq!(played.len(), 3);
    assert!(!played[0].2, "UserJoin must not bypass deafen");
    assert!(played[1].2, "MicMute must bypass deafen");
    assert!(played[2].2, "DeafenOn must bypass deafen");
    assert!(
        soundboard_slot.needs_open(),
        "in-call CallCue triggers must NOT lazily open LazySoundboardSlot"
    );
}

#[test]
fn deafen_toggle_emits_single_deafen_cue_without_spurious_mic_mute_or_unmute() {
    use ratrix_rtc::RtcState;

    let settings = CallCueSettings::default();
    let hw = ratrix_media::HardwareCapabilities::default();
    let prefs = PersistedRtcPrefs::default();

    // Start connected, undeafened, unmuted.
    let mut core_state = RtcState::new(hw.clone());
    core_state.connection = ratrix_rtc::CallConnectionState::Connected;
    core_state.deafened = false;
    core_state.mic_muted = false;

    let mut ui_state = UiRtcState::default();
    merge_core_rtc_state(&mut ui_state, &core_state, &hw, &prefs, &None);
    assert!(!ui_state.deafened);
    assert!(!ui_state.mic_muted);

    // 1. SetDeafened(true): RtcActor atomically sets deafened=true AND auto-mutes mic_muted=true.
    //    Because SetDeafened no longer mutates ui_state.deafened prematurely, StateChanged sees
    //    deafened flip false->true and emits ONLY DeafenOn (zero spurious MicMute).
    let was_deafened = ui_state.deafened;
    let was_mic_muted = ui_state.mic_muted;
    let was_ptt_pressed = ui_state.ptt_pressed;
    let _ = core_state.reduce_command(RtcCommand::SetDeafened(true));
    assert!(core_state.deafened);
    assert!(core_state.mic_muted);
    merge_core_rtc_state(&mut ui_state, &core_state, &hw, &prefs, &None);

    let deaf_on = resolve_in_call_state_change_cue(
        was_deafened,
        was_mic_muted,
        was_ptt_pressed,
        &ui_state,
        &settings,
    )
    .expect("SetDeafened(true) must emit DeafenOn");
    assert_eq!(deaf_on.cue, CallCue::DeafenOn);
    assert!(deaf_on.bypass_deafen);

    // Duplicate StateChanged with unchanged deafened/mic_muted emits nothing.
    assert!(resolve_in_call_state_change_cue(
        ui_state.deafened,
        ui_state.mic_muted,
        ui_state.ptt_pressed,
        &ui_state,
        &settings,
    )
    .is_none());

    // 2. SetDeafened(false): RtcActor atomically restores deafened=false AND mic_muted=false.
    //    StateChanged sees deafened flip true->false and emits ONLY DeafenOff (zero spurious MicUnmute).
    let was_deafened = ui_state.deafened;
    let was_mic_muted = ui_state.mic_muted;
    let was_ptt_pressed = ui_state.ptt_pressed;
    let _ = core_state.reduce_command(RtcCommand::SetDeafened(false));
    assert!(!core_state.deafened);
    assert!(!core_state.mic_muted);
    merge_core_rtc_state(&mut ui_state, &core_state, &hw, &prefs, &None);

    let deaf_off = resolve_in_call_state_change_cue(
        was_deafened,
        was_mic_muted,
        was_ptt_pressed,
        &ui_state,
        &settings,
    )
    .expect("SetDeafened(false) must emit DeafenOff");
    assert_eq!(deaf_off.cue, CallCue::DeafenOff);
    assert!(deaf_off.bypass_deafen);

    // 3. Standalone SetMicMuted(true/false) without deafen change still emits MicMute/MicUnmute.
    let was_deafened = ui_state.deafened;
    let was_mic_muted = ui_state.mic_muted;
    let _ = core_state.reduce_command(RtcCommand::SetMicMuted(true));
    merge_core_rtc_state(&mut ui_state, &core_state, &hw, &prefs, &None);
    let mute = resolve_in_call_state_change_cue(
        was_deafened,
        was_mic_muted,
        ui_state.ptt_pressed,
        &ui_state,
        &settings,
    )
    .expect("standalone mute must emit MicMute");
    assert_eq!(mute.cue, CallCue::MicMute);
}

#[tokio::test]
async fn one_shot_cues_reuse_single_ephemeral_session_across_rapid_triggers_and_teardown_cleanly() {
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    // Verify production timing budgets keep a single chime total lifetime < 1.2 s.
    let prod_timings = OneShotCueTimings::default();
    assert_eq!(prod_timings.warmup_timeout, Duration::from_millis(300));
    assert_eq!(prod_timings.idle_close, Duration::from_millis(300));
    #[cfg(target_os = "linux")]
    assert_eq!(prod_timings.hardware_drain, Duration::from_millis(250));
    #[cfg(target_os = "windows")]
    assert_eq!(prod_timings.hardware_drain, Duration::from_millis(200));
    let single_leave_lifetime =
        Duration::from_millis(CallCue::UserLeave.as_decoded_clip().duration_ms)
            + prod_timings.hardware_drain
            + prod_timings.idle_close
            + Duration::from_millis(30);
    assert!(
        single_leave_lifetime < Duration::from_millis(1_200),
        "single-cue lifetime {single_leave_lifetime:?} must stay < 1.2 s"
    );

    #[derive(Default)]
    struct MockOneShotState {
        open_count: AtomicUsize,
        active_sessions: AtomicUsize,
        stop_count: AtomicUsize,
        callback_count: AtomicU64,
        has_active_cues: AtomicBool,
        enqueued_callback_counts: StdMutex<Vec<u64>>,
        enqueued_lengths: StdMutex<Vec<usize>>,
    }

    struct MockSession {
        state: Arc<MockOneShotState>,
        stopped: bool,
    }

    impl OneShotCueSession for MockSession {
        fn callback_count(&self) -> u64 {
            self.state.callback_count.load(Ordering::Acquire)
        }

        fn has_active_cues(&self) -> bool {
            self.state.has_active_cues.load(Ordering::Acquire)
        }

        fn enqueue_cue(&self, samples_48k_stereo: Arc<[f32]>, _gain: f32) -> bool {
            let cb = self.state.callback_count.load(Ordering::Acquire);
            self.state.enqueued_callback_counts.lock().unwrap().push(cb);
            self.state
                .enqueued_lengths
                .lock()
                .unwrap()
                .push(samples_48k_stereo.len());
            self.state.has_active_cues.store(true, Ordering::Release);
            true
        }

        fn stop(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            if !self.stopped {
                self.stopped = true;
                self.state.stop_count.fetch_add(1, Ordering::AcqRel);
                self.state.active_sessions.fetch_sub(1, Ordering::AcqRel);
            }
            Box::pin(async {})
        }
    }

    struct MockBackend {
        state: Arc<MockOneShotState>,
    }

    impl OneShotCueBackend for MockBackend {
        fn open_session(&self) -> OneShotOpenFuture<'_> {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                state.open_count.fetch_add(1, Ordering::AcqRel);
                let live = state.active_sessions.fetch_add(1, Ordering::AcqRel) + 1;
                assert_eq!(
                    live, 1,
                    "one-shot cues must never race two concurrent output sessions"
                );
                Ok(Box::new(MockSession {
                    state,
                    stopped: false,
                }) as Box<dyn OneShotCueSession>)
            })
        }
    }

    let state = Arc::new(MockOneShotState::default());
    let backend = Arc::new(MockBackend {
        state: Arc::clone(&state),
    });
    let fast_timings = OneShotCueTimings {
        warmup_timeout: Duration::from_millis(200),
        pair_gap: Duration::from_millis(15),
        hardware_drain: Duration::from_millis(25),
        idle_close: Duration::from_millis(30),
        poll_interval: Duration::from_millis(5),
        safety_margin: Duration::from_millis(200),
    };

    let mut controller = OneShotCueController::with_backend(backend, fast_timings);

    // 1. Trigger cue 1 while sink is still cold (callback_count == 0).
    controller
        .enqueue(vec![CallCue::UserJoin.as_decoded_clip()], 0.8)
        .await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(state.open_count.load(Ordering::Acquire), 1);
    assert!(
        state.enqueued_lengths.lock().unwrap().is_empty(),
        "first cue must wait for callback_count > 0 before enqueueing"
    );

    // Simulate OS audio callback firing -> first cue enqueues immediately.
    state.callback_count.fetch_add(1, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(state.enqueued_lengths.lock().unwrap().len(), 1);
    assert_eq!(state.enqueued_callback_counts.lock().unwrap()[0], 1);

    // 2. Rapid overlapping triggers while cue 1 is still active MUST reuse the exact same session
    //    without aborting/stopping or opening a second stream.
    controller
        .enqueue(vec![CallCue::MicMute.as_decoded_clip()], 0.8)
        .await;
    controller
        .enqueue(vec![CallCue::UserLeave.as_decoded_clip()], 0.8)
        .await;
    tokio::time::sleep(Duration::from_millis(25)).await;

    assert_eq!(
        state.open_count.load(Ordering::Acquire),
        1,
        "rapid triggers must reuse the single ephemeral session"
    );
    assert_eq!(
        state.stop_count.load(Ordering::Acquire),
        0,
        "rapid triggers must never abort/stop the active session mid-playback"
    );
    assert_eq!(
        state.enqueued_lengths.lock().unwrap().len(),
        3,
        "all 3 overlapping cues must enqueue into LocalCueMixer"
    );

    // 3. Mark LocalCueMixer drained (`has_active_cues = false`): session stays alive through drain
    //    + idle-close, then stops cleanly to 0 active sessions and 0 running worker tasks.
    state.has_active_cues.store(false, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(
        state.stop_count.load(Ordering::Acquire),
        0,
        "session must stay alive during post-consumption hardware drain"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(state.stop_count.load(Ordering::Acquire), 1);
    assert_eq!(state.active_sessions.load(Ordering::Acquire), 0);
    assert!(
        !controller.is_worker_active(),
        "one-shot worker task must exit cleanly once drained"
    );

    // 4. Subsequent trigger opens a clean new session and Shutdown stops it immediately.
    controller
        .enqueue(vec![CallCue::DeafenOn.as_decoded_clip()], 0.8)
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(state.open_count.load(Ordering::Acquire), 2);
    assert_eq!(state.active_sessions.load(Ordering::Acquire), 1);
    controller.stop().await;
    assert_eq!(state.stop_count.load(Ordering::Acquire), 2);
    assert_eq!(state.active_sessions.load(Ordering::Acquire), 0);
    assert!(!controller.is_worker_active());
}

#[tokio::test]
async fn global_hotkeys_zero_active_bindings_fast_path_reconfigure_and_conflict_sync() {
    use std::sync::atomic::AtomicUsize;

    use ratrix_media::GlobalHotkeyBackendStatus;
    use ratrix_ui::{GlobalHotkeysStatus, KeybindAction, KeybindingsConfig};

    struct MockGlobalHotkeysSession {
        status: GlobalHotkeyBackendStatus,
        reconfigs: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        next_reconfig_status: Option<GlobalHotkeyBackendStatus>,
    }

    impl HostGlobalHotkeysSessionHandle for MockGlobalHotkeysSession {
        fn status(&self) -> &GlobalHotkeyBackendStatus {
            &self.status
        }

        fn reconfigure_async(
            &mut self,
            specs: Vec<GlobalHotkeySpec>,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            Option<GlobalHotkeyBackendStatus>,
                            ratrix_media::MediaError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            let reconfigs = Arc::clone(&self.reconfigs);
            let next = self.next_reconfig_status.clone().unwrap_or_else(|| {
                GlobalHotkeyBackendStatus::Active {
                    backend: "Mock".to_owned(),
                    registered_ids: specs.into_iter().map(|s| s.id).collect(),
                }
            });
            self.status = next.clone();
            Box::pin(async move {
                reconfigs.fetch_add(1, Ordering::SeqCst);
                Ok(Some(next))
            })
        }

        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let stops = Arc::clone(&self.stops);
            Box::pin(async move {
                stops.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct MockGlobalHotkeysBackend {
        starts: AtomicUsize,
        reconfigs: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
    }

    impl HostGlobalHotkeysBackend for MockGlobalHotkeysBackend {
        type Session = MockGlobalHotkeysSession;

        async fn start(
            &self,
            specs: Vec<GlobalHotkeySpec>,
        ) -> HostGlobalHotkeysStart<Self::Session> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if specs.is_empty() {
                return HostGlobalHotkeysStart::Inactive;
            }
            let status = GlobalHotkeyBackendStatus::Active {
                backend: "Mock".to_owned(),
                registered_ids: specs.into_iter().map(|s| s.id).collect(),
            };
            HostGlobalHotkeysStart::Started(MockGlobalHotkeysSession {
                status,
                reconfigs: Arc::clone(&self.reconfigs),
                stops: Arc::clone(&self.stops),
                next_reconfig_status: None,
            })
        }
    }

    let backend = MockGlobalHotkeysBackend {
        starts: AtomicUsize::new(0),
        reconfigs: Arc::new(AtomicUsize::new(0)),
        stops: Arc::new(AtomicUsize::new(0)),
    };
    let mut last_specs = Vec::new();
    let mut status = GlobalHotkeysStatus::Inactive;
    let mut ptt_config = UiPttConfig::default();
    let mut session = None;

    // 1. Default config (all global toggles OFF, VAD mode) -> empty specs -> ZERO listeners spawned.
    let mut kb = KeybindingsConfig::default();
    let vad = VoiceInputMode::default();
    let empty_specs = build_desired_global_hotkey_specs(&kb, vad, false, "F13", true);
    assert!(empty_specs.is_empty());
    let changed = sync_host_global_hotkeys_session_with(
        &backend,
        empty_specs,
        &mut last_specs,
        &mut status,
        &mut ptt_config,
        &mut session,
        true,
        false,
    )
    .await;
    assert!(!changed);
    assert!(session.is_none());
    assert_eq!(backend.starts.load(Ordering::SeqCst), 0);
    assert_eq!(status, GlobalHotkeysStatus::Inactive);

    // 2. Opt in ToggleMute -> starts listener once and reports Active(1).
    kb.set_global_enabled(KeybindAction::ToggleMute, true);
    let specs_one = build_desired_global_hotkey_specs(&kb, vad, false, "F13", true);
    assert_eq!(specs_one.len(), 1);
    assert_eq!(specs_one[0].id, "ratrix-toggle-mute");
    assert!(
        sync_host_global_hotkeys_session_with(
            &backend,
            specs_one.clone(),
            &mut last_specs,
            &mut status,
            &mut ptt_config,
            &mut session,
            true,
            false,
        )
        .await
    );
    assert!(session.is_some());
    assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        status,
        GlobalHotkeysStatus::Active {
            backend: "Mock".to_owned(),
            registered_count: 1,
        }
    );

    // 3. Re-syncing identical specs is a strict no-op (zero extra start/reconfigure calls).
    assert!(
        !sync_host_global_hotkeys_session_with(
            &backend,
            specs_one,
            &mut last_specs,
            &mut status,
            &mut ptt_config,
            &mut session,
            true,
            false,
        )
        .await
    );
    assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(backend.reconfigs.load(Ordering::SeqCst), 0);

    // 4. Adding ToggleDeafen reconfigures in place without respawning, and surfaces Conflict cleanly.
    session.as_mut().unwrap().next_reconfig_status = Some(GlobalHotkeyBackendStatus::Conflict {
        backend: "Mock".to_owned(),
        conflict_ids: vec!["ratrix-toggle-deafen".to_owned()],
        registered_ids: vec!["ratrix-toggle-mute".to_owned()],
        detail: "BadAccess".to_owned(),
    });
    kb.set_global_enabled(KeybindAction::ToggleDeafen, true);
    let specs_two = build_desired_global_hotkey_specs(&kb, vad, false, "F13", true);
    assert!(
        sync_host_global_hotkeys_session_with(
            &backend,
            specs_two,
            &mut last_specs,
            &mut status,
            &mut ptt_config,
            &mut session,
            true,
            false,
        )
        .await
    );
    assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(backend.reconfigs.load(Ordering::SeqCst), 1);
    assert!(status.is_action_conflicted(KeybindAction::ToggleDeafen));
    assert!(!status.is_action_conflicted(KeybindAction::ToggleMute));

    // 5. Disabling all global toggles stops the listener cleanly and returns Inactive.
    kb.reset_defaults();
    let specs_zero = build_desired_global_hotkey_specs(&kb, vad, false, "F13", true);
    assert!(specs_zero.is_empty());
    assert!(
        sync_host_global_hotkeys_session_with(
            &backend,
            specs_zero,
            &mut last_specs,
            &mut status,
            &mut ptt_config,
            &mut session,
            true,
            false,
        )
        .await
    );
    assert!(session.is_none());
    assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
    assert_eq!(status, GlobalHotkeysStatus::Inactive);
}

#[test]
fn toggle_screenshare_keybind_directly_starts_monitor_only_quick_share_or_stops_active_share() {
    use ratrix_media::{CaptureTargetDescriptor, CaptureTargetKind, ScreenCaptureTarget};
    use ratrix_ui::{
        QuickShareDefaults, UiCaptureTarget, UiFrameRatePreset, UiHardwareCapabilities,
        UiResolutionPreset,
    };

    let targets = vec![
        UiCaptureTarget {
            id: "monitor:0:DP-1".to_owned(),
            name: "DP-1".to_owned(),
            kind_tag: "MONITOR".to_owned(),
            resolution_label: Some("2560x1440".to_owned()),
        },
        UiCaptureTarget {
            id: "monitor:1:HDMI-1".to_owned(),
            name: "HDMI-1".to_owned(),
            kind_tag: "MONITOR".to_owned(),
            resolution_label: Some("1920x1080".to_owned()),
        },
        UiCaptureTarget {
            id: "window:55:Firefox".to_owned(),
            name: "Firefox".to_owned(),
            kind_tag: "WINDOW".to_owned(),
            resolution_label: None,
        },
    ];
    let hw = UiHardwareCapabilities::default();
    let qs = QuickShareDefaults {
        resolution: UiResolutionPreset::P1080,
        fps: UiFrameRatePreset::Fps60,
        bitrate_kbps: None,
        include_system_audio: true,
        codec: None,
        encoder_backend: None,
        default_monitor_id: Some("monitor:1:HDMI-1".to_owned()),
        wayland_quick_share_restore_token: Some("tok-wl-mon".to_owned()),
    };

    // 1. Not in call -> no-op.
    assert_eq!(
        resolve_toggle_screenshare_decision(false, false, &qs, &hw, &targets),
        None
    );

    // 2. In call & not sharing -> Start entire-screen share directly with QuickShareDefaults.
    match resolve_toggle_screenshare_decision(true, false, &qs, &hw, &targets) {
        Some(QuickShareToggleDecision::Start(cfg)) => {
            assert_eq!(cfg.resolution, UiResolutionPreset::P1080);
            assert_eq!(cfg.fps, UiFrameRatePreset::Fps60);
            assert_eq!(cfg.max_bitrate_bps, 6_000_000);
            assert!(cfg.include_system_audio);
            assert!(!cfg.dual_share.enabled);
            assert_eq!(
                cfg.selected_capture_target_id.as_deref(),
                Some("monitor:1:HDMI-1")
            );
        }
        other => panic!("expected direct Start decision, got {other:?}"),
    }

    // 3. In call & already sharing -> Stop immediately.
    assert_eq!(
        resolve_toggle_screenshare_decision(true, true, &qs, &hw, &targets),
        Some(QuickShareToggleDecision::Stop)
    );

    // 4. PlatformScreenshareProvider resolves Quick-Share monitor-only on X11/Windows AND
    //    monitor-only portal (allow_monitors: true, allow_windows: false) + saved token on Wayland.
    let selection = Arc::new(StdMutex::new(CaptureSelectionState {
        capture_targets: vec![
            CaptureTargetDescriptor {
                id: "monitor:0:DP-1".to_owned(),
                name: "DP-1".to_owned(),
                kind: CaptureTargetKind::Monitor,
                width: Some(2560),
                height: Some(1440),
            },
            CaptureTargetDescriptor {
                id: "monitor:1:HDMI-1".to_owned(),
                name: "HDMI-1".to_owned(),
                kind: CaptureTargetKind::Monitor,
                width: Some(1920),
                height: Some(1080),
            },
        ],
        capture_target_id: Some("monitor:1:HDMI-1".to_owned()),
        quick_share_monitor_only: true,
        quick_share_restore_token: Some("tok-wl-mon".to_owned()),
        ..Default::default()
    }));
    let (tok_tx, _tok_rx) = flume::bounded(4);
    let provider = PlatformScreenshareProvider::new(Arc::clone(&selection), tok_tx);

    // Direct multi-monitor host -> selects MonitorId with zero portal token.
    let (target_x11, tok_x11, is_qs_x11) = provider.resolve_video_target();
    assert!(is_qs_x11);
    assert_eq!(
        target_x11,
        ScreenCaptureTarget::MonitorId("monitor:1:HDMI-1".to_owned())
    );
    assert_eq!(tok_x11, None);

    // Wayland portal-only host -> monitor-only PortalPicker + persisted restore token.
    {
        let mut guard = lock_unpoisoned(&selection);
        guard.capture_targets = vec![CaptureTargetDescriptor {
            id: "xdg-portal-picker".to_owned(),
            name: "Wayland Portal Picker".to_owned(),
            kind: CaptureTargetKind::PortalPicker,
            width: None,
            height: None,
        }];
        guard.capture_target_id = None;
        guard.quick_share_monitor_only = true;
    }
    let (target_wl, tok_wl, is_qs_wl) = provider.resolve_video_target();
    assert!(is_qs_wl);
    assert_eq!(
        target_wl,
        ScreenCaptureTarget::PortalPicker {
            allow_monitors: true,
            allow_windows: false,
        }
    );
    assert_eq!(tok_wl.as_deref(), Some("tok-wl-mon"));

    // Stopping a screenshare (clear_portal_restore_token) NEVER wipes the persisted quick-share token.
    clear_portal_restore_token(&selection);
    assert_eq!(
        lock_unpoisoned(&selection)
            .quick_share_restore_token
            .as_deref(),
        Some("tok-wl-mon")
    );
}
