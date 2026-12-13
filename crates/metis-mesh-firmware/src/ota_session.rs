//! Wi-Fi OTA session state shared between the wireless drain path and the main install loop.

use alloc::string::String;

use metis_mesh_core::ota::OtaManifest;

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
}

impl OtaSession {
    pub fn clear_download(&mut self) {
        self.download_active = false;
        self.download_done_bytes = None;
        self.abort_install = false;
        crate::wireless::clear_ota_install_start();
        while crate::wireless::OTA_CHUNKS.try_receive().is_ok() {}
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
