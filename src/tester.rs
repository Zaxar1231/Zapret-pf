//! Автоподбор профиля: по очереди запускаем каждый профиль и проверяем доступность
//! Discord/YouTube/Google и т.д. Это повторяет идею `utils\test zapret.ps1`.
//! Мы скачиваем до 64 КБ ответа — так ловится и блокировка «зависанием после 16 КБ».

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{Goal, LaunchOpts, TargetResult, TestScore};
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
    // домен голосовых серверов Discord: без него «сайт открывается, а ГС не подключается»;
    // сервер картинок: частая жалоба «Discord открывается, но картинки не грузятся»
    for (needle, url) in [("discord.media", VOICE_TARGET), ("media.discordapp.net", MEDIA_TARGET)] {
        if !v.iter().any(|u| u.contains(needle)) {
            v.push(url.to_string());
        }
    }
    v
}

/// Цели для выбранной задачи: для «только Discord» не тратим время на YouTube и наоборот.
pub fn targets_for(goal: Goal) -> Vec<String> {
    let all = targets();
    if goal == Goal::Both {
        return all;
    }
    let v: Vec<String> = all.iter().filter(|u| service_of(u).is_some_and(|s| goal.wants(s))).cloned().collect();
    if v.is_empty() { all } else { v }
}

/// Сервер картинок и вложений Discord.
pub const MEDIA_TARGET: &str = "https://media.discordapp.net";

/// Профили, после которых DPI провайдера какое-то время режет соединения и искажает
/// проверку следующих (issue #18915 про ALT7) — в автоподборе они идут последними.
pub fn test_last(id: &str) -> bool {
    id.ends_with("(ALT7)")
}

/// Адрес на домене голосовых серверов Discord (отдаёт список RTC-серверов).
pub const VOICE_TARGET: &str = "https://latency.discord.media/rtc";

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

/// Таймауты: при подборе — короткие (заблокированный сайт обычно просто «висит»,
/// и ждать его долго бессмысленно), в фоновой проверке — подлиннее.
const FAST: (u64, u64) = (1000, 2000);
const SLOW: (u64, u64) = (2500, 4000);

fn check_target(url: &str, limit: u64, (connect_ms, total_ms): (u64, u64)) -> Result<Duration, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(total_ms))
        .connect_timeout(Duration::from_millis(connect_ms))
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

/// То же, но с ограничением объёма скачивания на цель (для фоновых проверок).
pub fn check_all_limited(targets: &[String], limit: u64) -> TestScore {
    run_checks(targets, limit, SLOW, None)
}

/// Параллельная проверка. `need` — сколько адресов должно открыться, чтобы профиль
/// мог оказаться лучше уже найденного: как только это стало невозможно, дальше не ждём.
fn run_checks(targets: &[String], limit: u64, timeouts: (u64, u64), need: Option<usize>) -> TestScore {
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, url) in targets.iter().enumerate() {
        let (tx, url) = (tx.clone(), url.clone());
        std::thread::spawn(move || {
            let _ = tx.send((i, check_target(&url, limit, timeouts)));
        });
    }
    drop(tx);
    let mut results: Vec<Option<Result<Duration, String>>> = vec![None; targets.len()];
    let (mut done, mut failed) = (0usize, 0usize);
    let deadline = Instant::now() + Duration::from_millis(timeouts.1 + 1500);
    while done < targets.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok((i, r)) = rx.recv_timeout(left) else { break };
        if r.is_err() {
            failed += 1;
        }
        results[i] = Some(r);
        done += 1;
        if let Some(need) = need {
            if targets.len() - failed < need {
                break; // этот профиль уже не может быть лучше найденного
            }
        }
    }
    let results: Vec<Result<Duration, String>> = results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err("не проверялся — профиль уже хуже найденного".into())))
        .collect();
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

/// К какому сервису относится адрес (для надписи «Discord работает · YouTube нет»).
pub fn service_of(url: &str) -> Option<&'static str> {
    let u = url.to_lowercase();
    if u.contains("discord") {
        Some("Discord")
    } else if u.contains("youtube") || u.contains("youtu.be") || u.contains("ytimg") || u.contains("googlevideo") {
        Some("YouTube")
    } else {
        None
    }
}

/// Сводка по сервисам: (название, открылось, всего адресов).
pub fn services(score: &TestScore) -> Vec<(&'static str, usize, usize)> {
    ["Discord", "YouTube"]
        .iter()
        .filter_map(|&name| {
            let items: Vec<_> = score.details.iter().filter(|d| service_of(&d.url) == Some(name)).collect();
            if items.is_empty() {
                return None;
            }
            Some((name, items.iter().filter(|d| d.ms.is_some()).count(), items.len()))
        })
        .collect()
}

/// Discord и YouTube открываются полностью.
/// Профиль явно сломан: Discord или YouTube не открываются совсем.
/// Только в этом случае имеет смысл переключаться — каждый перезапуск рвёт звонки.
pub fn key_service_dead(score: &TestScore, goal: Goal) -> bool {
    services(score).iter().any(|(name, ok, _)| goal.wants(name) && *ok == 0)
}

/// Сколько адресов нужных сервисов открылось.
pub fn goal_ok(score: &TestScore, goal: Goal) -> usize {
    services(score).iter().filter(|(name, ..)| goal.wants(name)).map(|(_, ok, _)| ok).sum()
}

/// Нужные сервисы открываются полностью.
pub fn key_services_ok(score: &TestScore, goal: Goal) -> bool {
    let s: Vec<_> = services(score).into_iter().filter(|(name, ..)| goal.wants(name)).collect();
    !s.is_empty() && s.iter().all(|(_, ok, total)| ok == total)
}

