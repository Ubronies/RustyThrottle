//! Подбор профилей под компьютер: гоняем тест на разной мощности и ищем, где лишние ватты
//! дают только нагрев.

use std::time::Duration;

use crate::config::Preset;
use crate::hw::Info;
use crate::lang::t;
use crate::presets;
use crate::stress::{Outcome, Test};

/// Один шаг: 20 секунд прогрева и 10 секунд измерений.
/// shortcut: корпус за это время прогревается не до конца, настоящая температура на 3–6° выше;
/// понадобится точнее — удлинять шаг.
const STEP: Duration = Duration::from_secs(30);

/// Доля наибольшей скорости: «Тихий», «Баланс», «Турбо».
const SHARES: [f32; 3] = [0.75, 0.9, 0.99];

/// Что намерили при одном лимите.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub limit: u32,
    pub watts: f32,
    pub speed: f32,
    pub temp: f32,
}

/// Предложение для одного профиля.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice {
    pub watts: u32,
    pub temp: f32,
    /// Доля наибольшей скорости.
    pub speed: f32,
}

pub struct Tune {
    steps: Vec<u32>,
    temp_max: u8,
    test: Test,
    pub points: Vec<Point>,
}

pub enum Progress {
    Going,
    /// Новый лимит: его надо поставить.
    Next,
    Done(Result<[Choice; 3], &'static str>),
}

impl Tune {
    pub fn start(i: &Info) -> Self {
        Self {
            steps: steps(i),
            temp_max: i.temp_max,
            test: Test::start(String::new(), STEP),
            points: Vec::new(),
        }
    }

    pub fn limit(&self) -> u32 {
        self.steps[self.points.len().min(self.steps.len() - 1)]
    }

    /// Лимиты текущего шага: мощность без запаса на рывки, остальное процессору не мешает.
    pub fn preset(&self) -> Preset {
        Preset {
            pl1: self.limit(),
            pl2: self.limit(),
            max_temp_c: self.temp_max,
            ..Default::default()
        }
    }

    pub fn share(&self) -> f32 {
        (self.points.len() as f32 + self.test.progress()) / self.steps.len() as f32
    }

    /// Номер шага, всего шагов, сколько осталось.
    pub fn stage(&self) -> (usize, usize, Duration) {
        let n = self.points.len();
        let later = self.steps.len().saturating_sub(n + 1) as u32;
        (n + 1, self.steps.len(), self.test.left() + STEP * later)
    }

    pub fn sample(&mut self, temp: Option<f32>, watts: Option<f32>, mhz: u32) -> Progress {
        let Some(o) = self.test.sample(temp, watts, mhz) else {
            return Progress::Going;
        };
        if o.errors > 0 {
            return Progress::Done(Err(
                "Процессор ошибся в расчётах, хотя напряжение заводское. Проверьте охлаждение и память.",
            ));
        }
        self.points.push(point(self.limit(), &o));
        if self.points.len() == self.steps.len() || enough(&self.points, self.temp_max) {
            return Progress::Done(choose(&self.points));
        }
        self.test = Test::start(String::new(), STEP);
        Progress::Next
    }
}

fn point(limit: u32, o: &Outcome) -> Point {
    Point {
        limit,
        watts: if o.watts > 0.0 { o.watts } else { limit as f32 },
        speed: o.speed,
        temp: o.temp,
    }
}

/// Шесть лимитов от трети заводской мощности и до двух с половиной: выше слабым корпусам не нужно.
fn steps(i: &Info) -> Vec<u32> {
    let top = i.pl_max.min((i.tdp * 5 / 2).max(12)).max(i.pl_min + 1) as f32;
    let low = (i.tdp as f32 * 0.35).max(i.pl_min as f32).min(top * 0.6);
    let mut v: Vec<u32> = (0..6)
        .map(|n| (low * (top / low).powf(n as f32 / 5.0)).round() as u32)
        .collect();
    v.dedup();
    v
}

/// Дальше пробовать незачем: процессор больше не берёт, упёрся в температуру или не ускоряется.
fn enough(p: &[Point], temp_max: u8) -> bool {
    let Some(last) = p.last() else { return false };
    let full = last.watts < last.limit as f32 * 0.85;
    let hot = temp_max > 0 && last.temp >= f32::from(temp_max) - 2.0;
    let flat = p.len() > 1 && last.speed < p[p.len() - 2].speed * 1.015;
    full || hot || flat
}

fn choose(p: &[Point]) -> Result<[Choice; 3], &'static str> {
    if p.first().is_some_and(|f| f.watts > f.limit as f32 * 1.4 + 2.0) {
        return Err("Процессор не слушается лимита мощности: его держит BIOS. Подобрать не получится.");
    }
    let top = p.iter().map(|x| x.speed).fold(0.0, f32::max);
    if p.len() < 2 || top <= 0.0 {
        return Err("Не получилось измерить скорость. Закройте тяжёлые программы и попробуйте ещё раз.");
    }
    Ok(SHARES.map(|share| at(p, top, share)))
}

