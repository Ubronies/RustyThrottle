//! Запуск: права администратора, установка, одна копия на компьютер.

use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDRETRY, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_RETRYCANCEL,
};

use crate::shell::{wake_running, Running};
use crate::win::{self, log, wide, Owned};
use crate::{setup, updater};

#[derive(Default, Debug, PartialEq, Clone)]
pub struct Args {
    pub minimized: bool,
    /// Нас запустила прежняя версия после обновления; её номер процесса, если назвала.
    pub after_update: bool,
    pub old_pid: Option<u32>,
    /// Нас запустил установщик, закончив переезд со старой версии: убрать за ней последнее.
    pub moved: bool,
    /// Прежняя копия не отвечает: завершить её.
    pub replace: bool,
    /// Права администратора уже спрашивали.
    pub elevated: bool,
    pub uninstall: bool,
    pub selftest: bool,
    /// Планировщик запустил нас до входа в Windows.
    pub boot: bool,
    pub dev: bool,
}

impl Args {
    fn parse(list: impl Iterator<Item = String>) -> Self {
        let mut a = Self::default();
        for s in list {
            match s.as_str() {
                "--minimized" => a.minimized = true,
                "--after-update" => a.after_update = true,
                "--moved" => a.moved = true,
                "--replace" => a.replace = true,
                "--elevated" => a.elevated = true,
                "--uninstall" => a.uninstall = true,
                "--selftest" => a.selftest = true,
                "--boot" => a.boot = true,
                "--dev" => a.dev = true,
                n => a.old_pid = n.parse().ok().or(a.old_pid),
            }
        }
        a
    }

    fn line(&self) -> String {
        let mut v: Vec<String> = Vec::new();
        for (on, name) in [
            (self.minimized, "--minimized"),
            (self.after_update, "--after-update"),
            (self.moved, "--moved"),
            (self.replace, "--replace"),
            (self.elevated, "--elevated"),
            (self.uninstall, "--uninstall"),
            (self.selftest, "--selftest"),
            (self.boot, "--boot"),
            (self.dev, "--dev"),
        ] {
            if on {
                v.push(name.into());
            }
        }
        v.extend(self.old_pid.map(|p| p.to_string()));
        v.join(" ")
    }
}

