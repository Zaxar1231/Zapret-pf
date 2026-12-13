//! Интерфейс приложения: главный экран «как у VPN» и экран настроек.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{pos2, vec2, Align, Align2, Color32, CornerRadius, Layout, Rect, Sense, Stroke, StrokeKind, Theme, Ui};

use crate::config::{Config, GameFilter, Goal, TestScore, ThemeMode, YoutubeWs};
use crate::zsettings::{self, FakeSlot, IpsetMode};
use crate::profiles::{self, Profile};
use crate::theme::{self, Palette};
use crate::tester::{self, TestEvent};
use crate::updater::{self, AppUpdate};
use crate::widgets::{self, ButtonKind, Icon};
use crate::{diag, paths, sys, zapret};

enum Msg {
    Running(bool),
    Connected(Result<String, String>),
    Disconnected,
    Test(TestEvent),
    ZapretRemote(Result<String, String>),
    AppUpdate(Result<Option<AppUpdate>, String>, bool),
    Progress(String),
    ZapretUpdated(Result<String, String>, bool),
    AppUpdateStarted(Result<(), String>),
    Info(String),
    /// Файлы zapret изменились — перечитать настройки и переподключиться.
    ZsChanged,
    /// Результат проверки компьютера.
    Diag(Vec<diag::Problem>),
    /// Записи hosts изменены (или нет) — сообщение и новое состояние.
    Hosts(String, diag::HostsState),
    /// Результат фоновой проверки: (оценка, есть ли интернет).
    Health(TestScore, bool),
}

#[derive(Clone, PartialEq)]
enum Busy {
    None,
    Connecting,
    Disconnecting,
    /// `auto` — аварийное переключение (текущий профиль перестал работать).
    Testing { index: usize, total: usize, profile: String, auto: bool },
    UpdatingZapret(String),
    UpdatingApp(String),
}

#[derive(PartialEq)]
enum Screen {
    Main,
    Settings,
    Help,
}

pub struct ZapretApp {
    cfg: Config,
    profiles: Vec<Profile>,
    connected: bool,
    busy: Busy,
    screen: Screen,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    cancel: Arc<AtomicBool>,
    pause_poll: Arc<AtomicBool>,
    zapret_local: Option<String>,
    zapret_remote: Option<String>,
    zapret_check_error: Option<String>,
    app_update: Option<AppUpdate>,
    app_checked: bool,
    service_conflict: bool,
    snackbar: Option<(String, Instant)>,
    connected_since: Option<Instant>,
    minimize_once: bool,
    // автопереключение
    last_health: Instant,
    health_running: bool,
    health_failures: u32,
    crash_times: Vec<Instant>,
    failover_from: Option<String>,
    /// Когда текущий профиль проверялся в последний раз.
    last_checked: Option<Instant>,
    /// Последняя проверка не нашла интернета вовсе.
    offline: bool,
    /// Показывать все профили, а не только лучшие.
    show_all: bool,
    /// Порядок компактного списка; во время подбора не меняется, чтобы строки не прыгали.
    compact_order: Vec<usize>,
    /// После неудачного аварийного подбора не повторять его какое-то время.
    failover_pause_until: Option<Instant>,
    /// Следующая проверка — первая после подключения.
    first_check: bool,
    /// Окно на переднем плане (иначе важные события дублируются уведомлением).
    focused: bool,
    /// Состояние файлов zapret для экрана настроек (читается при его открытии).
    zs: Option<ZState>,
    /// Поля ввода портов игрового фильтра.
    ports_edit: (String, String),
    /// Раскрыт блок «Для опытных» в настройках.
    show_advanced: bool,
    /// Результат проверки компьютера (`None` — идёт проверка).
    problems: Option<Vec<diag::Problem>>,
    /// Записи Discord в hosts.
    hosts: Option<diag::HostsState>,
    // трей
    #[cfg(windows)]
    tray: Option<crate::tray::Tray>,
    #[cfg(windows)]
    tray_rx: Option<Receiver<crate::tray::TrayCmd>>,
    quitting: bool,
    hide_once: bool,
    /// Профиль, для которого открыто окно с подробностями проверки.
    details_for: Option<String>,
    /// Счётчик вызовов logic() — признак, что интерфейс не завис.
    frames: Arc<std::sync::atomic::AtomicU64>,
}

/// Настройки, которые хранятся в файлах zapret (общие с service.bat).
struct ZState {
    ipset: IpsetMode,
    fakes: Vec<String>,
    discord_fake: Option<String>,
    game_fake: Option<String>,
}

impl ZState {
    fn load() -> Self {
        Self {
            ipset: zsettings::ipset_mode(),
            fakes: zsettings::fake_files(),
            discord_fake: zsettings::current_fake(FakeSlot::Discord),
            game_fake: zsettings::current_fake(FakeSlot::Game),
        }
    }
}

/// Понятное имя фейка: `quic_initial_www_google_com` → «QUIC · www.google.com».
fn fake_label(name: &str) -> String {
    let (kind, rest) = if let Some(r) = name.strip_prefix("quic_initial_") {
        ("QUIC", r)
    } else if let Some(r) = name.strip_prefix("tls_clienthello_") {
        ("TLS", r)
    } else {
        return name.to_uppercase();
    };
    // хвост «_2», «_3» — вариант того же сайта
    let (host, var) = match rest.rsplit_once('_') {
        Some((h, v)) if v.chars().all(|c| c.is_ascii_digit()) => (h, format!(" ({v})")),
        _ => (rest, String::new()),
    };
    format!("{kind} · {}{var}", host.replace('_', "."))
}

/// Как часто проверять, что текущий профиль ещё работает.
const HEALTH_INTERVAL: Duration = Duration::from_secs(60);
/// Первая проверка после подключения: сразу видно, что профиль действительно работает.
const FIRST_CHECK: Duration = Duration::from_secs(4);
/// Повторная проверка после сбоя, прежде чем переключаться.
const RECHECK: Duration = Duration::from_secs(15);

