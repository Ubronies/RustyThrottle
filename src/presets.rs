//! Профили «Тихий», «Баланс», «Турбо»: значения по умолчанию под процессор и перевод профиля в лимиты.

use crate::config::Preset;
use crate::hw::{Info, Limits};
use crate::power::Wanted;

/// Насколько разрешаем снижать напряжение Intel, мВ. Повышать незачем: это только нагрев.
pub const VOLTAGE: std::ops::RangeInclusive<i16> = -150..=0;

fn preset(name: &str, accent: u8, pl1: f32, pl2: f32, temp: u32, freq_mhz: Option<u32>) -> Preset {
    let w = |v: f32| v.round().max(1.0) as u32;
    Preset {
        name: name.into(),
        accent,
        pl1: w(pl1),
        pl2: w(pl2.max(pl1)),
        max_temp_c: temp as u8,
        freq_mhz,
        // «Тихому» экономия к лицу, остальным Windows решает сама
        epp: (accent == 0).then_some(75),
        ..Default::default()
    }
}

pub fn defaults(i: &Info) -> Vec<Preset> {
    let rows = if i.amd { amd(i) } else { intel(i) };
    let mut list: Vec<Preset> = rows
        .into_iter()
        .zip(["Тихий", "Баланс", "Турбо"])
        .enumerate()
        .map(|(n, ((pl1, pl2, temp, freq), name))| preset(name, n as u8, pl1, pl2, temp, freq))
        .collect();
    list.iter_mut().for_each(|p| fit(p, i));
    list
}

type Row = (f32, f32, u32, Option<u32>);

/// 45-ваттный чип: 20/25, 35/45 и 54/65 Вт. Остальные в той же пропорции к своей заводской мощности,
/// слабым (до 18 Вт) «Тихий» оставляет больше, иначе работать невозможно.
fn amd(i: &Info) -> [Row; 3] {
    let s = if i.tdp == 0 { 65.0 } else { i.tdp as f32 };
    let k = if s > 18.0 {
        [(0.444, 0.556), (0.778, 1.0), (1.2, 1.445)]
    } else {
        [(0.6, 0.8), (1.0, 1.35), (1.25, 1.65)]
    };
    [
        (
            s * k[0].0,
            s * k[0].1,
            75,
            Some(i.base_mhz).filter(|&b| b > 0),
        ),
        (s * k[1].0, s * k[1].1, 85, None),
        (s * k[2].0, s * k[2].1, 95, None),
    ]
}

fn intel(i: &Info) -> [Row; 3] {
    let s = if i.tdp == 0 { 65.0 } else { i.tdp as f32 };
    let (base, top) = (i.base_mhz, i.max_mhz);
    let mhz = |v: u32| Some(v / 100 * 100).filter(|&f| f > 0);
    match i.tdp {
        // пассивные мини-ПК (N100): 3,4 ГГц сразу уводят их в перегрев, поэтому держим и частоту
        1..=11 => [
            (6.0, 8.0, 85, mhz(1800)),
            (8.0, 12.0, 90, mhz(2000)),
            (12.0, 15.0, 100, None),
        ],
        // ноутбучные 12–18 Вт
        12..=18 => [
            (10.0, 12.0, 85, mhz(base * 8 / 10)),
            (15.0, if top > base { 20.0 } else { 18.0 }, 90, None),
            (20.0, 25.0, 95, None),
        ],
        _ => [
            (
                (s * 0.4).max(15.0),
                (s * 0.4).max(15.0) * 1.15,
                85,
                mhz(base),
            ),
            (s * 0.65, s * 0.78, 95, mhz((base + top) / 2)),
            (s * 1.25, s * 2.0, 100, None),
        ],
    }
}

