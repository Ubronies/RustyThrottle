//! Программа целиком: принимает измерения и щелчки, решает, что держать, и показывает.
//! Всё здесь работает в потоке окна; долгое (драйвер, сеть, планировщик) — в других потоках.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::config::{self, AppRule, Config, Loaded, Preset};
use crate::engine::{self, Engine, Event, Sample, Watch};
use crate::explain;
use crate::history::{self, History, Point};
use crate::hw::{Info, Reason};
use crate::icon::Look;
use crate::rules::{self, Auto};
use crate::shell::{self, Msg};
use crate::start::Args;
use crate::stress::{Outcome, Test};
use crate::ui::{self, App as Ui, ClassicWindow, MainWindow, Page};
use crate::updater::{self, Release};
use crate::dust::{self, Dust};
use crate::lang::{self, t};
use crate::tune::{self, Choice, Progress, Tune};
use crate::{amd, classic, popup, presets, report, setup, win};

/// Высота окна из макета.
const HEIGHT: f32 = 720.0;

pub struct App {
    /// Расширенный интерфейс.
    window: MainWindow,
    /// Простой интерфейс, он включён по умолчанию.
    pub classic: ClassicWindow,
    engine: Engine,
    pub state: RefCell<State>,
    /// Ползунок двигают: применяем и сохраняем, когда он остановится.
    settle: Timer,
    visible: Cell<bool>,
    /// Какой профиль открыт на странице «Профиль».
    editing: Cell<usize>,
    /// О какой ошибке уже сказали у часов.
    told: RefCell<String>,
    /// Знак «окно живо» и ежедневная проверка обновлений.
    _timers: [Timer; 2],
}

thread_local! {
    static APP: RefCell<Option<std::rc::Rc<App>>> = const { RefCell::new(None) };
}

/// Позвать приложение из любого обратного вызова этого потока.
pub fn with<T>(f: impl FnOnce(&App) -> T) -> Option<T> {
    let app = APP.with(|a| a.borrow().clone())?;
    Some(f(&app))
}

/// То же, когда ответ не нужен.
pub fn act(f: impl FnOnce(&App)) {
    with(f);
}

/// То же из другого потока.
fn post(f: impl FnOnce(&App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with(f);
    });
}

/// Всё, что программа знает; окно рисуется только отсюда.
pub struct State {
    pub cfg: Config,
    /// Настройки не прочитались: не затираем их своими.
    read_only: bool,
    /// Профили придуманы без драйвера и только на время.
    temporary: bool,
    pub info: Info,
    pub online: bool,
    pub offline: String,
    pub last: Sample,
    pub history: History,
    pub auto: Auto,
    pub autostart: bool,
    log: Option<PathBuf>,
    pub test: Option<Test>,
    voltage_test: bool,
    pub before: Option<Outcome>,
    pub after: Option<Outcome>,
    pub test_note: String,
    /// Процессор отказался от Curve Optimizer.
    no_curve: bool,
    pub tune: Option<Tune>,
    pub tuned: Option<[Choice; 3]>,
    tune_note: String,
    before_login: bool,
    dust: Dust,
    pub release: Option<Release>,
    pub update: Update,
    pub notice: Option<(String, bool)>,
}

#[derive(Clone, PartialEq, Default)]
pub enum Update {
    #[default]
    Unknown,
    Checking,
    Latest,
    Available,
    Installing {
        share: f32,
        step: usize,
    },
    Failed(String),
}

impl State {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            read_only: false,
            temporary: false,
            info: Info::default(),
            online: false,
            offline: String::new(),
            last: Sample::default(),
            history: History::default(),
            auto: Auto::default(),
            autostart: false,
            log: None,
            test: None,
            voltage_test: false,
            before: None,
            after: None,
            test_note: String::new(),
            no_curve: false,
            tune: None,
            tuned: None,
            tune_note: String::new(),
            before_login: false,
            dust: Dust::default(),
            release: None,
            update: Update::Unknown,
            notice: None,
        }
    }

    pub fn active(&self) -> Option<&Preset> {
        self.cfg.current()
    }

    /// Что процессор должен держать прямо сейчас.
    fn held(&self) -> Option<Preset> {
        if let Some(t) = &self.tune {
            return Some(t.preset());
        }
        let mut p = self.active()?.clone();
        if !self.cfg.extended {
            // в простом окне этого не видно и не выключить
            (p.hold_temp, p.curve) = (false, None);
        }
        Some(p)
    }

    /// true — настройки на диске.
    fn save(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        let mut c = self.cfg.clone();
        c.active = self.auto.lasting(c.active);
        if self.temporary {
            c.presets.clear();
        }
        match config::save(&config::path(), &c) {
            Ok(()) => true,
            Err(e) => {
                win::log(&format!("настройки не сохранились: {e}"));
                self.notice = Some((
                    "Настройки не сохранились: диск переполнен или закрыт для записи.".into(),
                    true,
                ));
                false
            }
        }
    }

    /// Профиль сменился — итог проверки был бы ни о чём.
    fn stop_test(&mut self) {
        if self.test.take().is_some() {
            self.test_note = "Профиль изменился, проверка остановлена.".into();
        }
        if self.tune.take().is_some() {
            self.tune_note = "Подбор остановлен, профили прежние.".into();
        }
    }

    /// Правила больше не работают: временное не закончилось бы никогда, поэтому возвращаем профиль до него.
    fn leave_rules(&mut self) {
        self.cfg.active = self.auto.lasting(self.cfg.active);
        self.auto = Auto::default();
    }
}

// --- Запуск и выход ---

