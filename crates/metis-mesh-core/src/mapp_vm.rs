//! Sandboxed `no_std` bytecode virtual machine for `.mapp` installable apps.
//!
//! Design goals:
//! - Tiny flash footprint (~15-25 KB compiled) so it fits comfortably inside the ESP32-S3 OTA slot.
//! - Runs in PSRAM with a hard instruction budget (`MAX_STEPS`) so a buggy app can never hang OS UI.
//! - Permission-gated host queries (`mapp::perm::*`) and declarative native Slint host widgets
//!   (`HostWidget`) that automatically inherit the active `Theme` and `I18n`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::mapp::perm;

pub const MAX_STEPS: usize = 4_096;
pub const MAX_STACK: usize = 64;
pub const NUM_REGS: usize = 16;
pub const MAX_STRINGS: usize = 64;
pub const MAX_WIDGETS: usize = 24;

/// Native Slint host widgets emitted by a `.mapp` program on each render pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostWidget {
    SectionHeader {
        text: String,
    },
    KpiRow {
        label1: String,
        val1: String,
        label2: String,
        val2: String,
    },
    InfoCard {
        title: String,
        body: String,
    },
    ActionButton {
        action_id: i32,
        label: String,
        subtitle: String,
        accent: bool,
    },
    ToggleRow {
        action_id: i32,
        label: String,
        subtitle: String,
        checked: bool,
    },
    StatusBadge {
        label: String,
        value: String,
        good: bool,
    },
    Skyplot {
        fix_label: String,
        summary: String,
        lat: String,
        lon: String,
        has_fix: bool,
    },
    LineGraph {
        title: String,
        svg_path: String,
        max_label: String,
        min_label: String,
    },
}

/// Read-only + permission-gated host environment provided by firmware or simulator.
pub trait HostContext {
    fn node_name(&self) -> &str;
    fn public_key_short(&self) -> &str;
    fn battery_pct(&self) -> i32;
    fn battery_mv(&self) -> i32;
    fn uptime_secs(&self) -> i32;
    fn lora_freq_mhz(&self) -> &str;
    fn lora_rssi(&self) -> i32;
    fn lora_snr_x10(&self) -> i32;
    fn contacts_count(&self) -> i32;
    fn messages_count(&self) -> i32;
    fn gps_has_fix(&self) -> bool;
    fn gps_sats(&self) -> i32;
    fn gps_lat_e6(&self) -> i32;
    fn gps_lon_e6(&self) -> i32;
    fn gps_fix_type(&self) -> &str { "Searching..." }
    fn gps_hdop_str(&self) -> &str { "--" }
    fn gps_lat_str(&self) -> &str { "--" }
    fn gps_lon_str(&self) -> &str { "--" }
    fn gps_alt_str(&self) -> &str { "--" }
    fn gps_speed_str(&self) -> &str { "--" }
    fn gps_heading_str(&self) -> &str { "--" }
    fn gps_sky_summary(&self) -> &str { "0 used • 0 view" }
    fn lora_preset(&self) -> &str { "" }
    fn lora_noise_floor_dbm(&self) -> i32 { -116 }
    fn lora_busy_pct(&self) -> i32 { 0 }
    fn lora_peak_dbm(&self) -> i32 { -116 }
    fn lora_spectrum_path(&self) -> &str { "" }
    /// Optional side-effect actions (permission-checked by the VM before calling).
    fn on_play_chime(&mut self) {}
    fn on_send_advert(&mut self) {}
}

/// Host syscall IDs for `SysI32`, `SysStr`, and `SysAct`.
pub mod sys {
    // Integer queries (`SysI32`)
    pub const BATTERY_PCT: u8 = 1;
    pub const BATTERY_MV: u8 = 2;
    pub const UPTIME_SECS: u8 = 3;
    pub const LORA_RSSI: u8 = 4;
    pub const LORA_SNR_X10: u8 = 5;
    pub const CONTACTS_COUNT: u8 = 6;
    pub const MESSAGES_COUNT: u8 = 7;
    pub const GPS_HAS_FIX: u8 = 8;
    pub const GPS_SATS: u8 = 9;
    pub const GPS_LAT_E6: u8 = 10;
    pub const GPS_LON_E6: u8 = 11;
    pub const LORA_NOISE_FLOOR_DBM: u8 = 12;
    pub const LORA_BUSY_PCT: u8 = 13;
    pub const LORA_PEAK_DBM: u8 = 14;

