//! Драйвер PawnIO (\\.\PawnIO) + подписанный модуль IntelMSR: чтение/запись MSR.
//! WinRing0 заменён на PawnIO 15.12: Defender мгновенно обнулял извлекаемый
//! WinRing0x64.sys (VulnerableDriver:WinNT/Winring0). PawnIO — общесистемный
//! HVCI-совместимый драйвер; модуль IntelMSR (официальный подписанный бинарник)
//! разрешает MSR по белым спискам (см. PawnIO.Modules/IntelMSR.p).
//!
//! Установка: официальный подписанный PawnIO_setup.exe вшит в exe и при первом
//! запуске извлекается в %ProgramFiles%\RustyThrottle Service\ и стартует тихо
//! (`-install -silent`). Ставится один раз на систему, повторные запуски
//! переиспользуют установленный драйвер; выгрузки при выходе нет (драйвер общий).

use std::path::PathBuf;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

/// Win32-путь к устройству драйвера PawnIO.
const DEVICE_PATH: &str = "\\\\.\\PawnIO";

// Протокол PawnIO: device type 41394 (0xA1B2), method BUFFERED, access ANY.
const IOCTL_PIO_LOAD_BINARY: u32 = (41394 << 16) | (0x821 << 2);
const IOCTL_PIO_EXECUTE_FN: u32 = (41394 << 16) | (0x841 << 2);
/// Поле имени функции в буфере EXECUTE_FN: 32 байта с NUL-добивкой.
const FN_NAME_LEN: usize = 32;

// Официальные подписанные модули (github.com/namazso/PawnIO.Modules, release CI):
// IntelMSR — белые списки MSR (пишутся 0x610/0x1AD/0x1A2/0x620/0x150);
// RyzenSMU — SMU MP1/PSMU + PM Table для AMD Zen (Family 15h/17h/19h/1Ah).
// RDMSR/WRMSR выполняются на CPU текущего потока — per-core чтения обёрнуты
// в msr::on_cpu (привязка потока к ядру).
const MODULE_BYTES_INTEL: &[u8] = include_bytes!("../drivers/pawnio/IntelMSR.bin");
const MODULE_BYTES_AMD: &[u8] = include_bytes!("../drivers/pawnio/RyzenSMU.bin");

// Официальный подписанный установщик (github.com/namazso/PawnIO.Setup, 2.2.0,
// SHA256 1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032).
const SETUP_BYTES: &[u8] = include_bytes!("../drivers/pawnio/PawnIO_setup.exe");

/// Вендор CPU по CPUID — выбирает модуль и бэкенд.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Vendor {
    Intel,
    Amd,
}

pub fn detect_vendor() -> Vendor {
    let r = std::arch::x86_64::__cpuid(0);
    let s: [u8; 12] = r.ebx.to_le_bytes().into_iter().chain(r.edx.to_le_bytes()).chain(r.ecx.to_le_bytes()).collect::<Vec<u8>>().try_into().unwrap();
    if &s == b"AuthenticAMD" {
        Vendor::Amd
    } else {
        Vendor::Intel
    }
}

pub struct Driver {
    handle: HANDLE,
}

/// Захват именованного мьютекса на время тихой установки PawnIO.
struct InstallGuard(HANDLE);

impl Drop for InstallGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { let _ = CloseHandle(self.0); }
        }
    }
}

fn install_lock() -> InstallGuard {
    use windows::core::w;
    use windows::Win32::System::Threading::CreateMutexW;
    let h = unsafe { CreateMutexW(None, true, w!("Global\\RustyThrottle_PawnIO_Install")) };
    InstallGuard(h.unwrap_or_default())
}

// HANDLE — обычный kernel-хендл, DeviceIoControl безопасно вызывать из любого потока.
unsafe impl Send for Driver {}

impl Driver {
    /// Рабочий режим службы никогда не запускает инсталляторы.
    pub fn open_existing(vendor: Vendor) -> Result<Self, String> {
        let driver = Self { handle: open_device()? };
        let module = match vendor {
            Vendor::Intel => MODULE_BYTES_INTEL,
            Vendor::Amd => MODULE_BYTES_AMD,
        };
        load_module(driver.handle, module, vendor)?;
        Ok(driver)
    }

