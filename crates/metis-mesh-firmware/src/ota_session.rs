//! Wi-Fi OTA session state shared between the wireless drain path and the main install loop.

use alloc::string::String;

use metis_mesh_core::ota::OtaManifest;

/// No `OtaDownloadReady` this long after Install: the Wi-Fi task is stuck behind another job
/// (Market sync, app updates, map tiles) or the request was lost.
pub const START_STALL_MS: u64 = 120_000;
/// No new image bytes this long once the stream started. Network reads already time out
/// after 30 s, so this only fires when something upstream stopped without reporting.
pub const STREAM_STALL_MS: u64 = 75_000;

/// Tracks a pending GitHub Releases update and in-flight Wi-Fi download.
#[derive(Default)]
pub struct OtaSession {
    /// Last successful check that reported a newer version (cleared on install start).
    pub pending: Option<OtaManifest>,
    /// True after `OtaDownload` is sent until Done/Error or install finishes.
    pub download_active: bool,
    /// Image byte count from `OtaDownloadDone` (size check after flash write).
    pub download_done_bytes: Option<u32>,
    /// Set by wireless drain on `OtaError` so the main loop drops an in-flight job.
    pub abort_install: bool,
    /// True once the Wi-Fi task fetched the signature and started the image stream.
    pub stream_started: bool,
    /// Render-loop time of the last sign of progress (request, stream start, new bytes).
    pub last_progress_ms: u64,
    /// Bytes the installer had accepted at `last_progress_ms`.
    pub last_progress_bytes: u32,
}

impl OtaSession {
    /// Forgets the download and tells the Wi-Fi task to stop streaming.
    pub fn clear_download(&mut self) {
        self.download_active = false;
        self.download_done_bytes = None;
        self.abort_install = false;
        self.stream_started = false;
        self.last_progress_bytes = 0;
        crate::wireless::cancel_ota_request();
    }

    /// Marks a fresh download request at `now_ms`.
    pub fn begin_download(&mut self, now_ms: u64) {
        self.download_active = true;
        self.download_done_bytes = None;
        self.abort_install = false;
        self.stream_started = false;
        self.last_progress_ms = now_ms;
        self.last_progress_bytes = 0;
    }

    /// Records installer progress; returns true when `bytes` moved since the last call.
    pub fn note_bytes(&mut self, bytes: u32, now_ms: u64) -> bool {
        if bytes != self.last_progress_bytes {
            self.last_progress_bytes = bytes;
            self.last_progress_ms = now_ms;
            true
        } else {
            false
        }
    }

    /// User-facing reason when the download has made no progress for too long.
    pub fn stall_reason(&self, now_ms: u64) -> Option<&'static str> {
        if !self.download_active || self.download_done_bytes.is_some() {
            return None;
        }
        let idle = now_ms.saturating_sub(self.last_progress_ms);
        if !self.stream_started && idle >= START_STALL_MS {
            Some("Download didn't start: Wi-Fi is busy with another download. Try again in a minute.")
        } else if self.stream_started && idle >= STREAM_STALL_MS {
            Some("Download stalled. Check Wi-Fi and try again. The current firmware is unchanged.")
        } else {
            None
        }
    }

    pub fn on_manifest(
        &mut self,
        manifest: OtaManifest,
        running_version: &str,
    ) -> OtaCheckResult {
        if manifest.is_newer_than(running_version) {
            let ver = manifest.version.clone();
            self.pending = Some(manifest);
            OtaCheckResult::UpdateAvailable(ver)
        } else {
            self.pending = None;
            OtaCheckResult::UpToDate
        }
    }
}

pub enum OtaCheckResult {
    UpToDate,
    UpdateAvailable(String),
}
