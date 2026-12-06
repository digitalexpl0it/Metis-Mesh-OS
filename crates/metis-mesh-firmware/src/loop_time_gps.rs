//! Wall-clock helpers used by the render loop / GNSS path.

use metis_mesh_core::gps::{format_date_long, format_time_hm, parse_tz_offset_secs};
use metis_mesh_ui::MetisMeshWindow;
use slint::SharedString;

#[inline(never)]
pub fn apply_clock_to_ui(ui: &MetisMeshWindow, now_unix: u32) {
    let tz = parse_tz_offset_secs(ui.get_timezone().as_str());
    let use_24h = ui.get_use_24h();
    let t_full = format_time_hm(now_unix, tz, use_24h);
    let (t_hm, t_ampm) = if use_24h {
        (t_full.as_str(), "")
    } else if let Some((hm, ap)) = t_full.rsplit_once(' ') {
        (hm, ap)
    } else {
        (t_full.as_str(), "")
    };
    let d_str = format_date_long(now_unix, tz);
    ui.set_time_str(SharedString::from(t_hm));
    ui.set_ampm_str(SharedString::from(t_ampm));
    ui.set_date_str(SharedString::from(d_str.as_str()));
}
