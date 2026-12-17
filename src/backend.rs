//! Единый интерфейс бэкенда CPU (CpuBackend) и две реализации:
//! - IntelBackend — MSR через подписанный модуль IntelMSR (msr.rs/control.rs);
//! - AmdBackend — SMU MP1 mailbox + PM Table через подписанный модуль RyzenSMU.
//!
//! Коды SMU-команд и адреса mailbox по семействам сверены с ryzenadj
//! (FlyGoat/RyzenAdj, lib/api.c + lib/nb_smu_ops.c), офсеты PM Table — с
//! геттерами ryzenadj. Адреса mailbox MP1 лежат в whitelist-диапазоне модуля
//! RyzenSMU (0x3B10000–0x3B10FF0), поэтому MP1-протокол выполняется у нас в
//! Rust через ioctl_read/write_smu_register. Все вызовы модуля — под
//! глобальным мьютексом "\BaseNamedObjects\Access_PCI" (требование модуля).

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::control::{self, AppState, Settings};
use crate::driver::Driver;
use crate::msr;

/// Возможности активного бэкенда — управляют UI и применением настроек.
pub struct Caps {
    pub vendor: &'static str,
    pub codename: &'static str,
    /// Запись лимитов мощности (Intel 0x610 / AMD STAPM+PPT).
    pub limits_supported: bool,
    /// Сдвиг напряжения: Intel FIVR (0x150) / AMD Curve Optimizer (не в v0.2.0).
    pub co_supported: bool,
    /// Фиксация частоты (Intel 0x1AD) — на AMD нет.
    pub freq_cap_supported: bool,
    /// Потолок температуры (Intel TCC 0x1A2 / AMD Tctl Limit через SMU).
    pub temp_limit_supported: bool,
}

/// Показания телеметрии: (температура °C, потребление Вт) — None нет источника.
pub type Telemetry = (Option<f32>, Option<f32>);

pub trait CpuBackend: Send + Sync {
    fn caps(&self) -> &Caps;
    /// База для PDH-расчёта частоты, МГц (0 — источника нет).
    fn base_mhz(&self, st: &AppState) -> u32;
    /// (температура пакета, потребление Вт)
    fn read_telemetry(&self, d: &Driver, st: &AppState) -> Telemetry;
    /// Температуры всех логических ядер (для «Дополнительно»).
    fn core_temps(&self, d: &Driver, n: usize, tjmax: u32) -> Vec<u32>;
    /// Применить настройки из Settings (турбо/PL/напряжение/TCC или STAPM/PPT/Tctl).
    fn apply(&self, d: &Driver, s: &Settings, st: &AppState, log: &mut dyn FnMut(String));
    /// Строки диагностики для selftest (только чтение).
    fn selftest_info(&self, d: &Driver) -> Vec<String>;
    /// AMD-специфика (STAPM-лимит и пр.), None на Intel.
    fn as_amd(&self) -> Option<&AmdBackend> {
        None
    }
}

// --- IntelBackend -------------------------------------------------------------

pub struct IntelBackend {
    caps: Caps,
    /// Дельта счётчика энергии RAPL для расчёта ватт между тиками.
    prev_energy: Mutex<Option<(u32, Instant)>>,
}

impl IntelBackend {
    pub fn new() -> Self {
        Self {
            caps: Caps {
                vendor: "intel",
                codename: "",
                limits_supported: true,
                co_supported: true, // FIVR 0x150 — включается флагом fivr-unlocked
                freq_cap_supported: true,
                temp_limit_supported: true,
            },
            prev_energy: Mutex::new(None),
        }
    }
}

impl Default for IntelBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuBackend for IntelBackend {
    fn caps(&self) -> &Caps {
        &self.caps
    }

    fn base_mhz(&self, st: &AppState) -> u32 {
        *st.base_mhz.lock().unwrap()
    }

