//! Bounded `flume` bridge and UI status types for the background self-updater.

/// Live state of an in-app signed update download and verification workflow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateDownloadStage {
    #[default]
    Idle,
    FetchingManifest,
    Downloading {
        asset_name: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        bytes_per_sec: Option<u64>,
        eta_secs: Option<u64>,
    },
    VerifyingSignature,
    VerifyingChecksum,
    ReadyToApply {
        asset_name: String,
        verified_sha256_prefix: String,
        action_label: String,
    },
    Applying,
    InstalledPendingRestart {
        version: String,
    },
    Failed {
        message: String,
    },
}

/// Update status snapshot pushed from `ratrix`'s background updater into `ratrix-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateUiStatus {
    pub current_version: String,
    pub install_method_label: String,
    pub update_command: String,
    pub auto_check_updates: bool,
    pub checking: bool,
    pub available_version: Option<String>,
    pub release_url: Option<String>,
    pub last_check_error: Option<String>,
    pub supports_in_app_download: bool,
    pub download_stage: UpdateDownloadStage,
}

impl Default for UpdateUiStatus {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            install_method_label: "Standalone Binary".to_owned(),
            update_command:
                "curl -fsSL https://raw.githubusercontent.com/M-K-B-Solutions/Ratrix/main/assets/linux/install.sh | bash"
                    .to_owned(),
            auto_check_updates: true,
            checking: false,
            available_version: None,
            release_url: None,
            last_check_error: None,
            supports_in_app_download: false,
            download_stage: UpdateDownloadStage::Idle,
        }
    }
}

/// Commands dispatched from `ratrix-ui` to `ratrix`'s background updater actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateUiCommand {
    CheckNow,
    SetAutoCheck(bool),
    LaunchTerminalUpdate,
    StartInAppDownload,
    CancelInAppDownload,
    ApplyDownloadedUpdate,
    RestartNow,
    MarkWhatsNewSeen { version: String },
}

/// Events emitted by `ratrix`'s background updater actor into `ratrix-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateUiEvent {
    StatusUpdated(Box<UpdateUiStatus>),
    TerminalLaunchResult { launched: bool, command: String },
    RequestAppQuit,
}

/// Bounded `flume` bridge between `ratrix`'s background updater and `ratrix-ui`.
#[derive(Clone)]
pub struct UpdateUiBridge {
    pub cmd_tx: flume::Sender<UpdateUiCommand>,
    pub evt_rx: flume::Receiver<UpdateUiEvent>,
}
