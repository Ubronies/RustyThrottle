//! Ограничение максимальной частоты через схему электропитания Windows
//! (PROCFREQMAX) — фоллбэк для CPU, где запись множителей недоступна
//! (Alder Lake-N и др.: 0x1AD нет физически, 0x774 закрыт подписанным модулем).
//! Работает без драйвера: powrprof.dll, значения AC и DC, применяется сразу
//! (PowerSetActiveScheme). 0 = без ограничения.

use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::core::GUID;
use windows_sys::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex,
};

const SUB_PROCESSOR: &str = "54533251-82be-4824-96c1-47b60b740d00";
const PROCFREQMAX: &str = "75b0ae3f-bce0-45a7-8c89-c9611c25e100";

const PERFBOOSTMODE: &str = "be337238-0d82-4146-a960-4f3749d470c7";

// Явный выбор режима всегда активирует схему. Watchdog проверяет реальные AC/DC.
static POLICY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static EXITING: AtomicBool = AtomicBool::new(false);
static USED: AtomicBool = AtomicBool::new(false);
static AMD_BOOST_OFF: AtomicBool = AtomicBool::new(false);
// Исходные значения AC/DC, сохраняются при ПЕРВОЙ записи каждого ключа:
// restore при выходе возвращает именно их, а не константы (сток Windows
// часто PerfBoostMode = 2 «Aggressive», раньше писали 1 «Enabled»).
static ORIG_FREQ: std::sync::Mutex<Option<(u32, u32)>> = std::sync::Mutex::new(None);
static ORIG_BOOST: std::sync::Mutex<Option<(u32, u32)>> = std::sync::Mutex::new(None);

/// После завершения клиентской сессии служба продолжает обслуживать входы.
pub fn reset_session() {
    reset_on_exit();
    USED.store(false, Ordering::Relaxed);
    EXITING.store(false, Ordering::Relaxed);
    force_next();
}

pub fn reset_on_exit() {
    let _guard = POLICY_LOCK.lock().unwrap();
    EXITING.store(true, Ordering::Relaxed);
    if USED.load(Ordering::Relaxed) {
        let freq = ORIG_FREQ.lock().unwrap().take();
        let boost = ORIG_BOOST.lock().unwrap().take();
        if freq.is_some() || boost.is_some() {
            let _ = restore_policy(freq, boost);
        }
    }
}

static FORCE: AtomicBool = AtomicBool::new(true);

pub fn force_next() {
    FORCE.store(true, Ordering::Relaxed);
}

/// GUID из канонической строки (раскладка байтов — как windows-core GUID).
fn guid(s: &str) -> Result<GUID, String> {
    let v = u128::from_str_radix(&s.replace('-', ""), 16).map_err(|e| format!("GUID {s}: {e}"))?;
    Ok(GUID {
        data1: (v >> 96) as u32,
        data2: ((v >> 80) & 0xffff) as u16,
        data3: ((v >> 64) & 0xffff) as u16,
        data4: (v as u64).to_be_bytes(),
    })
}

fn check(name: &str, code: u32) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{name}: ошибка {code}"))
    }
}

pub fn set_max_mhz(mhz: u32) -> Result<(), String> {
    apply_policy(mhz, None)
}

/// None оставляет политику буста Windows как есть (управление через Intel MSR).
pub fn apply_policy(mhz: u32, boost: Option<bool>) -> Result<(), String> {
    let _guard = POLICY_LOCK.lock().unwrap();
    if EXITING.load(Ordering::Relaxed) {
        // Честный отказ вместо «Ok»: watchdog не логирует фиктивное «применено»
        return Err("программа завершается".into());
    }
    write_policy(mhz, boost)
}

fn write_policy(mhz: u32, boost: Option<bool>) -> Result<(), String> {
    let subgroup = guid(SUB_PROCESSOR)?;
    let freq = guid(PROCFREQMAX)?;
    let mode = guid(PERFBOOSTMODE)?;
    let mut scheme = std::ptr::null_mut();
    unsafe {
        let root = std::ptr::null_mut();
        check(
            "PowerGetActiveScheme",
            PowerGetActiveScheme(root, &mut scheme),
        )?;
        let force = FORCE.swap(false, Ordering::Relaxed);
        let result = (|| {
            let mut changed = false;
            for (key, value, orig_slot) in [
                (&freq, Some(mhz), &ORIG_FREQ),
                (&mode, boost.map(u32::from), &ORIG_BOOST),
            ] {
                let Some(value) = value else { continue };
                let (mut ac, mut dc) = (0, 0);
                let read_ok = PowerReadACValueIndex(root, scheme, &subgroup, key, &mut ac) == 0
                    && PowerReadDCValueIndex(root, scheme, &subgroup, key, &mut dc) == 0;
                // первый раз видим этот ключ — запоминаем исходные AC/DC
                if read_ok && orig_slot.lock().unwrap().is_none() {
                    *orig_slot.lock().unwrap() = Some((ac, dc));
                }
                if !force && read_ok && ac == value && dc == value {
                    continue;
                }
                check(
                    "AC",
                    PowerWriteACValueIndex(root, scheme, &subgroup, key, value),
                )?;
                check(
                    "DC",
                    PowerWriteDCValueIndex(root, scheme, &subgroup, key, value),
                )?;
                changed = true;
            }
            if changed {
                check("PowerSetActiveScheme", PowerSetActiveScheme(root, scheme))?;
            }
            Ok(())
        })();
        windows_sys::Win32::Foundation::LocalFree(scheme.cast());
        if result.is_err() {
            force_next();
        } else {
            USED.store(true, Ordering::Relaxed);
            AMD_BOOST_OFF.store(boost == Some(false), Ordering::Relaxed);
        }
        result
    }
}

/// Вернуть исходные AC/DC значения (могли различаться между AC и DC —
/// write_policy писал одно и то же, restore восстанавливает по отдельности).
fn restore_policy(freq: Option<(u32, u32)>, boost: Option<(u32, u32)>) -> Result<(), String> {
    let subgroup = guid(SUB_PROCESSOR)?;
    let freq_guid = guid(PROCFREQMAX)?;
    let mode = guid(PERFBOOSTMODE)?;
    unsafe {
        let root = std::ptr::null_mut();
        let mut scheme = std::ptr::null_mut();
        check("PowerGetActiveScheme", PowerGetActiveScheme(root, &mut scheme))?;
        let mut r = Ok(());
        if let Some((ac, dc)) = freq {
            r = check("AC", PowerWriteACValueIndex(root, scheme, &subgroup, &freq_guid, ac))
                .and_then(|_| check("DC", PowerWriteDCValueIndex(root, scheme, &subgroup, &freq_guid, dc)));
        }
        if r.is_ok() {
            if let Some((ac, dc)) = boost {
                r = check("AC", PowerWriteACValueIndex(root, scheme, &subgroup, &mode, ac))
                    .and_then(|_| check("DC", PowerWriteDCValueIndex(root, scheme, &subgroup, &mode, dc)));
            }
        }
        if r.is_ok() {
            r = check("PowerSetActiveScheme", PowerSetActiveScheme(root, scheme));
        }
        windows_sys::Win32::Foundation::LocalFree(scheme.cast());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guids_are_valid() {
        assert!(guid(SUB_PROCESSOR).is_ok());
        assert!(guid(PROCFREQMAX).is_ok());
    }
}
