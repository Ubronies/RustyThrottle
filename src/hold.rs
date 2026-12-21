//! «Держать температуру»: сама подбирает долгую мощность, чтобы процессор стоял чуть ниже заданных градусов.

pub struct Hold {
    watts: f32,
    temp: Option<f32>,
}

impl Hold {
    pub fn new(start_watts: u32) -> Self {
        Self {
            watts: start_watts as f32,
            temp: None,
        }
    }

    pub fn watts(&self) -> u32 {
        self.watts.round() as u32
    }

    /// Один шаг раз в 1,5–2 с. Возвращает долгую мощность, Вт.
    pub fn step(&mut self, temp: f32, drawn: Option<f32>, target: u8, min: u32, max: u32) -> u32 {
        let t = self.temp.map_or(temp, |old| (old + temp) / 2.0);
        self.temp = Some(t);
        // на 2° ниже потолка: в сам потолок упирается уже процессор, рывками
        let spare = f32::from(target) - 2.0 - t;
        let drawn = drawn.unwrap_or(self.watts);
        // процессор ещё не дошёл до прошлого лимита (у Intel на это уходит до минуты):
        // снижать дальше рано, уехали бы вдвое ниже нужного
        if spare < 0.0 && drawn > self.watts * 1.1 {
            return self.watts();
        }
        if spare < 0.0 {
            // лимит выше потребления ничего не держит — начинаем снижать от потребления
            self.watts = self.watts.min(drawn + 1.0) + (spare * 0.6).max(-6.0);
        } else if drawn >= self.watts * 0.85 {
            self.watts += (spare * 0.25).min(2.0);
        }
        self.watts = self.watts.clamp(min as f32, max.max(min) as f32);
        self.watts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Модель: градус на ватт и инерция 8 с. Возвращает температуру и мощность через 5 минут.
    fn run(target: u8, load: f32, degrees_per_watt: f32) -> (f32, f32) {
        let mut h = Hold::new(35);
        let (mut temp, mut limit) = (45.0f32, 35u32);
        for _ in 0..150 {
            let drawn = load.min(limit as f32);
            temp += (35.0 + drawn * degrees_per_watt - temp) * 0.22;
            limit = h.step(temp, Some(drawn), target, 5, 65);
        }
        (temp, limit as f32)
    }

    #[test]
    fn settles_below_target() {
        for (target, k) in [(75, 1.0), (85, 1.5), (90, 0.9)] {
            let (temp, watts) = run(target, 65.0, k);
            assert!(
                (temp - (target as f32 - 2.0)).abs() < 2.5,
                "цель {target}: вышло {temp}° при {watts} Вт"
            );
        }
    }

    /// Лимит Intel действует через усреднение: мощность приходит к нему за полминуты.
    #[test]
    fn slow_limit_does_not_undershoot() {
        let mut h = Hold::new(65);
        let (mut temp, mut limit, mut drawn) = (45.0f32, 65u32, 65.0f32);
        let mut lowest = 65;
        for _ in 0..300 {
            drawn += (limit as f32 - drawn) * 0.08;
            temp += (35.0 + drawn - temp) * 0.22;
            limit = h.step(temp, Some(drawn), 75, 5, 65);
            lowest = lowest.min(limit);
        }
        assert!((temp - 73.0).abs() < 3.0, "вышло {temp}°");
        assert!(lowest >= 32, "провалились до {lowest} Вт при нужных 38");
    }

    #[test]
    fn light_load_does_not_wind_up() {
        let (_, watts) = run(85, 10.0, 1.0);
        assert!(watts <= 36.0, "лимит уехал к {watts}");
        assert_eq!(run(60, 65.0, 10.0).1, 5.0, "ниже минимума не опускаемся");
    }
}
