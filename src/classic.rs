//! Простой интерфейс: окно, редактор профиля и меню у значка из версии 0.2.15 (`ui/classic.slint`).
//! Здесь только перевод: состояние программы в свойства окна и щелчки обратно в состояние.

use std::cell::RefCell;

use slint::{ModelRc, SharedString, VecModel};

use crate::app::{self, act, App, State, Update};
use crate::config::{Config, Preset};
use crate::hw::{Info, Reason};
use crate::ui::{ClassicPopup, ClassicWindow, CoreInfo};
use crate::{presets, updater, win};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Всё, что человек может поменять в главном окне.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Values {
    active: i32,
    no_boost: bool,
    by_ratio: bool,
    /// Потолок частоты и множители, сотни МГц.
    cap: i32,
    ratios: [i32; 8],
    pl1: i32,
    pl2: i32,
    keep: bool,
    tray: bool,
}

/// Что показано в окне: из чего рисовали и что получилось.
struct Shown {
    cfg: Config,
    info: Info,
    online: bool,
    autostart: bool,
    admin: bool,
    values: Values,
}

thread_local! {
    static SHOWN: RefCell<Option<Shown>> = const { RefCell::new(None) };
}

fn read(w: &ClassicWindow) -> Values {
    Values {
        active: w.get_active_preset(),
        no_boost: w.get_disable_turbo(),
        by_ratio: w.get_manage_ratios(),
        cap: w.get_freq_cap().round() as i32,
        ratios: [
            w.get_ratio_1(),
            w.get_ratio_2(),
            w.get_ratio_3(),
            w.get_ratio_4(),
            w.get_ratio_5(),
            w.get_ratio_6(),
            w.get_ratio_7(),
            w.get_ratio_8(),
        ],
        pl1: w.get_pl1_watts().round() as i32,
        pl2: w.get_pl2_watts().round() as i32,
        keep: w.get_keep_alive(),
        tray: w.get_close_to_tray(),
    }
}

// --- Состояние → окно ---

/// Наименьшая и наибольшая мощность на ползунках, как в 0.2.15.
fn range(i: &Info) -> (f32, f32) {
    let tdp = i.tdp as f32;
    let (min, max): (f32, f32) = match (i.amd, is_nano(i)) {
        (true, nano) => (if nano { 5.0 } else { 10.0 }, (tdp * 1.25).max(65.0)),
        (_, true) => (5.0, 25.0),
        _ => (15.0, (tdp * 1.25).max(60.0)),
    };
    if i.pl_max > 0 {
        (min.max(i.pl_min as f32), max.min(i.pl_max as f32))
    } else {
        (min, max)
    }
}

/// Слабые процессоры до 18 Вт: у них свои пределы и шаг частоты.
fn is_nano(i: &Info) -> bool {
    (1..=18).contains(&i.tdp)
}

/// Профиль не выбран: заводские значения, от них начинают двигать ползунки.
fn stock(i: &Info) -> Preset {
    let tdp = if i.tdp == 0 { 65 } else { i.tdp };
    let mut p = Preset {
        name: "Вручную".into(),
        pl1: tdp,
        pl2: tdp * 5 / 4,
        ..Default::default()
    };
    presets::fit(&mut p, i);
    p
}

/// Три профиля: свойства у окна и у меню одинаковые, а типы разные.
macro_rules! show_cards {
    ($w:expr, $s:expr) => {
        let [a, b, c] = cards($s);
        $w.set_preset_name_0(a.0);
        $w.set_preset_sub_0(a.1);
        $w.set_preset_accent_c_0(a.2);
        $w.set_preset_name_1(b.0);
        $w.set_preset_sub_1(b.1);
        $w.set_preset_accent_c_1(b.2);
        $w.set_preset_name_2(c.0);
        $w.set_preset_sub_2(c.1);
        $w.set_preset_accent_c_2(c.2);
    };
}

