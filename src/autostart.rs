//! Установка в систему и автозапуск с Windows.
//!
//! Exe живёт в ОБЩЕЙ папке машины C:\ProgramData\RustyThrottle: на ноутбуках
//! с двумя аккаунтами exe в профиле сисадмина недоступен юзеру (ACL чужого
//! профиля) — задача и Startup-ярлык молча не стартуют. Ярлыки — в общем
//! меню «Пуск» (ProgramData → Rusty Inc). Автозапуск — задача планировщика
//! на ГРУППУ Users (RegisteredGroup): стреляет при входе любого юзера и без
//! UAC для членов «Администраторы»; чтобы задача не глохла на батарее
//! (дефолт schtasks /Create — DisallowStartIfOnBatteries), она создаётся из
//! XML. Обычному юзеру без прав админа дополнительно кладётся ярлык в
//! Startup — задачу с повышением в его сессии не стартовать, ярлык честно
//! покажет UAC при входе. Диагностика — install.log в той же папке (юзер
//! может показать его без UAC).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::SystemInformation::GetLocalTime;

const TASK_NAME: &str = "RustyThrottle";
const START_MENU_DIR: &str = "Rusty Inc";

/// Папка установки — ОБЩАЯ для машины (ProgramData\RustyThrottle): на
/// ноутбуках с двумя аккаунтами exe в профиле сисадмина недоступен юзеру
/// (ACL чужого профиля) — задача и Startup-ярлык молча не стартуют. Exe в
/// ProgramData читается всеми, права Users-M (grant_users_write) дают юзеру
/// и автообновление.
pub fn install_dir() -> PathBuf {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("RustyThrottle")
}

/// Журнал установки/автозапуска (install.log в общей папке): виден обычному
/// юзеру без UAC — по нему диагностируем автозапуск удалённо (дискорд/почта).
pub fn diag_log(msg: &str) {
    let file = install_dir().join("install.log");
    let st = unsafe { GetLocalTime() };
    let now = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    let line = format!(
        "[{} {}] {}\r\n",
        now,
        std::env::var("USERNAME").unwrap_or_else(|_| "-".into()),
        msg
    );
    // Кап 256 КБ: при превышении переносим в install.log.1 (параллельные
    // запуски перемешивают строки, но ничего не теряется целиком).
    let ok = match std::fs::metadata(&file) {
        Ok(m) if m.len() > 256 * 1024 => {
            let _ = std::fs::rename(&file, install_dir().join("install.log.1"));
            std::fs::write(&file, &line).is_ok()
        }
        Ok(_) => std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&file)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()))
            .is_ok(),
        Err(_) => {
            let _ = std::fs::create_dir_all(install_dir());
            std::fs::write(&file, &line).is_ok()
        }
    };
    if !ok {
        eprintln!("diag_log: {}", line.trim());
    }
}

/// Старые папки установки (в профиле запустившего) — мигрируем из них.
pub fn legacy_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        v.push(base.join("Programs").join("RustyThrottle"));
        v.push(base.join("RustyThrottle"));
    }
    v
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
            diag_log(&format!(
                "self_install: скопирован exe {} → {}",
                cur.display(),
                target.display()
            ));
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