pub fn run() {
    // чужая DLL рядом с exe не должна загрузиться в программу с правами администратора
    // SAFETY: вызов без указателей
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{
            SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    std::panic::set_hook(Box::new(|p| log(&format!("паника: {p}"))));
    let mut args = Args::parse(std::env::args().skip(1));
    if args.dev {
        setup::set_dev();
    }
    crate::lang::set(&crate::config::language());
    let installed = setup::is_installed_copy();
    if args.boot {
        // без окна спросить некого: не те права или не та копия — просто выходим
        if installed && win::is_elevated() {
            win::ignore_foreign_links();
            crate::boot::run();
        }
        return;
    }
    let ordinary = !args.after_update && !args.uninstall && !args.selftest && !args.moved;

    if args.after_update && !installed {
        let old = match args.old_pid.take() {
            // версия 0.2.15 ждёт этот знак не дольше 6 секунд, иначе вернёт себя на место
            Some(pid) => {
                updater::tell_ready(pid);
                vec![pid]
            }
            // 0.2.14 и раньше себя не называли; при выходе они сами возвращают схему питания
            None => setup::other_copies(),
        };
        part_with(&old);
        args.after_update = false;
    }
    if !installed && !args.uninstall && !args.selftest && !newer_than_installed() {
        // скачанный exe той же или прежней версии: работает уже установленный
        args.dev = false;
        launch(&setup::exe(), &args);
        return;
    }
    if ordinary && installed && !args.replace {
        match wake_running(!args.minimized) {
            Running::Woken => return,
            Running::Hung => args.replace = true,
            Running::No => {}
        }
    }
    if !win::is_elevated() {
        if args.elevated {
            // UAC выключен, а учётная запись обычная: спрашивать по кругу бесполезно
            win::message(
                "Windows не дала программе права администратора.\n\nВойдите под администратором или включите контроль учётных записей.",
                MB_ICONERROR,
            );
        } else {
            elevate(&args);
        }
        return;
    }
    win::ignore_foreign_links();
    if args.uninstall {
        return setup::uninstall();
    }
    if args.selftest {
        let path = setup::data_dir().join("selftest.txt");
        let text = format!("\u{feff}{}", crate::engine::report());
        if let Err(e) = win::write_atomic(&path, text.as_bytes()) {
            log(&e);
        }
        return;
    }
    if !installed {
        match setup::install() {
            Ok(moved) => {
                let next = Args {
                    minimized: args.minimized,
                    moved,
                    old_pid: Some(std::process::id()),
                    ..Args::default()
                };
                launch(&setup::exe(), &next);
            }
            Err(e) => {
                log(&format!("установка не удалась: {e}"));
                win::message(
                    &format!("RustyThrottle не установился.\n\n{e}"),
                    MB_ICONERROR,
                );
            }
        }
        return;
    }
    crate::app::run(args);
}

/// Наша версия новее установленной или установленной нет.
fn newer_than_installed() -> bool {
    let there =
        win::reg_string(setup::UNINSTALL_KEY, "DisplayVersion").filter(|_| setup::exe().exists());
    there.is_none_or(|v| updater::is_newer(env!("CARGO_PKG_VERSION"), &v))
}

/// Подождать, пока выйдут прежние копии; зависшие — завершить.
pub fn part_with(old: &[u32]) {
    let until = Instant::now() + Duration::from_secs(12);
    for &pid in old {
        if !setup::wait_exit(pid, until.saturating_duration_since(Instant::now())) {
            setup::finish(pid);
        }
    }
}

fn launch(exe: &Path, args: &Args) {
    let line = args.line();
    let r = win::retry(|| {
        std::process::Command::new(exe)
            .args(line.split_whitespace())
            .current_dir(win::system32())
            .spawn()
    });
    if let Err(e) = r {
        log(&format!("не запустилась {}: {e}", exe.display()));
        win::message(
            &format!("RustyThrottle не запустился.\n\n{e}"),
            MB_ICONERROR,
        );
    }
}

/// Запустить себя же с правами администратора: Windows спросит подтверждение.
fn elevate(args: &Args) {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    let args = Args {
        elevated: true,
        ..args.clone()
    };
    let (verb, file, line) = (
        wide("runas"),
        wide(&me.display().to_string()),
        wide(&args.line()),
    );
    loop {
        // SAFETY: строки с NUL живут до конца вызова
        let ok = unsafe {
            let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
            i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            i.fMask = SEE_MASK_NOASYNC;
            (i.lpVerb, i.lpFile, i.lpParameters) = (verb.as_ptr(), file.as_ptr(), line.as_ptr());
            i.nShow = SW_SHOWNORMAL;
            ShellExecuteExW(&mut i) != 0
        };
        if ok {
            return;
        }
        let ask = "RustyThrottle меняет лимиты процессора, поэтому работает только с правами администратора.\n\n\
                   Нажмите «Повтор» и ответьте «Да» на вопрос Windows.";
        if win::message(ask, MB_RETRYCANCEL | MB_ICONWARNING) != IDRETRY {
            return;
        }
    }
}

/// Процессором управляет только одна копия на компьютере. None — она уже есть.
pub fn claim(args: &Args) -> Option<Owned> {
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
    let patience = Duration::from_secs(if args.replace { 0 } else { 12 });
    let since = Instant::now();
    // SAFETY: мьютекс закрывает Owned; брошенный прежним владельцем тоже достаётся нам
    unsafe {
        let m = Owned(CreateMutexW(
            std::ptr::null(),
            0,
            wide(r"Global\RustyThrottleApp").as_ptr(),
        ));
        while WaitForSingleObject(m.0, 200) == WAIT_TIMEOUT {
            // при обновлении прежняя копия ещё выходит — будить её незачем
            if !args.after_update
                && !args.replace
                && wake_running(!args.minimized) == Running::Woken
            {
                return None;
            }
            if setup::other_copies()
                .into_iter()
                .any(|p| !setup::same_session(p))
            {
                log("программа уже работает в другом сеансе");
                if !args.minimized {
                    win::message(
                        "RustyThrottle уже работает у другого пользователя этого компьютера.",
                        MB_ICONINFORMATION,
                    );
                }
                return None;
            }
            if since.elapsed() >= patience {
                setup::other_copies().into_iter().for_each(setup::finish);
                if since.elapsed() > patience + Duration::from_secs(5) {
                    break;
                }
            }
        }
        Some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Args {
        Args::parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn arguments_from_every_version() {
        // 0.2.15 называет свой номер процесса, 0.2.14 и раньше — нет
        let a = parse("--after-update 4242 --minimized");
        assert_eq!(
            (a.after_update, a.old_pid, a.minimized),
            (true, Some(4242), true)
        );
        let b = parse("--minimized --after-update");
        assert_eq!((b.after_update, b.old_pid, b.minimized), (true, None, true));
        assert_eq!(parse(&a.line()), a);
        assert_eq!(parse("--unknown"), Args::default());
    }
}
