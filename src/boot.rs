//! Профиль до входа в Windows. Планировщик запускает нас от имени системы сразу после загрузки:
//! без окна и значка держим выбранный профиль, пока кто-нибудь не войдёт и не запустится обычная копия.

use std::time::Duration;

use crate::config::{self, Loaded, Preset};
use crate::engine::{self, Cmd, Engine};
use crate::win::log;
use crate::setup;

pub fn run() {
    let Loaded::Ok(cfg) = config::load(&config::path()) else {
        return;
    };
    // диск переехал в другой ПК: чужой профиль не ставим
    let ours = cfg.cpu == engine::windows_only().cpu;
    let Some(p) = cfg.current().filter(|_| ours) else {
        return;
    };
    if someone_else() {
        return;
    }
    log(&format!("профиль до входа в Windows: {}", p.name));
    let engine = Engine::start(|_| {});
    engine.send(Cmd::Keep(cfg.keep));
    engine.send(Cmd::Apply(Some(before_login(p))));
    while !someone_else() {
        std::thread::sleep(Duration::from_secs(1));
    }
    // лимиты остаются: дальше их держит обычная копия
    engine.stop(false, Duration::from_secs(6));
    log("вход в Windows: дальше работает обычная копия");
}

fn someone_else() -> bool {
    !setup::other_copies().is_empty()
}

/// Напряжение до входа заводское: зависни компьютер от слишком низкого, он зависал бы при каждой загрузке.
fn before_login(p: &Preset) -> Preset {
    Preset {
        voltage_mv: None,
        curve: None,
        ..p.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_lowers_voltage_before_login() {
        let p = Preset {
            pl1: 30,
            voltage_mv: Some(-60),
            curve: Some(-10),
            ..Default::default()
        };
        let q = before_login(&p);
        assert_eq!((q.pl1, q.voltage_mv, q.curve), (30, None, None));
    }
}
