//! Установка в профиль текущего пользователя. Служба не читает этот каталог.
use std::path::{Path, PathBuf};
use windows::Win32::System::SystemInformation::GetLocalTime;

pub fn install_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"))
        .join("Programs")
        .join("RustyThrottle")
}
pub fn installed_exe() -> PathBuf {
    install_dir().join("RustyThrottle.exe")
}
fn programs() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").expect("APPDATA"))
        .join(r"Microsoft\Windows\Start Menu\Programs")
}
fn start_menu_dir() -> PathBuf {
    programs().join("Rusty Inc")
}
fn startup() -> PathBuf {
    programs().join("Startup").join("RustyThrottle.lnk")
}
pub fn is_enabled() -> bool {
    startup().is_file()
}
pub fn enable() -> Result<(), String> {
    std::fs::create_dir_all(startup().parent().unwrap()).map_err(|e| e.to_string())?;
    create_lnk(
        &startup(),
        &installed_exe().display().to_string(),
        "--minimized",
        &install_dir().display().to_string(),
    )
}
fn remove(p: PathBuf) -> Result<(), String> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
pub fn disable() -> Result<(), String> {
    remove(startup())
}

pub fn uninstall() -> Result<(), String> {
    disable()?;
    for name in ["RustyThrottle.lnk", "Удалить RustyThrottle.lnk"] {
        remove(start_menu_dir().join(name))?;
    }
    let exe = installed_exe();
    if exe.exists() {
        let retired = exe.with_extension("exe.old");
        std::fs::rename(&exe, &retired).map_err(|e| e.to_string())?;
        let _ = remove(retired);
    }
    Ok(())
}

pub fn install() -> Result<(), String> {
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = installed_exe();
    std::fs::create_dir_all(install_dir()).map_err(|e| e.to_string())?;
    if source != target {
        let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::copy(source, &tmp).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("Закройте предыдущую версию: {e}"))?;
    }
    create_shortcuts()
}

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

fn create_shortcuts() -> Result<(), String> {
    let dir = start_menu_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("не создать папку меню Пуск: {e}"))?;
    let exe = installed_exe().display().to_string();
    let work = install_dir().display().to_string();
    create_lnk(&dir.join("RustyThrottle.lnk"), &exe, "", &work)?;
    create_lnk(
        &dir.join("Удалить RustyThrottle.lnk"),
        &exe,
        "--uninstall",
        &work,
    )
}

fn create_lnk(path: &Path, exe: &str, args: &str, work: &str) -> Result<(), String> {
    use windows::core::Interface;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    struct ComInit(bool);
    impl ComInit {
        fn init() -> Self {
            Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
        }
    }
    impl Drop for ComInit {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _com = ComInit::init();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("IShellLink: {e}"))?;
        let hs = |s: &str| windows::core::HSTRING::from(s);
        link.SetPath(&hs(exe))
            .map_err(|e| format!("SetPath: {e}"))?;
        if !args.is_empty() {
            link.SetArguments(&hs(args))
                .map_err(|e| format!("SetArguments: {e}"))?;
        }
        link.SetWorkingDirectory(&hs(work))
            .map_err(|e| format!("SetWorkingDirectory: {e}"))?;
        link.SetIconLocation(&hs(exe), 0)
            .map_err(|e| format!("SetIconLocation: {e}"))?;
        let pf: IPersistFile = link.cast().map_err(|e| format!("IPersistFile: {e}"))?;
        pf.Save(&hs(&path.display().to_string()), false)
            .map_err(|e| format!("Save: {e}"))
    }
}
