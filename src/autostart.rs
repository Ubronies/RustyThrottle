//! Автозапуск с Windows: разовая задача планировщика с правами наивысшего уровня
//! (без запроса UAC при входе, чего не даёт обычный ярлык в автозагрузке).
//!
//! Per-user установка: программа при каждом запуске кладёт себя в
//! %LOCALAPPDATA%\RustyThrottle (если запущена не оттуда), задача планировщика
//! всегда указывает на установленную копию, а задачи прошлых версий
//! (RustyThrottle-0.1.x и пр.) удаляются — в планировщике висит одна задача.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

const TASK_NAME: &str = "RustyThrottle";

/// Папка per-user установки.
pub fn install_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("RustyThrottle")
}

/// Путь установленного exe — на него всегда указывает задача планировщика.
pub fn installed_exe() -> PathBuf {
    install_dir().join("RustyThrottle.exe")
}

/// Скопировать себя в папку установки, если запущены не оттуда.
/// Ok(Some(описание)) — скопирована новая версия, Ok(None) — уже актуальна.
pub fn self_install() -> Result<Option<String>, String> {
    let cur = std::env::current_exe().map_err(|e| format!("не узнать путь exe: {e}"))?;
    let target = installed_exe();
    if same_file(&cur, &target) {
        return Ok(None);
    }
    std::fs::create_dir_all(install_dir())
        .map_err(|e| format!("не создать папку установки: {e}"))?;
    // Перезаписываем, только если размер отличается (новая версия) или файла нет —
    // лишний копийный цикл на каждый запуск не нужен
    let cur_len = std::fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
    let tgt_len = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    if tgt_len == cur_len && tgt_len > 0 {
        return Ok(None);
    }
    std::fs::copy(&cur, &target).map_err(|e| {
        format!(
            "не скопировать в {}: {e} (если установленная копия сейчас запущена — закройте её и запустите заново)",
            target.display()
        )
    })?;
    Ok(Some(format!("установлено: {}", target.display())))
}

/// Удалить задачи прошлых версий (RustyThrottle*), кроме канонической \RustyThrottle.
pub fn cleanup_stale_tasks() -> Result<Vec<String>, String> {
    let out = Command::new("schtasks")
        .args(["/Query", "/FO", "CSV", "/NH"])
        .output()
        .map_err(|e| format!("schtasks не запустился: {e}"))?;
    if !out.status.success() {
        return Err("schtasks /Query не выполнился".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut removed = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        // Первое поле CSV — полное имя задачи: "\RustyThrottle" или "\Папка\Задача"
        let Some(end) = line[1..].find('"') else { continue };
        let full = &line[1..1 + end];
        let leaf = full.rsplit('\\').next().unwrap_or("");
        if !leaf.to_lowercase().starts_with("rustythrottle") {
            continue;
        }
        if leaf.eq_ignore_ascii_case(TASK_NAME) {
            continue; // каноническая задача остаётся
        }
        if run(&["/Delete", "/F", "/TN", full]).is_ok() {
            removed.push(full.to_string());
        }
    }
    Ok(removed)
}

pub fn is_enabled() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Включить автозапуск: задача указывает на установленную копию
/// (%LOCALAPPDATA%\RustyThrottle), а не на то место, откуда запустили.
pub fn enable() -> Result<(), String> {
    let exe = installed_exe();
    if !exe.exists() {
        return Err("программа ещё не установлена — запустите exe один раз".into());
    }
    // Автозапуск всегда свернутым в трей: окно при входе в систему не нужно.
    let tr = format!("\"{}\" --minimized", exe.display());
    run(&["/Create", "/F", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/TR", &tr])
}

pub fn disable() -> Result<(), String> {
    run(&["/Delete", "/F", "/TN", TASK_NAME])
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn run(args: &[&str]) -> Result<(), String> {
    let out = Command::new("schtasks")
        .args(args)
        .output()
        .map_err(|e| format!("schtasks не запустился: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let mut text = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if text.is_empty() {
            text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        Err(format!("schtasks {}: {}", args[0], text))
    }
}
