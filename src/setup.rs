//! Установка и переезд со старых версий. Программа ставит сама себя: exe, настройки и журнал службы
//! лежат в `Program Files\RustyThrottle`, куда пишет только администратор, — ведь служба работает
//! от имени системы. Своё окно хранит в профиле пользователя (`user_dir`).
//!
//! До 0.3.0 от программы оставались копии в профиле и в ProgramData, служба, задача планировщика
//! и ярлыки в двух местах. Всё это убирает `remove_old`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Services::SERVICE_QUERY_STATUS;
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

use crate::service;
use crate::win::{self, log, retry, same_path, system_tool, Owned};

const EXE: &str = "RustyThrottle.exe";
const NAME: &str = "RustyThrottle";
const MENU: &str = "Rusty Inc";
/// Ярлыки в `MENU`: программа и её удаление.
const SHORTCUTS: [&str; 2] = ["RustyThrottle.lnk", "Удалить RustyThrottle.lnk"];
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

/// Папка окна: его журнал, счёт пыли, измерения. В Program Files обычному пользователю писать нельзя.
pub fn user_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("rusty-throttle-tests");
    }
    if is_dev() {
        return data_dir();
    }
    win::local_app_data().join(NAME)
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

/// Сеанс Windows, в котором работает процесс. У служб он нулевой.
pub fn session(pid: u32) -> u32 {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut s = u32::MAX;
    // SAFETY: выходной параметр
    unsafe { ProcessIdToSessionId(pid, &mut s) };
    s
}

pub fn same_session(pid: u32) -> bool {
    session(pid) == session(std::process::id())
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
    match open_process(pid, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE) {
        // SAFETY: хэндл с нужными правами
        Some(h) => unsafe {
            TerminateProcess(h.0, 1);
            WaitForSingleObject(h.0, 5000);
        },
        // службу Windows отдаёт только тому, кто умеет брать права отладчика, а taskkill умеет
        None => {
            let _ = system_tool("taskkill.exe").args(["/f", "/pid", &pid.to_string()]).output();
            wait_exit(pid, Duration::from_secs(5));
        }
    }
}

fn is_ours(p: &Path) -> bool {
    let Some(dir) = p.parent() else { return false };
    same_path(dir, &install_dir()) || old_dirs().iter().any(|d| same_path(d, dir))
}

/// Завершить себя немедленно. Обычный выход ждал бы поток, застрявший в драйвере, — именно так
/// старые версии оставались висеть в диспетчере задач.
pub fn end_process() -> ! {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: свой процесс, все данные уже на диске
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    std::process::abort()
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
/// `parent` ждёт, чем кончится установка, его не трогаем.
fn close_others(restore: bool, parent: Option<u32>) {
    let mut pids = other_copies();
    pids.retain(|p| Some(*p) != parent);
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

/// Поставить себя в Program Files и завести службу. true — переехали со старой версии.
pub fn install(parent: Option<u32>) -> Result<bool, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    // пока читаем, писать в файл нельзя никому: на место программы не встанет чужая половина
    let read = || {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        let mut b = Vec::new();
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&me)
            .and_then(|mut f| f.read_to_end(&mut b))
            .map_err(|e| format!("{}: {e}", me.display()))?;
        Ok::<_, String>(b)
    };
    // запущены уже с места: не хватает только службы
    let bytes = (!is_installed_copy()).then(read).transpose()?;
    std::fs::create_dir_all(data_dir()).map_err(|e| format!("{}: {e}", data_dir().display()))?;
    log(&format!(
        "установка {} из {}",
        env!("CARGO_PKG_VERSION"),
        me.display()
    ));
    service::stop();
    close_others(false, parent);
    if let Some(b) = bytes {
        put_exe(&b)?;
    }
    let had_autostart = move_from_old();
    let fresh = win::reg_string(UNINSTALL_KEY, "DisplayVersion").is_none();
    remove_old();
    if had_autostart.is_some() {
        if let Err(e) = crate::power::undo_old_version() {
            log(&format!("схема питания после старой версии: {e}"));
        }
    }
    // программа уже на месте: без ярлыка она работает, а служба попробует ещё раз
    if let Err(e) = register() {
        log(&format!(
            "ярлык или запись в «Приложениях» не создались: {e}"
        ));
    }
    // первая установка включает автозапуск, переезд сохраняет прежний выбор, повторная его не трогает
    if let Some(on) = had_autostart.or(fresh.then_some(true)) {
        if let Err(e) = autostart::set(on) {
            log(&format!("автозапуск не переключился: {e}"));
        }
    }
    // не вышло — служба попробует сама и скажет окну, в чём дело
    if let Err(e) = crate::driver::ensure_installed() {
        log(&e);
    }
    enable_service(Duration::from_secs(20))?;
    Ok(had_autostart.is_some())
}

