//! Все файлы приложения живут рядом с исполняемым файлом (в папке установки):
//!   <install>\ZapretPF.exe
//!   <install>\zapret\        — файлы flowseal/zapret-discord-youtube (профили, bin, lists)
//!   <install>\data\          — настройки, журнал, временные файлы

use std::path::PathBuf;

pub fn install_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn zapret_dir() -> PathBuf {
    install_dir().join("zapret")
}

pub fn bin_dir() -> PathBuf {
    zapret_dir().join("bin")
}

pub fn lists_dir() -> PathBuf {
    zapret_dir().join("lists")
}

pub fn lua_dir() -> PathBuf {
    zapret_dir().join("lua")
}

/// Имена движка: zapret 2.x — `winws2.exe`, zapret 1.x — `winws.exe`.
pub const WINWS_NAMES: [&str; 2] = ["winws2.exe", "winws.exe"];

/// Путь к движку, который есть в установленной версии zapret.
pub fn winws_exe() -> PathBuf {
    let bin = bin_dir();
    WINWS_NAMES.iter().map(|n| bin.join(n)).find(|p| p.exists()).unwrap_or_else(|| bin.join(WINWS_NAMES[0]))
}

pub fn data_dir() -> PathBuf {
    let d = install_dir().join("data");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn tmp_dir() -> PathBuf {
    let d = data_dir().join("tmp");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn config_file() -> PathBuf {
    data_dir().join("config.json")
}

pub fn log_file() -> PathBuf {
    data_dir().join("winws.log")
}

pub fn zapret_installed() -> bool {
    WINWS_NAMES.iter().any(|n| bin_dir().join(n).exists())
}

/// Путь в стиле Windows с завершающим разделителем — как `%~dp0` в .bat.
pub fn with_trailing_sep(p: &std::path::Path) -> String {
    let mut s = p.to_string_lossy().to_string();
    if !s.ends_with('\\') && !s.ends_with('/') {
        s.push(std::path::MAIN_SEPARATOR);
    }
    s
}
