use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::paths;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GameFilter {
    #[default]
    Off,
    Tcp,
    Udp,
    All,
}

impl GameFilter {
    pub const ALL: [GameFilter; 4] = [GameFilter::Off, GameFilter::Tcp, GameFilter::Udp, GameFilter::All];

    pub fn label(self) -> &'static str {
        match self {
            GameFilter::Off => "Выкл",
            GameFilter::Tcp => "TCP",
            GameFilter::Udp => "UDP",
            GameFilter::All => "TCP+UDP",
        }
    }

    /// Значения %GameFilterTCP% / %GameFilterUDP% как в service.bat
    /// ("12" — заглушка, когда фильтр выключен).
    pub fn ports(self, tcp: &str, udp: &str) -> (String, String) {
        let off = "12".to_string();
        match self {
            GameFilter::Off => (off.clone(), off),
            GameFilter::Tcp => (tcp.to_string(), off),
            GameFilter::Udp => (off, udp.to_string()),
            GameFilter::All => (tcp.to_string(), udp.to_string()),
        }
    }
}

/// Для чего подбирать профиль: только Discord, только YouTube или для обоих.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Goal {
    #[default]
    Both,
    Discord,
    YouTube,
}

impl Goal {
    pub const ALL: [Goal; 3] = [Goal::Both, Goal::Discord, Goal::YouTube];

    pub fn label(self) -> &'static str {
        match self {
            Goal::Both => "Discord и YouTube",
            Goal::Discord => "Discord",
            Goal::YouTube => "YouTube",
        }
    }

    /// Подпись для переключателя.
    pub fn short(self) -> &'static str {
        match self {
            Goal::Both => "Оба",
            Goal::Discord => "Discord",
            Goal::YouTube => "YouTube",
        }
    }

    /// Нужен ли этот сервис ("Discord" / "YouTube").
    pub fn wants(self, service: &str) -> bool {
        match self {
            Goal::Both => true,
            Goal::Discord => service == "Discord",
            Goal::YouTube => service == "YouTube",
        }
    }
}

/// Режим YouTube WS из zapret 2.x (`utils\youtube_ws.enabled` в service.bat).
/// По умолчанию в zapret 2.0 включён `ws-disorder`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum YoutubeWs {
    Disabled,
    WsFake,
    #[default]
    WsDisorder,
    WsDisorder2,
}

impl YoutubeWs {
    pub const ALL: [YoutubeWs; 4] = [YoutubeWs::Disabled, YoutubeWs::WsFake, YoutubeWs::WsDisorder, YoutubeWs::WsDisorder2];