pub fn run(args: Args) {
    let windows = || Ok((MainWindow::new()?, ClassicWindow::new()?));
    let windows = match popup::select_backend().and_then(|_| windows()) {
        Ok(w) => w,
        Err(e) => {
            win::log(&format!("окно не создалось: {e}"));
            win::message(&format!("RustyThrottle не смог создать окно.\n\n{e}"), 0x10);
            return;
        }
    };
    windows.0.global::<Ui>().set_own_frame(popup::own_frame());
    // остальное — уже внутри цикла окна: он завёлся, значит, новая версия жива и прежнюю можно отпускать
    Timer::single_shot(Duration::ZERO, move || begin(windows, args));
    if let Err(e) = slint::run_event_loop_until_quit() {
        win::log(&format!("цикл окна закончился ошибкой: {e}"));
    }
    if with(|a| a.quit(true)).is_some() {
        // выход идёт в своём потоке: он и завершит процесс
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn begin((window, classic): (MainWindow, ClassicWindow), args: Args) {
    if let (true, Some(old)) = (args.after_update, args.old_pid) {
        updater::tell_ready(old);
        crate::start::part_with(&[old]);
    }
    let Some(only) = crate::start::claim(&args) else {
        let _ = slint::quit_event_loop();
        return;
    };
    // блокировка второй копии живёт столько же, сколько процесс
    std::mem::forget(only);
    win::log(&format!("запуск {}", env!("CARGO_PKG_VERSION")));

    let mut state = State::new(Config::default());
    state.info = engine::windows_only();
    let mut first_run = false;
    match config::load(&config::path()) {
        Loaded::Fresh => {
            first_run = true;
            state.cfg.lang = lang::of_windows().into();
            // простой интерфейс знает только русский
            state.cfg.extended = state.cfg.lang != "ru";
        }
        Loaded::Ok(c) => state.cfg = c,
        Loaded::Broken => {
            state.notice = Some((
                "Файл настроек был испорчен. Профили созданы заново, прежний файл лежит рядом."
                    .into(),
                true,
            ))
        }
        Loaded::Unreadable(e) => {
            state.read_only = true;
            state.notice = Some((
                format!("Настройки не прочитались, изменения не сохранятся: {e}"),
                true,
            ));
        }
    }
    if args.moved {
        let text = match first_run {
            false => "Программа переехала в Program Files, профили на месте, старые копии удалены.",
            true if setup::kept_config().exists() => "Программа переехала в Program Files. Прежние профили не прочитались, поэтому созданы новые; старый файл лежит рядом с журналами.",
            true => "Программа переехала в Program Files, старые копии удалены.",
        };
        state.notice = Some((text.into(), false));
    }
    if engine::voltage::crashed() {
        win::log("Windows упала при сниженном напряжении, возвращаю заводское");
        state
            .cfg
            .presets
            .iter_mut()
            .chain(&mut state.cfg.manual)
            .for_each(Preset::factory_voltage);
        if state.save() {
            engine::voltage::forget();
        }
        state.notice = Some((
            "Windows упала при сниженном напряжении, поэтому программа вернула заводское.".into(),
            true,
        ));
    }

    lang::set(state.cfg.language());
    lang::select_ui();
    if state.cfg.dust {
        state.dust = Dust::load();
    }

    let engine = Engine::start(|e| post(move |a| a.on_event(e)));
    engine.send(engine::Cmd::Keep(state.cfg.keep));
    let (beat, daily) = (Timer::default(), Timer::default());
    beat.start(TimerMode::Repeated, Duration::from_secs(3), shell::beat);
    daily.start(TimerMode::Repeated, Duration::from_secs(24 * 3600), || {
        with(|a| a.check_update(false));
    });
    let app = std::rc::Rc::new(App {
        window,
        classic,
        engine: engine.clone(),
        state: RefCell::new(state),
        settle: Timer::default(),
        visible: Cell::new(false),
        editing: Cell::new(0),
        told: RefCell::default(),
        _timers: [beat, daily],
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.connect();
    app.apply();
    shell::start(
        |m| post(move |a| a.on_shell(m)),
        move || {
            // Windows выключается: следующая загрузка должна начаться с заводских значений
            if !engine.stop(true, Duration::from_secs(3)) {
                let _ = engine::restore_power_plan();
            }
            engine::voltage::settled();
        },
    );
    app.set_hotkeys();
    app.refresh_tray();
    if !args.minimized {
        app.show();
    }

    app.check_update(false);
    std::thread::spawn(move || {
        // прежняя копия или установщик: пока они работают, их файлы не удалить
        crate::start::part_with(args.old_pid.as_slice());
        setup::sweep();
        if args.moved {
            setup::remove_old();
        }
        setup::refresh_registration();
        let on = setup::autostart::LOGON.enabled();
        let early = setup::autostart::BOOT.enabled();
        post(move |a| {
            {
                let mut s = a.state.borrow_mut();
                (s.autostart, s.before_login) = (on, early);
            }
            a.redraw();
        });
    });
}

/// Завершить процесс немедленно. Обычный выход ждал бы поток, застрявший в драйвере, — именно так
/// старые версии оставались висеть в диспетчере задач.
fn end_process() -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    // SAFETY: свой процесс, все данные уже на диске
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    std::process::abort()
}

impl App {
    /// Выйти по просьбе пользователя. Пока новая версия встаёт на место, выход оставил бы нас без exe.
    pub fn leave(&self) {
        if matches!(self.state.borrow().update, Update::Installing { step, .. } if step > 0) {
            shell::notify(
                "Ставлю новую версию",
                "Это несколько секунд, потом можно выйти.",
            );
            return;
        }
        self.quit(true);
    }

    /// Выйти. `restore` — вернуть заводские лимиты (нет — когда нас сменяет новая версия).
    fn quit(&self, restore: bool) {
        static LEAVING: AtomicBool = AtomicBool::new(false);
        if LEAVING.swap(true, Ordering::SeqCst) {
            return;
        }
        self.flush();
        popup::close();
        let _ = self.on_screen(|w| w.hide());
        let engine = self.engine.clone();
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(9));
            win::log("выход затянулся, завершаю принудительно");
            end_process();
        });
        std::thread::spawn(move || {
            shell::leave();
            if !engine.stop(restore, Duration::from_secs(6)) {
                win::log("драйвер не отпустил рабочий поток");
                if restore {
                    let _ = engine::restore_power_plan();
                }
            }
            win::log("выход");
            end_process();
        });
    }

    fn on_shell(&self, m: Msg) {
        match m {
            Msg::Popup => popup::toggle(self),
            Msg::Open => self.show(),
            Msg::Hotkey(i) => {
                if self.choose(i) {
                    let s = self.state.borrow();
                    if let Some(p) = s.active() {
                        shell::notify(&t(&p.name), &presets::subtitle(p, &s.info));
                    }
                }
            }
            Msg::Exit { restore } => self.quit(restore),
            Msg::HotkeysBusy => self.say(
                "Ctrl+Alt+1, 2 или 3 уже занято другой программой: часть сочетаний не сработает.",
                true,
            ),
        }
    }

    // --- Окно ---

    fn extended(&self) -> bool {
        self.state.borrow().cfg.extended
    }

    /// То окно, что выбрано сейчас.
    fn on_screen<T>(&self, f: impl FnOnce(&slint::Window) -> T) -> T {
        if self.extended() {
            f(self.window.window())
        } else {
            f(self.classic.window())
        }
    }

    pub fn show(&self) {
        popup::close();
        if self.extended() {
            self.fit_screen();
        }
        let first = !self.visible.replace(true);
        self.redraw();
        if let Err(e) = self.on_screen(|w| w.show()) {
            win::log(&format!("окно не показалось: {e}"));
        }
        self.on_screen(|w| {
            w.set_minimized(false);
            popup::to_front(w);
        });
        if first {
            self.watch();
        }
    }

    /// Высота и значки расширенного окна под экран, на котором оно появится.
    fn fit_screen(&self) {
        let (_, work, scale) = popup::anchor();
        // заголовок окна занимает ещё около 40 точек
        let room = (work.bottom - work.top) as f32 / scale - 40.0;
        let g = self.window.global::<Ui>();
        g.set_height(HEIGHT.min(room.max(320.0)));
        g.set_icon(icon(64.0, scale));
        g.set_small_icon(icon(16.0, scale));
    }

    /// Сменить интерфейс: спрятать одно окно и на его месте показать другое.
    fn switch_look(&self) {
        self.flush();
        popup::close();
        let at = self.on_screen(|w| {
            let at = w.position();
            let _ = w.hide();
            at
        });
        {
            let mut s = self.state.borrow_mut();
            s.cfg.extended = !s.cfg.extended;
            // проверки и запись измерений в простом окне не видны и не остановить
            s.stop_test();
            s.log = None;
            if !s.cfg.extended {
                s.leave_rules();
            }
            s.save();
            lang::set(s.cfg.language());
            lang::select_ui();
        }
        self.set_hotkeys();
        // часть возможностей профиля работает только в расширенном интерфейсе
        self.after_switch();
        if self.visible.replace(false) {
            self.on_screen(|w| w.set_position(at));
            self.show();
        }
    }

    fn set_hotkeys(&self) {
        let c = &self.state.borrow().cfg;
        shell::set_hotkeys(c.extended && c.rules.hotkeys);
    }

    /// Крестик: спрятаться в трей или выйти, как выбрано в настройках.
    fn close(&self) {
        if self.state.borrow().cfg.close_to_tray {
            self.hide();
        } else {
            self.leave();
        }
    }

    fn hide(&self) {
        self.flush();
        let _ = self.on_screen(|w| w.hide());
        self.visible.set(false);
        if self.extended() {
            self.open(Page::Main);
        } else {
            self.classic.set_show_editor(false);
            self.classic.set_show_about(false);
            self.watch();
        }
    }

    /// Сказать рабочему потоку, насколько подробно измерять.
    pub fn watch(&self) {
        let g = self.window.global::<Ui>();
        let cores = if self.extended() {
            g.get_page() == Page::Cores && g.get_tab() == 0
        } else {
            self.classic.get_advanced() && !self.state.borrow().info.amd
        };
        let cores = cores && self.visible.get();
        let w = match (cores, self.visible.get() || popup::is_open()) {
            (true, _) => Watch::Cores,
            (_, true) => Watch::Window,
            _ => Watch::Hidden,
        };
        self.engine.send(engine::Cmd::Watch(w));
    }

    fn say(&self, text: &str, bad: bool) {
        self.state.borrow_mut().notice = Some((text.into(), bad));
        self.redraw();
    }

    /// Перерисовать всё, что сейчас на экране.
    pub fn redraw(&self) {
        let s = self.state.borrow();
        self.tell_trouble(&s);
        if self.visible.get() && !self.on_screen(|w| w.is_minimized()) {
            if s.cfg.extended {
                fill(&self.window.global::<Ui>(), &s);
            } else {
                classic::fill(&self.classic, &s);
            }
        }
        popup::fill_with(|g| fill(g, &s), |w| classic::fill_popup(w, &s));
    }

    /// В простом окне ошибка написана только внизу «Дополнительно», поэтому говорим о ней ещё и у часов.
    /// Один раз: рабочий поток повторяет её после каждого движения ползунка.
    fn tell_trouble(&self, s: &State) {
        let bad = s.notice.as_ref().filter(|n| n.1 && !s.cfg.extended);
        let text = bad.map_or("", |n| &n.0);
        if !text.is_empty() && *self.told.borrow() != text {
            shell::notify("RustyThrottle", text);
            self.told.replace(text.into());
        }
    }

    fn open(&self, page: Page) {
        self.flush();
        let g = self.window.global::<Ui>();
        match page {
            Page::Profile => {
                let s = self.state.borrow();
                let i = self.editing.get();
                if let Some(p) = s.cfg.presets.get(i) {
                    g.set_editing(i as i32);
                    g.set_draft(draft(p, &s.info));
                }
            }
            Page::Voltage => {
                let s = self.state.borrow();
                if s.info.curve > 0 && !s.no_curve {
                    self.engine.send(engine::Cmd::TryCurve);
                }
            }
            Page::Rules => self.show_rules(),
            Page::Apps => {
                let rows = rules::windowed_apps()
                    .into_iter()
                    .map(|(exe, title)| ui::AppRow {
                        title: title.into(),
                        exe: exe.into(),
                    });
                g.set_apps(ModelRc::new(VecModel::from_iter(rows)));
            }
            _ => {}
        }
        if g.get_page() != page {
            g.set_page(page);
            self.window.invoke_scroll_top();
        }
        self.redraw();
        self.watch();
    }

    fn show_rules(&self) {
        let rows = rule_rows(&self.state.borrow(), rules::on_battery().is_some());
        let rows = rows.into_iter().map(|(_, r)| r);
        self.window
            .global::<Ui>()
            .set_rules(ModelRc::new(VecModel::from_iter(rows)));
    }

    fn connect(&self) {
        let g = self.window.global::<Ui>();
        g.set_version(env!("CARGO_PKG_VERSION").into());
        connect_common(&g);
        g.on_open(|p| act(|a| a.open(p)));
        g.on_edit(|field, v| {
            with(|a| {
                a.change(|p, i| edit(p, i, &field, v));
            });
        });
        g.on_voltage_edit(|v| {
            with(|a| a.change(|p, _| p.voltage_mv = (v > 0).then_some(-(v as i16))));
        });
        g.on_curve_edit(|v| {
            with(|a| a.change(|p, _| p.curve = (v > 0).then_some(-(v as i16))));
        });
        g.on_run_tune(|| act(App::start_tune));
        g.on_stop_tune(|| {
            with(|a| {
                a.state.borrow_mut().stop_test();
                a.after_switch();
            });
        });
        g.on_end_tune(|yes| act(|a| a.end_tune(yes)));
        g.on_edit_profile(|i| {
            with(|a| {
                a.editing.set(i as usize);
                a.open(Page::Profile);
            });
        });
        g.on_draft_edit(|field, v| act(|a| a.edit_draft(&field, v)));
        g.on_draft_reset(|| {
            with(|a| {
                let s = a.state.borrow();
                let fresh = presets::defaults(&s.info);
                if let Some(p) = fresh.get(a.editing.get()) {
                    a.window.global::<Ui>().set_draft(draft(p, &s.info));
                }
            });
        });
        g.on_draft_save(|| act(App::save_draft));
        g.on_toggle(|what| act(|a| a.toggle(&what)));
        g.on_rule_link(|row, link| act(|a| a.edit_rule(row, |s, kind| turn(s, kind, link))));
        g.on_rule_toggle(|row| act(|a| a.edit_rule(row, toggle_rule)));
        g.on_rule_remove(|row| {
            with(|a| {
                a.edit_rule(row, |s, kind| {
                    if let RuleKind::App(i) = kind {
                        s.cfg.rules.apps.remove(i);
                    }
                })
            });
        });
        g.on_app_pick(|exe| {
            with(|a| {
                {
                    let mut s = a.state.borrow_mut();
                    let title = rules::title(&exe);
                    let rule = AppRule {
                        exe: exe.into(),
                        title,
                        preset: 2,
                        on: true,
                    };
                    if !s.cfg.rules.apps.iter().any(|r| r.exe == rule.exe) {
                        s.cfg.rules.apps.push(rule);
                        s.save();
                    }
                }
                a.open(Page::Rules);
            });
        });
        g.on_run_test(|voltage| act(|a| a.start_test(voltage)));
        g.on_stop_test(|| {
            with(|a| {
                let mut s = a.state.borrow_mut();
                (s.test, s.test_note) = (None, "Проверка остановлена.".into());
                drop(s);
                a.redraw();
            });
        });
        g.on_visit(|what| {
            if what == "report" {
                return act(App::report);
            }
            let to = match what.as_str() {
                "logs" => setup::data_dir().display().to_string(),
                "releases" => format!("{}/releases", updater::PAGE),
                _ => updater::PAGE.into(),
            };
            win::open(&to);
        });
        g.on_close_notice(|| {
            with(|a| {
                a.state.borrow_mut().notice = None;
                a.redraw();
            });
        });
        g.on_drag(|| act(|a| popup::drag(a.window.window())));
        g.on_minimize(|| act(|a| a.window.window().set_minimized(true)));
        g.on_close(|| act(App::close));
        for w in [self.window.window(), self.classic.window()] {
            w.on_close_requested(|| {
                with(App::close);
                slint::CloseRequestResponse::KeepWindowShown
            });
        }
        classic::connect(&self.classic);
    }

    // --- Профили ---

    /// Отдать действующий профиль рабочему потоку.
    fn apply(&self) {
        let s = self.state.borrow();
        // диск переехал в другой ПК: чужой профиль не пишем, дождёмся своего
        let ours = s.cfg.cpu.is_empty() || s.cfg.cpu == s.info.cpu;
        let p = s.held().filter(|_| ours);
        self.engine.send(engine::Cmd::Apply(p));
    }

    /// Включить профиль руками. false — он уже включён.
    pub fn choose(&self, i: usize) -> bool {
        self.flush();
        {
            let mut s = self.state.borrow_mut();
            if i >= s.cfg.presets.len() || s.cfg.active == Some(i) {
                return false;
            }
            s.cfg.active = Some(i);
            if !s.cfg.extended {
                // закрыть сообщение в простом окне нечем; новый профиль не записался — скажем заново
                s.notice = None;
                self.told.take();
            }
            s.auto.chosen_by_hand(i);
            s.stop_test();
            s.save();
        }
        self.after_switch();
        true
    }

    /// Поменять настройки из простого окна: сохранить, применить и показать.
    pub fn update(&self, f: impl FnOnce(&mut State)) {
        {
            let mut s = self.state.borrow_mut();
            s.notice = None;
            f(&mut s);
            s.save();
            self.engine.send(engine::Cmd::Keep(s.cfg.keep));
        }
        self.after_switch();
    }

    fn after_switch(&self) {
        self.apply();
        self.refresh_tray();
        self.redraw();
    }

    /// Поправить действующий профиль; применится, когда ползунок остановится.
    fn change(&self, f: impl FnOnce(&mut Preset, &Info)) {
        {
            let mut s = self.state.borrow_mut();
            let info = s.info.clone();
            let c = &mut s.cfg;
            let p = match c.active {
                Some(i) => c.presets.get_mut(i),
                None => c.manual.as_mut(),
            };
            let Some(p) = p else { return };
            // множители из простого окна здесь не видны, а перебили бы ползунок частоты
            p.ratios = None;
            f(p, &info);
            s.stop_test();
        }
        self.settle
            .start(TimerMode::SingleShot, Duration::from_millis(250), || {
                with(|a| {
                    a.apply();
                    a.state.borrow_mut().save();
                });
            });
        self.redraw();
    }

    /// Не ждать таймера: страница закрывается или программа выходит.
    fn flush(&self) {
        if self.settle.running() {
            self.settle.stop();
            self.apply();
            self.state.borrow_mut().save();
        }
    }

    fn edit_draft(&self, field: &str, v: i32) {
        let g = self.window.global::<Ui>();
        let s = self.state.borrow();
        let Some(mut p) = s.cfg.presets.get(self.editing.get()).cloned() else {
            return;
        };
        read_draft(&mut p, &g.get_draft(), &s.info);
        match field {
            "accent" => p.accent = v as u8,
            "hold" => p.hold_temp = v != 0,
            "epp" => p.epp = epp_from(v, p.epp),
            _ => edit(&mut p, &s.info, field, v),
        }
        let name = g.get_draft().name;
        g.set_draft(ui::Draft {
            name,
            ..draft(&p, &s.info)
        });
    }

    fn save_draft(&self) {
        let d = self.window.global::<Ui>().get_draft();
        {
            let mut s = self.state.borrow_mut();
            let info = s.info.clone();
            let Some(p) = s.cfg.presets.get_mut(self.editing.get()) else {
                return;
            };
            read_draft(p, &d, &info);
            presets::fit(p, &info);
            if s.cfg.active == Some(self.editing.get()) {
                s.stop_test();
            }
            s.save();
        }
        self.after_switch();
        self.open(Page::Main);
    }

    pub fn toggle(&self, what: &str) {
        if what == "extended" {
            // щелчок пришёл из окна, которое сейчас исчезнет: дадим ему закончиться
            return Timer::single_shot(Duration::ZERO, || act(App::switch_look));
        }
        let mut s = self.state.borrow_mut();
        let c = &mut s.cfg;
        match what {
            "ru" | "en" => {
                c.lang = what.into();
                lang::set(what);
                lang::select_ui();
            }
            "dust" => {
                c.dust = !c.dust;
                // выключили и включили — сравниваем заново, уже с чистым радиатором
                s.dust = Dust::default();
                Dust::forget();
            }
            "autostart" => {
                s.autostart = !s.autostart;
                switch_task(false, s.autostart);
            }
            "before-login" => {
                s.before_login = !s.before_login;
                switch_task(true, s.before_login);
            }
            "close-to-tray" => c.close_to_tray = !c.close_to_tray,
            "digits" => c.tray_digits = !c.tray_digits,
            "keep" => {
                c.keep = !c.keep;
                self.engine.send(engine::Cmd::Keep(c.keep));
            }
            "logging" => {
                s.log = match s.log.take() {
                    Some(_) => None,
                    None => Some(
                        setup::data_dir().join(t(&format!("Измерения {}.csv", &win::now_text()[..10]))),
                    ),
                }
            }
            _ => return,
        }
        s.save();
        drop(s);
        self.refresh_tray();
        self.redraw();
    }

    // --- Правила ---

    fn edit_rule(&self, row: i32, f: impl FnOnce(&mut State, RuleKind)) {
        {
            let mut s = self.state.borrow_mut();
            let rows = rule_rows(&s, rules::on_battery().is_some());
            let Some((kind, _)) = rows.into_iter().nth(row as usize) else {
                return;
            };
            f(&mut s, kind);
            s.save();
        }
        self.set_hotkeys();
        self.show_rules();
    }

    fn follow_rules(&self) {
        let mut s = self.state.borrow_mut();
        let s = &mut *s;
        // правила живут в расширенном интерфейсе: в простом их не увидеть и не выключить
        if s.cfg.presets.is_empty() || !s.cfg.extended {
            return;
        }
        let r = &s.cfg.rules;
        let running = if r.apps.iter().any(|a| a.on) {
            rules::running()
        } else {
            Vec::new()
        };
        let now = rules::Now {
            at: Instant::now(),
            temp: s.last.temp,
            on_battery: rules::on_battery(),
            running: &running,
        };
        if s.auto.should_warn(r, &now) {
            let t = s.last.temp.unwrap_or(0.0);
            shell::notify(
                "Процессор горячий",
                &format!("{t:.0} °C. Проверьте вентилятор или включите профиль потише."),
            );
        }
        // смена профиля посреди проверки напряжения или подбора их бы испортила
        if s.voltage_test && s.test.is_some() || s.tune.is_some() {
            return;
        }
        let Some(to) = s.auto.step(r, s.cfg.active, &now) else {
            return;
        };
        s.cfg.active = to;
        let name = s.active().map_or("заводские лимиты", |p| &p.name);
        win::log(&format!("правило включило: {name}"));
        s.stop_test();
        s.save();
        self.engine.send(engine::Cmd::Apply(s.held()));
    }

    // --- Измерения ---

    fn on_event(&self, e: Event) {
        match e {
            Event::Ready { info, online } => {
                let mut s = self.state.borrow_mut();
                (s.info, s.online) = (info, online);
                if online {
                    s.offline.clear();
                    // настоящие профили вместо временных; выбранный номер остаётся
                    if std::mem::take(&mut s.temporary) {
                        s.cfg.presets.clear();
                    }
                    let info = s.info.clone();
                    if s.cfg.fit(&info) {
                        s.save();
                    }
                    drop(s);
                    self.apply();
                }
            }
            Event::Offline(why) => {
                let mut s = self.state.borrow_mut();
                (s.online, s.offline) = (false, why);
                if s.cfg.presets.is_empty() {
                    s.cfg.presets = presets::defaults(&s.info);
                    s.temporary = true;
                    drop(s);
                    self.apply();
                }
            }
            Event::Errors(mut list) => {
                // процессор отказался — снимаем значение, чтобы не просить о нём снова и снова
                let count = list.len();
                list.retain(|e| !e.ends_with(amd::REFUSED));
                if list.len() < count {
                    self.change(|p, _| p.curve = None);
                    self.state.borrow_mut().no_curve = true;
                }
                let list: Vec<String> = list.iter().map(|e| t(e)).collect();
                self.state.borrow_mut().notice =
                    (!list.is_empty()).then(|| (list.join(". "), true));
            }
            Event::NoCurve => self.state.borrow_mut().no_curve = true,
            Event::Sample(x) => self.on_sample(x),
        }
        self.refresh_tray();
        self.redraw();
    }

    fn on_sample(&self, x: Sample) {
        let point = Point {
            at: Instant::now(),
            temp: x.temp,
            watts: x.watts,
            mhz: x.mhz,
            reason: x.reason,
        };
        let (mut spoiled, mut next) = (false, false);
        {
            let mut s = self.state.borrow_mut();
            let s = &mut *s;
            s.history.push(point);
            if s.cfg.extended && s.cfg.dust {
                if let Some(rise) = s.dust.sample(x.temp, x.watts, s.info.tdp) {
                    shell::notify(
                        "Пора почистить компьютер от пыли",
                        &format!("Процессор стал горячее на {rise:.0}° при той же мощности. Продуйте вентилятор и радиатор."),
                    );
                }
            }
            let trouble = s.tune.as_ref().and_then(|_| tune::trouble(s.online, rules::on_battery()));
            if let Some(why) = trouble {
                (s.tune, next) = (None, true);
                s.tune_note = why.into();
            }
            if let Some(tune) = &mut s.tune {
                match tune.sample(x.temp, x.watts, x.mhz) {
                    Progress::Going => {}
                    Progress::Next => next = true,
                    Progress::Done(r) => {
                        (s.tune, next) = (None, true);
                        match r {
                            Ok(c) => {
                                s.tuned = Some(c);
                                s.tune_note = tune::capped(&s.cfg.presets);
                            }
                            Err(e) => s.tune_note = e.into(),
                        }
                    }
                }
            }
            if let Some(path) = s.log.clone() {
                let name = t(s.active().map_or("", |p| &p.name));
                let line = history::csv_line(
                    &win::now_text(),
                    &point,
                    x.load,
                    &name,
                    &t(explain::name(x.reason)),
                );
                if let Err(e) = append(&path, &line) {
                    s.log = None;
                    s.notice = Some((format!("Журнал измерений остановлен: {e}"), true));
                }
            }
            if let Some(done) = s
                .test
                .as_mut()
                .and_then(|t| t.sample(x.temp, x.watts, x.mhz))
            {
                spoiled = s.finish_test(done);
            }
            s.last = x;
        }
        if next {
            self.apply();
        }
        if spoiled {
            self.change(|p, _| p.factory_voltage());
        }
        self.follow_rules();
    }

    fn start_test(&self, voltage: bool) {
        self.flush();
        let mut s = self.state.borrow_mut();
        let name = s.active().map_or("Без профиля".into(), |p| p.name.clone());
        let length = Duration::from_secs(if voltage { 600 } else { 60 });
        // подбор держит свои лимиты: сначала вернуть профиль
        s.stop_test();
        s.test = Some(Test::start(name, length));
        s.voltage_test = voltage;
        s.test_note.clear();
        drop(s);
        self.apply();
        self.redraw();
    }

    // --- Подбор профилей ---

    fn start_tune(&self) {
        self.flush();
        {
            let mut s = self.state.borrow_mut();
            s.stop_test();
            let why = if !s.online || !s.info.watts {
                "Лимиты мощности на этом компьютере закрыты, подбирать нечего."
            } else if rules::on_battery() == Some(true) {
                "Подключите зарядку: от батареи процессор работает медленнее, и подбор ошибётся."
            } else {
                s.tune = Some(Tune::start(&s.info));
                ""
            };
            (s.tune_note, s.tuned) = (why.into(), None);
        }
        self.after_switch();
    }

    /// Предложение показано: записать его в профили или забыть.
    fn end_tune(&self, yes: bool) {
        {
            let mut s = self.state.borrow_mut();
            let Some(c) = s.tuned.take() else { return };
            s.tune_note = if yes {
                let info = s.info.clone();
                tune::apply(&mut s.cfg.presets, &c, &info);
                s.save();
                "Готово, новая мощность записана в профили.".into()
            } else {
                "Профили остались прежними.".into()
            };
        }
        self.after_switch();
        // новые ватты видны на карточках профилей
        if yes {
            self.open(Page::Main);
        }
    }

    // --- Отчёт об ошибке ---

    fn report(&self) {
        self.say("Собираю отчёт, это несколько секунд…", false);
        std::thread::spawn(|| {
            let r = report::make().and_then(|text| win::copy_text(&text));
            post(move |a| match r {
                Ok(()) => {
                    a.say("Отчёт скопирован. Вставьте его в описание на открывшейся странице GitHub или пришлите в чат.", false);
                    win::open(&format!("{}/issues/new", updater::PAGE));
                }
                Err(e) => a.say(&format!("Отчёт не собрался: {e}"), true),
            });
        });
    }

    pub fn refresh_tray(&self) {
        let s = self.state.borrow();
        let hot = s.last.reason == Reason::Temp;
        let look = match (s.cfg.tray_digits && s.cfg.extended, s.last.temp) {
            (true, Some(t)) => Look::Digits {
                temp: t.round() as u32,
                hot,
                light_taskbar: win::light_taskbar(),
            },
            _ => {
                let accent = s.active().map(|p| p.accent).filter(|_| s.online);
                Look::Chip {
                    accent,
                    level: (s.last.load / 20.0).round() as u8,
                    hot,
                }
            }
        };
        let name = t(s.active().map_or("профиль не выбран", |p| &p.name));
        let tip = format!(
            "RustyThrottle, {name}\n{}\n{}",
            numbers(&s.last),
            t(&status(&s).0)
        );
        shell::set_icon(look, tip);
    }

    // --- Обновление ---

    /// Проверка сама по себе (`by_hand` = false) на экране не видна и ручной не мешает.
    pub fn check_update(&self, by_hand: bool) {
        match self.state.borrow().update {
            Update::Installing { .. } => return,
            Update::Checking if by_hand => return,
            _ => {}
        }
        if by_hand {
            self.state.borrow_mut().update = Update::Checking;
            self.redraw();
        }
        std::thread::spawn(move || {
            let mut r = updater::latest();
            // сразу после входа в Windows сети ещё нет
            for _ in 0..4 {
                if by_hand || r.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(60));
                r = updater::latest();
            }
            post(move |a| a.on_release(r, by_hand));
        });
    }

    fn on_release(&self, r: Result<Option<Release>, String>, by_hand: bool) {
        {
            let mut s = self.state.borrow_mut();
            if matches!(s.update, Update::Installing { .. }) {
                return;
            }
            s.update = match r {
                Ok(Some(r)) if updater::is_newer(&r.version, env!("CARGO_PKG_VERSION")) => {
                    if s.cfg.told_version != r.version {
                        shell::notify(
                            &format!("Вышла версия {}", r.version),
                            "Откройте RustyThrottle, чтобы обновить.",
                        );
                        s.cfg.told_version = r.version.clone();
                        s.save();
                    }
                    s.release = Some(r);
                    Update::Available
                }
                Ok(_) => Update::Latest,
                Err(e) if by_hand => Update::Failed(e),
                Err(e) => {
                    win::log(&format!("обновления не проверились: {e}"));
                    return;
                }
            };
        }
        self.redraw();
    }

    pub fn install_update(&self) {
        let Some(release) = self.state.borrow().release.clone() else {
            return;
        };
        self.state.borrow_mut().update = Update::Installing {
            share: 0.0,
            step: 0,
        };
        if self.extended() {
            self.open(Page::Update);
        }
        self.redraw();
        let visible = self.visible.get();
        std::thread::spawn(move || {
            let tell = |share: f32, step| {
                post(move |a| {
                    a.state.borrow_mut().update = Update::Installing { share, step };
                    a.redraw();
                });
            };
            let percent = Cell::new(0);
            let progress = |share: f32| {
                let p = (share * 100.0) as u32;
                if percent.replace(p) != p {
                    tell(share, 0);
                }
            };
            let r = updater::install(&release, progress, || tell(1.0, 1)).and_then(|_| {
                tell(1.0, 2);
                updater::launch_new(!visible)
            });
            post(move |a| match r {
                // новая версия уже открыла окно и ждёт, когда мы выйдем; лимиты остаются как есть
                Ok(()) => a.quit(false),
                Err(e) => {
                    win::log(&format!("обновление не удалось: {e}"));
                    a.state.borrow_mut().update = Update::Failed(e);
                    a.redraw();
                }
            });
        });
    }
}

