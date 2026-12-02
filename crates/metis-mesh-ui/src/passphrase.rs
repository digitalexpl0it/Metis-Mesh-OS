//! Passphrase entry flow for encrypted backups, driven by the hardware keyboard.
//!
//! The state machine is UI-agnostic: the firmware and the simulator both feed it key text
//! and mirror its output into the Slint overlay via [`sync_ui`]. Keeping the rules here means
//! they are tested on the host and cannot drift between the two targets.
//!
//! Export asks for the passphrase twice (create + confirm). Import asks once.

use alloc::string::String;
use core::cell::RefCell;

use metis_mesh_core::backup::{wipe_string, MIN_PASSPHRASE_LEN};

use crate::MetisMeshWindow;
use slint::SharedString;

/// Upper bound on passphrase length, in characters.
pub const MAX_PASSPHRASE_CHARS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Export,
    Import,
    /// Admin password for claiming a repeater (stored encrypted in flash_kv).
    ClaimAdmin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// First entry (export) or the only entry (import).
    Enter,
    /// Second entry, export only.
    Confirm,
}

/// What the caller should do after a key or button action.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Keep the overlay open and keep collecting input.
    Continue,
    /// The passphrase is ready. The caller runs the operation with it.
    Ready(String),
    /// The user dismissed the overlay.
    Cancelled,
}

pub struct PassphraseEntry {
    purpose: Purpose,
    step: Step,
    buf: String,
    first: Option<String>,
    hint: String,
}

impl PassphraseEntry {
    pub fn new(purpose: Purpose) -> Self {
        Self {
            purpose,
            step: Step::Enter,
            buf: String::new(),
            first: None,
            hint: String::from(Self::default_hint(purpose)),
        }
    }

    fn default_hint(purpose: Purpose) -> &'static str {
        match purpose {
            Purpose::Export => "At least 8 characters. Enter to continue, Esc to cancel.",
            Purpose::Import => "Enter the passphrase used for this backup.",
            Purpose::ClaimAdmin => "Enter the repeater admin password. Esc to cancel.",
        }
    }

    pub fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub fn title(&self) -> &'static str {
        match (self.purpose, self.step) {
            (Purpose::Export, Step::Enter) => "Create backup passphrase",
            (Purpose::Export, Step::Confirm) => "Confirm passphrase",
            (Purpose::Import, _) => "Backup passphrase",
            (Purpose::ClaimAdmin, _) => "Claim admin password",
        }
    }

    pub fn hint(&self) -> &str {
        &self.hint
    }

    /// Number of characters typed so far. The UI shows this many masked dots.
    pub fn masked_len(&self) -> usize {
        self.buf.chars().count()
    }

    /// Current typed buffer (for the eye-reveal overlay). Empty when idle.
    pub fn plain_text(&self) -> &str {
        &self.buf
    }

    /// Appends typed text. Control characters and the keyboard's private-use key codes
    /// (arrows, function keys) are ignored, so only real characters reach the passphrase.
    pub fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            if self.masked_len() >= MAX_PASSPHRASE_CHARS {
                self.hint = String::from("Passphrase is too long.");
                break;
            }
            if c.is_control() || is_private_use(c) {
                continue;
            }
            self.buf.push(c);
        }
    }

    pub fn backspace(&mut self) {
        self.buf.pop();
    }

    /// Enter pressed: advance, validate, or finish.
    pub fn submit(&mut self) -> Outcome {
        match (self.purpose, self.step) {
            (Purpose::Import, _) => {
                if self.buf.is_empty() {
                    self.hint = String::from("Enter the passphrase used for this backup.");
                    Outcome::Continue
                } else {
                    Outcome::Ready(core::mem::take(&mut self.buf))
                }
            }
            (Purpose::ClaimAdmin, _) => {
                // Repeater admin passwords may be empty (open ACL) or short; accept as typed.
                Outcome::Ready(core::mem::take(&mut self.buf))
            }
            (Purpose::Export, Step::Enter) => {
                if self.masked_len() < MIN_PASSPHRASE_LEN {
                    self.hint = alloc::format!(
                        "Use at least {MIN_PASSPHRASE_LEN} characters ({} so far).",
                        self.masked_len()
                    );
                    Outcome::Continue
                } else {
                    self.first = Some(core::mem::take(&mut self.buf));
                    self.step = Step::Confirm;
                    self.hint = String::from("Type it once more to confirm.");
                    Outcome::Continue
                }
            }
            (Purpose::Export, Step::Confirm) => {
                let mut typed = core::mem::take(&mut self.buf);
                let matched = match self.first.take() {
                    Some(mut first) => {
                        let same = first == typed;
                        wipe_string(&mut first);
                        same
                    }
                    None => false,
                };
                if matched {
                    Outcome::Ready(typed)
                } else {
                    // Mismatch: start over rather than guessing which entry was wrong.
                    wipe_string(&mut typed);
                    self.step = Step::Enter;
                    self.hint = String::from("Passphrases did not match. Start again.");
                    Outcome::Continue
                }
            }
        }
    }

    pub fn cancel(&mut self) -> Outcome {
        self.clear();
        Outcome::Cancelled
    }

    /// Drops all typed text. Called on cancel and after the passphrase has been used.
    pub fn clear(&mut self) {
        wipe_string(&mut self.buf);
        if let Some(first) = self.first.as_mut() {
            wipe_string(first);
        }
        self.first = None;
    }
}

