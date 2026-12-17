//! Установка в систему и автозапуск с Windows.
//!
//! Exe живёт в %LOCALAPPDATA%\Programs\RustyThrottle (профиль того, кто
//! повышает права — на машинах с отдельным сисадминским аккаунтом это админ).
//! Ярлыки — в ОБЩЕМ меню «Пуск» (ProgramData → Rusty Inc): видны и юзеру,
//! и админу. Автозапуск — задача планировщика (без UAC при входе); если
//! интерактивный юзер не совпадает с тем, под кем работает программа, ему
//! дополнительно кладётся ярлык в Startup — задача с повышением в чужой
//! сессии не стартует, а ярлык честно покажет UAC при входе.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const TASK_NAME: &str = "RustyThrottle";
const START_MENU_DIR: &str = "Rusty Inc";

/// Папка per-user установки (как у соседей: %LOCALAPPDATA%\Programs\<App>).
pub fn install_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("Programs").join("RustyThrottle")
}

/// Старая папка установки (до появления ярлыков в Пуске) — мигрируем из неё.
pub fn legacy_install_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("RustyThrottle")
}

/// Путь установленного exe — на него указывают задача и ярлыки.
pub fn installed_exe() -> PathBuf {
    install_dir().join("RustyThrottle.exe")
}

/// Папка «Пуск → Rusty Inc» — ОБЩАЯ для всех пользователей (ProgramData):
/// программа всегда работает с повышением, часто под другим аккаунтом
/// (сисадминским), и per-user ярлыки оказываются не в меню интерактивного
/// юзера — общий каталог виден всем и всегда доступен для записи админу.
pub fn start_menu_dir() -> PathBuf {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| ".".into());
    PathBuf::from(base)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join(START_MENU_DIR)
}

/// Скопировать себя в папку установки, если запущены не оттуда.
/// Ok(Some(описание)) — скопирована новая версия, Ok(None) — уже актуальна.
pub fn self_install() -> Result<Option<String>, String> {
    let cur = std::env::current_exe().map_err(|e| format!("не узнать путь exe: {e}"))?;
    let target = installed_exe();
    let mut notes: Option<String> = None;
    if !same_file(&cur, &target) {
        std::fs::create_dir_all(install_dir())
            .map_err(|e| format!("не создать папку установки: {e}"))?;
        // Перезаписываем, только если размер отличается (новая версия) или файла нет —
        // лишний копийный цикл на каждый запуск не нужен
        let cur_len = std::fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
        let tgt_len = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
        if tgt_len != cur_len || tgt_len == 0 {
            std::fs::copy(&cur, &target).map_err(|e| {
                format!(
                    "не скопировать в {}: {e} (если установленная копия сейчас запущена — закройте её и запустите заново)",
                    target.display()
                )
            })?;
            notes = Some(format!("установлено: {}", target.display()));
        }
    }
    // Users (S-1-5-32-545) — запись в папку установки: автообновление должно
    // работать у обычного юзера без UAC (скачать .exe.new и подменить exe).
    // Идемпотентно и дёшево — разрешение выдаётся при каждом старте.
    if let Err(e) = grant_users_write(&install_dir()) {
        notes = match notes {
            Some(n) => Some(format!("{n}; права Users: {e}")),
            None => Some(format!("права Users: {e}")),
        };
    }
    // Ярлыки в Пуске: PROGRAMS\программа и PROGRAMS\деинсталлятор
    if let Err(e) = create_shortcuts() {
        notes = match notes {
            Some(n) => Some(format!("{n}; {e}")),
            None => Some(e),
        };
    }
    // Остатки v0.2.6: per-user ярлыки в профиле текущего аккаунта — убираем
    if let Some(base) = std::env::var_os("APPDATA").map(PathBuf::from) {
        let old_dir = base
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join(START_MENU_DIR);
        for name in ["RustyThrottle.lnk", "Удалить RustyThrottle.lnk"] {
            let _ = std::fs::remove_file(old_dir.join(name));
        }
    }
    Ok(notes)
}

/// Ярлыки «Rusty Inc»: программа + «Удалить RustyThrottle» (--uninstall).
fn create_shortcuts() -> Result<(), String> {
    let dir = start_menu_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("не создать папку меню Пуск: {e}"))?;
    let exe = installed_exe().display().to_string();
    let work = install_dir().display().to_string();
    let menu = dir.display().to_string();
    let ps = format!(
        "$s = New-Object -ComObject WScript.Shell; \
         $a = $s.CreateShortcut('{menu}\\RustyThrottle.lnk'); \
         $a.TargetPath = '{exe}'; $a.WorkingDirectory = '{work}'; $a.IconLocation = '{exe},0'; $a.Save(); \
         $u = $s.CreateShortcut('{menu}\\Удалить RustyThrottle.lnk'); \
         $u.TargetPath = '{exe}'; $u.Arguments = '--uninstall'; $u.WorkingDirectory = '{work}'; $u.IconLocation = '{exe},0'; $u.Save();"
    );
    run_hidden(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps],
    )
}

