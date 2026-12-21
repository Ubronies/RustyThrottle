//! Регистры Intel: раскладка полей (Intel SDM, том 4) и привязка к ядру.
//! Белый список подписанного модуля IntelMSR 0.2.12: пишутся 0x610, 0x1A2, 0x1AD, 0x150;
//! читаются ещё 0xCE, 0x19C, 0x1B1, 0x606, 0x611, 0x614, 0x64F. 0x774 (EPP) и 0x1FC закрыты.

use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};

use crate::driver::Driver;

pub const MSR_PLATFORM_INFO: u32 = 0x0CE;
pub const MSR_OC_MAILBOX: u32 = 0x150;
pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;
pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
pub const MSR_TURBO_RATIO_LIMIT: u32 = 0x1AD;
pub const MSR_PACKAGE_THERM_STATUS: u32 = 0x1B1;
pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;
pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;
pub const MSR_PKG_ENERGY_STATUS: u32 = 0x611;
pub const MSR_PKG_POWER_INFO: u32 = 0x614;
pub const MSR_CORE_PERF_LIMIT_REASONS: u32 = 0x64F;

/// Выполнить f на логическом процессоре: регистры ядра читаются там, где идёт поток.
/// shortcut: только первая группа (64 процессора), широким Xeon понадобится SetThreadGroupAffinity.
pub fn on_cpu<T>(cpu: u32, f: impl FnOnce() -> T) -> T {
    if cpu >= 64 {
        return f();
    }
    // SAFETY: псевдохэндл текущего потока, маска возвращается на место
    unsafe {
        let old = SetThreadAffinityMask(GetCurrentThread(), 1usize << cpu);
        let r = f();
        if old != 0 {
            SetThreadAffinityMask(GetCurrentThread(), old);
        }
        r
    }
}

/// Температура из 0x19C/0x1B1: бит 31 — достоверность, биты 22:16 — сколько осталось до TjMax.
pub fn temp_from_status(v: u64, tjmax: u32) -> Option<u32> {
    (v >> 31 & 1 == 1).then(|| tjmax.saturating_sub((v >> 16 & 0x7F) as u32))
}

// --- Множители турбо, 0x1AD: по байту на число активных ядер ---