impl Drop for PassphraseEntry {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Keyboard key codes Slint reports in the Unicode private-use area (arrows, F-keys, etc.).
fn is_private_use(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// Pushes the entry's display state into the overlay. Masked dots are always set; the plain
/// buffer is also mirrored so the eye toggle can reveal it without another Rust round-trip.
pub fn sync_ui(ui: &MetisMeshWindow, entry: &PassphraseEntry) {
    ui.set_passphrase_title(SharedString::from(entry.title()));
    ui.set_passphrase_hint(SharedString::from(entry.hint()));
    let dots = "•".repeat(entry.masked_len());
    ui.set_passphrase_dots(SharedString::from(dots.as_str()));
    ui.set_passphrase_plain(SharedString::from(entry.plain_text()));
}

/// Where the typed passphrase lives while the overlay is open.
pub type EntrySlot = RefCell<Option<PassphraseEntry>>;
/// The finished passphrase waiting to be run by the caller's loop or timer.
pub type QueueSlot = RefCell<Option<PendingPassphrase>>;

/// Work that is waiting for the passphrase to be used. The passphrase is wiped on drop.
pub struct PendingPassphrase {
    purpose: Purpose,
    passphrase: String,
    /// Frames still to draw before the work may start. The first frame shows "Working".
    frames_left: u8,
}

impl PendingPassphrase {
    pub fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub fn passphrase(&self) -> &[u8] {
        self.passphrase.as_bytes()
    }
}

impl Drop for PendingPassphrase {
    fn drop(&mut self) {
        wipe_string(&mut self.passphrase);
    }
}

/// Status text shown when no card is mounted and the overlay refuses to open.
pub const NO_CARD_STATUS: &str = "No microSD card detected.";

/// Opens the overlay for an export or import. Refuses when no card is mounted, so the user
/// is never asked for a passphrase that cannot be used.
///
/// [`Purpose::ClaimAdmin`] does not need microSD (credentials live in internal flash).
pub fn open(ui: &MetisMeshWindow, slot: &EntrySlot, purpose: Purpose) {
    if purpose != Purpose::ClaimAdmin && !ui.get_sd_card_mounted() {
        ui.set_backup_status(SharedString::from(NO_CARD_STATUS));
        return;
    }
    let entry = PassphraseEntry::new(purpose);
    sync_ui(ui, &entry);
    *slot.borrow_mut() = Some(entry);
    ui.set_passphrase_reveal(false);
    ui.set_passphrase_busy(false);
    ui.set_passphrase_open(true);
}

/// Closes the overlay and drops any typed passphrase (the entry wipes itself on drop).
pub fn close(ui: &MetisMeshWindow, slot: &EntrySlot) {
    let _ = slot.borrow_mut().take();
    ui.set_passphrase_plain(SharedString::new());
    ui.set_passphrase_dots(SharedString::new());
    ui.set_passphrase_reveal(false);
    ui.set_passphrase_busy(false);
    ui.set_passphrase_open(false);
}

/// Appends typed text to the open entry, if there is one.
pub fn type_text(ui: &MetisMeshWindow, slot: &EntrySlot, text: &str) {
    if let Some(entry) = slot.borrow_mut().as_mut() {
        entry.type_text(text);
        sync_ui(ui, entry);
    }
}

/// Deletes the last typed character, if there is an open entry.
pub fn backspace(ui: &MetisMeshWindow, slot: &EntrySlot) {
    if let Some(entry) = slot.borrow_mut().as_mut() {
        entry.backspace();
        sync_ui(ui, entry);
    }
}

/// Enter pressed. Advances or validates the entry. When the passphrase is complete, the
/// overlay switches to its "Working" state and the work is queued in `queue`.
pub fn submit(ui: &MetisMeshWindow, slot: &EntrySlot, queue: &QueueSlot) {
    let mut entry_slot = slot.borrow_mut();
    let Some(entry) = entry_slot.as_mut() else {
        return;
    };
    match entry.submit() {
        Outcome::Continue => sync_ui(ui, entry),
        // `submit` never cancels; ignore rather than guess.
        Outcome::Cancelled => {}
        Outcome::Ready(passphrase) => {
            let purpose = entry.purpose();
            // Dropping the entry wipes its buffers.
            *entry_slot = None;
            ui.set_passphrase_dots(SharedString::from(""));
            ui.set_passphrase_plain(SharedString::from(""));
            ui.set_passphrase_reveal(false);
            ui.set_passphrase_title(SharedString::from(match purpose {
                Purpose::Export => "Encrypting backup",
                Purpose::Import => "Decrypting backup",
                Purpose::ClaimAdmin => "Verifying claim",
            }));
            ui.set_passphrase_hint(SharedString::from(match purpose {
                Purpose::ClaimAdmin => "Checking password with repeater…",
                _ => BUSY_HINT,
            }));
            ui.set_passphrase_busy(true);
            *queue.borrow_mut() = Some(PendingPassphrase {
                purpose,
                passphrase,
                frames_left: 1,
            });
        }
    }
}

/// Hint text while the device derives the key and touches the card.
pub const BUSY_HINT: &str =
    "Working. This takes a few seconds and the screen will not respond until it finishes.";

/// Returns the queued work once its "Working" frame has been drawn. Call once per frame,
/// after drawing. Returns `None` while the frame count is still running down.
pub fn take_ready(queue: &QueueSlot) -> Option<PendingPassphrase> {
    let mut guard = queue.borrow_mut();
    let ready = match guard.as_mut() {
        Some(p) if p.frames_left == 0 => true,
        Some(p) => {
            p.frames_left -= 1;
            false
        }
        None => false,
    };
    if ready {
        guard.take()
    } else {
        None
    }
}

/// Ends a queued operation: closes the overlay, shows `status`, and wipes the passphrase.
pub fn finish(ui: &MetisMeshWindow, pending: PendingPassphrase, status: &str) {
    drop(pending);
    ui.set_passphrase_plain(SharedString::new());
    ui.set_passphrase_dots(SharedString::new());
    ui.set_passphrase_reveal(false);
    ui.set_passphrase_busy(false);
    ui.set_passphrase_open(false);
    ui.set_backup_status(SharedString::from(status));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(p: &mut PassphraseEntry, s: &str) {
        p.type_text(s);
    }

    #[test]
    fn export_requires_matching_confirmation() {
        let mut p = PassphraseEntry::new(Purpose::Export);
        typed(&mut p, "correct horse");
        assert_eq!(p.submit(), Outcome::Continue);
        assert_eq!(p.title(), "Confirm passphrase");
        typed(&mut p, "correct horse");
        assert_eq!(p.submit(), Outcome::Ready(String::from("correct horse")));
    }

    #[test]
    fn export_rejects_short_passphrases_without_advancing() {
        let mut p = PassphraseEntry::new(Purpose::Export);
        typed(&mut p, "short");
        assert_eq!(p.submit(), Outcome::Continue);
        assert_eq!(p.title(), "Create backup passphrase");
        assert!(p.hint().contains("at least 8"), "hint was: {}", p.hint());
    }

    #[test]
    fn mismatch_restarts_the_entry() {
        let mut p = PassphraseEntry::new(Purpose::Export);
        typed(&mut p, "first-pass");
        p.submit();
        typed(&mut p, "first-pasz");
        assert_eq!(p.submit(), Outcome::Continue);
        assert_eq!(p.title(), "Create backup passphrase");
        assert!(p.hint().contains("did not match"));
        assert_eq!(p.masked_len(), 0);
    }

    #[test]
    fn import_accepts_any_non_empty_passphrase_once() {
        let mut p = PassphraseEntry::new(Purpose::Import);
        assert_eq!(p.submit(), Outcome::Continue);
        typed(&mut p, "x");
        assert_eq!(p.submit(), Outcome::Ready(String::from("x")));
    }

    #[test]
    fn control_and_key_code_characters_are_ignored() {
        let mut p = PassphraseEntry::new(Purpose::Import);
        p.type_text("a\u{0008}\u{F700}\n\tb");
        assert_eq!(p.masked_len(), 2);
    }

    #[test]
    fn backspace_and_cancel_clear_the_buffer() {
        let mut p = PassphraseEntry::new(Purpose::Export);
        typed(&mut p, "abcdefgh");
        p.backspace();
        assert_eq!(p.masked_len(), 7);
        assert_eq!(p.cancel(), Outcome::Cancelled);
        assert_eq!(p.masked_len(), 0);
    }

    #[test]
    fn queued_work_waits_one_frame_then_runs() {
        let queue: QueueSlot = RefCell::new(Some(PendingPassphrase {
            purpose: Purpose::Export,
            passphrase: String::from("abcdefgh"),
            frames_left: 1,
        }));
        // The first call happens while the "Working" frame is still the one on screen.
        assert!(take_ready(&queue).is_none());
        let work = take_ready(&queue).expect("ready after one frame");
        assert_eq!(work.purpose(), Purpose::Export);
        assert_eq!(work.passphrase(), b"abcdefgh");
        assert!(queue.borrow().is_none());
    }

    #[test]
    fn length_is_capped() {
        let mut p = PassphraseEntry::new(Purpose::Import);
        typed(&mut p, &"x".repeat(MAX_PASSPHRASE_CHARS + 10));
        assert_eq!(p.masked_len(), MAX_PASSPHRASE_CHARS);
    }
}
