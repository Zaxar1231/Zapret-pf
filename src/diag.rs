//! «Решение проблем»: проверки из `service.bat` (пункт Run Diagnostics) и исправления
//! в один клик — hosts для Discord, конфликтующие службы, зависший WinDivert, кеш Discord.

use std::path::PathBuf;

use crate::{paths, sys, updater, zapret};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Warn,
    Error,
}

/// Что можно исправить кнопкой.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fix {
    /// Остановить и удалить службы других обходчиков (GoodbyeDPI и т.п.) и их WinDivert.
    RemoveServices(Vec<String>),
    /// WinDivert остался работать без движка — остановить и удалить.
    ResetWinDivert,
    /// Выключить системный прокси Windows.
    DisableProxy,
    /// Переустановить zapret (например, антивирус удалил WinDivert64.sys).
    ReinstallZapret,
}

#[derive(Clone, Debug)]
pub struct Problem {
    pub level: Level,
    pub title: String,
    pub detail: String,
    pub fix: Option<Fix>,
}

impl Problem {
    fn new(level: Level, title: impl Into<String>, detail: impl Into<String>, fix: Option<Fix>) -> Self {
        Self { level, title: title.into(), detail: detail.into(), fix }
    }
}

/// Все проверки. Возвращает только найденные проблемы.
pub fn run_checks() -> Vec<Problem> {
    let mut v = Vec::new();
    if !cfg!(windows) {
        return v;
    }
    let lower = |o: Option<std::process::Output>| o.map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase()).unwrap_or_default();
    // все запущенные службы одним вызовом
    let services = lower(sys::run("sc", &["query"]));
    let has_service = |name: &str| sys::run_ok("sc", &["query", name]);

    if !lower(sys::run("sc", &["query", "BFE"])).contains("running") {
        v.push(Problem::new(
            Level::Error,
            "Служба «Модуль фильтрации» (BFE) не запущена",
            "Без неё zapret не работает. Включите службу «Base Filtering Engine» в services.msc и перезагрузите компьютер.",
            None,
        ));
    }

    if !paths::bin_dir().join("WinDivert64.sys").exists() && paths::zapret_installed() {
        v.push(Problem::new(
            Level::Error,
            "Нет файла WinDivert64.sys",
            "Скорее всего, его удалил антивирус. Переустановите zapret и добавьте папку приложения в исключения антивируса.",
            Some(Fix::ReinstallZapret),
        ));
    }

    // другие обходчики, которые держат свой WinDivert
    let conflicts: Vec<String> =
        ["GoodbyeDPI", "discordfix_zapret", "winws1", "winws2", "zapret"].iter().filter(|s| has_service(s)).map(|s| s.to_string()).collect();
    if !conflicts.is_empty() {
        v.push(Problem::new(
            Level::Error,
            "Мешают другие обходы блокировок",
            format!("Найдены службы: {}. Они перехватывают тот же трафик.", conflicts.join(", ")),
            Some(Fix::RemoveServices(conflicts)),
        ));
    }

    let windivert = lower(sys::run("sc", &["query", "WinDivert"]));
    if !zapret::is_running() && (windivert.contains("running") || windivert.contains("stop_pending")) {
        v.push(Problem::new(
            Level::Warn,
            "Драйвер WinDivert работает без zapret",
            "Остался от прошлого запуска или от другой программы и может мешать.",
            Some(Fix::ResetWinDivert),
        ));
    }

    if let Some(server) = system_proxy() {
        v.push(Problem::new(
            Level::Warn,
            "Включён системный прокси",
            format!("Адрес: {server}. Если вы им не пользуетесь, выключите — он может ломать интернет вместе с zapret."),
            Some(Fix::DisableProxy),
        ));
    }

    if lower(sys::run("tasklist", &["/FI", "IMAGENAME eq AdguardSvc.exe"])).contains("adguardsvc.exe") {
        v.push(Problem::new(Level::Warn, "Запущен AdGuard", "AdGuard может мешать работе Discord вместе с zapret.", None));
    }
    let known: [(&[&str], &str, &str); 4] = [
        (&["killer"], "Killer Network", "Службы Killer конфликтуют с zapret. Удалите Killer Control Center или отключите его службы."),
        (&["intel", "connectivity", "network"], "Intel Connectivity Network Service", "Конфликтует с zapret. Отключите эту службу в services.msc."),
        (&["smartbyte"], "SmartByte", "Конфликтует с zapret. Отключите SmartByte в services.msc или удалите его."),
        (&["tracsrvwrapper"], "Check Point", "Check Point конфликтует с zapret. Попробуйте его удалить."),
    ];
    for (words, name, detail) in known {
        let found = services.lines().any(|l| l.contains("service_name") && words.iter().all(|w| l.contains(w)));
        if found {
            v.push(Problem::new(Level::Error, format!("Найден {name}"), detail, None));
        }
    }

    let vpn: Vec<String> = services
        .lines()
        .filter_map(|l| l.trim().strip_prefix("service_name:"))
        .map(|s| s.trim().to_string())
        .filter(|s| s.contains("vpn") || s.contains("happservice"))
        .collect();
    if !vpn.is_empty() {
        v.push(Problem::new(
            Level::Warn,
            "Работает VPN",
            format!("Службы: {}. Некоторые VPN конфликтуют с zapret — выключите VPN, если что-то не работает.", vpn.join(", ")),
            None,
        ));
    }

    let hosts = std::fs::read_to_string(hosts_path()).unwrap_or_default().to_lowercase();
    if hosts.lines().any(|l| !l.trim_start().starts_with('#') && (l.contains("youtube.com") || l.contains("youtu.be"))) {
        v.push(Problem::new(
            Level::Warn,
            "В файле hosts есть записи YouTube",
            "Они могут мешать открывать YouTube. Проверьте C:\\Windows\\System32\\drivers\\etc\\hosts.",
            None,
        ));
    }
    v
}

