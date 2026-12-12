//! Автоподбор профиля: по очереди запускаем каждый профиль и проверяем доступность
//! Discord/YouTube/Google и т.д. Это повторяет идею `utils\test zapret.ps1`.
//! Мы скачиваем до 64 КБ ответа — так ловится и блокировка «зависанием после 16 КБ».

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{GameFilter, TargetResult, TestScore, YoutubeWs};
use crate::paths;
use crate::profiles::Profile;
use crate::zapret;

const DEFAULT_TARGETS: &[&str] = &[
    "https://discord.com",
    "https://gateway.discord.gg",
    "https://cdn.discordapp.com",
    "https://updates.discord.com",
    "https://www.youtube.com",
    "https://i.ytimg.com",
    "https://redirector.googlevideo.com",
    "https://www.google.com",
    "https://www.cloudflare.com",
];

/// Цели из `zapret\utils\targets.txt` (только URL), иначе — список по умолчанию.
pub fn targets() -> Vec<String> {
    let file = paths::zapret_dir().join("utils").join("targets.txt");
    let mut v = Vec::new();
    if let Ok(text) = std::fs::read_to_string(file) {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some((_, val)) = line.split_once('=') {
                let val = val.trim().trim_matches('"');
                if val.starts_with("https://") || val.starts_with("http://") {
                    v.push(val.to_string());
                }
            }
        }
    }
    if v.is_empty() {
        v = DEFAULT_TARGETS.iter().map(|s| s.to_string()).collect();
    }
    v
}

/// Понятная причина ошибки запроса.
fn describe_error(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        text.push(' ');
        text.push_str(&s.to_string());
        src = s.source();
    }
    let t = text.to_lowercase();
    if e.is_timeout() || t.contains("timed out") {
        "нет ответа (таймаут) — похоже на блокировку".into()
    } else if t.contains("reset") || t.contains("10054") || t.contains("aborted") {
        "соединение сброшено — блокировка DPI".into()
    } else if t.contains("certificate") || t.contains("tls") || t.contains("ssl") || t.contains("handshake") {
        "ошибка TLS — подмена сертификата или блокировка".into()
    } else if t.contains("dns") || t.contains("resolve") || t.contains("11001") || t.contains("no such host") {
        "не удалось найти адрес (DNS)".into()
    } else if e.is_connect() {
        "не удалось подключиться".into()
    } else {
        let mut s = e.to_string();
        s.truncate(120);
        s
    }
}

fn check_target(url: &str, limit: u64) -> Result<Duration, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(4000))
        .connect_timeout(Duration::from_millis(2500))
        .pool_max_idle_per_host(0)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130 Safari/537.36")
        .build()
        .map_err(|e| e.to_string())?;
    let t = Instant::now();
    let resp = client.get(url).send().map_err(|e| describe_error(&e))?;
    let mut buf = Vec::new();
    match resp.take(limit).read_to_end(&mut buf) {
        Ok(_) => Ok(t.elapsed()),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.to_string().to_lowercase().contains("timed out") => {
            Err(format!("загрузка зависла после {} КБ — блокировка по объёму", buf.len() / 1024))
        }
        Err(_) => Err(format!("обрыв при загрузке после {} КБ", buf.len() / 1024)),
    }
}

/// Проверка всех целей параллельно при уже запущенном (или не запущенном) движке.
pub fn check_all(targets: &[String]) -> TestScore {
    check_all_limited(targets, 64 * 1024)
}

/// То же, но с ограничением объёма скачивания на цель (для фоновых проверок).
pub fn check_all_limited(targets: &[String], limit: u64) -> TestScore {
    let results: Vec<Result<Duration, String>> = std::thread::scope(|s| {
        let hs: Vec<_> = targets.iter().map(|t| s.spawn(move || check_target(t, limit))).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("ошибка проверки".into()))).collect()
    });
    let ok: Vec<Duration> = results.iter().filter_map(|r| r.as_ref().ok()).copied().collect();
    let avg_ms = if ok.is_empty() { 0 } else { ok.iter().map(|d| d.as_millis() as u64).sum::<u64>() / ok.len() as u64 };
    let details = targets
        .iter()
        .zip(results)
        .map(|(url, r)| match r {
            Ok(d) => TargetResult { url: url.clone(), ms: Some(d.as_millis() as u64), error: None },
            Err(e) => TargetResult { url: url.clone(), ms: None, error: Some(e) },
        })
        .collect();
    TestScore { ok: ok.len(), total: targets.len(), avg_ms, details }
}

