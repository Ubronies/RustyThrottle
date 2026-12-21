//! Установка и переезд со старых версий. Программа ставит сама себя: exe и все данные лежат в
//! `Program Files\RustyThrottle`, куда пишет только администратор, — ведь она работает с его правами.
//!
//! До 0.3.0 от программы оставались копии в профиле и в ProgramData, служба, задача планировщика
//! и ярлыки в двух местах. Всё это убирает `remove_old`.

use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

use crate::win::{self, log, retry, same_path, system_tool, wide, Owned};

const EXE: &str = "RustyThrottle.exe";
const NAME: &str = "RustyThrottle";
const MENU: &str = "Rusty Inc";
pub const UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\RustyThrottle";
/// Служба версии 0.2.15.
const OLD_SERVICE: &str = "RustyThrottleHardwareV1";

/// Запуск из папки сборки (`--dev`): ничего не ставим, данные рядом с exe.
static DEV: AtomicBool = AtomicBool::new(false);

pub fn set_dev() {
    DEV.store(true, Ordering::Relaxed);
}

pub fn is_dev() -> bool {
    DEV.load(Ordering::Relaxed)
}

pub fn install_dir() -> PathBuf {
    if is_dev() {
        let me = std::env::current_exe().unwrap_or_default();
        return me.parent().unwrap_or(Path::new(".")).to_path_buf();
    }
    win::program_files().join(NAME)
}

pub fn data_dir() -> PathBuf {
    install_dir().join("Data")
}

pub fn exe() -> PathBuf {
    install_dir().join(EXE)
}

pub fn is_installed_copy() -> bool {
    is_dev() || std::env::current_exe().is_ok_and(|me| same_path(&me, &exe()))
}

// --- Процессы ---

pub struct Proc {
    pub pid: u32,
    pub name: String,
}

pub fn processes() -> Vec<Proc> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    // SAFETY: снимок закрывает Owned, структура с проставленным размером
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let snap = Owned(snap);
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap.0, &mut e);
        while more != 0 {
            let len = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            out.push(Proc {
                pid: e.th32ProcessID,
                name: String::from_utf16_lossy(&e.szExeFile[..len]),
            });
            more = Process32NextW(snap.0, &mut e);
        }
    }
    out
}

fn open_process(pid: u32, rights: u32) -> Option<Owned> {
    // SAFETY: хэндл закрывает Owned
    let h = unsafe { OpenProcess(rights, 0, pid) };
    (!h.is_null()).then_some(Owned(h))
}

pub fn process_path(pid: u32) -> Option<PathBuf> {
    let h = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    // SAFETY: буфер и его длина в символах
    let ok = unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut n) } != 0;
    ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
}

fn session(pid: u32) -> u32 {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut s = u32::MAX;
    // SAFETY: выходной параметр
    unsafe { ProcessIdToSessionId(pid, &mut s) };
    s
}

pub fn same_session(pid: u32) -> bool {
    session(pid) == session(std::process::id())
}

/// Копия, которую планировщик запустил до входа в Windows: в нулевом сеансе людей не бывает.
pub fn early_copies() -> Vec<u32> {
    let mut list = other_copies();
    list.retain(|&p| session(p) == 0);
    list
}

/// Подождать завершения процесса; true — его больше нет.
pub fn wait_exit(pid: u32, wait: Duration) -> bool {
    match open_process(pid, PROCESS_SYNCHRONIZE) {
        // SAFETY: хэндл с правом ожидания
        Some(h) => unsafe { WaitForSingleObject(h.0, wait.as_millis() as u32) == WAIT_OBJECT_0 },
        None => true,
    }
}

/// Завершить процесс, если он точно наш: номер мог достаться чужой программе.
pub fn finish(pid: u32) {
    if !process_path(pid).is_some_and(|p| is_ours(&p)) {
        return;
    }
    log(&format!("завершаю зависшую копию {pid}"));
    if let Some(h) = open_process(pid, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE) {
        // SAFETY: хэндл с нужными правами
        unsafe {
            TerminateProcess(h.0, 1);
            WaitForSingleObject(h.0, 5000);
        }
    }
}

fn is_ours(p: &Path) -> bool {
    let Some(dir) = p.parent() else { return false };
    same_path(dir, &install_dir()) || old_dirs().iter().any(|d| same_path(d, dir))
}

