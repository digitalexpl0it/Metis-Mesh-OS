#![no_std]

extern crate alloc;

pub mod avatar;
pub mod battery;
pub mod models;
pub mod parser;

#[cfg(feature = "demo")]
pub mod demo;
