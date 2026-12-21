//! Драйвер PawnIO и его подписанные модули: чтение и запись регистров процессора.
//! Драйвер общесистемный, его ставит официальный установщик (вшит в программу) и мы его не удаляем:
//! им могут пользоваться другие программы.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    GetLastError, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::win::{wide, Owned};

// Протокол PawnIO: тип устройства 41394, METHOD_BUFFERED, FILE_ANY_ACCESS.
const IOCTL_LOAD_BINARY: u32 = 41394 << 16 | 0x821 << 2;
const IOCTL_EXECUTE_FN: u32 = 41394 << 16 | 0x841 << 2;
const FN_NAME_LEN: usize = 32;

// Официальные подписанные модули github.com/namazso/PawnIO.Modules, выпуск 0.2.12.
const INTEL_MSR: &[u8] = include_bytes!("../drivers/pawnio/IntelMSR.bin");
const RYZEN_SMU: &[u8] = include_bytes!("../drivers/pawnio/RyzenSMU.bin");
const AMD_FAMILY_17: &[u8] = include_bytes!("../drivers/pawnio/AMDFamily17.bin");
// Официальный подписанный установщик github.com/namazso/PawnIO.Setup 2.2.0,
// SHA-256 1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032.
const SETUP: &[u8] = include_bytes!("../drivers/pawnio/PawnIO_setup.exe");

pub fn is_amd() -> bool {
    let r = std::arch::x86_64::__cpuid(0);
    (r.ebx, r.edx, r.ecx) == (0x6874_7541, 0x6974_6E65, 0x444D_4163) // AuthenticAMD
}

pub fn cpu_name() -> String {
    let bytes: Vec<u8> = (0x8000_0002u32..=0x8000_0004)
        .map(std::arch::x86_64::__cpuid)
        .flat_map(|r| [r.eax, r.ebx, r.ecx, r.edx])
        .flat_map(u32::to_le_bytes)
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&bytes)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Открытый PawnIO с одним загруженным модулем.
pub struct Driver(Owned);
// SAFETY: DeviceIoControl можно звать с любого потока
unsafe impl Send for Driver {}

impl Driver {
    pub fn intel() -> Result<Self, String> {
        Self::with_module(INTEL_MSR)
    }
    pub fn ryzen_smu() -> Result<Self, String> {
        Self::with_module(RYZEN_SMU)
    }
    /// Отдельный сеанс: модуль RyzenSMU не читает MSR со счётчиком энергии.
    pub fn amd_msr() -> Result<Self, String> {
        Self::with_module(AMD_FAMILY_17)
    }

    fn with_module(module: &[u8]) -> Result<Self, String> {
        let d = Self(
            open_device().map_err(|code| format!("Драйвер PawnIO не открылся (ошибка {code})"))?,
        );
        d.ioctl(IOCTL_LOAD_BINARY, module, &mut [])
            .map_err(|code| format!("Драйвер PawnIO не принял модуль (ошибка {code})"))?;
        Ok(d)
    }

    pub fn read_msr(&self, index: u32) -> Result<u64, String> {
        let mut out = [0];
        self.call("ioctl_read_msr", &[index as u64], &mut out)?;
        Ok(out[0])
    }

    pub fn write_msr(&self, index: u32, value: u64) -> Result<(), String> {
        self.call("ioctl_write_msr", &[index as u64, value], &mut [])
            .map(drop)
    }

    /// Вызвать функцию модуля. Возвращает число полученных ячеек; меньше, чем ждали, — ошибка.
    pub fn call(&self, name: &str, input: &[u64], out: &mut [u64]) -> Result<(), String> {
        let n = self.call_some(name, input, out)?;
        if n < out.len() {
            return Err(format!("{name}: пришло {n} значений вместо {}", out.len()));
        }
        Ok(())
    }

    pub fn call_some(&self, name: &str, input: &[u64], out: &mut [u64]) -> Result<usize, String> {
        let mut buf = vec![0u8; FN_NAME_LEN];
        buf[..name.len()].copy_from_slice(name.as_bytes());
        buf.extend(input.iter().flat_map(|c| c.to_le_bytes()));
        // SAFETY: тот же участок памяти как байты, длина в байтах
        let raw = unsafe {
            std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), size_of_val(out))
        };
        self.ioctl(IOCTL_EXECUTE_FN, &buf, raw)
            .map(|n| n / 8)
            .map_err(|code| match code {
                5 => format!(
                    "{name}: регистр {:#x} закрыт модулем драйвера",
                    input.first().unwrap_or(&0)
                ),
                _ => format!("{name}: ошибка {code}"),
            })
    }

    fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> Result<usize, u32> {
        let mut n = 0;
        // SAFETY: буферы живут до конца синхронного вызова, размеры честные
        let ok = unsafe {
            DeviceIoControl(
                self.0 .0,
                code,
                input.as_ptr().cast(),
                input.len() as u32,
                if out.is_empty() {
                    null_mut()
                } else {
                    out.as_mut_ptr().cast()
                },
                out.len() as u32,
                &mut n,
                null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: без аргументов
            Err(unsafe { GetLastError() })
        } else {
            Ok(n as usize)
        }
    }
}

fn open_device() -> Result<Owned, u32> {
    // SAFETY: путь с NUL, хэндл забирает Owned
    unsafe {
        let h = CreateFileW(
            wide(r"\\.\PawnIO").as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            Err(GetLastError())
        } else {
            Ok(Owned(h))
        }
    }
}

/// Поставить PawnIO, если его нет в системе. Установщик лежит на диске только на время установки
/// и только в Program Files: из доступной всем папки его успели бы подменить.
pub fn ensure_installed() -> Result<(), String> {
    const NOT_FOUND: [u32; 2] = [2, 3];
    match open_device() {
        Err(code) if NOT_FOUND.contains(&code) => {}
        _ => return Ok(()),
    }
    // запретила политика или нужна перезагрузка — повторные запуски установщика не помогут
    static ONCE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    ONCE.get_or_init(install_pawnio).clone()
}

fn install_pawnio() -> Result<(), String> {
    let setup = crate::setup::install_dir().join("PawnIO_setup.exe");
    crate::win::write_atomic(&setup, SETUP)?;
    let run = crate::win::retry(|| {
        std::process::Command::new(&setup)
            .args(["-install", "-silent"])
            .status()
    });
    let _ = std::fs::remove_file(&setup);
    let status = run.map_err(|e| format!("Установщик PawnIO не запустился: {e}"))?;
    if !status.success() {
        return Err(format!(
            "Драйвер PawnIO не установился (код {})",
            status.code().unwrap_or(-1)
        ));
    }
    // устройство появляется через пару секунд, на медленных дисках дольше
    for _ in 0..60 {
        if open_device().is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("Драйвер PawnIO установлен, но не отвечает. Перезагрузите компьютер.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_is_named() {
        assert!(!cpu_name().is_empty());
        assert_eq!(is_amd(), cpu_name().contains("AMD"));
    }

    #[test]
    fn bundled_setup_is_the_official_one() {
        use sha2::{Digest, Sha256};
        assert_eq!(
            format!("{:x}", Sha256::digest(SETUP)),
            "1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032"
        );
    }
}
