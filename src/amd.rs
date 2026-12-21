//! AMD Ryzen: лимиты через почтовый ящик MP1 блока SMU, датчики через таблицу PM и SMN.
//! Адреса ящиков, номера команд и смещения таблицы — факты из RyzenAdj (lib/api.c, lib/nb_smu_ops.c)
//! и открытых модулей PawnIO. Модуль RyzenSMU требует общий мьютекс Access_PCI на каждое обращение.

use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::driver::{self, Driver};
use crate::hw::{Factory, Hardware, Info, Limits, Reading, Reason};
use crate::msr;

#[derive(Clone, Copy, Debug)]
struct Mailbox {
    msg: u32,
    rsp: u32,
    args: u32,
}
const MP1_1: Mailbox = Mailbox {
    msg: 0x3B10528,
    rsp: 0x3B10564,
    args: 0x3B10998,
};
const MP1_2: Mailbox = Mailbox {
    msg: 0x3B10528,
    rsp: 0x3B10578,
    args: 0x3B10998,
};
const MP1_3: Mailbox = Mailbox {
    msg: 0x3B10928,
    rsp: 0x3B10978,
    args: 0x3B10998,
};
const MP1_4: Mailbox = Mailbox {
    msg: 0x3B10530,
    rsp: 0x3B1057C,
    args: 0x3B109C4,
};

/// Номера команд: STAPM (долгая мощность с учётом нагрева корпуса), короткий и долгий пик, потолок Tctl.
#[derive(Clone, Copy, Debug)]
struct Commands {
    stapm: u32,
    fast: u32,
    slow: u32,
    tctl: u32,
    /// Curve Optimizer сразу для всех ядер; 0 — у этого семейства его через ящик нет.
    curve: u32,
}
const MODERN: Commands = Commands {
    stapm: 0x14,
    fast: 0x15,
    slow: 0x16,
    tctl: 0x19,
    curve: 0x4C,
};
/// То же для Zen 2 и Zen 3 с прежним номером Curve Optimizer.
const RENOIR: Commands = Commands {
    curve: 0x55,
    ..MODERN
};
const ZEN1: Commands = Commands {
    stapm: 0x1A,
    fast: 0x1B,
    slow: 0x1C,
    tctl: 0x1F,
    curve: 0,
};
const DRAGON: Commands = Commands {
    stapm: 0x4F,
    fast: 0x3E,
    slow: 0x5F,
    tctl: 0x3F,
    curve: 0,
};

/// Дальше этого Curve Optimizer не пускаем: столько же разрешает и сама AMD.
const CURVE: i16 = 30;

/// Семейство по номеру из модуля RyzenSMU: имя и чем управлять. Без ящика — только датчики
/// (настольные и серверные чипы: их команд в RyzenAdj нет).
fn family(code: u32) -> (&'static str, Option<(Mailbox, Commands)>) {
    match code {
        1 => ("Renoir", Some((MP1_1, RENOIR))),
        22 => ("Lucienne", Some((MP1_1, RENOIR))),
        13 => ("Cezanne", Some((MP1_1, RENOIR))),
        10 => ("Rembrandt", Some((MP1_2, MODERN))),
        12 => ("Van Gogh", Some((MP1_2, MODERN))),
        23 => ("Phoenix", Some((MP1_2, MODERN))),
        24 => ("Phoenix 2", Some((MP1_2, MODERN))),
        25 => ("Mendocino", Some((MP1_2, MODERN))),
        29 => ("Mero", None),
        30 => ("Hawk Point", Some((MP1_2, MODERN))),
        31 => ("Strix Point", Some((MP1_3, MODERN))),
        32 => ("Strix Halo", Some((MP1_3, MODERN))),
        33 | 34 => ("Krackan Point", Some((MP1_3, MODERN))),
        2 => ("Picasso", Some((MP1_1, ZEN1))),
        6 | 7 => ("Raven Ridge", Some((MP1_1, ZEN1))),
        15 => ("Dali", Some((MP1_1, ZEN1))),
        19 => ("FireFlight", None),
        28 => ("Dragon Range", Some((MP1_4, DRAGON))),
        _ => ("", None),
    }
}

