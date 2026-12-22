//! Отчёт об ошибке одной кнопкой: сведения о процессоре и хвост журнала без личных данных.
//! Никуда не отправляется: кладём в буфер обмена, а человек сам решает, кому его отдать.

use std::time::{Duration, Instant};

use crate::{setup, win};

/// Столько последних строк журнала.
const LINES: usize = 80;

/// Часть службы. Долго: процессор опрашивает отдельная копия программы.
pub fn make() -> Result<String, String> {
    let data = setup::data_dir();
    let mut asking = win::retry(|| {
        std::process::Command::new(std::env::current_exe()?)
            .arg("--selftest")
            .args(setup::is_dev().then_some("--dev"))
            .spawn()
    })
    .map_err(|e| e.to_string())?;
    let until = Instant::now() + Duration::from_secs(60);
    while asking.try_wait().map_err(|e| e.to_string())?.is_none() {
        if Instant::now() > until {
            let _ = asking.kill();
            return Err("процессор не ответил за минуту".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let read = |name: &str| std::fs::read(data.join(name)).map_err(|e| format!("{name}: {e}"));
    let cpu = String::from_utf8_lossy(&read("selftest.txt")?).into_owned();
    Ok(format!(
        "{}\r\nWindows build {}\r\n\r\n{}\r\n",
        cpu.trim_start_matches('\u{feff}'),
        win::windows_build(),
        journal(&data)
    ))
}

/// Дописать журнал окна и убрать личное.
pub fn finish(service: &str) -> Result<String, String> {
    let dir = setup::user_dir();
    let text = format!("{service}\r\n{}\r\n", journal(&dir));
    let text = scrub(&text, win::session_user().as_deref().unwrap_or(""));
    win::write_atomic(&dir.join("report.txt"), text.as_bytes())?;
    Ok(text)
}

fn journal(dir: &std::path::Path) -> String {
    let all = std::fs::read(dir.join("log.txt")).unwrap_or_default();
    let all = String::from_utf8_lossy(&all);
    let tail: Vec<&str> = all.lines().collect();
    tail[tail.len().saturating_sub(LINES)..].join("\r\n")
}

/// Убрать имя пользователя и компьютера: `user` — «ПК\Имя».
fn scrub(text: &str, user: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // имя папки профиля бывает не таким, как имя для входа
    while let Some(at) = rest.to_ascii_lowercase().find("\\users\\") {
        let name = at + "\\users\\".len();
        out += &rest[..name];
        out += "***";
        let end = rest[name..].find(['\\', '\r', '\n', '"']);
        rest = &rest[end.map_or(rest.len(), |e| name + e)..];
    }
    out += rest;
    // короткое имя вроде «PC» встретилось бы внутри обычных слов
    for name in user.split('\\').filter(|n| n.chars().count() > 3) {
        out = out.replace(name, "***");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_names_in_the_report() {
        let log = "установка 0.4.0 из C:\\Users\\Иван Петров\\Downloads\\RustyThrottle.User.exe\r\n\
                   правило для IVAN-PC\r\nне удалился C:\\USERS\\ivan\\x.lnk\r\nAMD Ryzen 7 8745HS";
        let s = scrub(log, "IVAN-PC\\ivan");
        assert!(!s.contains("Иван") && !s.contains("IVAN-PC") && !s.contains("ivan"), "{s}");
        assert!(s.contains("\\Users\\***\\Downloads\\RustyThrottle.User.exe"));
        assert!(s.ends_with("AMD Ryzen 7 8745HS"));
        assert_eq!(scrub("без путей", ""), "без путей");
    }
}
