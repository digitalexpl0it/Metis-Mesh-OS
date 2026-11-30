#![no_std]

extern crate alloc;

pub mod audio;
pub mod avatar;
pub mod backup;
pub mod battery;
pub mod crc;
pub mod emoji;
pub mod emoji_pack;
pub mod fat32;
pub mod flash_blob;
pub mod flash_kv;
pub mod flash_log;
pub mod gps;
pub mod identity;
#[cfg(feature = "littlefs")]
pub mod lfs_volume;
pub mod meshcore;
pub mod models;
pub mod ota;
pub mod parser;
pub mod records;
pub mod settings;
pub mod store;

#[cfg(feature = "demo")]
pub mod demo;
