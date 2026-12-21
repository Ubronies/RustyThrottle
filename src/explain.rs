//! Что сдерживает процессор, обычными словами.

use crate::hw::Reason;
use crate::presets::ghz;

/// Действующие пределы: по ним фразы называют числа.
#[derive(Clone, Copy, Debug, Default)]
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
        (Reason::Nothing, _) => "Без ограничений".into(),
        (Reason::Long, Limit { pl1: Some(w), .. }) => format!("Упёрся в {w} Вт"),
        (Reason::Peak, Limit { pl2: Some(w), .. }) => format!("Пик до {w} Вт"),
        (Reason::Temp, Limit { temp: Some(t), .. }) => format!("Упёрся в {t} °C"),
        (
            Reason::Freq,
            Limit {
                freq_mhz: Some(f), ..
            },
        ) => format!("Держу {} ГГц", ghz(*f)),
        (Reason::Board, _) => "Сбрасывает плата".into(),
        (Reason::Temp, _) => "Упёрся в нагрев".into(),
        (Reason::Freq, _) => "Держу частоту".into(),
        _ => "Упёрся в мощность".into(),
    }
}

/// Полная фраза для страницы «Ядра и пределы».
pub fn full(r: Reason, l: &Limit) -> String {
    let mut text = now(r, l);
    if l.refused {
        text += " Выше процессор не пускает.";
    }
    text
}

fn now(r: Reason, l: &Limit) -> String {
    match (r, l) {
        (Reason::Nothing, _) => "Сейчас процессор ничем не ограничен.".into(),
        (Reason::Long, Limit { pl1: Some(w), .. }) => {
            format!("Сейчас сдерживает долгая мощность, предел {w} Вт.")
        }
        (Reason::Long, _) => "Сейчас сдерживает заводской предел долгой мощности.".into(),
        (Reason::Peak, Limit { pl2: Some(w), .. }) => {
            format!("Сейчас короткий пик, предел {w} Вт.")
        }
        (Reason::Peak, _) => "Сейчас короткий пик до заводского предела.".into(),
        (Reason::Temp, Limit { temp: Some(t), .. }) => {
            format!("Сейчас сдерживает нагрев, потолок {t} °C.")
        }
        (Reason::Temp, _) => "Сейчас сдерживает нагрев до заводского потолка.".into(),
        (
            Reason::Freq,
            Limit {
                freq_mhz: Some(f), ..
            },
        ) => format!("Сейчас сдерживает потолок частоты {} ГГц.", ghz(*f)),
        (Reason::Freq, _) => "Сейчас сдерживает потолок частоты.".into(),
        (Reason::Board, _) => {
            "Сейчас частоту сбрасывает плата: питание, ток или её датчик. Лимиты тут не помогут."
                .into()
        }
    }
}

/// Название причины в таблице долей и в журнале.
pub fn name(r: Reason) -> &'static str {
    match r {
        Reason::Nothing => "Ничего",
        Reason::Long => "Долгая мощность",
        Reason::Peak => "Короткий пик",
        Reason::Temp => "Температура",
        Reason::Freq => "Частота",
        Reason::Board => "Плата",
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
        assert_eq!(short(Reason::Temp, &l), "Упёрся в 85 °C");
        assert!(full(Reason::Temp, &l).contains("не пускает"));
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
        assert_eq!(short(Reason::Long, &l), "Упёрся в 35 Вт");
        assert_eq!(short(Reason::Freq, &l), "Держу 3,8 ГГц");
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
