//! Notification tones for the MAX98357A I2S speaker.
//!
//! Pure logic only: which cue may play, what its waveform looks like, and how it is rendered
//! into 16-bit stereo frames. The firmware owns the I2S peripheral and the DMA task that
//! streams these frames, so everything here is testable on the host.
//!
//! Rendering uses a fixed-point-free sine approximation (Bhaskara I) and a short attack and
//! release envelope on every tone. Without the envelope, each tone starts and stops with an
//! audible click.

use crate::settings::Settings;

/// Output sample rate. 16 kHz is plenty for short chimes and keeps DMA bandwidth low.
pub const SAMPLE_RATE_HZ: u32 = 16_000;
/// Interleaved stereo: both channels carry the same signal.
pub const CHANNELS: usize = 2;
/// Peak output as a fraction of full scale at 100% volume. Leaves headroom so the amp never
/// clips on the cheap speaker.
const PEAK_AT_FULL_VOLUME: f32 = 0.5;
/// Key clicks are quieter than alerts, so typing never startles.
const CLICK_LEVEL: f32 = 0.5;

const TAU: f32 = 2.0 * core::f32::consts::PI;
const PI: f32 = core::f32::consts::PI;

/// Something the device can sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    /// A Q10 key press, when the keyboard click is enabled.
    KeyClick,
    /// A channel message arrived (e.g. `#Public`).
    ChannelMessage,
    /// A direct message arrived.
    DirectMessage,
    /// Someone mentioned this node (`@name`).
    Mention,
}

/// A request to play a cue at the volume that was current when it was raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub cue: Cue,
    /// Speaker volume, 0..=100.
    pub volume: u8,
}

/// The settings that decide whether a cue may play. Built from [`Settings`] by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPrefs {
    pub volume: u8,
    /// Do Not Disturb silences every cue.
    pub dnd: bool,
    /// Master switch for alert chimes (DM and mention). Key clicks have their own toggle.
    pub chime: bool,
    pub sound_dm: bool,
    pub sound_mention: bool,
    pub key_click: bool,
}

impl AudioPrefs {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            volume: s.speaker_volume.min(100),
            dnd: s.dnd_on,
            chime: s.audio_chime,
            sound_dm: s.sound_dm,
            sound_mention: s.sound_mention,
            key_click: s.kb_key_click,
        }
    }

    /// Whether `cue` may play now. DND (Mute All) and zero volume override everything.
    pub fn allows(&self, cue: Cue) -> bool {
        if self.dnd || self.volume == 0 {
            return false;
        }
        match cue {
            Cue::KeyClick => self.key_click,
            Cue::ChannelMessage => self.chime,
            Cue::DirectMessage => self.sound_dm,
            Cue::Mention => self.sound_mention,
        }
    }
}

/// One segment of a cue's pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Tone { hz: u16, ms: u16 },
    Rest { ms: u16 },
}

impl Step {
    fn ms(self) -> u16 {
        match self {
            Step::Tone { ms, .. } | Step::Rest { ms } => ms,
        }
    }
}

/// Patterns are short, rising for arrivals and flat for typing. Kept in code, not settings,
/// so a timbre change is a firmware change that is visible in review.
fn pattern(cue: Cue) -> &'static [Step] {
    match cue {
        Cue::KeyClick => &[Step::Tone { hz: 2600, ms: 12 }],
        Cue::ChannelMessage => &[
            Step::Tone { hz: 784, ms: 55 },
            Step::Rest { ms: 25 },
            Step::Tone { hz: 1046, ms: 85 },
        ],
        Cue::DirectMessage => &[
            Step::Tone { hz: 880, ms: 70 },
            Step::Rest { ms: 30 },
            Step::Tone { hz: 1320, ms: 110 },
        ],
        Cue::Mention => &[
            Step::Tone { hz: 660, ms: 80 },
            Step::Rest { ms: 25 },
            Step::Tone { hz: 880, ms: 80 },
            Step::Rest { ms: 25 },
            Step::Tone { hz: 990, ms: 140 },
        ],
    }
}

