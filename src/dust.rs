//! «Пора чистить от пыли»: сравниваем, на сколько градусов нагревает один ватт сейчас и в начале.
//!
//! За день складываем спокойные минуты с разной мощностью и берём наклон прямой «ватты — градусы».
//! Комнатная температура сдвигает прямую целиком, а наклон не меняет, поэтому жара за пыль не сойдёт.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Столько первых дней — «как было, когда чисто».
pub const BASE: usize = 7;
/// Столько последних дней сравниваем с ними.
const RECENT: usize = 5;

/// Суммы для прямой по точкам одного дня.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
struct Day {
    day: u32,
    n: u32,
    w: f64,
    t: f64,
    ww: f64,
    wt: f64,
}

impl Day {
    fn add(&mut self, watts: f64, temp: f64) {
        self.n += 1;
        self.w += watts;
        self.t += temp;
        self.ww += watts * watts;
        self.wt += watts * temp;
    }

    /// Градусов на ватт. None — мало точек или мощность весь день одинаковая.
    fn slope(&self) -> Option<f64> {
        let n = f64::from(self.n);
        if self.n < 300 {
            return None;
        }
        let spread = self.ww / n - (self.w / n).powi(2);
        let together = self.wt / n - self.w / n * self.t / n;
        Some(together / spread).filter(|s| spread >= 4.0 && (0.05..10.0).contains(s))
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Dust {
    days: Vec<Day>,
    /// День, когда последний раз сказали.
    told: u32,
    #[serde(skip)]
    last: VecDeque<(f32, f32)>,
    #[serde(skip)]
    saved: Option<Instant>,
}

fn file() -> PathBuf {
    crate::setup::user_dir().join("dust.json")
}

fn today() -> u32 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    (now.unwrap_or_default().as_secs() / 86400) as u32
}

impl Dust {
    pub fn load() -> Self {
        // до 0.5.0 счёт лежал рядом с программой
        let old = crate::setup::data_dir().join("dust.json");
        std::fs::read(file())
            .or_else(|_| std::fs::read(old))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Начать сравнение заново: корпус почистили или напоминание выключили.
    pub fn forget() {
        // пустой, а не удалённый: иначе нашёлся бы счёт прежней версии
        let _ = crate::win::write_atomic(&file(), b"{}");
    }

    /// Сколько дней уже годятся для сравнения.
    pub fn collected(&self) -> usize {
        self.days.iter().filter(|d| d.slope().is_some()).count()
    }

    /// Очередное измерение. Some — пора сказать: на столько градусов горячее при заводской мощности.
    pub fn sample(&mut self, temp: Option<f32>, watts: Option<f32>, tdp: u32) -> Option<f32> {
        let (Some(t), Some(w)) = (temp, watts) else {
            return None;
        };
        let day = today();
        let rise = self.add(day, t, w, tdp);
        let due = self
            .saved
            .is_none_or(|at| at.elapsed() > Duration::from_secs(600));
        if due || rise.is_some() {
            self.saved = Some(Instant::now());
            let bytes = serde_json::to_vec(self).expect("дни сериализуются");
            if let Err(e) = crate::win::write_atomic(&file(), &bytes) {
                crate::win::log(&format!("данные о нагреве не записались: {e}"));
            }
        }
        rise
    }

    fn add(&mut self, day: u32, t: f32, w: f32, tdp: u32) -> Option<f32> {
        if self.days.last().is_none_or(|d| d.day != day) {
            // неудачный день не занимает места, середину старых забываем
            if self.days.last().is_some_and(|d| d.slope().is_none()) {
                self.days.pop();
            }
            if self.days.len() > 90 {
                self.days.remove(BASE);
            }
            self.days.push(Day {
                day,
                ..Default::default()
            });
        }
        if self.steady(t, w) {
            self.days.last_mut()?.add(w.into(), t.into());
        }
        let rise = self.rise(tdp)?;
        // напоминаем раз в две недели
        if self.told != 0 && day.saturating_sub(self.told) < 14 {
            return None;
        }
        self.told = day;
        Some(rise)
    }

    /// Минуту держатся и мощность, и температура: корпус прогрелся под эту нагрузку.
    fn steady(&mut self, t: f32, w: f32) -> bool {
        self.last.push_back((t, w));
        if self.last.len() <= 30 {
            return false;
        }
        self.last.pop_front();
        let spread = |f: fn(&(f32, f32)) -> f32| {
            let (lo, hi) = self
                .last
                .iter()
                .map(f)
                .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
            hi - lo
        };
        spread(|p| p.0) <= 4.0 && spread(|p| p.1) <= (w * 0.25).max(3.0)
    }

    /// На сколько градусов стало горячее при заводской мощности, если разница заметная.
    fn rise(&self, tdp: u32) -> Option<f32> {
        let s: Vec<f64> = self.days.iter().filter_map(Day::slope).collect();
        if s.len() < BASE + RECENT {
            return None;
        }
        let (was, now) = (median(&s[..BASE]), median(&s[s.len() - RECENT..]));
        let rise = (now - was) * f64::from(tdp.max(6));
        (now >= was * 1.25 && rise >= 7.0).then_some(rise as f32)
    }
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// День работы: четыре нагрузки по 6 минут. Возвращает, когда сказали.
    fn day(d: &mut Dust, n: u32, room: f32, per_watt: f32) -> Option<f32> {
        let mut said = None;
        for w in [8.0f32, 15.0, 25.0, 35.0] {
            for k in 0..180 {
                let noise = (k % 5) as f32 * 0.3;
                said = said.or(d.add(n, room + w * per_watt + noise, w + noise, 45));
            }
        }
        said
    }

    #[test]
    fn hot_summer_is_not_dust() {
        let mut d = Dust::default();
        for n in 1..=12 {
            assert_eq!(day(&mut d, n, 22.0, 1.0), None);
        }
        assert_eq!(d.collected(), 12);
        for n in 13..=40 {
            assert_eq!(day(&mut d, n, 34.0, 1.0), None, "жара сдвигает всё одинаково");
        }
    }

    #[test]
    fn dust_is_noticed_once_in_two_weeks() {
        let mut d = Dust::default();
        (1..=10).for_each(|n| assert_eq!(day(&mut d, n, 22.0, 1.0), None));
        let said: Vec<_> = (11..=31)
            .filter_map(|n| day(&mut d, n, 22.0, 1.4).map(|r| (n, r)))
            .collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!((said[0].1 - 18.0).abs() < 2.0, "{said:?}");
        assert!(said[1].0 - said[0].0 >= 14);
    }

    #[test]
    fn idle_days_do_not_count() {
        let mut d = Dust::default();
        for n in 1..=5 {
            (0..2000).for_each(|_| assert_eq!(d.add(n, 45.0, 6.0, 45), None));
        }
        assert_eq!((d.collected(), d.days.len()), (0, 1));
    }
}
