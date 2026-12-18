#![no_std]

extern crate alloc;

pub mod audio;
pub mod avatar;
pub mod backup;
pub mod battery;
pub mod ble;
pub mod bonds;
pub mod companion;
pub mod contact_keys;
pub mod contact_share;
pub mod crc;
pub mod emoji;
pub mod emoji_pack;
pub mod fat32;
pub mod flash_blob;
pub mod flash_kv;
pub mod flash_log;
pub mod fxfer;
pub mod gps;
pub mod identity;
pub mod lang_pack;
#[cfg(feature = "littlefs")]
pub mod lfs_volume;
pub mod mapp;
pub mod mapp_vm;
pub mod map_tiles;
pub mod png;
pub mod claim_store;
pub mod mesh_crypto;
pub mod meshcore;
pub mod models;
pub mod ota;
pub mod parser;
pub mod records;
pub mod settings;
pub mod spectrum;
pub mod store;
pub mod theme;
pub mod theme_pack;
pub mod transfer;
pub mod wallpaper;

#[cfg(feature = "demo")]
pub mod demo;
