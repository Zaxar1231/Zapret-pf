//! Профили (стратегии) zapret — это файлы `general*.bat` из flowseal/zapret-discord-youtube.
//! Каждый .bat запускает движок (`bin\winws2.exe` в zapret 2.x, `bin\winws.exe` в 1.x)
//! с длинным списком аргументов. Мы разбираем этот список и запускаем движок напрямую —
//! без консольных окон и без .bat.

use std::path::Path;

use crate::config::LaunchOpts;
use crate::paths;

#[derive(Clone, Debug)]
pub struct Profile {
    /// Имя файла без расширения, например `general (ALT3)` — служит ключом.
    pub id: String,
    /// Короткое имя для интерфейса, например `ALT3`.
    pub title: String,
    /// Аргументы winws.exe с ещё не подставленными переменными (%BIN%, %LISTS%, ...).
    pub args: Vec<String>,
}

/// Опции, которые выбирают трафик (а не описывают, как его обходить).
fn is_selector(arg: &str) -> bool {
    const SEL: [&str; 9] = ["--name=", "--filter-", "--hostlist", "--ipset", "--import=", "--template", "--wf-", "--ipcache", "--lua-init="];
    SEL.iter().any(|p| arg.starts_with(p)) || arg == "--new"
}

fn has_port(arg: &str, prefix: &str, port: &str) -> bool {
    arg.strip_prefix(prefix).is_some_and(|ports| ports.split(',').any(|p| p == port))
}

/// Исправление «бесконечного подключения к RTC» (issue #18993 в zapret-discord-youtube):
/// голосовой WebSocket Discord идёт к *.discord.media на 443 или на 2053–8443.
/// В профилях для 2053–8443 стоит отдельный метод, который у многих провайдеров
/// не проходит, хотя метод для 443 работает. Даём блоку «Discord Media» действия
/// блока, который обходит 443 для list-general (там и discord.com).
pub fn discord_voice_fix(args: Vec<String>) -> Vec<String> {
    let mut blocks: Vec<Vec<String>> = vec![Vec::new()];
    for a in args {
        let end = a == "--new";
        blocks.last_mut().unwrap().push(a);
        if end {
            blocks.push(Vec::new());
        }
    }
    let media = blocks.iter().position(|b| {
        b.iter().any(|a| a.starts_with("--hostlist-domains=") && a.contains("discord.media"))
            && b.iter().any(|a| has_port(a, "--filter-tcp=", "2053"))
            && !b.iter().any(|a| has_port(a, "--filter-tcp=", "443"))
    });
    let tls = blocks.iter().position(|b| {
        b.iter().any(|a| has_port(a, "--filter-tcp=", "443"))
            && b.iter().any(|a| a.starts_with("--hostlist=") && a.contains("list-general"))
    });
    if let (Some(m), Some(t)) = (media, tls) {
        let actions: Vec<String> = blocks[t].iter().filter(|a| !is_selector(a)).cloned().collect();
        if !actions.is_empty() {
            let ends_new = blocks[m].last().is_some_and(|a| a == "--new");
            let mut b: Vec<String> = blocks[m].iter().filter(|a| is_selector(a) && *a != "--new").cloned().collect();
            b.extend(actions);
            if ends_new {
                b.push("--new".into());
            }
            blocks[m] = b;
        }
    }
    blocks.concat()
}

impl Profile {
    /// Готовые аргументы для запуска движка.
    pub fn resolved_args(&self, o: &LaunchOpts) -> Vec<String> {
        let yt = o.youtube_ws;
        let zapret = paths::with_trailing_sep(&paths::zapret_dir());
        let bin = paths::with_trailing_sep(&paths::bin_dir());
        let lists = paths::with_trailing_sep(&paths::lists_dir());
        let lua = paths::with_trailing_sep(&paths::lua_dir());
        let (gtcp, gudp) = o.game.ports(&o.game_tcp, &o.game_udp);
        let (gtcp, gudp) = (gtcp.as_str(), gudp.as_str());
        let mut out = Vec::new();
        for a in &self.args {
            // переменные, которые раскрываются в несколько аргументов (или в ничто)
            match a.as_str() {
                "%YoutubeWSOptions%" => {
                    out.extend(yt.options(&lua));
                    continue;
                }
                "%YoutubeWSProfile%" => {
                    out.extend(yt.profile());
                    continue;
                }
                _ => {}
            }
            let v = a
                .replace("%BIN%", &bin)
                .replace("%LISTS%", &lists)
                .replace("%LUA%", &lua)
                .replace("%~dp0", &zapret)
                .replace("%GameFilterTCP%", gtcp)
                .replace("%GameFilterUDP%", gudp)
                .replace("%GameFilter%", gtcp)
                .replace("%YoutubeWSOptions%", "")
                .replace("%YoutubeWSProfile%", "")
                .replace("%%", "%");
            if !v.is_empty() {
                out.push(v);
            }
        }
        if o.voice_fix {
            out = discord_voice_fix(out);
        }
        out
    }
}

