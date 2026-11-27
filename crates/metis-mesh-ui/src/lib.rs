#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod focus;
pub mod unlock;

slint::include_modules!();
