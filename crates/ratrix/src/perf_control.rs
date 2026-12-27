//! Opt-in background JSONL control-file tailer (`RATRIX_PERF_CONTROL_FILE`).
//!
//! Completely inactive (spawns zero tasks and touches zero files) unless `RATRIX_PERF_CONTROL_FILE`
//! is set to a non-empty path in the process environment. Runs exclusively on the background
//! Tokio runtime and forwards decoded [`PerfControlCommand`]s to GPUI over a bounded `flume`
//! channel so the foreground UI thread never performs disk I/O.

use std::{
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};

use ratrix_ui::{parse_perf_control_line, PerfControlCommand, PERF_CONTROL_CHANNEL_CAPACITY};
use tokio::task::JoinHandle;

/// Environment variable activating the opt-in JSONL perf automation control bridge.
pub const PERF_CONTROL_FILE_ENV: &str = "RATRIX_PERF_CONTROL_FILE";

/// Polling interval for newly appended lines in `RATRIX_PERF_CONTROL_FILE`.
pub const PERF_CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Incremental byte-offset JSONL reader that buffers incomplete trailing lines, resets cleanly
/// on file truncation, and ignores malformed JSON lines with a warning log.
pub struct PerfControlTailer {
    path: PathBuf,
    offset: u64,
    partial: String,
}

impl PerfControlTailer {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: String::new(),
        }
    }

    #[inline]
    #[cfg(test)]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads any newly appended complete `\n`-terminated JSONL lines and returns valid commands.
    pub fn poll_commands(&mut self) -> Vec<PerfControlCommand> {
        let meta = match std::fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(_) => return Vec::new(),
        };
        let len = meta.len();
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return Vec::new();
        }

        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) => {
                tracing::debug!(
                    path = %self.path.display(),
                    %err,
                    "Unable to open {PERF_CONTROL_FILE_ENV} on poll"
                );
                return Vec::new();
            }
        };
        if let Err(err) = file.seek(SeekFrom::Start(self.offset)) {
            tracing::warn!(
                path = %self.path.display(),
                offset = self.offset,
                %err,
                "Failed seeking {PERF_CONTROL_FILE_ENV}"
            );
            return Vec::new();
        }

        let mut buf = Vec::new();
        match file.read_to_end(&mut buf) {
            Ok(0) => return Vec::new(),
            Ok(read_bytes) => {
                self.offset = self.offset.saturating_add(read_bytes as u64);
            }
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "Failed reading {PERF_CONTROL_FILE_ENV}"
                );
                return Vec::new();
            }
        }

        self.partial.push_str(&String::from_utf8_lossy(&buf));

        let mut commands = Vec::new();
        while let Some(newline_pos) = self.partial.find('\n') {
            let raw_line: String = self.partial.drain(..=newline_pos).collect();
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match parse_perf_control_line(trimmed) {
                Ok(cmd) => commands.push(cmd),
                Err(err) => {
                    tracing::warn!(
                        path = %self.path.display(),
                        %err,
                        "Ignoring malformed JSONL line in {PERF_CONTROL_FILE_ENV}"
                    );
                }
            }
        }
        commands
    }
}

/// Spawns the background control-file poller ONLY when `RATRIX_PERF_CONTROL_FILE` is set and
/// non-empty. Returns `None` (zero tasks spawned) when unset.
pub fn start_perf_control_poller_from_env(
    bg_runtime: &tokio::runtime::Runtime,
) -> Option<(flume::Receiver<PerfControlCommand>, JoinHandle<()>)> {
    let raw = std::env::var_os(PERF_CONTROL_FILE_ENV)?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    tracing::info!(
        path = %path.display(),
        poll_interval_ms = PERF_CONTROL_POLL_INTERVAL.as_millis() as u64,
        "Starting opt-in {PERF_CONTROL_FILE_ENV} automation control poller"
    );
    Some(start_perf_control_poller_for_path(bg_runtime, path))
}

fn start_perf_control_poller_for_path(
    bg_runtime: &tokio::runtime::Runtime,
    path: PathBuf,
) -> (flume::Receiver<PerfControlCommand>, JoinHandle<()>) {
    let (tx, rx) = flume::bounded::<PerfControlCommand>(PERF_CONTROL_CHANNEL_CAPACITY);
    let handle = bg_runtime.spawn(async move {
        let mut tailer = PerfControlTailer::new(path);
        let mut ticker = tokio::time::interval(PERF_CONTROL_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;
            if tx.is_disconnected() {
                break;
            }
            let commands = tailer.poll_commands();
            for cmd in commands {
                tracing::info!(?cmd, path = %tailer.path().display(), "Dispatching perf control command");
                if tx.send_async(cmd).await.is_err() {
                    return;
                }
            }
        }
    });
    (rx, handle)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn tailer_tracks_offsets_buffers_partial_lines_skips_malformed_and_handles_truncation() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("control.jsonl");
        let mut tailer = PerfControlTailer::new(path.clone());

        // Missing file before controller creates it is a clean no-op.
        assert!(tailer.poll_commands().is_empty());
        assert_eq!(tailer.offset(), 0);

        // Append valid line + invalid line + partial trailing line (no newline yet).
        {
            let mut f = File::create(&path).expect("create");
            f.write_all(
                b"{\"cmd\":\"select_room\",\"room_id\":\"!r1:hs\"}\n\
                  {malformed json\n\
                  \n\
                  {\"cmd\":\"join_ca",
            )
            .expect("write chunk 1");
        }
        let batch1 = tailer.poll_commands();
        assert_eq!(
            batch1,
            vec![PerfControlCommand::SelectRoom {
                room_id: "!r1:hs".to_owned(),
            }]
        );
        let offset_after_1 = tailer.offset();
        assert!(offset_after_1 > 0);

        // Re-polling with no new bytes advances nothing and emits nothing.
        assert!(tailer.poll_commands().is_empty());
        assert_eq!(tailer.offset(), offset_after_1);

        // Finish the partial line + append CRLF command + unknown command.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("append");
            f.write_all(
                b"ll\",\"room_id\":\"!r1:hs\"}\n\
                  {\"cmd\":\"unknown_cmd\"}\r\n\
                  {\"cmd\":\"hide_to_tray\"}\r\n",
            )
            .expect("write chunk 2");
        }
        let batch2 = tailer.poll_commands();
        assert_eq!(
            batch2,
            vec![
                PerfControlCommand::JoinCall {
                    room_id: "!r1:hs".to_owned(),
                },
                PerfControlCommand::HideToTray,
            ]
        );
        assert!(tailer.offset() > offset_after_1);

        // Truncate/rewrite file with shorter content: tailer resets offset to 0 and reads new line.
        std::fs::write(&path, b"{\"cmd\":\"quit\"}\n").expect("truncate rewrite");
        let batch3 = tailer.poll_commands();
        assert_eq!(batch3, vec![PerfControlCommand::Quit]);
        assert_eq!(tailer.offset(), "{\"cmd\":\"quit\"}\n".len() as u64);
    }
}