pub enum TestEvent {
    Progress { index: usize, total: usize, profile: String },
    Result { profile: String, score: TestScore },
    /// `running` — движок с лучшим профилем оставлен запущенным: переподключаться не нужно.
    Done { best: Option<String>, cancelled: bool, running: bool },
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
pub fn health_check(goal: Goal) -> TestScore {
    check_all_limited(&targets_for(goal), 20 * 1024)
}

/// Лучший профиль: больше всего успешных проверок, при равенстве — быстрее.
/// Для одного сервиса сначала сравниваем, сколько его адресов открылось.
pub fn better(a: &TestScore, b: &TestScore, goal: Goal) -> bool {
    if goal != Goal::Both {
        let (ga, gb) = (goal_ok(a, goal), goal_ok(b, goal));
        if ga != gb {
            return ga > gb;
        }
    }
    a.ok > b.ok || (a.ok == b.ok && a.ok > 0 && a.avg_ms < b.avg_ms)
}

/// Режимы подбора: полный (все профили, лучший по результату) или
/// аварийный (профили по убыванию прошлых результатов, до первого рабочего).
pub fn run_auto_select(
    profiles: Vec<Profile>,
    opts: LaunchOpts,
    goal: Goal,
    cancel: Arc<AtomicBool>,
    stop_at_first_healthy: bool,
    mut emit: impl FnMut(TestEvent),
) {
    let targets = targets_for(goal);
    if stop_at_first_healthy && !internet_available() {
        emit(TestEvent::Error("Нет подключения к интернету".into()));
        emit(TestEvent::Done { best: None, cancelled: true, running: false });
        return;
    }
    zapret::stop();
    // проверки и netsh — один раз, а не перед каждым профилем
    if let Err(e) = zapret::prepare() {
        emit(TestEvent::Error(e));
        emit(TestEvent::Done { best: None, cancelled: true, running: false });
        return;
    }
    let mut best: Option<(String, TestScore)> = None;
    let total = profiles.len();
    for (i, p) in profiles.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            emit(TestEvent::Done { best: best.map(|b| b.0), cancelled: true, running: false });
            return;
        }
        emit(TestEvent::Progress { index: i, total, profile: p.id.clone() });
        // WinDivert поднимается за доли секунды; упавший профиль ловим за это же время
        let need = best.as_ref().map(|(_, b)| b.ok.max(1));
        let mut alive = None;
        let score = match zapret::spawn(p, &opts, Duration::from_millis(350)) {
            Ok(child) => {
                let s = run_checks(&targets, 64 * 1024, FAST, need);
                alive = Some(child);
                s
            }
            Err(e) => TestScore {
                ok: 0,
                total: targets.len(),
                avg_ms: 0,
                details: vec![TargetResult { url: "Запуск профиля".into(), ms: None, error: Some(e) }],
            },
        };
        if best.as_ref().map(|(_, b)| better(&score, b, goal)).unwrap_or(score.ok > 0) {
            best = Some((p.id.clone(), score.clone()));
        }
        emit(TestEvent::Result { profile: p.id.clone(), score: score.clone() });
        // всё открылось или полностью работают Discord и YouTube — берём, дальше не ищем;
        // аварийный режим: годится любой профиль, где хоть что-то открывается у обоих сервисов
        let good = (score.ok == score.total && score.total > 0)
            || key_services_ok(&score, goal)
            || (stop_at_first_healthy && healthy(&score) && !key_service_dead(&score, goal));
        let is_best = best.as_ref().is_some_and(|(id, _)| id == &p.id);
        if good && is_best && !cancel.load(Ordering::Relaxed) {
            // движок уже работает с этим профилем — просто оставляем его
            drop(alive);
            emit(TestEvent::Done { best: Some(p.id.clone()), cancelled: false, running: true });
            return;
        }
        if let Some(child) = alive {
            zapret::kill_child(child);
        }
        if good {
            break;
        }
    }
    emit(TestEvent::Done { best: best.map(|b| b.0), cancelled: false, running: false });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_up_when_profile_cannot_win() {
        // закрытый порт — мгновенный отказ; «висящий» сервер — до таймаута
        let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hang_url = format!("http://{}/", hang.local_addr().unwrap());
        let targets = vec![
            "http://127.0.0.1:1/".to_string(),
            "http://127.0.0.1:1/".to_string(),
            hang_url.clone(),
            hang_url,
        ];
        let t = Instant::now();
        let s = run_checks(&targets, 1024, FAST, Some(3));
        assert!(t.elapsed() < Duration::from_millis(1500), "{:?}", t.elapsed());
        assert_eq!(s.ok, 0);
        assert_eq!(s.details.len(), 4);
    }

    #[test]
    fn service_grouping() {
        assert_eq!(service_of("https://gateway.discord.gg"), Some("Discord"));
        assert_eq!(service_of("https://redirector.googlevideo.com"), Some("YouTube"));
        assert_eq!(service_of("https://www.google.com"), None);
        let s = TestScore {
            ok: 2,
            total: 3,
            avg_ms: 100,
            details: vec![
                TargetResult { url: "https://discord.com".into(), ms: Some(100), error: None },
                TargetResult { url: "https://www.youtube.com".into(), ms: None, error: Some("x".into()) },
                TargetResult { url: "https://i.ytimg.com".into(), ms: Some(100), error: None },
            ],
        };
        assert_eq!(services(&s), vec![("Discord", 1, 1), ("YouTube", 1, 2)]);
        assert!(!key_services_ok(&s, Goal::Both));
        assert!(key_services_ok(&s, Goal::Discord));
        assert!(!key_services_ok(&s, Goal::YouTube));
    }
}