/// Удалить старую папку установки (%LOCALAPPDATA%\RustyThrottle) — миграция
/// в Programs\RustyThrottle; из неё запущены — не трогаем (файл занят).
pub fn remove_legacy() -> Option<String> {
    let old = legacy_install_dir();
    if !old.exists() {
        return None;
    }
    if let Ok(cur) = std::env::current_exe() {
        if same_file(&cur, &old.join("RustyThrottle.exe")) {
            return None;
        }
    }
    match std::fs::remove_dir_all(&old) {
        Ok(_) => Some(format!("убрана старая папка установки {}", old.display())),
        Err(e) => Some(format!("старая папка {}: {e}", old.display())),
    }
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
/// (%LOCALAPPDATA%\Programs\RustyThrottle), а не на то место, откуда запустили.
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

/// Путь к Startup-папке профиля пользователя.
fn user_startup_dir(user: &str) -> PathBuf {
    PathBuf::from("C:\\Users").join(user)
        .join("AppData")
        .join("Roaming")
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
}

/// Ярлык в Startup интерактивного юзера. Задача с повышением в чужой сессии
/// не стартует (Run As User — админ, «Interactive only», а логинится юзер):
/// ярлык при входе юзера честно покажет UAC и поднимет программу в его сессии.
pub fn enable_user_startup(user: &str) -> Result<(), String> {
    if user.is_empty() {
        return Err("интерактивный юзер не определён".into());
    }
    let dir = user_startup_dir(user);
    if !dir.is_dir() {
        return Err(format!("профиль {} не найден", dir.display()));
    }
    let exe = installed_exe().display().to_string();
    let work = install_dir().display().to_string();
    let dir_s = dir.display().to_string();
    let ps = format!(
        "$s = New-Object -ComObject WScript.Shell; \
         $a = $s.CreateShortcut('{dir_s}\\RustyThrottle.lnk'); \
         $a.TargetPath = '{exe}'; $a.WorkingDirectory = '{work}'; $a.IconLocation = '{exe},0'; $a.Save();"
    );
    run_hidden("powershell", &["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
}

/// Убрать Startup-ярлык интерактивного юзера (выключение автозапуска/uninstall).
pub fn disable_user_startup(user: &str) {
    if user.is_empty() {
        return;
    }
    let _ = std::fs::remove_file(user_startup_dir(user).join("RustyThrottle.lnk"));
}

/// Полное удаление: задача, ярлыки «Rusty Inc» (общие), Startup-ярлык юзера,
/// обе папки установки. Сам exe запущен и не удаляется — папку дочищает
/// отцепленный cmd через 2 с.
pub fn uninstall(interactive: Option<&str>) -> Result<String, String> {
    let mut notes = Vec::new();
    if disable().is_ok() {
        notes.push("задача автозапуска удалена");
    } else {
        notes.push("задача автозапуска не найдена");
    }
    if let Some(u) = interactive {
        disable_user_startup(u);
        notes.push("Startup-ярлык проверен");
    }
    let menu = start_menu_dir();
    for name in ["RustyThrottle.lnk", "Удалить RustyThrottle.lnk"] {
        match std::fs::remove_file(menu.join(name)) {
            Ok(_) => notes.push("ярлык удалён"),
            Err(_) => notes.push("ярлык не найден"),
        }
    }
    // Папку меню Пуска не трогаем: её используют соседние программы.
    let cur = std::env::current_exe().ok();
    let exe = installed_exe();
    let dir = install_dir();
    let legacy = legacy_install_dir();
    let running_from_here = cur.as_deref().map(|c| same_file(c, &exe)).unwrap_or(false);
    // Отцепленный cmd дочистит папку, когда процесс умрёт и отпустит exe
    let script = format!(
        "timeout /t 2 /nobreak >nul & rd /s /q \"{dir}\" & rd /s /q \"{legacy}\"",
        dir = dir.display(),
        legacy = legacy.display()
    );
    Command::new("cmd")
        .args(["/c", &script])
        .creation_flags(0x08000000 | 0x00000008) // CREATE_NO_WINDOW | DETACHED_PROCESS
        .spawn()
        .map_err(|e| format!("не запустить дочистку папок: {e}"))?;
    let _ = running_from_here;
    Ok(notes.join("; "))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Users — Modify на папку установки (с наследованием на файлы): без этого
/// обычный юзер не сможет подменить exe при автообновлении.
fn grant_users_write(dir: &Path) -> Result<(), String> {
    let out = Command::new("icacls")
        .arg(dir)
        .args(["/grant", "*S-1-5-32-545:(OI)(CI)M"])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("icacls не запустился: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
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

/// Запуск без окна консоли (ярлыки/PowerShell из GUI-процесса).
fn run_hidden(program: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(program)
        .args(args)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("{program} не запустился: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}