    // String queries (`SysStr`)
    pub const NODE_NAME: u8 = 1;
    pub const PUBKEY_SHORT: u8 = 2;
    pub const LORA_FREQ: u8 = 3;
    pub const LORA_PRESET: u8 = 4;
    pub const GPS_FIX_TYPE: u8 = 5;
    pub const GPS_HDOP_STR: u8 = 6;
    pub const GPS_LAT_STR: u8 = 7;
    pub const GPS_LON_STR: u8 = 8;
    pub const GPS_ALT_STR: u8 = 9;
    pub const GPS_SPEED_STR: u8 = 10;
    pub const GPS_HEADING_STR: u8 = 11;
    pub const GPS_SKY_SUMMARY: u8 = 12;
    pub const LORA_SPECTRUM_PATH: u8 = 13;

    // Side-effect actions (`SysAct`)
    pub const PLAY_CHIME: u8 = 1;
    pub const SEND_ADVERT: u8 = 2;
}

/// Bytecode opcodes for `RuntimeKind::MetisBytecodeV1`.
pub mod op {
    pub const HALT: u8 = 0x00;
    pub const PUSH_I32: u8 = 0x01; // i32 LE
    pub const LOAD_REG: u8 = 0x02; // u8 reg
    pub const STORE_REG: u8 = 0x03; // u8 reg
    pub const POP: u8 = 0x04;
    pub const DUP: u8 = 0x05;

    pub const ADD: u8 = 0x10;
    pub const SUB: u8 = 0x11;
    pub const MUL: u8 = 0x12;
    pub const DIV: u8 = 0x13;
    pub const MOD: u8 = 0x14;
    pub const EQ: u8 = 0x15;
    pub const LT: u8 = 0x16;
    pub const GT: u8 = 0x17;
    pub const NOT: u8 = 0x18;

    pub const JUMP: u8 = 0x20; // u16 LE byte offset in code
    pub const JUMP_IF_ZERO: u8 = 0x21; // u16 LE byte offset in code
    pub const LOAD_EVENT: u8 = 0x22; // pushes active event action_id (0 on render)

    pub const SYS_I32: u8 = 0x30; // u8 sys id -> pushes i32
    pub const SYS_STR: u8 = 0x31; // u8 sys id -> pushes string handle (i32)
    pub const SYS_ACT: u8 = 0x32; // u8 sys id -> executes action if permitted
    pub const FMT_INT: u8 = 0x33; // u16 prefix_str, u16 suffix_str; pops i32 -> pushes str handle