    fn read_telemetry(&self, d: &Driver, st: &AppState) -> Telemetry {
        let tjmax = *st.tjmax.lock().unwrap();
        // tjmax == 0 (0x1A2 не читается) → температуры фикция; сбой чтения
        // 0x1B1 → None («—» в UI), а не честные «0 °C»
        let pkg = if tjmax > 0 {
            msr::temp_from_status(
                d.read_msr(msr::MSR_PACKAGE_THERM_STATUS).unwrap_or(0),
                tjmax,
            )
            .map(|t| t as f32)
        } else {
            None
        };
        let mut watts = None;
        if let Ok(u) = d.read_msr(msr::MSR_RAPL_POWER_UNIT) {
            if let Some(unit) = msr::energy_unit(u) {
                let e = d.read_msr(msr::MSR_PKG_ENERGY_STATUS).unwrap_or(0) as u32;
                let now = Instant::now();
                if let Some((pe, pt)) = self.prev_energy.lock().unwrap().replace((e, now)) {
                    let raw = if e >= pe { e - pe } else { (u32::MAX - pe) + e + 1 };
                    let dt = now.duration_since(pt).as_secs_f64();
                    if dt > 0.2 {
                        // кламп как у AMD-пути: мусор счётчика не рисует тысячи ватт
                        watts = Some(((raw as f64 * unit / dt) as f32).clamp(0.0, 1500.0));
                    }
                }
            }
        }
        (pkg, watts)
    }

    fn core_temps(&self, d: &Driver, n: usize, tjmax: u32) -> Vec<u32> {
        (0..n)
            .map(|i| {
                msr::on_cpu(i as u32, || d.read_msr(msr::MSR_IA32_THERM_STATUS))
                    .ok()
                    .and_then(|v| msr::temp_from_status(v, tjmax))
                    .unwrap_or(0) as u32
            })
            .collect()
    }

    fn apply(&self, d: &Driver, s: &Settings, st: &AppState, log: &mut dyn FnMut(String)) {
        let stock = *st.stock_ratios.lock().unwrap();
        let hwp = *st.hwp_stock.lock().unwrap();
        let fivr = st.fivr_unlocked.load(Ordering::Relaxed);
        let bd = st.bd_prochot_unlocked.load(Ordering::Relaxed);
        let tjmax = *st.tjmax.lock().unwrap();
        let base_ratio = (*st.base_mhz.lock().unwrap() / 100) as u8;
        control::apply(d, s, stock, base_ratio, hwp, fivr, bd, tjmax, log);
    }

    fn selftest_info(&self, _d: &Driver) -> Vec<String> {
        Vec::new() // Intel selftest печатает сам (main.rs)
    }
}

// --- AmdBackend ---------------------------------------------------------------

/// Mailbox MP1 SMU (адреса из ryzenadj lib/nb_smu_ops.c).
#[derive(Clone, Copy)]
struct Mailbox {
    msg: u32,
    rsp: u32,
    args: u32,
}

const MP1_1: Mailbox = Mailbox { msg: 0x3B10528, rsp: 0x3B10564, args: 0x3B10998 }; // Renoir/Cezanne/Zen1
const MP1_2: Mailbox = Mailbox { msg: 0x3B10528, rsp: 0x3B10578, args: 0x3B10998 }; // Rembrandt/Phoenix/HawkPoint
const MP1_3: Mailbox = Mailbox { msg: 0x3B10928, rsp: 0x3B10978, args: 0x3B10998 }; // Strix Point/Halo/Krackan
const MP1_4: Mailbox = Mailbox { msg: 0x3B10530, rsp: 0x3B1057C, args: 0x3B109C4 }; // Dragon Range

/// Набор SMU-команд семейства (коды из ryzenadj lib/api.c).
#[derive(Clone, Copy)]
struct CmdSet {
    stapm: u32,
    fast: u32,
    slow: u32,
    tctl: u32,
}

const CMD_APU_MODERN: CmdSet = CmdSet { stapm: 0x14, fast: 0x15, slow: 0x16, tctl: 0x19 }; // Renoir..StrixHalo
const CMD_ZEN1_APU: CmdSet = CmdSet { stapm: 0x1a, fast: 0x1b, slow: 0x1c, tctl: 0x1f }; // Raven/Picasso/Dali
const CMD_APU_DG: CmdSet = CmdSet { stapm: 0x4f, fast: 0x3e, slow: 0x5f, tctl: 0x3f }; // Dragon Range

