//! MSR-регистры Intel и вспомогательная логика CPU (i7-10700K / Comet Lake).
//! Раскладка полей — Intel SDM, таблицы MSR.

use std::arch::x86_64::__cpuid;
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};

use crate::driver::Driver;

pub const MSR_PLATFORM_INFO: u32 = 0x0CE;
pub const MSR_TURBO_RATIO_LIMIT: u32 = 0x1AD;
pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;
pub const MSR_PACKAGE_THERM_STATUS: u32 = 0x1B1;
// BD PROCHOT / POWER_CTL: бит 0 — внешний сигнал троттлинга. На китайских
// мини-ПК плата часто зажимает его постоянно — частота срезается до ~80 %.
pub const MSR_POWER_CTL: u32 = 0x1FC;
// HWP (Hardware P-States): на ноутбуках/N100, где 0x1AD залочен BIOS,
// потолок частоты режется через 0x774 (Max_Performance), EPP — биты 31:24.
// Подписанный модуль IntelMSR 2.2.0 эти регистры пока не пропускает — доступ
// определяется пробой при старте, слой включается сам, если регистр открыт.
pub const MSR_PM_ENABLE: u32 = 0x770; // бит 0 — HWP включён (модулем не читается)
pub const MSR_HWP_CAPABILITIES: u32 = 0x771; // биты 7:0 — Highest_Performance
pub const MSR_HWP_REQUEST: u32 = 0x774; // Min 7:0, Max 15:8, Desired 23:16, EPP 31:24
pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;
pub const MSR_PKG_ENERGY_STATUS: u32 = 0x611;
pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;
pub const MSR_PKG_POWER_INFO: u32 = 0x614;

pub fn cpu_name() -> String {
    let mut name = String::new();
    for leaf in 0x8000_0002u32..=0x8000_0004 {
        let r = __cpuid(leaf);
        for reg in [r.eax, r.ebx, r.ecx, r.edx] {
            let bytes = reg.to_le_bytes();
            name.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    name.trim().trim_matches('\0').to_string()
}

pub fn logical_count() -> u32 {
    let mut si = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut si) };
    si.dwNumberOfProcessors.max(1)
}

/// Выполнить f на указанном логическом процессоре (чтение per-core MSR).
/// cpu ≥ 64 (вторые группы процессоров, широкие Xeon): SetThreadAffinityMask
/// работает только внутри группы — выполняем без привязки, честнее было бы
/// SetThreadGroupAffinity (roadmap).
pub fn on_cpu<T>(cpu: u32, f: impl FnOnce() -> T) -> T {
    if cpu >= 64 {
        return f();
    }
    unsafe {
        let thread = GetCurrentThread();
        let old = SetThreadAffinityMask(thread, 1usize << cpu);
        let r = f();
        if old != 0 {
            SetThreadAffinityMask(thread, old);
        }
        r
    }
}

// --- раскладка полей ---

/// Температура из THERM_STATUS (0x19C/0x1B1): бит 31 — достоверность, биты 23:16 — readout.
pub fn temp_from_status(v: u64, tjmax: u32) -> Option<u32> {
    if (v >> 31) & 1 == 1 {
        Some(tjmax.saturating_sub(((v >> 16) & 0x7F) as u32))
    } else {
        None
    }
}

// --- частота через PDH ---
// '\% Processor Performance' × база = фактическая частота (то, что считает
// Диспетчер задач; проверено 15.12: простой 88–99%, под нагрузкой ~99.7%).
// Мёртвые источники: '\Processor Frequency' (статичный номинал),
// CallNtPowerInformation(CurrentMhz) (всегда 3792), MSR 0x198 биты 15:8
// (при Speed Shift — запрошенный потолок, а не факт).

#[repr(C)]
struct PdhFmtCounterValue {
    c_status: u32,
    _pad: u32,
    double_value: f64,
}