pub fn turbo_ratios(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// Не выше cap. Считать всегда от заводских: иначе после низкого предела высокий уже не поднимет.
pub fn clamp_turbo_ratios(stock: u64, cap: u8) -> u64 {
    u64::from_le_bytes(stock.to_le_bytes().map(|r| r.min(cap)))
}

// --- Мощность ---

/// 0x606: биты 3:0 — единица мощности, 2^-n Вт.
pub fn power_unit(v: u64) -> f64 {
    2f64.powi(-((v & 0xF) as i32))
}

/// 0x606 (и 0xC0010299 у AMD): биты 12:8 — единица энергии, 2^-n Дж. Значения вне 14..=16 — мусор.
pub fn energy_unit(v: u64) -> Option<f64> {
    let bits = (v >> 8 & 0x1F) as i32;
    (14..=16).contains(&bits).then(|| 2f64.powi(-bits))
}

/// 0x610 → (PL1 Вт, PL2 Вт, закрыт BIOS). Замок у этого регистра в бите 63:
/// бит 31 — замок регистров с одним лимитом (ядра, графика, память).
pub fn parse_pkg_power_limit(v: u64, unit: f64) -> (f64, f64, bool) {
    (
        (v & 0x7FFF) as f64 * unit,
        (v >> 32 & 0x7FFF) as f64 * unit,
        v >> 63 & 1 == 1,
    )
}

/// Новые PL1/PL2 с включёнными лимитами (биты 15 и 47); окна времени и clamp остаются.
pub fn build_pkg_power_limit(v: u64, pl1_w: f64, pl2_w: f64, unit: f64) -> u64 {
    let field = |w: f64| ((w / unit).round() as u64).clamp(1, 0x7FFF) | 1 << 15;
    v & !0xFFFF & !(0xFFFF << 32) | field(pl1_w) | field(pl2_w) << 32
}

// --- Потолок температуры, 0x1A2 ---

pub fn tjmax_from_target(v: u64) -> u32 {
    (v >> 16 & 0xFF) as u32
}

/// На сколько градусов раньше TjMax процессор начинает сбрасывать частоту.
pub fn tcc_offset(v: u64) -> u32 {
    (v >> 24 & 0x3F) as u32
}

pub fn tcc_locked(v: u64) -> bool {
    v >> 31 & 1 == 1
}

pub fn tcc_with_offset(cur: u64, offset: u32) -> u64 {
    cur & !(0x3F << 24) | (offset.min(63) as u64) << 24
}

// --- Напряжение, 0x150: команда в 39:32, домен в 47:40, бит 63 — «выполнить».
// Смещение — 11-битное число со знаком в битах 31:21, шаг 1/1.024 мВ. Ответ: 63 — ещё занят, 39:32 — код ошибки.

pub const OC_DOMAIN_CORE: u64 = 0;
pub const OC_DOMAIN_CACHE: u64 = 2;
const OC_RUN: u64 = 1 << 63;
const OC_READ: u64 = 0x10;
const OC_WRITE: u64 = 0x11;

fn oc_encode(mv: i32) -> u64 {
    ((((mv as f64) * 1.024).round() as i32 & 0x7FF) as u64) << 21
}

fn oc_decode(v: u64) -> i32 {
    let f = (v >> 21 & 0x7FF) as i32;
    let signed = if f & 0x400 != 0 { f - 0x800 } else { f };
    (signed as f64 / 1.024).round() as i32
}

/// Ответ почтового ящика: занят или с ошибкой — напряжение закрыто, а не «ноль милливольт».
fn oc_reply(v: u64) -> Result<u64, String> {
    if v & OC_RUN != 0 {
        return Err("процессор не ответил на команду напряжения".into());
    }
    match v >> 32 & 0xFF {
        0 => Ok(v),
        code => Err(format!("напряжение закрыто в BIOS (код {code})")),
    }
}

fn oc_command(d: &Driver, domain: u64, cmd: u64, value: u64) -> Result<u64, String> {
    d.write_msr(MSR_OC_MAILBOX, OC_RUN | cmd << 32 | domain << 40 | value)?;
    let mut v = d.read_msr(MSR_OC_MAILBOX)?;
    for _ in 0..100 {
        if v & OC_RUN == 0 {
            break;
        }
        std::thread::yield_now();
        v = d.read_msr(MSR_OC_MAILBOX)?;
    }
    oc_reply(v)
}

pub fn oc_read_offset(d: &Driver, domain: u64) -> Result<i32, String> {
    oc_command(d, domain, OC_READ, 0).map(oc_decode)
}

pub fn oc_write_offset(d: &Driver, domain: u64, mv: i32) -> Result<(), String> {
    oc_command(d, domain, OC_WRITE, oc_encode(mv))?;
    let got = oc_read_offset(d, domain)?;
    // округление туда и обратно даёт до 1 мВ
    if (got - mv).abs() > 1 {
        return Err(format!("процессор оставил {got} мВ вместо {mv}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turbo_ratio_bytes() {
        let v = u64::from_le_bytes([53, 48, 47, 46, 45, 44, 43, 42]);
        assert_eq!(
            turbo_ratios(clamp_turbo_ratios(v, 44)),
            [44, 44, 44, 44, 44, 44, 43, 42]
        );
        // от заводских, а не от текущих: 13 → 16 поднимается
        assert_eq!(turbo_ratios(clamp_turbo_ratios(v, 16))[0], 16);
    }

    #[test]
    fn package_limit_roundtrip() {
        let unit = 0.125;
        let window = 0x0042_0000_00DC_0000u64;
        let v = build_pkg_power_limit(window, 125.0, 200.0, unit);
        assert_eq!(parse_pkg_power_limit(v, unit), (125.0, 200.0, false));
        assert_eq!(v & 0x00FF_0000_00FF_0000, window & 0x00FF_0000_00FF_0000);
        assert!(v & 1 << 15 != 0 && v & 1 << 47 != 0);
    }

    #[test]
    fn package_limit_lock_is_bit_63() {
        assert!(parse_pkg_power_limit(1 << 63, 0.125).2);
        assert!(!parse_pkg_power_limit(1 << 31, 0.125).2);
    }

    #[test]
    fn temperatures() {
        assert_eq!(temp_from_status(1 << 31 | 30 << 16, 100), Some(70));
        assert_eq!(temp_from_status(30 << 16, 100), None);
        let v = 100 << 16 | 5 << 24;
        assert_eq!((tjmax_from_target(v), tcc_offset(v)), (100, 5));
        let n = tcc_with_offset(v, 15);
        assert_eq!(
            (tjmax_from_target(n), tcc_offset(n), tcc_locked(n)),
            (100, 15, false)
        );
        assert!(tcc_locked(1 << 31));
    }

    #[test]
    fn units() {
        assert_eq!(power_unit(3), 0.125);
        assert_eq!(energy_unit(14 << 8), Some(2f64.powi(-14)));
        assert_eq!(energy_unit(0), None);
    }

    #[test]
    fn voltage_mailbox() {
        for mv in [-120, -50, -1, 0, 1, 50] {
            assert!((oc_decode(oc_encode(mv)) - mv).abs() <= 1, "{mv}");
        }
        assert!(oc_reply(1 << 63).is_err());
        // закрытый ящик отдаёт код ошибки: раньше это читалось как «0 мВ, всё открыто»
        assert!(oc_reply(7 << 32).is_err());
        assert!(oc_reply(0).is_ok());
    }
}
