//! Служба: работает от имени системы с самого включения компьютера, одна на всех пользователей.
//! Только она говорит с процессором, хранит настройки и ставит обновления. Окна просят её об этом
//! по каналу (`pipe`), и прав администратора им не нужно.
//!
//! Окну служба не верит: им мог назваться кто угодно. Ни путей, ни адресов в просьбах нет, значения
//! профиля подрезает `presets::fit`, а новое напряжение принимается только от администратора.

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::mpsc::{channel, sync_channel, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_SERVICE_ALREADY_RUNNING, NO_ERROR};
use windows_sys::Win32::System::Services::*;

use crate::config::{self, Config, Loaded, Preset};
use crate::engine::{self, Cmd, Engine, Event, Watch};
use crate::lang::t;
use crate::pipe::{self, Ask, Caller, Pipe, Tell};
use crate::win::{log, wide};
use crate::{report, setup, start, updater};

pub const NAME: &str = "RustyThrottle";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Окон у одного сеанса: второе бывает, пока первое сменяется новым.
const PER_SESSION: usize = 4;

// --- Служба для Windows ---

/// Открыть службу и сделать с ней что-то; None — её нет или не хватает прав.
pub fn with_service<T>(name: &str, rights: u32, f: impl FnOnce(SC_HANDLE) -> T) -> Option<T> {
    // SAFETY: хэндлы закрываем здесь же
    unsafe {
        let m = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if m.is_null() {
            return None;
        }
        let s = OpenServiceW(m, wide(name).as_ptr(), rights);
        let r = (!s.is_null()).then(|| {
            let r = f(s);
            CloseServiceHandle(s);
            r
        });
        CloseServiceHandle(m);
        r
    }
}

pub fn exists() -> bool {
    with_service(NAME, SERVICE_QUERY_STATUS, |_| ()).is_some()
}

/// Номер процесса службы; None — не работает.
pub fn pid() -> Option<u32> {
    let ask = |s| {
        // SAFETY: структура из чисел, размер настоящий
        unsafe {
            let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let (size, mut need) = (size_of::<SERVICE_STATUS_PROCESS>() as u32, 0);
            let to = (&raw mut st).cast();
            QueryServiceStatusEx(s, SC_STATUS_PROCESS_INFO, to, size, &mut need);
            st.dwProcessId
        }
    };
    with_service(NAME, SERVICE_QUERY_STATUS, ask).filter(|p| *p != 0)
}

fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

/// Завести службу или поправить уже заведённую.
pub fn install() -> Result<(), String> {
    let command = wide(&format!("\"{}\" --service", setup::exe().display()));
    let mut about = wide(&t(
        "Держит выбранные лимиты мощности, температуры и частоты процессора для RustyThrottle.",
    ));
    let restart = |ms| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: ms,
    };
    let mut actions = [restart(1000), restart(5000), restart(60_000)];
    let fail = |e: String| format!("Служба не установилась: {e}");
    // SAFETY: строки с NUL и структуры живут до конца вызовов, хэндлы закрываем здесь же
    unsafe {
        let m = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE);
        if m.is_null() {
            return Err(fail(last_error()));
        }
        let name = wide(NAME);
        let mut s = OpenServiceW(m, name.as_ptr(), SERVICE_ALL_ACCESS);
        if s.is_null() {
            s = CreateServiceW(
                m,
                name.as_ptr(),
                name.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            );
        } else {
            ChangeServiceConfigW(
                s,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            );
        }
        let made = if s.is_null() {
            Err(fail(last_error()))
        } else {
            let d = SERVICE_DESCRIPTIONW {
                lpDescription: about.as_mut_ptr(),
            };
            ChangeServiceConfig2W(s, SERVICE_CONFIG_DESCRIPTION, (&raw const d).cast());
            // упала — Windows поднимет её снова
            let f = SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: 24 * 3600,
                lpRebootMsg: null_mut(),
                lpCommand: null_mut(),
                cActions: actions.len() as u32,
                lpsaActions: actions.as_mut_ptr(),
            };
            ChangeServiceConfig2W(s, SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const f).cast());
            CloseServiceHandle(s);
            Ok(())
        };
        CloseServiceHandle(m);
        made
    }
}

