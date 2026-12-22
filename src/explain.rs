//! Что сдерживает процессор, обычными словами.

use crate::hw::Reason;
use crate::lang::t;
use crate::presets::ghz;

/// Действующие пределы: по ним фразы называют числа.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default)]
pub struct Limit {
    pub pl1: Option<u32>,
    pub pl2: Option<u32>,
    pub temp: Option<u8>,
    pub freq_mhz: Option<u32>,
    /// Процессор принял меньше, чем просит профиль.
    pub refused: bool,
}

impl Limit {
    /// Назвать настоящий предел `cap` той причины, что действует сейчас.
    pub fn correct(&mut self, r: Reason, cap: Option<f32>) {
        let Some(cap) = cap.map(|c| c.round() as u32) else {
            return;
        };
        let asked = match r {
            Reason::Long => self.pl1.replace(cap),
            Reason::Peak => self.pl2.replace(cap),
            Reason::Temp => self.temp.replace(cap as u8).map(u32::from),
            _ => None,
        };
        self.refused = asked.is_some_and(|a| cap < a);
    }
}

/// Для плашки наверху окна, до ~20 букв.
pub fn short(r: Reason, l: &Limit) -> String {
    match (r, l) {
        (Reason::Nothing, _) => "В пределах лимитов".into(),
        (Reason::Long, Limit { pl1: Some(w), .. }) => format!("Ограничен: {w} Вт"),
        (Reason::Peak, Limit { pl2: Some(w), .. }) => format!("Ограничен: пик {w} Вт"),
        (Reason::Temp, Limit { temp: Some(t), .. }) => format!("Ограничен: {t} °C"),
        (
            Reason::Freq,
            Limit {
                freq_mhz: Some(f), ..
            },
        ) => format!("Ограничен: {} ГГц", ghz(*f)),
        (Reason::Board, _) => "Ограничен платой".into(),
        (Reason::Temp, _) => "Ограничен нагревом".into(),
        (Reason::Freq, _) => "Ограничен частотой".into(),
        _ => "Ограничен мощностью".into(),
    }
}

/// Полная фраза для страницы «Ядра».
pub fn full(r: Reason, l: &Limit) -> String {
    let mut text = t(&now(r, l));
    if l.refused {
        text += &t(" Выше сам процессор не разрешает.");
    }
    text
}

fn now(r: Reason, l: &Limit) -> String {
    match (r, l) {
        (Reason::Nothing, _) => "Сейчас процессор не доходит до лимитов.".into(),
        (Reason::Long, Limit { pl1: Some(w), .. }) => {
            format!("Сейчас действует лимит постоянной мощности, {w} Вт.")
        }
        (Reason::Long, _) => "Сейчас действует заводской лимит мощности.".into(),
        (Reason::Peak, Limit { pl2: Some(w), .. }) => {
            format!("Сейчас действует лимит кратковременного пика, {w} Вт.")
        }
        (Reason::Peak, _) => "Сейчас действует заводской лимит кратковременного пика.".into(),
        (Reason::Temp, Limit { temp: Some(t), .. }) => {
            format!("Сейчас действует лимит температуры, {t} °C.")
        }
        (Reason::Temp, _) => "Сейчас действует заводской лимит температуры.".into(),
        (
            Reason::Freq,
            Limit {
                freq_mhz: Some(f), ..
            },
        ) => format!("Сейчас действует лимит частоты, {} ГГц.", ghz(*f)),
        (Reason::Freq, _) => "Сейчас действует лимит частоты.".into(),
        (Reason::Board, _) => {
            "Сейчас частоту снижает материнская плата: питание, ток или датчик. Лимиты тут не помогут."
                .into()
        }
    }
}

/// Название причины в таблице долей и в журнале.
pub fn name(r: Reason) -> &'static str {
    match r {
        Reason::Nothing => "Без ограничений",
        Reason::Long => "Постоянная мощность",
        Reason::Peak => "Кратковременный пик",
        Reason::Temp => "Температура",
        Reason::Freq => "Частота",
        Reason::Board => "Материнская плата",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_limit_the_cpu_really_took() {
        let mut l = Limit {
            pl1: Some(54),
            temp: Some(95),
            ..Default::default()
        };
        l.correct(Reason::Temp, Some(85.001));
        assert_eq!(short(Reason::Temp, &l), "Ограничен: 85 °C");
        assert!(full(Reason::Temp, &l).contains("не разрешает"));
        l.correct(Reason::Long, Some(54.000004));
        assert_eq!((l.pl1, l.refused), (Some(54), false));
    }

    #[test]
    fn phrases_are_complete() {
        let l = Limit {
            pl1: Some(35),
            pl2: Some(45),
            temp: Some(85),
            freq_mhz: Some(3800),
            refused: false,
        };
        assert_eq!(short(Reason::Long, &l), "Ограничен: 35 Вт");
        assert_eq!(short(Reason::Freq, &l), "Ограничен: 3,8 ГГц");
        for r in [
            Reason::Nothing,
            Reason::Long,
            Reason::Peak,
            Reason::Temp,
            Reason::Freq,
            Reason::Board,
        ] {
            for l in [l, Limit::default()] {
                assert!(short(r, &l).chars().count() <= 20, "{}", short(r, &l));
                assert!(full(r, &l).ends_with('.'));
            }
        }
    }
}
