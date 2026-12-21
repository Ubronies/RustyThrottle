//! Схема электропитания Windows: потолок частоты, буст и «скорость или экономия» (EPP).
//! Это работает и без драйвера, одинаково для Intel и AMD.
//!
//! Прежние значения каждой тронутой схемы записываются на диск до первой правки. Даже если Windows
//! упадёт с синим экраном, следующий запуск знает, что вернуть.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::ptr::null_mut;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::System::Power::*;

const SUB_PROCESSOR: u128 = 0x54533251_82be_4824_96c1_47b60b740d00;
/// Потолок частоты, МГц; 0 — любая. Второй — для производительных ядер гибридных Intel.
const FREQ_MAX: [u128; 2] = [
    0x75b0ae3f_bce0_45a7_8c89_c9611c25e100,
    0x75b0ae3f_bce0_45a7_8c89_c9611c25e101,
];
/// 0 — скорость, 100 — экономия.
const EPP: [u128; 2] = [
    0x36687f9e_e3a5_4dbf_b1dc_15eb381c6863,
    0x36687f9e_e3a5_4dbf_b1dc_15eb381c6864,
];
/// 0 — без буста.
const BOOST: u128 = 0xbe337238_0d82_4146_a960_4f3749d470c7;

/// Что держать в схеме; None — вернуть, как было до нас.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Wanted {
    pub freq_mhz: Option<u32>,
    pub no_boost: bool,
    pub epp: Option<u8>,
}

/// Схема → настройка → (от сети, от батареи) до первой нашей правки.
type Saved = BTreeMap<String, BTreeMap<String, (u32, u32)>>;

/// Доступ к схемам; в тестах вместо Windows подставляется карта в памяти.
trait Store {
    fn active(&self) -> Result<u128, String>;
    fn read(&self, scheme: u128, key: u128) -> Option<(u32, u32)>;
    fn write(&mut self, scheme: u128, key: u128, v: (u32, u32)) -> Result<(), String>;
    /// Windows перечитывает значения, только когда схему включают заново.
    fn activate(&mut self, scheme: u128) -> Result<(), String>;
}

pub struct PowerPlan(Plan<Windows>);

struct Plan<S> {
    store: S,
    saved: Saved,
    file: PathBuf,
}

impl PowerPlan {
    pub fn open() -> Self {
        Self(Plan::open(
            Windows,
            crate::setup::data_dir().join("power-plan.json"),
        ))
    }
    pub fn apply(&mut self, w: &Wanted) -> Result<(), String> {
        self.0.apply(w)
    }
    pub fn restore(&mut self) -> Result<(), String> {
        self.0.restore()
    }
}

/// Версии до 0.2.15 помнили прежние значения только в памяти: перезагрузка — и потолок частоты
/// оставался в схеме, а буст они «возвращали» в 1. Версия 0.2.15 приняла это за исходное и берегла.
/// Настоящих прежних значений уже не узнать, поэтому ставим те, с которыми Windows выходит с завода.
pub fn undo_old_version() -> Result<(), String> {
    undo(&mut Windows)
}

fn undo(w: &mut impl Store) -> Result<(), String> {
    /// «Агрессивный» — так буст настроен в Windows с завода.
    const BOOST_ON: u32 = 2;
    let scheme = w.active()?;
    for key in FREQ_MAX {
        if w.read(scheme, key).is_some_and(|v| v != (0, 0)) {
            w.write(scheme, key, (0, 0))?;
        }
    }
    if matches!(w.read(scheme, BOOST), Some((0..=1, 0..=1))) {
        w.write(scheme, BOOST, (BOOST_ON, BOOST_ON))?;
    }
    w.activate(scheme)
}

