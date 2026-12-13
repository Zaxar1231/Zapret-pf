//! Настройки zapret в тех же файлах, что использует `service.bat`:
//! `utils\game_filter.enabled`, `utils\youtube_ws.enabled`, `lists\ipset-all.txt`,
//! `bin\ACTIVE_*_UDP.bin`. Благодаря этому приложение и service.bat видят одни и те же настройки.

use std::path::PathBuf;

use crate::config::{GameFilter, YoutubeWs};
use crate::paths;

const DEFAULT_RANGE: &str = "1024-65535";
/// Заглушка из service.bat: «пустой» список IPSet, ничего не совпадает.
const IPSET_NONE: &str = "203.0.113.113/32";

fn utils_dir() -> PathBuf {
    paths::zapret_dir().join("utils")
}

// ------------------------------------------------------------------ игровой фильтр

/// Проверка списка портов как в `:validate_game_filter_range`:
/// `1024-1934,1936-65535`, числа 1..=65535, начало не больше конца. Пробелы убираются.
pub fn validate_ports(s: &str) -> Option<String> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return None;
    }
    for item in s.split(',') {
        let (a, b) = item.split_once('-').unwrap_or((item, item));
        let num = |x: &str| -> Option<u32> {
            if x.is_empty() || x.len() > 5 || x.starts_with('0') || !x.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            x.parse().ok().filter(|n| *n <= 65535)
        };
        let (a, b) = (num(a)?, num(b)?);
        if a > b {
            return None;
        }
    }
    Some(s)
}

/// Игровой фильтр из `utils\game_filter.enabled`, если файл есть.
pub fn read_game_filter() -> Option<(GameFilter, String, String)> {
    let text = std::fs::read_to_string(utils_dir().join("game_filter.enabled")).ok()?;
    let mut mode = GameFilter::Off;
    let (mut tcp, mut udp) = (DEFAULT_RANGE.to_string(), DEFAULT_RANGE.to_string());
    for line in text.lines() {
        let line = line.trim();
        let (k, v) = line.split_once('=').unwrap_or((line, ""));
        match (k.to_ascii_lowercase().as_str(), v.trim()) {
            ("mode", m) => {
                mode = match m.to_ascii_lowercase().as_str() {
                    "all" => GameFilter::All,
                    "tcp" => GameFilter::Tcp,
                    "udp" => GameFilter::Udp,
                    _ => GameFilter::Off,
                }
            }
            // старый формат: просто «all», «tcp» или «udp» в строке
            ("all", "") => mode = GameFilter::All,
            ("tcp", "") => mode = GameFilter::Tcp,
            ("udp", "") => mode = GameFilter::Udp,
            ("tcp", r) => {
                if let Some(r) = validate_ports(r) {
                    tcp = r
                }
            }
            ("udp", r) => {
                if let Some(r) = validate_ports(r) {
                    udp = r
                }
            }
            _ => {}
        }
    }
    Some((mode, tcp, udp))
}

pub fn write_game_filter(mode: GameFilter, tcp: &str, udp: &str) {
    let m = match mode {
        GameFilter::Off => "disabled",
        GameFilter::All => "all",
        GameFilter::Tcp => "tcp",
        GameFilter::Udp => "udp",
    };
    let _ = std::fs::create_dir_all(utils_dir());
    let _ = std::fs::write(utils_dir().join("game_filter.enabled"), format!("mode={m}\r\ntcp={tcp}\r\nudp={udp}\r\n"));
}

// ------------------------------------------------------------------ YouTube WS

pub fn read_youtube_ws() -> Option<YoutubeWs> {
    let text = std::fs::read_to_string(utils_dir().join("youtube_ws.enabled")).ok()?;
    let mode = text.lines().find_map(|l| l.trim().strip_prefix("mode="))?.trim().to_ascii_lowercase();
    YoutubeWs::ALL.into_iter().find(|y| y.id() == mode)
}

pub fn write_youtube_ws(yt: YoutubeWs) {
    let _ = std::fs::create_dir_all(utils_dir());
    let _ = std::fs::write(utils_dir().join("youtube_ws.enabled"), format!("mode={}\r\n", yt.id()));
}

// ------------------------------------------------------------------ IPSet

/// Режим списка IPSet (`lists\ipset-all.txt`), как пункт 5 в service.bat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpsetMode {
    /// Обычный список адресов — обход только для них.
    Loaded,
    /// Заглушка — правила по IPSet не срабатывают.
    None,
    /// Пустой файл — правила по IPSet срабатывают для любых адресов.
    Any,
}