/// Общие для окна и всплывающего окна действия.
pub fn connect_common(g: &Ui) {
    g.on_pick(|i| {
        with(|a| a.choose(i as usize));
    });
    g.on_check_update(|| act(|a| a.check_update(true)));
    g.on_run_update(|| {
        with(|a| {
            // из окна у значка ход обновления не виден
            if popup::is_open() {
                a.show();
            }
            a.install_update();
        });
    });
    g.on_show_main(|| act(App::show));
    g.on_quit(|| act(App::leave));
}

/// Значок стороной 16 или 64 точки без растягивания: точка в точку при обычных масштабах экрана.
fn icon(side: f32, scale: f32) -> slint::Image {
    macro_rules! dots {
        ($size:literal) => {
            (
                $size,
                include_bytes!(concat!(env!("OUT_DIR"), "/icon-", $size, ".rgba")).as_slice(),
            )
        };
    }
    let all: [(u32, &[u8]); 8] = [
        dots!(16),
        dots!(20),
        dots!(24),
        dots!(32),
        dots!(64),
        dots!(80),
        dots!(96),
        dots!(128),
    ];
    let need = (side * scale).round() as u32;
    let (size, dots) = all.into_iter().find(|(s, _)| *s >= need).unwrap_or(all[7]);
    slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(dots, size, size))
}

