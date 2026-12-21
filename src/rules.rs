//! Автоматика: какой профиль включить самой. Решение — чистая функция, Windows спрашиваем отдельно.
//!
//! Порядок: перегрев, запущенная программа, питание. Правило срабатывает, когда меняется обстановка;
//! выбранный руками профиль живёт до следующей перемены.

use std::time::{Duration, Instant};

use crate::config::Rules;

#[derive(Default)]
pub struct Auto {
    /// Что правила хотели в прошлый раз (None — ничего).
    last: Option<usize>,
    /// Что вернуть после временного правила: прежний профиль и то, чего тогда хотело правило питания.
    back: Option<(Option<usize>, Option<usize>)>,
    hot_since: Option<Instant>,
    cool_since: Option<Instant>,
    hot: bool,
    warned: Option<Instant>,
}

pub struct Now<'a> {
    pub at: Instant,
    pub temp: Option<f32>,
    /// None — батареи нет.
    pub on_battery: Option<bool>,
    /// Имена запущенных программ строчными.
    pub running: &'a [String],
}

impl Auto {
    /// Что включить сейчас; None — оставить как есть, Some(None) — вернуться к работе без профиля.
    pub fn step(&mut self, r: &Rules, active: Option<usize>, now: &Now) -> Option<Option<usize>> {
        self.track_heat(r, now);
        let app = r.apps.iter().find(|a| a.on && now.running.contains(&a.exe));
        let power = match now.on_battery {
            Some(b) if r.power => Some(if b { r.on_battery } else { r.on_ac }),
            _ => None,
        };
        let temporary = if self.hot {
            Some(r.hot_preset)
        } else {
            app.map(|a| a.preset)
        };
        let want = temporary.or(power);
        if want == self.last {
            return None;
        }
        let target = if temporary.is_some() {
            self.back = self.back.or(Some((active, power)));
            Some(temporary)
        } else {
            // питание за это время переключили — решает оно, иначе возвращаем прежний профиль
            match self.back.take() {
                Some((was, p)) if p == power => Some(was),
                _ => power.map(Some),
            }
        };
        self.last = want;
        target.filter(|t| *t != active)
    }

    /// Какой профиль записать в настройки: временный после перезапуска остался бы навсегда.
    pub fn lasting(&self, active: Option<usize>) -> Option<usize> {
        self.back.map_or(active, |(was, _)| was)
    }

    /// Профиль выбрали руками: после временного правила остаётся он.
    pub fn chosen_by_hand(&mut self, preset: usize) {
        if let Some(back) = &mut self.back {
            back.0 = Some(preset);
        }
    }

    /// Горячо дольше заданного — правило действует, пока не остынет на 10° хотя бы на минуту.
    fn track_heat(&mut self, r: &Rules, now: &Now) {
        const COOL: Duration = Duration::from_secs(60);
        if !r.hot {
            (self.hot, self.hot_since, self.cool_since) = (false, None, None);
            return;
        }
        let Some(t) = now.temp else { return };
        let limit = f32::from(r.hot_temp);
        if t >= limit {
            self.cool_since = None;
            let since = *self.hot_since.get_or_insert(now.at);
            self.hot |= now.at - since >= Duration::from_secs(r.hot_secs.into());
        } else {
            self.hot_since = None;
            if t > limit - 10.0 {
                self.cool_since = None;
            } else if self.hot && now.at - *self.cool_since.get_or_insert(now.at) >= COOL {
                (self.hot, self.cool_since) = (false, None);
            }
        }
    }

    /// Пора ли предупредить о перегреве: не чаще раза в 10 минут.
    pub fn should_warn(&mut self, r: &Rules, now: &Now) -> bool {
        let hot = r.warn && now.temp.is_some_and(|t| t >= f32::from(r.warn_temp));
        if !hot
            || self
                .warned
                .is_some_and(|w| now.at - w < Duration::from_secs(600))
        {
            return false;
        }
        self.warned = Some(now.at);
        true
    }
}