/// Загружает все профили из папки zapret, отсортированные как в service.bat
/// (числа сравниваются по значению: ALT2 < ALT10).
pub fn load_profiles() -> Vec<Profile> {
    let dir = paths::zapret_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<Profile> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().map(|e| e.eq_ignore_ascii_case("bat")).unwrap_or(false)
                && !p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase().starts_with("service"))
                    .unwrap_or(true)
        })
        .filter_map(|p| parse_profile(&p))
        .collect();
    out.sort_by_key(|p| natural_key(&p.id));
    out
}

fn parse_profile(path: &Path) -> Option<Profile> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let args = parse_bat_args(&text)?;
    let id = path.file_stem()?.to_string_lossy().to_string();
    Some(Profile { title: short_title(&id), id, args })
}

pub fn short_title(id: &str) -> String {
    let s = id.trim();
    if let Some(inner) = s
        .strip_prefix("general")
        .map(str::trim)
        .and_then(|r| r.strip_prefix('('))
        .and_then(|r| r.strip_suffix(')'))
    {
        return inner.trim().to_string();
    }
    if s.eq_ignore_ascii_case("general") {
        return "GENERAL".to_string();
    }
    s.to_string()
}

fn natural_key(s: &str) -> String {
    let mut out = String::new();
    let mut num = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            if !num.is_empty() {
                out.push_str(&format!("{:0>8}", num));
                num.clear();
            }
            out.push(c);
        }
    }
    if !num.is_empty() {
        out.push_str(&format!("{:0>8}", num));
    }
    out
}

/// Извлекает аргументы движка из текста .bat.
pub fn parse_bat_args(text: &str) -> Option<Vec<String>> {
    // 1. Склеиваем строки, продолженные символом ^ в конце. Пустые строки внутри
    //    продолжения пропускаем: zapret 2.x разделяет ими блоки аргументов.
    let mut logical = Vec::new();
    let mut cur = String::new();
    let mut continuing = false;
    for line in text.lines() {
        let t = line.trim_end();
        if continuing && t.trim().is_empty() {
            continue;
        }
        if let Some(stripped) = t.strip_suffix('^') {
            cur.push_str(stripped);
            cur.push(' ');
            continuing = true;
        } else {
            cur.push_str(t);
            logical.push(std::mem::take(&mut cur));
            continuing = false;
        }
    }
    if !cur.is_empty() {
        logical.push(cur);
    }

    // 2. Ищем строку с запуском движка.
    for line in logical {
        let l = line.trim_start();
        if l.starts_with("::") || l.to_lowercase().starts_with("rem ") {
            continue;
        }
        let lower = line.to_lowercase();
        let found = paths::WINWS_NAMES.iter().find_map(|n| lower.find(n).map(|p| p + n.len()));
        if let Some(end) = found {
            let rest = &line[end..];
            let rest = rest.strip_prefix('"').unwrap_or(rest);
            let args = tokenize(rest);
            if !args.is_empty() {
                return Some(args);
            }
        }
    }
    None
}