#[link(name = "pdh")]
extern "system" {
    fn PdhOpenQueryW(datasource: *const u16, userdata: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(query: isize, path: *const u16, userdata: usize, counter: *mut isize) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetFormattedCounterValue(
        counter: isize,
        format: u32,
        counter_type: *mut u32,
        value: *mut PdhFmtCounterValue,
    ) -> u32;
}

const PDH_FMT_DOUBLE: u32 = 0x0000_0200;

struct PdhFreq {
    query: isize,
    cores: Vec<isize>,
}

static FREQ: OnceLock<Mutex<Result<PdhFreq, String>>> = OnceLock::new();

/// Частота каждого логического процессора, МГц: '% Processor Performance' × база.
/// base_mhz — базовая частота из 0xCE. Пустой вектор — счётчик недоступен.
pub fn current_freqs_mhz(base_mhz: u32) -> Vec<u32> {
    let cell = FREQ.get_or_init(|| {
        let amd = crate::driver::detect_vendor() == crate::driver::Vendor::Amd;
        let init = (|| {
            let mut query = 0isize;
            unsafe {
                if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                    return Err("PdhOpenQuery не открылся".into());
                }
                let add = |name: String| -> Result<isize, String> {
                    let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
                    let mut h = 0isize;
                    if PdhAddEnglishCounterW(query, w.as_ptr(), 0, &mut h) != 0 {
                        return Err(format!("{name}: счётчик не добавился"));
                    }
                    Ok(h)
                };
                let mut cores = Vec::new();
                if amd {
                    cores.push(add(r"\Processor Information(_Total)\% Processor Performance".into())?);
                } else {
                    for i in 0..logical_count() {
                        cores.push(add(format!(r"\Processor Information(0,{i})\% Processor Performance"))?);
                    }
                }
                // первый collect даёт невалидный сэмпл — делаем прогревочный
                PdhCollectQueryData(query);
                Ok(PdhFreq { query, cores })
            }
        })();
        Mutex::new(init)
    });
    let mut guard = match cell.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Ok(state) = guard.as_mut() else { return Vec::new() };
    unsafe {
        if PdhCollectQueryData(state.query) != 0 {
            return Vec::new();
        }
        state
            .cores
            .iter()
            .map(|&h| {
                let mut v = PdhFmtCounterValue { c_status: 0, _pad: 0, double_value: 0.0 };
                // у rate-счётчиков статус PDH_CSTATUS_NEW_DATA (1) — тоже валидные данные
                if PdhGetFormattedCounterValue(h, PDH_FMT_DOUBLE | 0x8000, std::ptr::null_mut(), &mut v) == 0
                    && v.c_status <= 1
                {
                    (v.double_value * base_mhz as f64 / 100.0).round() as u32
                } else {
                    0
                }
            })
            .collect()
    }
}

/// Множители турбо из 0x1AD: байт на количество активных ядер (1C..8C).
pub fn turbo_ratios(v: u64) -> [u32; 8] {
    let mut out = [0u32; 8];
    for (i, r) in out.iter_mut().enumerate() {
        *r = ((v >> (i * 8)) & 0xFF) as u32;
    }
    out
}

/// Ограничить каждый множитель турбо значением cap.
pub fn clamp_turbo_ratios(v: u64, cap: u32) -> u64 {
    let mut out = v;
    for i in 0..8 {
        let shift = i * 8;
        let r = (out >> shift) & 0xFF;
        if r > cap as u64 {
            out &= !(0xFFu64 << shift);
            out |= (cap as u64) << shift;
        }
    }
    out
}

/// Задать все 8 множителей (по числу активных ядер 1C..8C) явно.
/// MSR 0x1AD целиком занят множителями: 8 байт × 8 бит — собираем с нуля.
pub fn build_turbo_ratios(_v: u64, r: [u8; 8]) -> u64 {
    let mut out = 0u64;
    for (i, x) in r.iter().enumerate() {
        out |= (*x as u64) << (i * 8);
    }
    out
}

// --- HWP 0x774: заменяем только свой байт, остальные поля сохраняем ---

/// Max_Performance из 0x774 (биты 15:8). В рантайме не нужен (пишем, не читаем) —
/// для тестов и диагностики.
#[allow(dead_code)]
pub fn hwp_max_perf(v: u64) -> u32 {
    ((v >> 8) & 0xFF) as u32
}

/// Заменить Max_Performance (биты 15:8), сохранив Min/Desired/EPP/Package.
pub fn hwp_with_max_perf(cur: u64, ratio: u32) -> u64 {
    (cur & !0xFF00) | (((ratio.min(0xFF)) as u64) << 8)
}

/// EPP из 0x774 (биты 31:24).
pub fn hwp_epp(v: u64) -> u8 {
    ((v >> 24) & 0xFF) as u8
}

/// Заменить EPP (биты 31:24), сохранив остальные поля.
pub fn hwp_with_epp(cur: u64, epp: u8) -> u64 {
    (cur & !0xFF00_0000) | ((epp as u64) << 24)
}

/// MSR 0x611: биты 3:0 — единицы мощности (2^-n Вт), биты 12:8 — энергии (2^-n Дж).
pub fn power_unit(v: u64) -> f64 {
    2f64.powi(-((v & 0xF) as i32))
}

/// Единицы энергии: по SDM это 14..=16 (1/16384..1/65536 Дж). Мусор от
/// нестандартного silicon (например 0 → «1.0 Дж» → тысячи ватт) отсекаем.
pub fn energy_unit(v: u64) -> Option<f64> {
    let bits = ((v >> 8) & 0x1F) as i32;
    if (14..=16).contains(&bits) {
        Some(2f64.powi(-bits))
    } else {
        None
    }
}