fn system_proxy() -> Option<String> {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let q = |name: &str| sys::run("reg", &["query", key, "/v", name]).map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    if !q("ProxyEnable").contains("0x1") {
        return None;
    }
    let server = q("ProxyServer").lines().find_map(|l| l.split("REG_SZ").nth(1).map(|s| s.trim().to_string())).unwrap_or_default();
    Some(if server.is_empty() { "не указан".into() } else { server })
}

fn remove_service(name: &str) {
    let _ = sys::run("net", &["stop", name]);
    let _ = sys::run("sc", &["delete", name]);
}

pub fn apply(fix: &Fix) -> Result<String, String> {
    match fix {
        Fix::RemoveServices(list) => {
            for s in list {
                remove_service(s);
            }
            for s in ["WinDivert", "WinDivert14"] {
                remove_service(s);
            }
            Ok("Службы удалены. Если что-то осталось — перезагрузите компьютер".into())
        }
        Fix::ResetWinDivert => {
            remove_service("WinDivert");
            Ok("WinDivert остановлен".into())
        }
        Fix::DisableProxy => {
            let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
            if sys::run_ok("reg", &["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "0", "/f"]) {
                Ok("Системный прокси выключен".into())
            } else {
                Err("Не удалось выключить прокси".into())
            }
        }
        Fix::ReinstallZapret => Err("Нажмите «Переустановить» в разделе «Обновления»".into()),
    }
}

// ------------------------------------------------------------------ hosts

const BEGIN: &str = "# >>> Zapret PF: zapret-discord-youtube";
const END: &str = "# <<< Zapret PF";

pub fn hosts_path() -> PathBuf {
    #[cfg(test)]
    if let Ok(p) = std::env::var("ZPF_TEST_HOSTS") {
        return PathBuf::from(p);
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(root).join(r"System32\drivers\etc\hosts")
}

/// Записи из `.service/hosts` zapret: свежие с GitHub или из установленной копии.
fn upstream_hosts() -> Result<String, String> {
    updater::fetch_hosts().or_else(|_| std::fs::read_to_string(paths::zapret_dir().join(".service").join("hosts")).map_err(|e| e.to_string()))
}

fn meaningful(text: &str) -> Vec<String> {
    text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty() && !l.starts_with('#')).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostsState {
    /// Все записи на месте.
    Ok,
    /// Записей нет или они устарели.
    Missing,
    /// Наш блок есть, но записи устарели.
    Outdated,
}

/// Проверка как в service.bat: есть ли в hosts первая и последняя запись zapret.
pub fn hosts_state(upstream: &str) -> HostsState {
    let text = String::from_utf8_lossy(&std::fs::read(hosts_path()).unwrap_or_default()).to_string();
    let have: Vec<String> = meaningful(&text);
    let want = meaningful(upstream);
    if want.iter().all(|l| have.contains(l)) {
        HostsState::Ok
    } else if text.contains(BEGIN) {
        HostsState::Outdated
    } else {
        HostsState::Missing
    }
}

/// Убирает наш блок из текста hosts.
fn strip_block(text: &str) -> String {
    let mut out = Vec::new();
    let mut inside = false;
    for l in text.lines() {
        if l.trim() == BEGIN {
            inside = true;
            continue;
        }
        if inside {
            if l.trim() == END {
                inside = false;
            }
            continue;
        }
        out.push(l);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out.join("\r\n")
}

fn write_hosts(text: &[u8]) -> Result<(), String> {
    let p = hosts_path();
    // атрибут «только чтение» мешает записи
    let _ = sys::run("attrib", &["-r", &p.to_string_lossy()]);
    std::fs::write(&p, text).map_err(|e| {
        format!("не удалось записать hosts ({e}). Возможно, запись блокирует антивирус — разрешите её или добавьте приложение в исключения")
    })?;
    let _ = sys::run("ipconfig", &["/flushdns"]);
    Ok(())
}

/// Текущий hosts как байты: файла может не быть, а комментарии бывают не в UTF-8.
fn read_hosts_bytes() -> Result<Vec<u8>, String> {
    match std::fs::read(hosts_path()) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("не удалось прочитать hosts ({e}). Возможно, доступ блокирует антивирус")),
    }
}

/// Добавляет (или обновляет) записи zapret в hosts. Старый файл сохраняется в data\hosts.backup.
pub fn add_hosts() -> Result<(), String> {
    let up = upstream_hosts()?;
    let lines = meaningful(&up);
    if lines.is_empty() {
        return Err("список записей пуст".into());
    }
    let cur = read_hosts_bytes()?;
    let backup = paths::data_dir().join("hosts.backup");
    if !backup.exists() {
        let _ = std::fs::write(&backup, &cur);
    }
    let block = format!("\r\n\r\n{BEGIN}\r\n{}\r\n{END}\r\n", lines.join("\r\n"));
    match String::from_utf8(cur) {
        Ok(text) => write_hosts((strip_block(&text) + &block).as_bytes()),
        // не UTF-8 (например, комментарии в cp1251): файл не трогаем, только дописываем в конец
        Err(e) => {
            let mut bytes = e.into_bytes();
            if bytes.windows(BEGIN.len()).any(|w| w == BEGIN.as_bytes()) {
                return Err("hosts в необычной кодировке — обновите записи вручную".into());
            }
            while bytes.last().is_some_and(|b| b.is_ascii_whitespace()) {
                bytes.pop();
            }
            bytes.extend_from_slice(block.as_bytes());
            write_hosts(&bytes)
        }
    }
}

pub fn remove_hosts() -> Result<(), String> {
    let text = String::from_utf8(read_hosts_bytes()?).map_err(|_| "hosts в необычной кодировке — уберите записи вручную".to_string())?;
    write_hosts((strip_block(&text) + "\r\n").as_bytes())
}

/// Проверка без сети: используем копию из установленного zapret.
pub fn hosts_state_local() -> HostsState {
    match std::fs::read_to_string(paths::zapret_dir().join(".service").join("hosts")) {
        Ok(up) => hosts_state(&up),
        Err(_) => HostsState::Missing,
    }
}

pub fn hosts_added_by_us() -> bool {
    String::from_utf8_lossy(&std::fs::read(hosts_path()).unwrap_or_default()).contains(BEGIN)
}

// ------------------------------------------------------------------ кеш Discord

/// Очистка кеша Discord (как в service.bat): закрывает Discord и удаляет Cache, Code Cache, GPUCache.
pub fn clear_discord_cache() -> Result<String, String> {
    let appdata = std::env::var("APPDATA").map_err(|_| "не найдена папка AppData".to_string())?;
    let mut done = Vec::new();
    for (exe, dir, name) in [
        ("Discord.exe", "discord", "Discord"),
        ("DiscordPTB.exe", "discordptb", "Discord PTB"),
        ("DiscordCanary.exe", "discordcanary", "Discord Canary"),
        ("DiscordDevelopment.exe", "discorddevelopment", "Discord Development"),
    ] {
        let base = PathBuf::from(&appdata).join(dir);
        if !base.exists() {
            continue;
        }
        sys::kill_process(exe);
        std::thread::sleep(std::time::Duration::from_millis(500));
        for sub in ["Cache", "Code Cache", "GPUCache"] {
            let _ = std::fs::remove_dir_all(base.join(sub));
        }
        done.push(name);
    }
    if done.is_empty() {
        Err("Discord не найден".into())
    } else {
        Ok(format!("Кеш очищен: {}. Запустите Discord заново", done.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Полный цикл на настоящем `.service/hosts` из zapret (ZAPRET_SRC) и временном hosts.
    #[test]
    #[ignore]
    fn hosts_add_remove() {
        let src = std::env::var("ZAPRET_SRC").expect("ZAPRET_SRC");
        let up = std::fs::read_to_string(PathBuf::from(src).join(".service").join("hosts")).unwrap();
        let dir = std::env::temp_dir().join(format!("zpf-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "# Copyright (c) Microsoft\r\n127.0.0.1 localhost\r\n").unwrap();
        std::env::set_var("ZPF_TEST_HOSTS", &hosts);
        assert_eq!(hosts_state(&up), HostsState::Missing);
        // add_hosts качает свежий список; для теста пишем блок из локального файла тем же кодом
        let lines = meaningful(&up);
        let text = format!("{}\r\n\r\n{BEGIN}\r\n{}\r\n{END}\r\n", strip_block(&std::fs::read_to_string(&hosts).unwrap()), lines.join("\r\n"));
        std::fs::write(&hosts, &text).unwrap();
        assert_eq!(hosts_state(&up), HostsState::Ok);
        assert!(hosts_added_by_us());
        // устаревший блок
        let old = text.replacen(&lines[0], "1.1.1.1 old.example", 1);
        std::fs::write(&hosts, &old).unwrap();
        assert_eq!(hosts_state(&up), HostsState::Outdated);
        let _ = remove_hosts();
        assert_eq!(std::fs::read_to_string(&hosts).unwrap(), "# Copyright (c) Microsoft\r\n127.0.0.1 localhost\r\n");
        assert_eq!(hosts_state(&up), HostsState::Missing);
        // не UTF-8: содержимое сохраняется байт в байт, блок дописывается в конец
        let cp1251: &[u8] = b"# \xcf\xf0\xe8\xec\xe5\xf0\r\n127.0.0.1 localhost\r\n";
        std::fs::write(&hosts, cp1251).unwrap();
        let bytes = read_hosts_bytes().unwrap();
        assert!(String::from_utf8(bytes.clone()).is_err());
        assert!(remove_hosts().is_err());
        assert_eq!(std::fs::read(&hosts).unwrap(), cp1251);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hosts_block_roundtrip() {
        let orig = "127.0.0.1 localhost\r\n# comment\r\n";
        let with = format!("{}\r\n\r\n{BEGIN}\r\n1.2.3.4 discord.com\r\n{END}\r\n", orig.trim_end());
        assert_eq!(strip_block(&with), "127.0.0.1 localhost\r\n# comment");
        assert_eq!(strip_block(orig), "127.0.0.1 localhost\r\n# comment");
        assert_eq!(meaningful("# x\n\n1.2.3.4   a.com\n"), vec!["1.2.3.4 a.com"]);
    }
}