/// Уложить профиль в пределы процессора. Здесь единственное место, где значения подрезаются.
pub fn fit(p: &mut Preset, i: &Info) {
    if i.pl_max > 0 {
        p.pl1 = p.pl1.clamp(i.pl_min, i.pl_max);
        p.pl2 = p.pl2.clamp(p.pl1, i.pl_max);
    }
    if i.temp_max > 0 {
        let t = if p.max_temp_c == 0 {
            i.temp_max
        } else {
            p.max_temp_c
        };
        p.max_temp_c = t.clamp(i.temp_min, i.temp_max);
    }
    p.freq_mhz = match p.freq_mhz {
        Some(0) => Some(i.base_mhz).filter(|&b| b > 0),
        Some(f) if i.max_mhz > 0 && f >= i.max_mhz => None,
        f => f.map(|f| f.max(freq_min(i))),
    };
    p.accent = p.accent.min(3);
    p.epp = p.epp.map(|e| e.min(100));
    p.voltage_mv = p
        .voltage_mv
        .map(|v| v.clamp(*VOLTAGE.start(), *VOLTAGE.end()))
        .filter(|v| *v != 0);
    p.curve = p.curve.map(|v| v.clamp(-i.curve, 0)).filter(|v| *v != 0);
    if let Some(r) = &mut p.ratios {
        let top = (i.max_mhz / 100).clamp(8, 120) as u8;
        r.iter_mut().for_each(|x| *x = (*x).clamp(8, top));
        // потолок частоты — множитель при одном занятом ядре: по нему судит схема Windows
        p.freq_mhz = r.iter().max().map(|&m| u32::from(m) * 100);
    }
    p.name = p.name.trim().chars().take(24).collect();
    if p.name.is_empty() {
        p.name = "Профиль".into();
    }
}

pub fn fitted(p: &Preset, i: &Info) -> Preset {
    let mut p = p.clone();
    fit(&mut p, i);
    p
}

/// Левый край ползунка частоты: ниже 0,8 ГГц Windows еле ворочается.
pub fn freq_min(i: &Info) -> u32 {
    800.min(i.base_mhz.max(400))
}

/// Подрезаем перед самой записью: сохранённый профиль остаётся целым, даже если сегодня процессор
/// назвал пределы ниже обычных (тихий режим BIOS, работа от батареи).
pub fn limits(p: &Preset, i: &Info) -> Limits {
    let p = fitted(p, i);
    Limits {
        pl1: i.watts.then_some(p.pl1),
        pl2: i.watts.then_some(p.pl2),
        temp: i.temp.then_some(p.max_temp_c),
        freq_mhz: p.freq_mhz,
        voltage_mv: p.voltage_mv.filter(|_| i.voltage),
        curve: p.curve,
        ratios: p.ratios.filter(|_| !i.amd),
    }
}

/// Что из профиля держит схема питания Windows. `cpu_holds_freq` — частоту уже держит сам процессор.
pub fn windows(p: &Preset, i: &Info, cpu_holds_freq: bool) -> Wanted {
    let p = fitted(p, i);
    Wanted {
        freq_mhz: p.freq_mhz.filter(|_| !cpu_holds_freq),
        // на AMD потолок не выше базовой частоты Windows держит, только если выключить буст
        no_boost: i.amd && p.freq_mhz.is_some_and(|f| f <= i.base_mhz),
        epp: p.epp,
    }
}

/// «35 Вт, до 85°» под именем профиля.
pub fn subtitle(p: &Preset, i: &Info) -> String {
    let p = fitted(p, i);
    let text = match (i.watts, i.temp, p.hold_temp) {
        (true, true, true) => format!("держит {}°", p.max_temp_c),
        (true, true, false) => format!("{} Вт, до {}°", p.pl1, p.max_temp_c),
        (true, false, _) => format!("{} и {} Вт", p.pl1, p.pl2),
        (false, true, _) => format!("до {}°", p.max_temp_c),
        (false, false, _) => p.freq_mhz.map_or("любая частота".into(), |f| {
            format!("до {} ГГц", ghz(f))
        }),
    };
    crate::lang::t(&text)
}