pub fn fill(w: &ClassicWindow, s: &State) {
    let (x, i) = (&s.last, &s.info);
    w.set_temperature(x.temp.map_or(0, |t| t.round() as i32));
    w.set_current_power(x.watts.map_or(-1, |v| v.round() as i32));
    w.set_current_freq(frequency(x.mhz));
    w.set_driver_ok(s.online);
    let (text, level) = status(s);
    w.set_status(text.into());
    w.set_status_level(level);
    fill_update(w, s);

    if !i.amd {
        let watts = |v: Option<u32>| v.map_or("—".into(), |v| v.to_string());
        let locked = if i.watts {
            "не залочены"
        } else {
            "залочены BIOS"
        };
        w.set_limits_line(
            format!(
                "Сейчас: PL1 {} Вт · PL2 {} Вт · TDP {} Вт · лимиты {locked}",
                watts(x.limit.pl1),
                watts(x.limit.pl2),
                i.tdp
            )
            .into(),
        );
        if w.get_advanced() && !x.cores.is_empty() {
            let rows = |from: usize, to: usize| {
                ModelRc::new(VecModel::from_iter((from..to).map(|n| CoreInfo {
                    id: n as i32,
                    temp: x.cores[n].temp.unwrap_or(0) as i32,
                    mhz: x.cores[n].mhz as i32,
                })))
            };
            let n = x.cores.len().min(16);
            w.set_cores_l(rows(0, n.div_ceil(2)));
            w.set_cores_r(rows(n.div_ceil(2), n));
        }
    }

    // настройки ставим, только когда они изменились: иначе измерение выдернуло бы ползунок из-под мыши
    let same = SHOWN.with_borrow(|k| {
        k.as_ref().is_some_and(|k| {
            k.cfg == s.cfg
                && k.info == s.info
                && (k.online, k.autostart, k.admin) == (s.online, s.autostart, s.admin)
        })
    });
    if !same {
        let values = fill_settings(w, s);
        SHOWN.set(Some(Shown {
            cfg: s.cfg.clone(),
            info: s.info.clone(),
            online: s.online,
            autostart: s.autostart,
            admin: s.admin,
            values,
        }));
    }
}

fn fill_settings(w: &ClassicWindow, s: &State) -> Values {
    let i = &s.info;
    let (min, max) = range(i);
    let base = (i.base_mhz / 100).max(1) as i32;
    let top = app::freq_max(i) as i32;
    w.set_app_version(VERSION.into());
    w.set_cpu_name(i.cpu.as_str().into());
    w.set_stock_tdp(i.tdp as i32);
    w.set_is_amd(i.amd);
    w.set_nano_class(is_nano(i));
    w.set_min_watts(min);
    w.set_max_watts(max);
    w.set_limits_supported(i.watts && s.online);
    w.set_turbo_supported(i.base_mhz > 0);
    w.set_freq_cap_supported(i.base_mhz > 0);
    w.set_fivr_unlocked(i.voltage && s.admin);
    w.set_fivr_note(if i.voltage { "Только админ" } else { "FIVR недоступен" }.into());
    w.set_tcc_locked(!i.amd && !i.temp);
    w.set_tj_max_c(i.temp_max.into());
    w.set_base_ghz(i.base_mhz as f32 / 1000.0);
    w.set_base_freq_label(format!("база {:.1} ГГц", i.base_mhz as f32 / 1000.0).into());
    w.set_base_ratio(base);
    w.set_max_ratio(top);
    w.set_max_ghz(top as f32 / 10.0);
    w.set_slider_max_ghz(top as f32 / 10.0);

    let current = s.cfg.current().map(|p| presets::fitted(p, i));
    let p = current.unwrap_or_else(|| stock(i));
    let no_boost = p.freq_mhz == Some(i.base_mhz);
    let cap = p.freq_mhz.map_or(top, |f| ((f / 100) as i32).min(top));
    let ratios = match (p.ratios, p.freq_mhz) {
        (Some(r), _) => r.map(i32::from),
        (None, None) if i.ratios != [0; 8] => i.ratios.map(i32::from),
        _ => [cap; 8],
    };
    w.set_batch_applying(true);
    w.set_disable_turbo(no_boost);
    w.set_manage_ratios(!no_boost && p.freq_mhz.is_some());
    w.set_freq_cap(cap as f32);
    w.set_ratio_1(ratios[0]);
    w.set_ratio_2(ratios[1]);
    w.set_ratio_3(ratios[2]);
    w.set_ratio_4(ratios[3]);
    w.set_ratio_5(ratios[4]);
    w.set_ratio_6(ratios[5]);
    w.set_ratio_7(ratios[6]);
    w.set_ratio_8(ratios[7]);
    w.set_pl1_watts(p.pl1 as f32);
    w.set_pl2_watts(p.pl2 as f32);
    w.set_keep_alive(s.cfg.keep);
    w.set_close_to_tray(s.cfg.close_to_tray);
    w.set_autostart(s.autostart);
    w.set_extended(s.cfg.extended);
    w.set_active_preset(active(s));
    w.set_batch_applying(false);

    show_cards!(w, s);
    read(w)
}

