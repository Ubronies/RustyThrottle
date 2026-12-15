//! Ограничение максимальной частоты через схему электропитания Windows
//! (PROCFREQMAX) — фоллбэк для CPU, где запись множителей недоступна
//! (Alder Lake-N и др.: 0x1AD нет физически, 0x774 закрыт подписанным модулем).
//! Работает без драйвера: powrprof.dll, значения AC и DC, применяется сразу
//! (PowerSetActiveScheme). 0 = без ограничения.

use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::core::GUID;
use windows_sys::Win32::System::Power::{
    PowerGetActiveScheme, PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
};

const SUB_PROCESSOR: &str = "54533251-82be-4824-96c1-47b60b740d00";
const PROCFREQMAX: &str = "75b0ae3f-bce0-45a7-8c89-c9611c25e100";

/// Уже применённое значение (u32::MAX — ещё не применяли): watchdog тикает
/// каждые 2 с, перезаписывать схему питания без изменения не нужно.
static APPLIED: AtomicU32 = AtomicU32::new(u32::MAX);

/// GUID из канонической строки (раскладка байтов — как windows-core GUID).
fn guid(s: &str) -> Result<GUID, String> {
    let v = u128::from_str_radix(&s.replace('-', ""), 16)
        .map_err(|e| format!("GUID {s}: {e}"))?;
    Ok(GUID {
        data1: (v >> 96) as u32,
        data2: ((v >> 80) & 0xffff) as u16,
        data3: ((v >> 64) & 0xffff) as u16,
        data4: (v as u64).to_be_bytes(),
    })
}

/// Задать потолок частоты CPU в активной схеме питания, МГц (0 — снять).
pub fn set_max_mhz(mhz: u32) -> Result<(), String> {
    if APPLIED.load(Ordering::Relaxed) == mhz {
        return Ok(());
    }
    unsafe {
        let subgroup = guid(SUB_PROCESSOR)?;
        let setting = guid(PROCFREQMAX)?;
        let mut scheme: *mut GUID = std::ptr::null_mut();
        let err = |what: &str, code: u32| format!("{what}: ошибка {code}");
        let r = PowerGetActiveScheme(std::ptr::null_mut(), &mut scheme);
        if r != 0 {
            return Err(err("PowerGetActiveScheme", r));
        }
        let mut res = PowerWriteACValueIndex(
            std::ptr::null_mut(),
            &*scheme,
            &subgroup,
            &setting,
            mhz,
        );
        if res == 0 {
            res = PowerWriteDCValueIndex(
                std::ptr::null_mut(),
                &*scheme,
                &subgroup,
                &setting,
                mhz,
            );
        }
        if res == 0 {
            res = PowerSetActiveScheme(std::ptr::null_mut(), &*scheme);
        }
        windows_sys::Win32::Foundation::LocalFree(scheme.cast());
        APPLIED.store(if res == 0 { mhz } else { u32::MAX }, Ordering::Relaxed);
        if res == 0 {
            Ok(())
        } else {
            Err(format!(
                "профиль питания: ошибка {res} (AC/DC/apply)"
            ))
        }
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