/// Кодовые имена из RyzenSMU.p (enum CodeName).
fn codename_name(id: u32) -> &'static str {
    match id {
        0 => "Colfax",
        1 => "Renoir",
        2 => "Picasso",
        3 => "Matisse",
        4 => "Threadripper",
        5 => "CastlePeak",
        6 => "RavenRidge",
        7 => "RavenRidge2",
        8 => "SummitRidge",
        9 => "PinnacleRidge",
        10 => "Rembrandt",
        11 => "Vermeer",
        12 => "Vangogh",
        13 => "Cezanne",
        14 => "Milan",
        15 => "Dali",
        16 => "Raphael",
        17 => "GraniteRidge",
        18 => "Naples",
        19 => "FireFlight",
        20 => "Rome",
        21 => "Chagall",
        22 => "Lucienne",
        23 => "Phoenix",
        24 => "Phoenix2",
        25 => "Mendocino",
        26 => "Genoa",
        27 => "StormPeak",
        28 => "DragonRange",
        29 => "Mero",
        30 => "HawkPoint",
        31 => "StrixPoint",
        32 => "StrixHalo",
        33 => "KrackanPoint",
        34 => "KrackanPoint2",
        35 => "Turin",
        36 => "TurinD",
        37 => "Bergamo",
        38 => "ShimadaPeak",
        39 => "Carrizo",
        40 => "BristolRidge",
        41 => "StoneyRidge",
        _ => "Unknown",
    }
}

/// (mailbox, набор команд) семейства; None — только телеметрия
/// (десктопные Ryzen и неизвестные модели: ryzenadj не поддерживает запись).
fn command_setup(code: u32) -> Option<(Mailbox, CmdSet)> {
    match code {
        // Renoir-группа APU (MP1 0x14..)
        1 | 22 | 13 => Some((MP1_1, CMD_APU_MODERN)), // Renoir, Lucienne, Cezanne
        10 | 12 | 25 | 23 | 24 | 30 | 29 => Some((MP1_2, CMD_APU_MODERN)), // Rembrandt, Vangogh, Mendocino, Phoenix, Phoenix2, HawkPoint, Mero
        31 | 32 | 33 | 34 => Some((MP1_3, CMD_APU_MODERN)), // StrixPoint/Halo, KrackanPoint(2)
        // Zen1/Zen2 APU (MP1 0x1a..)
        6 | 7 | 2 | 15 | 19 => Some((MP1_1, CMD_ZEN1_APU)),
        // Dragon Range
        28 => Some((MP1_4, CMD_APU_DG)),
        _ => None, // десктоп и серверы: только телеметрия
    }
}

/// Офсеты PM Table (из геттеров ryzenadj api.c): (Tctl limit, Tctl value).
fn pm_table_offsets(table_ver: u32) -> Option<(usize, usize)> {
    match table_ver {
        // Zen1/Zen2 APU-таблицы + StrixHalo
        0x1E0001..=0x1E000A | 0x1E0101 | 0x64020C => Some((0x58, 0x5C)),
        // Dragon Range / Raphael
        0x540208 => Some((0x28, 0x2C)),
        // Renoir-эра современные таблицы (Cezanne/Rembrandt/Phoenix/HawkPoint/StrixPoint/Krackan)
        0x370000..=0x370005 | 0x3F0000 | 0x400001..=0x400005 | 0x450004 | 0x450005 | 0x4C0003..=0x4C0009 | 0x5D0008..=0x5D000B | 0x650005 => {
            Some((0x40, 0x44))
        }
        _ => None,
    }
}

fn registry_mhz() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    let mut value = 0u32;
    let mut size = 4;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0").as_ptr(),
            w!("~MHz").as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(),
            (&mut value as *mut u32).cast(), &mut size,
        )
    };
    (result == 0 && (400..=8000).contains(&value)).then_some(value)
}

pub fn mobile_amd(signature: u32) -> bool {
    let family = ((signature >> 8) & 15) + ((signature >> 20) & 255);
    let model = ((signature >> 12) & 0xf0) | ((signature >> 4) & 15);
    matches!((family, model), (0x19, 0x40..=0x7f) | (0x17, 0x60..=0x6f))
}

fn decode_tctl(raw: u32) -> Option<f32> {
    let mut t = ((raw >> 21) & 0x7ff) as f32 * 0.125;
    if raw & (1 << 19) != 0 { t -= 49.0; }
    (t > 0.0 && t < 130.0).then_some(t)
}

struct AmdEnergy {
    driver: Driver,
    unit: f64,
    prev: (u32, Instant),
}

impl AmdEnergy {
    fn open() -> Result<Self, String> {
        let driver = Driver::amd_energy()?;
        let unit = msr::energy_unit(driver.read_msr(0xc0010299)?)
            .ok_or("некорректные единицы энергии (0xc0010299)")?;
        let prev = (driver.read_msr(0xc001029b)? as u32, Instant::now());
        Ok(Self { driver, unit, prev })
    }