impl ZapretApp {
    pub fn new(cc: &eframe::CreationContext<'_>, autostart: bool, instance: Option<std::net::TcpListener>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        let mut cfg = Config::load();
        cfg.sync_from_zapret();
        apply_theme_pref(&cc.egui_ctx, cfg.theme);

        let (tx, rx) = channel();
        let mut app = Self {
            profiles: profiles::load_profiles(),
            connected: zapret::is_running(),
            busy: Busy::None,
            screen: Screen::Main,
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            pause_poll: Arc::new(AtomicBool::new(false)),
            zapret_local: zapret::local_version(),
            zapret_remote: None,
            zapret_check_error: None,
            app_update: None,
            app_checked: false,
            service_conflict: sys::service_exists("zapret"),
            snackbar: None,
            connected_since: None,
            minimize_once: autostart,
            last_health: Instant::now(),
            health_running: false,
            health_failures: 0,
            crash_times: Vec::new(),
            failover_from: None,
            last_checked: None,
            offline: false,
            show_all: false,
            compact_order: Vec::new(),
            failover_pause_until: None,
            first_check: false,
            focused: true,
            zs: None,
            ports_edit: (String::new(), String::new()),
            show_advanced: false,
            problems: None,
            hosts: None,
            #[cfg(windows)]
            tray: None,
            #[cfg(windows)]
            tray_rx: None,
            quitting: false,
            hide_once: false,
            details_for: None,
            frames: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cfg,
        };
        #[cfg(windows)]
        {
            let (ttx, trx) = channel();
            app.tray = crate::tray::Tray::new(ttx, cc.egui_ctx.clone());
            if app.tray.is_some() {
                app.tray_rx = Some(trx);
                // при автозапуске сразу прячемся в трей
                if app.minimize_once {
                    app.minimize_once = false;
                    app.hide_once = true;
                }
            }
        }
        if app.connected {
            app.connected_since = Some(Instant::now());
        }
        if app.cfg.selected_profile.as_ref().map(|s| !app.profiles.iter().any(|p| &p.id == s)).unwrap_or(true) {
            app.cfg.selected_profile = app.best_scored().or_else(|| app.profiles.first().map(|p| p.id.clone()));
        }
        app.cfg.autostart = sys::autostart_enabled();

        app.spawn_status_poll();
        std::thread::spawn(crate::notify::register);
        if let Some(l) = instance {
            let ctx = cc.egui_ctx.clone();
            let frames = app.frames.clone();
            std::thread::spawn(move || {
                use std::io::Write;
                for mut s in l.incoming().flatten() {
                    Self::show_window(&ctx);
                    ctx.request_repaint();
                    // отвечаем «ok», только если интерфейс живой (кадр обработан)
                    let before = frames.load(Ordering::Relaxed);
                    let t = Instant::now();
                    while frames.load(Ordering::Relaxed) == before && t.elapsed() < Duration::from_secs(3) {
                        ctx.request_repaint();
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if frames.load(Ordering::Relaxed) != before {
                        let _ = s.write_all(b"ok");
                    }
                }
            });
        }
        if !paths::zapret_installed() {
            app.notify("Файлы zapret не найдены — нажмите «Скачать zapret»");
        } else if app.cfg.autoconnect && !app.connected && !app.service_conflict {
            app.connect();
        }
        app
    }

    // ------------------------------------------------------------ helpers

    fn send(tx: &Sender<Msg>, ctx: &egui::Context, m: Msg) {
        let _ = tx.send(m);
        ctx.request_repaint();
    }

    fn bg(&self, f: impl FnOnce(Sender<Msg>, egui::Context) + Send + 'static) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || f(tx, ctx));
    }

    fn notify(&mut self, s: impl Into<String>) {
        self.snackbar = Some((s.into(), Instant::now()));
    }

    /// Важное событие: в окне — снекбар, а если окно свёрнуто или в трее —
    /// ещё и уведомление Windows.
    fn alert(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.focused {
            crate::notify::show("Zapret PF", &s);
        }
        self.notify(s);
    }

    fn selected(&self) -> Option<&Profile> {
        let id = self.cfg.selected_profile.as_ref()?;
        self.profiles.iter().find(|p| &p.id == id)
    }

    fn best_scored(&self) -> Option<String> {
        let mut best: Option<(&String, &TestScore)> = None;
        for (k, v) in &self.cfg.scores {
            if !self.profiles.iter().any(|p| &p.id == k) {
                continue;
            }
            if best.map(|(_, b)| tester::better(v, b, self.cfg.goal)).unwrap_or(v.ok > 0) {
                best = Some((k, v));
            }
        }
        best.map(|(k, _)| k.clone())
    }

    /// Следующая проверка текущего профиля — через `after`.
    fn schedule_health(&mut self, after: Duration) {
        let back = HEALTH_INTERVAL.saturating_sub(after);
        self.last_health = Instant::now().checked_sub(back).unwrap_or_else(Instant::now);
    }

    /// Кнопка питания: если ещё ни один профиль не проверялся — сначала быстрый подбор.
    fn power_on(&mut self) {
        let known = self.cfg.scores.iter().any(|(id, s)| s.ok > 0 && self.profiles.iter().any(|p| &p.id == id));
        // выбранный профиль в прошлый раз не открыл Discord или YouTube — сразу ищем другой
        let dead = self.cfg.selected_profile.as_ref().and_then(|id| self.cfg.scores.get(id)).is_some_and(|s| tester::key_service_dead(s, self.cfg.goal));
        if self.selected().is_none() || !known || (dead && self.cfg.auto_switch) {
            self.auto_select(false);
        } else {
            self.connect();
        }
    }

    fn is_busy(&self) -> bool {
        self.busy != Busy::None
    }

    fn spawn_status_poll(&self) {
        let pause = self.pause_poll.clone();
        self.bg(move |tx, ctx| {
            let mut last: Option<bool> = None;
            loop {
                std::thread::sleep(Duration::from_secs(3));
                if pause.load(Ordering::Relaxed) {
                    last = None;
                    continue;
                }
                let Some(mut r) = zapret::running_state() else { continue };
                if !r && last == Some(true) {
                    // не верим одному ответу tasklist: ложное «упал» = перезапуск движка
                    // и обрыв голосового звонка в Discord
                    for _ in 0..3 {
                        std::thread::sleep(Duration::from_millis(1500));
                        if zapret::running_state() != Some(false) {
                            r = true;
                            break;
                        }
                    }
                    if pause.load(Ordering::Relaxed) {
                        continue;
                    }
                }
                if last != Some(r) {
                    last = Some(r);
                    Self::send(&tx, &ctx, Msg::Running(r));
                }
            }
        });
    }

    // ------------------------------------------------------------ actions

    fn connect(&mut self) {
        let Some(p) = self.selected().cloned() else {
            self.notify("Выберите профиль");
            return;
        };
        self.busy = Busy::Connecting;
        self.pause_poll.store(true, Ordering::Relaxed);
        let opts = self.cfg.launch();
        self.bg(move |tx, ctx| {
            let r = zapret::start(&p, &opts).map(|_| p.id.clone());
            Self::send(&tx, &ctx, Msg::Connected(r));
        });
    }

    /// Подключение состоялось (движком из `connect` или оставленным после подбора).
    fn on_connected(&mut self) {
        self.connected = true;
        self.connected_since = Some(Instant::now());
        // сразу убеждаемся, что профиль действительно открывает сайты
        self.schedule_health(FIRST_CHECK);
        self.last_checked = None;
        self.first_check = true;
        self.health_failures = 0;
        self.offline = false;
    }

    /// После подбора: движок уже работает с лучшим профилем — только отмечаем это.
    fn connect_or_keep(&mut self, running: bool) {
        if running {
            self.on_connected();
            // профиль только что проверен — повторная первая проверка не нужна
            self.first_check = false;
            self.last_checked = Some(Instant::now());
            self.schedule_health(HEALTH_INTERVAL);
        } else {
            self.connect();
        }
    }

    fn disconnect(&mut self) {
        self.busy = Busy::Disconnecting;
        self.pause_poll.store(true, Ordering::Relaxed);
        self.bg(move |tx, ctx| {
            zapret::stop();
            Self::send(&tx, &ctx, Msg::Disconnected);
        });
    }

    fn toggle(&mut self) {
        match self.busy {
            Busy::Testing { .. } => {
                self.cancel.store(true, Ordering::Relaxed);
            }
            Busy::None => {
                if self.connected {
                    self.disconnect()
                } else {
                    self.power_on()
                }
            }
            _ => {}
        }
    }

    fn select_profile(&mut self, id: String) {
        if self.cfg.selected_profile.as_deref() == Some(&id) {
            return;
        }
        self.cfg.selected_profile = Some(id);
        self.cfg.save();
        if self.connected && !self.is_busy() {
            self.connect();
        }
    }

    /// `failover = false` — полный подбор по кнопке;
    /// `failover = true` — текущий профиль перестал работать: перебираем остальные
    /// (сначала с лучшими прошлыми результатами) до первого рабочего.
    fn auto_select(&mut self, failover: bool) {
        if self.profiles.is_empty() {
            self.notify("Нет профилей для проверки");
            return;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.pause_poll.store(true, Ordering::Relaxed);
        self.health_failures = 0;
        let mut profiles = self.profiles.clone();
        if failover {
            let cur = self.cfg.selected_profile.clone();
            self.failover_from = cur.clone();
            let scores = self.cfg.scores.clone();
            let key = |p: &Profile| {
                let s = scores.get(&p.id).cloned().unwrap_or_default();
                // неизвестные профили — посередине, текущий — в самом конце
                let current = cur.as_deref() == Some(p.id.as_str());
                (current, tester::test_last(&p.id), std::cmp::Reverse(s.ok), s.avg_ms)
            };
            profiles.sort_by_key(key);
        } else {
            // сначала — профили, которые раньше работали лучше: подбор чаще всего
            // заканчивается на первом же из них
            self.failover_from = None;
            let scores = std::mem::take(&mut self.cfg.scores);
            profiles.sort_by_key(|p| {
                let s = scores.get(&p.id).cloned().unwrap_or_default();
                (tester::test_last(&p.id), std::cmp::Reverse(s.ok), if s.ok > 0 { s.avg_ms } else { u64::MAX })
            });
        }
        self.busy = Busy::Testing { index: 0, total: profiles.len(), profile: String::new(), auto: failover };
        let opts = self.cfg.launch();
        let goal = self.cfg.goal;
        let cancel = self.cancel.clone();
        self.bg(move |tx, ctx| {
            tester::run_auto_select(profiles, opts, goal, cancel, failover, |ev| Self::send(&tx, &ctx, Msg::Test(ev)));
        });
    }

    /// Периодическая проверка: работает ли ещё текущий профиль.
    fn maybe_health_check(&mut self) {
        if !self.connected || self.is_busy() || self.health_running {
            return;
        }
        if self.last_health.elapsed() < HEALTH_INTERVAL {
            return;
        }
        self.health_running = true;
        let goal = self.cfg.goal;
        self.bg(move |tx, ctx| {
            let score = tester::health_check(goal);
            let net = tester::healthy(&score) || tester::internet_available();
            Self::send(&tx, &ctx, Msg::Health(score, net));
        });
    }

    fn check_updates(&mut self, manual: bool) {
        self.zapret_check_error = None;
        self.bg(move |tx, ctx| {
            Self::send(&tx, &ctx, Msg::ZapretRemote(updater::zapret_remote_version()));
        });
        self.bg(move |tx, ctx| {
            Self::send(&tx, &ctx, Msg::AppUpdate(updater::check_app_update(), manual));
        });
    }

    fn update_zapret(&mut self) {
        let was_connected = self.connected;
        self.busy = Busy::UpdatingZapret("Подготовка…".into());
        self.pause_poll.store(true, Ordering::Relaxed);
        self.bg(move |tx, ctx| {
            let r = updater::update_zapret(&mut |s| Self::send(&tx, &ctx, Msg::Progress(s)));
            Self::send(&tx, &ctx, Msg::ZapretUpdated(r, was_connected));
        });
    }

    fn update_app(&mut self) {
        let Some(u) = self.app_update.clone() else { return };
        self.busy = Busy::UpdatingApp("Подготовка…".into());
        self.bg(move |tx, ctx| {
            let r = updater::install_app_update(&u, &mut |s| Self::send(&tx, &ctx, Msg::Progress(s)));
            Self::send(&tx, &ctx, Msg::AppUpdateStarted(r));
        });
    }

    fn handle_messages(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Running(r) => {
                    if !self.is_busy() && r != self.connected {
                        let crashed = self.connected && !r;
                        self.connected = r;
                        self.connected_since = r.then(Instant::now);
                        if crashed && self.cfg.auto_switch {
                            // winws.exe завершился не по нашей команде
                            self.crash_times.retain(|t| t.elapsed() < Duration::from_secs(600));
                            self.crash_times.push(Instant::now());
                            if self.crash_times.len() <= 2 {
                                self.alert("Движок zapret неожиданно завершился — перезапускаю");
                                self.connect();
                            } else {
                                self.crash_times.clear();
                                self.alert("Профиль постоянно падает — ищу другой");
                                self.auto_select(true);
                            }
                        }
                    }
                }
                Msg::Health(score, net) => {
                    self.health_running = false;
                    self.last_health = Instant::now();
                    if !self.connected || self.is_busy() {
                        continue;
                    }
                    self.last_checked = Some(Instant::now());
                    self.offline = !net;
                    let first = std::mem::take(&mut self.first_check);
                    if !net {
                        // интернета нет совсем — профиль не виноват, ждём
                        self.health_failures = 0;
                        self.schedule_health(RECHECK);
                        continue;
                    }
                    if let Some(id) = self.cfg.selected_profile.clone() {
                        self.cfg.scores.insert(id, score.clone());
                    }
                    if !tester::key_service_dead(&score, self.cfg.goal) {
                        self.health_failures = 0;
                    } else if self.cfg.auto_switch && self.failover_pause_until.is_none_or(|t| Instant::now() >= t) {
                        // Discord или YouTube не открываются вовсе. Частичные сбои
                        // не стоят переключения: каждый перезапуск рвёт звонки.
                        self.health_failures += 1;
                        // не заработал сразу после подключения — ждать нечего
                        if self.health_failures >= 2 || first {
                            self.alert("Текущий профиль перестал работать — ищу другой");
                            self.auto_select(true);
                        } else {
                            self.schedule_health(RECHECK);
                        }
                    }
                }
                Msg::Connected(r) => {
                    self.busy = Busy::None;
                    self.pause_poll.store(false, Ordering::Relaxed);
                    match r {
                        Ok(_) => self.on_connected(),
                        Err(e) => {
                            self.connected = false;
                            self.connected_since = None;
                            self.service_conflict = sys::service_exists("zapret");
                            self.notify(e);
                        }
                    }
                }
                Msg::Disconnected => {
                    self.busy = Busy::None;
                    self.pause_poll.store(false, Ordering::Relaxed);
                    self.connected = false;
                    self.connected_since = None;
                }
                Msg::Test(ev) => match ev {
                    TestEvent::Progress { index, total, profile } => {
                        let auto = matches!(self.busy, Busy::Testing { auto: true, .. });
                        self.busy = Busy::Testing { index, total, profile, auto };
                    }
                    TestEvent::Result { profile, score } => {
                        self.cfg.scores.insert(profile, score);
                    }
                    TestEvent::Error(e) => self.notify(e),
                    TestEvent::Done { best, cancelled, running } => {
                        let failover = matches!(self.busy, Busy::Testing { auto: true, .. });
                        self.busy = Busy::None;
                        self.pause_poll.store(false, Ordering::Relaxed);
                        self.connected = false;
                        self.connected_since = None;
                        let from = self.failover_from.take();
                        match best {
                            Some(b) if failover => {
                                self.failover_pause_until = None;
                                let title = profiles::short_title(&b);
                                let old = from.as_deref().map(profiles::short_title).unwrap_or_default();
                                self.cfg.selected_profile = Some(b);
                                let from = from.clone();
                                if from.as_deref() == self.cfg.selected_profile.as_deref() {
                                    self.alert(format!("Профиль {title} снова работает"));
                                } else {
                                    self.alert(format!("Профиль {old} перестал работать — переключено на {title}"));
                                }
                                self.connect_or_keep(running);
                            }
                            None if failover => {
                                // рабочего нет (или пропал интернет) — возвращаем прежний и ждём
                                self.cfg.selected_profile = from.or(self.cfg.selected_profile.clone());
                                self.failover_pause_until = Some(Instant::now() + Duration::from_secs(300));
                                if !cancelled {
                                    self.alert("Рабочий профиль не найден, повторю поиск через 5 минут");
                                }
                                self.connect();
                            }
                            Some(b) => {
                                let title = profiles::short_title(&b);
                                self.cfg.selected_profile = Some(b);
                                self.notify(if cancelled {
                                    format!("Подбор остановлен. Лучший из проверенных: {title}")
                                } else {
                                    format!("Лучший профиль: {title}")
                                });
                                self.connect_or_keep(running);
                            }
                            None if !cancelled => {
                                self.notify("Ни один профиль не открыл сайты. Попробуйте обновить zapret или включить игровой фильтр.")
                            }
                            None => self.notify("Подбор остановлен"),
                        }
                        self.cfg.save();
                    }
                },
                Msg::ZapretRemote(r) => match r {
                    Ok(v) => self.zapret_remote = Some(v),
                    Err(e) => self.zapret_check_error = Some(e),
                },
                Msg::AppUpdate(r, manual) => {
                    self.app_checked = true;
                    match r {
                        Ok(u) => {
                            if manual && u.is_none() {
                                self.notify(format!("У вас последняя версия приложения ({})", updater::APP_VERSION));
                            }
                            self.app_update = u;
                        }
                        Err(e) if manual => self.notify(format!("Не удалось проверить обновления: {e}")),
                        Err(_) => {}
                    }
                }
                Msg::Progress(s) => match &mut self.busy {
                    Busy::UpdatingZapret(p) | Busy::UpdatingApp(p) => *p = s,
                    _ => {}
                },
                Msg::ZapretUpdated(r, reconnect) => {
                    self.busy = Busy::None;
                    self.pause_poll.store(false, Ordering::Relaxed);
                    self.connected = zapret::is_running();
                    self.profiles = profiles::load_profiles();
                    self.zapret_local = zapret::local_version();
                    match r {
                        Ok(v) => {
                            self.notify(format!("zapret обновлён до версии {v}"));
                            if self.selected().is_none() {
                                self.cfg.selected_profile = self.profiles.first().map(|p| p.id.clone());
                            }
                            if reconnect || (self.cfg.autoconnect && !self.connected) {
                                self.connect();
                            }
                        }
                        Err(e) => self.notify(format!("Ошибка обновления zapret: {e}")),
                    }
                }
                Msg::AppUpdateStarted(r) => match r {
                    Ok(()) => {
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => {
                        self.busy = Busy::None;
                        self.notify(format!("Ошибка обновления: {e}"));
                    }
                },
                Msg::Info(s) => self.notify(s),
                Msg::Diag(v) => self.problems = Some(v),
                Msg::ZsChanged => {
                    self.zs = paths::zapret_installed().then(ZState::load);
                    self.engine_changed();
                }
                Msg::Hosts(m, st) => {
                    self.hosts = Some(st);
                    self.notify(m);
                }
            }
        }
    }

    // ------------------------------------------------------------ UI

    fn top_bar(&mut self, ui: &mut Ui, pal: &Palette) {
        ui.horizontal(|ui| {
            ui.set_height(56.0);
            ui.add_space(4.0);
            if self.screen != Screen::Main {
                if widgets::icon_button(ui, pal, Icon::Back, "Назад").clicked() {
                    self.screen = Screen::Main;
                }
                let title = if self.screen == Screen::Help { "Решение проблем" } else { "Настройки" };
                ui.label(egui::RichText::new(title).font(theme::regular(22.0)).color(pal.on_surface));
            } else {
                ui.add_space(8.0);
                ui.label(egui::RichText::new("Zapret PF").font(theme::semibold(22.0)).color(pal.on_surface));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(4.0);
                if self.screen == Screen::Main {
                    if widgets::icon_button(ui, pal, Icon::Gear, "Настройки").clicked() {
                        self.open_settings();
                    }
                    if widgets::icon_button(ui, pal, Icon::Info, "Решение проблем").clicked() {
                        self.open_help();
                    }
                }
            });
        });
    }