    pub const EMIT_SECTION: u8 = 0x40; // u16 str
    pub const EMIT_KPI: u8 = 0x41; // pops v2, l2, v1, l1 (str handles)
    pub const EMIT_CARD: u8 = 0x42; // pops body, title (str handles)
    pub const EMIT_BUTTON: u8 = 0x43; // i32 action_id, u16 label, u16 sub, u8 accent
    pub const EMIT_TOGGLE: u8 = 0x44; // i32 action_id, u16 label, u16 sub; pops checked i32
    pub const EMIT_BADGE: u8 = 0x45; // pops good i32, val str, label str
    pub const EMIT_SKYPLOT: u8 = 0x46; // pops has_fix i32, lon str, lat str, summary str, fix_label str
    pub const EMIT_LINE_GRAPH: u8 = 0x47; // pops min_label str, max_label str, svg_path str, title str
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmError {
    BadProgram,
    UnknownOpcode(u8),
    StackOverflow,
    StackUnderflow,
    BadRegister(u8),
    BadString(i32),
    BadJump(u16),
    StepLimitExceeded,
    WidgetLimitExceeded,
    StringLimitExceeded,
    PermissionDenied,
}

/// Persistent app instance state (16 `i32` registers preserved across button taps).
#[derive(Clone, Debug)]
pub struct VmState {
    pub regs: [i32; NUM_REGS],
    pub permissions: u32,
}

impl VmState {
    pub fn new(permissions: u32) -> Self {
        Self {
            regs: [0; NUM_REGS],
            permissions,
        }
    }
}

/// Executes a `MetisBytecodeV1` payload for one event/render cycle and returns the widgets to draw.
pub fn run_tick(
    payload: &[u8],
    state: &mut VmState,
    event_action_id: i32,
    host: &mut impl HostContext,
) -> Result<Vec<HostWidget>, VmError> {
    if payload.len() < 2 {
        return Err(VmError::BadProgram);
    }
    let str_count = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if str_count > MAX_STRINGS {
        return Err(VmError::StringLimitExceeded);
    }
    let mut pos = 2usize;
    let mut strings: Vec<String> = Vec::with_capacity(str_count + 8);
    for _ in 0..str_count {
        if pos + 2 > payload.len() {
            return Err(VmError::BadProgram);
        }
        let len = usize::from(u16::from_le_bytes([payload[pos], payload[pos + 1]]));
        pos += 2;
        if pos + len > payload.len() {
            return Err(VmError::BadProgram);
        }
        let s = core::str::from_utf8(&payload[pos..pos + len]).map_err(|_| VmError::BadProgram)?;
        strings.push(String::from(s));
        pos += len;
    }

    let code = &payload[pos..];
    let mut pc = 0usize;
    let mut steps = 0usize;
    let mut stack: Vec<i32> = Vec::with_capacity(16);
    let mut widgets: Vec<HostWidget> = Vec::with_capacity(8);

    while pc < code.len() {
        steps += 1;
        if steps > MAX_STEPS {
            return Err(VmError::StepLimitExceeded);
        }
        let opcode = code[pc];
        pc += 1;

        match opcode {
            op::HALT => break,
            op::PUSH_I32 => {
                let v = read_i32(code, &mut pc)?;
                push(&mut stack, v)?;
            }
            op::LOAD_REG => {
                let r = read_u8(code, &mut pc)?;
                let v = *state.regs.get(usize::from(r)).ok_or(VmError::BadRegister(r))?;
                push(&mut stack, v)?;
            }
            op::STORE_REG => {
                let r = read_u8(code, &mut pc)?;
                let v = pop(&mut stack)?;
                let slot = state.regs.get_mut(usize::from(r)).ok_or(VmError::BadRegister(r))?;
                *slot = v;
            }
            op::POP => {
                let _ = pop(&mut stack)?;
            }
            op::DUP => {
                let v = *stack.last().ok_or(VmError::StackUnderflow)?;
                push(&mut stack, v)?;
            }
            op::ADD => binop(&mut stack, |a, b| a.wrapping_add(b))?,
            op::SUB => binop(&mut stack, |a, b| a.wrapping_sub(b))?,
            op::MUL => binop(&mut stack, |a, b| a.wrapping_mul(b))?,
            op::DIV => binop(&mut stack, |a, b| if b == 0 { 0 } else { a.wrapping_div(b) })?,
            op::MOD => binop(&mut stack, |a, b| if b == 0 { 0 } else { a.wrapping_rem(b) })?,
            op::EQ => binop(&mut stack, |a, b| i32::from(a == b))?,
            op::LT => binop(&mut stack, |a, b| i32::from(a < b))?,
            op::GT => binop(&mut stack, |a, b| i32::from(a > b))?,
            op::NOT => {
                let a = pop(&mut stack)?;
                push(&mut stack, i32::from(a == 0))?;
            }
            op::JUMP => {
                let target = read_u16(code, &mut pc)?;
                if usize::from(target) > code.len() {
                    return Err(VmError::BadJump(target));
                }
                pc = usize::from(target);
            }
            op::JUMP_IF_ZERO => {
                let target = read_u16(code, &mut pc)?;
                let cond = pop(&mut stack)?;
                if cond == 0 {
                    if usize::from(target) > code.len() {
                        return Err(VmError::BadJump(target));
                    }
                    pc = usize::from(target);
                }
            }
            op::LOAD_EVENT => push(&mut stack, event_action_id)?,
            op::SYS_I32 => {
                let id = read_u8(code, &mut pc)?;
                let v = match id {
                    sys::BATTERY_PCT => host.battery_pct(),
                    sys::BATTERY_MV => host.battery_mv(),
                    sys::UPTIME_SECS => host.uptime_secs(),
                    sys::LORA_RSSI => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_rssi()
                    }
                    sys::LORA_SNR_X10 => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_snr_x10()
                    }
                    sys::CONTACTS_COUNT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        host.contacts_count()
                    }
                    sys::MESSAGES_COUNT => host.messages_count(),
                    sys::GPS_HAS_FIX => {
                        require_perm(state.permissions, perm::GPS)?;
                        i32::from(host.gps_has_fix())
                    }
                    sys::GPS_SATS => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_sats()
                    }
                    sys::GPS_LAT_E6 => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_lat_e6()
                    }
                    sys::GPS_LON_E6 => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_lon_e6()
                    }
                    sys::LORA_NOISE_FLOOR_DBM => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_noise_floor_dbm()
                    }
                    sys::LORA_BUSY_PCT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_busy_pct()
                    }
                    sys::LORA_PEAK_DBM => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_peak_dbm()
                    }
                    _ => 0,
                };
                push(&mut stack, v)?;
            }
            op::SYS_STR => {
                let id = read_u8(code, &mut pc)?;
                let s = match id {
                    sys::NODE_NAME => String::from(host.node_name()),
                    sys::PUBKEY_SHORT => String::from(host.public_key_short()),
                    sys::LORA_FREQ => String::from(host.lora_freq_mhz()),
                    sys::LORA_PRESET => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.lora_preset())
                    }
                    sys::GPS_FIX_TYPE => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_fix_type())
                    }
                    sys::GPS_HDOP_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_hdop_str())
                    }
                    sys::GPS_LAT_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_lat_str())
                    }
                    sys::GPS_LON_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_lon_str())
                    }
                    sys::GPS_ALT_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_alt_str())
                    }
                    sys::GPS_SPEED_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_speed_str())
                    }
                    sys::GPS_HEADING_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_heading_str())
                    }
                    sys::GPS_SKY_SUMMARY => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_sky_summary())
                    }
                    sys::LORA_SPECTRUM_PATH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.lora_spectrum_path())
                    }
                    _ => String::new(),
                };
                let idx = push_string(&mut strings, s)?;
                push(&mut stack, idx)?;
            }
            op::SYS_ACT => {
                let id = read_u8(code, &mut pc)?;
                match id {
                    sys::PLAY_CHIME => {
                        require_perm(state.permissions, perm::AUDIO)?;
                        host.on_play_chime();
                    }
                    sys::SEND_ADVERT => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_send_advert();
                    }
                    _ => {}
                }
            }
            op::FMT_INT => {
                let prefix_id = i32::from(read_u16(code, &mut pc)?);
                let suffix_id = i32::from(read_u16(code, &mut pc)?);
                let val = pop(&mut stack)?;
                let prefix = get_string(&strings, prefix_id)?;
                let suffix = get_string(&strings, suffix_id)?;
                let formatted = format!("{prefix}{val}{suffix}");
                let idx = push_string(&mut strings, formatted)?;
                push(&mut stack, idx)?;
            }
            op::EMIT_SECTION => {
                let s_id = i32::from(read_u16(code, &mut pc)?);
                let text = get_string(&strings, s_id)?;
                push_widget(&mut widgets, HostWidget::SectionHeader { text })?;
            }
            op::EMIT_KPI => {
                let v2 = get_string(&strings, pop(&mut stack)?)?;
                let l2 = get_string(&strings, pop(&mut stack)?)?;
                let v1 = get_string(&strings, pop(&mut stack)?)?;
                let l1 = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::KpiRow { label1: l1, val1: v1, label2: l2, val2: v2 })?;
            }
            op::EMIT_CARD => {
                let body = get_string(&strings, pop(&mut stack)?)?;
                let title = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::InfoCard { title, body })?;
            }
            op::EMIT_BUTTON => {
                let action_id = read_i32(code, &mut pc)?;
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let subtitle = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let accent = read_u8(code, &mut pc)? != 0;
                push_widget(&mut widgets, HostWidget::ActionButton { action_id, label, subtitle, accent })?;
            }
            op::EMIT_TOGGLE => {
                let action_id = read_i32(code, &mut pc)?;
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let subtitle = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let checked = pop(&mut stack)? != 0;
                push_widget(&mut widgets, HostWidget::ToggleRow { action_id, label, subtitle, checked })?;
            }
            op::EMIT_BADGE => {
                let good = pop(&mut stack)? != 0;
                let value = get_string(&strings, pop(&mut stack)?)?;
                let label = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::StatusBadge { label, value, good })?;
            }
            op::EMIT_SKYPLOT => {
                require_perm(state.permissions, perm::GPS)?;
                let has_fix = pop(&mut stack)? != 0;
                let lon = get_string(&strings, pop(&mut stack)?)?;
                let lat = get_string(&strings, pop(&mut stack)?)?;
                let summary = get_string(&strings, pop(&mut stack)?)?;
                let fix_label = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::Skyplot { fix_label, summary, lat, lon, has_fix },
                )?;
            }
            op::EMIT_LINE_GRAPH => {
                let min_label = get_string(&strings, pop(&mut stack)?)?;
                let max_label = get_string(&strings, pop(&mut stack)?)?;
                let svg_path = get_string(&strings, pop(&mut stack)?)?;
                let title = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::LineGraph { title, svg_path, max_label, min_label },
                )?;
            }
            other => return Err(VmError::UnknownOpcode(other)),
        }
    }

    Ok(widgets)
}

