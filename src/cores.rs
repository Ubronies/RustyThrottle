//! Загрузка, частота и сон ядер из счётчиков Windows (PDH). Прав администратора и драйвера не требует.
//! «% Processor Performance» × базовая частота — та же частота, что в Диспетчере задач.

use crate::win::wide;

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Core {
    /// Занято, %.
    pub load: f32,
    pub mhz: u32,
    /// Доля времени в глубоком сне, %.
    pub sleep: f32,
    pub temp: Option<u32>,
}

#[repr(C)]
struct PdhValue {
    status: u32,
    _pad: u32,
    double: f64,
}

#[link(name = "pdh")]
extern "system" {
    fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(
        query: isize,
        path: *const u16,
        user: usize,
        counter: *mut isize,
    ) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetFormattedCounterValue(
        counter: isize,
        format: u32,
        kind: *mut u32,
        value: *mut PdhValue,
    ) -> u32;
    fn PdhCloseQuery(query: isize) -> u32;
}

/// Запрос PDH: значения появляются со второго сбора.
struct Query(isize);

impl Query {
    fn open() -> Option<Self> {
        let mut q = 0;
        // SAFETY: выходной параметр; источник по умолчанию — нулевой указатель
        (unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut q) } == 0).then_some(Self(q))
    }
    /// 0 — такого счётчика нет, `value` вернёт None.
    fn add(&self, path: &str) -> isize {
        let mut c = 0;
        // SAFETY: строка с NUL живёт до конца вызова
        unsafe { PdhAddEnglishCounterW(self.0, wide(path).as_ptr(), 0, &mut c) };
        c
    }
    fn collect(&self) -> bool {
        // SAFETY: запрос открыт
        unsafe { PdhCollectQueryData(self.0) == 0 }
    }
    fn value(&self, counter: isize) -> Option<f64> {
        const DOUBLE_NOCAP: u32 = 0x200 | 0x8000;
        let mut v = PdhValue {
            status: 0,
            _pad: 0,
            double: 0.0,
        };
        // SAFETY: счётчик из этого же запроса; статусы 0 и 1 — данные годные
        let ok = counter != 0
            && unsafe {
                PdhGetFormattedCounterValue(counter, DOUBLE_NOCAP, std::ptr::null_mut(), &mut v)
            } == 0
            && v.status <= 1;
        ok.then_some(v.double)
    }
}
impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: закрываем один раз
        unsafe { PdhCloseQuery(self.0) };
    }
}

/// Счётчики одного логического процессора: занят, скорость, сон C2 и C3.
struct Logical([isize; 4]);

pub struct Counters {
    q: Query,
    load: isize,
    speed: isize,
    /// Подробности по ядрам собираются, только пока открыта их страница.
    detail: Option<(Query, Vec<Logical>)>,
    cores: Vec<Vec<(u16, u32)>>,
}

impl Counters {
    pub fn open() -> Option<Self> {
        let q = Query::open()?;
        let load = q.add(r"\Processor Information(_Total)\% Processor Time");
        let speed = q.add(r"\Processor Information(_Total)\% Processor Performance");
        q.collect();
        Some(Self {
            q,
            load,
            speed,
            detail: None,
            cores: physical_cores(),
        })
    }

    /// (загрузка всего процессора 0–100, средняя частота МГц)
    pub fn total(&self, base_mhz: u32) -> (f32, u32) {
        if !self.q.collect() {
            return (0.0, 0);
        }
        let load = self.q.value(self.load).unwrap_or(0.0).clamp(0.0, 100.0) as f32;
        (load, mhz(self.q.value(self.speed), base_mhz))
    }