/// Другие копии программы из известных папок, во всех сеансах.
pub fn other_copies() -> Vec<u32> {
    let me = std::process::id();
    processes()
        .into_iter()
        .filter(|p| p.pid != me && p.name.to_lowercase().starts_with("rustythrottle"))
        .filter(|p| process_path(p.pid).is_some_and(|path| is_ours(&path)))
        .map(|p| p.pid)
        .collect()
}

/// Закрыть остальные копии: сначала вежливо, потом силой. `restore` — пусть вернут заводские лимиты.
pub fn close_others(restore: bool) {
    let pids = other_copies();
    if pids.is_empty() {
        return;
    }
    crate::shell::ask_to_exit(restore);
    let until = Instant::now() + Duration::from_secs(6);
    for pid in pids {
        // версии до 0.3.0 просьбу не поймут: у них нет нашего окна
        let old = process_path(pid).is_some_and(|p| !p.starts_with(install_dir()));
        if old || !wait_exit(pid, until.saturating_duration_since(Instant::now())) {
            finish(pid);
        }
    }
}

// --- Установка ---

/// Поставить себя в Program Files. true — переехали со старой версии.
pub fn install() -> Result<bool, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    // пока читаем, писать в файл нельзя никому: на место программы не встанет чужая половина
    let bytes = {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        let mut b = Vec::new();
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&me)
            .and_then(|mut f| f.read_to_end(&mut b))
            .map_err(|e| format!("{}: {e}", me.display()))?;
        b
    };
    std::fs::create_dir_all(data_dir()).map_err(|e| format!("{}: {e}", data_dir().display()))?;
    log(&format!(
        "установка {} из {}",
        env!("CARGO_PKG_VERSION"),
        me.display()
    ));
    close_others(false);
    put_exe(&bytes)?;
    let had_autostart = move_from_old();
    let fresh = win::reg_string(UNINSTALL_KEY, "DisplayVersion").is_none();
    remove_old();
    if had_autostart.is_some() {
        if let Err(e) = crate::power::undo_old_version() {
            log(&format!("схема питания после старой версии: {e}"));
        }
    }
    // программа уже на месте: без ярлыка она работает, а новая копия попробует ещё раз
    if let Err(e) = register() {
        log(&format!(
            "ярлык или запись в «Приложениях» не создались: {e}"
        ));
    }
    // первая установка включает автозапуск, переезд сохраняет прежний выбор, повторная его не трогает
    if let Some(on) = had_autostart.or(fresh.then_some(true)) {
        if let Err(e) = autostart::LOGON.set(on) {
            log(&format!("автозапуск не переключился: {e}"));
        }
    }
    Ok(had_autostart.is_some())
}

/// Новый exe на место: занятый файл Windows перезаписать не даст, а переименовать — даст.
pub fn put_exe(bytes: &[u8]) -> Result<(), String> {
    let target = exe();
    let fail = |e: std::io::Error| format!("{}: {e}", target.display());
    let new = target.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let mut f = std::fs::File::create(&new).map_err(fail)?;
    std::io::Write::write_all(&mut f, bytes)
        .and_then(|_| f.sync_all())
        .map_err(fail)?;
    drop(f);
    if !target.exists() {
        return retry(|| std::fs::rename(&new, &target)).map_err(fail);
    }
    let old = backup();
    let _ = std::fs::remove_file(&old);
    retry(|| std::fs::rename(&target, &old)).map_err(fail)?;
    if let Err(e) = retry(|| std::fs::rename(&new, &target)) {
        let _ = retry(|| std::fs::rename(&old, &target));
        return Err(fail(e));
    }
    Ok(())
}

/// Прежний exe на время обновления.
fn backup() -> PathBuf {
    install_dir().join(format!("RustyThrottle.old-{}.exe", std::process::id()))
}

/// Новая версия не запустилась — вернуть прежнюю.
pub fn roll_back() -> Result<(), String> {
    let _ = retry(|| std::fs::remove_file(exe()));
    retry(|| std::fs::rename(backup(), exe()))
        .map_err(|e| format!("прежняя версия осталась в {}: {e}", backup().display()))
}

/// Подобрать за прошлыми обновлениями. Зовётся, когда старая копия уже вышла.
pub fn sweep() {
    for e in std::fs::read_dir(install_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("rustythrottle.old-")
            || name == "rustythrottle.new"
            || name.starts_with("ready-")
        {
            let _ = retry(|| std::fs::remove_file(e.path()));
        }
    }
}