/// Завести службу и передать ей то, что в версиях 0.3–0.4 делали задачи планировщика.
/// Не ответит за `wait` — всё останется как было.
pub fn enable_service(wait: Duration) -> Result<(), String> {
    let on = |t| tasks::enabled(t) == Some(true);
    let (logon, boot) = (on(tasks::LOGON), on(tasks::BOOT));
    service::stop();
    if boot {
        let path = crate::config::path();
        if let crate::config::Loaded::Ok(mut c) = crate::config::load(&path) {
            c.before_login = true;
            crate::config::save(&path, &c)?;
        }
    }
    close_data();
    if let Err(e) = service::install().and_then(|_| service::start(wait)) {
        // прежняя версия вернётся на место, и Windows запускала бы как службу уже её
        service::remove();
        return Err(e);
    }
    // только теперь: сорвись запуск, прежняя версия осталась бы без автозапуска
    if logon {
        autostart::set(true)?;
    }
    for t in [tasks::LOGON, tasks::BOOT] {
        tasks::delete(t);
    }
    Ok(())
}

/// Настройки службы — только ей и администратору. Кто может файл читать, может и держать его
/// открытым, а служба тогда не запишет настройки и не прочитает заводские значения.
fn close_data() {
    let out = system_tool("icacls.exe")
        .arg(data_dir())
        .args(["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"])
        .output();
    if !out.is_ok_and(|o| o.status.success()) {
        log("права на папку настроек не поменялись");
    }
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
    let old = backup(std::process::id());
    let _ = std::fs::remove_file(&old);
    retry(|| std::fs::rename(&target, &old)).map_err(fail)?;
    if let Err(e) = retry(|| std::fs::rename(&new, &target)) {
        let _ = retry(|| std::fs::rename(&old, &target));
        return Err(fail(e));
    }
    Ok(())
}

/// Прежний exe на время обновления, которое делал процесс `by`.
fn backup(by: u32) -> PathBuf {
    install_dir().join(format!("RustyThrottle.old-{by}.exe"))
}

/// Новая версия не заработала — вернуть прежнюю.
pub fn roll_back(by: u32) -> Result<(), String> {
    // новая может ещё работать: удалить её Windows не даст, а переименовать — даст
    let bad = backup(0);
    let _ = std::fs::remove_file(&bad);
    let _ = retry(|| std::fs::rename(exe(), &bad));
    let _ = std::fs::remove_file(&bad);
    retry(|| std::fs::rename(backup(by), exe()))
        .map_err(|e| format!("прежняя версия осталась в {}: {e}", backup(by).display()))
}

/// Подобрать за прошлыми обновлениями. Зовёт служба, когда старая копия уже вышла.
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