/// Наименьшая мощность, при которой скорость доходит до доли `share` от наибольшей.
fn at(p: &[Point], top: f32, share: f32) -> Choice {
    let want = top * share;
    let n = p.iter().position(|x| x.speed >= want).unwrap_or(p.len() - 1);
    let b = p[n];
    let (watts, temp, speed) = match n.checked_sub(1).map(|i| p[i]) {
        Some(a) if b.speed > a.speed => {
            let k = ((want - a.speed) / (b.speed - a.speed)).clamp(0.0, 1.0);
            let mix = |a: f32, b: f32| a + (b - a) * k;
            (mix(a.watts, b.watts), mix(a.temp, b.temp), want)
        }
        // уже первый шаг достаточно быстрый
        _ => (b.watts, b.temp, b.speed),
    };
    Choice {
        watts: watts.round() as u32,
        temp,
        speed: speed / top,
    }
}

/// Почему подбор пора прервать: без зарядки или драйвера процессор работает по чужим лимитам,
/// и остальные шаги измерили бы их, а не наши.
pub fn trouble(online: bool, on_battery: Option<bool>) -> Option<&'static str> {
    if !online {
        Some("Подбор остановлен: драйвер не отвечает. Профили прежние.")
    } else if on_battery == Some(true) {
        Some("Подбор остановлен: отключили зарядку. Профили прежние.")
    } else {
        None
    }
}

/// Скорость измерена без потолка частоты: профилям, где он есть, столько не выдать.
pub fn capped(list: &[Preset]) -> String {
    let names = list.iter().filter(|p| p.freq_mhz.is_some());
    let names: Vec<_> = names.map(|p| t(&p.name)).collect();
    if names.is_empty() {
        return String::new();
    }
    format!(
        "Частота ограничена в профилях: {}. Их скорость может быть ниже, чем в таблице.",
        names.join(", ")
    )
}

/// Записать подобранную мощность в профили. Пик остаётся в той же пропорции, что и по умолчанию,
/// температура, частота и остальное — как настроил пользователь.
pub fn apply(list: &mut [Preset], choice: &[Choice; 3], i: &Info) {
    for ((p, c), usual) in list.iter_mut().zip(choice).zip(presets::defaults(i)) {
        p.pl1 = c.watts;
        p.pl2 = (c.watts as f32 * usual.pl2 as f32 / usual.pl1.max(1) as f32).round() as u32;
        presets::fit(p, i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::tests::{core, ryzen};

    fn p(limit: u32, watts: f32, speed: f32, temp: f32) -> Point {
        Point {
            limit,
            watts,
            speed,
            temp,
        }
    }

    #[test]
    fn steps_fit_the_cpu() {
        assert_eq!(steps(&ryzen()), [16, 21, 28, 37, 49, 65]);
        let n100 = steps(&core(6, 800, 3400));
        assert!(n100[0] >= 4 && *n100.last().unwrap() == 15, "{n100:?}");
        assert!(n100.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(*steps(&core(65, 3000, 5000)).last().unwrap(), 130);
    }

    #[test]
    fn stops_when_more_watts_do_not_help() {
        let two = [p(16, 16.0, 300.0, 55.0), p(21, 21.0, 360.0, 60.0)];
        assert!(!enough(&two, 95));
        let with = |x| [two[0], two[1], x];
        assert!(enough(&with(p(65, 48.0, 560.0, 80.0)), 95), "больше не берёт");
        assert!(enough(&with(p(28, 28.0, 420.0, 93.5)), 95), "горячо");
        assert!(enough(&with(p(28, 28.0, 362.0, 70.0)), 95), "не быстрее");
    }

    #[test]
    fn finds_where_watts_stop_paying_off() {
        let run = [
            p(16, 16.0, 300.0, 52.0),
            p(21, 21.0, 380.0, 57.0),
            p(28, 28.0, 460.0, 63.0),
            p(37, 37.0, 530.0, 71.0),
            p(49, 48.0, 560.0, 84.0),
        ];
        let c = choose(&run).unwrap();
        assert!(c[0].watts < c[1].watts && c[1].watts < c[2].watts, "{c:?}");
        assert_eq!((c[0].watts, c[1].watts), (25, 34));
        assert!((c[1].speed - 0.9).abs() < 0.01 && c[2].temp > 80.0);
        let i = ryzen();
        let mut list = presets::defaults(&i);
        list[0].max_temp_c = 70;
        apply(&mut list, &c, &i);
        assert_eq!((list[0].pl1, list[0].pl2, list[0].max_temp_c), (25, 31, 70));
        assert!(list[2].pl2 >= list[2].pl1);
    }

    #[test]
    fn stops_without_charger_or_driver() {
        assert!(trouble(true, None).is_none() && trouble(true, Some(false)).is_none());
        assert!(trouble(true, Some(true)).unwrap().contains("зарядку"));
        assert!(trouble(false, Some(false)).unwrap().contains("драйвер"));
    }

    #[test]
    fn warns_about_a_frequency_cap() {
        let mut list = presets::defaults(&core(6, 800, 3400));
        assert!(capped(&list).contains("Тихий, Баланс"), "{}", capped(&list));
        list.iter_mut().for_each(|p| p.freq_mhz = None);
        assert_eq!(capped(&list), "");
    }

    #[test]
    fn says_when_the_limit_does_not_work() {
        let stuck = [p(16, 45.0, 500.0, 80.0), p(21, 45.0, 500.0, 80.0)];
        assert!(choose(&stuck).unwrap_err().contains("BIOS"));
        assert!(choose(&[p(16, 16.0, 0.0, 50.0)]).is_err());
    }
}