fn append(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    if f.metadata()?.len() == 0 {
        // метка в начале, чтобы Excel понял кодировку
        write!(f, "\u{feff}{}\r\n", t(history::CSV_HEAD))?;
    }
    f.write_all(line.as_bytes())
}

impl State {
    /// Записать итог проверки. true — процессор ошибался, напряжение нужно вернуть.
    fn finish_test(&mut self, r: Outcome) -> bool {
        self.test = None;
        if r.errors > 0 {
            let lowered = self.active().is_some_and(Preset::lowers_voltage);
            self.test_note = if lowered {
                "Процессор ошибся в расчётах: напряжение слишком низкое. Вернул заводское.".into()
            } else {
                "Процессор ошибся в расчётах, хотя напряжение заводское. Проверьте охлаждение и память.".into()
            };
            return lowered;
        }
        if self.voltage_test {
            self.test_note = "10 минут без ошибок: такое напряжение процессору подходит.".into();
            return false;
        }
        self.test_note.clear();
        self.before = self.after.take();
        self.after = Some(r);
        false
    }
}

/// Включить или убрать задачу планировщика: при входе или до него (`early`). Отвечает он не сразу,
/// поэтому в стороне, а потом показываем, что вышло на самом деле.
fn switch_task(early: bool, on: bool) {
    std::thread::spawn(move || {
        let (task, failed) = if early {
            (setup::autostart::BOOT, "Запуск до входа не переключился")
        } else {
            (setup::autostart::LOGON, "Автозапуск не переключился")
        };
        let r = task.set(on);
        let now = task.enabled();
        post(move |a| {
            {
                let mut s = a.state.borrow_mut();
                let shown = if early { &mut s.before_login } else { &mut s.autostart };
                *shown = now;
            }
            match r {
                Err(e) => a.say(&format!("{failed}: {e}"), true),
                Ok(()) => a.redraw(),
            }
        });
    });
}

