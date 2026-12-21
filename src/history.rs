//! Последний час измерений: графики, доли причин и строки журнала.

use std::collections::VecDeque;
use std::fmt::Write;
use std::time::{Duration, Instant};

use crate::hw::Reason;

#[derive(Clone, Copy, Debug)]
pub struct Point {
    pub at: Instant,
    pub temp: Option<f32>,
    pub watts: Option<f32>,
    pub mhz: u32,
    pub reason: Reason,
}

#[derive(Default)]
pub struct History(VecDeque<Point>);

const HOUR: Duration = Duration::from_secs(3600);
/// Между измерениями прошло больше — компьютер спал, линию рвём.
const GAP: Duration = Duration::from_secs(12);
/// Столько показывают графики.
pub const GRAPH: Duration = Duration::from_secs(600);

impl History {
    pub fn push(&mut self, p: Point) {
        while self.0.front().is_some_and(|f| p.at - f.at > HOUR) {
            self.0.pop_front();
        }
        self.0.push_back(p);
    }

    /// Доля времени по причинам за час, 0..1.
    pub fn share(&self, reason: Reason) -> f32 {
        let (mut all, mut ours) = (0.0, 0.0);
        for (a, b) in self.0.iter().zip(self.0.iter().skip(1)) {
            let dt = (b.at - a.at).min(GAP).as_secs_f32();
            all += dt;
            if b.reason == reason {
                ours += dt;
            }
        }
        if all > 0.0 {
            ours / all
        } else {
            0.0
        }
    }

    /// Линия за последние 10 минут в поле 1000×100: команды для Path. `range` — низ и верх шкалы.
    pub fn line(
        &self,
        now: Instant,
        range: (f32, f32),
        value: impl Fn(&Point) -> Option<f32>,
    ) -> String {
        let mut s = String::new();
        let mut last: Option<Instant> = None;
        for p in self.0.iter().filter(|p| now - p.at <= GRAPH) {
            let Some(v) = value(p) else {
                last = None;
                continue;
            };
            let x = 1000.0 * (1.0 - (now - p.at).as_secs_f32() / GRAPH.as_secs_f32());
            let y = 100.0 * (1.0 - ((v - range.0) / (range.1 - range.0)).clamp(0.0, 1.0));
            let step = if last.is_some_and(|l| p.at - l <= GAP) {
                'L'
            } else {
                'M'
            };
            let _ = write!(s, "{step}{x:.1} {y:.1}");
            last = Some(p.at);
        }
        s
    }

    /// Наибольшее значение за 10 минут.
    pub fn top(&self, now: Instant, value: impl Fn(&Point) -> Option<f32>) -> Option<f32> {
        self.0
            .iter()
            .filter(|p| now - p.at <= GRAPH)
            .filter_map(value)
            .max_by(f32::total_cmp)
    }
}

/// Журнал для Excel: точка с запятой, запятая в числах, UTF-8 с меткой.
pub const CSV_HEAD: &str =
    "\u{feff}Время;Температура, °C;Мощность, Вт;Частота, ГГц;Занято, %;Профиль;Что сдерживает\r\n";

pub fn csv_line(time: &str, p: &Point, load: f32, preset: &str, reason: &str) -> String {
    let n = |v: Option<f32>, d: usize| {
        v.map_or(String::new(), |v| format!("{v:.d$}").replace('.', ","))
    };
    format!(
        "{time};{};{};{};{};{};{reason}\r\n",
        n(p.temp, 0),
        n(p.watts, 1),
        n(Some(p.mhz as f32 / 1000.0), 2),
        n(Some(load), 0),
        preset.replace([';', '\r', '\n'], " ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(at: Instant, temp: f32, reason: Reason) -> Point {
        Point {
            at,
            temp: Some(temp),
            watts: Some(20.5),
            mhz: 3456,
            reason,
        }
    }

    #[test]
    fn shares_by_time() {
        let (t, mut h) = (Instant::now(), History::default());
        assert_eq!(h.share(Reason::Long), 0.0);
        for i in 0..=10u32 {
            let r = if i <= 3 {
                Reason::Long
            } else {
                Reason::Nothing
            };
            h.push(point(t + Duration::from_secs(2 * i as u64), 50.0, r));
        }
        assert!((h.share(Reason::Long) - 0.3).abs() < 1e-4);
        assert!((h.share(Reason::Nothing) - 0.7).abs() < 1e-4);
    }

    #[test]
    fn keeps_one_hour() {
        let (t, mut h) = (Instant::now(), History::default());
        for i in 0..5000u64 {
            h.push(point(t + Duration::from_secs(2 * i), 50.0, Reason::Nothing));
        }
        assert!((1799..=1801).contains(&h.0.len()));
    }

    #[test]
    fn line_breaks_on_sleep() {
        let (t, mut h) = (Instant::now(), History::default());
        h.push(point(t, 40.0, Reason::Nothing));
        h.push(point(t + Duration::from_secs(2), 60.0, Reason::Nothing));
        h.push(point(t + Duration::from_secs(300), 100.0, Reason::Nothing));
        let s = h.line(t + Duration::from_secs(600), (0.0, 100.0), |p| p.temp);
        assert_eq!(s, "M0.0 60.0L3.3 40.0M500.0 0.0");
        assert_eq!(h.top(t + Duration::from_secs(600), |p| p.temp), Some(100.0));
    }

    #[test]
    fn csv() {
        let p = point(Instant::now(), 71.4, Reason::Long);
        assert_eq!(
            csv_line("t", &p, 33.3, "Ти;хий", "мощность"),
            "t;71;20,5;3,46;33;Ти хий;мощность\r\n"
        );
    }
}
