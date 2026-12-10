//! Bridge between `metis_mesh_core::mapp_vm::HostWidget` and Slint's flat `HostWidgetItem`.

use alloc::vec::Vec;
use metis_mesh_core::mapp_vm::HostWidget;
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use crate::graph_img::{render_polyline_image, rgba8_from_argb, ACCENT_CYAN};
use crate::{HostWidgetItem, MarketListRow, MarketRowButton, MetisMeshWindow, Theme};

fn empty_buttons() -> ModelRc<MarketRowButton> {
    ModelRc::new(VecModel::<MarketRowButton>::default())
}

/// Live Theme.accent as RGBA8 (custom packs + accent picker).
fn theme_accent_rgba(ui: &MetisMeshWindow) -> [u8; 4] {
    rgba8_from_argb(ui.global::<Theme>().get_accent().as_argb_encoded())
}

pub fn widgets_to_model(widgets: &[HostWidget]) -> ModelRc<HostWidgetItem> {
    let items: Vec<HostWidgetItem> = widgets
        .iter()
        .map(|w| widget_to_item(w, ACCENT_CYAN))
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// Like [`widgets_to_model`], but stamps the host-rendered spectrum raster
/// into any waterfall widget (the VM supplies labels only; the host owns the
/// sweep state and renders the trace + waterfall image). Line graphs stroke
/// with the live Theme accent from `ui`.
pub fn widgets_to_model_with_waterfall(
    ui: &MetisMeshWindow,
    widgets: &[HostWidget],
    waterfall: Option<Image>,
) -> ModelRc<HostWidgetItem> {
    let accent = theme_accent_rgba(ui);
    let items: Vec<HostWidgetItem> = widgets
        .iter()
        .map(|w| {
            let mut item = widget_to_item(w, accent);
            if item.kind.as_str() == "waterfall" {
                if let Some(img) = waterfall.clone() {
                    item.img = img;
                }
            }
            item
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

pub fn widget_to_item(w: &HostWidget, graph_stroke: [u8; 4]) -> HostWidgetItem {
    match w {
        HostWidget::SectionHeader { text } => HostWidgetItem {
            kind: SharedString::from("section"),
            action_id: 0,
            a: SharedString::from(text.as_str()),
            b: SharedString::new(),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::KpiRow {
            label1,
            val1,
            label2,
            val2,
        } => HostWidgetItem {
            kind: SharedString::from("kpi"),
            action_id: 0,
            a: SharedString::from(label1.as_str()),
            b: SharedString::from(val1.as_str()),
            c: SharedString::from(label2.as_str()),
            d: SharedString::from(val2.as_str()),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::InfoCard { title, body } => HostWidgetItem {
            kind: SharedString::from("card"),
            action_id: 0,
            a: SharedString::from(title.as_str()),
            b: SharedString::from(body.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::ActionButton {
            action_id,
            label,
            subtitle,
            accent,
        } => HostWidgetItem {
            kind: SharedString::from("button"),
            action_id: *action_id,
            a: SharedString::from(label.as_str()),
            b: SharedString::from(subtitle.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: *accent,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::ToggleRow {
            action_id,
            label,
            subtitle,
            checked,
        } => HostWidgetItem {
            kind: SharedString::from("toggle"),
            action_id: *action_id,
            a: SharedString::from(label.as_str()),
            b: SharedString::from(subtitle.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: *checked,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::StatusBadge { label, value, good } => HostWidgetItem {
            kind: SharedString::from("badge"),
            action_id: 0,
            a: SharedString::from(label.as_str()),
            b: SharedString::from(value.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: *good,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::Skyplot {
            fix_label,
            summary,
            lat,
            lon,
            has_fix,
        } => HostWidgetItem {
            kind: SharedString::from("skyplot"),
            action_id: 0,
            a: SharedString::from(fix_label.as_str()),
            b: SharedString::from(summary.as_str()),
            c: SharedString::from(lat.as_str()),
            d: SharedString::from(lon.as_str()),
            flag: *has_fix,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::LineGraph {
            title,
            svg_path,
            max_label,
            min_label,
        } => HostWidgetItem {
            kind: SharedString::from("graph"),
            action_id: 0,
            a: SharedString::from(title.as_str()),
            b: SharedString::from(svg_path.as_str()),
            c: SharedString::from(max_label.as_str()),
            d: SharedString::from(min_label.as_str()),
            flag: false,
            value: 0,
            img: render_polyline_image(svg_path, 264, 44, graph_stroke, 36),
            buttons: empty_buttons(),
        },
        HostWidget::Waterfall {
            title,
            left_label,
            center_label,
            right_label,
        } => HostWidgetItem {
            kind: SharedString::from("waterfall"),
            action_id: 0,
            a: SharedString::from(title.as_str()),
            b: SharedString::from(left_label.as_str()),
            c: SharedString::from(center_label.as_str()),
            d: SharedString::from(right_label.as_str()),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::Banner {
            action_id,
            message,
            button,
            accent,
        } => HostWidgetItem {
            kind: SharedString::from("banner"),
            action_id: *action_id,
            a: SharedString::from(message.as_str()),
            b: SharedString::from(button.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: *accent,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::ButtonRow { buttons } => HostWidgetItem {
            kind: SharedString::from("buttonrow"),
            action_id: 0,
            a: SharedString::new(),
            b: SharedString::new(),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: ModelRc::new(VecModel::from(
                buttons
                    .iter()
                    .map(|(action_id, label, accent)| MarketRowButton {
                        action_id: *action_id,
                        label: SharedString::from(label.as_str()),
                        accent: *accent,
                    })
                    .collect::<Vec<_>>(),
            )),
        },
        HostWidget::List { title, rows: _ } => HostWidgetItem {
            kind: SharedString::from("list"),
            action_id: 0,
            a: SharedString::from(title.as_str()),
            b: SharedString::new(),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::TextField {
            action_id,
            label,
            placeholder,
            value,
        } => HostWidgetItem {
            kind: SharedString::from("textfield"),
            action_id: *action_id,
            a: SharedString::from(label.as_str()),
            b: SharedString::from(placeholder.as_str()),
            c: SharedString::from(value.as_str()),
            d: SharedString::new(),
            flag: false,
            value: 0,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::Progress {
            label,
            pct,
            caption,
        } => HostWidgetItem {
            kind: SharedString::from("progress"),
            action_id: 0,
            a: SharedString::from(label.as_str()),
            b: SharedString::from(caption.as_str()),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: *pct,
            img: Image::default(),
            buttons: empty_buttons(),
        },
        HostWidget::ChoiceRow { options, selected } => HostWidgetItem {
            kind: SharedString::from("choicerow"),
            action_id: 0,
            a: SharedString::new(),
            b: SharedString::new(),
            c: SharedString::new(),
            d: SharedString::new(),
            flag: false,
            value: *selected,
            img: Image::default(),
            buttons: ModelRc::new(VecModel::from(
                options
                    .iter()
                    .map(|(action_id, label)| MarketRowButton {
                        action_id: *action_id,
                        label: SharedString::from(label.as_str()),
                        accent: *action_id == *selected,
                    })
                    .collect::<Vec<_>>(),
            )),
        },
    }
}

/// Extract list rows from the first `HostWidget::List` in `widgets` (empty if none).
pub fn list_rows_to_model(widgets: &[HostWidget]) -> ModelRc<MarketListRow> {
    let rows: Vec<MarketListRow> = widgets
        .iter()
        .find_map(|w| match w {
            HostWidget::List { rows, .. } => Some(
                rows.iter()
                    .map(|r| MarketListRow {
                        primary: SharedString::from(r.primary.as_str()),
                        secondary: SharedString::from(r.secondary.as_str()),
                        meta: SharedString::from(r.meta.as_str()),
                        accent: r.accent,
                        action_id: r.action_id,
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .unwrap_or_default();
    ModelRc::new(VecModel::from(rows))
}
