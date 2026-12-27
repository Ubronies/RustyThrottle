//! Мелочи Win32, общие для всей программы.

use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_SETFOREGROUND};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Хэндл, который закроется сам.
pub struct Owned(pub HANDLE);
// SAFETY: хэндл принадлежит процессу, а не потоку: пользоваться им и закрыть его может любой
unsafe impl Send for Owned {}
// SAFETY: то же
unsafe impl Sync for Owned {}
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: хэндл наш и закрывается один раз
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Создать что-то с заданными правами доступа (`acl` — строка SDDL).
pub fn with_rights<T>(
    acl: &str,
    make: impl FnOnce(*const windows_sys::Win32::Security::SECURITY_ATTRIBUTES) -> T,
) -> Result<T, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    let mut sd = null_mut();
    // SAFETY: описание прав живёт, пока работает make, потом его освобождает LocalFree
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(acl).as_ptr(), 1, &mut sd, null_mut())
            == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let made = make(&SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        });
        LocalFree(sd);
        Ok(made)
    }
}

/// Мьютекс, общий с программами администратора: созданный службой без этого они бы не открыли.
pub fn admin_mutex(name: &str) -> HANDLE {
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name = wide(name);
    // SAFETY: имя с NUL, права живут до конца вызова
    let make = |sa| unsafe { CreateMutexW(sa, 0, name.as_ptr()) };
    with_rights("D:(A;;GA;;;SY)(A;;GA;;;BA)", make).unwrap_or(null_mut())
}

pub fn message(text: &str, flags: u32) -> i32 {
    let (t, c) = (wide(&crate::lang::t(text)), wide("RustyThrottle"));
    // SAFETY: строки с NUL, окна-владельца нет
    unsafe { MessageBoxW(null_mut(), t.as_ptr(), c.as_ptr(), flags | MB_SETFOREGROUND) }
}

/// Системная папка из оболочки: переменные окружения пользователь может подменить.
fn known_folder(id: GUID) -> PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p = null_mut();
    // SAFETY: строку выделяет оболочка, освобождаем её CoTaskMemFree
    unsafe {
        let r = SHGetKnownFolderPath(&id, 0, null_mut(), &mut p);
        let path = if r == 0 && !p.is_null() {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        } else {
            String::new()
        };
        CoTaskMemFree(p.cast());
        assert!(!path.is_empty(), "Windows не назвала системную папку");
        PathBuf::from(path)
    }
}

macro_rules! folder {
    ($name:ident, $id:ident) => {
        pub fn $name() -> PathBuf {
            known_folder(windows_sys::Win32::UI::Shell::$id)
        }
    };
}
folder!(program_files, FOLDERID_ProgramFiles);
folder!(program_data, FOLDERID_ProgramData);
folder!(common_programs, FOLDERID_CommonPrograms);
folder!(user_profiles, FOLDERID_UserProfiles);
folder!(system32, FOLDERID_System);
folder!(local_app_data, FOLDERID_LocalAppData);

pub fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Системная утилита по полному пути и без окна консоли.
pub fn system_tool(name: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut c = std::process::Command::new(system32().join(name));
    c.creation_flags(0x0800_0000).current_dir(system32());
    c
}

/// Номер загрузки Windows: по нему видно, что регистры с прошлого запуска не сбрасывались.
/// Берём у ядра: запись в реестре меняется не сразу, и до входа в Windows там ещё прошлый номер.
pub fn boot_id() -> Option<u32> {
    // SAFETY: страница KUSER_SHARED_DATA открыта на чтение любому процессу, BootId лежит по 0x2C4
    let id = unsafe { std::ptr::read_volatile(0x7FFE_02C4 as *const u32) };
    Some(id).filter(|&i| i > 0).or_else(old_boot_id)
}

/// Тот же номер из реестра: им пользовались версии до 0.4.0.
pub fn old_boot_id() -> Option<u32> {
    reg_dword(
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters",
        "BootId",
    )
}

pub fn reg_dword(key: &str, value: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD,
    };
    let (mut v, mut n) = (0u32, 4u32);
    // SAFETY: буфер на 4 байта под DWORD
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(value).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut n,
        )
    };
    (r == 0).then_some(v)
}

pub fn reg_string(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let mut buf = [0u16; 512];
    let mut n = size_of_val(&buf) as u32;
    // SAFETY: буфер и его размер в байтах, строка всегда приходит с NUL
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(value).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut n,
        )
    };
    (r == 0).then(|| String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
}

pub fn reg_set_string(key: &str, name: &str, value: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::REG_SZ;
    let v = wide(value);
    let bytes: Vec<u8> = v.iter().flat_map(|c| c.to_le_bytes()).collect();
    reg_set(key, name, REG_SZ, &bytes)
}