// --- Правка профиля ---

/// Поле профиля из ползунка. Пик не бывает ниже долгой мощности, поэтому они тянут друг друга.
fn edit(p: &mut Preset, i: &Info, field: &str, v: i32) {
    let v = v.max(0) as u32;
    match field {
        "pl1" => (p.pl1, p.pl2) = (v, p.pl2.max(v)),
        "pl2" => (p.pl1, p.pl2) = (p.pl1.min(v), v),
        "temp" => p.max_temp_c = v as u8,
        "freq" => p.freq_mhz = (v < freq_max(i)).then_some(v * 100),
        "boost" => p.freq_mhz = (v != 0).then_some(i.base_mhz),
        _ => {}
    }
}

/// Буст отключён: частота не выше базовой.
fn no_boost(p: &Preset, i: &Info) -> bool {
    p.freq_mhz.is_some_and(|f| f <= i.base_mhz)
}

/// Правый край ползунка частоты, сотни МГц: на шаг правее наибольшей — «любая».
pub fn freq_max(i: &Info) -> u32 {
    i.max_mhz.max(i.base_mhz).max(1000) / 100
}

fn draft(p: &Preset, i: &Info) -> ui::Draft {
    let p = presets::fitted(p, i);
    ui::Draft {
        name: t(&p.name).into(),
        accent: p.accent.into(),
        pl1: p.pl1 as i32,
        pl2: p.pl2 as i32,
        temp: p.max_temp_c.into(),
        hold: p.hold_temp,
        freq: p
            .freq_mhz
            .map_or(freq_max(i), |f| (f / 100).min(freq_max(i))) as i32,
        epp: epp_index(p.epp),
        no_boost: no_boost(&p, i),
    }
}

fn read_draft(p: &mut Preset, d: &ui::Draft, i: &Info) {
    // «Quiet» из «Тихий» — перевод, а не новое имя
    if d.name != t(&p.name) {
        p.name = d.name.to_string();
    }
    p.accent = d.accent as u8;
    (p.pl1, p.pl2) = (d.pl1 as u32, d.pl2 as u32);
    p.max_temp_c = d.temp as u8;
    p.hold_temp = d.hold;
    // точное значение вроде 4060 МГц не округляем, если ползунок не трогали
    if draft(p, i).freq != d.freq {
        edit(p, i, "freq", d.freq);
    }
    p.epp = epp_from(d.epp, p.epp);
}

/// «Как в Windows», «Плавный», «Баланс», «Отзывчивый».
fn epp_index(e: Option<u8>) -> i32 {
    match e {
        None => 0,
        Some(65..) => 1,
        Some(30..) => 2,
        Some(_) => 3,
    }
}

fn epp_from(index: i32, now: Option<u8>) -> Option<u8> {
    if epp_index(now) == index {
        return now;
    }
    [None, Some(80), Some(50), Some(10)]
        .get(index as usize)
        .copied()
        .flatten()
}

// --- Правила словами ---

#[derive(Clone, Copy, PartialEq, Debug)]
enum RuleKind {
    Power,
    App(usize),
    Hot,
    Warn,
    Hotkeys,
}

/// Предложения страницы «Автоматическая смена профиля». Подчёркнутые слова — значения, которые меняет щелчок.
fn rule_rows(s: &State, battery: bool) -> Vec<(RuleKind, ui::RuleRow)> {
    let r = &s.cfg.rules;
    let name = |i: usize| {
        t(s.cfg
            .presets
            .get(i)
            .map_or("профиль", |p| p.name.as_str()))
    };
    let row = |pieces: Vec<(String, i32)>, on, removable| ui::RuleRow {
        pieces: ModelRc::new(VecModel::from_iter(pieces.into_iter().map(
            |(text, link)| ui::Piece {
                text: text.into(),
                link,
            },
        ))),
        on,
        removable,
    };
    let say = |s: &str| (t(s), -1);
    let mut v = Vec::new();
    if battery {
        let p = vec![
            say("От батареи включать "),
            (name(r.on_battery), 0),
            say(", от сети "),
            (name(r.on_ac), 1),
        ];
        v.push((RuleKind::Power, row(p, r.power, false)));
    }
    for (i, a) in r.apps.iter().enumerate() {
        let title: String = a.title.chars().take(24).collect();
        let p = vec![
            say(&format!("Пока работает {title}, включать ")),
            (name(a.preset), 0),
        ];
        v.push((RuleKind::App(i), row(p, a.on, true)));
    }
    let hot = vec![
        say("Если горячее "),
        (format!("{}°", r.hot_temp), 0),
        say(" дольше "),
        (t(&format!("{} секунд", r.hot_secs)), 1),
        say(", включить "),
        (name(r.hot_preset), 2),
    ];
    v.push((RuleKind::Hot, row(hot, r.hot, false)));
    let warn = vec![
        say("Предупредить, если горячее "),
        (format!("{}°", r.warn_temp), 0),
    ];
    v.push((RuleKind::Warn, row(warn, r.warn, false)));
    v.push((
        RuleKind::Hotkeys,
        row(
            vec![say("Переключать профили клавишами Ctrl+Alt+1, 2 и 3")],
            r.hotkeys,
            false,
        ),
    ));
    v
}

fn toggle_rule(s: &mut State, kind: RuleKind) {
    let r = &mut s.cfg.rules;
    let on = match kind {
        RuleKind::Power => &mut r.power,
        RuleKind::App(i) => &mut r.apps[i].on,
        RuleKind::Hot => &mut r.hot,
        RuleKind::Warn => &mut r.warn,
        RuleKind::Hotkeys => &mut r.hotkeys,
    };
    *on = !*on;
}

/// Щелчок по подчёркнутому слову: следующее значение по кругу.
fn turn(s: &mut State, kind: RuleKind, link: i32) {
    fn next<T: PartialOrd + Copy>(v: &mut T, list: &[T]) {
        *v = list.iter().copied().find(|x| *x > *v).unwrap_or(list[0]);
    }
    let top = if s.info.temp_max > 0 {
        s.info.temp_max
    } else {
        100
    };
    let temps: Vec<u8> = (70..=top).step_by(5).collect();
    let r = &mut s.cfg.rules;
    let preset = |p: &mut usize| *p = (*p + 1) % 3;
    match (kind, link) {
        (RuleKind::Power, 0) => preset(&mut r.on_battery),
        (RuleKind::Power, _) => preset(&mut r.on_ac),
        (RuleKind::App(i), _) => preset(&mut r.apps[i].preset),
        (RuleKind::Hot, 0) => next(&mut r.hot_temp, &temps),
        (RuleKind::Hot, 1) => next(&mut r.hot_secs, &[10, 30, 60, 120]),
        (RuleKind::Hot, _) => preset(&mut r.hot_preset),
        (RuleKind::Warn, _) => next(&mut r.warn_temp, &temps),
        (RuleKind::Hotkeys, _) => {}
    }
}

// --- Рисование ---

/// Плашка наверху: слова и цвет (0 спокойно, 1 работает лимит, 2 нагрев, 3 беда, 4 ничего не выбрано).
fn status(s: &State) -> (String, i32) {
    if !s.online {
        return if s.offline.is_empty() {
            ("Определяю процессор".into(), 4)
        } else {
            ("Драйвер не отвечает".into(), 3)
        };
    }
    if s.active().is_none() {
        return ("Профиль не выбран".into(), 4);
    }
    let kind = match s.last.reason {
        Reason::Nothing => 0,
        Reason::Long | Reason::Peak | Reason::Freq => 1,
        Reason::Temp | Reason::Board => 2,
    };
    (explain::short(s.last.reason, &s.last.limit), kind)
}

fn numbers(x: &Sample) -> String {
    let mut v = Vec::new();
    v.extend(x.temp.map(|t| format!("{t:.0} °C")));
    v.extend(x.watts.map(|w| t(&format!("{w:.0} Вт"))));
    if x.mhz > 0 {
        v.push(ghz(x.mhz));
    }
    v.join(", ")
}

/// «3,8 ГГц» на языке окна.
fn ghz(mhz: u32) -> String {
    t(&format!("{} ГГц", presets::ghz(mhz)))
}

/// Обновить строки на месте: пересозданные теряют нажатие и выделение.
fn sync<T: Clone + PartialEq + 'static>(
    now: ModelRc<T>,
    rows: Vec<T>,
    set: impl FnOnce(ModelRc<T>),
) {
    match now.as_any().downcast_ref::<VecModel<T>>() {
        Some(m) if m.row_count() == rows.len() => {
            for (i, r) in rows.into_iter().enumerate() {
                if m.row_data(i).as_ref() != Some(&r) {
                    m.set_row_data(i, r);
                }
            }
        }
        _ => set(ModelRc::new(VecModel::from(rows))),
    }
}