/// Разбор MSR 0x610 → (PL1 Вт, PL2 Вт, заблокирован BIOS).
pub fn parse_pkg_power_limit(v: u64, unit: f64) -> (f64, f64, bool) {
    let pl1 = (v & 0x7FFF) as f64 * unit;
    let pl2 = ((v >> 32) & 0x7FFF) as f64 * unit;
    let locked = (v >> 31) & 1 == 1;
    (pl1, pl2, locked)
}

/// Запись PL1/PL2 с сохранением битов lock/clamp/время (биты 15/47 — enable).
pub fn build_pkg_power_limit(v: u64, pl1_w: f64, pl2_w: f64, unit: f64) -> u64 {
    let p1 = ((pl1_w / unit).round() as u64).min(0x7FFF);
    let p2 = ((pl2_w / unit).round() as u64).min(0x7FFF);
    let mut n = (v & !0xFFFFu64) | p1 | (1u64 << 15);
    n &= !(0xFFFFu64 << 32);
    n |= (p2 | (1u64 << 15)) << 32;
    n
}

/// TjMax из 0x1A2 (биты 23:16), выполняется на ядре 0.
pub fn tjmax_from_target(v: u64) -> u32 {
    ((v >> 16) & 0xFF) as u32
}

// --- TCC Activation Offset (0x1A2 биты 29:24): температурный предохранитель ---

/// Текущий TCC Activation Offset: троттлинг при TjMax − offset.
pub fn tcc_offset(v: u64) -> u32 {
    ((v >> 24) & 0x3F) as u32
}

/// BIOS залочил TCC offset (бит 31) — запись невозможна.
pub fn tcc_locked(v: u64) -> bool {
    (v >> 31) & 1 == 1
}

/// Новый TCC offset с сохранением остальных полей (TjMax и пр.).
pub fn tcc_with_offset(cur: u64, offset: u32) -> u64 {
    (cur & !(0x3Fu64 << 24)) | (((offset.min(63)) as u64) << 24)
}

// --- OC Mailbox (0x150): смещение напряжения FIVR (андервольт/довольт) ---
// Протокол Intel SDM (MSR_OC_MAILBOX): бит 63 — запуск команды, биты 39:32 —
// команда (0x10 чтение, 0x11 запись), биты 47:40 — домен, биты 31:21 —
// значение: 11-битное дополнение до двух в единицах 1/1.024 мВ. Порядок и
// кодировка сверены с проверенной реализацией intel-undervolt (kitsunyan).

pub const MSR_OC_MAILBOX: u32 = 0x150;
pub const OC_DOMAIN_CORE: u64 = 0;
pub const OC_DOMAIN_CACHE: u64 = 2;

const OC_RUN: u64 = 0x8000_0000_0000_0000;
const OC_CMD_READ: u64 = 0x10;
const OC_CMD_WRITE: u64 = 0x11;

/// Милливольты → 11-битное поле значения (шаг 1/1.024 мВ, two's complement).
fn oc_encode(mv: i32) -> u64 {
    (((((mv as f64) * 1.024).round() as i32) & 0x7FF) as u64) << 21
}

/// Поле значения → милливольты (округление до целого).
fn oc_decode(field: u64) -> i32 {
    let f = (field & 0x7FF) as i32;
    let signed = if f & 0x400 != 0 { f - 0x800 } else { f };
    ((signed as f64) / 1.024).round() as i32
}

fn oc_command(domain: u64, cmd: u64, value: u64) -> u64 {
    OC_RUN | (cmd << 32) | ((domain & 0xFF) << 40) | value
}

/// Текущее смещение напряжения домена, мВ. Команда чтения пишет только
/// команду в mailbox — само напряжение при этом не меняется.
pub fn oc_read_offset(d: &Driver, domain: u64) -> Result<i32, String> {
    d.write_msr(MSR_OC_MAILBOX, oc_command(domain, OC_CMD_READ, 0))?;
    let back = d.read_msr(MSR_OC_MAILBOX)?;
    Ok(oc_decode(back >> 21))
}