pub fn fill_popup(w: &ClassicPopup, s: &State) {
    let x = &s.last;
    w.set_temperature(x.temp.map_or(0, |t| t.round() as i32));
    w.set_current_power(x.watts.unwrap_or(-1.0));
    w.set_current_freq(frequency(x.mhz));
    w.set_driver_ok(s.online);
    w.set_active_preset(active(s));
    show_cards!(w, s);
}

fn active(s: &State) -> i32 {
    s.cfg.active.map_or(-1, |a| a as i32)
}

/// Имя, подпись и цвет трёх профилей.
fn cards(s: &State) -> [(SharedString, SharedString, slint::Color); 3] {
    std::array::from_fn(|n| {
        let p = s.cfg.presets.get(n).cloned().unwrap_or_default();
        let (r, g, b) = match p.accent {
            1 => (0x34, 0xD3, 0x99),
            2 => (0xFB, 0xBF, 0x24),
            3 => (0xF8, 0x71, 0x71),
            _ => (0x38, 0xBD, 0xF8),
        };
        (
            p.name.as_str().into(),
            subtitle(&p, &s.info).into(),
            slint::Color::from_rgb_u8(r, g, b),
        )
    })
}

/// «35–45 Вт • Без турбо».
fn subtitle(p: &Preset, i: &Info) -> String {
    let p = presets::fitted(p, i);
    let tag = match p.freq_mhz {
        None => "Максимум".into(),
        Some(f) if f == i.base_mhz => "Без турбо".into(),
        Some(f) => format!("до {:.1} ГГц", f as f32 / 1000.0),
    };
    if p.pl2 > p.pl1 {
        format!("{}–{} Вт • {tag}", p.pl1, p.pl2)
    } else {
        format!("{} Вт • {tag}", p.pl1)
    }
}

/// Всегда два знака: переменное число цифр двигало бы соседей.
fn frequency(mhz: u32) -> SharedString {
    if mhz == 0 {
        return "—".into();
    }
    format!("{:.2} ГГц", mhz as f32 / 1000.0).into()
}

/// Строка внизу «Дополнительно» и её цвет: 0 обычная, 1 применено, 2 предупреждение, 3 не удалось.
fn status(s: &State) -> (String, i32) {
    if s.lost {
        return ("Служба RustyThrottle не отвечает".into(), 3);
    }
    if !s.online {
        return match s.offline.as_str() {
            "" => ("Подключение к процессору…".into(), 0),
            why => (format!("Драйвер: {why}"), 3),
        };
    }
    let choked = |why: &str| (format!("● Процессор зажат троттлингом: {why}."), 2);
    match (&s.notice, s.last.reason, s.active()) {
        (Some((text, true)), ..) => (text.clone(), 3),
        (_, Reason::Temp, _) => choked("перегрев"),
        (_, Reason::Board, _) => choked("внешний сигнал (PROCHOT)"),
        (Some((text, false)), ..) => (text.clone(), 0),
        (_, _, Some(p)) if s.cfg.active.is_some() => {
            (format!("Профиль «{}» применён", p.name), 1)
        }
        (_, _, Some(_)) => ("Настройки применены".into(), 1),
        (_, _, None) => ("Драйвер подключён".into(), 0),
    }
}