fn require_perm(granted: u32, needed: u32) -> Result<(), VmError> {
    if (granted & needed) == needed {
        Ok(())
    } else {
        Err(VmError::PermissionDenied)
    }
}

fn push(stack: &mut Vec<i32>, v: i32) -> Result<(), VmError> {
    if stack.len() >= MAX_STACK {
        return Err(VmError::StackOverflow);
    }
    stack.push(v);
    Ok(())
}

fn pop(stack: &mut Vec<i32>) -> Result<i32, VmError> {
    stack.pop().ok_or(VmError::StackUnderflow)
}

fn binop(stack: &mut Vec<i32>, f: impl FnOnce(i32, i32) -> i32) -> Result<(), VmError> {
    let b = pop(stack)?;
    let a = pop(stack)?;
    push(stack, f(a, b))
}

fn push_string(strings: &mut Vec<String>, s: String) -> Result<i32, VmError> {
    if strings.len() >= MAX_STRINGS {
        return Err(VmError::StringLimitExceeded);
    }
    let idx = strings.len() as i32;
    strings.push(s);
    Ok(idx)
}

fn get_string(strings: &[String], idx: i32) -> Result<String, VmError> {
    let u = usize::try_from(idx).map_err(|_| VmError::BadString(idx))?;
    strings.get(u).cloned().ok_or(VmError::BadString(idx))
}