    pub fn cores(&mut self, on: bool, base_mhz: u32) -> Vec<Core> {
        if !on {
            self.detail = None;
            return Vec::new();
        }
        if self.detail.is_none() {
            let Some(q) = Query::open() else {
                return Vec::new();
            };
            let list = self.cores.iter().flatten().map(|(g, i)| {
                let c = |name: &str| q.add(&format!(r"\Processor Information({g},{i})\% {name}"));
                Logical([
                    c("Processor Time"),
                    c("Processor Performance"),
                    c("C2 Time"),
                    c("C3 Time"),
                ])
            });
            let list = list.collect();
            q.collect();
            self.detail = Some((q, list));
            return vec![Core::default(); self.cores.len()];
        }
        let Some((q, list)) = &self.detail else {
            return Vec::new();
        };
        if !q.collect() {
            return Vec::new();
        }
        let mut list = list.iter();
        self.cores
            .iter()
            .map(|threads| {
                let n = threads.len() as f64;
                let mut c = Core::default();
                let (mut load, mut sleep) = (0.0, 0.0);
                for Logical([time, speed, c2, c3]) in list.by_ref().take(threads.len()) {
                    load += q.value(*time).unwrap_or(0.0);
                    sleep += q.value(*c2).unwrap_or(0.0) + q.value(*c3).unwrap_or(0.0);
                    c.mhz = c.mhz.max(mhz(q.value(*speed), base_mhz));
                }
                c.load = (load / n).clamp(0.0, 100.0) as f32;
                c.sleep = (sleep / n).clamp(0.0, 100.0) as f32;
                c
            })
            .collect()
    }

    /// Первый логический процессор каждого ядра (в первой группе): на нём читается датчик ядра.
    pub fn first_threads(&self) -> Vec<u32> {
        self.cores
            .iter()
            .filter_map(|t| t.first())
            .filter(|(g, _)| *g == 0)
            .map(|(_, i)| *i)
            .collect()
    }
}

fn mhz(performance: Option<f64>, base_mhz: u32) -> u32 {
    (performance.unwrap_or(0.0).max(0.0) * base_mhz as f64 / 100.0).round() as u32
}

/// Физические ядра: номера их логических процессоров (группа, номер в группе).
fn physical_cores() -> Vec<Vec<(u16, u32)>> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX as Entry,
    };
    let mut out = Vec::new();
    // SAFETY: первый вызов сообщает размер; записи переменной длины идут подряд, шаг — поле Size
    unsafe {
        let mut n = 0;
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut n);
        let mut buf = vec![0u64; (n as usize).div_ceil(8)];
        if GetLogicalProcessorInformationEx(RelationProcessorCore, buf.as_mut_ptr().cast(), &mut n)
            != 0
        {
            let mut at = 0usize;
            while at < n as usize {
                let e = buf.as_ptr().cast::<u8>().add(at).cast::<Entry>();
                let g = (*e).Anonymous.Processor.GroupMask[0];
                out.push(
                    (0..64)
                        .filter(|i| g.Mask >> i & 1 == 1)
                        .map(|i| (g.Group, i))
                        .collect(),
                );
                at += (*e).Size.max(8) as usize;
            }
        }
    }
    out
}

/// Базовая частота по реестру Windows, МГц.
/// Базовая частота с точностью до 100 МГц: Windows пишет 3793 вместо 3800.
pub fn base_mhz() -> u32 {
    (registry_mhz().unwrap_or(0) + 50) / 100 * 100
}

pub fn registry_mhz() -> Option<u32> {
    crate::win::reg_dword(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "~MHz")
        .filter(|v| (400..=8000).contains(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_see_this_pc() {
        let mut c = Counters::open().unwrap();
        let base = registry_mhz().unwrap();
        let threads: usize = c.cores.iter().map(Vec::len).sum();
        assert_eq!(threads, std::thread::available_parallelism().unwrap().get());
        c.cores(true, base);
        std::thread::sleep(std::time::Duration::from_millis(400));
        let (load, freq) = c.total(base);
        assert!(
            (0.0..=100.0).contains(&load) && (200..9000).contains(&freq),
            "{load} {freq}"
        );
        let cores = c.cores(true, base);
        assert_eq!(cores.len(), c.cores.len());
        println!("{load:.0} % {freq} МГц\n{cores:#?}");
        assert!(cores.iter().any(|c| c.mhz > 200));
        assert!(c.cores(false, base).is_empty());
    }
}