/// Смещение предела Tctl в таблице PM (сама температура — следующее поле).
fn tctl_offset(version: u32) -> Option<usize> {
    match version {
        0x1E0001..=0x1E000A | 0x1E0101 | 0x64020C => Some(0x58),
        0x540208 => Some(0x28),
        0x370000..=0x370005
        | 0x3F0000
        | 0x400001..=0x400005
        | 0x450004
        | 0x450005
        | 0x4C0003..=0x4C0009
        | 0x5D0008..=0x5D000B
        | 0x650005 => Some(0x40),
        _ => None,
    }
}

/// Начало таблицы PM: пары «предел, сейчас».
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Table {
    stapm: (f32, f32),
    fast: (f32, f32),
    slow: (f32, f32),
    tctl: (f32, f32),
}

impl Table {
    fn parse(cells: &[u64], tctl_at: usize) -> Option<Self> {
        let bytes: Vec<u8> = cells.iter().flat_map(|c| c.to_le_bytes()).collect();
        let f = |at: usize| Some(f32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        let pair = |at: usize| Some((f(at)?, f(at + 4)?));
        let t = Self {
            stapm: pair(0)?,
            fast: pair(8)?,
            slow: pair(16)?,
            tctl: pair(tctl_at)?,
        };
        // чужая раскладка узнаётся по невозможным пределам
        let watts = [t.stapm.0, t.fast.0, t.slow.0]
            .iter()
            .all(|w| (1.0..=400.0).contains(w));
        (watts && (40.0..=125.0).contains(&t.tctl.0)).then_some(t)
    }

    fn factory(&self) -> Factory {
        Factory::Amd {
            stapm: self.stapm.0,
            fast: self.fast.0,
            slow: self.slow.0,
            tctl: self.tctl.0,
        }
    }

    /// Принял ли процессор запись. Выше своего потолка он не пускает: просили 54 Вт и 95°, встало
    /// 45 и 85. Это тоже «принял», а вот предел выше запрошенного значит, что запись не прошла.
    fn took(&self, want: &Limits) -> bool {
        let fits = |have: f32, want: Option<u32>| want.is_none_or(|w| have <= w as f32 + 0.6);
        fits(self.stapm.0, want.pl1)
            && fits(self.slow.0, want.pl1)
            && fits(self.fast.0, want.pl2)
            && fits(self.tctl.0, want.temp.map(u32::from))
    }

    fn same_limits(&self, other: &Self) -> bool {
        let limits = |t: &Self| [t.stapm.0, t.fast.0, t.slow.0, t.tctl.0];
        let mut pairs = limits(self).into_iter().zip(limits(other));
        pairs.all(|(a, b)| (a - b).abs() <= 0.6)
    }

    /// Во что упёрся процессор и чему этот предел равен.
    fn reason(&self) -> (Reason, Option<f32>) {
        let full = |(limit, now): (f32, f32)| now >= limit * 0.97;
        if self.tctl.1 >= self.tctl.0 - 1.5 {
            (Reason::Temp, Some(self.tctl.0))
        } else if full(self.fast) {
            (Reason::Peak, Some(self.fast.0))
        } else if full(self.slow) {
            (Reason::Long, Some(self.slow.0))
        } else if full(self.stapm) {
            (Reason::Long, Some(self.stapm.0))
        } else {
            (Reason::Nothing, None)
        }
    }
}

struct Energy {
    d: Driver,
    unit: f64,
    prev: (u32, Instant),
}

impl Energy {
    fn open() -> Result<Self, String> {
        let d = Driver::amd_msr()?;
        let unit = msr::energy_unit(d.read_msr(0xC001_0299)?)
            .ok_or("непонятные единицы счётчика энергии")?;
        let prev = (d.read_msr(0xC001_029B)? as u32, Instant::now());
        Ok(Self { d, unit, prev })
    }
    fn watts(&mut self) -> Option<f32> {
        let now = (self.d.read_msr(0xC001_029B).ok()? as u32, Instant::now());
        let (old, at) = std::mem::replace(&mut self.prev, now);
        crate::hw::watts(
            old,
            now.0,
            self.unit,
            now.1.duration_since(at).as_secs_f64(),
        )
    }
}

pub struct Amd {
    d: Driver,
    info: Info,
    name: &'static str,
    code: u32,
    version: u32,
    control: Option<(Mailbox, Commands)>,
    tctl_at: Option<usize>,
    energy: Option<Energy>,
    factory: Option<Factory>,
    table: Option<Table>,
    /// Что просили и что после этого показала таблица: по ней видно, сбросил ли кто-то лимиты.
    taken: Option<(Limits, Table)>,
    /// Последняя запись вслепую, когда таблица непонятна.
    blind: Option<(Limits, Instant)>,
    /// Что стоит в Curve Optimizer после нас. None — заводское, не трогали.
    curve: Option<i16>,
    /// Почему последняя запись в него не прошла.
    curve_error: Option<String>,
}

impl Amd {
    pub fn open() -> Result<Self, String> {
        let d = Driver::ryzen_smu()?;
        let mut out = [0u64; 1];
        pci(|| d.call("ioctl_get_code_name", &[], &mut out))?;
        let code = out[0] as u32;
        let (name, control) = family(code);
        let (version, tctl_at, table) = first_table(&d)?;
        let factory = crate::hw::factory(table.map(|t| t.factory()));
        let (stapm, fast, tctl) = match factory {
            Some(Factory::Amd {
                stapm, fast, tctl, ..
            }) => (Some(stapm), fast, tctl),
            _ => (None, 0.0, 0.0),
        };
        let tdp = tdp(stapm, code, control.is_some());
        let base_mhz = crate::cores::base_mhz();
        let info = Info {
            amd: true,
            ratios: [0; 8],
            cpu: short_name(&driver::cpu_name()),
            base_mhz,
            max_mhz: crate::hw::bios_max_mhz()
                .filter(|&m| m > base_mhz)
                .unwrap_or(5500)
                .div_ceil(100)
                * 100,
            tdp,
            tjmax: 95,
            watts: control.is_some(),
            pl_min: 5.min(tdp.max(4)),
            pl_max: pl_max(tdp, fast),
            temp: control.is_some(),
            temp_min: 60,
            temp_max: if tctl >= 99.5 { 100 } else { 95 },
            voltage: false,
            curve: control.map_or(0, |(_, c)| if c.curve == 0 { 0 } else { CURVE }),
            core_temps: false,
            note: match (control.is_some(), table.is_some()) {
                (false, _) => "Лимиты мощности этого процессора программа менять не умеет, частота и экономия работают.",
                (true, false) => "Процессор не показывает свои заводские лимиты: они вернутся не при выходе, а после перезагрузки.",
                _ => "",
            }
            .into(),
        };
        Ok(Self {
            energy: Energy::open().ok(),
            d,
            info,
            name,
            code,
            version,
            control,
            tctl_at,
            factory,
            table,
            taken: None,
            blind: None,
            curve: None,
            curve_error: None,
        })
    }