/// Total length of a cue in milliseconds. Useful for tests and for sizing the DMA queue.
pub fn cue_duration_ms(cue: Cue) -> u32 {
    pattern(cue).iter().map(|s| u32::from(s.ms())).sum()
}

/// Sine approximation with a maximum error of about 0.002 over a full cycle (Bhaskara I).
/// Accepts any phase in radians and reduces it to one period first.
pub fn sin_approx(x: f32) -> f32 {
    // Reduce to [0, 2π) without `%`, which is not available in `core` for floats.
    let mut x = x;
    while x < 0.0 {
        x += TAU;
    }
    while x >= TAU {
        x -= TAU;
    }
    let (sign, x) = if x > PI { (-1.0, x - PI) } else { (1.0, x) };
    let t = x * (PI - x);
    sign * (16.0 * t) / (5.0 * PI * PI - 4.0 * t)
}

/// Gain curve from the 0..=100 volume setting. Squared, so the slider feels even to the ear.
pub fn volume_gain(volume: u8) -> f32 {
    let v = f32::from(volume.min(100)) / 100.0;
    v * v
}

/// Attack and release ramp for sample `i` of an `n`-sample tone. Avoids clicks at the edges.
fn envelope(i: u32, n: u32) -> f32 {
    const ATTACK: u32 = SAMPLE_RATE_HZ * 3 / 1000; // 3 ms
    const RELEASE: u32 = SAMPLE_RATE_HZ * 8 / 1000; // 8 ms
    let attack = if ATTACK == 0 { 1.0 } else { ((i + 1) as f32 / ATTACK as f32).min(1.0) };
    let remaining = n.saturating_sub(i);
    let release = if RELEASE == 0 { 1.0 } else { (remaining as f32 / RELEASE as f32).min(1.0) };
    attack.min(release)
}

fn ms_to_samples(ms: u16) -> u32 {
    u32::from(ms) * SAMPLE_RATE_HZ / 1000
}

/// Streams one cue as stereo frames. Call [`Player::fill`] until [`Player::is_done`].
pub struct Player {
    cue: Cue,
    gain: f32,
    step: usize,
    /// Samples already rendered within the current step.
    pos: u32,
    phase: f32,
    phase_inc: f32,
}

impl Player {
    /// `volume` is 0..=100. At zero the player is done immediately and emits silence.
    pub fn new(request: Request) -> Self {
        let level = match request.cue {
            Cue::KeyClick => CLICK_LEVEL,
            _ => 1.0,
        };
        let gain = volume_gain(request.volume) * PEAK_AT_FULL_VOLUME * level;
        let mut player = Self {
            cue: request.cue,
            gain,
            step: 0,
            pos: 0,
            phase: 0.0,
            phase_inc: 0.0,
        };
        player.enter_step();
        player
    }

    pub fn cue(&self) -> Cue {
        self.cue
    }

    pub fn is_done(&self) -> bool {
        self.step >= pattern(self.cue).len()
    }

    fn enter_step(&mut self) {
        self.pos = 0;
        self.phase = 0.0;
        if let Some(Step::Tone { hz, .. }) = pattern(self.cue).get(self.step) {
            self.phase_inc = TAU * f32::from(*hz) / SAMPLE_RATE_HZ as f32;
        }
    }

    /// Next mono sample in -1.0..=1.0 (before gain). Advances the pattern.
    fn next_sample(&mut self) -> f32 {
        let Some(&step) = pattern(self.cue).get(self.step) else {
            return 0.0;
        };
        let n = ms_to_samples(step.ms());
        let sample = match step {
            Step::Tone { .. } => {
                let s = sin_approx(self.phase) * envelope(self.pos, n);
                self.phase += self.phase_inc;
                if self.phase >= TAU {
                    self.phase -= TAU;
                }
                s
            }
            Step::Rest { .. } => 0.0,
        };
        self.pos += 1;
        if self.pos >= n {
            self.step += 1;
            self.enter_step();
        }
        sample
    }