    fn watts(&mut self) -> Option<f32> {
        let current = self.driver.read_msr(0xc001029b).ok()? as u32;
        let now = Instant::now();
        let (old, time) = std::mem::replace(&mut self.prev, (current, now));
        package_watts(old, current, self.unit, now.duration_since(time).as_secs_f64())
    }
}

fn package_watts(old: u32, new: u32, unit: f64, seconds: f64) -> Option<f32> {
    if seconds < 0.2 { return None; }
    let watts = (new.wrapping_sub(old) as f64 * unit / seconds) as f32;
    (watts > 0.0 && watts < 1500.0).then_some(watts)
}

pub struct AmdBackend {
    energy: Mutex<Option<AmdEnergy>>,
    caps: Caps,
    code: u32,
    mailbox: Option<(Mailbox, CmdSet)>,
    table_ver: u32,
    base: u32,
    /// fallback: модуль RyzenSMU не поднялся — apply всё равно держит частоту
    /// через Windows-политику (dry_run ≠ fallback: dry-run только печатает).
    fallback: bool,
    stapm_limit: Option<f32>,
    dry_run: bool,
}

impl AmdBackend {
    /// Инициализация на живом железе: кодовое имя + PM Table (версия и STAPM).
    pub fn init(d: &Driver) -> Result<AmdBackend, String> {
        pci_lock(|| {
            let mut out = [0u64; 1];
            let n = d.raw("ioctl_get_code_name", &[], &mut out)?;
            if n != 1 {
                return Err(format!("ioctl_get_code_name: получено {n} значений"));
            }
            let code = out[0] as u32;

            let mut out2 = [0u64; 2];
            if d.raw("ioctl_resolve_pm_table", &[], &mut out2).is_err() {
                return Ok((code, 0, None));
            }
            let table_ver = out2[0] as u32;

            // текущий STAPM-лимит (офсет 0x0, float Вт) — «заводской TDP» для шкалы
            if d.raw("ioctl_update_pm_table", &[], &mut []).is_err() {
                return Ok((code, table_ver, None));
            }
            let mut t = [0u64; 2];
            let stapm = match d.raw("ioctl_read_pm_table", &[], &mut t) {
                Ok(n) if n >= 1 => {
                    let v = f32::from_le_bytes(((t[0] & 0xFFFF_FFFF) as u32).to_le_bytes());
                    // фильтр: не-STAPM мусор (0.0, 1e-42 finite) валит шкалу в 0
                    (v.is_finite() && (5.0..250.0).contains(&v)).then_some(v)
                }
                _ => None,
            };
            Ok((code, table_ver, stapm))
        })
        .map(|(code, table_ver, stapm)| Self::build(code, table_ver, false, stapm, false))
    }

    /// Для --dry-run-amd: без драйвера и железа.
    pub fn dry_run(code: u32) -> AmdBackend {
        Self::build(code, 0, true, None, false)
    }

    /// Аварийный бэкенд: модуль RyzenSMU не инициализировался — без телеметрии.
    /// В apply Windows-политика частоты всё равно работает (железа не требует).
    pub fn fallback() -> AmdBackend {
        Self::build(255, 0, true, None, true)
    }

    fn build(code: u32, table_ver: u32, dry_run: bool, stapm_limit: Option<f32>, fallback: bool) -> AmdBackend {
        let setup = command_setup(code);
        let base = registry_mhz().unwrap_or_else(|| {
            let r = if std::arch::x86_64::__cpuid(0).eax >= 0x16 {
                std::arch::x86_64::__cpuid(0x16).eax
            } else { 0 };
            // лист 0x16 бывает нулём/мусором (hypervisor, кривой BIOS) —
            // валидируем как registry-путь
            if (400..=8000).contains(&r) { r } else { 0 }
        });
        AmdBackend {
            energy: Mutex::new(if dry_run { None } else { AmdEnergy::open().ok() }),
            caps: Caps {
                vendor: "amd",
                codename: codename_name(code),
                limits_supported: setup.is_some(),
                co_supported: false, // Curve Optimizer: протокол не верифицирован — честно блокируем
                freq_cap_supported: !dry_run && base > 0,
                temp_limit_supported: setup.is_some(),
            },
            code,
            mailbox: setup,
            table_ver,
            base,
            stapm_limit,
            dry_run,
            fallback,
        }
    }

