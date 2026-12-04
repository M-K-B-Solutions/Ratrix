//! Regression test ensuring `libwebrtc.a`'s uninitialized Linux `pipewire_stubs`
//! never shadow `libpipewire-0.3.so.0` when a binary links BOTH `ratrix-media` and
//! `ratrix-rtc` (`livekit` / `webrtc-sys`).

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

use std::sync::Arc;

use ratrix_media::{
    software_fallback_encoder, AppAudioCaptureSource, AppAudioTarget, HardwareCapabilities,
    PlatformAppAudioCapture, PlatformScreenCapture, ScreenCaptureSource, StaticHardwareProbe,
};
use ratrix_rtc::{
    create_rtc_bridge, run_rtc_actor, CallConnectionState, ChannelScreenshareProvider,
    LiveKitTransport, MatrixSdkSignalling, NullAudioDevice, ReqwestJwtExchanger, RtcActorOptions,
    RtcCommand, RtcState,
};

/// Keeps `LiveKitTransport` (and therefore `livekit` -> `libwebrtc` -> `webrtc-sys` -> `libwebrtc.a`)
/// reachable in this test binary so the linker cannot dead-strip `libwebrtc_sys.rlib`.
async fn exercise_rtc_actor_with_livekit_transport() {
    let caps = HardwareCapabilities {
        gpus: vec![],
        encoders: vec![software_fallback_encoder()],
        ..Default::default()
    };
    assert_eq!(
        RtcState::new(caps.clone()).connection,
        CallConnectionState::Idle
    );

    let (bridge, endpoints) = create_rtc_bridge();
    let backend = Arc::new(ratrix_core::MatrixSdkBackend::new());
    let signalling = Arc::new(MatrixSdkSignalling::new(backend).expect("signalling"));
    let jwt = Arc::new(ReqwestJwtExchanger::new().expect("jwt exchanger"));
    let transport = Arc::new(LiveKitTransport);
    let audio = Arc::new(NullAudioDevice);
    let probe = Arc::new(StaticHardwareProbe(caps));
    let opts = RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default()));

    let handle = tokio::spawn(run_rtc_actor(
        endpoints, signalling, jwt, transport, audio, probe, opts,
    ));
    bridge.send(RtcCommand::Shutdown);
    handle.await.expect("RTC actor shutdown cleanly");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pipewire_init_and_target_discovery_resolve_dynamically_alongside_libwebrtc() {
    // Force `libwebrtc.a` (`LiveKitTransport`) to remain linked in this exact executable.
    exercise_rtc_actor_with_livekit_transport().await;

    // Previously crashed with SIGSEGV at 0x0000000000000000 when `pw_init` resolved to
    // `libwebrtc.a(pipewire_stubs.o)`'s uninitialized `_ZL11pw_init_ptr`.
    ratrix_media::linux::ensure_pipewire_init();
    ratrix_media::linux::ensure_pipewire_init();

    let screen_targets = PlatformScreenCapture
        .list_targets()
        .await
        .expect("Linux screen target discovery should succeed");
    assert!(
        !screen_targets.is_empty(),
        "Wayland portal picker capture target must be advertised"
    );

    let audio_targets = PlatformAppAudioCapture
        .list_targets()
        .await
        .expect("Linux PipeWire audio target discovery should succeed");
    assert!(
        audio_targets
            .iter()
            .any(|t| matches!(t.target, AppAudioTarget::SystemLoopback)),
        "PipeWire audio discovery must always include SystemLoopback"
    );
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn windows_media_and_livekit_rtc_link_cleanly() {
    exercise_rtc_actor_with_livekit_transport().await;
    let _ = PlatformScreenCapture.list_targets().await;
    let audio_targets = PlatformAppAudioCapture
        .list_targets()
        .await
        .expect("Windows WASAPI audio target discovery should succeed");
    assert!(audio_targets
        .iter()
        .any(|t| matches!(t.target, AppAudioTarget::SystemLoopback)));
}