/// Работаем ли от батареи; None — у компьютера её нет.
pub fn on_battery() -> Option<bool> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: выходная структура
    let s = unsafe {
        let mut s: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&mut s) == 0 {
            return None;
        }
        s
    };
    // 128 — батареи нет, 255 — неизвестно
    (s.BatteryFlag < 128 && s.ACLineStatus <= 1).then_some(s.ACLineStatus == 0)
}

/// Имена всех запущенных программ строчными.
pub fn running() -> Vec<String> {
    crate::setup::processes()
        .into_iter()
        .map(|p| p.name.to_lowercase())
        .collect()
}

/// Программы с окнами, для списка «Добавить правило»: (файл, название).
pub fn windowed_apps() -> Vec<(String, String)> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
        GW_OWNER,
    };
    unsafe extern "system" fn add(h: HWND, list: LPARAM) -> BOOL {
        // SAFETY: list — вектор вызывающего, живёт до конца EnumWindows
        unsafe {
            if IsWindowVisible(h) != 0
                && GetWindow(h, GW_OWNER).is_null()
                && GetWindowTextLengthW(h) > 0
            {
                let mut pid = 0;
                GetWindowThreadProcessId(h, &mut pid);
                (*(list as *mut Vec<u32>)).push(pid);
            }
        }
        1
    }
    let mut pids: Vec<u32> = Vec::new();
    // SAFETY: колбэк вызывается синхронно
    unsafe { EnumWindows(Some(add), &mut pids as *mut Vec<u32> as LPARAM) };
    // окна самой Windows и наше собственное
    const SKIP: [&str; 6] = [
        "explorer.exe",
        "applicationframehost.exe",
        "textinputhost.exe",
        "rustythrottle.exe",
        "systemsettings.exe",
        "searchapp.exe",
    ];
    let mut apps: Vec<(String, String)> = crate::setup::processes()
        .into_iter()
        .filter(|p| pids.contains(&p.pid))
        .map(|p| (p.name.to_lowercase(), title(&p.name)))
        .filter(|(exe, _)| !SKIP.contains(&exe.as_str()))
        .collect();
    apps.sort_by_key(|(_, t)| t.to_lowercase());
    apps.dedup_by(|a, b| a.0 == b.0);
    apps
}