    fn refresh(&mut self) -> Option<Table> {
        self.table = self
            .tctl_at
            .and_then(|at| read_table(&self.d, at).ok().flatten());
        self.table
    }

    fn send(&self, l: &Limits) -> Vec<String> {
        let Some((mb, c)) = self.control else {
            return Vec::new();
        };
        // пик не ниже долгой мощности, поэтому сначала он
        let steps = [
            ("Кратковременный пик", c.fast, l.pl2.map(|w| w * 1000)),
            ("Постоянная мощность", c.slow, l.pl1.map(|w| w * 1000)),
            ("Постоянная мощность", c.stapm, l.pl1.map(|w| w * 1000)),
            ("Предел температуры", c.tctl, l.temp.map(u32::from)),
        ];
        let mut errors: Vec<String> = Vec::new();
        for (what, msg, arg) in steps {
            let Some(arg) = arg else { continue };
            if let Err(e) = smu_send(&self.d, &mb, msg, arg) {
                errors.push(format!("{what}: {e}"));
            }
        }
        errors.dedup();
        errors
    }

    /// Записать лимиты, если их сбросили или попросили заново.
    fn write_limits(&mut self, l: &Limits, force: bool) -> Vec<String> {
        // shortcut: вслепую повторяем раз в 10 с; для новой таблицы PM нужно её смещение в tctl_offset
        const BLIND: Duration = Duration::from_secs(10);
        if !force {
            let still = match (self.table, self.taken) {
                (Some(now), Some((was, then))) if was == *l => now.same_limits(&then),
                _ => self
                    .blind
                    .is_some_and(|(was, at)| was == *l && at.elapsed() < BLIND),
            };
            if still {
                return Vec::new();
            }
        }
        let errors = self.send(l);
        self.blind = Some((*l, Instant::now()));
        if errors.is_empty() {
            std::thread::sleep(Duration::from_millis(30));
            self.taken = self.refresh().filter(|t| t.took(l)).map(|t| (*l, t));
        }
        errors
    }