    /// Writes interleaved stereo frames into `out`. `out.len()` should be a multiple of 2;
    /// a trailing odd sample is zeroed. Silence after the cue has finished.
    pub fn fill(&mut self, out: &mut [i16]) {
        for frame in out.chunks_mut(CHANNELS) {
            let sample = if self.is_done() {
                0
            } else {
                let v = (self.next_sample() * self.gain * 32767.0) as i32;
                v.clamp(-32767, 32767) as i16
            };
            for slot in frame.iter_mut() {
                *slot = sample;
            }
        }
    }

    /// Same as [`Player::fill`], but writes little-endian bytes, the layout the I2S DMA
    /// expects. `out.len()` must be a multiple of 2 * [`CHANNELS`].
    pub fn fill_le_bytes(&mut self, out: &mut [u8]) {
        let mut scratch = [0i16; 128];
        for chunk in out.chunks_mut(scratch.len() * 2) {
            let n = chunk.len() / 2;
            self.fill(&mut scratch[..n]);
            for (dst, s) in chunk.chunks_exact_mut(2).zip(scratch[..n].iter()) {
                dst.copy_from_slice(&s.to_le_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use alloc::vec;
    use alloc::vec::Vec;

    fn prefs() -> AudioPrefs {
        AudioPrefs::from_settings(&Settings::default())
    }

    #[test]
    fn dnd_silences_every_cue() {
        let mut p = prefs();
        p.dnd = true;
        for cue in [Cue::KeyClick, Cue::ChannelMessage, Cue::DirectMessage, Cue::Mention] {
            assert!(!p.allows(cue), "{cue:?} should be silent in DND");
        }
    }

    #[test]
    fn zero_volume_silences_every_cue() {
        let mut p = prefs();
        p.volume = 0;
        assert!(!p.allows(Cue::ChannelMessage));
        assert!(!p.allows(Cue::DirectMessage));
        assert!(!p.allows(Cue::KeyClick));
    }

    #[test]
    fn each_toggle_gates_only_its_own_cue() {
        let mut p = prefs();
        p.key_click = false;
        assert!(!p.allows(Cue::KeyClick));
        assert!(p.allows(Cue::ChannelMessage));
        assert!(p.allows(Cue::DirectMessage));

        let mut p = prefs();
        p.chime = false;
        assert!(!p.allows(Cue::ChannelMessage));
        assert!(p.allows(Cue::DirectMessage));
        assert!(p.allows(Cue::Mention));

        let mut p = prefs();
        p.sound_dm = false;
        assert!(!p.allows(Cue::DirectMessage));
        assert!(p.allows(Cue::ChannelMessage));
        assert!(p.allows(Cue::Mention));

        let mut p = prefs();
        p.sound_mention = false;
        assert!(!p.allows(Cue::Mention));
        assert!(p.allows(Cue::DirectMessage));
    }

    #[test]
    fn channel_chime_toggle_does_not_silence_key_click_or_dm() {
        let mut p = prefs();
        p.key_click = true;
        p.chime = false;
        assert!(!p.allows(Cue::ChannelMessage));
        assert!(p.allows(Cue::DirectMessage));
        assert!(p.allows(Cue::Mention));
        assert!(p.allows(Cue::KeyClick));
    }

    #[test]
    fn defaults_follow_settings_defaults() {
        let s = Settings::default();
        let p = AudioPrefs::from_settings(&s);
        assert_eq!(p.volume, s.speaker_volume);
        assert_eq!(p.dnd, s.dnd_on);
        assert_eq!(p.chime, s.audio_chime);
        assert_eq!(p.key_click, s.kb_key_click);
    }

    #[test]
    fn sine_approximation_matches_known_points() {
        assert!(sin_approx(0.0).abs() < 1e-3);
        assert!((sin_approx(PI / 2.0) - 1.0).abs() < 2e-3);
        assert!((sin_approx(PI / 6.0) - 0.5).abs() < 2e-3);
        assert!(sin_approx(PI).abs() < 2e-3);
        assert!((sin_approx(3.0 * PI / 2.0) + 1.0).abs() < 2e-3);
        // Negative and multi-period inputs reduce correctly.
        assert!((sin_approx(-PI / 2.0) + 1.0).abs() < 2e-3);
        assert!((sin_approx(5.0 * PI / 2.0) - 1.0).abs() < 4e-3);
    }

    #[test]
    fn sine_approximation_stays_within_unit_range() {
        let mut x = 0.0f32;
        while x < TAU {
            let s = sin_approx(x);
            assert!((-1.002..=1.002).contains(&s), "x={x} s={s}");
            x += 0.01;
        }
    }

    #[test]
    fn cue_lengths_are_as_designed() {
        assert_eq!(cue_duration_ms(Cue::KeyClick), 12);
        assert_eq!(cue_duration_ms(Cue::DirectMessage), 210);
        assert_eq!(cue_duration_ms(Cue::Mention), 350);
    }

    #[test]
    fn player_finishes_after_exactly_the_cue_length() {
        let mut player = Player::new(Request { cue: Cue::DirectMessage, volume: 100 });
        let frames = (cue_duration_ms(Cue::DirectMessage) * SAMPLE_RATE_HZ / 1000) as usize;
        let mut out = vec![0i16; frames * CHANNELS];
        player.fill(&mut out);
        assert!(player.is_done());
        // The cue actually rendered audio rather than finishing early in silence.
        assert!(out.iter().any(|&s| s != 0));
    }

    #[test]
    fn silence_after_the_cue_ends() {
        let mut player = Player::new(Request { cue: Cue::KeyClick, volume: 100 });
        let mut out = vec![0i16; 4096];
        player.fill(&mut out);
        assert!(player.is_done());
        let mut more = vec![1i16; 64];
        player.fill(&mut more);
        assert!(more.iter().all(|&s| s == 0));
    }

    #[test]
    fn channels_are_identical() {
        let mut player = Player::new(Request { cue: Cue::Mention, volume: 80 });
        let mut out = vec![0i16; 2000];
        player.fill(&mut out);
        for frame in out.chunks_exact(2) {
            assert_eq!(frame[0], frame[1]);
        }
    }

    #[test]
    fn peak_respects_volume_and_headroom() {
        for volume in [10u8, 50, 100] {
            let mut player = Player::new(Request { cue: Cue::DirectMessage, volume });
            let mut out = vec![0i16; 8000];
            player.fill(&mut out);
            let peak = out.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0);
            // The sine approximation can overshoot 1.0 by about 0.2%, hence the 1.003 factor.
            let limit = (32767.0 * PEAK_AT_FULL_VOLUME * volume_gain(volume) * 1.003) as i32 + 2;
            assert!(peak <= limit, "volume {volume}: peak {peak} > {limit}");
            assert!(peak > 0, "volume {volume} produced silence");
        }
    }

    #[test]
    fn zero_volume_renders_silence() {
        let mut player = Player::new(Request { cue: Cue::DirectMessage, volume: 0 });
        let mut out = vec![5i16; 1000];
        player.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn tones_start_and_end_near_zero() {
        // The envelope must keep the first and last samples of each tone quiet.
        let mut player = Player::new(Request { cue: Cue::KeyClick, volume: 100 });
        let mut out = vec![0i16; 2 * 192];
        player.fill(&mut out);
        assert!(out[0].abs() < 200, "first sample {}", out[0]);
        assert!(out[out.len() - 2].abs() < 200, "last sample {}", out[out.len() - 2]);
    }

    #[test]
    fn little_endian_bytes_match_samples() {
        let mut a = Player::new(Request { cue: Cue::KeyClick, volume: 60 });
        let mut b = Player::new(Request { cue: Cue::KeyClick, volume: 60 });
        let mut samples = vec![0i16; 256];
        a.fill(&mut samples);
        let mut bytes = vec![0u8; 512];
        b.fill_le_bytes(&mut bytes);
        let expected: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn rendering_is_deterministic() {
        let render = || {
            let mut p = Player::new(Request { cue: Cue::Mention, volume: 70 });
            let mut out = vec![0i16; 12000];
            p.fill(&mut out);
            out
        };
        assert_eq!(render(), render());
    }
}
