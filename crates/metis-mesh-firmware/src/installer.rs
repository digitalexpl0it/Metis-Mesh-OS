//! Firmware installer: installs a signed `FIRMWARE/UPDATE.BIN` from the microSD card into the
//! inactive OTA slot, then boots it on trial. See `metis_mesh_core::ota` for the format and
//! the decision logic; this file does the flash and SD I/O.
//!
//! # Flow
//!
//! 1. **Verify** (no flash writes): stream the image from the card through SHA-256, then check
//!    the `UPDATE.SIG` signature against [`FIRMWARE_PUBLIC_KEY`].
//! 2. **Write**: for each 4 KiB frame, read it from the card, erase the matching sector of the
//!    inactive slot, program it, and hash what was written. A digest mismatch with step 1
//!    means the card changed, and the install stops.
//! 3. **Read back**: hash the programmed flash and compare with the signed digest.
//! 4. **Commit**: write the install boot record first, then the otadata entry (state NEW). The
//!    device then restarts into the new slot.
//!
//! Steps 2 and 3 run one frame per main-loop tick, so the UI stays responsive and shows
//! progress. Nothing is committed until the whole image has passed.
//!
//! # Trial and rollback
//!
//! The new image runs as a trial. The boot record counts boots that never reach the lock
//! screen. After [`MAX_BOOT_ATTEMPTS`] of those, the next boot writes a VALID entry for the
//! previous slot and restarts into it, with a notice. Once the lock screen is reached,
//! [`confirm_trial`] marks the new image VALID.

use alloc::vec::Vec;

use esp_println::println;
use metis_mesh_core::flash_kv::FlashIo;
use metis_mesh_core::ota::{
    check_image_len, next_seq_for_slot, parse_sig_file, sector_for_new_entry, verify_firmware,
    BootChoice, BootRecord, ImageHasher, Notice, OtaEntry, OtaState, ESP_IMAGE_MAGIC,
    MAX_BOOT_ATTEMPTS, SIG_FILE_LEN,
};

use crate::sd::{SdError, SdService};
use crate::storage::{self, BootRecordLoad, InternalFlash, OTA_SLOT_OFFSETS};

/// Folder on the microSD card that holds the firmware image and its signature.
pub const DIR_FIRMWARE: &str = "FIRMWARE";
/// Image and signature paths (8.3 names, see `sd.rs`).
pub const IMAGE_PATH: &str = "FIRMWARE/UPDATE.BIN";
pub const SIG_PATH: &str = "FIRMWARE/UPDATE.SIG";
const IMAGE_NAME: &str = "UPDATE.BIN";
const SIG_NAME: &str = "UPDATE.SIG";

/// Ed25519 public key that signed firmware must verify against. `None` refuses every install
/// until a key is provisioned. Generate the key pair with `sign-firmware keygen` (see the
/// `metis-mesh-tools` crate) and paste the printed value here. Keep the secret **outside**
/// the git tree; release builds sign `UPDATE.BIN` with that secret.
pub const FIRMWARE_PUBLIC_KEY: Option<[u8; 32]> = Some([
    0xc7, 0xba, 0x2c, 0x49, 0x71, 0xce, 0x74, 0x03, 0xa9, 0x79, 0x6b, 0xbc, 0xaf, 0x9e, 0xd3,
    0xe5, 0x43, 0xca, 0x7b, 0xf0, 0xc8, 0xde, 0xa2, 0xbe, 0x79, 0xe0, 0x56, 0xac, 0x00, 0xf6,
    0xe2, 0x83,
]);

/// Copy and erase unit. Matches the flash sector size, so each frame is one erase.
const FRAME: usize = 4096;
/// otadata label for entries written by this firmware (informational only).
const LABEL: [u8; 20] = *b"metis-mesh-os\0\0\0\0\0\0\0";

/// Why an install stopped. Every variant except `Card` and `SourceChanged` happens before the
/// first flash write or leaves the current firmware untouched, and the message says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallFailure {
    NoCard,
    NoPublicKey,
    NoImage,
    NoSignature,
    BadSignatureFile,
    BadImageSize,
    NotFirmware,
    BadSignature,
    /// A new firmware is still being confirmed. Installing now would discard the rollback target.
    TrialPending,
    /// The install record could not be read, so installs are blocked for safety.
    BootRecordUnreadable,
    SourceChanged,
    FlashWrite,
    FlashVerify,
    Storage,
    Card,
    Internal,
}