pub enum TestEvent {
    Progress { index: usize, total: usize, profile: String },
    Result { profile: String, score: TestScore },
    Done { best: Option<String>, cancelled: bool },
    Error(String),
}

/// Профиль считается рабочим, если открывается хотя бы половина целей.
pub fn healthy(s: &TestScore) -> bool {
    s.total > 0 && s.ok * 2 >= s.total
}

/// Есть ли вообще интернет (без него переключать профили бессмысленно).
/// Проверяем TCP-соединение с публичными DNS — их не блокируют.
pub fn internet_available() -> bool {
    use std::net::{SocketAddr, TcpStream};
    ["77.88.8.8:53", "1.1.1.1:53", "8.8.8.8:53"]
        .iter()
        .filter_map(|a| a.parse::<SocketAddr>().ok())
        .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
}

/// Фоновая проверка текущего подключения (до 20 КБ на цель — экономно по трафику).
pub fn health_check() -> TestScore {
    check_all_limited(&targets(), 20 * 1024)
}

/// Лучший профиль: больше всего успешных проверок, при равенстве — быстрее.
pub fn better(a: &TestScore, b: &TestScore) -> bool {
    a.ok > b.ok || (a.ok == b.ok && a.ok > 0 && a.avg_ms < b.avg_ms)
}

/// Режимы подбора: полный (все профили, лучший по результату) или
/// аварийный (профили по убыванию прошлых результатов, до первого рабочего).
pub fn run_auto_select(
    profiles: Vec<Profile>,
    game: GameFilter,
    yt: YoutubeWs,
    cancel: Arc<AtomicBool>,
    stop_at_first_healthy: bool,
    mut emit: impl FnMut(TestEvent),
) {
    let targets = targets();
    if stop_at_first_healthy && !internet_available() {
        emit(TestEvent::Error("Нет подключения к интернету".into()));
        emit(TestEvent::Done { best: None, cancelled: true });
        return;
    }
    zapret::stop();
    // проверки и netsh — один раз, а не перед каждым профилем
    if let Err(e) = zapret::prepare() {
        emit(TestEvent::Error(e));
        emit(TestEvent::Done { best: None, cancelled: true });
        return;
    }
    let mut best: Option<(String, TestScore)> = None;
    let total = profiles.len();
    for (i, p) in profiles.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            emit(TestEvent::Done { best: best.map(|b| b.0), cancelled: true });
            return;
        }
        emit(TestEvent::Progress { index: i, total, profile: p.id.clone() });
        // WinDivert поднимается за доли секунды; упавший профиль ловим за это же время
        let score = match zapret::spawn(p, game, yt, Duration::from_millis(600)) {
            Ok(child) => {
                let s = check_all(&targets);
                zapret::kill_child(child);
                s
            }
            Err(e) => TestScore {
                ok: 0,
                total: targets.len(),
                avg_ms: 0,
                details: vec![TargetResult { url: "Запуск профиля".into(), ms: None, error: Some(e) }],
            },
        };
        if best.as_ref().map(|(_, b)| better(&score, b)).unwrap_or(score.ok > 0) {
            best = Some((p.id.clone(), score.clone()));
        }
        emit(TestEvent::Result { profile: p.id.clone(), score: score.clone() });
        // всё открылось — этот профиль и берём, дальше не ищем
        if score.ok == score.total && score.total > 0 && score.avg_ms < 1500 {
            break;
        }
        if stop_at_first_healthy && healthy(&score) {
            break;
        }
    }
    emit(TestEvent::Done { best: best.map(|b| b.0), cancelled: false });
}