impl IpsetMode {
    pub const ALL: [IpsetMode; 3] = [IpsetMode::Loaded, IpsetMode::None, IpsetMode::Any];
    pub fn label(self) -> &'static str {
        match self {
            IpsetMode::Loaded => "Список",
            IpsetMode::None => "Выкл",
            IpsetMode::Any => "Все IP",
        }
    }
}

fn ipset_file() -> PathBuf {
    paths::lists_dir().join("ipset-all.txt")
}

fn ipset_backup() -> PathBuf {
    paths::lists_dir().join("ipset-all.txt.backup")
}

pub fn ipset_mode() -> IpsetMode {
    let text = std::fs::read_to_string(ipset_file()).unwrap_or_default();
    if text.trim().is_empty() {
        IpsetMode::Any
    } else if text.contains(IPSET_NONE) {
        IpsetMode::None
    } else {
        IpsetMode::Loaded
    }
}

/// Переключает режим IPSet. Настоящий список при этом хранится в `ipset-all.txt.backup`.
pub fn set_ipset_mode(mode: IpsetMode) -> Result<(), String> {
    let cur = ipset_mode();
    if cur == mode {
        return Ok(());
    }
    let (file, backup) = (ipset_file(), ipset_backup());
    // настоящий список уходит в резервную копию
    if cur == IpsetMode::Loaded {
        std::fs::copy(&file, &backup).map_err(|e| format!("не удалось сохранить список: {e}"))?;
    }
    match mode {
        IpsetMode::None => std::fs::write(&file, format!("{IPSET_NONE}\r\n")),
        IpsetMode::Any => std::fs::write(&file, ""),
        IpsetMode::Loaded => {
            let ok = std::fs::read_to_string(&backup).map(|t| !t.trim().is_empty() && !t.contains(IPSET_NONE)).unwrap_or(false);
            if !ok {
                return Err("Сохранённого списка нет. Нажмите «Обновить список IPSet» — он скачается и включится.".into());
            }
            std::fs::copy(&backup, &file).map(drop)
        }
    }
    .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ активные фейки

/// Какой фейковый пакет подменять (пункт 8 «Replace Active Fakes» в service.bat).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeSlot {
    /// Голосовые звонки Discord (UDP).
    Discord,
    /// Игровой фильтр (UDP).
    Game,
}

impl FakeSlot {
    pub fn file(self) -> &'static str {
        match self {
            FakeSlot::Discord => "ACTIVE_DISCORD_UDP.bin",
            FakeSlot::Game => "ACTIVE_GAME_UDP.bin",
        }
    }
}

fn file_hash(p: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let data = std::fs::read(p).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    Some(h.finish())
}

/// Доступные фейки — все `*.bin` из `bin`, кроме `ACTIVE_*`.
pub fn fake_files() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(paths::bin_dir())
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let stem = name.strip_suffix(".bin")?.to_string();
                    (!stem.starts_with("ACTIVE_")).then_some(stem)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Текущий фейк в слоте: имя файла с тем же содержимым.
pub fn current_fake(slot: FakeSlot) -> Option<String> {
    let active = file_hash(&paths::bin_dir().join(slot.file()))?;
    fake_files().into_iter().find(|f| file_hash(&paths::bin_dir().join(format!("{f}.bin"))) == Some(active))
}

pub fn set_fake(slot: FakeSlot, name: &str) -> Result<(), String> {
    let src = paths::bin_dir().join(format!("{name}.bin"));
    std::fs::copy(&src, paths::bin_dir().join(slot.file())).map(drop).map_err(|e| format!("не удалось заменить фейк: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_validation() {
        assert_eq!(validate_ports("1024-65535").as_deref(), Some("1024-65535"));
        assert_eq!(validate_ports(" 1024-1934, 1936-65535 ").as_deref(), Some("1024-1934,1936-65535"));
        assert_eq!(validate_ports("27015").as_deref(), Some("27015"));
        assert_eq!(validate_ports("0-10"), None);
        assert_eq!(validate_ports("100-10"), None);
        assert_eq!(validate_ports("70000"), None);
        assert_eq!(validate_ports("80,"), None);
        assert_eq!(validate_ports("abc"), None);
        assert_eq!(validate_ports(""), None);
    }
}