/// Температура, мощность и загрузка: сколько до предела и насколько это много.
fn gauges(s: &State) -> [ui::Gauge; 3] {
    let gauge = |limit: String, share: f32, level| ui::Gauge {
        limit: t(&limit).into(),
        share,
        level,
    };
    let level = |v: f32, much: f32, full: f32| i32::from(v >= much) + i32::from(v >= full);
    let x = &s.last;
    let temp = x.temp.map(|t| {
        let top = x.limit.temp.or(Some(s.info.temp_max)).filter(|v| *v > 0);
        gauge(
            top.map_or(String::new(), |v| format!("до {v} °C")),
            t / f32::from(top.unwrap_or(100)),
            // по округлённому: рядом с «66 °C» цвет уже тёплый
            level(t.round(), 66.0, 81.0),
        )
    });
    let watts = x.watts.map(|w| {
        let top = x.limit.pl1.or(Some(s.info.tdp)).filter(|v| *v > 0);
        let share = top.map_or(0.0, |v| w / v as f32);
        gauge(
            top.map_or(String::new(), |v| format!("до {v} Вт")),
            share,
            level(share, 0.7, 0.95),
        )
    });
    let load = (x.mhz > 0).then(|| {
        gauge(
            format!("загрузка {:.0} %", x.load),
            x.load / 100.0,
            level(x.load, 60.0, 90.0),
        )
    });
    [temp, watts, load].map(Option::unwrap_or_default)
}

pub fn fill(g: &Ui, s: &State) {
    let (x, i) = (&s.last, &s.info);
    let dash = || "—".to_string();
    g.set_temp(x.temp.map_or_else(dash, |t| format!("{t:.0} °C")).into());
    g.set_watts(
        x.watts
            .map_or_else(dash, |w| t(&format!("{w:.0} Вт")))
            .into(),
    );
    g.set_mhz(
        if x.mhz > 0 {
            ghz(x.mhz)
        } else {
            dash()
        }
        .into(),
    );
    let [temp, watts, load] = gauges(s);
    g.set_temp_gauge(temp);
    g.set_watts_gauge(watts);
    g.set_load_gauge(load);
    let (text, kind) = status(s);
    g.set_status(t(&text).into());
    g.set_status_kind(kind);
    g.set_cpu(
        if i.tdp > 0 {
            t(&format!("{}, {} Вт", i.cpu, i.tdp))
        } else {
            i.cpu.clone()
        }
        .into(),
    );

    let cards = s.cfg.presets.iter().map(|p| ui::PresetCard {
        name: t(&p.name).into(),
        sub: presets::subtitle(p, i).into(),
        accent: p.accent.into(),
    });
    sync(g.get_presets(), cards.collect(), |m| g.set_presets(m));
    g.set_active(
        s.cfg
            .active
            .filter(|a| *a < s.cfg.presets.len())
            .map_or(-1, |a| a as i32),
    );
    g.set_holds(s.active().is_some());
    if let Some(p) = s.active() {
        g.set_accent(p.accent.into());
        g.set_live(draft(p, i));
        g.set_voltage(p.voltage_mv.map_or(0, |v| -i32::from(v)));
        g.set_curve(p.curve.map_or(0, |v| -i32::from(v)));
    }

    g.set_amd(i.amd);
    g.set_has_boost(i.max_mhz > i.base_mhz && i.base_mhz > 0);
    g.set_base(ghz(i.base_mhz).into());
    g.set_has_watts(i.watts);
    g.set_has_temp(i.temp);
    g.set_has_voltage(i.voltage);
    g.set_curve_max(i.curve.into());
    g.set_curve_refused(s.no_curve);
    g.set_has_core_temps(i.core_temps);
    g.set_pl_min(i.pl_min as i32);
    g.set_pl_max(i.pl_max as i32);
    g.set_temp_min(i.temp_min.into());
    g.set_temp_max(i.temp_max.into());
    g.set_freq_min((presets::freq_min(i) / 100) as i32);
    g.set_freq_max(freq_max(i) as i32);
    let note = match (s.online, s.offline.as_str()) {
        (true, _) => t(&i.note),
        (false, "") => String::new(),
        (false, why) => t(&format!("{why}. Пока доступны только частота и характер работы. Программа пробует снова сама."))
    };
    g.set_note(note.into());

    g.set_autostart(s.autostart);
    g.set_before_login(s.before_login);
    g.set_dust(s.cfg.dust);
    g.set_dust_hint(t(&dust_hint(s)).into());
    g.set_english(lang::english());
    g.set_close_to_tray(s.cfg.close_to_tray);
    g.set_keep(s.cfg.keep);
    g.set_digits(s.cfg.tray_digits);
    g.set_logging(s.log.is_some());
    let (notice, bad) = s.notice.clone().unwrap_or_default();
    g.set_notice(t(&notice).into());
    g.set_notice_bad(bad);

    match g.get_page() {
        Page::Cores => fill_cores(g, s),
        Page::Voltage => fill_test(g, s),
        Page::Update | Page::Program | Page::Main => fill_update(g, s),
        _ => {}
    }
}

fn fill_cores(g: &Ui, s: &State) {
    match g.get_tab() {
        0 => {
            let rows = s.last.cores.iter().map(|c| ui::CoreRow {
                share: c.load / 100.0,
                load: format!("{:.0} %", c.load).into(),
                mhz: ghz(c.mhz).into(),
                sleep: format!("{:.0} %", c.sleep).into(),
                temp: c.temp.map_or("—".into(), |t| format!("{t}°")).into(),
            });
            let rows: Vec<_> = rows.collect();
            // между открытием страницы и первым измерением таблица не должна пропадать
            if !rows.is_empty() {
                sync(g.get_cores(), rows, |m| g.set_cores(m));
            }
            let mut reasons = vec![Reason::Long, Reason::Peak, Reason::Temp, Reason::Freq];
            if !s.info.amd {
                reasons.push(Reason::Board);
            }
            reasons.push(Reason::Nothing);
            let rows = reasons.into_iter().map(|r| {
                let share = s.history.share(r);
                ui::ReasonRow {
                    name: t(explain::name(r)).into(),
                    share,
                    text: format!("{:.0} %", share * 100.0).into(),
                }
            });
            sync(g.get_reasons(), rows.collect(), |m| g.set_reasons(m));
            g.set_reason(explain::full(s.last.reason, &s.last.limit).into());
        }
        1 => {
            sync(g.get_charts(), charts(s), |m| g.set_charts(m));
        }
        2 => fill_test(g, s),
        _ => fill_tune(g, s),
    }
}

/// Что сейчас с напоминанием о пыли.
fn dust_hint(s: &State) -> String {
    match s.dust.collected() {
        _ if !s.cfg.dust => "Скажет, когда радиатор забьётся и процессор станет греться сильнее".into(),
        n if n < dust::BASE => format!("Запоминаю обычный нагрев: {n} из {} дней", dust::BASE),
        _ => "Слежу за нагревом".into(),
    }
}

fn fill_tune(g: &Ui, s: &State) {
    g.set_tune_share(s.tune.as_ref().map_or(-1.0, Tune::share));
    let note = match &s.tune {
        Some(tune) => {
            let (n, all, left) = tune.stage();
            let left = left.as_secs();
            format!(
                "Шаг {n} из {all}: пробую {} Вт. Осталось не больше {}:{:02}.",
                tune.limit(),
                left / 60,
                left % 60
            )
        }
        None => s.tune_note.clone(),
    };
    g.set_tune_note(t(&note).into());
    let rows = s.tuned.iter().flatten().zip(&s.cfg.presets);
    let rows = rows.map(|(c, p)| ui::TuneRow {
        name: t(&p.name).into(),
        was: t(&format!("{} Вт", p.pl1)).into(),
        will: t(&format!("{} Вт", c.watts)).into(),
        speed: format!("{:.0} %", c.speed * 100.0).into(),
        temp: format!("{:.0} °C", c.temp).into(),
    });
    sync(g.get_tuned(), rows.collect(), |m| g.set_tuned(m));
}

fn charts(s: &State) -> Vec<ui::ChartRow> {
    let now = Instant::now();
    // верх шкалы — предел процессора, а если измеренное выше, то круглое число над ним
    let above = |limit: f32, top: Option<f32>, step: f32| {
        limit.max((top.unwrap_or(0.0) / step).ceil() * step)
    };
    let (h, i, x) = (&s.history, &s.info, &s.last);
    let temp_top = above(i.temp_max.max(90).into(), h.top(now, |p| p.temp), 5.0);
    let watt_top = above(
        s.active().map_or(30.0, |p| p.pl2 as f32),
        h.top(now, |p| p.watts),
        5.0,
    );
    let ghz_top = above(1.0, h.top(now, |p| Some(p.mhz as f32 / 1000.0)), 1.0);
    vec![
        ui::ChartRow {
            name: t("Температура").into(),
            now: x
                .temp
                .map_or(String::new(), |t| format!("{t:.0} °C"))
                .into(),
            top: format!("{temp_top:.0}°").into(),
            bottom: "20°".into(),
            line: h.line(now, (20.0, temp_top), |p| p.temp).into(),
        },
        ui::ChartRow {
            name: t("Мощность").into(),
            now: x
                .watts
                .map_or(String::new(), |w| t(&format!("{w:.0} Вт")))
                .into(),
            top: t(&format!("{watt_top:.0} Вт")).into(),
            bottom: "0".into(),
            line: h.line(now, (0.0, watt_top), |p| p.watts).into(),
        },
        ui::ChartRow {
            name: t("Частота").into(),
            now: ghz(x.mhz).into(),
            top: t(&format!("{ghz_top:.0} ГГц")).into(),
            bottom: "0".into(),
            line: h
                .line(now, (0.0, ghz_top), |p| Some(p.mhz as f32 / 1000.0))
                .into(),
        },
    ]
}