/// 3800 → «3,8».
pub fn ghz(mhz: u32) -> String {
    format!("{:.1}", mhz as f64 / 1000.0).replace('.', ",")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn ryzen() -> Info {
        Info {
            amd: true,
            cpu: "AMD Ryzen 7 8745HS".into(),
            base_mhz: 3800,
            max_mhz: 4900,
            tdp: 45,
            tjmax: 95,
            watts: true,
            pl_min: 5,
            pl_max: 65,
            temp: true,
            temp_min: 60,
            temp_max: 95,
            ..Default::default()
        }
    }

    pub fn core(tdp: u32, base: u32, max: u32) -> Info {
        Info {
            amd: false,
            cpu: "Intel".into(),
            base_mhz: base,
            max_mhz: max,
            tdp,
            tjmax: 100,
            pl_min: 4,
            pl_max: if tdp <= 16 { 32 } else { tdp * 2 },
            temp_max: 100,
            voltage: true,
            ..ryzen()
        }
    }

    fn watts(i: &Info) -> Vec<(u32, u32)> {
        defaults(i).iter().map(|p| (p.pl1, p.pl2)).collect()
    }

    #[test]
    fn amd_defaults() {
        assert_eq!(watts(&ryzen()), [(20, 25), (35, 45), (54, 65)]);
        let p = defaults(&ryzen());
        assert_eq!((p[0].freq_mhz, p[1].freq_mhz), (Some(3800), None));
        assert_eq!(
            [p[0].max_temp_c, p[1].max_temp_c, p[2].max_temp_c],
            [75, 85, 95]
        );
        let weak = Info {
            tdp: 15,
            pl_max: 30,
            ..ryzen()
        };
        assert_eq!(watts(&weak), [(9, 12), (15, 20), (19, 25)]);
        // 28 Вт больше не получает 54/65
        let thin = Info {
            tdp: 28,
            pl_max: 56,
            ..ryzen()
        };
        assert_eq!(watts(&thin), [(12, 16), (22, 28), (34, 40)]);
        let halo = Info {
            tdp: 120,
            pl_max: 168,
            ..ryzen()
        };
        assert!(watts(&halo)[2].0 > 120, "мощный чип «Турбо» не замедляет");
    }

    #[test]
    fn intel_defaults() {
        let n100 = defaults(&core(6, 800, 3400));
        assert_eq!(
            (n100[0].pl1, n100[0].pl2, n100[0].freq_mhz),
            (6, 8, Some(1800))
        );
        assert_eq!((n100[2].pl1, n100[2].freq_mhz), (12, None));
        let u = defaults(&core(15, 1600, 3400));
        assert_eq!((u[0].pl1, u[0].freq_mhz, u[1].pl2), (10, Some(1200), 20));
        let d = defaults(&core(125, 3800, 5100));
        assert_eq!((d[0].pl1, d[0].freq_mhz, d[2].pl2), (50, Some(3800), 250));
        for p in n100.iter().chain(&u).chain(&d) {
            assert_eq!(p.voltage_mv, None, "напряжение само не меняется никогда");
        }
    }

    #[test]
    fn fit_keeps_values_acceptable() {
        let mut p = Preset {
            pl1: 900,
            pl2: 3,
            max_temp_c: 120,
            freq_mhz: Some(9000),
            epp: Some(200),
            ..Default::default()
        };
        fit(&mut p, &ryzen());
        assert_eq!(
            (p.pl1, p.pl2, p.max_temp_c, p.freq_mhz, p.epp),
            (65, 65, 95, None, Some(100))
        );
        assert_eq!(p.name, "Профиль");
        let mut low = Preset {
            freq_mhz: Some(100),
            voltage_mv: Some(-400),
            ..Default::default()
        };
        fit(&mut low, &core(65, 3000, 5000));
        assert_eq!((low.freq_mhz, low.voltage_mv), (Some(800), Some(-150)));
    }

    #[test]
    fn limits_are_cut_on_the_way_to_the_cpu() {
        let p = Preset {
            pl1: 54,
            pl2: 65,
            max_temp_c: 95,
            freq_mhz: Some(0),
            voltage_mv: Some(-60),
            ..Default::default()
        };
        let quiet = Info {
            pl_max: 30,
            ..ryzen()
        };
        let l = limits(&p, &quiet);
        assert_eq!((l.pl1, l.pl2, l.voltage_mv), (Some(30), Some(30), None));
        // «0 МГц» из старых настроек в схеме питания значило бы «без потолка»
        assert_eq!(windows(&p, &quiet, false).freq_mhz, Some(3800));
        assert_eq!(limits(&p, &core(65, 3000, 5000)).voltage_mv, Some(-60));
    }

    #[test]
    fn windows_part() {
        let i = ryzen();
        let p = |f| Preset {
            freq_mhz: f,
            ..Default::default()
        };
        assert_eq!(
            windows(&p(Some(3800)), &i, false),
            Wanted {
                freq_mhz: Some(3800),
                no_boost: true,
                epp: None
            }
        );
        assert!(!windows(&p(Some(4100)), &i, false).no_boost);
        assert_eq!(
            windows(&p(Some(4100)), &core(65, 3000, 5000), true).freq_mhz,
            None
        );
    }

    #[test]
    fn captions() {
        let i = ryzen();
        let mut p = defaults(&i).remove(1);
        assert_eq!(subtitle(&p, &i), "35 Вт, до 85°");
        p.hold_temp = true;
        assert_eq!(subtitle(&p, &i), "держит 85°");
        assert_eq!(ghz(4060), "4,1");
    }
}