fn push_widget(widgets: &mut Vec<HostWidget>, w: HostWidget) -> Result<(), VmError> {
    if widgets.len() >= MAX_WIDGETS {
        return Err(VmError::WidgetLimitExceeded);
    }
    widgets.push(w);
    Ok(())
}

fn read_u8(code: &[u8], pc: &mut usize) -> Result<u8, VmError> {
    let v = *code.get(*pc).ok_or(VmError::BadProgram)?;
    *pc += 1;
    Ok(v)
}

fn read_u16(code: &[u8], pc: &mut usize) -> Result<u16, VmError> {
    if *pc + 2 > code.len() {
        return Err(VmError::BadProgram);
    }
    let v = u16::from_le_bytes([code[*pc], code[*pc + 1]]);
    *pc += 2;
    Ok(v)
}

fn read_i32(code: &[u8], pc: &mut usize) -> Result<i32, VmError> {
    if *pc + 4 > code.len() {
        return Err(VmError::BadProgram);
    }
    let v = i32::from_le_bytes([code[*pc], code[*pc + 1], code[*pc + 2], code[*pc + 3]]);
    *pc += 4;
    Ok(v)
}

/// Ergonomic assembler for building `MetisBytecodeV1` payloads in tools and tests.
#[derive(Default)]
pub struct ProgramBuilder {
    strings: Vec<String>,
    code: Vec<u8>,
}