    pub fn open(vendor: Vendor) -> Result<Driver, String> {
        // Ретраи: служба/devnode поднимаются дольше 3 с на медленных машинах
        // (Defender сканирует свежий установщик). Гонку первой установки двух
        // процессов (автозапуск + ручной клик) закрывает именованный мьютекс:
        // без него оба ставили PawnIO — конфликт DriverStore.
        let mut handle = None;
        let mut first_err = String::new();
        for attempt in 0..40 {
            match open_device() {
                Ok(h) => {
                    handle = Some(h);
                    break;
                }
                Err(e) => {
                    if attempt == 0 {
                        if std::env::args().nth(1).as_deref() != Some("--setup-service") { return Err(e); }
                        first_err = e;
                        let _install_guard = install_lock();
                        install_pawnio()?;
                    } else if attempt == 39 {
                        first_err = e;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
        let handle = handle
            .ok_or_else(|| format!("драйвер PawnIO установлен, но устройство не открылось: {first_err}"))?;
        let module = match vendor {
            Vendor::Intel => MODULE_BYTES_INTEL,
            Vendor::Amd => MODULE_BYTES_AMD,
        };
        let driver = Driver { handle };
        load_module(handle, module, vendor)?;
        Ok(driver)
    }

    /// Отдельный сеанс PawnIO: RyzenSMU не экспортирует ioctl_read_msr.
    pub fn amd_energy() -> Result<Driver, String> {
        let driver = Driver { handle: open_device()? };
        let module = include_bytes!("../drivers/pawnio/AMDFamily17.bin");
        load_module(driver.handle, module, Vendor::Amd)?;
        Ok(driver)
    }

    /// Ввод: 1 ячейка (адрес MSR). Вывод: 1 ячейка (значение).
    pub fn read_msr(&self, index: u32) -> Result<u64, String> {
        let mut out = [0u64; 1];
        let n = execute(self.handle, "ioctl_read_msr", &[index as u64], &mut out)?;
        if n != 1 {
            return Err(format!("ioctl_read_msr {index:#x}: получено {n} ячеек вместо 1"));
        }
        Ok(out[0])
    }

    /// Ввод: 2 ячейки (адрес MSR, значение). Вывод: пусто.
    /// ACCESS_DENIED означает, что регистра нет в белом списке модуля IntelMSR.
    pub fn write_msr(&self, index: u32, value: u64) -> Result<(), String> {
        execute(self.handle, "ioctl_write_msr", &[index as u64, value], &mut [0u64; 0])?;
        Ok(())
    }

    /// Вызов именованной функции модуля с произвольными ячейками — для
    /// RyzenSMU (ioctl_read/write_smu_register, ioctl_resolve/update/read_pm_table).
    pub fn raw(&self, name: &str, input: &[u64], out: &mut [u64]) -> Result<usize, String> {
        execute(self.handle, name, input, out)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // PawnIO общесистемный (как у официального установщика) — не выгружаем и не удаляем.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn open_device() -> Result<HANDLE, String> {
    let name = windows::core::HSTRING::from(DEVICE_PATH);
    unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            (GENERIC_READ.0 | GENERIC_WRITE.0) as u32,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|e| format!("CreateFile {DEVICE_PATH}: {e}"))
}

/// Загружаем модуль вендора в открытый экземпляр PawnIO (на каждое открытие).
fn load_module(handle: HANDLE, module: &[u8], vendor: Vendor) -> Result<(), String> {
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_PIO_LOAD_BINARY,
            Some(module.as_ptr().cast()),
            module.len() as u32,
            None,
            0,
            Some(&mut ret),
            None,
        )
    }
    .map_err(|e| match vendor {
        Vendor::Intel => format!("загрузка модуля IntelMSR: {e}"),
        Vendor::Amd => format!("загрузка модуля RyzenSMU: {e}"),
    })
}

/// Выполняет именованную функцию модуля: вход — 32 байта имени + u64-ячейки,
/// выход — u64-ячейки. Возвращает число записанных ячеек.
fn execute(handle: HANDLE, name: &str, input: &[u64], out: &mut [u64]) -> Result<usize, String> {
    let mut name_buf = [0u8; FN_NAME_LEN];
    name_buf[..name.len()].copy_from_slice(name.as_bytes());
    let mut in_buf = Vec::with_capacity(FN_NAME_LEN + input.len() * 8);
    in_buf.extend_from_slice(&name_buf);
    for cell in input {
        in_buf.extend_from_slice(&cell.to_le_bytes());
    }
    let mut ret = 0u32;
    let (out_ptr, out_len) = if out.is_empty() {
        (None, 0)
    } else {
        (Some(out.as_mut_ptr().cast()), (out.len() * 8) as u32)
    };
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_PIO_EXECUTE_FN,
            Some(in_buf.as_ptr().cast()),
            in_buf.len() as u32,
            out_ptr,
            out_len,
            Some(&mut ret),
            None,
        )
    }
    .map_err(|e| {
        // 5 = ERROR_ACCESS_DENIED: MSR запрещён белым списком модуля (вход. ячейка 0 — адрес).
        if e.code().0 & 0xFFFF == 5 {
            format!(
                "{name}: регистр {:#x} не в белом списке модуля",
                input.first().copied().unwrap_or(0)
            )
        } else {
            format!("{name}: {e}")
        }
    })?;
    Ok(ret as usize / 8)
}

/// Установка: извлечь официальный установщик и выполнить тихо. Сам он ставит
/// пакет в DriverStore, создаёт devnode Root\PawnIO и стартует службу.
/// Ошибки и так не тихие — мы всегда под администратором (UAC-манифест).
fn install_pawnio() -> Result<(), String> {
    let setup = ensure_setup_file()?;
    let out = std::process::Command::new(&setup)
        .args(["-install", "-silent"])
        .status()
        .map_err(|e| format!("запуск PawnIO_setup: {e}"))?;
    if !out.success() {
        return Err(format!("PawnIO_setup завершился с кодом {}", out.code().unwrap_or_default()));
    }
    Ok(())
}

/// Инсталлятор только из вшитых байтов в защищённом каталоге Program Files.
/// Старая папка ProgramData доступна на запись обычным пользователям.
fn ensure_setup_file() -> Result<PathBuf, String> {
    let dir = super::service::protected_dir()?;
    let p = dir.join("PawnIO_setup.exe");
    std::fs::write(&p, SETUP_BYTES).map_err(|e| e.to_string())?;
    Ok(p)
}