    fn offsets(&self) -> Option<(usize, usize)> {
        pm_table_offsets(self.table_ver)
    }

    /// Формирование списка SMU-команд по Settings (общее для apply и dry-run).
    fn build_commands(&self, s: &Settings) -> Vec<String> {
        let mut cmds = Vec::new();
        let Some((_, set)) = self.mailbox else { return cmds };
        let mw = |w: f64| (w * 1000.0).round() as u32;
        if let Some(pl1) = s.pl1 {
            cmds.push(format!(
                "STAPM limit = {:.0} Вт (msg #{:#04x}, значение {} мВт)",
                pl1, set.stapm, mw(pl1)
            ));
            cmds.push(format!(
                "Slow PPT limit = {:.0} Вт (msg #{:#04x}, значение {} мВт)",
                pl1, set.slow, mw(pl1)
            ));
        }
        if let Some(pl2) = s.pl2 {
            cmds.push(format!(
                "Fast PPT limit = {:.0} Вт (msg #{:#04x}, значение {} мВт)",
                pl2, set.fast, mw(pl2)
            ));
        }
        if let Some(t) = s.tctl_target {
            cmds.push(format!("Tctl limit = {t} °C (msg #{:#04x})", set.tctl));
        }
        cmds
    }

    /// Текущий STAPM-лимит (заводской TDP), Вт.
    pub fn stapm_limit(&self) -> Option<f32> {
        self.stapm_limit
    }

    /// Команды, которые были бы отправлены (для --dry-run-amd).
    pub fn dry_log(&self, s: &Settings) -> Vec<String> {
        self.build_commands(s)
    }

    /// Обновить PM Table в SMU и прочитать первую страницу (телеметрия).
    fn read_pm(&self, d: &Driver) -> Telemetry {
        if self.dry_run {
            return (None, None);
        }
        let mut temp = None;
        let mut watts = self.energy.lock().unwrap().as_mut().and_then(AmdEnergy::watts);
        let _ = pci_lock(|| {
            temp = reg_read(d, 0x00059800).ok().and_then(decode_tctl);
            if temp.is_some() && watts.is_some() { return Ok(()); }
            d.raw("ioctl_update_pm_table", &[], &mut [])?;
            let mut out = [0u64; 16]; // 128 байт хватает на офсеты до 0x5C
            let n = d.raw("ioctl_read_pm_table", &[], &mut out)?;
            // ячейки u64 → байты → f32 (LE)
            let mut bytes = Vec::with_capacity(n * 8);
            for cell in &out[..n] {
                bytes.extend_from_slice(&cell.to_le_bytes());
            }
            let f = |off: usize| -> Option<f32> {
                if off + 4 <= bytes.len() {
                    Some(f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()))
                } else {
                    None
                }
            };
            // Живое потребление: STAPM current (офсет 0x4) — только при
            // распознанной версии таблицы: на новой раскладке это произвольное
            // поле, и мусор рисовался бы как «пакет N Вт»
            if self.offsets().is_some() {
                watts = watts.or_else(|| f(0x4).filter(|v| *v > 0.1 && *v < 250.0));
            }
            if let Some((_, t_off)) = self.offsets() {
                temp = temp.or_else(|| f(t_off).filter(|v| *v > 20.0 && *v < 110.0));
            }
            Ok::<(), String>(())
        });
        (temp, watts)
    }
}

impl CpuBackend for AmdBackend {
    fn caps(&self) -> &Caps {
        &self.caps
    }

    fn base_mhz(&self, _st: &AppState) -> u32 {
        self.base
    }

    fn read_telemetry(&self, d: &Driver, _st: &AppState) -> Telemetry {
        self.read_pm(d)
    }

    fn as_amd(&self) -> Option<&AmdBackend> {
        Some(self)
    }

    fn core_temps(&self, _: &Driver, _: usize, _: u32) -> Vec<u32> {
        Vec::new()
    }

