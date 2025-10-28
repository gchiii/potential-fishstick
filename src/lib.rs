#![no_std]

pub const SSID: &str = env!("SSID");
pub const PASSWORD: &str = env!("PASSWORD");

pub mod ble_bas_peripheral;