/// Записать смещение (мВ) и подтвердить чтением. Err — FIVR заблокирован
/// в BIOS (undervolt protection) или платформа не поддерживает 0x150.
pub fn oc_write_offset(d: &Driver, domain: u64, mv: i32) -> Result<i32, String> {
    d.write_msr(MSR_OC_MAILBOX, oc_command(domain, OC_CMD_WRITE, oc_encode(mv)))?;
    d.write_msr(MSR_OC_MAILBOX, oc_command(domain, OC_CMD_READ, 0))?;
    let back = d.read_msr(MSR_OC_MAILBOX)?;
    let got = oc_decode(back >> 21);
    if got != mv {
        return Err(format!("вернулось {got} мВ вместо {mv} — FIVR заблокирован в BIOS?"));
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turbo_ratios_roundtrip() {
        let v = 0x2A_2B_2C_2D_2E_2F_30_35u64;
        let r = turbo_ratios(v);
        assert_eq!(r[0], 0x35);
        assert_eq!(r[7], 0x2A);
        let clamped = clamp_turbo_ratios(v, 0x2C);
        assert_eq!(turbo_ratios(clamped)[0], 0x2C);
        assert_eq!(turbo_ratios(clamped)[5], 0x2C);
        assert_eq!(turbo_ratios(clamped)[6], 0x2B);
        assert_eq!(turbo_ratios(clamped)[7], 0x2A);
    }

    #[test]
    fn build_turbo_ratios_writes_bytes() {
        let built = build_turbo_ratios(0, [53, 53, 50, 48, 47, 46, 45, 44]);
        assert_eq!(turbo_ratios(built), [53, 53, 50, 48, 47, 46, 45, 44]);
        // регистр целиком — 8 байт множителей, ничего «старшего» не остаётся
        let built2 = build_turbo_ratios(0xFFFF_FFFF_FFFF_FFFF, [40, 40, 40, 40, 40, 40, 40, 40]);
        assert_eq!(built2, 0x2828_2828_2828_2828);
    }

    #[test]
    fn pkg_power_roundtrip() {
        let unit = 0.125;
        let cur = parse_pkg_power_limit(0, unit).0;
        assert_eq!(cur, 0.0);
        let built = build_pkg_power_limit(0, 125.0, 200.0, unit);
        assert_eq!(parse_pkg_power_limit(built, unit), (125.0, 200.0, false));
        let built2 = build_pkg_power_limit(built | (1u64 << 31), 110.0, 190.0, unit);
        assert_eq!(parse_pkg_power_limit(built2, unit), (110.0, 190.0, true));
    }

    #[test]
    fn temps() {
        // readout = tjmax - 45
        let v = (1u64 << 31) | (45u64 << 16);
        assert_eq!(temp_from_status(v, 100), Some(55));
        assert_eq!(temp_from_status(0, 100), None);
    }

    #[test]
    fn hwp_request_fields() {
        // cur: Min=8, Max=43, Desired=0, EPP=128, прочее — старшие биты
        let cur = (8u64) | (43u64 << 8) | (128u64 << 24) | (0x5_0000_0000u64);
        assert_eq!(hwp_max_perf(cur), 43);
        assert_eq!(hwp_epp(cur), 128);
        let capped = hwp_with_max_perf(cur, 20); // фикс 2.0 ГГц на N100
        assert_eq!(hwp_max_perf(capped), 20);
        assert_eq!(hwp_epp(capped), 128);
        assert_eq!(capped & 0xFF, 8); // минимум не тронут
        assert_eq!(capped >> 32, 0x5); // старшие биты на месте
        let epp = hwp_with_epp(capped, 192);
        assert_eq!(hwp_epp(epp), 192);
        assert_eq!(hwp_max_perf(epp), 20);
    }

    #[test]
    fn oc_mailbox_encoding() {
        // единицы 1/1.024 мВ, 11-битное дополнение до двух (по intel-undervolt)
        assert_eq!(oc_encode(-50) >> 21, 2048 - 51);
        assert_eq!(oc_encode(0), 0);
        assert_eq!(oc_encode(50) >> 21, 51);
        assert_eq!(oc_decode(oc_encode(-50) >> 21), -50);
        assert_eq!(oc_decode(oc_encode(50) >> 21), 50);
        assert_eq!(oc_decode(oc_encode(0) >> 21), 0);
        assert_eq!(oc_decode(oc_encode(-120) >> 21), -120);
    }

    #[test]
    fn tcc_offset_fields() {
        let cur = (1u64 << 31) | (100u64 << 16) | (5u64 << 24);
        assert_eq!(tcc_offset(cur), 5);
        assert!(tcc_locked(cur));
        let off = tcc_with_offset(cur & !(1u64 << 31), 25);
        assert_eq!(tcc_offset(off), 25);
        assert_eq!((off >> 16) & 0xFF, 100); // TjMax сохранён
        assert!(!tcc_locked(off));
    }

    #[test]
    fn rapl_registers() {
        // 15.12: константы были перепутаны (0x606 ↔ 0x611) — PL показывал 0.3 Вт.
        assert_eq!(MSR_RAPL_POWER_UNIT, 0x606);
        assert_eq!(MSR_PKG_ENERGY_STATUS, 0x611);
        assert_eq!(power_unit(0x3), 0.125);
        assert_eq!(energy_unit(14 << 8), Some(1.0 / 16384.0));
        assert_eq!(energy_unit(16 << 8), Some(1.0 / 65536.0));
        // мусор в 0x606 (нуль/0x1F) — не «1.0 Дж» с тысячами ватт
        assert_eq!(energy_unit(0), None);
        assert_eq!(energy_unit(0x1F << 8), None);
    }
}