impl InstallFailure {
    /// Text for the settings screen and the toast.
    pub fn message(self) -> &'static str {
        match self {
            Self::NoCard => "Insert the microSD card to install firmware.",
            Self::NoPublicKey => "This build has no firmware signing key, so installs are off.",
            Self::NoImage => "No firmware found. Copy update.bin to FIRMWARE on the card.",
            Self::NoSignature => "No signature found. Copy update.sig next to update.bin.",
            Self::BadSignatureFile => "update.sig is damaged or from another tool version.",
            Self::BadImageSize => "update.bin is too small or bigger than the 5 MB app slot.",
            Self::NotFirmware => "update.bin does not look like ESP firmware. Nothing installed.",
            Self::BadSignature => "Signature check failed. Nothing was installed.",
            Self::TrialPending => "A new firmware is still being confirmed. Restart when it reaches the lock screen.",
            Self::BootRecordUnreadable => "Firmware state could not be read. Installs are off until restart.",
            Self::SourceChanged => "update.bin changed during install. Nothing was started; try again.",
            Self::FlashWrite => "Writing to flash failed. The current firmware is unchanged.",
            Self::FlashVerify => "Flash check did not match the signed image. The current firmware is unchanged.",
            Self::Storage => "Could not update the boot records. The current firmware is unchanged.",
            Self::Card => "The microSD card stopped responding. Re-insert it and try again.",
            Self::Internal => "Internal error during install. The current firmware is unchanged.",
        }
    }
}

/// What the boot path decided, kept for the rest of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootState {
    /// The slot the bootloader ran (and the entry it used).
    pub choice: BootChoice,
    /// Sequence number of a firmware on trial that has not reached the lock screen yet.
    pub trial_seq: Option<u32>,
    /// Shown once to the user, then cleared from the boot record.
    pub notice: Notice,
    /// Why installs are blocked for this session, if they are.
    pub install_blocker: Option<InstallFailure>,
}

impl BootState {
    fn plain(choice: BootChoice, notice: Notice) -> Self {
        Self {
            choice,
            trial_seq: None,
            notice,
            install_blocker: None,
        }
    }
}

/// Result of [`evaluate_boot`].
pub enum BootAction {
    Continue(BootState),
    /// A rollback entry was written. The caller must restart so the bootloader picks it up.
    RebootAfterRollback,
}

/// Runs once at boot, before the first frame. Reads the boot choice and the install record,
/// starts or cancels trials, and rolls back a trial that keeps failing.
pub fn evaluate_boot(flash: &mut InternalFlash) -> BootAction {
    let choice = match storage::read_boot_choice(flash) {
        Ok(choice) => choice,
        Err(e) => {
            println!("ota: otadata unreadable ({e:?}); installs are off this boot");
            return BootAction::Continue(BootState {
                choice: BootChoice {
                    slot: 0,
                    seq: 0,
                    state: OtaState::Undefined,
                    sector: None,
                },
                trial_seq: None,
                notice: Notice::None,
                install_blocker: Some(InstallFailure::Storage),
            });
        }
    };
    println!(
        "ota: running slot {} (seq {}, state {:?})",
        choice.slot, choice.seq, choice.state
    );

    let mut record = match storage::load_boot_record(flash) {
        BootRecordLoad::Unreadable => {
            return BootAction::Continue(BootState {
                choice,
                trial_seq: None,
                notice: Notice::None,
                install_blocker: Some(InstallFailure::BootRecordUnreadable),
            });
        }
        BootRecordLoad::Absent => {
            return BootAction::Continue(BootState::plain(choice, Notice::None));
        }
        BootRecordLoad::Loaded(record) => record,
    };
    let notice = record.notice;

    if record.pending_seq != 0 && record.pending_seq == choice.seq {
        // This boot runs a firmware that has not reached the lock screen yet.
        if record.attempts >= MAX_BOOT_ATTEMPTS {
            match rollback(flash, &choice) {
                Ok(()) => {
                    println!("ota: seq {} never reached the lock screen; rolling back", choice.seq);
                    return BootAction::RebootAfterRollback;
                }
                // Keep trying the trial; the attempt count stays high, so the next boot retries.
                Err(e) => println!("ota: rollback failed ({e:?}); staying on the trial"),
            }
        }
        record.attempts = record.attempts.saturating_add(1);
        if let Err(e) = storage::save_boot_record(flash, &record) {
            println!("ota: could not record trial attempt ({e:?})");
        }
        println!(
            "ota: trial boot {} of {} for seq {}",
            record.attempts, MAX_BOOT_ATTEMPTS, choice.seq
        );
        return BootAction::Continue(BootState {
            choice,
            trial_seq: Some(choice.seq),
            notice,
            install_blocker: Some(InstallFailure::TrialPending),
        });
    }

    // A pending marker that does not match the running entry is stale: power was lost after the
    // install record was written but before the otadata entry, or during confirmation. The
    // bootloader is not running the trialled image, so the marker is dropped.
    let stale = record.pending_seq != 0;
    if stale {
        println!("ota: clearing stale install record (seq {})", record.pending_seq);
    }
    if stale || notice != Notice::None {
        let cleared = BootRecord::EMPTY;
        if let Err(e) = storage::save_boot_record(flash, &cleared) {
            println!("ota: could not clear install record ({e:?})");
        }
    }
    BootAction::Continue(BootState::plain(choice, notice))
}

