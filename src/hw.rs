//! Общее для Intel и AMD: что умеет процессор, чего хотим от него и что он сейчас делает.

use serde::{Deserialize, Serialize};

/// Что умеет этот процессор и в каких пределах. Ползунки и запись берут границы отсюда.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub amd: bool,
    pub cpu: String,
    pub base_mhz: u32,
    /// Правый край ползунка частоты.
    pub max_mhz: u32,
    /// Заводская мощность, Вт (0 — неизвестна).
    pub tdp: u32,
    pub tjmax: u32,
    /// Лимиты мощности можно менять.
    pub watts: bool,
    pub pl_min: u32,
    pub pl_max: u32,
    /// Потолок температуры можно менять.
    pub temp: bool,
    pub temp_min: u8,
    pub temp_max: u8,
    /// Напряжение Intel открыто в BIOS.
    pub voltage: bool,
    /// Есть датчик у каждого ядра.
    pub core_temps: bool,
    /// Чего нельзя и почему, для пользователя.
    pub note: String,
}

/// Что держать сейчас. None — не трогать.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limits {
    pub pl1: Option<u32>,
    pub pl2: Option<u32>,
    pub temp: Option<u8>,
    pub freq_mhz: Option<u32>,
    pub voltage_mv: Option<i16>,
}

/// Что сдерживает процессор в эту секунду.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Reason {
    #[default]
    Nothing,
    Long,
    Peak,
    Temp,
    Freq,
    /// Плата просит сбросить частоту (питание, ток, внешний датчик).
    Board,
}

/// Показания датчиков за последний промежуток.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    pub temp: Option<f32>,
    pub watts: Option<f32>,
    /// Причина по регистрам или таблице SMU; предел частоты добавляет движок.
    pub reason: Reason,
    /// Предел этой причины со слов самого процессора: он мог принять меньше, чем просили.
    pub cap: Option<f32>,
}

/// Заводские значения регистров: их возвращаем при выходе.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Factory {
    Intel {
        power: Option<u64>,
        temp: Option<u64>,
        ratios: Option<u64>,
        voltage_mv: Option<i32>,
        /// Напряжение кэша: BIOS мог задать своё.
        cache_mv: Option<i32>,
    },
    /// Ватты и °C из таблицы SMU: STAPM, короткий пик, долгий пик, температура.
    Amd {
        stapm: f32,
        fast: f32,
        slow: f32,
        tctl: f32,
    },
}

pub trait Hardware: Send {
    fn info(&self) -> &Info;
    fn read(&mut self) -> Reading;
    fn core_temp(&self, _logical: u32) -> Option<u32> {
        None
    }
    /// Поставить лимиты. `force` — писать, даже если вроде бы уже стоят. Ошибки — словами.
    fn write(&mut self, l: &Limits, force: bool) -> Vec<String>;
    /// Потолок частоты держит сам процессор, схему Windows трогать не нужно.
    fn holds_freq(&self) -> bool {
        false
    }
    /// Вернуть заводские значения. false — они неизвестны до перезагрузки.
    fn restore(&mut self) -> bool;
    /// Напряжение сейчас не заводское (или вернуть его не удалось).
    fn undervolted(&self) -> bool {
        false
    }
    /// Для --selftest: подробности словами.
    fn details(&mut self) -> Vec<String>;
}

/// Заводские значения верны, только если сняты до наших правок. Запись хранит номер загрузки Windows:
/// в той же загрузке берём её, в новой регистры уже чистые и снимаются заново.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    boot: u32,
    factory: Option<Factory>,
}

fn snapshot_file() -> std::path::PathBuf {
    crate::setup::data_dir().join("factory.json")
}

/// `now` — то, что стоит в регистрах сейчас.
pub fn factory(now: Option<Factory>) -> Option<Factory> {
    let Some(boot) = crate::win::boot_id() else {
        return now;
    };
    let saved = crate::win::retry(|| std::fs::read(snapshot_file()))
        .ok()
        .and_then(|b| serde_json::from_slice::<Snapshot>(&b).ok());
    match saved {
        Some(s) if s.boot == boot => s.factory,
        _ => {
            remember_factory(boot, now);
            now
        }
    }
}

/// Перед нами в этой загрузке работала старая версия: заводские значения узнаем после перезагрузки.
pub fn factory_unknown_until_reboot() {
    if let Some(boot) = crate::win::boot_id() {
        remember_factory(boot, None);
    }
}

fn remember_factory(boot: u32, factory: Option<Factory>) {
    let bytes = serde_json::to_vec(&Snapshot { boot, factory }).expect("снимок сериализуется");
    if let Err(e) = crate::win::write_atomic(&snapshot_file(), &bytes) {
        crate::win::log(&format!("заводские значения не записались: {e}"));
    }
}

/// Ватты по двум отсчётам 32-битного счётчика энергии; переполнение учтено.
pub fn watts(old: u32, new: u32, unit: f64, seconds: f64) -> Option<f32> {
    let w = (new.wrapping_sub(old) as f64 * unit / seconds) as f32;
    (seconds >= 0.2 && w > 0.0 && w < 1500.0).then_some(w)
}

/// Наибольшая частота по данным BIOS (SMBIOS, таблица 4), МГц.
pub fn bios_max_mhz() -> Option<u32> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemFirmwareTable, RSMB};
    // SAFETY: сначала узнаём размер, потом читаем в буфер этого размера
    let raw = unsafe {
        let n = GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0);
        let mut b = vec![0u8; n as usize];
        let n = GetSystemFirmwareTable(RSMB, 0, b.as_mut_ptr().cast(), n);
        b.truncate(n as usize);
        b
    };
    smbios_max_mhz(raw.get(8..)?)
}

fn smbios_max_mhz(mut t: &[u8]) -> Option<u32> {
    while let [kind, len, ..] = *t {
        let len = len as usize;
        if len < 4 || t.len() < len {
            return None;
        }
        if kind == 4 && len > 0x16 {
            let v = u32::from(u16::from_le_bytes([t[0x14], t[0x15]]));
            return (500..=7000).contains(&v).then_some(v);
        }
        // за таблицей идут строки до двух нулей подряд
        let tail = &t[len..];
        let end = tail.windows(2).position(|w| w == [0, 0])? + 2;
        t = &tail[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smbios_processor_speed() {
        let mut t = vec![1u8, 6, 0, 0, 0, 0];
        t.extend(b"Board\0\0");
        let mut cpu = vec![0u8; 0x20];
        (cpu[0], cpu[1]) = (4, 0x20);
        cpu[0x14..0x16].copy_from_slice(&4900u16.to_le_bytes());
        t.extend(&cpu);
        t.extend([0, 0]);
        assert_eq!(smbios_max_mhz(&t), Some(4900));
        assert_eq!(smbios_max_mhz(&t[..10]), None);
        assert_eq!(smbios_max_mhz(&[]), None);
        assert_eq!(smbios_max_mhz(&[4, 0, 0]), None);
    }

    #[test]
    fn energy_counter() {
        assert_eq!(watts(u32::MAX - 15, 16, 0.5, 2.0), Some(8.0));
        assert_eq!(watts(0, 1, 0.5, 0.01), None);
        assert_eq!(watts(5, 5, 0.5, 1.0), None);
    }
}