impl<S: Store> Plan<S> {
    fn open(store: S, file: PathBuf) -> Self {
        let saved = match crate::win::retry(|| std::fs::read(&file)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::win::log(&format!("прежняя схема питания не прочиталась: {e}"));
                }
                Saved::default()
            }
        };
        Self { store, saved, file }
    }

    /// Проверяет и правит только то, что отличается: звать можно каждые пару секунд.
    fn apply(&mut self, w: &Wanted) -> Result<(), String> {
        let scheme = self.store.active()?;
        let mut changed = false;
        let mut returned = Vec::new();
        let freq = w.freq_mhz.unwrap_or(0);
        let values = [
            (FREQ_MAX[0], w.freq_mhz.map(|_| freq)),
            (FREQ_MAX[1], w.freq_mhz.map(|_| freq)),
            (BOOST, w.no_boost.then_some(0)),
            (EPP[0], w.epp.map(u32::from)),
            (EPP[1], w.epp.map(u32::from)),
        ];
        for (key, want) in values {
            // нет такой настройки в этой Windows — пропускаем
            let Some(now) = self.store.read(scheme, key) else {
                continue;
            };
            let was = self
                .saved
                .get(&hex(scheme))
                .and_then(|m| m.get(&hex(key)))
                .copied();
            let target = match (want, was) {
                (Some(v), _) => (v, v),
                (None, Some(was)) => {
                    returned.push(hex(key));
                    was
                }
                (None, None) => continue,
            };
            if now == target {
                continue;
            }
            if was.is_none() {
                self.saved
                    .entry(hex(scheme))
                    .or_default()
                    .insert(hex(key), now);
                if let Err(e) = self.save() {
                    // без записи на диске не трогаем: после сбоя вернуть было бы нечего
                    if let Some(m) = self.saved.get_mut(&hex(scheme)) {
                        m.remove(&hex(key));
                    }
                    return Err(e);
                }
            }
            self.store.write(scheme, key, target)?;
            changed = true;
        }
        if changed {
            self.store.activate(scheme)?;
        }
        if !returned.is_empty() {
            // вернули — забываем: дальше это настройка пользователя, и менять её может только он
            let before = self.saved.clone();
            if let Some(m) = self.saved.get_mut(&hex(scheme)) {
                m.retain(|k, _| !returned.contains(k));
            }
            self.saved.retain(|_, m| !m.is_empty());
            if let Err(e) = self.save() {
                self.saved = before;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Вернуть всё, что было до нас, во всех тронутых схемах.
    fn restore(&mut self) -> Result<(), String> {
        let mut result = Ok(());
        for (scheme, keys) in &self.saved {
            for (key, was) in keys {
                let (Some(s), Some(k)) = (unhex(scheme), unhex(key)) else {
                    continue;
                };
                // схему успели удалить — возвращать некуда
                if self.store.read(s, k).is_none() {
                    continue;
                }
                if let Err(e) = self.store.write(s, k, *was) {
                    result = Err(e);
                }
            }
        }
        if self.saved.is_empty() || result.is_err() {
            return result;
        }
        let active = self.store.active()?;
        self.store.activate(active)?;
        self.saved.clear();
        let _ = std::fs::remove_file(&self.file);
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(&self.saved).map_err(|e| e.to_string())?;
        crate::win::write_atomic(&self.file, &text)
    }
}

fn hex(v: u128) -> String {
    format!("{v:032x}")
}
fn unhex(s: &str) -> Option<u128> {
    u128::from_str_radix(s, 16).ok()
}

struct Windows;

fn check(what: &str, code: u32) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "Схема питания Windows не изменилась: {what}, ошибка {code}"
        ))
    }
}

impl Store for Windows {
    fn active(&self) -> Result<u128, String> {
        let mut p: *mut GUID = null_mut();
        // SAFETY: GUID выделяет powrprof, освобождаем LocalFree
        unsafe {
            check("чтение схемы", PowerGetActiveScheme(null_mut(), &mut p))?;
            let g = *p;
            LocalFree(p.cast());
            Ok(u128::from(g.data1) << 96
                | u128::from(g.data2) << 80
                | u128::from(g.data3) << 64
                | u128::from(u64::from_be_bytes(g.data4)))
        }
    }

    fn read(&self, scheme: u128, key: u128) -> Option<(u32, u32)> {
        let (s, sub, k) = (
            GUID::from_u128(scheme),
            GUID::from_u128(SUB_PROCESSOR),
            GUID::from_u128(key),
        );
        let (mut ac, mut dc) = (0, 0);
        // SAFETY: указатели на локальные значения
        unsafe {
            (PowerReadACValueIndex(null_mut(), &s, &sub, &k, &mut ac) == 0
                && PowerReadDCValueIndex(null_mut(), &s, &sub, &k, &mut dc) == 0)
                .then_some((ac, dc))
        }
    }

    fn write(&mut self, scheme: u128, key: u128, (ac, dc): (u32, u32)) -> Result<(), String> {
        let (s, sub, k) = (
            GUID::from_u128(scheme),
            GUID::from_u128(SUB_PROCESSOR),
            GUID::from_u128(key),
        );
        // SAFETY: указатели на локальные значения
        unsafe {
            check(
                "от сети",
                PowerWriteACValueIndex(null_mut(), &s, &sub, &k, ac),
            )?;
            check(
                "от батареи",
                PowerWriteDCValueIndex(null_mut(), &s, &sub, &k, dc),
            )
        }
    }