fn fill_update(w: &ClassicWindow, s: &State) {
    let new = s.release.as_ref().map_or("", |r| r.version.as_str());
    // полоска наверху (0 нет, 1 предложение, 2 загрузка, 3 ошибка), текст, слово для «О программе»
    let (state, text, word) = match &s.update {
        Update::Unknown => (0, String::new(), ""),
        Update::Checking => (0, "Проверяю обновления…".into(), "checking"),
        Update::Latest => (0, format!("У вас последняя версия ({VERSION})"), "latest"),
        Update::Available => (
            1,
            format!("Доступна версия {new} (у вас {VERSION})"),
            "available",
        ),
        Update::Installing { share, step: 0 } => {
            w.set_update_progress(*share);
            let text = format!("Скачиваю обновление… {:.0}%", share * 100.0);
            (2, text, "downloading")
        }
        Update::Installing { .. } => (
            2,
            "Проверка завершена. Перезапускаю…".into(),
            "downloading",
        ),
        // выпуск известен — сорвалась установка, нет — проверка
        Update::Failed(e) if s.release.is_some() => (3, format!("Не обновилось: {e}"), "error"),
        Update::Failed(e) => (0, format!("Не удалось проверить обновления: {e}"), "error"),
    };
    w.set_update_state(state);
    w.set_update_text(text.as_str().into());
    w.set_update_status(word.into());
    w.set_update_message(text.into());
}

// --- Окно → состояние ---

pub fn connect(w: &ClassicWindow) {
    w.on_select_preset(|i| {
        app::with(|a| a.choose(i as usize));
    });
    w.on_apply_settings(|| act(apply));
    w.on_toggle_autostart(|_| act(|a| a.toggle("autostart")));
    w.on_toggle_extended(|| {
        // галочку уже переключил щелчок, а окно сейчас спрячется: вернётся — показать всё заново
        SHOWN.set(None);
        act(|a| a.toggle("extended"));
    });
    w.on_edit_preset(|i| act(|a| edit(a, i as usize)));
    w.on_editor_cancel(|| act(|a| a.classic.set_show_editor(false)));
    w.on_editor_reset(|i| act(|a| reset(a, i as usize)));
    w.on_editor_save(|i| act(|a| save(a, i as usize)));
    w.on_update_install(|| act(App::install_update));
    w.on_update_open_page(|| win::open(updater::PAGE));
    w.on_about_check_updates(|| {
        act(|a| {
            if a.classic.get_update_status() == "available" {
                a.install_update();
            } else {
                a.check_update(true);
            }
        })
    });
    w.on_about_open_github(|| win::open(updater::PAGE));
}

pub fn connect_popup(w: &ClassicPopup) {
    w.on_select_preset(|i| {
        app::with(|a| a.choose(i as usize));
    });
    w.on_open_main_window(|| act(App::show));
    w.on_quit_app(|| act(App::leave));
    w.on_dismiss(crate::popup::close);
}

/// Что-то сдвинули. Окно зовёт нас и после наших же изменений, поэтому сначала сверяем.
fn apply(a: &App) {
    if a.classic.get_batch_applying() {
        return;
    }
    let now = read(&a.classic);
    let Some(was) = SHOWN.with_borrow(|k| k.as_ref().map(|k| k.values)) else {
        return;
    };
    if now == was {
        return;
    }
    let limits = |v: Values| Values {
        keep: true,
        tray: true,
        ..v
    };
    // программа могла поправить сдвинутое (пик не бывает ниже долгой мощности): показать всё заново
    SHOWN.set(None);
    a.update(|s| {
        (s.cfg.keep, s.cfg.close_to_tray) = (now.keep, now.tray);
        if limits(now) != limits(was) {
            s.cfg.manual = Some(manual(&now, s.cfg.current(), &s.info));
            s.cfg.active = None;
        }
    });
}

/// Значения окна как отдельный профиль: сами профили ползунки не меняют.
fn manual(v: &Values, from: Option<&Preset>, i: &Info) -> Preset {
    let mut p = from.cloned().unwrap_or_else(|| stock(i));
    p.name = "Вручную".into();
    (p.pl1, p.pl2) = (v.pl1.max(1) as u32, v.pl2.max(1) as u32);
    let own = v.by_ratio && !i.amd && v.ratios.iter().any(|r| *r != v.cap);
    p.ratios = own.then(|| v.ratios.map(|r| r.clamp(0, 255) as u8));
    p.freq_mhz = if v.no_boost {
        Some(i.base_mhz)
    } else {
        v.by_ratio.then_some(v.cap.max(1) as u32 * 100)
    };
    presets::fit(&mut p, i);
    p
}