/// Разбивает командную строку cmd.exe на аргументы: пробелы вне кавычек разделяют,
/// кавычки удаляются, `^x` вне кавычек превращается в `x`.
fn tokenize(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut has = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_q = !in_q;
                has = true;
            }
            '^' if !in_q => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has = true;
                }
            }
            c if c.is_whitespace() && !in_q => {
                if has {
                    args.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        args.push(cur);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GameFilter, YoutubeWs};

    #[test]
    fn parses_general_bat() {
        let bat = r#"@echo off
cd /d "%~dp0"
set "BIN=%~dp0bin\"
start "zapret: %~n0" /min "%BIN%winws.exe" --wf-tcp=80,443,%GameFilterTCP% --wf-udp=443 ^
--filter-udp=443 --hostlist="%LISTS%list-general.txt" --dpi-desync=fake --new ^
--filter-tcp=443 --dpi-desync-fake-tls=0x00 --dpi-desync-fake-tls="%BIN%tls clienthello.bin"
"#;
        let args = parse_bat_args(bat).unwrap();
        assert_eq!(args[0], "--wf-tcp=80,443,%GameFilterTCP%");
        assert!(args.contains(&"--hostlist=%LISTS%list-general.txt".to_string()));
        assert!(args.contains(&"--new".to_string()));
        assert_eq!(args.last().unwrap(), "--dpi-desync-fake-tls=%BIN%tls clienthello.bin");
    }

    #[test]
    fn parses_zapret2_bat_with_blank_lines() {
        let bat = "@echo off\r\nset \"LUA=%~dp0lua\\\"\r\n\
start \"zapret: %~n0\" /min \"%BIN%winws2.exe\" --wf-tcp-out=80,443,%GameFilterTCP% %YoutubeWSOptions% ^\r\n\
\r\n\
--lua-init=@\"%LUA%blobs.lua\" ^\r\n\
\r\n\
%YoutubeWSProfile% ^\r\n\
--name=\"Domain Quic\" ^\r\n\
--hostlist=\"%LISTS%list-general.txt\"         --hostlist=\"%LISTS%list-general-user.txt\" ^\r\n\
--lua-desync=fake:blob=ACTIVE_GAME:repeats=12:payload=all\r\n";
        let args = parse_bat_args(bat).unwrap();
        assert_eq!(args[0], "--wf-tcp-out=80,443,%GameFilterTCP%");
        assert!(args.contains(&"--lua-init=@%LUA%blobs.lua".to_string()));
        assert!(args.contains(&"--name=Domain Quic".to_string()));
        assert_eq!(args.last().unwrap(), "--lua-desync=fake:blob=ACTIVE_GAME:repeats=12:payload=all");

        let p = Profile { id: "general".into(), title: "GENERAL".into(), args: args.clone() };
        let mut o = LaunchOpts { youtube_ws: YoutubeWs::Disabled, ..Default::default() };
        let off = p.resolved_args(&o);
        assert!(off.iter().all(|a| !a.contains('%')), "{off:?}");
        assert!(!off.iter().any(|a| a.contains("GooglevideoWS")));
        o.youtube_ws = YoutubeWs::WsDisorder;
        let on = p.resolved_args(&o);
        assert!(on.iter().any(|a| a == "--name=GooglevideoWS"));
        assert!(on.iter().any(|a| a.starts_with("--lua-init=@") && a.ends_with("wssize-retry.lua")));
        assert_eq!(on.len(), off.len() + 4 + 12);
    }

    #[test]
    fn game_filter_ports() {
        let p = Profile { id: "g".into(), title: "G".into(), args: vec!["--wf-tcp-out=80,443,%GameFilterTCP%".into(), "--wf-udp-out=443,%GameFilterUDP%".into()] };
        let mut o = LaunchOpts::default();
        assert_eq!(p.resolved_args(&o), ["--wf-tcp-out=80,443,12", "--wf-udp-out=443,12"]);
        o.game = GameFilter::Udp;
        o.game_udp = "27015-27050".into();
        assert_eq!(p.resolved_args(&o), ["--wf-tcp-out=80,443,12", "--wf-udp-out=443,27015-27050"]);
    }

    #[test]
    fn voice_fix_copies_443_method() {
        let a = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let args = a("--wf-tcp-out=80,443 --new \
            --name=Discord_Media --filter-tcp=2053,2083,2087,2096,8443 --hostlist-domains=discord.media --payload=tls_client_hello --lua-desync=multisplit:seqovl=681 --new \
            --name=Domain_TLS --filter-tcp=80,443 --hostlist=C:/z/lists/list-general.txt --import=h --payload=tls_client_hello --lua-desync=fake:blob=stun2 --lua-desync=multisplit:seqovl=661 --new \
            --name=IP --filter-tcp=443 --ipset=x --lua-desync=other");
        let args: Vec<String> = args.into_iter().filter(|s| s != "\\").collect();
        let fixed = discord_voice_fix(args.clone());
        let media: Vec<&String> = fixed.iter().skip_while(|s| *s != "--name=Discord_Media").take_while(|s| *s != "--new").collect();
        assert_eq!(
            media,
            ["--name=Discord_Media", "--filter-tcp=2053,2083,2087,2096,8443", "--hostlist-domains=discord.media", "--payload=tls_client_hello", "--lua-desync=fake:blob=stun2", "--lua-desync=multisplit:seqovl=661"]
        );
        assert_eq!(fixed.iter().filter(|s| *s == "--new").count(), 3);
        // остальные блоки не тронуты
        assert!(fixed.ends_with(&args[args.len() - 13..]));
        // профиль без отдельного блока Discord Media не меняется
        let plain = a("--name=Domain_TLS --filter-tcp=80,443,2053 --hostlist=list-general.txt --lua-desync=x");
        assert_eq!(discord_voice_fix(plain.clone()), plain);
    }

    #[test]
    fn titles() {
        assert_eq!(short_title("general (ALT10)"), "ALT10");
        assert_eq!(short_title("general"), "GENERAL");
        assert_eq!(short_title("general (FAKE TLS AUTO)"), "FAKE TLS AUTO");
    }

    #[test]
    fn natural_sort() {
        assert!(natural_key("general (ALT2)") < natural_key("general (ALT10)"));
    }
}