    fn apply(&self, d: &Driver, s: &Settings, _st: &AppState, log: &mut dyn FnMut(String)) {
        if self.dry_run && !self.fallback {
            for line in self.build_commands(s) {
                log(line);
            }
            return;
        }
        // Windows-политика не требует железа — работает и в fallback
        // (модуль RyzenSMU не поднялся): раньше «турбо выкл» молча не делал ничего
        if let Some(off) = s.turbo_off {
            let mhz = if off { self.base } else {
                s.turbo_ratios.map(|v| v[0] as u32 * 100).unwrap_or(0)
            };
            match crate::power::apply_policy(mhz, Some(!off)) {
                Ok(()) if off => log("Windows: буст отключён".into()),
                Ok(()) if mhz == 0 => log("Windows: без потолка частоты".into()),
                Ok(()) => log(format!("Windows: до {mhz} МГц")),
                Err(e) => log(format!("Ошибка настройки частоты Windows: {e}")),
            }
        }
        let Some((mb, set)) = self.mailbox else {
            if self.fallback {
                log("AMD: SMU недоступен — ватты не применяются, частота держится профилем Windows".into());
            } else {
                log(format!(
                    "AMD {}: лимиты мощности SMU недоступны",
                    self.caps.codename
                ));
            }
            return;
        };
        let mw = |w: f64| (w * 1000.0).round() as i64;
        // Порядок важен: пик ≥ slow ≥ sustained, поэтому Fast → Slow → STAPM
        if let Some(pl2) = s.pl2 {
            let mut args = [mw(pl2) as u32, 0, 0, 0, 0, 0];
            match smu_send(d, &mb, set.fast, &mut args) {
                Ok(1) => log(format!("Fast PPT: {:.0} Вт", pl2)),
                Ok(rsp) => log(format!("Fast PPT: SMU отклонил (ответ {rsp:#x})")),
                Err(e) => log(format!("Fast PPT: {e}")),
            }
        }
        if let Some(pl1) = s.pl1 {
            let mut args = [mw(pl1) as u32, 0, 0, 0, 0, 0];
            match smu_send(d, &mb, set.slow, &mut args) {
                Ok(1) => log(format!("Slow PPT: {:.0} Вт", pl1)),
                Ok(rsp) => log(format!("Slow PPT: SMU отклонил (ответ {rsp:#x})")),
                Err(e) => log(format!("Slow PPT: {e}")),
            }
            let mut args = [mw(pl1) as u32, 0, 0, 0, 0, 0];
            match smu_send(d, &mb, set.stapm, &mut args) {
                Ok(1) => log(format!("STAPM: {:.0} Вт", pl1)),
                Ok(rsp) => log(format!("STAPM: SMU отклонил (ответ {rsp:#x})")),
                Err(e) => log(format!("STAPM: {e}")),
            }
        }
        if let Some(t) = s.tctl_target {
            let mut args = [t as u32, 0, 0, 0, 0, 0];
            match smu_send(d, &mb, set.tctl, &mut args) {
                Ok(1) => log(format!("Tctl limit: {t} °C")),
                Ok(rsp) => log(format!("Tctl limit: SMU отклонил (ответ {rsp:#x})")),
                Err(e) => log(format!("Tctl limit: {e}")),
            }
        }
    }

    fn selftest_info(&self, d: &Driver) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!("Кодовое имя SMU: {} (id {})", self.caps.codename, self.code));
        lines.push(format!("PM Table версия: {:#x}", self.table_ver));
        match self.offsets() {
            Some((lo, hi)) => lines.push(format!("Офсеты PM Table: Tctl limit {lo:#x}, Tctl value {hi:#x}")),
            None => lines.push("Офсеты PM Table: неизвестная версия, Tctl через SMN".into()),
        }
        match self.mailbox {
            Some((mb, set)) => {
                lines.push(format!(
                    "Mailbox MP1: msg {:#x} rsp {:#x} args {:#x}; команды: stapm {:#x} fast {:#x} slow {:#x} tctl {:#x}",
                    mb.msg, mb.rsp, mb.args, set.stapm, set.fast, set.slow, set.tctl
                ));
            }
            None => lines.push("Запись лимитов для этого семейства не поддерживается (только телеметрия)".into()),
        }
        lines.push(format!("База частоты PDH: {} МГц", self.base));
        lines.push(format!(
            "STAPM-лимит (заводской TDP): {} Вт",
            self.stapm_limit.map(|v| v.to_string()).unwrap_or_else(|| "—".into())
        ));
        lines.push(format!("AMD RAPL: {}", self.energy.lock().unwrap().is_some()));
        let _ = msr::current_freqs_mhz(self.base);
        std::thread::sleep(std::time::Duration::from_millis(650));
        lines.push(format!("PDH (_Total): {:?} МГц", msr::current_freqs_mhz(self.base).first()));
        let (t, w) = self.read_pm(d);
        lines.push(format!(
            "Телеметрия: Tctl {} °C, пакет {} Вт",
            t.map(|v| v.to_string()).unwrap_or_else(|| "—".into()),
            w.map(|v| v.to_string()).unwrap_or_else(|| "—".into())
        ));
        lines
    }
}