/// Ярлык в «Пуске» и запись в «Приложениях». Повторный вызов ничего не портит.
pub fn register() -> Result<(), String> {
    let menu = win::common_programs().join(MENU);
    std::fs::create_dir_all(&menu).map_err(|e| format!("{}: {e}", menu.display()))?;
    win::shortcut(
        &menu.join("RustyThrottle.lnk"),
        &exe(),
        "Лимиты мощности, температуры и частоты процессора",
    )?;
    let size = std::fs::metadata(exe()).map_or(0, |m| m.len() / 1024) as u32;
    let text = |name, v: String| win::reg_set_string(UNINSTALL_KEY, name, &v);
    text("DisplayName", NAME.into())?;
    text("DisplayVersion", env!("CARGO_PKG_VERSION").into())?;
    text("Publisher", MENU.into())?;
    text("DisplayIcon", exe().display().to_string())?;
    text("InstallLocation", install_dir().display().to_string())?;
    text(
        "UninstallString",
        format!("\"{}\" --uninstall", exe().display()),
    )?;
    text("URLInfoAbout", env!("CARGO_PKG_REPOSITORY").into())?;
    for (name, v) in [("NoModify", 1), ("NoRepair", 1), ("EstimatedSize", size)] {
        win::reg_set_dword(UNINSTALL_KEY, name, v)?;
    }
    Ok(())
}

/// После обновления номер версии в «Приложениях» меняет уже новая копия.
pub fn refresh_registration() {
    if is_dev()
        || win::reg_string(UNINSTALL_KEY, "DisplayVersion").as_deref()
            == Some(env!("CARGO_PKG_VERSION"))
    {
        return;
    }
    if let Err(e) = register() {
        log(&format!("запись в «Приложениях» не обновилась: {e}"));
    }
}

/// Удаление: всё, что создала программа. Драйвер PawnIO общий с другими программами, он остаётся.
pub fn uninstall() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_YESNO,
    };
    let ask = "Удалить RustyThrottle вместе с профилями и настройками?\n\nПроцессор вернётся к заводским лимитам.";
    if win::message(ask, MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
    }
    close_others(true);
    crate::engine::restore_all();
    for task in [autostart::LOGON, autostart::BOOT] {
        let _ = task.set(false);
    }
    remove_old();
    remove_shortcut(&win::common_programs().join(MENU));
    win::reg_delete(UNINSTALL_KEY);
    let _ = std::fs::remove_dir_all(data_dir());
    win::message("RustyThrottle удалён.", MB_ICONINFORMATION);
    use std::os::windows::process::CommandExt;
    // свой exe удалит cmd, когда мы выйдем
    let _ = system_tool("cmd.exe")
        .raw_arg(format!(
            "/d /c ping -n 4 127.0.0.1 >nul & rmdir /s /q \"{}\"",
            install_dir().display()
        ))
        .spawn();
}

// --- Старые версии ---

/// Профили всех пользователей: старые версии ставились в профиль, а UAC мог подтвердить другой человек.
fn user_homes() -> Vec<PathBuf> {
    let list = std::fs::read_dir(win::user_profiles())
        .into_iter()
        .flatten()
        .flatten();
    list.map(|e| e.path())
        .filter(|p| p.join("AppData").is_dir())
        .collect()
}

/// Путь внутри папки, куда пишет обычный пользователь. None — по дороге ссылка: она может вести
/// к чужим файлам, а мы удаляем с правами администратора.
fn inside(root: &Path, rel: &str) -> Option<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    let path = root.join(rel);
    let link = path.ancestors().take_while(|p| *p != root).any(|p| {
        p.symlink_metadata()
            .is_ok_and(|m| m.file_attributes() & REPARSE_POINT != 0)
    });
    (!link).then_some(path)
}

fn old_dirs() -> Vec<PathBuf> {
    let mut v = Vec::from_iter(inside(&win::program_data(), NAME));
    for h in user_homes() {
        v.extend(inside(&h, r"AppData\Local\Programs\RustyThrottle"));
        v.extend(inside(&h, r"AppData\Local\RustyThrottle"));
    }
    v
}

/// Забрать у старой версии настройки. Возвращает, был ли включён автозапуск
/// (None — старой версии не было).
fn move_from_old() -> Option<bool> {
    if !old_dirs().iter().any(|d| d.join(EXE).exists()) && !service_exists() {
        return None;
    }
    let startup = user_homes()
        .iter()
        .any(|h| h.join(STARTUP).join("RustyThrottle.lnk").exists());
    let auto = startup || autostart::LOGON.enabled();
    // старая версия успела изменить регистры: заводские значения узнаем после перезагрузки
    crate::hw::factory_unknown_until_reboot();
    import_config();
    log(&format!("переезд со старой версии, автозапуск: {auto}"));
    Some(auto)
}