fn edit(a: &App, n: usize) {
    let s = a.state.borrow();
    let Some(p) = s.cfg.presets.get(n) else {
        return;
    };
    a.classic.set_editor_index(n as i32);
    show_preset(&a.classic, p, &s.info);
    a.classic.set_show_editor(true);
}

fn show_preset(w: &ClassicWindow, p: &Preset, i: &Info) {
    let p = presets::fitted(p, i);
    w.set_editor_name(p.name.as_str().into());
    w.set_editor_accent(p.accent.into());
    w.set_editor_turbo(match p.freq_mhz {
        Some(f) if f == i.base_mhz => 0,
        Some(_) => 1,
        None => 2,
    });
    let mhz = p.freq_mhz.unwrap_or(app::freq_max(i) * 100);
    w.set_editor_max_freq(mhz as f32 / 1000.0);
    w.set_editor_link(p.link_pl2);
    w.set_editor_pl1(p.pl1 as f32);
    w.set_editor_pl2(p.pl2 as f32);
    w.set_editor_voltage(p.voltage_mv.unwrap_or(0).into());
    w.set_editor_max_temp(p.max_temp_c.into());
}

fn reset(a: &App, n: usize) {
    let info = a.state.borrow().info.clone();
    let Some(fresh) = presets::defaults(&info).into_iter().nth(n) else {
        return;
    };
    show_preset(&a.classic, &fresh, &info);
    a.update(|s| {
        if let Some(p) = s.cfg.presets.get_mut(n) {
            *p = fresh;
        }
    });
}