    /// Сдвиг кривой напряжения. Прочитать его нельзя: верим ответу процессора и помним, что просили.
    /// После сна он сбрасывается, поэтому `force` шлёт заново.
    fn write_curve(&mut self, want: i16, force: bool) -> Result<(), String> {
        let Some((mb, c)) = self.control.filter(|(_, c)| c.curve != 0) else {
            return Ok(());
        };
        if self.curve.unwrap_or(0) == want && (!force || self.curve.is_none()) {
            return Ok(());
        }
        // запоминаем до записи: оборвётся — заводское всё равно надо будет вернуть
        self.curve = Some(want);
        let sent = smu_send(&self.d, &mb, c.curve, curve_arg(want)).map_err(|e| {
            // прочитал команду и не стал выполнять
            let refused = e.starts_with("процессор отказал");
            if refused {
                REFUSED.into()
            } else {
                e
            }
        });
        if sent == Err(REFUSED.into()) || want == 0 && sent.is_ok() {
            self.curve = None;
        }
        sent
    }
}

/// Отрицательный сдвиг процессор ждёт как 0x100000 − n.
fn curve_arg(steps: i16) -> u32 {
    if steps < 0 {
        0x10_0000 - u32::from(steps.unsigned_abs())
    } else {
        0
    }
}

/// `force` — новый профиль, сон или смена питания; между ними повторяем только то, что сорвалось:
/// иначе после «процессор занят» в нём осталась бы прежняя кривая.
fn curve_due(force: bool, last: Option<&str>) -> bool {
    force || last.is_some_and(|e| e != REFUSED)
}

pub const REFUSED: &str = "этот процессор не принимает Curve Optimizer";

impl Hardware for Amd {
    fn info(&self) -> &Info {
        &self.info
    }

    fn read(&mut self) -> Reading {
        let table = self.refresh();
        let temp = pci(|| reg_read(&self.d, 0x0005_9800))
            .ok()
            .and_then(decode_tctl);
        let watts = self.energy.as_mut().and_then(Energy::watts);
        let (reason, cap) = table.map(|t| t.reason()).unwrap_or_default();
        Reading {
            temp: temp.or(table.map(|t| t.tctl.1).filter(|t| (5.0..125.0).contains(t))),
            watts: watts.or(table
                .map(|t| t.stapm.1)
                .filter(|w| (0.1..400.0).contains(w))),
            reason,
            cap,
        }
    }

    fn write(&mut self, l: &Limits, force: bool) -> Vec<String> {
        let mut errors = self.write_limits(l, force);
        if curve_due(force, self.curve_error.as_deref()) {
            self.curve_error = self.write_curve(l.curve.unwrap_or(0), true).err();
        }
        errors.extend(self.curve_error.iter().map(|e| format!("Curve Optimizer: {e}")));
        errors
    }

    fn restore(&mut self) -> bool {
        let Some(Factory::Amd {
            stapm,
            fast,
            slow,
            tctl,
        }) = self.factory
        else {
            return false;
        };
        let Some((mb, c)) = self.control else {
            return true;
        };
        if let Err(e) = self.write_curve(0, true) {
            crate::win::log(&format!("Curve Optimizer не вернулся: {e}"));
        }
        let mw = |w: f32| (w * 1000.0).round() as u32;
        [
            (c.fast, mw(fast)),
            (c.slow, mw(slow)),
            (c.stapm, mw(stapm)),
            (c.tctl, tctl.round() as u32),
        ]
        .into_iter()
        .fold(true, |ok, (msg, arg)| {
            smu_send(&self.d, &mb, msg, arg).is_ok() && ok
        })
    }

    fn undervolted(&self) -> bool {
        self.curve.is_some()
    }