    fn activate(&mut self, scheme: u128) -> Result<(), String> {
        // SAFETY: указатель на локальное значение
        check("включение", unsafe {
            PowerSetActiveScheme(null_mut(), &GUID::from_u128(scheme))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        active: u128,
        values: BTreeMap<(u128, u128), (u32, u32)>,
        writes: usize,
        activations: usize,
    }
    impl Store for Fake {
        fn active(&self) -> Result<u128, String> {
            Ok(self.active)
        }
        fn read(&self, s: u128, k: u128) -> Option<(u32, u32)> {
            self.values.get(&(s, k)).copied()
        }
        fn write(&mut self, s: u128, k: u128, v: (u32, u32)) -> Result<(), String> {
            self.writes += 1;
            self.values.insert((s, k), v);
            Ok(())
        }
        fn activate(&mut self, _: u128) -> Result<(), String> {
            self.activations += 1;
            Ok(())
        }
    }

    fn plan(name: &str) -> Plan<Fake> {
        let file =
            std::env::temp_dir().join(format!("rt-power-{name}-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let mut f = Fake {
            active: 1,
            ..Default::default()
        };
        for s in [1, 2] {
            f.values.insert((s, FREQ_MAX[0]), (0, 0));
            f.values.insert((s, BOOST), (2, 1));
            f.values.insert((s, EPP[0]), (33, 50));
        }
        Plan::open(f, file)
    }

    #[test]
    fn writes_once_and_restores_every_scheme() {
        let mut p = plan("restore");
        let w = Wanted {
            freq_mhz: Some(3000),
            no_boost: true,
            epp: Some(80),
        };
        p.apply(&w).unwrap();
        assert_eq!(p.store.values[&(1, FREQ_MAX[0])], (3000, 3000));
        let n = p.store.writes;
        p.apply(&w).unwrap();
        assert_eq!(
            (p.store.writes, p.store.activations),
            (n, 1),
            "без изменений не пишем"
        );
        p.store.active = 2;
        p.apply(&w).unwrap();
        p.restore().unwrap();
        for s in [1, 2] {
            assert_eq!(p.store.values[&(s, FREQ_MAX[0])], (0, 0));
            assert_eq!(p.store.values[&(s, BOOST)], (2, 1));
            assert_eq!(p.store.values[&(s, EPP[0])], (33, 50));
        }
        assert!(!p.file.exists());
    }

    #[test]
    fn originals_survive_a_crash() {
        let mut p = plan("crash");
        p.apply(&Wanted {
            freq_mhz: Some(2000),
            ..Default::default()
        })
        .unwrap();
        // «синий экран»: программа поднялась заново, в схеме стоит наша правка
        let mut q = Plan::open(std::mem::take(&mut p.store), p.file.clone());
        q.apply(&Wanted {
            freq_mhz: Some(2500),
            ..Default::default()
        })
        .unwrap();
        q.restore().unwrap();
        assert_eq!(q.store.values[&(1, FREQ_MAX[0])], (0, 0));
    }

    #[test]
    fn dropping_one_wish_returns_only_it() {
        let mut p = plan("drop");
        p.apply(&Wanted {
            freq_mhz: Some(2000),
            no_boost: true,
            epp: None,
        })
        .unwrap();
        p.apply(&Wanted {
            freq_mhz: Some(2000),
            no_boost: false,
            epp: None,
        })
        .unwrap();
        assert_eq!(p.store.values[&(1, BOOST)], (2, 1));
        assert_eq!(p.store.values[&(1, FREQ_MAX[0])], (2000, 2000));
        p.restore().unwrap();
    }

    #[test]
    fn returned_setting_belongs_to_the_user_again() {
        let mut p = plan("user");
        let quiet = Wanted {
            no_boost: true,
            ..Default::default()
        };
        p.apply(&quiet).unwrap();
        p.apply(&Wanted::default()).unwrap();
        assert_eq!(p.store.values[&(1, BOOST)], (2, 1));
        // человек поменял буст сам
        p.store.values.insert((1, BOOST), (4, 4));
        p.apply(&Wanted::default()).unwrap();
        assert_eq!(p.store.values[&(1, BOOST)], (4, 4));
        // следующий раз исходным считается уже его значение, даже после перезапуска
        p.apply(&quiet).unwrap();
        let mut q = Plan::open(std::mem::take(&mut p.store), p.file.clone());
        q.restore().unwrap();
        assert_eq!(q.store.values[&(1, BOOST)], (4, 4));
    }

    #[test]
    fn leftovers_of_old_versions_become_windows_defaults() {
        let mut p = plan("undo");
        p.store.values.insert((1, FREQ_MAX[0]), (4100, 4100));
        p.store.values.insert((1, BOOST), (1, 1));
        undo(&mut p.store).unwrap();
        assert_eq!(p.store.values[&(1, FREQ_MAX[0])], (0, 0));
        assert_eq!(p.store.values[&(1, BOOST)], (2, 2));
        // свой режим буста пользователя не трогаем
        p.store.values.insert((1, BOOST), (4, 3));
        undo(&mut p.store).unwrap();
        assert_eq!(p.store.values[&(1, BOOST)], (4, 3));
    }

    /// Прежнее значение не записалось на диск — схему не трогаем: вернуть было бы нечего.
    #[test]
    fn nothing_changes_without_a_saved_original() {
        let mut p = plan("nosave");
        p.file = std::env::temp_dir().join("rt:нельзя").join("plan.json");
        let w = Wanted {
            freq_mhz: Some(3000),
            ..Default::default()
        };
        assert!(p.apply(&w).is_err());
        assert!(p.apply(&w).is_err(), "и со второго раза тоже");
        assert_eq!(p.store.values[&(1, FREQ_MAX[0])], (0, 0));
    }

    #[test]
    fn active_scheme_is_readable() {
        assert_ne!(Windows.active().unwrap(), 0);
    }
}
