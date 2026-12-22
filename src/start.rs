//! Запуск: установка, служба или окно, одно окно на сеанс. Права администратора нужны только
//! для установки и удаления.

use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDRETRY, MB_ICONERROR, MB_ICONWARNING, MB_RETRYCANCEL,
};

use crate::shell::{wake_running, Running};
use crate::win::{self, log, wide, Owned};
use crate::{service, setup, updater};

/// Код выхода установки: программа переехала со старого места.
const MOVED: i32 = 10;

#[derive(Default, Debug, PartialEq, Clone)]
pub struct Args {
    pub minimized: bool,
    /// Нас запустила прежняя версия после обновления; её номер процесса, если назвала.
    pub after_update: bool,
    pub old_pid: Option<u32>,
    /// Программа только что переехала со старой версии: сказать об этом.
    pub moved: bool,
    /// Прежняя копия не отвечает: завершить её.
    pub replace: bool,
    /// Права администратора уже спрашивали.
    pub elevated: bool,
    pub uninstall: bool,
    pub selftest: bool,
    /// Нас запустила Windows как службу.
    pub service: bool,
    /// Поставить программу. `old_pid` — кто ждёт, чем это кончится.
    pub install: bool,
    /// Убрать за старой версией последнее: её файл был занят до конца установки.
    pub cleanup: bool,
    /// Задача планировщика версии 0.4: теперь этим занята служба.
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
                "--service" => a.service = true,
                "--install" => a.install = true,
                "--cleanup" => a.cleanup = true,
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
            (self.service, "--service"),
            (self.install, "--install"),
            (self.cleanup, "--cleanup"),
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
    // чужая DLL рядом с exe не должна загрузиться в службу или установщик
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
    if args.boot {
        return;
    }
    if args.service {
        win::ignore_foreign_links();
        return service::run();
    }
    crate::lang::set(&crate::config::language());
    let installed = setup::is_installed_copy();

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
    let chore = args.uninstall || args.selftest || args.install || args.cleanup;
    if !installed && !chore && !newer_than_installed() {
        // скачанный exe той же или прежней версии: работает уже установленный
        args.dev = false;
        launch(&setup::exe(), &args);
        return;
    }
    // `--dev` держит службу внутри себя, а ей без прав администратора драйвер не ответит
    if chore || args.dev {
        if !win::is_elevated() {
            elevate(&args, false);
            return;
        }
        win::ignore_foreign_links();
    }
    if chore {
        std::process::exit(do_chore(&args));
    }
    if let (true, true, Some(old)) = (installed, args.after_update, args.old_pid) {
        if service::pid() == Some(old) {
            win::ignore_foreign_links();
            return service::take_over(old);
        }
        // нас запустила версия 0.3–0.4, службы у неё не было. Не заведём — она вернёт себя на место
        if let Err(e) = setup::enable_service() {
            log(&e);
            std::process::exit(1);
        }
    }
    if !args.dev && (!installed || !service::exists()) {
        if installed && args.minimized {
            // автозапуск не должен встречать человека вопросом о пароле
            return log("службы нет, окно не открываю");
        }
        return set_up(&args);
    }
    if let Some(old) = args.old_pid.filter(|_| !args.after_update) {
        // нас запустило прежнее окно, чтобы смениться
        part_with(&[old]);
    }
    if !args.replace && !args.after_update {
        match wake_running(!args.minimized) {
            Running::Woken => return,
            Running::Hung => args.replace = true,
            Running::No => {}
        }
    }
    crate::app::run(args);
}

/// Поставить программу с правами администратора, а окно открыть уже без них.
fn set_up(args: &Args) {
    let me = std::process::id();
    let install = Args {
        install: true,
        old_pid: Some(me),
        ..Args::default()
    };
    let code = if win::is_elevated() {
        win::ignore_foreign_links();
        Some(do_chore(&install))
    } else {
        elevate(&install, true)
    };
    if !matches!(code, Some(0 | MOVED)) {
        return;
    }
    let window = Args {
        minimized: args.minimized,
        moved: code == Some(MOVED),
        ..Args::default()
    };
    launch(&setup::exe(), &window);
}