const PROGRAMS: &str = r"AppData\Roaming\Microsoft\Windows\Start Menu\Programs";
const STARTUP: &str = r"AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup";

/// Копия прежних настроек, если перенести их не получилось.
pub fn kept_config() -> PathBuf {
    data_dir().join("config.old.json")
}

/// Настройки берём из самого свежего старого файла.
fn import_config() {
    let path = crate::config::path();
    if path.exists() {
        return;
    }
    let homes = user_homes();
    let newest = homes
        .iter()
        .filter_map(|h| inside(h, r"AppData\Roaming\RustyThrottle\config.json"))
        .filter(|f| f.exists())
        .max_by_key(|f| f.metadata().and_then(|m| m.modified()).ok());
    let Some(file) = newest else { return };
    let bytes = match retry(|| std::fs::read(&file)) {
        Ok(b) => b,
        Err(e) => return log(&format!("прежние профили не прочитались: {e}")),
    };
    let moved = crate::config::import_old(&bytes)
        .ok_or("непонятный файл".to_string())
        .and_then(|c| crate::config::save(&path, &c));
    match moved {
        Ok(()) => log("профили перенесены из прежней версии"),
        Err(e) => {
            log(&format!("профили не перенеслись: {e}"));
            if let Err(e) = win::write_atomic(&kept_config(), &bytes) {
                log(&e);
            }
        }
    }
}

/// Убрать всё, что оставили старые версии. Удаляем только свои файлы по именам: в чужие папки
/// не заходим. Себя, если запущены оттуда, уберёт уже установленная копия.
pub fn remove_old() {
    let me = std::env::current_exe().unwrap_or_default();
    remove_service();
    for dir in old_dirs() {
        let pawn = dir.join("PawnIO");
        let _ = std::fs::remove_file(pawn.join("PawnIO_setup.exe"));
        let _ = std::fs::remove_dir(&pawn);
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            let ours = name.starts_with("rustythrottle.")
                || name.starts_with("install.log")
                || name.starts_with("ready-");
            if ours && !same_path(&e.path(), &me) {
                if let Err(err) = retry(|| std::fs::remove_file(e.path())) {
                    log(&format!("не удалился {}: {err}", e.path().display()));
                }
            }
        }
        let _ = std::fs::remove_dir(&dir);
    }
    // не прочитались и копии нет — прежние настройки остаются, где лежали
    let saved = crate::config::path().exists() || kept_config().exists();
    for h in user_homes() {
        if let Some(menu) = inside(&h, &format!(r"{PROGRAMS}\{MENU}")) {
            remove_shortcut(&menu);
        }
        if let Some(startup) = inside(&h, STARTUP) {
            let _ = std::fs::remove_file(startup.join("RustyThrottle.lnk"));
        }
        let old = inside(&h, r"AppData\Roaming\RustyThrottle");
        if let Some(old) = old.filter(|_| saved) {
            for name in ["config.json", "config.json.tmp", "config.json.bak-corrupt"] {
                let _ = std::fs::remove_file(old.join(name));
            }
            let _ = std::fs::remove_dir(old);
        }
    }
    let _ = std::fs::remove_file(
        win::common_programs()
            .join(MENU)
            .join("Удалить RustyThrottle.lnk"),
    );
}

/// Оба наших ярлыка; папку «Rusty Inc» — только если в ней больше ничего нет.
fn remove_shortcut(menu: &Path) {
    for name in ["RustyThrottle.lnk", "Удалить RustyThrottle.lnk"] {
        let _ = std::fs::remove_file(menu.join(name));
    }
    let _ = std::fs::remove_dir(menu);
}

fn service_exists() -> bool {
    with_service(|_| ()).is_some()
}

/// Открыть старую службу и сделать с ней что-то; None — её нет.
fn with_service<T>(
    f: impl FnOnce(windows_sys::Win32::System::Services::SC_HANDLE) -> T,
) -> Option<T> {
    use windows_sys::Win32::System::Services::*;
    // SAFETY: хэндлы закрываем здесь же
    unsafe {
        let m = OpenSCManagerW(null_mut(), null_mut(), SC_MANAGER_CONNECT);
        if m.is_null() {
            return None;
        }
        const DELETE: u32 = 0x1_0000;
        let s = OpenServiceW(
            m,
            wide(OLD_SERVICE).as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE,
        );
        let r = (!s.is_null()).then(|| {
            let r = f(s);
            CloseServiceHandle(s);
            r
        });
        CloseServiceHandle(m);
        r
    }
}