    fn banner(&mut self, ui: &mut Ui, pal: &Palette, icon: Icon, bg: Color32, fg: Color32, title: &str, body: &str, action: &str) -> bool {
        let mut clicked = false;
        egui::Frame::new()
            .fill(bg)
            .corner_radius(CornerRadius::same(16))
            .inner_margin(egui::Margin { left: 16, right: 8, top: 12, bottom: 8 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                    widgets::paint_icon(ui, icon, r, fg);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(egui::RichText::new(title).font(theme::semibold(14.0)).color(fg));
                        if !body.is_empty() {
                            ui.label(egui::RichText::new(body).font(theme::regular(13.0)).color(fg.gamma_multiply(0.85)));
                        }
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    let enabled = !self.is_busy();
                    if widgets::button(ui, pal, ButtonKind::Text, None, action, enabled).clicked() {
                        clicked = true;
                    }
                });
            });
        ui.add_space(8.0);
        clicked
    }

    fn banners(&mut self, ui: &mut Ui, pal: &Palette) {
        // Ход обновления
        if let Busy::UpdatingZapret(s) | Busy::UpdatingApp(s) = self.busy.clone() {
            egui::Frame::new()
                .fill(pal.surface_container_high)
                .corner_radius(CornerRadius::same(16))
                .inner_margin(egui::Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let what = if matches!(self.busy, Busy::UpdatingApp(_)) { "Обновление приложения" } else { "Обновление zapret" };
                    ui.label(egui::RichText::new(what).font(theme::semibold(14.0)).color(pal.on_surface));
                    ui.label(egui::RichText::new(s).font(theme::regular(13.0)).color(pal.on_surface_variant));
                    widgets::linear_progress(ui, pal, None);
                });
            ui.add_space(8.0);
            return;
        }

        if self.service_conflict {
            if self.banner(
                ui,
                pal,
                Icon::Warning,
                pal.error_container,
                pal.on_error_container,
                "Найдена служба zapret",
                "Служба из service.bat мешает работе приложения.",
                "Удалить",
            ) {
                self.pause_poll.store(true, Ordering::Relaxed);
                let pause = self.pause_poll.clone();
                self.bg(move |tx, ctx| {
                    sys::remove_zapret_service();
                    pause.store(false, Ordering::Relaxed);
                    Self::send(&tx, &ctx, Msg::Info("Служба zapret удалена".into()));
                });
                self.service_conflict = false;
            }
        }

        if !paths::zapret_installed() {
            if self.banner(
                ui,
                pal,
                Icon::Download,
                pal.tertiary_container,
                pal.on_tertiary_container,
                "zapret не установлен",
                "Скачать последнюю версию flowseal/zapret-discord-youtube",
                "Скачать",
            ) {
                self.update_zapret();
            }
        } else if let (Some(remote), local) = (self.zapret_remote.clone(), self.zapret_local.clone()) {
            if local.as_deref().map(|l| updater::is_newer(&remote, l)).unwrap_or(true) {
                let body = format!("{} → {}", local.unwrap_or_else(|| "?".into()), remote);
                if self.banner(ui, pal, Icon::Download, pal.primary_container, pal.on_primary_container, "Доступно обновление zapret", &body, "Обновить") {
                    self.update_zapret();
                }
            }
        }

        if let Some(u) = self.app_update.clone() {
            if self.cfg.skipped_app_version.as_deref() != Some(&u.version) {
                let body = format!("Версия {} (у вас {})", u.version, updater::APP_VERSION);
                if self.banner(ui, pal, Icon::Info, pal.secondary_container, pal.on_secondary_container, "Новая версия Zapret PF", &body, "Установить") {
                    self.update_app();
                }
            }
        }
    }

    fn hero(&mut self, ui: &mut Ui, pal: &Palette) {
        let testing = matches!(self.busy, Busy::Testing { .. });
        let working = matches!(self.busy, Busy::Connecting | Busy::Disconnecting) || testing;
        let on = self.connected && !working;

        ui.vertical_centered(|ui| {
            ui.add_space(12.0);
            let size = 176.0;
            let (rect, resp) = ui.allocate_exact_size(vec2(size + 48.0, size + 48.0), Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let c = rect.center();
            let t_on = ui.ctx().animate_bool_with_time(ui.scope_id().with("on"), on, 0.35);
            let time = ui.input(|i| i.time) as f32;
            let p = ui.painter();

            // ореол
            if on {
                let k = (time * 0.8).fract();
                p.circle_filled(c, size / 2.0 + 6.0 + 18.0 * k, pal.primary.gamma_multiply(0.18 * (1.0 - k)));
                ui.ctx().request_repaint_after(Duration::from_millis(16));
            }
            p.circle_filled(c, size / 2.0 + 10.0, widgets::lerp_color(pal.surface_container, pal.primary_container, t_on));

            let fill = widgets::lerp_color(pal.surface_container_highest, pal.primary, t_on);
            p.circle_filled(c, size / 2.0, fill);
            if resp.hovered() {
                p.circle_filled(c, size / 2.0, pal.on_surface.gamma_multiply(0.06));
            }
            if resp.is_pointer_button_down_on() {
                p.circle_filled(c, size / 2.0, pal.on_surface.gamma_multiply(0.10));
            }

            // крутящаяся дуга при подключении / подборе
            if working {
                let start = time * 4.0;
                let len = 1.2 + 0.8 * (time * 2.0).sin();
                let pts: Vec<_> = (0..=40)
                    .map(|i| {
                        let a = start + len * i as f32 / 40.0;
                        pos2(c.x + (size / 2.0 + 10.0) * a.cos(), c.y + (size / 2.0 + 10.0) * a.sin())
                    })
                    .collect();
                p.add(egui::Shape::line(pts, Stroke::new(4.0, pal.primary)));
                ui.ctx().request_repaint();
            }

            let icon_col = widgets::lerp_color(pal.on_surface_variant, pal.on_primary, t_on);
            widgets::paint_icon(ui, Icon::Power, Rect::from_center_size(c, vec2(68.0, 68.0)), icon_col);
            if resp.clicked() {
                self.toggle();
            }

            ui.add_space(4.0);
            let (status, color) = match &self.busy {
                Busy::Connecting => ("Подключение…".to_string(), pal.on_surface_variant),
                Busy::Disconnecting => ("Отключение…".to_string(), pal.on_surface_variant),
                Busy::Testing { auto: true, .. } => ("Поиск рабочего профиля…".to_string(), pal.primary),
                Busy::Testing { .. } => ("Подбор профиля…".to_string(), pal.primary),
                _ if self.connected => ("Подключено".to_string(), pal.primary),
                _ => ("Не подключено".to_string(), pal.on_surface_variant),
            };
            ui.label(egui::RichText::new(status).font(theme::semibold(24.0)).color(color));

            let sub = match &self.busy {
                Busy::Testing { index, total, profile, .. } => {
                    format!("Проверка {} из {} · {}", index + 1, total, profiles::short_title(profile))
                }
                _ if self.connected => {
                    let name = self.selected().map(|p| p.title.clone()).unwrap_or_default();
                    match self.connected_since {
                        Some(t) => {
                            let s = t.elapsed().as_secs();
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                            format!("{name} · {:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
                        }
                        None => name,
                    }
                }
                _ if !self.cfg.scores.values().any(|s| s.ok > 0) => "Нажмите — рабочий профиль подберётся сам".into(),
                _ => match self.selected() {
                    Some(p) => format!("Профиль: {}", p.title),
                    None => "Профиль не выбран".into(),
                },
            };
            ui.label(egui::RichText::new(sub).font(theme::regular(14.0)).color(pal.on_surface_variant));

            if let Busy::Testing { index, total, .. } = self.busy {
                ui.add_space(4.0);
                ui.allocate_ui(vec2(240.0, 8.0), |ui| {
                    widgets::linear_progress(ui, pal, Some((index as f32 + 0.5) / total.max(1) as f32));
                });
            }

            if self.connected && !self.is_busy() {
                ui.add_space(10.0);
                self.status_card(ui, pal);
            }

            ui.add_space(12.0);
            self.goal_picker(ui, pal, testing);
            ui.add_space(8.0);
            let label = if testing { "Остановить подбор" } else { "Автоподбор профиля" };
            let kind = if testing { ButtonKind::Outlined } else { ButtonKind::Tonal };
            let enabled = testing || (!self.is_busy() && paths::zapret_installed());
            if widgets::button(ui, pal, kind, Some(Icon::Sparkle), label, enabled).clicked() {
                if testing {
                    self.cancel.store(true, Ordering::Relaxed);
                } else {
                    self.auto_select(false);
                }
            }
        });
    }

    /// Что должно работать: подбор и автопереключение смотрят только на выбранное.
    fn goal_picker(&mut self, ui: &mut Ui, pal: &Palette, testing: bool) {
        let labels: Vec<&str> = Goal::ALL.iter().map(|g| g.short()).collect();
        let cur = Goal::ALL.iter().position(|g| *g == self.cfg.goal).unwrap_or(0);
        let w = ui.available_width().min(360.0);
        ui.label(egui::RichText::new("Что должно работать").font(theme::regular(13.0)).color(pal.on_surface_variant));
        ui.add_space(4.0);
        ui.allocate_ui(vec2(w, 40.0), |ui| {
            ui.add_enabled_ui(!testing, |ui| {
                if let Some(i) = widgets::segmented(ui, pal, "goal", &labels, cur) {
                    self.cfg.goal = Goal::ALL[i];
                    self.cfg.save();
                    if self.connected && !self.is_busy() {
                        // карточка состояния сразу покажет нужный сервис
                        self.schedule_health(Duration::ZERO);
                    }
                }
            });
        });
    }

    /// Живое состояние сервисов при подключении: «● Discord работает  ● YouTube работает».
    fn status_card(&mut self, ui: &mut Ui, pal: &Palette) {
        let score = self.cfg.selected_profile.as_ref().and_then(|id| self.cfg.scores.get(id)).cloned();
        let goal = self.cfg.goal;
        let mut svc = score.as_ref().map(tester::services).unwrap_or_default();
        svc.retain(|(name, ..)| goal.wants(name));
        let checking = self.health_running || self.last_checked.is_none();
        let w = ui.available_width().min(360.0);
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 64.0), Sense::click());
        let radius = CornerRadius::same(16);
        ui.painter().rect_filled(rect, radius, pal.surface_container);
        widgets::state_layer(ui, &resp, rect, radius, pal.on_surface);

        // верхняя строка — сервисы
        let mut x = rect.left() + 16.0;
        let y = rect.top() + 22.0;
        if svc.is_empty() || (checking && self.last_checked.is_none()) {
            widgets::text_at(ui, pos2(x, y), Align2::LEFT_CENTER, &format!("Проверяю {}…", goal.label()), theme::semibold(14.0), pal.on_surface);
        } else {
            for (name, ok, total) in &svc {
                let (word, col) = if ok == total {
                    ("работает", pal.success)
                } else if *ok > 0 {
                    ("частично", pal.tertiary)
                } else {
                    ("не открывается", pal.error)
                };
                ui.painter().circle_filled(pos2(x + 4.0, y), 4.0, col);
                x += 14.0;
                let r = widgets::text_at(ui, pos2(x, y), Align2::LEFT_CENTER, name, theme::semibold(14.0), pal.on_surface);
                x = r.right() + 5.0;
                let r = widgets::text_at(ui, pos2(x, y), Align2::LEFT_CENTER, word, theme::regular(14.0), col);
                x = r.right() + 18.0;
            }
        }

        // нижняя строка — когда проверено и что дальше
        let note = if self.offline {
            "Нет интернета — жду, пока он появится".to_string()
        } else if checking {
            "Идёт проверка…".to_string()
        } else if self.health_failures > 0 {
            "Не отвечает — перепроверяю".to_string()
        } else if let Some(t) = self.last_checked {
            let s = t.elapsed().as_secs();
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            let ago = if s < 5 { "только что".to_string() } else if s < 60 { format!("{s} с назад") } else { format!("{} мин назад", s / 60) };
            format!("Проверено {ago} · нажмите, чтобы обновить")
        } else {
            String::new()
        };
        let note_col = if self.offline || self.health_failures > 0 { pal.error } else { pal.on_surface_variant };
        widgets::text_at(ui, pos2(rect.left() + 16.0, rect.top() + 45.0), Align2::LEFT_CENTER, &note, theme::regular(12.0), note_col);
        if checking {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        if resp.clicked() && !self.health_running {
            self.schedule_health(Duration::ZERO);
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }

    fn profile_list(&mut self, ui: &mut Ui, pal: &Palette) {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(egui::RichText::new("Профили").font(theme::semibold(14.0)).color(pal.primary));
            ui.label(egui::RichText::new(format!("{}", self.profiles.len())).font(theme::regular(13.0)).color(pal.on_surface_variant));
        });
        ui.add_space(2.0);

        if self.profiles.is_empty() {
            ui.label(egui::RichText::new("Профили появятся после загрузки zapret.").color(pal.on_surface_variant));
            return;
        }

        let selected = self.cfg.selected_profile.clone();
        let testing_now = match &self.busy {
            Busy::Testing { profile, .. } => Some(profile.clone()),
            _ => None,
        };
        let best = self.best_scored();
        let mut clicked: Option<String> = None;
        let mut open_details: Option<String> = None;
        let locked = matches!(self.busy, Busy::Testing { .. } | Busy::UpdatingZapret(_) | Busy::UpdatingApp(_));

        // компактный список: выбранный и лучшие по проверкам, остальное — по кнопке
        const COMPACT: usize = 5;
        let collapsible = self.profiles.len() > COMPACT + 1;
        let stale = self.compact_order.iter().any(|&i| i >= self.profiles.len()) || self.compact_order.is_empty();
        let visible: Vec<usize> = if self.show_all || !collapsible {
            (0..self.profiles.len()).collect()
        } else if locked && !stale {
            let mut keep = self.compact_order.clone();
            if let Some(i) = testing_now.as_deref().and_then(|id| self.profiles.iter().position(|p| p.id == id)) {
                if !keep.contains(&i) {
                    keep.push(i);
                }
            }
            keep
        } else {
            let mut ranked: Vec<usize> = (0..self.profiles.len()).collect();
            let score = |i: &usize| self.cfg.scores.get(&self.profiles[*i].id).cloned().unwrap_or_default();
            // лучшие — вверху, непроверенные — следом, заведомо нерабочие — в конце
            ranked.sort_by_key(|i| {
                let s = score(i);
                let failed = s.total > 0 && (s.ok == 0 || tester::key_service_dead(&s, self.cfg.goal));
                (failed, std::cmp::Reverse(s.ok), if s.ok > 0 { s.avg_ms } else { u64::MAX }, *i)
            });
            let mut keep: Vec<usize> = ranked.into_iter().take(COMPACT).collect();
            if let Some(i) = selected.as_deref().and_then(|id| self.profiles.iter().position(|p| p.id == id)) {
                if !keep.contains(&i) {
                    keep.push(i);
                }
            }
            self.compact_order = keep.clone();
            keep
        };

        egui::Frame::new().fill(pal.surface_container_low).corner_radius(CornerRadius::same(16)).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            for p in visible.iter().map(|&i| &self.profiles[i]) {
                let is_sel = selected.as_deref() == Some(&p.id);
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 56.0), if locked { Sense::hover() } else { Sense::click() });
                let radius = CornerRadius::same(12);
                if is_sel {
                    ui.painter().rect_filled(rect, radius, pal.secondary_container);
                }
                widgets::state_layer(ui, &resp, rect, radius, pal.on_surface);

                // радио-кнопка MD3
                let rc = pos2(rect.left() + 26.0, rect.center().y);
                let col = if is_sel { pal.primary } else { pal.on_surface_variant };
                ui.painter().circle_stroke(rc, 9.0, Stroke::new(2.0, col));
                if is_sel {
                    ui.painter().circle_filled(rc, 5.0, col);
                }

                let fg = if is_sel { pal.on_secondary_container } else { pal.on_surface };
                let title_r = widgets::text_at(ui, pos2(rect.left() + 52.0, rect.center().y - 9.0), Align2::LEFT_CENTER, &p.title, theme::semibold(15.0), fg);
                // подпись: «Discord работает · YouTube нет» или имя файла, если проверки не было
                let mut job = egui::text::LayoutJob::default();
                let fmt = |c: Color32, bold: bool| egui::TextFormat {
                    font_id: if bold { theme::semibold(12.0) } else { theme::regular(12.0) },
                    color: c,
                    ..Default::default()
                };
                let score = self.cfg.scores.get(&p.id);
                if best.as_deref() == Some(&p.id) && score.map(tester::healthy).unwrap_or(false) {
                    widgets::text_at(ui, pos2(title_r.right() + 8.0, title_r.center().y), Align2::LEFT_CENTER, "Рекомендуется", theme::semibold(11.0), pal.primary);
                }
                let svc = score.map(tester::services).unwrap_or_default();
                if svc.is_empty() {
                    job.append("Ещё не проверялся", 0.0, fmt(pal.on_surface_variant, false));
                } else {
                    for (i, (name, ok, total)) in svc.iter().enumerate() {
                        if i > 0 {
                            job.append(" · ", 0.0, fmt(pal.on_surface_variant, false));
                        }
                        let (word, col) = if ok == total {
                            ("работает", pal.success)
                        } else if *ok > 0 {
                            ("частично", pal.tertiary)
                        } else {
                            ("нет", pal.error)
                        };
                        job.append(&format!("{name} "), 0.0, fmt(fg, false));
                        job.append(word, 0.0, fmt(col, true));
                    }
                }
                let galley = ui.painter().layout_job(job);
                ui.painter().galley(pos2(rect.left() + 52.0, rect.center().y + 10.0 - galley.size().y / 2.0), galley, pal.on_surface_variant);

                // результат проверки
                let right = pos2(rect.right() - 14.0, rect.center().y);
                if testing_now.as_deref() == Some(&p.id) {
                    let time = ui.input(|i| i.time) as f32;
                    let pts: Vec<_> = (0..=20)
                        .map(|i| {
                            let a = time * 5.0 + 4.0 * i as f32 / 20.0;
                            pos2(right.x - 9.0 + 8.0 * a.cos(), right.y + 8.0 * a.sin())
                        })
                        .collect();
                    ui.painter().add(egui::Shape::line(pts, Stroke::new(2.5, pal.primary)));
                } else if let Some(s) = self.cfg.scores.get(&p.id) {
                    let txt = if s.ok > 0 { format!("{}/{} · {} мс", s.ok, s.total, s.avg_ms) } else { format!("0/{}", s.total) };
                    let (bg, fg) = if s.total > 0 && s.ok == s.total {
                        (pal.success_container, pal.on_success_container)
                    } else if s.ok * 2 >= s.total && s.ok > 0 {
                        (pal.tertiary_container, pal.on_tertiary_container)
                    } else {
                        (pal.error_container, pal.on_error_container)
                    };
                    let g = ui.painter().layout_no_wrap(txt, theme::semibold(12.0), fg);
                    let r = Rect::from_min_size(pos2(right.x - g.size().x - 16.0, right.y - 12.0), vec2(g.size().x + 16.0, 24.0));
                    ui.painter().rect_filled(r, CornerRadius::same(8), bg);
                    // чип кликабелен: открывает подробности проверки
                    let chip = ui.interact(r.expand(4.0), ui.scope_id().with(("chip", &p.id)), Sense::click());
                    widgets::state_layer(ui, &chip, r, CornerRadius::same(8), fg);
                    ui.painter().galley(r.center() - g.size() / 2.0, g, fg);
                    if chip.clicked() {
                        open_details = Some(p.id.clone());
                    }
                    chip.on_hover_text("Подробнее о проверке").on_hover_cursor(egui::CursorIcon::PointingHand);
                }

                if resp.clicked() {
                    clicked = Some(p.id.clone());
                }
                if !locked {
                    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                }
            }
        });
        if collapsible {
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                let label = if self.show_all { "Свернуть список".to_string() } else { format!("Все профили ({})", self.profiles.len()) };
                if widgets::button(ui, pal, ButtonKind::Text, None, &label, true).clicked() {
                    self.show_all = !self.show_all;
                }
            });
        }
        if let Some(id) = open_details {
            self.details_for = Some(id);
        } else if let Some(id) = clicked {
            self.select_profile(id);
        }
    }

    /// MD3-диалог: что значит оценка профиля и что открылось, а что нет.
    fn details_dialog(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some(id) = self.details_for.clone() else { return };
        let Some(score) = self.cfg.scores.get(&id).cloned() else {
            self.details_for = None;
            return;
        };
        let title = profiles::short_title(&id);
        let mut connect = false;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("details-modal"))
            .backdrop_color(Color32::from_black_alpha(100))
            .frame(
                egui::Frame::new()
                    .fill(pal.surface_container_high)
                    .corner_radius(CornerRadius::same(28))
                    .inner_margin(egui::Margin::same(24)),
            )
            .show(ui.ctx(), |ui| {
                let w = (ui.ctx().content_rect().width() - 64.0).clamp(260.0, 420.0);
                ui.set_width(w);
                ui.label(egui::RichText::new(format!("Профиль {title}")).font(theme::regular(22.0)).color(pal.on_surface));
                ui.add_space(4.0);
                let verdict = if score.total > 0 && score.ok == score.total {
                    "Всё открылось — профиль подходит."
                } else if tester::healthy(&score) {
                    "Открылась часть сайтов — профиль работает не полностью."
                } else {
                    "Большинство сайтов не открылось — профиль не подходит."
                };
                ui.label(egui::RichText::new(verdict).font(theme::semibold(14.0)).color(pal.on_surface));
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "{} из {} — столько адресов открылось через этот профиль. {} — среднее время ответа открывшихся адресов (меньше — лучше).",
                            score.ok,
                            score.total,
                            if score.ok > 0 { format!("{} мс", score.avg_ms) } else { "Время".to_string() }
                        ))
                        .font(theme::regular(13.0))
                        .color(pal.on_surface_variant),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);

                egui::ScrollArea::vertical().max_height(300.0).auto_shrink([false, true]).show(ui, |ui| {
                    if score.details.is_empty() {
                        ui.label(
                            egui::RichText::new("Подробности появятся после новой проверки (автоподбор).")
                                .font(theme::regular(13.0))
                                .color(pal.on_surface_variant),
                        );
                    }
                    for d in &score.details {
                        let host = d
                            .url
                            .trim_start_matches("https://")
                            .trim_start_matches("http://")
                            .trim_end_matches('/')
                            .to_string();
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                            if d.ms.is_some() {
                                ui.painter().circle_filled(r.center(), 10.0, pal.success_container);
                                widgets::paint_icon(ui, Icon::Check, r.shrink(3.0), pal.on_success_container);
                            } else {
                                ui.painter().circle_filled(r.center(), 10.0, pal.error_container);
                                let c = r.center();
                                let k = 4.0;
                                let s = Stroke::new(2.0, pal.on_error_container);
                                ui.painter().line_segment([c + vec2(-k, -k), c + vec2(k, k)], s);
                                ui.painter().line_segment([c + vec2(-k, k), c + vec2(k, -k)], s);
                            }
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.label(egui::RichText::new(&host).font(theme::semibold(14.0)).color(pal.on_surface));
                                let (txt, col) = match (&d.ms, &d.error) {
                                    (Some(ms), _) => (format!("открылся за {ms} мс"), pal.on_surface_variant),
                                    (None, Some(e)) => (e.clone(), pal.error),
                                    _ => ("не открылся".to_string(), pal.error),
                                };
                                ui.add(egui::Label::new(egui::RichText::new(txt).font(theme::regular(12.0)).color(col)).wrap());
                            });
                        });
                        ui.add_space(6.0);
                    }
                });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let can = !self.is_busy() && score.ok > 0;
                        if widgets::button(ui, pal, ButtonKind::Filled, None, "Подключить", can).clicked() {
                            connect = true;
                        }
                        if widgets::button(ui, pal, ButtonKind::Text, None, "Закрыть", true).clicked() {
                            close = true;
                        }
                    });
                });
            });
        if modal.should_close() || close {
            self.details_for = None;
        }
        if connect {
            self.details_for = None;
            self.cfg.selected_profile = Some(id);
            self.cfg.save();
            self.connect();
        }
    }

    fn settings_section(ui: &mut Ui, pal: &Palette, title: &str) {
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(title).font(theme::semibold(14.0)).color(pal.primary));
        });
        ui.add_space(2.0);
    }

    fn open_help(&mut self) {
        self.zs = paths::zapret_installed().then(ZState::load);
        self.hosts = Some(diag::hosts_state_local());
        self.problems = None;
        self.bg(|tx, ctx| Self::send(&tx, &ctx, Msg::Diag(diag::run_checks())));
        self.screen = Screen::Help;
    }

    /// Карточка «проблема → что сделать».
    fn help_card(ui: &mut Ui, pal: &Palette, title: &str, body: &str, add: impl FnOnce(&mut Ui)) {
        egui::Frame::new().fill(pal.surface_container_low).corner_radius(CornerRadius::same(16)).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add(egui::Label::new(egui::RichText::new(title).font(theme::semibold(16.0)).color(pal.on_surface)).wrap());
            ui.add(egui::Label::new(egui::RichText::new(body).font(theme::regular(13.0)).color(pal.on_surface_variant)).wrap());
            ui.add_space(6.0);
            ui.horizontal_wrapped(add);
        });
        ui.add_space(10.0);
    }

    fn done_label(ui: &mut Ui, pal: &Palette, text: &str) {
        let (r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
        widgets::paint_icon(ui, Icon::Check, r, pal.success);
        ui.label(egui::RichText::new(text).font(theme::semibold(14.0)).color(pal.success));
        ui.add_space(8.0);
    }

    /// Следующий фейк для голоса Discord — «попробовать другой вариант».
    fn next_voice_fake(&mut self) {
        let Some(zs) = &self.zs else { return };
        if zs.fakes.is_empty() {
            return;
        }
        let i = zs.discord_fake.as_ref().and_then(|c| zs.fakes.iter().position(|f| f == c)).map(|i| i + 1).unwrap_or(0);
        let next = zs.fakes[i % zs.fakes.len()].clone();
        match zsettings::set_fake(FakeSlot::Discord, &next) {
            Ok(()) => {
                self.zs = Some(ZState::load());
                self.notify(format!("Вариант для голоса: {}. Перезайдите в голосовой канал", fake_label(&next)));
                self.engine_changed();
            }
            Err(e) => self.notify(e),
        }
    }

    fn help(&mut self, ui: &mut Ui, pal: &Palette) {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Выберите, что не работает. Исправления безопасны, их можно отменить.")
                .font(theme::regular(14.0))
                .color(pal.on_surface_variant),
        );
        ui.add_space(12.0);
        let free = !self.is_busy();

        // 1. Discord: картинки, загрузка — записи hosts из zapret-discord-youtube
        let hosts = self.hosts.unwrap_or(diag::HostsState::Missing);
        let mut hosts_action: Option<bool> = None;
        Self::help_card(
            ui,
            pal,
            "Discord не грузит картинки или не открывается",
            "Добавим адреса серверов Discord в файл hosts — так советуют разработчики zapret. Помогает, когда провайдер подменяет адреса.",
            |ui| {
                if hosts == diag::HostsState::Ok {
                    Self::done_label(ui, pal, "Адреса добавлены");
                    if diag::hosts_added_by_us() && widgets::button(ui, pal, ButtonKind::Text, None, "Отменить", free).clicked() {
                        hosts_action = Some(false);
                    }
                } else {
                    let label = if hosts == diag::HostsState::Outdated { "Обновить адреса" } else { "Исправить" };
                    if widgets::button(ui, pal, ButtonKind::Filled, None, label, free).clicked() {
                        hosts_action = Some(true);
                    }
                }
            },
        );
        if let Some(add) = hosts_action {
            self.bg(move |tx, ctx| {
                let r = if add { diag::add_hosts() } else { diag::remove_hosts() };
                let m = match r {
                    Ok(()) if add => "Адреса Discord добавлены. Перезапустите Discord".to_string(),
                    Ok(()) => "Адреса Discord убраны из hosts".to_string(),
                    Err(e) => format!("Не получилось: {e}"),
                };
                Self::send(&tx, &ctx, Msg::Hosts(m, diag::hosts_state_local()));
            });
        }

        // 2. Голос Discord
        let mut enable_fix = false;
        let mut next_fake = false;
        let has_fakes = self.zs.as_ref().is_some_and(|z| !z.fakes.is_empty());
        let voice_body = if self.cfg.voice_fix {
            "Исправление голоса уже включено. Если не помогло — попробуйте другой вариант обхода для звонков, затем перезайдите в канал. Ещё помогает сменить регион голосового сервера в настройках канала."
        } else {
            "Включите исправление: голосовые серверы на портах 2053–8443 будут обходиться так же, как сайт Discord."
        };
        Self::help_card(ui, pal, "Голос Discord: бесконечное «Подключение к RTC»", voice_body, |ui| {
            if !self.cfg.voice_fix {
                enable_fix = widgets::button(ui, pal, ButtonKind::Filled, None, "Включить исправление", free).clicked();
            } else if has_fakes {
                next_fake = widgets::button(ui, pal, ButtonKind::Tonal, Some(Icon::Refresh), "Другой вариант", free).clicked();
            }
        });
        if enable_fix {
            self.cfg.voice_fix = true;
            self.engine_changed();
            self.notify("Исправление голоса включено. Перезайдите в голосовой канал");
        }
        if next_fake {
            self.next_voice_fake();
        }

        // 3. Ничего не открывается
        let mut reselect = false;
        let mut upd = false;
        let zapret_old = self.zapret_remote.as_deref().zip(self.zapret_local.as_deref()).is_some_and(|(r, l)| updater::is_newer(r, l));
        Self::help_card(
            ui,
            pal,
            "Сайты перестали открываться",
            "Провайдеры меняют блокировки, и профиль может перестать работать. Подберём рабочий заново — это займёт несколько секунд.",
            |ui| {
                reselect = widgets::button(ui, pal, ButtonKind::Filled, Some(Icon::Sparkle), "Подобрать профиль", free && paths::zapret_installed()).clicked();
                if zapret_old {
                    upd = widgets::button(ui, pal, ButtonKind::Tonal, Some(Icon::Download), "Обновить zapret", free).clicked();
                }
            },
        );
        if reselect {
            self.screen = Screen::Main;
            self.auto_select(false);
        }
        if upd {
            self.screen = Screen::Main;
            self.update_zapret();
        }

        // 4. Проверка компьютера — Run Diagnostics из service.bat
        let mut fix: Option<diag::Fix> = None;
        let mut recheck = false;
        egui::Frame::new().fill(pal.surface_container_low).corner_radius(CornerRadius::same(16)).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(egui::RichText::new("Проверка компьютера").font(theme::semibold(16.0)).color(pal.on_surface));
            match &self.problems {
                None => {
                    ui.label(egui::RichText::new("Ищу программы и настройки, которые мешают zapret…").font(theme::regular(13.0)).color(pal.on_surface_variant));
                    ui.allocate_ui(vec2(ui.available_width(), 8.0), |ui| widgets::linear_progress(ui, pal, None));
                    ui.ctx().request_repaint();
                }
                Some(list) if list.is_empty() => {
                    ui.horizontal(|ui| Self::done_label(ui, pal, "Проблем не найдено"));
                }
                Some(list) => {
                    for p in list {
                        ui.add_space(6.0);
                        let col = if p.level == diag::Level::Error { pal.error } else { pal.tertiary };
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                            widgets::paint_icon(ui, Icon::Warning, r, col);
                            ui.add(egui::Label::new(egui::RichText::new(&p.title).font(theme::semibold(14.0)).color(pal.on_surface)).wrap());
                        });
                        ui.add(egui::Label::new(egui::RichText::new(&p.detail).font(theme::regular(13.0)).color(pal.on_surface_variant)).wrap());
                        if let Some(f) = &p.fix {
                            if widgets::button(ui, pal, ButtonKind::Tonal, None, "Исправить", free).clicked() {
                                fix = Some(f.clone());
                            }
                        }
                    }
                }
            }
            ui.add_space(4.0);
            recheck = self.problems.is_some() && widgets::button(ui, pal, ButtonKind::Text, Some(Icon::Refresh), "Проверить снова", true).clicked();
        });
        ui.add_space(10.0);
        if let Some(f) = fix {
            if f == diag::Fix::ReinstallZapret {
                self.screen = Screen::Main;
                self.update_zapret();
            } else {
                self.problems = None;
                self.bg(move |tx, ctx| {
                    let m = diag::apply(&f).unwrap_or_else(|e| e);
                    Self::send(&tx, &ctx, Msg::Info(m));
                    Self::send(&tx, &ctx, Msg::Diag(diag::run_checks()));
                });
            }
        }
        if recheck {
            self.problems = None;
            self.bg(|tx, ctx| Self::send(&tx, &ctx, Msg::Diag(diag::run_checks())));
        }

        // 5. Кеш Discord
        let mut clear = false;
        Self::help_card(
            ui,
            pal,
            "Discord ведёт себя странно после смены профиля",
            "Очистим кеш Discord (картинки и служебные файлы). Discord закроется — запустите его снова. Сообщения и настройки не пострадают.",
            |ui| {
                clear = widgets::button(ui, pal, ButtonKind::Tonal, None, "Очистить кеш Discord", true).clicked();
            },
        );
        if clear {
            self.bg(|tx, ctx| {
                let m = diag::clear_discord_cache().unwrap_or_else(|e| e);
                Self::send(&tx, &ctx, Msg::Info(m));
            });
        }
        ui.add_space(16.0);
    }

    fn tools_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        Self::settings_section(ui, pal, "Инструменты");
        ui.horizontal_wrapped(|ui| {
            if widgets::button(ui, pal, ButtonKind::Outlined, Some(Icon::Folder), "Папка zapret", true).clicked() {
                let _ = std::fs::create_dir_all(paths::zapret_dir());
                sys::open_path(&paths::zapret_dir());
            }
            if widgets::button(ui, pal, ButtonKind::Outlined, Some(Icon::Folder), "Списки", paths::zapret_installed()).clicked() {
                zapret::ensure_user_lists();
                sys::open_path(&paths::lists_dir());
            }
            if widgets::button(ui, pal, ButtonKind::Outlined, None, "Журнал winws", paths::log_file().exists()).clicked() {
                sys::open_path(&paths::log_file());
            }
            if widgets::button(ui, pal, ButtonKind::Outlined, None, "Обновить список профилей", !self.is_busy()).clicked() {
                self.profiles = profiles::load_profiles();
                self.notify(format!("Найдено профилей: {}", self.profiles.len()));
            }
        });
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(
                "Свои домены добавляйте в lists\\list-general-user.txt, исключения — в list-exclude-user.txt. \
                 Файлы сохраняются при обновлении zapret.",
            )
            .font(theme::regular(13.0))
            .color(pal.on_surface_variant),
        );

    }

    fn open_settings(&mut self) {
        self.cfg.sync_from_zapret();
        self.zs = paths::zapret_installed().then(ZState::load);
        self.ports_edit = (self.cfg.game_tcp.clone(), self.cfg.game_udp.clone());
        self.screen = Screen::Settings;
    }

    /// Изменились настройки движка: сохраняем (в том числе в файлы service.bat)
    /// и переподключаемся, чтобы они вступили в силу.
    fn engine_changed(&mut self) {
        zsettings::write_game_filter(self.cfg.game_filter, &self.cfg.game_tcp, &self.cfg.game_udp);
        zsettings::write_youtube_ws(self.cfg.youtube_ws);
        self.cfg.save();
        if self.connected && !self.is_busy() {
            self.connect();
        }
    }

    fn setting_title(ui: &mut Ui, pal: &Palette, title: &str, sub: &str) {
        ui.label(egui::RichText::new(title).font(theme::regular(16.0)).color(pal.on_surface));
        if !sub.is_empty() {
            ui.label(egui::RichText::new(sub).font(theme::regular(13.0)).color(pal.on_surface_variant));
        }
        ui.add_space(4.0);
    }

    /// Раздел «Стратегия» — то же, что пункты SETTINGS в меню service.bat.
    fn strategy_settings(&mut self, ui: &mut Ui, pal: &Palette) {
        Self::settings_section(ui, pal, "Стратегия");

        let mut v = self.cfg.voice_fix;
        Self::setting_row(
            ui,
            pal,
            "Исправление голоса Discord",
            "От бесконечного «Подключение к RTC»: голосовые серверы на портах 2053–8443 обходятся так же, как сайт Discord на 443",
            |ui| {
                widgets::switch(ui, pal, &mut v);
            },
        );
        if v != self.cfg.voice_fix {
            self.cfg.voice_fix = v;
            self.engine_changed();
        }

        // игровой фильтр — пункт 4 service.bat, с портами (пункты 5–7 его подменю)
        Self::setting_title(ui, pal, "Игровой фильтр", "Обход для игр и приложений. Включайте, только если без него не работает.");
        let labels: Vec<&str> = GameFilter::ALL.iter().map(|g| g.label()).collect();
        let cur = GameFilter::ALL.iter().position(|g| *g == self.cfg.game_filter).unwrap_or(0);
        if let Some(i) = widgets::segmented(ui, pal, "game", &labels, cur) {
            self.cfg.game_filter = GameFilter::ALL[i];
            self.engine_changed();
        }
        if self.cfg.game_filter != GameFilter::Off {
            ui.add_space(6.0);
            let mut apply = false;
            let (show_tcp, show_udp) = match self.cfg.game_filter {
                GameFilter::Tcp => (true, false),
                GameFilter::Udp => (false, true),
                _ => (true, true),
            };
            for (label, field, show) in [("TCP-порты", 0, show_tcp), ("UDP-порты", 1, show_udp)] {
                if !show {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.add_sized(vec2(80.0, 28.0), egui::Label::new(egui::RichText::new(label).font(theme::regular(14.0)).color(pal.on_surface_variant)));
                    let text = if field == 0 { &mut self.ports_edit.0 } else { &mut self.ports_edit.1 };
                    let valid = zsettings::validate_ports(text).is_some();
                    let r = ui.add(
                        egui::TextEdit::singleline(text)
                            .desired_width(ui.available_width() - 8.0)
                            .hint_text("1024-65535")
                            .text_color(if valid { pal.on_surface } else { pal.error }),
                    );
                    if r.lost_focus() {
                        apply = true;
                    }
                });
            }
            ui.label(
                egui::RichText::new("Например: 1024-1934,1936-65535. Применяется, когда поле теряет фокус.")
                    .font(theme::regular(12.0))
                    .color(pal.on_surface_variant),
            );
            if apply {
                let t = zsettings::validate_ports(&self.ports_edit.0);
                let u = zsettings::validate_ports(&self.ports_edit.1);
                match (t, u) {
                    (Some(t), Some(u)) => {
                        if t != self.cfg.game_tcp || u != self.cfg.game_udp {
                            self.ports_edit = (t.clone(), u.clone());
                            self.cfg.game_tcp = t;
                            self.cfg.game_udp = u;
                            self.engine_changed();
                        }
                    }
                    _ => self.notify("Неверный список портов: числа 1–65535 и диапазоны через запятую"),
                }
            }
        }
        ui.add_space(12.0);

        // IPSet — пункт 5 service.bat
        if let Some(zs) = &self.zs {
            let cur = zs.ipset;
            let sub = match cur {
                IpsetMode::Loaded => "Обход для адресов из lists\\ipset-all.txt (Discord, Cloudflare и др.)",
                IpsetMode::None => "Правила по IP-адресам выключены",
                IpsetMode::Any => "Правила по IP-адресам применяются ко всем адресам — может замедлить другие сайты",
            };
            Self::setting_title(ui, pal, "Фильтр IPSet", sub);
            let labels: Vec<&str> = IpsetMode::ALL.iter().map(|m| m.label()).collect();
            let i = IpsetMode::ALL.iter().position(|m| *m == cur).unwrap_or(0);
            if let Some(i) = widgets::segmented(ui, pal, "ipset", &labels, i) {
                match zsettings::set_ipset_mode(IpsetMode::ALL[i]) {
                    Ok(()) => {
                        self.zs = Some(ZState::load());
                        self.engine_changed();
                    }
                    Err(e) => self.notify(e),
                }
            }
            let mut upd_ip = false;
            ui.horizontal(|ui| {
                upd_ip = widgets::button(ui, pal, ButtonKind::Text, Some(Icon::Download), "Обновить список адресов", !self.is_busy()).clicked();
            });
            if upd_ip {
                self.bg(|tx, ctx| {
                    let m = match updater::update_ipset() {
                        Ok(()) => "Список IPSet обновлён и включён".to_string(),
                        Err(e) => format!("Ошибка обновления IPSet: {e}"),
                    };
                    Self::send(&tx, &ctx, Msg::Info(m));
                    Self::send(&tx, &ctx, Msg::ZsChanged);
                });
            }
            ui.add_space(12.0);
        }

        // YouTube WS — пункт 7 (только zapret 2.x)
        if paths::bin_dir().join("winws2.exe").exists() {
            Self::setting_title(ui, pal, "YouTube WS", "Дополнительный обход для видео YouTube (googlevideo). По умолчанию — Disorder.");
            let labels: Vec<&str> = YoutubeWs::ALL.iter().map(|g| g.label()).collect();
            let cur = YoutubeWs::ALL.iter().position(|g| *g == self.cfg.youtube_ws).unwrap_or(2);
            if let Some(i) = widgets::segmented(ui, pal, "ytws", &labels, cur) {
                self.cfg.youtube_ws = YoutubeWs::ALL[i];
                self.engine_changed();
            }
            ui.add_space(8.0);
        }

        // активные фейки — пункт 8 «Replace Active Fakes»
        let mut change: Option<(FakeSlot, String)> = None;
        if let Some(zs) = &self.zs {
            if !zs.fakes.is_empty() {
                for (slot, title, sub, cur) in [
                    (FakeSlot::Discord, "Фейк для голоса Discord", "Пакет-приманка для UDP звонков. Если голос не подключается — попробуйте другой.", &zs.discord_fake),
                    (FakeSlot::Game, "Фейк для игрового фильтра", "Пакет-приманка для UDP игр.", &zs.game_fake),
                ] {
                    Self::setting_title(ui, pal, title, sub);
                    let shown = cur.as_deref().map(fake_label).unwrap_or_else(|| "свой файл".into());
                    let w = ui.available_width();
                    egui::ComboBox::from_id_salt(("fake", title)).selected_text(shown).width(w - 8.0).height(320.0).show_ui(ui, |ui| {
                        for f in &zs.fakes {
                            if ui.selectable_label(cur.as_deref() == Some(f), fake_label(f)).clicked() {
                                change = Some((slot, f.clone()));
                            }
                        }
                    });
                    ui.add_space(12.0);
                }
            }
        }
        if let Some((slot, name)) = change {
            match zsettings::set_fake(slot, &name) {
                Ok(()) => {
                    self.zs = Some(ZState::load());
                    self.notify(format!("Фейк заменён: {}", fake_label(&name)));
                    self.engine_changed();
                }
                Err(e) => self.notify(e),
            }
        }
    }

    fn setting_row(ui: &mut Ui, pal: &Palette, title: &str, subtitle: &str, add: impl FnOnce(&mut Ui)) {
        let w = ui.available_width();
        ui.allocate_ui_with_layout(vec2(w, 56.0), Layout::right_to_left(Align::Center), |ui| {
            ui.set_min_height(56.0);
            add(ui);
            ui.add_space(8.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(egui::RichText::new(title).font(theme::regular(16.0)).color(pal.on_surface)).wrap());
                if !subtitle.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(subtitle).font(theme::regular(13.0)).color(pal.on_surface_variant)).wrap());
                }
                ui.add_space(6.0);
            });
        });
    }

    fn settings(&mut self, ui: &mut Ui, pal: &Palette) {
        Self::settings_section(ui, pal, "Подключение");
        let mut v = self.cfg.autoconnect;
        Self::setting_row(ui, pal, "Подключаться при запуске", "Сразу включать выбранный профиль", |ui| {
            widgets::switch(ui, pal, &mut v);
        });
        if v != self.cfg.autoconnect {
            self.cfg.autoconnect = v;
            self.cfg.save();
        }
        let mut v = self.cfg.auto_switch;
        Self::setting_row(ui, pal, "Автопереключение профиля", "Если нужный сервис перестал открываться, само переключиться на рабочий профиль", |ui| {
            widgets::switch(ui, pal, &mut v);
        });
        if v != self.cfg.auto_switch {
            self.cfg.auto_switch = v;
            self.cfg.save();
        }
        let mut v = self.cfg.disconnect_on_exit;
        let sub = if self.has_tray() {
            "При выходе через меню в трее. Крестик сворачивает окно в трей"
        } else {
            "Иначе обход продолжит работать в фоне"
        };
        Self::setting_row(ui, pal, "Отключать при выходе", sub, |ui| {
            widgets::switch(ui, pal, &mut v);
        });
        if v != self.cfg.disconnect_on_exit {
            self.cfg.disconnect_on_exit = v;
            self.cfg.save();
        }

        Self::settings_section(ui, pal, "Система");
        let mut v = self.cfg.autostart;
        Self::setting_row(ui, pal, "Запускать вместе с Windows", "Через Планировщик заданий, без запроса UAC", |ui| {
            widgets::switch(ui, pal, &mut v);
        });
        if v != self.cfg.autostart {
            match sys::set_autostart(v) {
                Ok(()) => {
                    self.cfg.autostart = v;
                    self.cfg.save();
                }
                Err(e) => self.notify(format!("Не удалось изменить автозапуск: {e}")),
            }
        }
        ui.label(egui::RichText::new("Тема").font(theme::regular(16.0)).color(pal.on_surface));
        ui.add_space(4.0);
        let labels: Vec<&str> = ThemeMode::ALL.iter().map(|t| t.label()).collect();
        let cur = ThemeMode::ALL.iter().position(|t| *t == self.cfg.theme).unwrap_or(0);
        if let Some(i) = widgets::segmented(ui, pal, "theme", &labels, cur) {
            self.cfg.theme = ThemeMode::ALL[i];
            self.cfg.save();
            apply_theme_pref(ui.ctx(), self.cfg.theme);
        }

        Self::settings_section(ui, pal, "Обновления");
        let mut v = self.cfg.check_updates;
        Self::setting_row(ui, pal, "Проверять при запуске", "Обновления zapret и приложения", |ui| {
            widgets::switch(ui, pal, &mut v);
        });
        if v != self.cfg.check_updates {
            self.cfg.check_updates = v;
            self.cfg.save();
        }

        let zl = self.zapret_local.clone().unwrap_or_else(|| "не установлен".into());
        let zr = match (&self.zapret_remote, &self.zapret_check_error) {
            (Some(r), _) => format!("последняя: {r}"),
            (None, Some(_)) => "не удалось проверить".into(),
            _ => "проверка…".into(),
        };
        let enabled = !self.is_busy();
        let mut upd_z = false;
        let mut chk = false;
        Self::setting_row(ui, pal, &format!("zapret {zl}"), &format!("flowseal/zapret-discord-youtube · {zr}"), |ui| {
            let need = self.zapret_remote.as_deref().map(|r| self.zapret_local.as_deref().map(|l| updater::is_newer(r, l)).unwrap_or(true)).unwrap_or(false)
                || !paths::zapret_installed();
            if need {
                upd_z = widgets::button(ui, pal, ButtonKind::Filled, None, "Обновить", enabled).clicked();
            } else {
                upd_z = widgets::button(ui, pal, ButtonKind::Text, None, "Переустановить", enabled).clicked();
            }
        });
        let app_sub = match &self.app_update {
            Some(u) => format!("доступна версия {}", u.version),
            None if self.app_checked => "установлена последняя версия".into(),
            None => "проверка…".into(),
        };
        let mut upd_a = false;
        Self::setting_row(ui, pal, &format!("Zapret PF {}", updater::APP_VERSION), &app_sub, |ui| {
            if let Some(u) = &self.app_update {
                upd_a = widgets::button(ui, pal, ButtonKind::Filled, None, "Установить", enabled).clicked();
                if widgets::button(ui, pal, ButtonKind::Text, None, "Что нового", true).clicked() {
                    sys::open_url(&u.page);
                }
            } else {
                chk = widgets::button(ui, pal, ButtonKind::Text, None, "Проверить", enabled).clicked();
            }
        });
        if upd_z {
            self.update_zapret();
        }
        if upd_a {
            self.update_app();
        }
        if chk {
            self.check_updates(true);
        }

        Self::settings_section(ui, pal, "Помощь");
        let mut help = false;
        Self::setting_row(ui, pal, "Решение проблем", "Не грузит Discord, не работает голос, сайты не открываются", |ui| {
            help = widgets::button(ui, pal, ButtonKind::Tonal, None, "Открыть", true).clicked();
        });
        if help {
            self.open_help();
        }

        // всё, что повторяет меню service.bat, — в свёрнутом блоке
        ui.add_space(8.0);
        let label = if self.show_advanced { "Скрыть настройки для опытных" } else { "Настройки для опытных" };
        if widgets::button(ui, pal, ButtonKind::Text, Some(Icon::Gear), label, true).clicked() {
            self.show_advanced = !self.show_advanced;
        }
        if self.show_advanced {
            ui.label(
                egui::RichText::new("То же, что в меню service.bat. Обычно менять ничего не нужно — автоподбор справляется сам.")
                    .font(theme::regular(13.0))
                    .color(pal.on_surface_variant),
            );
            self.strategy_settings(ui, pal);
            self.tools_settings(ui, pal);
        }

        Self::settings_section(ui, pal, "О программе");
        ui.horizontal_wrapped(|ui| {
            if widgets::button(ui, pal, ButtonKind::Text, None, "Zapret PF на GitHub", true).clicked() {
                sys::open_url(&format!("https://github.com/{}", updater::APP_REPO));
            }
            if widgets::button(ui, pal, ButtonKind::Text, None, "zapret-discord-youtube", true).clicked() {
                sys::open_url(&format!("https://github.com/{}", updater::ZAPRET_REPO));
            }
        });
        ui.add_space(24.0);
    }

    fn snackbar(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some((text, t)) = self.snackbar.clone() else { return };
        let age = t.elapsed().as_secs_f32();
        let life = 5.0;
        if age > life {
            self.snackbar = None;
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_millis(100));
        let screen = ui.ctx().content_rect();
        let w = (screen.width() - 32.0).min(560.0);
        let font = theme::regular(14.0);
        let galley = ui.painter().layout(text, font, pal.inverse_on_surface, w - 32.0);
        let h = galley.size().y + 28.0;
        let appear = (age / 0.2).min(1.0).min((life - age) / 0.3);
        let rect = Rect::from_min_size(pos2(screen.center().x - w / 2.0, screen.bottom() - h - 16.0 + (1.0 - appear) * 12.0), vec2(w, h));
        let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("snackbar")));
        painter.add(egui::epaint::Shadow { offset: [0, 3], blur: 10, spread: 0, color: Color32::from_black_alpha((60.0 * appear) as u8) }.as_shape(rect, CornerRadius::same(8)));
        painter.rect(rect, CornerRadius::same(8), pal.inverse_surface.gamma_multiply(appear), Stroke::NONE, StrokeKind::Inside);
        painter.galley(pos2(rect.left() + 16.0, rect.top() + 14.0), galley, pal.inverse_on_surface);
        let resp = ui.interact(rect, egui::Id::unique("snackbar-click"), Sense::click());
        if resp.clicked() {
            self.snackbar = None;
        }
    }
}