fn fill_test(g: &Ui, s: &State) {
    let (b, a) = (s.before.as_ref(), s.after.as_ref());
    let cell =
        |o: Option<&Outcome>, f: &dyn Fn(&Outcome) -> String| o.map_or("—".to_string(), f).into();
    let speed = |o: &Outcome| format!("{:.0}", o.speed * 10.0);
    let faster = |o: &Outcome| match b {
        Some(b) if b.speed > 0.0 => {
            let d = (o.speed / b.speed - 1.0) * 100.0;
            format!(
                "{} ({}{:.0} %)",
                speed(o),
                if d < 0.0 { "−" } else { "+" },
                d.abs()
            )
        }
        _ => speed(o),
    };
    let row = |name: &str, f: &dyn Fn(&Outcome) -> String| ui::TestRow {
        name: t(name).into(),
        before: cell(b, f),
        after: cell(a, f),
    };
    let mut rows = vec![
        row("Профиль", &|o| t(&o.preset)),
        row("Скорость", &speed),
    ];
    rows[1].after = cell(a, &faster);
    rows.push(row("Температура", &|o| {
        format!("{:.0} °C", o.temp)
    }));
    rows.push(row("Мощность", &|o| t(&format!("{:.0} Вт", o.watts))));
    rows.push(row("Частота", &|o| ghz(o.mhz as u32)));
    sync(g.get_test(), rows, |m| g.set_test(m));
    g.set_test_share(s.test.as_ref().map_or(-1.0, |t| t.progress()));
    let note = match &s.test {
        Some(t) => {
            let left = t.left().as_secs();
            format!(
                "Осталось {}:{:02}. Компьютером можно пользоваться, но результат будет ниже.",
                left / 60,
                left % 60
            )
        }
        None => s.test_note.clone(),
    };
    g.set_test_note(t(&note).into());
}