    /// Просим самый маленький шаг и сразу возвращаем заводское.
    fn refuses_curve(&mut self) -> bool {
        if self.write_curve(-1, true) == Err(REFUSED.into()) {
            return true;
        }
        self.curve_error = self.write_curve(0, true).err();
        false
    }

    fn details(&mut self) -> Vec<String> {
        let table = self.refresh();
        vec![
            format!("семейство: {} (номер {})", self.name, self.code),
            format!(
                "таблица PM: версия {:#x}, понятна: {}",
                self.version,
                table.is_some()
            ),
            format!("пределы и сейчас: {table:?}"),
            format!("управление: {:?}", self.control),
            format!("счётчик энергии: {}", self.energy.is_some()),
            format!("заводские значения: {:?}", self.factory),
        ]
    }
}

/// Версия таблицы PM, место Tctl в ней и сама таблица.
///
/// Процессор после загрузки может отказать на первую просьбу, а шину занять другая программа.
/// Принять такой сбой за «таблицы нет» нельзя: заводские значения остались бы неизвестны до
/// перезагрузки. Поэтому сперва это ошибка и новая попытка через 5 секунд, и только если три подряд
/// не помогли, работаем без таблицы: температура есть через SMN, мощность через счётчик энергии.
fn first_table(d: &Driver) -> Result<(u32, Option<usize>, Option<Table>), String> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static FAILED: AtomicU32 = AtomicU32::new(0);
    let mut resolved = [0u64; 2];
    let mut version = 0;
    let mut why = String::new();
    for _ in 0..10 {
        if version == 0 {
            match pci(|| d.call("ioctl_resolve_pm_table", &[], &mut resolved)) {
                Ok(()) => version = resolved[0] as u32,
                // 50 — модуль не знает такой таблицы у этого процессора
                Err(e) if e.ends_with("ошибка 50") => return Ok((0, None, None)),
                Err(e) => why = e,
            }
        }
        if version != 0 {
            let Some(at) = tctl_offset(version) else {
                return Ok((version, None, None));
            };
            match read_table(d, at) {
                Ok(Some(t)) => return Ok((version, Some(at), Some(t))),
                Ok(None) => why = "процессор отдал пустую таблицу датчиков".into(),
                Err(e) => why = e,
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if FAILED.fetch_add(1, Ordering::Relaxed) < 2 {
        return Err(why);
    }
    crate::win::log(&format!("работаю без таблицы датчиков: {why}"));
    Ok((version, tctl_offset(version), None))
}

fn read_table(d: &Driver, tctl_at: usize) -> Result<Option<Table>, String> {
    pci(|| {
        // вторую просьбу за одну миллисекунду процессор отклоняет, даже если первая была чужая
        let update = || d.call("ioctl_update_pm_table", &[], &mut []);
        update().or_else(|_| {
            std::thread::sleep(Duration::from_millis(3));
            update()
        })?;
        let mut cells = [0u64; 16];
        let n = d.call_some("ioctl_read_pm_table", &[], &mut cells)?;
        Ok(Table::parse(&cells[..n.min(16)], tctl_at))
    })
}

/// Заводская мощность: STAPM из таблицы. Не показал — обычная для семейства: 15 Вт у Van Gogh, Dali
/// и Mendocino, 45 Вт у остальных мобильных.
fn tdp(stapm: Option<f32>, code: u32, mobile: bool) -> u32 {
    match stapm.filter(|w| (3.0..=350.0).contains(w)) {
        Some(w) => w.round() as u32,
        None if matches!(code, 12 | 15 | 25) => 15,
        None if mobile => 45,
        None => 0,
    }
}

/// Правый край ползунка мощности: на 45 Вт прежние 65, мощным чипам выше заводского пика, слабым вдвое.
fn pl_max(tdp: u32, factory_peak: f32) -> u32 {
    let peak = (factory_peak * 1.2).round() as u32;
    match tdp {
        0 => 65,
        1..=34 => (tdp * 2).clamp(20, 65),
        _ => peak.clamp(65, 250),
    }
}

/// «AMD Ryzen 7 8745HS w/ Radeon 780M Graphics» → «AMD Ryzen 7 8745HS».
pub fn short_name(name: &str) -> String {
    let s = name
        .split(" w/")
        .next()
        .unwrap_or(name)
        .split(" with ")
        .next()
        .unwrap_or(name);
    s.trim_end_matches(" Processor").trim().to_string()
}

/// Tctl из SMN 0x59800. Диапазон со сдвигом −49° включают бит 19 или оба бита 17:16 (как в k10temp).
fn decode_tctl(raw: u32) -> Option<f32> {
    let mut t = (raw >> 21) as f32 * 0.125;
    if raw & 1 << 19 != 0 || raw >> 16 & 3 == 3 {
        t -= 49.0;
    }
    (t > 0.0 && t < 130.0).then_some(t)
}

/// Выполнить под общим мьютексом Access_PCI: им пользуются HWiNFO, RyzenAdj и другие.
fn pci<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // запоминаем только удачу: в следующий раз блокировка может и открыться
    static HANDLE: AtomicUsize = AtomicUsize::new(0);
    if HANDLE.load(Ordering::Relaxed) == 0 {
        let name = crate::win::wide(r"Global\Access_PCI");
        // SAFETY: имя с NUL; хэндл живёт до конца процесса, зовёт только рабочий поток
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        HANDLE.store(h as usize, Ordering::Relaxed);
    }
    let h = HANDLE.load(Ordering::Relaxed) as *mut core::ffi::c_void;
    if h.is_null() {
        return Err("нет доступа к общей блокировке шины".into());
    }
    // SAFETY: свой хэндл; отпускаем только после удачного ожидания
    unsafe {
        // 0 — взяли, 0x80 — прежний владелец умер, блокировка наша
        if !matches!(WaitForSingleObject(h, 1000), 0 | 0x80) {
            return Err("шину занимает другая программа, попробую ещё".into());
        }
        let r = f();
        ReleaseMutex(h);
        r
    }
}

fn reg_read(d: &Driver, addr: u32) -> Result<u32, String> {
    let mut out = [0];
    d.call("ioctl_read_smu_register", &[addr.into()], &mut out)?;
    Ok(out[0] as u32)
}

fn reg_write(d: &Driver, addr: u32, v: u32) -> Result<(), String> {
    d.call(
        "ioctl_write_smu_register",
        &[addr.into(), v.into()],
        &mut [],
    )
}

/// Одна команда SMU: дождаться прошлой, положить аргументы, отправить, дождаться ответа.
fn smu_send(d: &Driver, mb: &Mailbox, msg: u32, arg: u32) -> Result<(), String> {
    let wait = |limit: Duration| -> Result<u32, String> {
        let end = Instant::now() + limit;
        loop {
            match reg_read(d, mb.rsp)? {
                0 if Instant::now() < end => std::thread::yield_now(),
                r => return Ok(r),
            }
        }
    };
    pci(|| {
        // Ноль и через 200 мс — ответ стёрла программа, которую оборвали посреди команды.
        // Мьютекс у нас, значит, никто не ждёт: продолжаем, иначе SMU «занят» до перезагрузки.
        wait(Duration::from_millis(200))?;
        reg_write(d, mb.rsp, 0)?;
        for i in 0..6 {
            reg_write(d, mb.args + 4 * i, if i == 0 { arg } else { 0 })?;
        }
        reg_write(d, mb.msg, msg)?;
        match wait(Duration::from_millis(500))? {
            1 => Ok(()),
            0 => Err("процессор не ответил".into()),
            0xFC => Err("процессор занят, попробую ещё".into()),
            code => Err(format!("процессор отказал (код {code:#x})")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(values: &[(usize, f32)]) -> [u64; 16] {
        let mut b = [0u8; 128];
        for (at, v) in values {
            b[*at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        std::array::from_fn(|i| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap()))
    }

    fn table(stapm: f32, fast: f32, temp: f32) -> Table {
        let v = [
            (0, 35.0),
            (4, stapm),
            (8, 45.0),
            (12, fast),
            (16, 35.0),
            (20, stapm),
            (0x40, 85.0),
            (0x44, temp),
        ];
        Table::parse(&cells(&v), 0x40).unwrap()
    }

    #[test]
    fn pm_table() {
        let t = table(20.0, 22.0, 60.0);
        assert_eq!(
            (t.stapm, t.fast, t.tctl),
            ((35.0, 20.0), (45.0, 22.0), (85.0, 60.0))
        );
        assert!(
            Table::parse(&cells(&[(0, 0.0)]), 0x40).is_none(),
            "чужая раскладка"
        );
        assert!(Table::parse(&[], 0x40).is_none());
    }

    /// Живой 8745HS: просили 54 Вт, 65 Вт и 95°, встало 45, 65 и 85°.
    #[test]
    fn a_lower_limit_still_counts_as_taken() {
        let ask = |pl1, pl2, temp| Limits {
            pl1: Some(pl1),
            pl2: Some(pl2),
            temp: Some(temp),
            ..Default::default()
        };
        let t = table(20.0, 22.0, 60.0);
        assert!(t.took(&ask(54, 65, 95)) && t.took(&ask(35, 45, 85)));
        assert!(!t.took(&ask(20, 25, 75)), "запись не прошла");
        assert!(t.took(&Limits::default()), "ничего не просили");
        assert!(t.same_limits(&table(30.0, 40.0, 80.0)));
        let reset = Table {
            slow: (45.0, 20.0),
            ..t
        };
        assert!(!t.same_limits(&reset), "лимиты кто-то сбросил");
    }

    #[test]
    fn reasons() {
        let why = |slow, fast, temp| table(slow, fast, temp).reason();
        assert_eq!(why(20.0, 22.0, 60.0), (Reason::Nothing, None));
        assert_eq!(why(34.6, 36.0, 70.0), (Reason::Long, Some(35.0)));
        assert_eq!(why(30.0, 44.5, 70.0), (Reason::Peak, Some(45.0)));
        assert_eq!(why(34.6, 44.5, 84.0), (Reason::Temp, Some(85.0)));
    }

    #[test]
    fn failed_curve_is_written_again_but_refused_is_not() {
        assert!(curve_due(true, None) && !curve_due(false, None));
        assert!(curve_due(false, Some("процессор занят, попробую ещё")));
        assert!(!curve_due(false, Some(REFUSED)));
    }

    #[test]
    fn curve_optimizer_encoding() {
        assert_eq!(curve_arg(0), 0);
        assert_eq!(curve_arg(-10), 0xF_FFF6);
        assert_eq!(curve_arg(-30), 0xF_FFE2);
        // у Raven Ridge, Dali и Dragon Range этой команды нет
        for (code, id) in [(13, 0x55), (30, 0x4C), (7, 0), (28, 0)] {
            assert_eq!(family(code).1.unwrap().1.curve, id, "{code}");
        }
    }

    #[test]
    fn tctl_offset_49() {
        assert_eq!(decode_tctl(401 << 21), Some(50.125));
        assert_eq!(decode_tctl(800 << 21 | 1 << 19), Some(51.0));
        assert_eq!(decode_tctl(800 << 21 | 3 << 16), Some(51.0));
        assert_eq!(decode_tctl(400 << 21 | 1 << 16), Some(50.0));
        assert_eq!(decode_tctl(0), None);
        assert_eq!(decode_tctl(u32::MAX), None);
    }

    #[test]
    fn power_scale() {
        assert_eq!(
            (
                tdp(Some(4.5), 5, true),
                tdp(None, 5, true),
                tdp(None, 5, false)
            ),
            (5, 45, 0)
        );
        assert_eq!(tdp(Some(f32::NAN), 5, true), 45);
        assert_eq!(tdp(None, 12, true), 15, "Van Gogh");
        // 45 Вт — как раньше; Strix Halo не упирается в 65; Athlon не уезжает в 65
        assert_eq!(
            (pl_max(45, 54.0), pl_max(120, 140.0), pl_max(15, 25.0)),
            (65, 168, 30)
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            short_name("AMD Ryzen 7 8745HS w/ Radeon 780M Graphics"),
            "AMD Ryzen 7 8745HS"
        );
        assert_eq!(
            short_name("AMD Ryzen 9 7950X 16-Core Processor"),
            "AMD Ryzen 9 7950X 16-Core"
        );
        assert_eq!(
            short_name("AMD Ryzen 5 3500U with Radeon Vega Mobile Gfx"),
            "AMD Ryzen 5 3500U"
        );
    }
}