fn apply_theme_pref(ctx: &egui::Context, mode: ThemeMode) {
    ctx.set_theme(match mode {
        ThemeMode::System => egui::ThemePreference::System,
        ThemeMode::Light => egui::ThemePreference::Light,
        ThemeMode::Dark => egui::ThemePreference::Dark,
    });
}

impl eframe::App for ZapretApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        self.handle_messages(ctx);
        self.tray_logic(ctx);
        self.maybe_health_check();
        if self.connected {
            // logic() вызывается и при свёрнутом окне — будим его для проверок
            ctx.request_repaint_after(Duration::from_secs(3));
        }
        if self.minimize_once {
            self.minimize_once = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let theme: Theme = ui.ctx().theme();
        let pal = *theme::palette(theme);

        egui::CentralPanel::default().frame(egui::Frame::new().fill(pal.surface)).show(ui, |ui| {
            self.top_bar(ui, &pal);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin { left: 16, right: 16, top: 0, bottom: 16 }).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    self.banners(ui, &pal);
                    match self.screen {
                        Screen::Main => {
                            self.hero(ui, &pal);
                            self.profile_list(ui, &pal);
                            ui.add_space(4.0);
                            ui.vertical_centered(|ui| {
                                if widgets::button(ui, &pal, ButtonKind::Text, Some(Icon::Info), "Что-то не работает?", true).clicked() {
                                    self.open_help();
                                }
                            });
                            ui.add_space(8.0);
                            ui.vertical_centered(|ui| {
                                let z = self.zapret_local.clone().unwrap_or_else(|| "—".into());
                                ui.label(
                                    egui::RichText::new(format!("zapret {z} · Zapret PF {}", updater::APP_VERSION))
                                        .font(theme::regular(12.0))
                                        .color(pal.on_surface_variant.gamma_multiply(0.8)),
                                );
                            });
                        }
                        Screen::Settings => self.settings(ui, &pal),
                        Screen::Help => self.help(ui, &pal),
                    }
                });
            });
        });
        self.details_dialog(ui, &pal);
        self.snackbar(ui, &pal);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cfg.save();
        if self.disconnect_on_exit_needed() {
            zapret::stop();
        }
    }
}