/// Ярлыки в «Пуске» и запись в «Приложениях». Повторный вызов ничего не портит.
pub fn register() -> Result<(), String> {
    let menu = win::common_programs().join(MENU);
    std::fs::create_dir_all(&menu).map_err(|e| format!("{}: {e}", menu.display()))?;
    win::shortcut(
        &menu.join(SHORTCUTS[0]),
        &exe(),
        "",
        "Лимиты мощности, температуры и частоты процессора",
    )?;
    win::shortcut(&menu.join(SHORTCUTS[1]), &exe(), "--uninstall", "Удалить RustyThrottle")?;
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
    service::remove();
    close_others(true, None);
    crate::engine::restore_all();
    let _ = autostart::set(false);
    for t in [tasks::LOGON, tasks::BOOT] {
        tasks::delete(t);
    }
    remove_old();
    // измерения человек записывал для себя, они остаются
    for dir in user_homes().iter().filter_map(|h| inside(h, r"AppData\Local\RustyThrottle")) {
        for name in ["log.txt", "log.old.txt", "dust.json", "report.txt"] {
            let _ = std::fs::remove_file(dir.join(name));
        }
        let _ = std::fs::remove_dir(dir);
    }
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
    let auto = startup || tasks::enabled(tasks::LOGON) == Some(true);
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
}

/// Оба наших ярлыка; папку «Rusty Inc» — только если в ней больше ничего нет.
fn remove_shortcut(menu: &Path) {
    for name in SHORTCUTS {
        let _ = std::fs::remove_file(menu.join(name));
    }
    let _ = std::fs::remove_dir(menu);
}

fn service_exists() -> bool {
    service::with_service(OLD_SERVICE, SERVICE_QUERY_STATUS, |_| ()).is_some()
}

fn remove_service() {
    use windows_sys::Win32::System::Services::*;
    let dir = win::program_files().join("RustyThrottle Service");
    let exe = dir.join("Hardware.exe");
    const DELETE: u32 = 0x1_0000;
    let rights = SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE;
    service::with_service(OLD_SERVICE, rights, |s| {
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

/// Окно в трей при входе в Windows, для всех пользователей. Записывает служба.
pub mod autostart {
    use super::*;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    pub fn enabled() -> bool {
        win::reg_string(RUN, NAME).is_some()
    }

    pub fn set(on: bool) -> Result<(), String> {
        if on {
            win::reg_set_string(RUN, NAME, &format!("\"{}\" --minimized", exe().display()))
        } else {
            win::reg_delete_value(RUN, NAME)
        }
    }
}

/// Задачи планировщика, которыми до 0.5.0 запускалась программа.
mod tasks {
    use super::*;

    /// При входе пользователя.
    pub const LOGON: &str = NAME;
    /// До входа, от имени системы.
    pub const BOOT: &str = "RustyThrottle Boot";

    /// None — задачи нет.
    pub fn enabled(name: &str) -> Option<bool> {
        let out = system_tool("schtasks.exe")
            .args(["/query", "/tn", name, "/xml"])
            .output()
            .ok()?;
        out.status.success().then(|| !is_disabled(&out.stdout))
    }

    pub fn delete(name: &str) {
        if enabled(name).is_some() {
            let _ = system_tool("schtasks.exe")
                .args(["/delete", "/tn", name, "/f"])
                .output();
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
    fn both_shortcuts_go_with_the_program() {
        let menu = std::env::temp_dir().join(format!("rt-menu-{}", std::process::id()));
        std::fs::create_dir_all(&menu).unwrap();
        for name in SHORTCUTS.into_iter().chain(["Чужая.lnk"]) {
            std::fs::write(menu.join(name), "").unwrap();
        }
        remove_shortcut(&menu);
        let left: Vec<_> = std::fs::read_dir(&menu).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["Чужая.lnk"]);
        std::fs::remove_dir_all(menu).unwrap();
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
    fn switched_off_task_is_recognized() {
        let xml = |trigger, task| {
            format!(
                "<Triggers><LogonTrigger><Enabled>{trigger}</Enabled></LogonTrigger></Triggers>\r\n\
                 <Settings><Priority>4</Priority>\r\n<Enabled>{task}</Enabled></Settings>"
            )
        };
        assert!(!tasks::is_disabled(xml(true, true).as_bytes()));
        // выключенный триггер — не то же, что выключенная задача
        assert!(!tasks::is_disabled(xml(false, true).as_bytes()));
        assert!(tasks::is_disabled(xml(true, false).as_bytes()));
        let utf16: Vec<u8> = xml(true, false).encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(tasks::is_disabled(&utf16));
    }
}
