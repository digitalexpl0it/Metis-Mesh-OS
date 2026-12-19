#![cfg_attr(not(any(feature = "std", feature = "wasm")), no_std)]

extern crate alloc;

pub mod focus;
pub mod graph_img;
pub mod mapp_bridge;
pub mod qr_img;
pub mod pack_bridge;
pub mod passphrase;
#[cfg(any(feature = "std", feature = "wasm"))]
pub mod rf_doctor_demo;
pub mod screen_timeout;
pub mod scroll;
pub mod settings_bridge;
pub mod theme_catalog;
pub mod theme_preview;
pub mod unlock;

slint::include_modules!();