/// Удалить старые папки установки в профиле (до переезда в ProgramData);
/// из них запущены — не трогаем (файл занят).
pub fn remove_legacy() -> Option<String> {
    let cur = std::env::current_exe().ok();
    let mut removed = Vec::new();
    for old in legacy_dirs() {
        if !old.exists() {
            continue;
        }
        if cur.as_deref().map(|c| same_file(c, &old.join("RustyThrottle.exe"))).unwrap_or(false) {
            continue;
        }
        match std::fs::remove_dir_all(&old) {
            Ok(_) => removed.push(format!("убрана {}", old.display())),
            Err(e) => removed.push(format!("{}: {e}", old.display())),
        }
    }
    if removed.is_empty() {
        None
    } else {
        Some(removed.join("; "))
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
/// XML задачи: принципал — ГРУППА Users (S-1-5-32-545). Триггер «вход любого
/// пользователя»: программа поднимается в сессии того, кто вошёл, с
/// наивысшими правами (для администраторов — без UAC). Задача для
/// конкретного админ-аккаунта («Interactive only») в чужой сессии не
/// стреляет, а дефолт schtasks «не стартовать на батарее» молча глушит
/// автозапуск на ноутбуках — здесь оба исправлены.
fn task_xml() -> String {
    let exe = installed_exe().display().to_string();
    let work = install_dir().display().to_string();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals>
    <Principal id="Author">
      <GroupId>S-1-5-32-545</GroupId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Triggers>
    <LogonTrigger/>
  </Triggers>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>--minimized</Arguments>
      <WorkingDirectory>{work}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>"#
    )
}

/// Включить автозапуск: задача всегда указывает на установленную копию,
/// старт — свернутым в трей.
pub fn enable() -> Result<(), String> {
    let exe = installed_exe();
    if !exe.exists() {
        return Err("программа ещё не установлена — запустите exe один раз".into());
    }
    // XML-задача группы Users (см. task_xml): UTF-16LE с BOM, как ждёт schtasks.
    // Имя файла уникально (PID + наносекунды) и создаётся эксклюзивно:
    // предсказуемое имя в temp = окно для подмены задачи между записью и
    // чтением schtasks; плюс два процесса (GUI + --install) не дерутся.
    let xml = task_xml();
    let bytes = utf16le_with_bom(&xml);
    let xml_path = std::env::temp_dir().join(format!(
        "rustythrottle-task-{}-{}.xml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&xml_path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes));
    if written.is_ok() {
        let created = run(&[
            "/Create", "/F", "/XML",
            xml_path.to_str().unwrap_or_default(),
            "/TN", TASK_NAME,
        ]);
        let _ = std::fs::remove_file(&xml_path);
        match created {
            Ok(_) => {
                diag_log("enable: задача создана из XML (группа Users, батарея разрешена)");
                return Ok(());
            }
            Err(e) => {
                diag_log(&format!("enable: XML-задача не создана: {e} — пробую fallback"));
            }
        }
    } else {
        diag_log("enable: не записать temp XML (эксклюзивно) — пробую fallback");
    }
    // Fallback: задача аккаунта, под которым работаем (старый путь)
    let tr = format!("\"{}\" --minimized", exe.display());
    let fb = run(&["/Create", "/F", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/TR", &tr]);
    match &fb {
        Ok(_) => diag_log("enable: fallback-задача создана (ONLOGON)"),
        Err(e) => diag_log(&format!("enable: fallback не создан: {e}")),
    }
    fb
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
    let res = run_hidden(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps],
    );
    match &res {
        Ok(_) => diag_log(&format!("enable_user_startup: Startup-ярлык создан ({user})")),
        Err(e) => diag_log(&format!("enable_user_startup: ярлык не создан ({user}): {e}")),
    }
    res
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
    let running_from_here = cur.as_deref().map(|c| same_file(c, &exe)).unwrap_or(false);
    // Собственный exe rd не удалит (файл занят запущенным процессом, а живая
    // копия в трее может держать его бесконечно) — планировляем переименование
    // при перезагрузке, остальное дочищает отцепленный cmd.
    if running_from_here {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            let _ = MoveFileExW(
                windows::core::PCWSTR::from_raw(w.as_ptr()),
                None,
                MOVEFILE_DELAY_UNTIL_REBOOT,
            );
        }
    }
    // Отцепленный cmd дочистит папки, когда процесс умрёт и отпустит exe
    let mut dirs = vec![install_dir()];
    dirs.extend(legacy_dirs());
    let rd = dirs
        .iter()
        .map(|d| format!("rd /s /q \"{}\"", d.display()))
        .collect::<Vec<_>>()
        .join(" & ");
    let script = format!("timeout /t 2 /nobreak >nul & {rd}");
    Command::new("cmd")
        .args(["/c", &script])
        .creation_flags(0x08000000 | 0x00000008) // CREATE_NO_WINDOW | DETACHED_PROCESS
        .spawn()
        .map_err(|e| format!("не запустить дочистку папок: {e}"))?;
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

/// UTF-16LE с BOM — формат, который ждёт schtasks /Create /XML.
fn utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for u in std::iter::once(0xFEFFu16).chain(s.encode_utf16()) {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_critical_flags() {
        // регрессия 0.2.9: schtasks /Create молча ставил «не стартовать на
        // батарее» — задача глохла на всех ноутбуках; эти флаги никто не
        // закреплял тестом, поэтому он тут
        let xml = task_xml();
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<GroupId>S-1-5-32-545</GroupId>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<LogonTrigger/>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Arguments>--minimized</Arguments>"));
    }

    #[test]
    fn utf16le_bom_encoding() {
        assert_eq!(utf16le_with_bom("AB"), [0xFF, 0xFE, 0x41, 0x00, 0x42, 0x00]);
    }
}