pub fn reg_set_dword(key: &str, name: &str, value: u32) -> Result<(), String> {
    reg_set(
        key,
        name,
        windows_sys::Win32::System::Registry::REG_DWORD,
        &value.to_le_bytes(),
    )
}

fn reg_set(key: &str, name: &str, kind: u32, bytes: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_LOCAL_MACHINE};
    // SAFETY: строки с NUL и буфер живут до конца вызова
    let r = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            kind,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
        )
    };
    (r == 0)
        .then_some(())
        .ok_or_else(|| format!("реестр: {}", std::io::Error::from_raw_os_error(r as i32)))
}

/// Убрать одно значение; его могло и не быть.
pub fn reg_delete_value(key: &str, name: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_LOCAL_MACHINE};
    // SAFETY: строки с NUL
    match unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), wide(name).as_ptr()) } {
        0 | ERROR_FILE_NOT_FOUND => Ok(()),
        r => Err(format!("реестр: {}", std::io::Error::from_raw_os_error(r as i32))),
    }
}

pub fn reg_delete(key: &str) {
    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_LOCAL_MACHINE};
    // SAFETY: строка с NUL
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(key).as_ptr()) };
}

/// Чей это сеанс, «ПК\\Имя». Не обязательно тот, чьим паролем подтвердили UAC.
pub fn session_user() -> Option<String> {
    use windows_sys::Win32::System::RemoteDesktop::*;
    let ask = |what| {
        let (mut p, mut n) = (null_mut(), 0);
        // SAFETY: строку выделяет Windows, освобождаем её WTSFreeMemory
        unsafe {
            if WTSQuerySessionInformationW(null_mut(), WTS_CURRENT_SESSION, what, &mut p, &mut n)
                == 0
            {
                return None;
            }
            let len = (0..n as usize / 2).take_while(|&i| *p.add(i) != 0).count();
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            WTSFreeMemory(p.cast());
            Some(s).filter(|s| !s.is_empty())
        }
    };
    Some(format!("{}\\{}", ask(WTSDomainName)?, ask(WTSUserName)?))
}

/// За нашим сеансом сейчас кто-то сидит, а не переключился на другого пользователя.
pub fn session_is_active() -> bool {
    use windows_sys::Win32::System::RemoteDesktop::*;
    let (mut p, mut n) = (null_mut(), 0);
    // SAFETY: ответ — одно число, память освобождаем WTSFreeMemory
    unsafe {
        if WTSQuerySessionInformationW(null_mut(), WTS_CURRENT_SESSION, WTSConnectState, &mut p, &mut n)
            == 0
        {
            return true;
        }
        let state = *p.cast::<i32>();
        WTSFreeMemory(p.cast());
        state == WTSActive
    }
}

/// Ярлык через оболочку: скрытый PowerShell раздражает Защитник.
pub fn shortcut(lnk: &Path, exe: &Path, args: &str, about: &str) -> Result<(), String> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    let make = || -> windows::core::Result<()> {
        let path = HSTRING::from(exe.as_os_str());
        let dir = HSTRING::from(exe.parent().unwrap_or(Path::new("")).as_os_str());
        // SAFETY: COM этого потока запущен ниже, строки живут до конца вызовов
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&path)?;
            link.SetArguments(&HSTRING::from(args))?;
            link.SetWorkingDirectory(&dir)?;
            link.SetIconLocation(&path, 0)?;
            link.SetDescription(&HSTRING::from(about))?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(lnk.as_os_str()), true)
        }
    };
    // SAFETY: CoUninitialize — только если COM запустили мы
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let r = make().map_err(|e| format!("{}: {e}", lnk.display()));
        if com {
            CoUninitialize();
        }
        r
    }
}

/// Открыть ссылку или папку от имени обычного пользователя: проводник передаст её своей работающей копии.
pub fn open(what: &str) {
    let _ = std::process::Command::new(system32().with_file_name("explorer.exe"))
        .arg(what)
        .spawn();
}

/// Номер сборки Windows: 19045 — «десятка», от 22000 — одиннадцатая.
pub fn windows_build() -> u32 {
    let build = reg_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "CurrentBuildNumber",
    );
    build.and_then(|b| b.parse().ok()).unwrap_or(0)
}