/// То, для чего нужны права администратора. Возвращает код выхода.
fn do_chore(args: &Args) -> i32 {
    if args.uninstall {
        setup::uninstall();
        return 0;
    }
    if args.selftest {
        let path = setup::data_dir().join("selftest.txt");
        let text = format!("\u{feff}{}", crate::engine::report());
        if let Err(e) = win::write_atomic(&path, text.as_bytes()) {
            log(&e);
        }
        return 0;
    }
    if args.cleanup {
        let mut old = setup::other_copies();
        old.retain(|&p| setup::process_path(p).is_some_and(|x| !x.starts_with(setup::install_dir())));
        part_with(&old);
        setup::remove_old();
        return 0;
    }
    match setup::install(args.old_pid) {
        Ok(false) => 0,
        Ok(true) => {
            let cleanup = Args {
                cleanup: true,
                ..Args::default()
            };
            launch(&setup::exe(), &cleanup);
            MOVED
        }
        Err(e) => {
            log(&format!("установка не удалась: {e}"));
            win::message(
                &format!("RustyThrottle не установился.\n\n{e}"),
                MB_ICONERROR,
            );
            1
        }
    }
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

pub fn launch(exe: &Path, args: &Args) {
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

/// Запустить себя же с правами администратора: Windows спросит подтверждение. `wait` — дождаться
/// конца и вернуть код выхода. None — не запустилось.
fn elevate(args: &Args, wait: bool) -> Option<i32> {
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, WaitForSingleObject, INFINITE,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    if args.elevated {
        // UAC выключен, а учётная запись обычная: спрашивать по кругу бесполезно
        win::message(
            "Windows не дала программе права администратора.\n\nВойдите под администратором или включите контроль учётных записей.",
            MB_ICONERROR,
        );
        return None;
    }
    let me = std::env::current_exe().ok()?;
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
        // SAFETY: строки с NUL живут до конца вызова, хэндл процесса закрывает Owned
        unsafe {
            let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
            i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            i.fMask = SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS;
            (i.lpVerb, i.lpFile, i.lpParameters) = (verb.as_ptr(), file.as_ptr(), line.as_ptr());
            i.nShow = SW_SHOWNORMAL;
            if ShellExecuteExW(&mut i) != 0 {
                let p = Owned(i.hProcess);
                let mut code = 0;
                if wait && !p.0.is_null() {
                    WaitForSingleObject(p.0, INFINITE);
                    GetExitCodeProcess(p.0, &mut code);
                }
                return Some(code as i32);
            }
        }
        let ask = "Чтобы поставить или удалить RustyThrottle, нужны права администратора. Для обычной работы они не понадобятся.\n\n\
                   Нажмите «Повтор» и ответьте «Да» на вопрос Windows.";
        if win::message(ask, MB_RETRYCANCEL | MB_ICONWARNING) != IDRETRY {
            return None;
        }
    }
}

/// Версии до 0.5.0 управляют процессором сами и держат этот мьютекс, пока работают. Владеет им
/// поток, поэтому держать его тому, кто пишет в процессор.
pub fn own_cpu() -> Owned {
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
    // SAFETY: мьютекс закрывает Owned; брошенный прежним владельцем тоже достаётся нам
    unsafe {
        let name = wide(r"Global\RustyThrottleApp");
        let m = Owned(CreateMutexW(std::ptr::null(), 0, name.as_ptr()));
        // имя мог занять кто угодно, поэтому ждём не вечно
        if WaitForSingleObject(m.0, 30_000) == WAIT_TIMEOUT {
            log("прежняя версия не освободила процессор, продолжаю без этого");
        }
        m
    }
}

/// В каждом сеансе Windows одно окно. None — оно уже есть.
pub fn claim(args: &Args) -> Option<Owned> {
    use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
    let patience = Duration::from_secs(if args.replace { 0 } else { 12 });
    let since = Instant::now();
    // SAFETY: мьютекс закрывает Owned; брошенный прежним владельцем тоже достаётся нам
    unsafe {
        let name = wide(r"Local\RustyThrottleWindow");
        let m = Owned(CreateMutexW(std::ptr::null(), 0, name.as_ptr()));
        while WaitForSingleObject(m.0, 200) == WAIT_TIMEOUT {
            if !args.replace && wake_running(!args.minimized) == Running::Woken {
                return None;
            }
            if since.elapsed() >= patience {
                let mine = setup::other_copies().into_iter().filter(|p| setup::same_session(*p));
                mine.for_each(setup::finish);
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
        let c = parse("--install 77 --elevated");
        assert_eq!((c.install, c.old_pid, c.elevated), (true, Some(77), true));
        assert_eq!(parse(&c.line()), c);
    }
}
