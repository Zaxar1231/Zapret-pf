//! Системные уведомления Windows (toast): приходят, даже когда окно свёрнуто в трей.

#[cfg(windows)]
mod imp {
    use crate::{paths, sys};
    use tauri_winrt_notification::{Duration, Toast};

    /// Идентификатор приложения для центра уведомлений.
    const AUMID: &str = "ZapretPF.App";

    /// Регистрирует приложение в центре уведомлений (имя и значок).
    /// Без этого Windows не покажет уведомление от неупакованного приложения.
    pub fn register() {
        let icon = paths::data_dir().join("icon.png");
        if !icon.exists() {
            let _ = std::fs::write(&icon, include_bytes!("../assets/icon.png"));
        }
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{AUMID}");
        let icon = icon.to_string_lossy().to_string();
        let _ = sys::run("reg", &["add", &key, "/v", "DisplayName", "/t", "REG_SZ", "/d", "Zapret PF", "/f"]);
        let _ = sys::run("reg", &["add", &key, "/v", "IconUri", "/t", "REG_SZ", "/d", &icon, "/f"]);
    }

    pub fn show(title: &str, text: &str) {
        let (title, text) = (title.to_string(), text.to_string());
        std::thread::spawn(move || {
            let _ = Toast::new(AUMID).title(&title).text1(&text).sound(None).duration(Duration::Short).show();
        });
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn register() {}
    pub fn show(_title: &str, _text: &str) {}
}

pub use imp::{register, show};
