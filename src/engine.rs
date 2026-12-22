//! Рабочий поток службы — единственный, кто трогает процессор и схему питания. Служба шлёт ему
//! команды и получает измерения. Драйвер может ответить через минуту или не ответить вовсе: окна
//! и остановка службы от этого не зависят.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Preset;
use crate::cores::{Core, Counters};
use crate::explain::Limit;
use crate::hold::Hold;
use crate::hw::{Hardware, Info, Reason};
use crate::power::PowerPlan;
use crate::{driver, hw, presets, win};

pub enum Cmd {
    /// Держать профиль; None — вернуть заводские значения.
    Apply(Option<Preset>),
    /// Возвращать значения, если их сбросили.
    Keep(bool),
    Watch(Watch),
    /// Узнать, принимает ли процессор Curve Optimizer. Отказался — придёт `NoCurve`.
    TryCurve,
    /// Закончить. `restore` — вернуть заводские лимиты; о готовности сообщить в канал.
    Stop {
        restore: bool,
        done: Sender<()>,
    },
}

/// Что сейчас видно на экране.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Debug)]
pub enum Watch {
    #[default]
    Hidden,
    Window,
    Cores,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Event {
    /// Процессор опознан. `online` — драйвер отвечает; нет — работает только схема питания Windows.
    Ready {
        info: Info,
        online: bool,
    },
    /// Драйвер не отвечает: почему.
    Offline(String),
    Sample(Sample),
    /// Что не удалось поставить; пусто — всё снова в порядке.
    Errors(Vec<String>),
    /// Curve Optimizer на этом процессоре закрыт.
    NoCurve,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Sample {
    pub temp: Option<f32>,
    pub watts: Option<f32>,
    pub mhz: u32,
    pub load: f32,
    pub reason: Reason,
    /// Пределы, которые действуют прямо сейчас.
    pub limit: Limit,
    pub cores: Vec<Core>,
}

#[derive(Clone)]
pub struct Engine(Sender<Cmd>);

impl Engine {
    pub fn start(emit: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // версии до 0.5.0 пишут в процессор сами: ждём, пока такая копия выйдет
            let _only = crate::start::own_cpu();
            let mut wish = Wish::default();
            // сбой в работе с железом не должен оставить окно без показаний
            while catch_unwind(AssertUnwindSafe(|| Worker::new(&emit).run(&rx, &mut wish))).is_err()
            {
                win::log("рабочий поток упал, запускаю заново");
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        Self(tx)
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.0.send(c);
    }

    /// Остановить и подождать не дольше `wait`: поток мог застрять в драйвере.
    pub fn stop(&self, restore: bool, wait: Duration) -> bool {
        let (done, ready) = channel();
        self.send(Cmd::Stop { restore, done });
        ready.recv_timeout(wait).is_ok()
    }
}

/// Чего хочет пользователь: переживает перезапуск рабочего потока.
struct Wish {
    preset: Option<Preset>,
    keep: bool,
    watch: Watch,
}

impl Default for Wish {
    fn default() -> Self {
        Self {
            preset: None,
            keep: true,
            watch: Watch::Hidden,
        }
    }
}

struct Worker<'a> {
    emit: &'a dyn Fn(Event),
    hw: Option<Box<dyn Hardware>>,
    info: Info,
    plan: PowerPlan,
    counters: Option<Counters>,
    hold: Option<Hold>,
    /// Профиль сменили, компьютер проснулся или переключили питание: записать всё заново.
    rewrite: Option<Instant>,
    retry_at: Instant,
    failures: u32,
    /// Подряд измерений без единого показания.
    silent: u32,
    /// Предел, в который процессор упёрся, с его собственных слов.
    cap: Option<f32>,
    last_tick: Instant,
    on_battery: Option<bool>,
    errors: Vec<String>,
    /// Драйвер в этот запуск уже отвечал, значит, лимиты могли измениться.
    was_online: bool,
}

/// Что делать после обработки команд.
enum Next {
    Go,
    Quit,
}

impl<'a> Worker<'a> {
    fn new(emit: &'a dyn Fn(Event)) -> Self {
        let info = windows_only();
        emit(Event::Ready {
            info: info.clone(),
            online: false,
        });
        Self {
            emit,
            hw: None,
            info,
            plan: PowerPlan::open(),
            counters: Counters::open(),
            hold: None,
            rewrite: Some(Instant::now()),
            retry_at: Instant::now(),
            failures: 0,
            silent: 0,
            cap: None,
            last_tick: Instant::now(),
            on_battery: crate::rules::on_battery(),
            errors: Vec::new(),
            was_online: false,
        }
    }

    fn run(mut self, rx: &Receiver<Cmd>, wish: &mut Wish) {
        loop {
            self.tick(wish);
            // после смены профиля показываем результат сразу, не дожидаясь обычного шага
            let soon = Instant::now() + Duration::from_secs(4);
            let pause = match (self.rewrite, wish.watch) {
                (Some(at), _) if at < soon => 500,
                (_, Watch::Hidden) => 2000,
                _ => 1500,
            };
            let until = Instant::now() + Duration::from_millis(pause);
            loop {
                match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(c) => {
                        let urgent = matches!(c, Cmd::Apply(_) | Cmd::Watch(_));
                        if matches!(self.obey(c, wish), Next::Quit) {
                            return;
                        }
                        if urgent {
                            // ползунок шлёт команды пачкой — забираем все сразу
                            while let Ok(c) = rx.try_recv() {
                                if matches!(self.obey(c, wish), Next::Quit) {
                                    return;
                                }
                            }
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        }
    }

    fn obey(&mut self, c: Cmd, wish: &mut Wish) -> Next {
        match c {
            Cmd::Apply(p) => {
                if p.is_none() && wish.preset.is_some() {
                    self.release();
                }
                wish.preset = p;
                self.hold = None;
                self.rewrite = Some(Instant::now());
                // об ошибке нового профиля сказать заново, даже если она та же
                if !std::mem::take(&mut self.errors).is_empty() {
                    (self.emit)(Event::Errors(Vec::new()));
                }
            }
            Cmd::Keep(on) => wish.keep = on,
            Cmd::Watch(w) => wish.watch = w,
            Cmd::TryCurve => {
                // уже снижено — значит, принимает; метка нужна и на один шаг
                let hw = self.hw.as_mut().filter(|hw| !hw.undervolted());
                if let Some(hw) = hw.filter(|_| voltage::trying()) {
                    if hw.refuses_curve() {
                        (self.emit)(Event::NoCurve);
                    }
                    if !hw.undervolted() {
                        voltage::settled();
                    }
                }
            }
            Cmd::Stop { restore, done } => {
                if restore {
                    // драйвер отвалился, а лимиты в процессоре остались: последняя попытка вернуть
                    if self.hw.is_none() && self.was_online {
                        self.open();
                    }
                    self.release();
                }
                let _ = done.send(());
                return Next::Quit;
            }
        }
        Next::Go
    }

    /// Вернуть процессору и Windows то, что было до нас.
    fn release(&mut self) {
        match &mut self.hw {
            Some(hw) => {
                if !hw.restore() {
                    win::log("не все заводские лимиты вернулись, остальные вернёт перезагрузка");
                }
                if !hw.undervolted() {
                    voltage::settled();
                }
            }
            None if self.was_online => {
                win::log("драйвер не отвечает, заводские лимиты вернутся после перезагрузки")
            }
            None => {}
        }
        if let Err(e) = self.plan.restore() {
            win::log(&format!("схема питания не вернулась: {e}"));
        }
    }

    fn tick(&mut self, wish: &Wish) {
        self.notice_changes();
        if self.hw.is_none() && Instant::now() >= self.retry_at {
            self.open();
        }
        let sample = self.measure(wish);
        self.hold_limits(wish, &sample);
        let mut limit = self.limit(wish);
        limit.correct(sample.reason, self.cap);
        let reason = with_frequency(sample.reason, sample.mhz, sample.load, limit.freq_mhz);
        (self.emit)(Event::Sample(Sample {
            limit,
            reason,
            ..sample
        }));
    }

    /// После сна и смены питания BIOS любит возвращать своё. Даём ему закончить и пишем заново.
    fn notice_changes(&mut self) {
        let slept = self.last_tick.elapsed() > Duration::from_secs(12);
        self.last_tick = Instant::now();
        let power = crate::rules::on_battery();
        if slept || power != self.on_battery {
            self.on_battery = power;
            self.rewrite = Some(Instant::now() + Duration::from_secs(3));
        }
    }

    fn open(&mut self) {
        match open_hardware() {
            Ok(h) => {
                win::log(&format!("процессор: {}", h.info().cpu));
                self.info = h.info().clone();
                self.hw = Some(h);
                self.was_online = true;
                (self.failures, self.silent) = (0, 0);
                self.rewrite = Some(Instant::now());
                (self.emit)(Event::Ready {
                    info: self.info.clone(),
                    online: true,
                });
            }
            Err(e) => self.lost(e),
        }
    }

    fn lost(&mut self, why: String) {
        if self.failures == 0 {
            win::log(&format!("драйвер не отвечает: {why}"));
        }
        self.hw = None;
        self.failures += 1;
        self.retry_at =
            Instant::now() + Duration::from_secs(if self.failures < 6 { 5 } else { 30 });
        (self.emit)(Event::Offline(why));
    }

    fn measure(&mut self, wish: &Wish) -> Sample {
        let mut s = Sample::default();
        self.cap = None;
        if let Some(hw) = &mut self.hw {
            let r = hw.read();
            (s.temp, s.watts, s.reason) = (r.temp, r.watts, r.reason);
            self.cap = r.cap;
            // первое измерение мощности всегда пустое, поэтому судим по температуре
            self.silent = if r.temp.is_none() && r.watts.is_none() {
                self.silent + 1
            } else {
                0
            };
            if self.silent == 5 {
                self.lost("датчики процессора перестали отвечать".into());
            }
        }
        if let Some(c) = &mut self.counters {
            (s.load, s.mhz) = c.total(self.info.base_mhz);
            s.cores = c.cores(wish.watch == Watch::Cores, self.info.base_mhz);
            if let (Some(hw), true) = (&self.hw, self.info.core_temps) {
                for (core, thread) in s.cores.iter_mut().zip(c.first_threads()) {
                    core.temp = hw.core_temp(thread);
                }
            }
        }
        s
    }

    fn hold_limits(&mut self, wish: &Wish, s: &Sample) {
        let Some(p) = &wish.preset else {
            // прошлый запуск оборвался и оставил схему питания изменённой
            if self.rewrite.take().is_some() {
                if let Err(e) = self.plan.restore() {
                    win::log(&format!("схема питания не вернулась: {e}"));
                }
            }
            return;
        };
        let rewrite = self.rewrite.is_some_and(|at| Instant::now() >= at);
        if self.rewrite.is_some() && !rewrite || !rewrite && !wish.keep && !p.hold_temp {
            return;
        }
        let mut limits = limits_now(p, &self.info, &mut self.hold, s);
        let mut errors = Vec::new();
        let mut holds_freq = false;
        if let Some(hw) = &mut self.hw {
            // метка на диске появляется раньше напряжения: если Windows упадёт, при запуске это видно
            let safe = !limits.lowers_voltage() || voltage::trying();
            if !safe {
                (limits.voltage_mv, limits.curve) = (None, None);
                errors.push("Напряжение не изменилось: не записалась защитная метка".into());
            }
            errors.extend(hw.write(&limits, rewrite));
            holds_freq = hw.holds_freq();
            if rewrite && !hw.undervolted() {
                voltage::settled();
            }
        }
        if let Err(e) = self
            .plan
            .apply(&presets::windows(p, &self.info, holds_freq))
        {
            errors.push(format!("Схема питания Windows: {e}"));
        }
        if rewrite {
            // не получилось, а постоянная проверка выключена: попробуем ещё раз чуть позже
            let again = !errors.is_empty() && !wish.keep;
            self.rewrite = again.then(|| Instant::now() + Duration::from_secs(10));
        }
        if errors != self.errors {
            if !errors.is_empty() {
                win::log(&errors.join("; "));
            }
            self.errors = errors.clone();
            (self.emit)(Event::Errors(errors));
        }
    }

    fn limit(&self, wish: &Wish) -> Limit {
        let Some(p) = &wish.preset else {
            return Limit::default();
        };
        let l = presets::limits(p, &self.info);
        let pl1 = match &self.hold {
            Some(h) => Some(h.watts()),
            None => l.pl1,
        };
        let online = self.hw.is_some();
        Limit {
            pl1: pl1.filter(|_| online),
            pl2: l.pl2.filter(|_| online),
            temp: l.temp.filter(|_| online),
            freq_mhz: l.freq_mhz,
            refused: false,
        }
    }
}

/// Потолок частоты процессор причиной не называет: узнаём его по частоте под нагрузкой.
fn with_frequency(r: Reason, mhz: u32, load: f32, cap: Option<u32>) -> Reason {
    match (r, cap) {
        (Reason::Nothing, Some(cap)) if load >= 10.0 && mhz as f32 >= cap as f32 * 0.97 => {
            Reason::Freq
        }
        _ => r,
    }
}

/// Лимиты профиля. «Держать температуру» двигает долгую мощность, но не выше пика,
/// уже подрезанного под сегодняшний предел процессора.
fn limits_now(p: &Preset, i: &Info, hold: &mut Option<Hold>, s: &Sample) -> hw::Limits {
    let mut l = presets::limits(p, i);
    if let (true, Some(start), Some(top), Some(target)) = (p.hold_temp, l.pl1, l.pl2, l.temp) {
        let hold = hold.get_or_insert_with(|| Hold::new(start));
        let w = s.temp.map(|t| hold.step(t, s.watts, target, i.pl_min, top));
        l.pl1 = w.or(l.pl1);
    }
    l
}

fn open_hardware() -> Result<Box<dyn Hardware>, String> {
    driver::ensure_installed()?;
    connect()
}

fn connect() -> Result<Box<dyn Hardware>, String> {
    Ok(if driver::is_amd() {
        Box::new(crate::amd::Amd::open()?)
    } else {
        Box::new(crate::intel::Intel::open()?)
    })
}

/// Что можно без драйвера: частота и экономия через схему питания.
pub fn windows_only() -> Info {
    let amd = driver::is_amd();
    let name = driver::cpu_name();
    let base_mhz = crate::cores::base_mhz();
    Info {
        amd,
        // то же имя, что даст драйвер: по нему настройки узнают свой процессор
        cpu: if amd {
            crate::amd::short_name(&name)
        } else {
            crate::intel::short_name(&name)
        },
        base_mhz,
        max_mhz: hw::bios_max_mhz().unwrap_or(0).max(base_mhz),
        ..Default::default()
    }
}

/// Для отчёта об ошибке: всё, что известно о процессоре. Ничего не меняет.
pub fn report() -> String {
    let mut out = vec![
        format!("RustyThrottle {}", env!("CARGO_PKG_VERSION")),
        driver::cpu_name(),
    ];
    match open_hardware() {
        Ok(mut h) => {
            h.read();
            std::thread::sleep(Duration::from_millis(1500));
            out.push(format!("{:#?}", h.info()));
            out.push(format!("{:?}", h.read()));
            out.extend(h.details());
        }
        Err(e) => out.push(format!("Драйвер: {e}")),
    }
    let base = crate::cores::registry_mhz().unwrap_or(0);
    if let Some(mut c) = Counters::open() {
        c.cores(true, base);
        std::thread::sleep(Duration::from_millis(1000));
        out.push(format!("загрузка и частота: {:?}", c.total(base)));
        out.extend(c.cores(true, base).iter().map(|c| format!("{c:?}")));
    }
    out.join("\r\n")
}

/// Метка «напряжение изменено» с номером загрузки. Чистый выход и выключение Windows её убирают;
/// если она пережила перезагрузку, Windows упала, и программа убирает напряжение из профилей.
pub mod voltage {
    use std::io::Write;
    use std::path::PathBuf;

    fn file() -> PathBuf {
        crate::setup::data_dir().join("voltage-trial")
    }

    /// «?» — Windows не назвала номер загрузки: тогда любую оставшуюся метку считаем падением.
    /// «k» — номер от ядра: до 0.4.0 в метке был номер из реестра, он отличается.
    fn boot() -> String {
        crate::win::boot_id().map_or("?".into(), |b| format!("k{b}"))
    }

    /// Поставить метку. Пишем прямо в файл и ждём диск: даже пустой файл после синего экрана — уже знак.
    pub fn trying() -> bool {
        file().exists()
            || std::fs::File::create(file())
                .and_then(|mut f| {
                    f.write_all(boot().as_bytes())?;
                    f.sync_all()
                })
                .is_ok()
    }

    /// Напряжение снова заводское. Метку прошлой загрузки не трогаем: о падении ещё не сказали.
    pub fn settled() {
        if std::fs::read_to_string(file()).is_ok_and(|b| !is_crash(&b, &boot(), registry())) {
            forget();
        }
    }

    /// Профили исправлены и сохранены.
    pub fn forget() {
        let _ = std::fs::remove_file(file());
    }

    pub fn crashed() -> bool {
        std::fs::read_to_string(file()).is_ok_and(|b| is_crash(&b, &boot(), registry()))
    }

    fn registry() -> Option<u32> {
        crate::win::old_boot_id()
    }

    pub(super) fn is_crash(mark: &str, boot: &str, registry: Option<u32>) -> bool {
        let mark = mark.trim();
        boot == "?" || mark != boot && registry.is_none_or(|r| mark != r.to_string())
    }
}

/// Схему питания вернуть можно и без рабочего потока.
pub fn restore_power_plan() -> Result<(), String> {
    PowerPlan::open().restore()
}

/// При удалении: зависшую службу просто завершают, и лимиты остаются.
/// Драйвер ради этого не ставим: нет его — нет и наших лимитов.
pub fn restore_all() {
    match connect() {
        Ok(mut hw) => {
            if !hw.restore() {
                win::log("не все заводские лимиты вернулись, остальные вернёт перезагрузка");
            }
        }
        Err(e) => win::log(&format!("лимиты не вернулись: {e}")),
    }
    if let Err(e) = restore_power_plan() {
        win::log(&format!("схема питания не вернулась: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Engine {
        /// Для проверок службы: команды никто не выполняет, но их видно.
        pub fn tapped() -> (Self, Receiver<Cmd>) {
            let (tx, rx) = channel();
            (Self(tx), rx)
        }
    }

    #[test]
    fn frequency_cap_is_a_reason_only_under_load() {
        let r = |mhz, load, cap| with_frequency(Reason::Nothing, mhz, load, cap);
        assert_eq!(r(3790, 60.0, Some(3800)), Reason::Freq);
        assert_eq!(r(3790, 3.0, Some(3800)), Reason::Nothing);
        assert_eq!(r(2000, 60.0, Some(3800)), Reason::Nothing);
        assert_eq!(r(5000, 60.0, None), Reason::Nothing);
        assert_eq!(
            with_frequency(Reason::Long, 3800, 60.0, Some(3800)),
            Reason::Long
        );
    }

    #[test]
    fn held_temperature_stays_under_todays_ceiling() {
        // профиль настраивали, когда процессор разрешал 65 Вт, а сегодня только 30
        let i = Info {
            pl_max: 30,
            ..crate::presets::tests::ryzen()
        };
        let p = Preset {
            pl1: 54,
            pl2: 65,
            max_temp_c: 95,
            hold_temp: true,
            ..Default::default()
        };
        let cold = Sample {
            temp: Some(60.0),
            watts: Some(65.0),
            ..Default::default()
        };
        let mut hold = None;
        for _ in 0..40 {
            let l = limits_now(&p, &i, &mut hold, &cold);
            assert!(l.pl1 <= Some(30) && l.pl2 == Some(30), "{l:?}");
        }
    }

    #[test]
    fn mark_from_another_boot_means_a_crash() {
        let crash = |mark, boot| voltage::is_crash(mark, boot, Some(57));
        assert!(!crash("k58", "k58"));
        assert!(crash("k57", "k58"), "с номером из реестра не путаем");
        assert!(!crash("57", "k58"), "метку поставила 0.3.1 в этой же загрузке");
        assert!(crash("56", "k58"));
        assert!(crash("", "k58"), "упала, не успев дописать метку");
        assert!(crash("?", "?"));
    }

    #[test]
    fn windows_only_mode_knows_the_cpu() {
        let i = windows_only();
        assert!(
            !i.cpu.is_empty() && i.base_mhz > 0 && i.max_mhz >= i.base_mhz,
            "{i:?}"
        );
        assert!(!i.watts && !i.temp && !i.voltage);
    }
}