/// Положить текст в буфер обмена.
pub fn copy_text(text: &str) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange::*;
    use windows_sys::Win32::System::Memory::*;
    const CF_UNICODETEXT: u32 = 13;
    let w = wide(text);
    let fail = || std::io::Error::last_os_error();
    // буфер могла на миг занять другая программа
    // SAFETY: память после удачного SetClipboardData принадлежит Windows, до него — нам
    retry(|| unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return Err(fail());
        }
        EmptyClipboard();
        let m = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        let p = if m.is_null() { m } else { GlobalLock(m) };
        let done = !p.is_null() && {
            std::ptr::copy_nonoverlapping(w.as_ptr(), p.cast(), w.len());
            GlobalUnlock(m);
            !SetClipboardData(CF_UNICODETEXT, m).is_null()
        };
        let r = if done { Ok(()) } else { Err(fail()) };
        CloseClipboard();
        r
    })
    .map_err(|e| e.to_string())
}

/// Светлая ли панель задач: на ней белые цифры не видны.
pub fn light_taskbar() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let (mut v, mut n) = (0u32, 4u32);
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    // SAFETY: буфер на 4 байта под DWORD
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut n,
        )
    };
    r == 0 && v == 1
}

/// Не ходить по ссылкам на папки, которые создал обычный пользователь: мы пишем и удаляем
/// с правами администратора, и такая ссылка увела бы нас в чужое место.
pub fn ignore_foreign_links() {
    use windows_sys::Win32::System::Threading::{
        ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
    };
    let enforce = 1u32;
    // SAFETY: буфер на 4 байта. Старая Windows этой защиты не знает и просто вернёт ошибку
    unsafe {
        SetProcessMitigationPolicy(
            ProcessRedirectionTrustPolicy,
            (&enforce as *const u32).cast(),
            4,
        )
    };
}

pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: выходная структура нужного размера, токен закрывает Owned
    unsafe {
        let mut t = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) == 0 {
            return false;
        }
        let t = Owned(t);
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut n = 0;
        GetTokenInformation(
            t.0,
            TokenElevation,
            (&mut e as *mut TOKEN_ELEVATION).cast(),
            4,
            &mut n,
        ) != 0
            && e.TokenIsElevated != 0
    }
}

/// Записать файл так, чтобы синий экран не оставил половину: соседний файл, сброс на диск, подмена.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp).map_err(fail)?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(fail)?;
    drop(f);
    retry(|| rename_now(&tmp, path)).map_err(fail)
}

/// Переименовать и дождаться, пока это окажется на диске: обычное переименование Windows
/// откладывает, и синий экран вернул бы прежний файл.
fn rename_now(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let (from, to) = (
        wide(&from.display().to_string()),
        wide(&to.display().to_string()),
    );
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: строки с NUL живут до конца вызова
    match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } {
        0 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Антивирус держит только что созданный файл доли секунды: повторяем «доступ запрещён» и «файл занят».
pub fn retry<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match f() {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) && tries < 25 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            r => return r,
        }
    }
}

/// «ГГГГ-ММ-ДД ЧЧ:ММ:СС» по местному времени.
pub fn now_text() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: выходная структура
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Журнал работы, до 256 КБ и ещё столько же прошлого. У службы он рядом с программой, у окна —
/// в профиле пользователя.
pub fn log(text: &str) {
    use std::io::Write;
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    static ADMIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let dir = if *ADMIN.get_or_init(is_elevated) && !cfg!(test) {
        crate::setup::data_dir()
    } else {
        crate::setup::user_dir()
    };
    let path = dir.join("log.txt");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::rename(&path, path.with_extension("old.txt"));
    }
    // папку создают установка и окно: до них (первый запуск из «Загрузок») журнала ещё нет
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
    {
        let _ = writeln!(f, "{} {text}", now_text());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces() {
        let d = std::env::temp_dir().join(format!("rt-atomic-{}", std::process::id()));
        let p = d.join("config.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn shortcut_is_saved() {
        let lnk = std::env::temp_dir().join(format!("rt-{}.lnk", std::process::id()));
        shortcut(&lnk, &std::env::current_exe().unwrap(), "--uninstall", "проверка").unwrap();
        let arg: Vec<u8> = "--uninstall".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(std::fs::read(&lnk).unwrap().windows(arg.len()).any(|w| w == arg));
        std::fs::remove_file(lnk).unwrap();
    }

    #[test]
    fn folders_and_paths() {
        assert!(program_files().join("Common Files").exists());
        assert!(system32().join("schtasks.exe").exists());
        assert!(same_path(
            Path::new(r"C:\Program Files\A.exe"),
            Path::new(r"c:\PROGRAM files\a.EXE")
        ));
        assert!(boot_id().is_some());
        assert!(system32().with_file_name("explorer.exe").exists());
        assert!(session_user().is_some_and(|u| u.contains('\\')));
    }
}
