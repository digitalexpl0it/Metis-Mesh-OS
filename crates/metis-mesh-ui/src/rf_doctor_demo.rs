//! RF Doctor on hosts without a radio (simulator, web demo, UI tests): runs the
//! real `RF.MAP` bytecode against [`metis_mesh_core::rf_diag::DemoHost`] and
//! mirrors applied fixes into the Settings UI the way the firmware does.

use alloc::format;
use alloc::string::String;

use metis_mesh_core::mapp::{self, RuntimeKind};
use metis_mesh_core::mapp_vm::{self, VmState};
use metis_mesh_core::rf_diag::{fix, DemoHost};
use slint::SharedString;

use crate::mapp_bridge::{list_rows_to_model, widgets_to_model_with_waterfall};
use crate::MetisMeshWindow;

pub const APP_ID: &str = "rf_doctor";

pub struct RfDoctorDemo {
    payload: alloc::vec::Vec<u8>,
    vm: VmState,
    host: DemoHost,
    name: String,
    version: String,
}

impl RfDoctorDemo {
    /// Decodes a packaged `RF.MAP`; rejects other apps and non-bytecode bundles.
    pub fn new(raw: &[u8]) -> Result<Self, String> {
        let bundle = mapp::decode(raw).map_err(|e| format!("RF.MAP: {e:?}"))?;
        if bundle.manifest.id != APP_ID {
            return Err(format!("RF.MAP: unexpected app id {}", bundle.manifest.id));
        }
        if bundle.manifest.runtime != RuntimeKind::MetisBytecodeV1 {
            return Err(String::from("RF.MAP: not a bytecode app"));
        }
        Ok(Self {
            vm: VmState::new(bundle.manifest.permissions),
            name: bundle.manifest.name,
            version: bundle.manifest.version,
            payload: bundle.payload,
            host: DemoHost::new(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn host(&self) -> &DemoHost {
        &self.host
    }

    /// Shows the app as the active Market app and renders the first frame.
    pub fn open(&mut self, ui: &MetisMeshWindow, t_secs: u32) -> Result<(), String> {
        ui.set_market_active_app_id(SharedString::from(APP_ID));
        ui.set_market_active_app_name(SharedString::from(self.name.as_str()));
        ui.set_market_active_app_version(SharedString::from(self.version.as_str()));
        ui.set_market_active_app_storage(SharedString::from("demo"));
        self.tick(ui, 0, t_secs)
    }

    /// Advances demo time, runs one VM tick for `event` (0 = refresh), and
    /// pushes the widgets. VM errors are shown in the Market status banner.
    pub fn tick(&mut self, ui: &MetisMeshWindow, event: i32, t_secs: u32) -> Result<(), String> {
        self.host.advance(t_secs);
        match mapp_vm::run_tick(&self.payload, &mut self.vm, event, &mut self.host) {
            Ok(widgets) => {
                ui.set_market_host_widgets(widgets_to_model_with_waterfall(ui, &widgets, None));
                ui.set_market_host_list_rows(list_rows_to_model(&widgets));
                ui.set_market_status_banner(SharedString::new());
                ui.set_market_status_is_error(false);
            }
            Err(e) => {
                let msg = format!("RF Doctor stopped: {e:?}");
                ui.set_market_status_banner(SharedString::from(msg.as_str()));
                ui.set_market_status_is_error(true);
                return Err(msg);
            }
        }
        if let Some(code) = self.host.last_applied.take() {
            mirror_fix(ui, code);
        }
        Ok(())
    }
}

/// Same Settings properties the firmware engine sets for each fix.
fn mirror_fix(ui: &MetisMeshWindow, code: u8) {
    let msg = match code {
        fix::TX_MAX => {
            ui.set_tx_dbm_str(SharedString::from("22"));
            "TX power 22 dBm"
        }
        fix::WIFI_OFF => {
            ui.set_wifi_on(false);
            "Wi-Fi off"
        }
        fix::BT_OFF => {
            ui.set_bt_on(false);
            "Bluetooth off"
        }
        fix::GPS_OFF => {
            ui.set_gps_power_mode(SharedString::from("Off"));
            ui.set_gps_on(false);
            "GPS off"
        }
        fix::KBLIGHT_OFF => {
            ui.set_kb_light_label(SharedString::from("Off"));
            "Keyboard light off"
        }
        fix::CR_4_8 => {
            ui.set_cr_val(SharedString::from("8"));
            "Coding rate 4/8"
        }
        _ => return,
    };
    ui.set_toast_kind(SharedString::from("success"));
    ui.set_toast_title(SharedString::from("Fix applied"));
    ui.set_toast_message(SharedString::from(msg));
    ui.set_toast_visible(true);
}