/// «blender.exe» → «Blender».
pub fn title(exe: &str) -> String {
    let stem = std::path::Path::new(exe)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let mut c = stem.chars();
    c.next()
        .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppRule;

    struct World {
        t0: Instant,
        secs: u64,
        temp: f32,
        battery: Option<bool>,
        running: Vec<String>,
        auto: Auto,
        rules: Rules,
        active: Option<usize>,
    }
    impl World {
        fn new(rules: Rules) -> Self {
            Self {
                t0: Instant::now(),
                secs: 0,
                temp: 50.0,
                battery: Some(false),
                running: vec![],
                auto: Auto::default(),
                rules,
                active: Some(1),
            }
        }
        fn step(&mut self) -> Option<usize> {
            let now = Now {
                at: self.t0 + Duration::from_secs(self.secs),
                temp: Some(self.temp),
                on_battery: self.battery,
                running: &self.running,
            };
            let r = self.auto.step(&self.rules, self.active, &now);
            if let Some(to) = r {
                self.active = to;
            }
            r.flatten()
        }
    }

    #[test]
    fn battery_switches_both_ways() {
        let mut w = World::new(Rules {
            power: true,
            on_battery: 0,
            on_ac: 1,
            ..Default::default()
        });
        assert_eq!(w.step(), None, "от сети уже «Баланс»");
        w.battery = Some(true);
        assert_eq!(w.step(), Some(0));
        // руками включили «Турбо» — правило не спорит до следующей перемены
        w.active = Some(2);
        w.auto.chosen_by_hand(2);
        assert_eq!(w.step(), None);
        w.battery = Some(false);
        assert_eq!(w.step(), Some(1));
    }

    #[test]
    fn no_battery_no_rule() {
        let mut w = World::new(Rules {
            power: true,
            on_ac: 2,
            ..Default::default()
        });
        w.battery = None;
        assert_eq!(w.step(), None);
    }

    #[test]
    fn app_rule_returns_previous_profile() {
        let app = AppRule {
            exe: "blender.exe".into(),
            title: "Blender".into(),
            preset: 2,
            on: true,
        };
        let mut w = World::new(Rules {
            apps: vec![app],
            ..Default::default()
        });
        w.active = Some(0);
        w.step();
        w.running = vec!["blender.exe".into()];
        assert_eq!(w.step(), Some(2));
        assert_eq!(w.step(), None);
        assert_eq!(w.auto.lasting(w.active), Some(0), "в настройки — прежний");
        w.running.clear();
        assert_eq!(w.step(), Some(0));
        assert_eq!(w.auto.lasting(w.active), Some(0));
        // выбрали руками во время правила — после него ничего не возвращаем
        w.running = vec!["blender.exe".into()];
        w.step();
        w.active = Some(1);
        w.auto.chosen_by_hand(1);
        w.running.clear();
        assert_eq!(w.step(), None);
        // до правила профиля не было — и после него не остаётся
        w.active = None;
        w.running = vec!["blender.exe".into()];
        w.step();
        assert_eq!(w.active, Some(2));
        w.running.clear();
        w.step();
        assert_eq!(w.active, None);
    }

    #[test]
    fn app_rule_respects_power_change() {
        let app = AppRule {
            exe: "game.exe".into(),
            title: "Game".into(),
            preset: 2,
            on: true,
        };
        let mut w = World::new(Rules {
            power: true,
            on_battery: 0,
            on_ac: 1,
            apps: vec![app],
            ..Default::default()
        });
        w.step();
        w.running = vec!["game.exe".into()];
        assert_eq!(w.step(), Some(2));
        w.battery = Some(true);
        assert_eq!(w.step(), None, "игра важнее питания");
        w.running.clear();
        assert_eq!(w.step(), Some(0));
    }

    #[test]
    fn heat_needs_time_and_cools_down() {
        let mut w = World::new(Rules {
            hot: true,
            hot_temp: 90,
            hot_secs: 30,
            hot_preset: 0,
            ..Default::default()
        });
        w.temp = 93.0;
        assert_eq!(w.step(), None);
        w.secs = 20;
        assert_eq!(w.step(), None);
        w.secs = 31;
        assert_eq!(w.step(), Some(0));
        w.temp = 85.0;
        w.secs = 200;
        assert_eq!(w.step(), None, "ещё не остыл");
        w.temp = 70.0;
        w.step();
        w.secs = 270;
        assert_eq!(w.step(), Some(1), "остыл минуту — вернулся прежний");
    }

    #[test]
    fn short_spike_is_ignored() {
        let mut w = World::new(Rules {
            hot: true,
            hot_secs: 30,
            ..Default::default()
        });
        for s in 0..20 {
            w.secs = s * 20;
            w.temp = if s % 2 == 0 { 99.0 } else { 60.0 };
            assert_eq!(w.step(), None);
        }
    }

    #[test]
    fn warns_once_in_ten_minutes() {
        let r = Rules {
            warn: true,
            warn_temp: 95,
            ..Default::default()
        };
        let (t0, mut auto) = (Instant::now(), Auto::default());
        let mut warn = |secs: u64, t: f32| {
            let now = Now {
                at: t0 + Duration::from_secs(secs),
                temp: Some(t),
                on_battery: None,
                running: &[],
            };
            auto.should_warn(&r, &now)
        };
        assert!(!warn(0, 90.0));
        assert!(warn(1, 96.0));
        assert!(!warn(300, 97.0));
        assert!(warn(700, 97.0));
    }

    #[test]
    fn titles() {
        assert_eq!(title("blender.exe"), "Blender");
        assert_eq!(title("Игра.EXE"), "Игра");
        assert_eq!(title(""), "");
    }
}