fn launch() -> Result<(), String> {
    let go = |s| {
        // SAFETY: хэндл с правом запуска, аргументов нет
        let ok = unsafe { StartServiceW(s, 0, null()) } != 0;
        let e = std::io::Error::last_os_error();
        let runs = e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32);
        if ok || runs {
            Ok(())
        } else {
            Err(format!("Служба не запустилась: {e}"))
        }
    };
    with_service(NAME, SERVICE_START, go).unwrap_or_else(|| Err("Службы нет".into()))
}

/// Запустить службу и убедиться, что отвечает именно эта версия.
pub fn start(wait: Duration) -> Result<(), String> {
    launch()?;
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if greet().is_ok_and(|(_, _, v)| v == VERSION) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("Служба запустилась, но не отвечает".into())
}

/// Остановить: служба вернёт заводские лимиты. Зависшую — завершить.
pub fn stop() {
    // завершённую силой Windows через секунду поднимет снова, поэтому второй раз
    for _ in 0..2 {
        let Some(pid) = pid() else { return };
        with_service(NAME, SERVICE_STOP, |s| {
            // SAFETY: хэндл с правом остановки, выходная структура
            unsafe {
                let mut st = std::mem::zeroed();
                ControlService(s, SERVICE_CONTROL_STOP, &mut st)
            }
        });
        if setup::wait_exit(pid, Duration::from_secs(8)) {
            return;
        }
        setup::finish(pid);
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub fn remove() {
    const DELETE: u32 = 0x1_0000;
    // сначала пометить: помеченную Windows после остановки уже не поднимет
    // SAFETY: хэндл с правом удаления
    with_service(NAME, DELETE, |s| unsafe { DeleteService(s) });
    stop();
}

/// Новую версию запустила служба прежней и ждёт знака. Сменить её, а не выйдет — вернуть на место.
pub fn take_over(old: u32) {
    updater::tell_ready(old);
    start::part_with(&[old]);
    let Err(e) = start(Duration::from_secs(20)) else {
        return;
    };
    log(&format!("служба {VERSION} не заработала, возвращаю прежнюю: {e}"));
    stop();
    if let Err(e) = setup::roll_back(old).and_then(|_| launch()) {
        log(&e);
    }
}

static STATUS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
static END: OnceLock<Sender<End>> = OnceLock::new();

/// Почему служба заканчивает работу.
#[derive(Clone, Copy, PartialEq)]
enum End {
    Stop,
    Shutdown,
    /// Нас сменяет новая версия: лимиты остаются как есть.
    Update,
}

fn say_state(state: u32) {
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 10_000,
    };
    // SAFETY: хэндл от RegisterServiceCtrlHandlerExW закрывать не нужно
    unsafe { SetServiceStatus(STATUS.load(Ordering::Acquire), &st) };
}

unsafe extern "system" fn on_control(
    code: u32,
    _: u32,
    _: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u32 {
    let end = match code {
        SERVICE_CONTROL_STOP => End::Stop,
        SERVICE_CONTROL_SHUTDOWN => End::Shutdown,
        _ => return NO_ERROR,
    };
    if let Some(tx) = END.get() {
        let _ = tx.send(end);
    }
    NO_ERROR
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let (tx, end) = channel();
    let _ = END.set(tx);
    let h = RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(on_control), null());
    if h.is_null() {
        return;
    }
    STATUS.store(h, Ordering::Release);
    say_state(SERVICE_START_PENDING);
    log(&format!("служба {VERSION}"));
    let hub = Hub::open(config::path());
    hub.clone().run(PIPE);
    say_state(SERVICE_RUNNING);
    std::thread::spawn(|| {
        // прежняя версия за это время точно вышла, а её файлы больше не нужны
        std::thread::sleep(Duration::from_secs(60));
        setup::sweep();
        setup::refresh_registration();
    });
    let why = end.recv().unwrap_or(End::Stop);
    say_state(SERVICE_STOP_PENDING);
    hub.finish(why);
    log("служба остановлена");
    say_state(SERVICE_STOPPED);
    // обычный выход ждал бы поток, застрявший в драйвере
    setup::end_process();
}

/// Нас запустила Windows как службу.
pub fn run() {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: таблица кончается нулями и живёт, пока работает служба
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
}

// --- Связь ---

/// Каналы с таким началом имени Windows даёт создать только администраторам и системе: обычная
/// программа не займёт имя, пока служба перезапускается.
const PIPE: &str = r"\\.\pipe\ProtectedPrefix\Administrators\RustyThrottle";
const DEV_PIPE: &str = r"\\.\pipe\RustyThrottleDev";

/// Для `--dev`: то же самое внутри программы, без установки.
pub fn run_here() {
    Hub::open(config::path()).run(DEV_PIPE);
}

/// Подключиться к службе и обменяться версиями.
pub fn greet() -> Result<(Pipe, pipe::Lines, String), String> {
    let (name, server) = if setup::is_dev() {
        (DEV_PIPE, Some(std::process::id()))
    } else {
        (PIPE, pid())
    };
    let p = pipe::dial(name, server.ok_or("служба не работает")?)?;
    // служба, которая приняла вызов и молчит, не должна подвесить ни окно, ни установку
    let (answered, wait) = channel::<()>();
    let late = p.clone();
    std::thread::spawn(move || {
        if wait.recv_timeout(Duration::from_secs(5)) == Err(RecvTimeoutError::Timeout) {
            late.hang_up();
        }
    });
    p.send(&VERSION).map_err(|e| e.to_string())?;
    let mut lines = p.lines();
    let version = lines.next().map_err(|e| e.to_string())?;
    drop(answered);
    Ok((p, lines, version))
}

struct Client {
    id: u64,
    who: Caller,
    watch: Watch,
    /// Человек сам вышел из программы, а не пропала связь.
    left: bool,
    out: SyncSender<Arc<[u8]>>,
    pipe: Pipe,
}

struct State {
    path: PathBuf,
    /// None — настроек ещё нет: их пришлёт первое окно.
    cfg: Option<Config>,
    /// Настройки не прочитались: не затираем их.
    read_only: bool,
    notice: Option<String>,
    engine: Option<Engine>,
    /// Что держим и какое окно об этом попросило.
    held: Option<Preset>,
    held_by: u64,
    /// Последнее, что сказал движок: новому окну повторяем.
    ready: Option<Event>,
    offline: Option<Event>,
    errors: Vec<String>,
    no_curve: bool,
    clients: Vec<Client>,
    /// Сеансы всех подключений, включая ещё не представившиеся.
    sessions: Vec<u32>,
    next_id: u64,
    updating: bool,
    reporting: bool,
}

pub struct Hub(Mutex<State>);

impl Hub {
    /// Прочитать настройки. Окон и движка ещё нет.
    fn open(path: PathBuf) -> Arc<Self> {
        let mut s = State {
            path,
            cfg: None,
            read_only: false,
            notice: None,
            engine: None,
            held: None,
            held_by: 0,
            ready: None,
            offline: None,
            errors: Vec::new(),
            no_curve: false,
            clients: Vec::new(),
            sessions: Vec::new(),
            next_id: 1,
            updating: false,
            reporting: false,
        };
        match config::load(&s.path) {
            Loaded::Fresh if setup::kept_config().exists() => {
                s.notice = Some("Программа переехала в Program Files. Прежние профили не прочитались, поэтому созданы новые; старый файл лежит рядом с журналами.".into())
            }
            Loaded::Fresh => {}
            Loaded::Ok(mut c) => {
                c.tidy();
                s.cfg = Some(c);
            }
            Loaded::Broken => {
                s.notice = Some(
                    "Файл настроек был испорчен. Профили созданы заново, прежний файл лежит рядом."
                        .into(),
                )
            }
            Loaded::Unreadable(e) => {
                s.read_only = true;
                s.notice = Some(format!(
                    "Настройки не прочитались, изменения не сохранятся: {e}"
                ));
            }
        }
        Arc::new(Self(Mutex::new(s)))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Запустить движок и принимать окна.
    fn run(self: Arc<Self>, pipe: &'static str) {
        self.lock().after_crash();
        let hub = self.clone();
        let engine = Engine::start(move |e| hub.lock().on_event(e));
        {
            let mut s = self.lock();
            s.engine = Some(engine);
            s.before_login();
        }
        std::thread::spawn(move || self.welcome(pipe));
    }

    fn finish(&self, why: End) {
        let engine = self.lock().engine.clone();
        let restore = why != End::Update;
        // при выключении Windows даёт на всё пять секунд
        let wait = Duration::from_secs(if why == End::Shutdown { 3 } else { 5 });
        if engine.is_some_and(|e| !e.stop(restore, wait)) {
            log("драйвер не отпустил рабочий поток");
            if restore {
                let _ = engine::restore_power_plan();
            }
        }
        if why == End::Shutdown {
            engine::voltage::settled();
        }
    }

    /// Ждать окна. Следующий экземпляр канала появляется раньше, чем освободится прежний:
    /// имя ни на миг не остаётся свободным для чужой программы.
    fn welcome(self: Arc<Self>, name: &str) {
        let make = |first| {
            let mut told = false;
            loop {
                match pipe::listen(name, first) {
                    Ok(p) => return p,
                    Err(e) if !told => log(&format!("канал не открылся: {e}")),
                    Err(_) => {}
                }
                told = true;
                std::thread::sleep(Duration::from_secs(1));
            }
        };
        let mut pipe = make(true);
        loop {
            let came = pipe.accept().is_ok();
            let guest = std::mem::replace(&mut pipe, make(false));
            let Some(session) = guest.session().filter(|_| came) else {
                continue;
            };
            {
                // один пользователь не должен занять службу целиком
                let mut s = self.lock();
                if s.sessions.iter().filter(|x| **x == session).count() >= PER_SESSION {
                    continue;
                }
                s.sessions.push(session);
            }
            let hub = self.clone();
            let talk = move || {
                hub.talk(&guest);
                guest.hang_up();
                hub.lock().free(session);
            };
            // памяти не хватило — без этого окна, но не без службы
            if std::thread::Builder::new().spawn(talk).is_err() {
                self.lock().free(session);
            }
        }
    }

    fn talk(self: &Arc<Self>, pipe: &Pipe) {
        let mut lines = pipe.lines();
        // первым делом окно называет свою версию, а мы свою
        let (Ok(_), Ok(who)) = (lines.next::<String>(), pipe.caller()) else {
            return;
        };
        let Some(id) = self.lock().enter(pipe, who) else {
            return;
        };
        while let Ok(ask) = lines.next::<Ask>() {
            match ask {
                Ask::Update => self.update(),
                Ask::Report => self.report(id),
                ask => self.lock().obey(id, ask),
            }
            // даже взбесившееся окно не забьёт службу просьбами
            std::thread::sleep(Duration::from_millis(5));
        }
        self.lock().gone(id);
    }

    /// Обновиться. Что ставить, служба узнаёт на GitHub сама, окно только просит.
    fn update(self: &Arc<Self>) {
        if std::mem::replace(&mut self.lock().updating, true) {
            return;
        }
        let hub = self.clone();
        std::thread::spawn(move || {
            let tell = |share, step| hub.lock().tell_all(&Tell::Updating { share, step });
            let percent = std::cell::Cell::new(0);
            let progress = |share: f32| {
                let p = (share * 100.0) as u32;
                if percent.replace(p) != p {
                    tell(share, 0);
                }
            };
            tell(0.0, 0);
            let r = updater::latest()
                .and_then(|r| {
                    r.filter(|r| updater::is_newer(&r.version, VERSION))
                        .ok_or("Новой версии пока нет".into())
                })
                .and_then(|r| updater::install(&r, progress, || tell(1.0, 1)))
                .and_then(|_| {
                    tell(1.0, 2);
                    updater::launch_new()
                });
            match (r, END.get()) {
                (Ok(()), Some(end)) => {
                    let _ = end.send(End::Update);
                }
                (Ok(()), None) => {}
                (Err(e), _) => {
                    log(&format!("обновление не удалось: {e}"));
                    let mut s = hub.lock();
                    s.updating = false;
                    s.tell_all(&Tell::UpdateFailed(e));
                }
            }
        });
    }

    fn report(self: &Arc<Self>, id: u64) {
        if std::mem::replace(&mut self.lock().reporting, true) {
            return;
        }
        let hub = self.clone();
        std::thread::spawn(move || {
            let r = report::make();
            let mut s = hub.lock();
            s.reporting = false;
            s.tell(id, &Tell::Report(r));
        });
    }
}

impl State {
    // --- Окна ---

    /// Подключение кончилось: место в сеансе свободно.
    fn free(&mut self, session: u32) {
        if let Some(i) = self.sessions.iter().position(|x| *x == session) {
            self.sessions.swap_remove(i);
        }
    }

    fn enter(&mut self, pipe: &Pipe, who: Caller) -> Option<u64> {
        // окно, которое не читает, отключим: 64 сообщения — это полторы минуты молчания
        let (out, queue) = sync_channel::<Arc<[u8]>>(64);
        let to = pipe.clone();
        let write = move || {
            use std::io::Write;
            for bytes in queue {
                if (&to).write_all(&bytes).is_err() {
                    break;
                }
            }
        };
        std::thread::Builder::new().spawn(write).ok()?;
        let id = self.next_id;
        self.next_id += 1;
        let _ = out.try_send(pipe::line(&VERSION).into());
        self.clients.push(Client {
            id,
            who,
            watch: Watch::Hidden,
            left: false,
            out,
            pipe: pipe.clone(),
        });
        let hello = Tell::Hello {
            cfg: self.cfg.clone(),
            admin: who.admin,
            autostart: setup::autostart::enabled(),
            notice: self.notice.take(),
        };
        self.tell(id, &hello);
        let errors = (!self.errors.is_empty()).then(|| Event::Errors(self.errors.clone()));
        let refused = self.no_curve.then_some(Event::NoCurve);
        let past = [self.ready.clone(), self.offline.clone(), errors, refused];
        for e in past.into_iter().flatten() {
            self.tell(id, &Tell::Engine(e));
        }
        Some(id)
    }

    fn gone(&mut self, id: u64) {
        let Some(i) = self.clients.iter().position(|c| c.id == id) else {
            return;
        };
        self.clients.remove(i);
        self.watch();
        // подбор или правило этого окна уже некому закончить: возвращаем выбранный профиль
        if self.held_by == id && self.held.is_some() {
            let want = self.cfg.as_ref().and_then(Config::held);
            if self.held != want {
                self.hold(want, 0);
            }
        }
    }

    fn send(c: &Client, bytes: Arc<[u8]>) {
        if c.out.try_send(bytes).is_err() {
            c.pipe.hang_up();
        }
    }

    fn tell(&self, id: u64, t: &Tell) {
        if let Some(c) = self.clients.iter().find(|c| c.id == id) {
            Self::send(c, pipe::line(t).into());
        }
    }

    fn tell_all(&self, t: &Tell) {
        self.tell_others(0, t);
    }

    fn tell_others(&self, id: u64, t: &Tell) {
        let bytes: Arc<[u8]> = pipe::line(t).into();
        for c in self.clients.iter().filter(|c| c.id != id) {
            Self::send(c, bytes.clone());
        }
    }

    fn on_event(&mut self, e: Event) {
        match &e {
            Event::Ready { online, .. } => {
                if *online {
                    self.offline = None;
                }
                self.ready = Some(e.clone());
            }
            Event::Offline(_) => self.offline = Some(e.clone()),
            Event::Errors(list) => self.errors.clone_from(list),
            Event::NoCurve => self.no_curve = true,
            Event::Sample(_) => {}
        }
        self.tell_all(&Tell::Engine(e));
    }

    // --- Просьбы ---

    fn obey(&mut self, id: u64, ask: Ask) {
        let Some(i) = self.clients.iter().position(|c| c.id == id) else {
            return;
        };
        let admin = self.clients[i].who.admin;
        match ask {
            Ask::Apply(p) => {
                let p = p.map(|p| self.permitted(p, admin));
                self.hold(p, id);
            }
            Ask::Watch(w) => {
                self.clients[i].watch = w;
                self.watch();
            }
            Ask::TryCurve if admin => self.order(Cmd::TryCurve),
            Ask::Save(c) => self.save(id, c, admin),
            Ask::Autostart(on) => {
                if let Err(e) = setup::autostart::set(on) {
                    self.tell(
                        id,
                        &Tell::Failed(format!("Автозапуск не переключился: {e}")),
                    );
                }
                self.tell_all(&Tell::Autostart(setup::autostart::enabled()));
            }
            Ask::Leave => {
                self.clients[i].left = true;
                // за другим сеансом ещё работают: его лимиты не трогаем
                if self.clients.iter().all(|c| c.left) {
                    self.hold(None, 0);
                }
            }
            Ask::TryCurve | Ask::Update | Ask::Report => {}
        }
    }

    fn order(&self, c: Cmd) {
        if let Some(e) = &self.engine {
            e.send(c);
        }
    }

    fn hold(&mut self, p: Option<Preset>, by: u64) {
        (self.held, self.held_by) = (p.clone(), by);
        self.order(Cmd::Apply(p));
    }

    /// Измерять так подробно, как нужно самому любопытному окну.
    fn watch(&self) {
        let most = self.clients.iter().map(|c| c.watch).max();
        self.order(Cmd::Watch(most.unwrap_or_default()));
    }

    /// От слишком низкого напряжения Windows падает, поэтому задать его может только администратор.
    /// Остальные включают профили с тем, что он уже выбрал, или возвращают заводское.
    fn permitted(&self, mut p: Preset, admin: bool) -> Preset {
        let known = |what: fn(&Preset) -> Option<i16>| {
            let mut all = self.cfg.iter().flat_map(|c| c.presets.iter().chain(&c.manual));
            all.any(|k| what(k) == what(&p))
        };
        let (voltage, curve) = (known(|p| p.voltage_mv), known(|p| p.curve));
        p.tidy();
        if !admin {
            p.voltage_mv = p.voltage_mv.filter(|_| voltage);
            p.curve = p.curve.filter(|_| curve);
        }
        p
    }

    fn save(&mut self, id: u64, asked: Config, admin: bool) {
        if self.read_only {
            let why = "Настройки не прочитались при запуске, поэтому изменения не сохраняются.";
            return self.tell(id, &Tell::Failed(why.into()));
        }
        let mut c = asked.clone();
        c.tidy();
        for p in c.presets.iter_mut().chain(&mut c.manual) {
            *p = self.permitted(std::mem::take(p), admin);
        }
        if c != asked {
            self.tell(id, &Tell::Config(c.clone()));
        }
        if self.cfg.as_ref() == Some(&c) {
            return;
        }
        // диск переехал в другой ПК: профили прежнего процессора ещё пригодятся
        if let Some(old) = self.cfg.as_ref().filter(|o| !o.cpu.is_empty() && o.cpu != c.cpu) {
            let _ = config::save(&self.path.with_extension("previous.json"), old);
        }
        if let Err(e) = config::save(&self.path, &c) {
            log(&format!("настройки не сохранились: {e}"));
            let why = "Настройки не сохранились: диск переполнен или закрыт для записи.";
            self.tell(id, &Tell::Failed(why.into()));
        }
        self.order(Cmd::Keep(c.keep));
        self.tell_others(id, &Tell::Config(c.clone()));
        self.cfg = Some(c);
    }

    // --- Запуск ---

    /// Прошлая загрузка кончилась падением при сниженном напряжении: больше его не ставим.
    fn after_crash(&mut self) {
        if !engine::voltage::crashed() {
            return;
        }
        log("Windows упала при сниженном напряжении, возвращаю заводское");
        if let Some(c) = &mut self.cfg {
            let all = c.presets.iter_mut().chain(&mut c.manual);
            all.for_each(Preset::factory_voltage);
            if let Err(e) = config::save(&self.path, c) {
                return log(&e);
            }
        }
        if !self.read_only {
            engine::voltage::forget();
        }
        self.notice = Some(
            "Windows упала при сниженном напряжении, поэтому программа вернула заводское.".into(),
        );
    }

    /// До входа в Windows, если так выбрано. Напряжение пока заводское: зависни компьютер от слишком
    /// низкого, он зависал бы при каждой загрузке.
    fn before_login(&mut self) {
        let Some(c) = &self.cfg else { return };
        self.order(Cmd::Keep(c.keep));
        // диск переехал в другой ПК: чужой профиль не ставим
        if !c.before_login || c.cpu != engine::windows_only().cpu {
            return;
        }
        if let Some(mut p) = c.held() {
            p.factory_voltage();
            log(&format!("профиль до входа в Windows: {}", p.name));
            self.hold(Some(p), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn preset(name: &str, watts: u32, voltage_mv: Option<i16>) -> Preset {
        Preset {
            name: name.into(),
            pl1: watts,
            pl2: watts,
            voltage_mv,
            ..Default::default()
        }
    }

    fn config() -> Config {
        Config {
            presets: vec![
                preset("Тихий", 20, None),
                preset("Баланс", 35, Some(-50)),
                preset("Турбо", 54, None),
            ],
            active: Some(1),
            extended: true,
            cpu: engine::windows_only().cpu,
            ..Default::default()
        }
    }

    struct Bench {
        hub: Arc<Hub>,
        orders: Receiver<Cmd>,
        name: String,
        dir: PathBuf,
    }

    impl Bench {
        fn new(what: &str, cfg: Option<Config>) -> Self {
            let id = std::process::id();
            let dir = std::env::temp_dir().join(format!("rt-service-{what}-{id}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.json");
            if let Some(c) = &cfg {
                config::save(&path, c).unwrap();
            }
            let hub = Hub::open(path);
            let (engine, orders) = Engine::tapped();
            hub.lock().engine = Some(engine);
            let name = format!(r"\\.\pipe\RustyThrottleHub-{what}-{id}");
            Self { hub, orders, name, dir }
        }

        /// Окно без канала: `admin` задаём сами.
        fn window(&self, admin: bool) -> (u64, std::sync::mpsc::Receiver<Arc<[u8]>>) {
            let (out, said) = sync_channel(64);
            let mut s = self.hub.lock();
            let id = s.next_id;
            s.next_id += 1;
            let pipe = pipe::listen(&format!("{}-{id}", self.name), true).unwrap();
            let who = Caller { session: 1, admin };
            s.clients.push(Client {
                id,
                who,
                watch: Watch::Hidden,
                left: false,
                out,
                pipe,
            });
            (id, said)
        }

        fn ask(&self, id: u64, a: Ask) {
            self.hub.lock().obey(id, a);
        }

        /// Последнее, что велено держать; внешний None — ничего не велели.
        fn applied(&self) -> Option<Option<Preset>> {
            let all = self.orders.try_iter();
            all.filter_map(|c| match c {
                Cmd::Apply(p) => Some(p),
                _ => None,
            })
            .last()
        }

        fn stored(&self) -> Config {
            match config::load(&self.dir.join("config.json")) {
                Loaded::Ok(c) => c,
                x => panic!("{x:?}"),
            }
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn only_an_administrator_sets_new_voltage() {
        let b = Bench::new("voltage", Some(config()));
        let (user, said) = b.window(false);
        let (admin, _) = b.window(true);
        // своё напряжение служба снимает, а ватты принимает
        b.ask(user, Ask::Apply(Some(preset("x", 30, Some(-120)))));
        assert_eq!(b.applied(), Some(Some(preset("x", 30, None))));
        // профиль с тем, что выбрал администратор, включается целиком
        b.ask(user, Ask::Apply(Some(preset("x", 30, Some(-50)))));
        assert_eq!(b.applied(), Some(Some(preset("x", 30, Some(-50)))));

        let mut c = config();
        (c.presets[0].voltage_mv, c.presets[2].pl1) = (Some(-120), 40);
        (c.presets[0].curve, c.manual) = (Some(-20), Some(preset("m", 25, Some(-90))));
        b.ask(user, Ask::Save(c.clone()));
        let got = b.stored();
        assert_eq!((got.presets[0].voltage_mv, got.presets[0].curve), (None, None));
        assert_eq!(got.manual.unwrap().voltage_mv, None);
        assert_eq!((got.presets[1].voltage_mv, got.presets[2].pl1), (Some(-50), 40));
        let told = said.try_iter().any(|b| b.starts_with(b"{\"Config\""));
        assert!(told, "окно должно узнать, что сохранилось не всё");

        // вернуть заводское может каждый, задать новое — администратор
        let mut safe = b.stored();
        safe.presets[1].voltage_mv = None;
        b.ask(user, Ask::Save(safe));
        assert_eq!(b.stored().presets[1].voltage_mv, None);
        b.ask(admin, Ask::Save(c));
        assert_eq!(b.stored().presets[0].voltage_mv, Some(-120));
        b.ask(user, Ask::TryCurve);
        assert!(!b.orders.try_iter().any(|c| matches!(c, Cmd::TryCurve)));
    }

    /// Без этого одна программа обычного пользователя оставила бы без окна всех, и навсегда.
    #[test]
    fn oversized_settings_do_not_lock_everyone_out() {
        let b = Bench::new("huge", Some(config()));
        let (user, _) = b.window(false);
        let long = "\u{1}".repeat(40_000);
        let mut c = config();
        c.presets.resize(2000, Preset::default());
        (c.presets[0].name, c.cpu, c.lang) = (long.clone(), long.clone(), long.clone());
        let app = crate::config::AppRule {
            exe: long.clone(),
            title: long.clone(),
            ..Default::default()
        };
        c.rules.apps = vec![app; 500];
        b.ask(user, Ask::Save(c));
        let sent = pipe::line(&Tell::Config(b.stored()));
        assert!((sent.len() as u64) < pipe::LIMIT, "{}", sent.len());
        assert_eq!(b.stored().presets.len(), 3);
        b.ask(user, Ask::Apply(Some(preset(&long, 30, None))));
        assert!(b.applied().unwrap().unwrap().name.len() < 100);
    }

    #[test]
    fn leaving_is_not_the_same_as_vanishing() {
        let b = Bench::new("leave", Some(config()));
        let chosen = config().held();
        let (a, _) = b.window(false);
        let (c, _) = b.window(false);
        // подбор держал свои ватты, а окно пропало: вернуть выбранный профиль
        b.ask(a, Ask::Apply(Some(preset("подбор", 15, None))));
        b.applied();
        b.hub.lock().gone(a);
        assert_eq!(b.applied(), Some(chosen.clone()));
        // пропало окно, которое ничего не держало
        let (d, _) = b.window(false);
        b.hub.lock().gone(d);
        assert_eq!(b.applied(), None);
        // вышел один из двух — лимиты другого остаются, вышел последний — заводские
        let (e, _) = b.window(false);
        b.ask(e, Ask::Leave);
        assert_eq!(b.applied(), None);
        b.hub.lock().gone(e);
        b.ask(c, Ask::Leave);
        assert_eq!(b.applied(), Some(None));
        b.hub.lock().gone(c);
        assert_eq!(b.applied(), None, "после выхода профиль не возвращается");
    }

    #[test]
    fn before_login_only_when_asked_and_with_factory_voltage() {
        let b = Bench::new("early", Some(config()));
        b.hub.lock().before_login();
        assert_eq!(b.applied(), None);
        let mut c = config();
        c.before_login = true;
        let b = Bench::new("early-on", Some(c.clone()));
        b.hub.lock().before_login();
        let p = b.applied().unwrap().unwrap();
        assert_eq!((p.pl1, p.voltage_mv), (35, None));
        c.cpu = "другой процессор".into();
        let b = Bench::new("early-foreign", Some(c));
        b.hub.lock().before_login();
        assert_eq!(b.applied(), None);
    }

    #[test]
    fn windows_hear_each_other_through_the_real_pipe() {
        let b = Bench::new("pipe", Some(config()));
        let (hub, name) = (b.hub.clone(), b.name.clone());
        std::thread::spawn(move || hub.welcome(&name));
        let connect = || {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                match pipe::dial(&b.name, std::process::id()) {
                    Ok(p) => break p,
                    Err(e) => assert!(Instant::now() < until, "{e}"),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let hello = |p: &Pipe| {
            p.send(&VERSION).unwrap();
            let mut l = p.lines();
            assert_eq!(l.next::<String>().unwrap(), VERSION);
            match l.next::<Tell>().unwrap() {
                Tell::Hello { cfg, .. } => assert_eq!(cfg, Some(config())),
                x => panic!("{x:?}"),
            }
            l
        };
        let (one, two) = (connect(), connect());
        let (_l1, mut l2) = (hello(&one), hello(&two));
        let mut c = config();
        c.active = Some(2);
        one.send(&Ask::Save(c.clone())).unwrap();
        match l2.next::<Tell>().unwrap() {
            Tell::Config(got) => assert_eq!(got, c),
            x => panic!("{x:?}"),
        }
        // лишние подключения одного сеанса служба сбрасывает, прежние работают
        let extra: Vec<Pipe> = (0..PER_SESSION).map(|_| connect()).collect();
        let refused = extra
            .iter()
            .filter(|p| p.send(&VERSION).is_err() || p.lines().next::<String>().is_err());
        assert_eq!(refused.count(), 2);
        one.send(&Ask::Watch(Watch::Cores)).unwrap();
        let seen = |c| matches!(c, Cmd::Watch(Watch::Cores));
        let mut orders = std::iter::from_fn(|| b.orders.recv_timeout(Duration::from_secs(3)).ok());
        assert!(orders.any(seen));
    }
}
