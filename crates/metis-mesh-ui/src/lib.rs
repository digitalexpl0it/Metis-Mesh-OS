#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod focus;
pub mod screen_timeout;
pub mod scroll;
pub mod unlock;

slint::include_modules!();