    pub fn label(self) -> &'static str {
        match self {
            YoutubeWs::Disabled => "Выкл",
            YoutubeWs::WsFake => "Fake",
            YoutubeWs::WsDisorder => "Disorder",
            YoutubeWs::WsDisorder2 => "Disorder 2",
        }
    }

    /// Имя режима в `utils\youtube_ws.enabled`.
    pub fn id(self) -> &'static str {
        match self {
            YoutubeWs::Disabled => "disabled",
            YoutubeWs::WsFake => "ws-fake",
            YoutubeWs::WsDisorder => "ws-disorder",
            YoutubeWs::WsDisorder2 => "ws-disorder2",
        }
    }

    /// (действия для ClientHello, доп. глобальные опции) — как в `:youtube_ws_status`.
    fn parts(self) -> Option<(&'static [&'static str], &'static [&'static str])> {
        match self {
            YoutubeWs::Disabled => None,
            YoutubeWs::WsFake => Some((
                &["--lua-desync=fake:blob=gz:tcp_seq=-10000:tcp_ack=-66000:ip_id=zero:repeats=5", "--lua-desync=multidisorder:pos=1,midsld:ip_id=zero"],
                &["--blob=gz:0x00000000"],
            )),
            YoutubeWs::WsDisorder => Some((&["--lua-desync=multidisorder:pos=1,midsld-1:ip_id=zero"], &[])),
            YoutubeWs::WsDisorder2 => Some((&["--lua-desync=multidisorder:pos=1,sld+2,midsld+2,endhost-3:ip_id=zero"], &[])),
        }
    }

    /// Значение `%YoutubeWSOptions%` (lua — путь к папке lua с разделителем на конце).
    pub fn options(self, lua: &str) -> Vec<String> {
        let Some((_, extra)) = self.parts() else { return Vec::new() };
        let mut v = vec![
            "--wf-tcp-empty=1".to_string(),
            "--ipcache-hostname=1".to_string(),
            format!("--lua-init=@{lua}wssize-compensate.lua"),
            format!("--lua-init=@{lua}wssize-retry.lua"),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    }

    /// Значение `%YoutubeWSProfile%`.
    pub fn profile(self) -> Vec<String> {
        let Some((actions, _)) = self.parts() else { return Vec::new() };
        let mut v: Vec<String> = [
            "--name=GooglevideoWS",
            "--filter-tcp=443",
            "--hostlist-domains=googlevideo.com",
            "--payload=all",
            "--in-range=-s1",
            "--lua-desync=wssize_first_retry",
            "--lua-desync=wssize_compensate",
            "--in-range=x",
            "--lua-desync=wssize:wsize=1:scale=1",
            "--payload=tls_client_hello",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(actions.iter().map(|s| s.to_string()));
        v.push("--new".into());
        v
    }
}

/// Всё, что влияет на аргументы запуска движка (кроме самого профиля).
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchOpts {
    pub game: GameFilter,
    pub game_tcp: String,
    pub game_udp: String,
    pub youtube_ws: YoutubeWs,
    /// Голос Discord: порты 2053–8443 обходить тем же методом, что и 443.
    pub voice_fix: bool,
}

impl Default for LaunchOpts {
    fn default() -> Self {
        Self {
            game: GameFilter::Off,
            game_tcp: DEFAULT_PORTS.into(),
            game_udp: DEFAULT_PORTS.into(),
            youtube_ws: YoutubeWs::WsDisorder,
            voice_fix: true,
        }
    }
}

pub const DEFAULT_PORTS: &str = "1024-65535";

fn default_ports() -> String {
    DEFAULT_PORTS.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "Системная",
            ThemeMode::Light => "Светлая",
            ThemeMode::Dark => "Тёмная",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct TestScore {
    pub ok: usize,
    pub total: usize,
    pub avg_ms: u64,
    /// Результат по каждому адресу (для окна с подробностями).
    #[serde(default)]
    pub details: Vec<TargetResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct TargetResult {
    pub url: String,
    /// Время ответа, если адрес открылся.
    pub ms: Option<u64>,
    /// Причина неудачи, если не открылся.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub selected_profile: Option<String>,
    pub game_filter: GameFilter,
    pub youtube_ws: YoutubeWs,
    /// Порты игрового фильтра (как пункты 5–7 в меню Game Filter service.bat).
    #[serde(default = "default_ports")]
    pub game_tcp: String,
    #[serde(default = "default_ports")]
    pub game_udp: String,
    /// Исправление «бесконечного подключения к RTC» в Discord (issue #18993).
    pub voice_fix: bool,
    /// Для чего подбирать профиль и следить за подключением.
    pub goal: Goal,
    pub autostart: bool,
    pub autoconnect: bool,
    pub check_updates: bool,
    pub disconnect_on_exit: bool,
    /// Автоматически переключать профиль, если текущий перестал работать.
    pub auto_switch: bool,
    pub theme: ThemeMode,
    pub scores: BTreeMap<String, TestScore>,
    pub skipped_app_version: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            selected_profile: None,
            game_filter: GameFilter::Off,
            youtube_ws: YoutubeWs::WsDisorder,
            game_tcp: DEFAULT_PORTS.into(),
            game_udp: DEFAULT_PORTS.into(),
            voice_fix: true,
            goal: Goal::Both,
            autostart: false,
            autoconnect: true,
            check_updates: true,
            disconnect_on_exit: false,
            auto_switch: true,
            theme: ThemeMode::System,
            scores: BTreeMap::new(),
            skipped_app_version: None,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        std::fs::read_to_string(paths::config_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Настройки запуска движка.
    pub fn launch(&self) -> LaunchOpts {
        LaunchOpts {
            game: self.game_filter,
            game_tcp: self.game_tcp.clone(),
            game_udp: self.game_udp.clone(),
            youtube_ws: self.youtube_ws,
            voice_fix: self.voice_fix,
        }
    }

    /// Подхватывает настройки, сделанные через service.bat (файлы в `utils`).
    pub fn sync_from_zapret(&mut self) {
        if let Some((mode, tcp, udp)) = crate::zsettings::read_game_filter() {
            self.game_filter = mode;
            self.game_tcp = tcp;
            self.game_udp = udp;
        }
        if let Some(yt) = crate::zsettings::read_youtube_ws() {
            self.youtube_ws = yt;
        }
    }

    pub fn save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(paths::config_file(), s);
        }
    }
}