impl ZapretApp {
    fn has_tray(&self) -> bool {
        #[cfg(windows)]
        {
            self.tray.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn show_window(ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Команды из трея, сворачивание в трей по крестику, обновление иконки.
    fn tray_logic(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            let cmds: Vec<_> = self.tray_rx.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
            for c in cmds {
                match c {
                    crate::tray::TrayCmd::Show => Self::show_window(ctx),
                    crate::tray::TrayCmd::Toggle => self.toggle(),
                    crate::tray::TrayCmd::Quit => {
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            let status = match &self.busy {
                Busy::Connecting => "подключение…".to_string(),
                Busy::Disconnecting => "отключение…".to_string(),
                Busy::Testing { auto: true, .. } => "поиск рабочего профиля…".to_string(),
                Busy::Testing { .. } => "подбор профиля…".to_string(),
                Busy::UpdatingZapret(_) | Busy::UpdatingApp(_) => "обновление…".to_string(),
                Busy::None if self.connected => {
                    let mut s = format!("подключено · {}", self.selected().map(|p| p.title.clone()).unwrap_or_default());
                    let score = self.cfg.selected_profile.as_ref().and_then(|id| self.cfg.scores.get(id));
                    for (name, ok, total) in score.map(tester::services).unwrap_or_default() {
                        let mark = if ok == total { "✓" } else if ok > 0 { "±" } else { "✗" };
                        s.push_str(&format!(" · {name} {mark}"));
                    }
                    s
                }
                Busy::None => "не подключено".to_string(),
            };
            let enabled = matches!(self.busy, Busy::None) && paths::zapret_installed();
            let connected = self.connected;
            if let Some(t) = self.tray.as_mut() {
                t.update(connected, &status, enabled);
            }
        }
        if self.hide_once {
            self.hide_once = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if self.has_tray() && !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            // крестик прячет окно в трей; выход — через меню иконки
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn disconnect_on_exit_needed(&self) -> bool {
        self.cfg.disconnect_on_exit || matches!(self.busy, Busy::Testing { .. })
    }
}