fn fill_update(g: &Ui, s: &State) {
    let version = s.release.as_ref().map_or("", |r| &r.version);
    g.set_update_version(version.into());
    let (state, text, share, step) = match &s.update {
        Update::Unknown => (0, "", 0.0, 0),
        Update::Checking => (1, "", 0.0, 0),
        Update::Latest => (2, "", 0.0, 0),
        Update::Available => (3, "", 0.0, 0),
        Update::Installing { share, step } => (4, "", *share, *step),
        Update::Failed(e) => (5, e.as_str(), 0.0, 9),
    };
    g.set_update_state(state);
    g.set_update_text(t(text).into());
    g.set_update_share(share);
    if state == 4 {
        let names = [
            "Скачиваю",
            "Проверяю контрольную сумму и ставлю на место",
            "Запускаю новую версию",
        ];
        let rows = names.iter().enumerate().map(|(i, n)| ui::StepRow {
            text: t(n).into(),
            state: match i.cmp(&step) {
                std::cmp::Ordering::Less => 2,
                std::cmp::Ordering::Equal => 1,
                std::cmp::Ordering::Greater => 0,
            },
        });
        sync(g.get_steps(), rows.collect(), |m| g.set_steps(m));
    } else if state == 5 {
        // шаг, на котором остановились, помечаем крестиком
        let m = g.get_steps();
        for i in 0..m.row_count() {
            if let Some(mut r) = m.row_data(i).filter(|r| r.state == 1) {
                r.state = 3;
                m.set_row_data(i, r);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::cores::Core;

    pub fn sample_state() -> State {
        let info = Info {
            cpu: "AMD Ryzen 7 8745HS".into(),
            ..crate::presets::tests::ryzen()
        };
        let mut cfg = Config::default();
        cfg.fit(&info);
        cfg.active = Some(1);
        cfg.rules.power = true;
        cfg.rules.apps = vec![AppRule {
            exe: "blender.exe".into(),
            title: "Blender".into(),
            preset: 2,
            on: true,
        }];
        let mut s = State::new(cfg);
        (s.info, s.online, s.autostart) = (info, true, true);
        let t0 = Instant::now() - Duration::from_secs(620);
        for n in 0..310u64 {
            let k = n as f32;
            let wave = (k / 23.0).sin() * 0.5 + (k / 7.0).sin() * 0.2;
            let busy = if (90..220).contains(&n) { 1.0 } else { 0.25 };
            let reason = if busy == 1.0 && n % 9 != 0 {
                Reason::Long
            } else {
                Reason::Nothing
            };
            s.history.push(Point {
                at: t0 + Duration::from_secs(2 * n),
                temp: Some(48.0 + 26.0 * busy + 5.0 * wave),
                watts: Some(6.0 + 27.0 * busy + 3.0 * wave),
                mhz: (2200.0 + 1900.0 * busy + 300.0 * wave) as u32,
                reason,
            });
        }
        let core = |load: f32, mhz| Core {
            load,
            mhz,
            sleep: (100.0 - load) * 0.9,
            temp: None,
        };
        s.last = Sample {
            temp: Some(70.4),
            watts: Some(19.8),
            mhz: 3480,
            load: 42.0,
            reason: Reason::Long,
            limit: explain::Limit {
                pl1: Some(35),
                pl2: Some(45),
                temp: Some(85),
                freq_mhz: None,
                refused: false,
            },
            cores: vec![
                core(61.0, 4120),
                core(16.0, 2710),
                core(52.0, 3830),
                core(45.0, 3620),
                core(20.0, 2840),
                core(64.0, 4210),
                core(23.0, 2920),
                core(40.0, 3410),
            ],
        };
        let out = |preset: &str, speed, temp, watts, mhz| Outcome {
            preset: preset.into(),
            speed,
            temp,
            watts,
            mhz,
            errors: 0,
        };
        s.before = Some(out("Тихий", 485.2, 64.0, 30.0, 3700.0));
        s.after = Some(out("Турбо", 562.9, 85.0, 48.0, 4200.0));
        s
    }

    #[test]
    fn sliders_pull_each_other() {
        let i = crate::presets::tests::ryzen();
        let mut p = presets::defaults(&i).remove(1);
        edit(&mut p, &i, "pl1", 50);
        assert_eq!((p.pl1, p.pl2), (50, 50));
        edit(&mut p, &i, "pl2", 20);
        assert_eq!((p.pl1, p.pl2), (20, 20));
        edit(&mut p, &i, "freq", 41);
        assert_eq!(p.freq_mhz, Some(4100));
        edit(&mut p, &i, "freq", 49);
        assert_eq!(p.freq_mhz, None, "правый край — любая");
        assert!(!no_boost(&p, &i));
        edit(&mut p, &i, "boost", 1);
        assert_eq!(p.freq_mhz, Some(i.base_mhz));
        assert!(no_boost(&p, &i) && presets::windows(&p, &i, false).no_boost);
        edit(&mut p, &i, "boost", 0);
        assert_eq!(p.freq_mhz, None);
    }

    #[test]
    fn gauges_show_how_busy_the_cpu_is() {
        let mut s = sample_state();
        let levels = |s: &State| gauges(s).map(|g| g.level);
        (s.last.temp, s.last.watts, s.last.load) = (Some(45.0), Some(8.0), 12.0);
        assert_eq!(levels(&s), [0, 0, 0]);
        (s.last.temp, s.last.watts, s.last.load) = (Some(70.0), Some(28.0), 75.0);
        assert_eq!(levels(&s), [1, 1, 1]);
        (s.last.temp, s.last.watts, s.last.load) = (Some(85.0), Some(35.0), 100.0);
        assert_eq!(levels(&s), [2, 2, 2]);
        assert_eq!(gauges(&s)[1].limit, "до 35 Вт");
        // датчиков нет: ни подписи, ни полоски
        (s.last.temp, s.last.watts, s.last.mhz) = (None, None, 0);
        assert_eq!(gauges(&s), <[ui::Gauge; 3]>::default());
    }

    #[test]
    fn untouched_draft_changes_nothing() {
        let i = crate::presets::tests::ryzen();
        for mut p in presets::defaults(&i) {
            p.freq_mhz = p.freq_mhz.map(|_| 4060);
            let mut q = p.clone();
            read_draft(&mut q, &draft(&p, &i), &i);
            assert_eq!(p, q);
        }
        assert_eq!(epp_from(1, Some(75)), Some(75));
        assert_eq!(epp_from(3, Some(75)), Some(10));
        assert_eq!(epp_from(0, Some(75)), None);
    }

    #[test]
    fn rules_turn_in_circles() {
        let mut s = sample_state();
        let kinds: Vec<_> = rule_rows(&s, true).into_iter().map(|r| r.0).collect();
        assert_eq!(
            kinds,
            [
                RuleKind::Power,
                RuleKind::App(0),
                RuleKind::Hot,
                RuleKind::Warn,
                RuleKind::Hotkeys
            ]
        );
        assert_eq!(
            rule_rows(&s, false).len(),
            4,
            "без батареи нет и правила про неё"
        );
        for _ in 0..3 {
            turn(&mut s, RuleKind::App(0), 0);
        }
        assert_eq!(s.cfg.rules.apps[0].preset, 2);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..12 {
            turn(&mut s, RuleKind::Hot, 0);
            seen.insert(s.cfg.rules.hot_temp);
        }
        assert_eq!(
            seen.into_iter().collect::<Vec<_>>(),
            [70, 75, 80, 85, 90, 95]
        );
        toggle_rule(&mut s, RuleKind::Hot);
        assert!(s.cfg.rules.hot);
    }

    #[test]
    fn failed_voltage_test_asks_for_factory_voltage() {
        let mut s = sample_state();
        s.voltage_test = true;
        let bad = Outcome {
            errors: 1,
            ..Default::default()
        };
        assert!(!s.finish_test(bad.clone()), "напряжение и так заводское");
        s.cfg.presets[1].voltage_mv = Some(-90);
        assert!(s.finish_test(bad));
        assert!(!s.finish_test(Outcome::default()));
        assert!(s.test_note.contains("без ошибок"));
        s.test = Some(Test::start("Баланс".into(), Duration::from_secs(60)));
        s.stop_test();
        assert!(s.test.is_none() && s.test_note.contains("изменился"));
    }

    /// Приложение без Windows: окна в памяти, рабочего потока нет, настройки на диск не пишутся.
    fn app(extended: bool) -> std::rc::Rc<App> {
        crate::test_ui::init();
        let mut state = sample_state();
        (state.cfg.extended, state.read_only) = (extended, true);
        let app = std::rc::Rc::new(App {
            window: MainWindow::new().unwrap(),
            classic: ClassicWindow::new().unwrap(),
            engine: Engine::idle(),
            state: RefCell::new(state),
            settle: Timer::default(),
            visible: Cell::new(true),
            editing: Cell::new(0),
            told: RefCell::default(),
            _timers: Default::default(),
        });
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));
        app.connect();
        app.redraw();
        app
    }

    #[test]
    fn temporary_rule_ends_with_the_extended_look() {
        let app = app(true);
        let running = ["blender.exe".to_string()];
        {
            let mut s = app.state.borrow_mut();
            let s = &mut *s;
            s.cfg.rules.apps = vec![crate::config::AppRule {
                exe: running[0].clone(),
                title: "Blender".into(),
                preset: 2,
                on: true,
            }];
            let now = rules::Now {
                at: Instant::now(),
                temp: None,
                on_battery: None,
                running: &running,
            };
            s.cfg.active = s.auto.step(&s.cfg.rules, s.cfg.active, &now).unwrap();
            assert_eq!(s.cfg.active, Some(2));
        }
        app.switch_look();
        let s = app.state.borrow();
        assert_eq!(s.cfg.active, Some(1), "вернулся профиль до правила");
        // ползунки двигают уже без правил: после перезапуска останется то, что выбрали
        assert_eq!(s.auto.lasting(None), None);
    }

    #[test]
    fn simple_window_shows_what_is_really_held() {
        let app = app(false);
        for _ in 0..2 {
            app.classic.set_pl2_watts(20.0);
            app.classic.invoke_apply_settings();
            let held = app.state.borrow().active().unwrap().pl2;
            assert_eq!((held, app.classic.get_pl2_watts()), (35, 35.0));
        }
    }

    #[test]
    fn extended_switch_is_off_after_coming_back() {
        let app = app(false);
        // щелчок сам переключает галочку, потом окно прячется
        app.classic.set_extended(true);
        app.classic.invoke_toggle_extended();
        app.switch_look();
        app.switch_look();
        assert!(!app.state.borrow().cfg.extended && !app.classic.get_extended());
    }

    #[test]
    fn simple_window_tells_about_trouble_once() {
        let app = app(false);
        app.on_event(Event::Errors(vec!["лимит не записался".into()]));
        assert_eq!(*app.told.borrow(), "лимит не записался");
        app.choose(0);
        assert!(app.state.borrow().notice.is_none() && app.told.borrow().is_empty());
        let app = self::app(true);
        app.on_event(Event::Errors(vec!["лимит не записался".into()]));
        assert!(app.told.borrow().is_empty(), "там сообщение видно и так");
    }

    /// Стоячий кружок похож на зависшую программу.
    #[test]
    fn update_circle_turns_while_working() {
        crate::test_ui::init();
        let mut s = sample_state();
        let w = MainWindow::new().unwrap();
        let g = w.global::<Ui>();
        let file = std::env::temp_dir().join(format!("rt-circle-{}.ppm", std::process::id()));
        let shot = || {
            crate::test_ui::save(file.to_str().unwrap(), 600, HEIGHT as u32);
            std::fs::read(&file).unwrap()
        };
        w.show().unwrap();
        g.set_page(Page::Update);
        for (update, turns) in [
            (Update::Installing { share: 0.4, step: 0 }, true),
            (Update::Installing { share: 1.0, step: 2 }, true),
            (Update::Failed("нет связи".into()), false),
        ] {
            s.update = update;
            fill(&g, &s);
            shot();
            // полоска доезжает до места, дальше меняется только кружок
            std::thread::sleep(Duration::from_millis(400));
            let first = shot();
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(first != shot(), turns);
        }
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn tuning_stops_without_the_driver() {
        let app = app(true);
        {
            let mut s = app.state.borrow_mut();
            s.tune = Some(Tune::start(&s.info));
        }
        app.on_event(Event::Offline("драйвер пропал".into()));
        app.on_event(Event::Sample(Sample::default()));
        let s = app.state.borrow();
        assert!(s.tune.is_none() && s.tuned.is_none());
        assert!(s.tune_note.contains("драйвер"), "{}", s.tune_note);
    }

    #[test]
    fn saved_tuning_opens_the_main_page() {
        let app = app(true);
        let g = app.window.global::<Ui>();
        for (yes, page) in [(false, Page::Cores), (true, Page::Main)] {
            let choice = |watts| Choice {
                watts,
                temp: 60.0,
                speed: 0.9,
            };
            app.open(Page::Cores);
            app.state.borrow_mut().tuned = Some([choice(21), choice(31), choice(41)]);
            g.invoke_end_tune(yes);
            assert_eq!(g.get_page(), page);
        }
        assert_eq!(app.state.borrow().cfg.presets[0].pl1, 21);
    }

    /// Все страницы программным рендером без окон: `cargo test screens -- --ignored` → target/screens/*.ppm.
    #[test]
    #[ignore]
    fn screens() {
        crate::test_ui::init();
        // RT_LANG=en — те же картинки по-английски, в соседнюю папку
        let mut dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/screens").to_string();
        if std::env::var("RT_LANG").is_ok_and(|l| l == "en") {
            lang::set("en");
            dir += "-en";
        }
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = sample_state();
        s.info.curve = 30;
        s.cfg.presets[1].curve = Some(-10);
        s.cfg.dust = true;
        let choice = |watts, temp, speed| Choice { watts, temp, speed };
        s.tuned = Some([
            choice(20, 58.0, 0.76),
            choice(32, 71.0, 0.91),
            choice(45, 84.0, 1.0),
        ]);
        s.tune_note = tune::capped(&s.cfg.presets);
        let w = MainWindow::new().unwrap();
        lang::select_ui();
        let g = w.global::<Ui>();
        g.set_version(env!("CARGO_PKG_VERSION").into());
        g.set_icon(icon(64.0, 2.0));
        g.set_small_icon(icon(16.0, 2.0));
        let rows = rule_rows(&s, true).into_iter().map(|r| r.1);
        g.set_rules(ModelRc::new(VecModel::from_iter(rows)));
        let apps = [
            ("Blender", "blender.exe"),
            ("Chrome", "chrome.exe"),
            ("Telegram", "telegram.exe"),
        ];
        let apps = apps.map(|(t, e)| ui::AppRow {
            title: t.into(),
            exe: e.into(),
        });
        g.set_apps(ModelRc::new(VecModel::from_iter(apps)));
        g.set_draft(draft(s.active().unwrap(), &s.info));
        let height = HEIGHT as u32;
        w.show().unwrap();
        let shot = |name: &str| crate::test_ui::save(&format!("{dir}/{name}.ppm"), 600, height);
        for (name, page, tab) in [
            ("main", Page::Main, 0),
            ("profile", Page::Profile, 0),
            ("cores", Page::Cores, 0),
            ("charts", Page::Cores, 1),
            ("test", Page::Cores, 2),
            ("voltage", Page::Voltage, 0),
            ("rules", Page::Rules, 0),
            ("apps", Page::Apps, 0),
            ("tuned", Page::Cores, 3),
            ("program", Page::Program, 0),
            ("tools", Page::Program, 1),
            ("about", Page::Program, 2),
        ] {
            g.set_part(tab);
            g.set_tab(tab);
            g.set_page(page);
            fill(&g, &s);
            shot(name);
        }
        s.no_curve = true;
        g.set_page(Page::Voltage);
        fill(&g, &s);
        shot("curve-refused");
        s.tuned = None;
        s.tune_note = "Шаг 3 из 6: пробую 33 Вт. Осталось не больше 1:47.".into();
        g.set_tab(3);
        g.set_page(Page::Cores);
        fill(&g, &s);
        g.set_tune_share(0.4);
        shot("tuning");
        g.set_part(1);
        g.set_page(Page::Program);
        let tip = w.global::<ui::Tip>();
        tip.set_at(slint::LogicalPosition::new(300.0, 470.0));
        tip.set_text(g.get_dust_help());
        fill(&g, &s);
        shot("tip");
        tip.set_text("".into());
        // три профиля для страницы GitHub: показания сняты с живого Ryzen 7 8745HS под нагрузкой
        let live = |i: usize, temp: f32, watts: f32, mhz, reason| {
            let mut s = sample_state();
            (s.cfg.presets[0].pl1, s.cfg.presets[0].pl2) = (30, 35);
            s.cfg.active = Some(i);
            s.last.limit.pl1 = Some(s.cfg.presets[i].pl1);
            (s.last.temp, s.last.watts) = (Some(temp), Some(watts));
            (s.last.mhz, s.last.reason, s.last.load) = (mhz, reason, 100.0);
            // выше 85° этот процессор не разрешает
            s.last.limit.temp = Some(s.cfg.presets[i].max_temp_c.min(85));
            s
        };
        let quiet = live(0, 64.0, 30.0, 3700, Reason::Long);
        for (name, s) in [
            ("main-quiet", &quiet),
            ("main-balance", &live(1, 69.0, 35.0, 3900, Reason::Long)),
            ("main-turbo", &live(2, 85.0, 48.0, 4200, Reason::Temp)),
        ] {
            g.set_page(Page::Main);
            fill(&g, s);
            shot(name);
        }
        s.release = Some(Release {
            version: "0.4.0".into(),
            exe_url: None,
            digest: None,
        });
        s.update = Update::Installing {
            share: 0.6,
            step: 0,
        };
        g.set_page(Page::Update);
        fill(&g, &s);
        shot("update");
        s.update = Update::Failed(
            "Новая версия сразу закрылась (exit code: 1). Прежняя версия на месте.".into(),
        );
        fill(&g, &s);
        shot("update-failed");
        // первый запуск и беда с драйвером
        s.update = Update::Available;
        s.cfg.active = None;
        s.notice = Some((
            "Программа переехала в Program Files, профили на месте, старые копии удалены.".into(),
            false,
        ));
        g.set_page(Page::Main);
        fill(&g, &s);
        shot("first-run");
        s.cfg.active = Some(2);
        s.notice = None;
        (s.online, s.offline) = (false, "Драйвер PawnIO не установился (код 1)".into());
        (s.info.watts, s.info.temp) = (false, false);
        fill(&g, &s);
        shot("offline");
        let p = crate::ui::Popup::new().unwrap();
        fill(&p.global::<Ui>(), &quiet);
        p.show().unwrap();
        let (w, h) = popup::SIZE;
        let shot = |name: &str| {
            crate::test_ui::save(&format!("{dir}/{name}.ppm"), w as u32, h as u32);
        };
        shot("popup");
        fill(&p.global::<Ui>(), &s);
        shot("popup-update");
    }
}