fn remove_service() {
    use windows_sys::Win32::System::Services::*;
    let dir = win::program_files().join("RustyThrottle Service");
    let exe = dir.join("Hardware.exe");
    with_service(|s| {
        // SAFETY: хэндл службы открыт с нужными правами
        unsafe {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            // закрытый клиент — повод вернуть схему питания: даём службе это сделать
            std::thread::sleep(Duration::from_millis(1500));
            ControlService(s, SERVICE_CONTROL_STOP, &mut st);
            let until = Instant::now() + Duration::from_secs(8);
            while QueryServiceStatus(s, &mut st) != 0
                && st.dwCurrentState != SERVICE_STOPPED
                && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            let deleted = DeleteService(s) != 0;
            log(&format!(
                "старая служба: остановлена {}, удалена {deleted}",
                st.dwCurrentState == SERVICE_STOPPED
            ));
        }
    });
    if !dir.exists() {
        return;
    }
    // зависла в драйвере и не остановилась — завершаем процесс
    for p in processes()
        .into_iter()
        .filter(|p| p.name.eq_ignore_ascii_case("Hardware.exe"))
    {
        if process_path(p.pid).is_some_and(|x| same_path(&x, &exe)) {
            if let Some(h) = open_process(p.pid, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE) {
                // SAFETY: хэндл с нужными правами
                unsafe {
                    TerminateProcess(h.0, 1);
                    WaitForSingleObject(h.0, 5000);
                }
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("PawnIO_setup.exe"));
    if exe.exists() {
        if let Err(e) = retry(|| std::fs::remove_file(&exe)) {
            log(&format!("не удалился {}: {e}", exe.display()));
        }
    }
    let _ = std::fs::remove_dir(&dir);
}

// --- Автозапуск ---

/// Задачи планировщика: запускают нас с правами администратора и без вопроса UAC.
pub mod autostart {
    use super::*;

    pub struct Task {
        name: &'static str,
        xml: fn(&str, &str) -> String,
    }

    /// При входе пользователя, в трей.
    pub const LOGON: Task = Task {
        name: NAME,
        xml: at_logon,
    };
    /// Сразу после загрузки, до входа, от имени системы.
    pub const BOOT: Task = Task {
        name: "RustyThrottle Boot",
        xml: at_boot,
    };

    impl Task {
        /// Есть ли задача и не выключена ли она.
        pub fn enabled(&self) -> bool {
            let out = system_tool("schtasks.exe")
                .args(["/query", "/tn", self.name, "/xml"])
                .output();
            out.is_ok_and(|o| o.status.success() && !is_disabled(&o.stdout))
        }

        pub fn set(&self, on: bool) -> Result<(), String> {
            if !on {
                if !self.exists() {
                    return Ok(());
                }
                return run(&["/delete", "/tn", self.name, "/f"]);
            }
            let user = win::session_user().ok_or("Windows не назвала пользователя")?;
            let file = install_dir().join("autostart.xml");
            let xml = (self.xml)(&escape(&user), &escape(&exe().display().to_string()));
            let bytes: Vec<u8> = [0xFF, 0xFE]
                .into_iter()
                .chain(xml.encode_utf16().flat_map(u16::to_le_bytes))
                .collect();
            win::write_atomic(&file, &bytes)?;
            let path = file.display().to_string();
            let r = run(&["/create", "/tn", self.name, "/xml", &path, "/f"]);
            let _ = std::fs::remove_file(&file);
            r
        }

        fn exists(&self) -> bool {
            system_tool("schtasks.exe")
                .args(["/query", "/tn", self.name])
                .output()
                .is_ok_and(|o| o.status.success())
        }
    }

    fn run(args: &[&str]) -> Result<(), String> {
        let o = system_tool("schtasks.exe")
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if o.status.success() {
            Ok(())
        } else {
            Err(format!(
                "Планировщик заданий ответил кодом {}",
                o.status.code().unwrap_or(-1)
            ))
        }
    }

    /// Ответ планировщика в кодировке консоли, но нужный тег латиницей.
    pub(super) fn is_disabled(xml: &[u8]) -> bool {
        let text: String = xml
            .iter()
            .filter(|b| b.is_ascii_graphic())
            .map(|&b| b as char)
            .collect();
        let settings = text.split("<Settings>").nth(1).unwrap_or("");
        settings.contains("<Enabled>false</Enabled>")
    }

    pub(super) fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub(super) fn at_logon(user: &str, exe: &str) -> String {
        xml(
            "RustyThrottle at logon",
            &format!("<LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>"),
            &format!("<UserId>{user}</UserId><LogonType>InteractiveToken</LogonType>"),
            exe,
            "--minimized",
        )
    }

    /// При «быстром запуске» Windows не загружается, а просыпается, и BootTrigger молчит. Зато ядро
    /// каждый раз пишет в журнал событие 27.
    pub(super) fn at_boot(_user: &str, exe: &str) -> String {
        let query = escape(
            r#"<QueryList><Query Id="0" Path="System"><Select Path="System">*[System[Provider[@Name='Microsoft-Windows-Kernel-Boot'] and EventID=27]]</Select></Query></QueryList>"#,
        );
        xml(
            "RustyThrottle before logon",
            &format!(
                "<BootTrigger><Enabled>true</Enabled></BootTrigger>\
                 <EventTrigger><Enabled>true</Enabled><Subscription>{query}</Subscription></EventTrigger>"
            ),
            "<UserId>S-1-5-18</UserId>",
            exe,
            "--boot",
        )
    }

    fn xml(about: &str, triggers: &str, who: &str, exe: &str, args: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Author>Rusty Inc</Author><Description>{about}</Description></RegistrationInfo>
  <Triggers>{triggers}</Triggers>
  <Principals><Principal id="Author">{who}<RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>false</AllowHardTerminate>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>{args}</Arguments></Exec></Actions>
</Task>"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_itself_among_processes() {
        let me = std::process::id();
        assert!(processes().iter().any(|p| p.pid == me));
        assert!(same_path(
            &process_path(me).unwrap(),
            &std::env::current_exe().unwrap()
        ));
        assert!(!wait_exit(me, Duration::from_millis(1)));
    }

    #[test]
    fn foreign_process_is_not_ours() {
        assert!(!is_ours(Path::new(r"C:\Games\RustyThrottle.exe")));
        assert!(is_ours(
            &win::program_files().join(r"rustythrottle\RustyThrottle.exe")
        ));
        assert!(is_ours(
            &win::program_data().join(r"RustyThrottle\RustyThrottle.exe")
        ));
    }

    #[test]
    fn links_are_not_followed() {
        let root = std::env::temp_dir().join(format!("rt-links-{}", std::process::id()));
        std::fs::create_dir_all(root.join("real")).unwrap();
        let link = root.join("link");
        let made = system_tool("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .args([&link, &root.join("real")])
            .output()
            .unwrap();
        assert!(made.status.success());
        assert!(inside(&root, r"real\file").is_some());
        assert!(inside(&root, r"link\file").is_none());
        assert!(
            inside(&link, "file").is_some(),
            "сама папка профиля может быть ссылкой"
        );
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn task_xml() {
        let exe = r"C:\Program Files\RustyThrottle\RustyThrottle.exe";
        let x = autostart::at_logon(&autostart::escape("PC\\Tom & Co"), exe);
        assert!(x.contains("<UserId>PC\\Tom &amp; Co</UserId>") && x.contains("HighestAvailable"));
        assert!(!autostart::is_disabled(x.as_bytes()));
        // выключенный триггер — не то же, что выключенная задача
        let trigger_off = x.replacen("<Enabled>true</Enabled>", "<Enabled>false</Enabled>", 1);
        assert!(!autostart::is_disabled(trigger_off.as_bytes()));
        let off = x.replace(
            "<Priority>4</Priority>\n    <Enabled>true",
            "<Priority>4</Priority>\n    <Enabled>false",
        );
        assert!(autostart::is_disabled(off.as_bytes()));
        let utf16: Vec<u8> = off.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(autostart::is_disabled(&utf16));
        // до входа — от имени системы и без имени пользователя
        let boot = autostart::at_boot("PC\\Tom", exe);
        assert!(boot.contains("S-1-5-18") && !boot.contains("Tom") && boot.contains("--boot"));
        assert!(boot.contains("EventID=27]]&lt;/Select&gt;"));
    }
}