// --- Служебное: мьютекс Access_PCI и MP1-протокол -------------------------------

/// Глобальный именованный мьютекс "\BaseNamedObjects\Access_PCI" — требование
/// модуля (сериализует доступ к PCI config space между процессами).
fn pci_lock<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    static HANDLE_CELL: OnceLock<isize> = OnceLock::new();
    let h = *HANDLE_CELL.get_or_init(|| {
        unsafe { CreateMutexW(None, false, w!("Access_PCI")) }
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    });
    if h != 0 {
        let handle = HANDLE(h as *mut _);
        unsafe {
            if !matches!(WaitForSingleObject(handle, 500).0, 0 | 0x80) {
                return Err("Access_PCI: шина занята".into());
            }
        }
        let r = f();
        unsafe {
            let _ = ReleaseMutex(handle);
        }
        r
    } else {
        Err("Access_PCI: нет доступа к мьютексу".into())
    }
}

/// Чтение SMU-регистра через модуль (адреса 0x3B1xxxx в whitelist-диапазоне).
fn reg_read(d: &Driver, addr: u32) -> Result<u32, String> {
    let mut out = [0u64; 1];
    let n = d.raw("ioctl_read_smu_register", &[addr as u64], &mut out)?;
    if n != 1 {
        return Err(format!("ioctl_read_smu_register {addr:#x}: получено {n} ячеек"));
    }
    Ok(out[0] as u32)
}

fn reg_write(d: &Driver, addr: u32, val: u32) -> Result<(), String> {
    d.raw("ioctl_write_smu_register", &[addr as u64, val as u64], &mut [])?;
    Ok(())
}

/// SMU MP1-протокол (шаги из ryzenadj smu_service_req / RyzenSMU.p send_command).
/// Возвращает код ответа SMU (1 = OK).
fn smu_send(d: &Driver, mb: &Mailbox, msg: u32, args: &mut [u32; 6]) -> Result<u32, String> {
    if msg > 0xFF {
        return Err("команда SMU > 0xFF не поддерживается модулем".into());
    }
    pci_lock(|| {
        // 1. Дождаться RSP != 0 (предыдущая команда завершена)
        let mut rsp = 0u32;
        for _ in 0..3000 {
            rsp = reg_read(d, mb.rsp)?;
            if rsp != 0 {
                break;
            }
        }
        if rsp == 0 {
            return Err("SMU занят (RSP=0)".into());
        }
        // 2. Обнулить RSP
        reg_write(d, mb.rsp, 0)?;
        // 3. Аргументы
        for i in 0..6usize {
            reg_write(d, mb.args + 4 * i as u32, args[i])?;
        }
        // 4. Команда
        reg_write(d, mb.msg, msg)?;
        // 5. Дождаться ответа
        rsp = 0;
        for _ in 0..3000 {
            rsp = reg_read(d, mb.rsp)?;
            if rsp != 0 {
                break;
            }
        }
        if rsp == 0 {
            return Err("SMU не ответил".into());
        }
        // 6. Прочитать аргументы-ответы
        for i in 0..6usize {
            args[i] = reg_read(d, mb.args + 4 * i as u32)?;
        }
        Ok(rsp)
    })
}

#[cfg(test)]
mod amd_tests {
    use super::*;
    #[test]
    fn mobile_signatures() {
        for sig in [0xa70f41, 0xa40f00, 0xa70ff0, 0x860f10] {
            assert!(mobile_amd(sig));
        }
        assert!(!mobile_amd(0xa20f10));
    }
    #[test]
    fn thermal_offset_and_invalid_samples() {
        assert_eq!(decode_tctl(401 << 21), Some(50.125));
        assert_eq!(decode_tctl((800 << 21) | (1 << 19)), Some(51.0));
        assert_eq!(decode_tctl(0), None);
        assert_eq!(decode_tctl(u32::MAX), None);
    }
    #[test]
    fn energy_wrap_and_short_interval() {
        assert_eq!(package_watts(u32::MAX - 15, 16, 0.5, 2.0), Some(8.0));
        assert_eq!(package_watts(0, 1, 0.5, 0.01), None);
    }
}