/// Points the bootloader at the slot that ran before the trial, then records the notice.
fn rollback(flash: &mut InternalFlash, choice: &BootChoice) -> Result<(), InstallFailure> {
    let previous = other_slot(choice.slot);
    let seq = next_seq_for_slot(choice.seq, previous).ok_or(InstallFailure::Internal)?;
    let entry = OtaEntry {
        seq,
        label: LABEL,
        state: OtaState::Valid,
    };
    storage::write_otadata_entry(flash, sector_for_new_entry(choice), &entry)
        .map_err(|_| InstallFailure::Storage)?;
    let record = BootRecord {
        pending_seq: 0,
        attempts: 0,
        notice: Notice::RolledBack,
    };
    storage::save_boot_record(flash, &record).map_err(|_| InstallFailure::Storage)
}

/// Marks the trialled firmware VALID once it has reached the lock screen, and clears the
/// trial. Rewrites the **same** otadata sector with the same `seq` and state VALID (ESP-IDF
/// `mark_app_valid` shape). A power cut mid-write leaves the previous copy or a torn sector;
/// the other sector still holds the prior Valid entry for rollback.
pub fn confirm_trial(flash: &mut InternalFlash, choice: &BootChoice) -> Result<(), InstallFailure> {
    let sector = choice.sector.ok_or(InstallFailure::Internal)?;
    let entry = OtaEntry {
        seq: choice.seq,
        label: LABEL,
        state: OtaState::Valid,
    };
    storage::write_otadata_entry(flash, sector, &entry).map_err(|_| InstallFailure::Storage)?;
    storage::save_boot_record(flash, &BootRecord::EMPTY).map_err(|_| InstallFailure::Storage)?;
    println!(
        "ota: firmware seq {} slot {} confirmed (sector {})",
        choice.seq, choice.slot, sector
    );
    Ok(())
}