impl ProgramBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, s: &str) -> u16 {
        if let Some(pos) = self.strings.iter().position(|x| x == s) {
            return pos as u16;
        }
        let idx = self.strings.len() as u16;
        self.strings.push(String::from(s));
        idx
    }

    pub fn pc(&self) -> u16 {
        self.code.len() as u16
    }

    pub fn push_i32(&mut self, v: i32) {
        self.code.push(op::PUSH_I32);
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    pub fn push_str(&mut self, s: &str) {
        let id = self.intern(s);
        self.push_i32(i32::from(id));
    }

    pub fn load_reg(&mut self, reg: u8) {
        self.code.extend_from_slice(&[op::LOAD_REG, reg]);
    }

    pub fn store_reg(&mut self, reg: u8) {
        self.code.extend_from_slice(&[op::STORE_REG, reg]);
    }

    pub fn add(&mut self) { self.code.push(op::ADD); }
    pub fn eq(&mut self) { self.code.push(op::EQ); }
    pub fn not(&mut self) { self.code.push(op::NOT); }
    pub fn load_event(&mut self) { self.code.push(op::LOAD_EVENT); }
    pub fn sys_i32(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_I32, id]); }
    pub fn sys_str(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_STR, id]); }
    pub fn sys_act(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_ACT, id]); }

    pub fn fmt_int(&mut self, prefix: &str, suffix: &str) {
        let p = self.intern(prefix);
        let s = self.intern(suffix);
        self.code.push(op::FMT_INT);
        self.code.extend_from_slice(&p.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
    }

    pub fn jump_if_zero_placeholder(&mut self) -> usize {
        self.code.push(op::JUMP_IF_ZERO);
        let patch_at = self.code.len();
        self.code.extend_from_slice(&0u16.to_le_bytes());
        patch_at
    }

    pub fn patch_jump(&mut self, patch_at: usize) {
        let target = (self.code.len() as u16).to_le_bytes();
        self.code[patch_at] = target[0];
        self.code[patch_at + 1] = target[1];
    }

    pub fn emit_section(&mut self, title: &str) {
        let id = self.intern(title);
        self.code.push(op::EMIT_SECTION);
        self.code.extend_from_slice(&id.to_le_bytes());
    }

    pub fn emit_kpi(&mut self) { self.code.push(op::EMIT_KPI); }
    pub fn emit_card(&mut self) { self.code.push(op::EMIT_CARD); }

    pub fn emit_button(&mut self, action_id: i32, label: &str, subtitle: &str, accent: bool) {
        let l = self.intern(label);
        let s = self.intern(subtitle);
        self.code.push(op::EMIT_BUTTON);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
        self.code.push(u8::from(accent));
    }

    pub fn emit_toggle(&mut self, action_id: i32, label: &str, subtitle: &str) {
        let l = self.intern(label);
        let s = self.intern(subtitle);
        self.code.push(op::EMIT_TOGGLE);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
    }

    pub fn emit_badge(&mut self) { self.code.push(op::EMIT_BADGE); }
    pub fn emit_skyplot(&mut self) { self.code.push(op::EMIT_SKYPLOT); }
    pub fn emit_line_graph(&mut self) { self.code.push(op::EMIT_LINE_GRAPH); }
    pub fn halt(&mut self) { self.code.push(op::HALT); }

    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.strings.len() as u16).to_le_bytes());
        for s in &self.strings {
            out.extend_from_slice(&(s.len() as u16).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&self.code);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockHost {
        chimes: u32,
        adverts: u32,
    }

    impl HostContext for MockHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { true }
        fn gps_sats(&self) -> i32 { 9 }
        fn gps_lat_e6(&self) -> i32 { 34_052_200 }
        fn gps_lon_e6(&self) -> i32 { -118_243_700 }
        fn on_play_chime(&mut self) { self.chimes += 1; }
        fn on_send_advert(&mut self) { self.adverts += 1; }
    }

    #[test]
    fn executes_interactive_counter_and_host_queries() {
        let mut b = ProgramBuilder::new();
        // If event == 1: reg[0] += 1; play chime
        b.load_event();
        b.push_i32(1);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.load_reg(0);
        b.push_i32(1);
        b.add();
        b.store_reg(0);
        b.sys_act(sys::PLAY_CHIME);
        b.patch_jump(skip);

        b.emit_section("NODE DIAGNOSTICS");
        b.push_str("Battery");
        b.sys_i32(sys::BATTERY_PCT);
        b.fmt_int("", "%");
        b.push_str("Taps");
        b.load_reg(0);
        b.fmt_int("", "");
        b.emit_kpi();
        b.emit_button(1, "Ping Chime", "Increment counter & play chime", true);
        b.halt();

        let payload = b.finish();
        let mut state = VmState::new(perm::AUDIO);
        let mut host = MockHost { chimes: 0, adverts: 0 };

        let w0 = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert_eq!(host.chimes, 0);
        assert_eq!(w0.len(), 3);
        assert_eq!(
            w0[1],
            HostWidget::KpiRow {
                label1: String::from("Battery"),
                val1: String::from("87%"),
                label2: String::from("Taps"),
                val2: String::from("0"),
            }
        );

        let w1 = run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert_eq!(host.chimes, 1);
        assert_eq!(
            w1[1],
            HostWidget::KpiRow {
                label1: String::from("Battery"),
                val1: String::from("87%"),
                label2: String::from("Taps"),
                val2: String::from("1"),
            }
        );
    }

    #[test]
    fn enforces_permissions_and_step_budget() {
        // Permission check: GPS query without PERM_GPS fails.
        let mut b = ProgramBuilder::new();
        b.sys_i32(sys::GPS_SATS);
        b.halt();
        let mut state = VmState::new(perm::NONE);
        let mut host = MockHost { chimes: 0, adverts: 0 };
        assert_eq!(run_tick(&b.finish(), &mut state, 0, &mut host), Err(VmError::PermissionDenied));

        // Infinite loop traps cleanly on MAX_STEPS.
        let loop_payload = [0u8, 0, op::JUMP, 0, 0];
        assert_eq!(run_tick(&loop_payload, &mut state, 0, &mut host), Err(VmError::StepLimitExceeded));
    }

    #[test]
    fn gnss_and_spectrum_syscalls_enforce_permissions_and_return_values() {
        let mut b = ProgramBuilder::new();
        b.push_str("Fix");
        b.sys_str(sys::GPS_FIX_TYPE);
        b.push_str("Noise");
        b.sys_i32(sys::LORA_NOISE_FLOOR_DBM);
        b.fmt_int("", " dBm");
        b.emit_kpi();
        b.halt();
        let payload = b.finish();

        let mut host = MockHost { chimes: 0, adverts: 0 };
        let mut denied = VmState::new(perm::GPS);
        assert_eq!(run_tick(&payload, &mut denied, 0, &mut host), Err(VmError::PermissionDenied));

        let mut allowed = VmState::new(perm::GPS | perm::RADIO_RX);
        let widgets = run_tick(&payload, &mut allowed, 0, &mut host).unwrap();
        assert_eq!(
            widgets[0],
            HostWidget::KpiRow {
                label1: String::from("Fix"),
                val1: String::from("Searching..."),
                label2: String::from("Noise"),
                val2: String::from("-116 dBm"),
            }
        );
    }
}