fn save(a: &App, n: usize) {
    let w = &a.classic;
    a.update(|s| {
        let i = s.info.clone();
        let Some(p) = s.cfg.presets.get_mut(n) else {
            return;
        };
        let name = w.get_editor_name().trim().to_string();
        if !name.is_empty() {
            p.name = name;
        }
        p.accent = w.get_editor_accent().clamp(0, 3) as u8;
        let tenths = |mhz: f32| (mhz / 100.0).round() as u32;
        let freq = tenths(w.get_editor_max_freq() * 1000.0);
        p.freq_mhz = match w.get_editor_turbo() {
            0 => Some(i.base_mhz),
            // точное значение вроде 4060 МГц не округляем, если ползунок не трогали
            1 if p.freq_mhz.is_some_and(|f| tenths(f as f32) == freq) => p.freq_mhz,
            1 => Some(freq * 100),
            _ => None,
        };
        p.pl1 = w.get_editor_pl1().round() as u32;
        p.pl2 = w.get_editor_pl2().round() as u32;
        p.link_pl2 = w.get_editor_link();
        if i.voltage {
            p.voltage_mv = Some(w.get_editor_voltage().round() as i16);
        }
        p.max_temp_c = w.get_editor_max_temp().round() as u8;
        presets::fit(p, &i);
        s.cfg.active = Some(n);
    });
    w.set_show_editor(false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::tests::{core, ryzen};

    fn window() -> ClassicWindow {
        crate::test_ui::init();
        ClassicWindow::new().unwrap()
    }

    fn state(info: Info) -> State {
        let mut cfg = Config::default();
        cfg.fit(&info);
        let mut s = State::new(cfg);
        (s.info, s.online) = (info, true);
        s
    }

    #[test]
    fn captions_are_the_original_ones() {
        let s = state(ryzen());
        let subs: Vec<String> = s
            .cfg
            .presets
            .iter()
            .map(|p| subtitle(p, &s.info))
            .collect();
        assert_eq!(
            subs,
            [
                "20–25 Вт • Без турбо",
                "35–45 Вт • Максимум",
                "54–65 Вт • Максимум"
            ]
        );
        assert_eq!(frequency(1900), "1.90 ГГц");
        assert_eq!(range(&ryzen()), (10.0, 65.0));
        assert_eq!(range(&core(6, 800, 3400)), (5.0, 25.0));
        assert_eq!(range(&core(65, 3000, 5000)), (15.0, 81.25));
    }

    #[test]
    fn what_is_shown_is_what_is_read_back() {
        let w = window();
        for info in [ryzen(), core(65, 3000, 5000), core(6, 800, 3400)] {
            let mut s = state(info);
            for n in [None, Some(0), Some(1), Some(2)] {
                s.cfg.active = n;
                let v = fill_settings(&w, &s);
                assert_eq!(v.active, n.map_or(-1, |n| n as i32));
                let Some(p) = s.cfg.current() else { continue };
                // тот же профиль, прочитанный из окна, держит те же лимиты
                let q = manual(&v, Some(p), &s.info);
                let mut p = presets::fitted(p, &s.info);
                p.name = q.name.clone();
                assert_eq!(p, q);
            }
        }
    }

    #[test]
    fn overheating_is_not_hidden_by_old_news() {
        let mut s = state(ryzen());
        s.notice = Some(("Программа переехала".into(), false));
        assert_eq!(status(&s).0, "Программа переехала");
        s.last.reason = Reason::Temp;
        assert!(status(&s).0.contains("перегрев"));
        s.notice = Some(("Лимит не записался".into(), true));
        assert_eq!(status(&s), ("Лимит не записался".into(), 3));
    }

    #[test]
    fn sliders_and_ratios_make_manual_values() {
        let w = window();
        let i = core(65, 3000, 5000);
        let mut s = state(i.clone());
        s.cfg.active = Some(2);
        let mut v = fill_settings(&w, &s);
        assert!(!v.no_boost && !v.by_ratio);
        v.no_boost = true;
        let p = manual(&v, s.cfg.current(), &i);
        assert_eq!((p.freq_mhz, p.ratios), (Some(3000), None));
        (v.no_boost, v.by_ratio, v.cap, v.ratios) = (false, true, 45, [45; 8]);
        let p = manual(&v, None, &i);
        assert_eq!((p.freq_mhz, p.ratios), (Some(4500), None));
        v.ratios = [48, 48, 46, 44, 40, 40, 40, 40];
        let p = manual(&v, None, &i);
        assert_eq!(p.freq_mhz, Some(4800));
        assert_eq!(p.ratios.unwrap()[7], 40);
        // ручные значения остаются на экране и после измерения
        (s.cfg.active, s.cfg.manual) = (None, Some(p));
        let v = fill_settings(&w, &s);
        assert_eq!((v.active, v.cap, v.ratios[3]), (-1, 48, 44));
        assert_eq!(status(&s), ("Настройки применены".into(), 1));
    }

    /// Картинки простого интерфейса: `cargo test screens -- --ignored` → target/screens/classic-*.ppm.
    #[test]
    #[ignore]
    fn classic_screens() {
        let w = window();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/screens");
        std::fs::create_dir_all(dir).unwrap();
        let shot = |name: &str, w, h| {
            crate::test_ui::save(&format!("{dir}/classic-{name}.ppm"), w, h);
        };
        let mut s = app::tests::sample_state();
        fill(&w, &s);
        shot("main", 600, 700);
        w.set_advanced(true);
        shot("more", 600, 700);
        w.set_advanced(false);
        w.set_editor_index(1);
        show_preset(&w, &s.cfg.presets[1], &s.info);
        w.set_show_editor(true);
        shot("editor", 600, 700);
        w.set_show_editor(false);
        s.update = Update::Latest;
        fill(&w, &s);
        w.set_show_about(true);
        shot("about", 600, 700);
        let p = ClassicPopup::new().unwrap();
        fill_popup(&p, &s);
        shot("popup", 260, 292);
        // Intel, чтобы были видны множители и ядра
        s.info = core(65, 3000, 5000);
        s.info.cpu = "Intel Core i7-9700K".into();
        s.info.ratios = [49, 48, 47, 47, 46, 46, 46, 46];
        s.cfg.presets = presets::defaults(&s.info);
        for (n, c) in s.last.cores.iter_mut().enumerate() {
            c.temp = Some(58 + 4 * n as u32);
        }
        let w = window();
        w.set_advanced(true);
        SHOWN.set(None);
        fill(&w, &s);
        shot("intel", 600, 1250);
        (s.info.voltage, s.admin) = (true, false);
        fill(&w, &s);
        shot("intel-user", 600, 1250);
    }
}