fn other_slot(slot: u8) -> u8 {
    if slot == 0 {
        1
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Verify,
    Write,
    ReadBack,
    Commit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageSource {
    /// Hash then re-read from microSD.
    Sd,
    /// Single-pass: chunks arrive from Wi-Fi into Write, then ReadBack.
    Wifi,
}

/// Outcome of one [`Install::step`].
pub enum Step {
    /// Still working. Progress is 0..=99.
    Working(u8),
    /// Committed. The caller must restart the device now.
    Installed,
    Failed(InstallFailure),
}

/// One install in progress. Created by [`Install::start`] / [`Install::start_wifi`] and
/// advanced by [`Install::step`] (SD) or [`Install::push_wifi_chunk`] + [`Install::step_flash`].
pub struct Install {
    public_key: [u8; 32],
    phase: Phase,
    source: ImageSource,
    offset: u32,
    len: u32,
    signature: [u8; 64],
    digest: [u8; 32],
    hasher: ImageHasher,
    target: u8,
    choice: BootChoice,
    new_seq: u32,
    buf: Vec<u8>,
    /// Bytes already staged in `buf` for the current Wi-Fi write frame.
    wifi_fill: usize,
}

impl Install {
    /// Checks the card, the signature file, and the target before any work starts. Reads only
    /// small metadata, so a missing or wrong file fails here.
    pub fn start(sd: &mut SdService<'_, '_>, boot: &BootState) -> Result<Self, InstallFailure> {
        if let Some(blocker) = boot.install_blocker {
            return Err(blocker);
        }
        let public_key = FIRMWARE_PUBLIC_KEY.ok_or(InstallFailure::NoPublicKey)?;
        if !sd.is_mounted() {
            return Err(InstallFailure::NoCard);
        }

        let len = find_size(sd, IMAGE_NAME)
            .map_err(sd_failure)?
            .ok_or(InstallFailure::NoImage)?;
        check_image_len(len).map_err(|_| InstallFailure::BadImageSize)?;

        let sig_len = find_size(sd, SIG_NAME)
            .map_err(sd_failure)?
            .ok_or(InstallFailure::NoSignature)?;
        if sig_len as usize != SIG_FILE_LEN {
            return Err(InstallFailure::BadSignatureFile);
        }
        let sig_bytes = sd
            .read_file(SIG_PATH)
            .map_err(sd_failure)?
            .ok_or(InstallFailure::NoSignature)?;
        let signature = parse_sig_file(&sig_bytes).map_err(|_| InstallFailure::BadSignatureFile)?;

        let target = other_slot(boot.choice.slot);
        let new_seq =
            next_seq_for_slot(boot.choice.seq, target).ok_or(InstallFailure::Internal)?;
        println!(
            "ota: install {len} bytes into slot {target} as seq {new_seq} (running slot {})",
            boot.choice.slot
        );

        Ok(Self {
            public_key,
            phase: Phase::Verify,
            source: ImageSource::Sd,
            offset: 0,
            len,
            signature,
            digest: [0; 32],
            hasher: ImageHasher::new(),
            target,
            choice: boot.choice,
            new_seq,
            buf: alloc::vec![0u8; FRAME],
            wifi_fill: 0,
        })
    }

    /// Starts a Wi-Fi OTA install. Signature bytes are the full `UPDATE.SIG` file.
    /// Image bytes arrive later via [`Install::push_wifi_chunk`].
    pub fn start_wifi(
        boot: &BootState,
        len: u32,
        sig_file: &[u8],
    ) -> Result<Self, InstallFailure> {
        if let Some(blocker) = boot.install_blocker {
            return Err(blocker);
        }
        let public_key = FIRMWARE_PUBLIC_KEY.ok_or(InstallFailure::NoPublicKey)?;
        check_image_len(len).map_err(|_| InstallFailure::BadImageSize)?;
        let signature = parse_sig_file(sig_file).map_err(|_| InstallFailure::BadSignatureFile)?;
        let target = other_slot(boot.choice.slot);
        let new_seq =
            next_seq_for_slot(boot.choice.seq, target).ok_or(InstallFailure::Internal)?;
        println!(
            "ota: wifi install {len} bytes into slot {target} as seq {new_seq} (running slot {})",
            boot.choice.slot
        );
        Ok(Self {
            public_key,
            phase: Phase::Write,
            source: ImageSource::Wifi,
            offset: 0,
            len,
            signature,
            digest: [0; 32],
            hasher: ImageHasher::new(),
            target,
            choice: boot.choice,
            new_seq,
            buf: alloc::vec![0u8; FRAME],
            wifi_fill: 0,
        })
    }

    /// Feeds one image chunk from the Wi-Fi stream (single-pass write + hash).
    pub fn push_wifi_chunk(
        &mut self,
        flash: &mut InternalFlash,
        chunk: &[u8],
    ) -> Result<Step, InstallFailure> {
        if self.source != ImageSource::Wifi || self.phase != Phase::Write {
            return Err(InstallFailure::Internal);
        }
        if chunk.is_empty() {
            return Ok(Step::Working(self.percent()));
        }
        let remaining = (self.len as usize)
            .saturating_sub(self.offset as usize)
            .saturating_sub(self.wifi_fill);
        if chunk.len() > remaining {
            return Err(InstallFailure::SourceChanged);
        }
        if self.offset == 0 && self.wifi_fill == 0 && chunk[0] != ESP_IMAGE_MAGIC {
            return Err(InstallFailure::NotFirmware);
        }

        let mut pos = 0usize;
        while pos < chunk.len() {
            let need = self.frame_len().saturating_sub(self.wifi_fill);
            let take = core::cmp::min(need, chunk.len() - pos);
            self.buf[self.wifi_fill..self.wifi_fill + take]
                .copy_from_slice(&chunk[pos..pos + take]);
            self.wifi_fill += take;
            pos += take;
            let frame_need = self.frame_len();
            if self.wifi_fill < frame_need {
                continue;
            }
            let n = frame_need;
            let padded = pad4(n);
            self.buf[n..padded].fill(0xFF);
            let addr = self.slot_base() + self.offset;
            flash
                .erase_sector(addr)
                .map_err(|_| InstallFailure::FlashWrite)?;
            flash
                .write(addr, &self.buf[..padded])
                .map_err(|_| InstallFailure::FlashWrite)?;
            self.hasher.update(&self.buf[..n]);
            self.offset += n as u32;
            self.wifi_fill = 0;
            if self.offset == self.len {
                let (digest, _) = core::mem::take(&mut self.hasher).finish();
                if !verify_firmware(&self.public_key, self.len, &digest, &self.signature) {
                    return Err(InstallFailure::BadSignature);
                }
                self.digest = digest;
                println!("ota: wifi signature verified after write");
                self.begin_phase(Phase::ReadBack);
                return Ok(Step::Working(self.percent()));
            }
        }
        Ok(Step::Working(self.percent()))
    }

    /// Advances SD installs, or Wi-Fi ReadBack / Commit after the stream finishes.
    pub fn step(&mut self, sd: &mut SdService<'_, '_>, flash: &mut InternalFlash) -> Step {
        if self.source == ImageSource::Wifi && self.phase == Phase::Write {
            return Step::Working(self.percent());
        }
        let result = match self.phase {
            Phase::Verify => {
                if self.source != ImageSource::Sd {
                    return Step::Failed(InstallFailure::Internal);
                }
                self.verify_frame(sd).map(|()| false)
            }
            Phase::Write => {
                if self.source != ImageSource::Sd {
                    return Step::Failed(InstallFailure::Internal);
                }
                self.write_frame(sd, flash).map(|()| false)
            }
            Phase::ReadBack => self.read_back_frame(flash).map(|()| false),
            Phase::Commit => self.commit(flash).map(|()| true),
        };
        match result {
            Ok(false) => Step::Working(self.percent()),
            Ok(true) => Step::Installed,
            Err(failure) => {
                println!("ota: install stopped ({failure:?})");
                Step::Failed(failure)
            }
        }
    }

    /// True when this job is waiting on Wi-Fi image chunks.
    pub fn needs_wifi_chunks(&self) -> bool {
        self.source == ImageSource::Wifi && self.phase == Phase::Write
    }

    /// True when Wi-Fi write finished and flash verify/commit should run on the main loop.
    pub fn needs_flash_steps(&self) -> bool {
        self.source == ImageSource::Wifi
            && matches!(self.phase, Phase::ReadBack | Phase::Commit)
    }

    /// Size of the signed image being installed.
    pub fn image_len(&self) -> u32 {
        self.len
    }

    /// Bytes accepted from the Wi-Fi stream so far (written + buffered toward the next frame).
    pub fn wifi_bytes_received(&self) -> u32 {
        self.offset.saturating_add(self.wifi_fill as u32)
    }

    /// After `OtaDownloadDone` with an empty chunk queue: fail if the installer saw fewer
    /// bytes than the signed image (stuck progress / silent reboot-to-old-slot failure mode).
    pub fn finish_wifi_stream(&mut self, bytes_written: u32) -> Result<Step, InstallFailure> {
        if self.source != ImageSource::Wifi || self.phase != Phase::Write {
            return Ok(Step::Working(self.percent()));
        }
        if bytes_written != self.len || self.wifi_bytes_received() != self.len {
            println!(
                "ota: wifi stream incomplete (http {bytes_written}, got {}, want {})",
                self.wifi_bytes_received(),
                self.len
            );
            return Err(InstallFailure::SourceChanged);
        }
        // Frame boundary complete — `push_wifi_chunk` already moved to ReadBack when
        // `offset == len`; if we are still in Write with a full byte count, that is a bug.
        if self.wifi_fill != 0 {
            return Err(InstallFailure::Internal);
        }
        Ok(Step::Working(self.percent()))
    }

    /// Advances ReadBack / Commit without touching the SD card (Wi-Fi path).
    pub fn step_flash(&mut self, flash: &mut InternalFlash) -> Step {
        if self.source != ImageSource::Wifi {
            return Step::Failed(InstallFailure::Internal);
        }
        let result = match self.phase {
            Phase::ReadBack => self.read_back_frame(flash).map(|()| false),
            Phase::Commit => self.commit(flash).map(|()| true),
            _ => return Step::Working(self.percent()),
        };
        match result {
            Ok(false) => Step::Working(self.percent()),
            Ok(true) => Step::Installed,
            Err(failure) => {
                println!("ota: install stopped ({failure:?})");
                Step::Failed(failure)
            }
        }
    }

    fn frame_len(&self) -> usize {
        core::cmp::min(FRAME as u32, self.len - self.offset) as usize
    }

    fn slot_base(&self) -> u32 {
        OTA_SLOT_OFFSETS[usize::from(self.target)]
    }

    fn begin_phase(&mut self, phase: Phase) {
        self.phase = phase;
        self.offset = 0;
        self.hasher = ImageHasher::new();
    }

    fn verify_frame(&mut self, sd: &mut SdService<'_, '_>) -> Result<(), InstallFailure> {
        let n = self.frame_len();
        let read = sd
            .read_at(IMAGE_PATH, self.offset, &mut self.buf[..n])
            .map_err(sd_failure)?;
        if read != n {
            return Err(InstallFailure::SourceChanged);
        }
        if self.offset == 0 && self.buf[0] != ESP_IMAGE_MAGIC {
            return Err(InstallFailure::NotFirmware);
        }
        self.hasher.update(&self.buf[..n]);
        self.offset += n as u32;
        if self.offset == self.len {
            let (digest, _) = core::mem::take(&mut self.hasher).finish();
            if !verify_firmware(&self.public_key, self.len, &digest, &self.signature) {
                return Err(InstallFailure::BadSignature);
            }
            println!("ota: signature verified");
            self.digest = digest;
            self.begin_phase(Phase::Write);
        }
        Ok(())
    }

    fn write_frame(
        &mut self,
        sd: &mut SdService<'_, '_>,
        flash: &mut InternalFlash,
    ) -> Result<(), InstallFailure> {
        let n = self.frame_len();
        let read = sd
            .read_at(IMAGE_PATH, self.offset, &mut self.buf[..n])
            .map_err(sd_failure)?;
        if read != n {
            return Err(InstallFailure::SourceChanged);
        }
        // Flash programs whole words, so pad the last frame with erased (0xFF) bytes.
        let padded = pad4(n);
        self.buf[n..padded].fill(0xFF);

        let addr = self.slot_base() + self.offset;
        flash.erase_sector(addr).map_err(|_| InstallFailure::FlashWrite)?;
        flash
            .write(addr, &self.buf[..padded])
            .map_err(|_| InstallFailure::FlashWrite)?;

        self.hasher.update(&self.buf[..n]);
        self.offset += n as u32;
        if self.offset == self.len {
            let (digest, _) = core::mem::take(&mut self.hasher).finish();
            // The card must still hold exactly the image that was signed.
            if digest != self.digest {
                return Err(InstallFailure::SourceChanged);
            }
            self.begin_phase(Phase::ReadBack);
        }
        Ok(())
    }

    fn read_back_frame(&mut self, flash: &mut InternalFlash) -> Result<(), InstallFailure> {
        let n = self.frame_len();
        let padded = pad4(n);
        let addr = self.slot_base() + self.offset;
        flash
            .read(addr, &mut self.buf[..padded])
            .map_err(|_| InstallFailure::FlashVerify)?;

        self.hasher.update(&self.buf[..n]);
        self.offset += n as u32;
        if self.offset == self.len {
            let (digest, _) = core::mem::take(&mut self.hasher).finish();
            if digest != self.digest {
                return Err(InstallFailure::FlashVerify);
            }
            self.begin_phase(Phase::Commit);
        }
        Ok(())
    }

    /// Record first, then the otadata entry. If power is cut between them, the old entry still
    /// boots and the stale record is cleared at the next boot.
    ///
    /// Commits as [`OtaState::Valid`] (not `New`): espflash's bootloader may treat `New` /
    /// `PendingVerify` as auto-rollback candidates before our lock-screen confirm runs, which
    /// left devices on the previous slot after a "successful" Wi-Fi install. App-level trial
    /// still uses [`BootRecord::pending_seq`].
    fn commit(&mut self, flash: &mut InternalFlash) -> Result<(), InstallFailure> {
        let record = BootRecord {
            pending_seq: self.new_seq,
            attempts: 0,
            notice: Notice::None,
        };
        storage::save_boot_record(flash, &record).map_err(|_| InstallFailure::Storage)?;

        let sector = sector_for_new_entry(&self.choice);
        let entry = OtaEntry {
            seq: self.new_seq,
            label: LABEL,
            state: OtaState::Valid,
        };
        storage::write_otadata_entry(flash, sector, &entry).map_err(|_| InstallFailure::Storage)?;

        // Refuse to reboot if otadata still selects the old slot (silent OTA failure mode).
        let choice = storage::read_boot_choice(flash).map_err(|_| InstallFailure::Storage)?;
        if choice.slot != self.target || choice.seq != self.new_seq {
            println!(
                "ota: commit verify failed (want slot {} seq {}, got slot {} seq {})",
                self.target, self.new_seq, choice.slot, choice.seq
            );
            return Err(InstallFailure::Storage);
        }
        println!(
            "ota: committed seq {} to slot {} (otadata sector {}); restarting",
            self.new_seq, self.target, sector
        );
        Ok(())
    }

    pub fn percent(&self) -> u8 {
        if self.source == ImageSource::Wifi {
            // Write (0..70) + ReadBack (70..95) + Commit (99).
            return match self.phase {
                Phase::Write => {
                    let pct = (u64::from(self.offset) * 70) / u64::from(self.len).max(1);
                    pct.min(69) as u8
                }
                Phase::ReadBack => {
                    let pct = 70 + (u64::from(self.offset) * 25) / u64::from(self.len).max(1);
                    pct.min(94) as u8
                }
                Phase::Commit | Phase::Verify => 99,
            };
        }
        let phase_index: u64 = match self.phase {
            Phase::Verify => 0,
            Phase::Write => 1,
            Phase::ReadBack => 2,
            Phase::Commit => 3,
        };
        let total = 3 * u64::from(self.len);
        let done = phase_index * u64::from(self.len) + u64::from(self.offset);
        ((done * 100) / total.max(1)).min(99) as u8
    }
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// Size of a file in the firmware folder, or `None` if it is missing. A missing folder is the
/// same as a missing file.
fn find_size(sd: &mut SdService<'_, '_>, name: &str) -> Result<Option<u32>, SdError> {
    match sd.list_dir(DIR_FIRMWARE) {
        Ok(files) => Ok(files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
            .map(|f| f.size)),
        Err(SdError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A card that vanishes or stops responding mid-install is reported as a card failure. A file
/// that disappears is reported as a changed source.
fn sd_failure(e: SdError) -> InstallFailure {
    match e {
        SdError::NotFound => InstallFailure::SourceChanged,
        SdError::NoCard | SdError::Card | SdError::Busy | SdError::Io | SdError::Format => {
            InstallFailure::Card
        }
        SdError::Full | SdError::BadPath | SdError::Fs | SdError::Exists => InstallFailure::Card,
    }
}
