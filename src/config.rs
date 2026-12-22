//! Настройки: профили, правила и галочки, одни на компьютер. Лежат рядом с программой,
//! в Program Files. Пишет их только служба, окна присылают ей свои изменения.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hw::Info;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    /// 0 голубой, 1 зелёный, 2 янтарный, 3 коралловый.
    pub accent: u8,
    /// Долгая мощность и короткий пик, Вт.
    pub pl1: u32,
    pub pl2: u32,
    pub max_temp_c: u8,
    /// Самой подбирать долгую мощность, чтобы держать `max_temp_c`.
    pub hold_temp: bool,
    /// Потолок частоты, МГц; None — любая.
    pub freq_mhz: Option<u32>,
    /// 0 — скорость, 100 — экономия; None — как решит Windows.
    pub epp: Option<u8>,
    pub voltage_mv: Option<i16>,
    /// Curve Optimizer Ryzen, шагов вниз: −10.
    pub curve: Option<i16>,
    /// Простой интерфейс: пик всегда на 15 % выше долгой мощности.
    pub link_pl2: bool,
    /// Простой интерфейс, Intel: свой множитель для 1–8 занятых ядер.
    pub ratios: Option<[u8; 8]>,
}

/// Правило «пока запущена программа».
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct AppRule {
    /// Имя файла строчными, «blender.exe».
    pub exe: String,
    pub title: String,
    pub preset: usize,
    pub on: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Rules {
    pub power: bool,
    pub on_battery: usize,
    pub on_ac: usize,
    pub apps: Vec<AppRule>,
    pub hot: bool,
    pub hot_temp: u8,
    pub hot_secs: u16,
    pub hot_preset: usize,
    pub warn: bool,
    pub warn_temp: u8,
    pub hotkeys: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            power: false,
            on_battery: 0,
            on_ac: 1,
            apps: Vec::new(),
            hot: false,
            hot_temp: 90,
            hot_secs: 30,
            hot_preset: 0,
            warn: false,
            warn_temp: 95,
            hotkeys: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Три профиля; пусто — ещё не знаем процессор.
    pub presets: Vec<Preset>,
    /// None — профиль не выбран: держим `manual`, а без него процессор работает с заводскими лимитами.
    pub active: Option<usize>,
    /// Значения, выставленные ползунками простого окна: профили они не меняют.
    pub manual: Option<Preset>,
    /// Для какого процессора профили.
    pub cpu: String,
    /// Возвращать значения, если их сбросит Windows или BIOS.
    pub keep: bool,
    pub close_to_tray: bool,
    pub tray_digits: bool,
    pub rules: Rules,
    /// О какой новой версии уже сказали уведомлением.
    pub told_version: String,
    /// «ru» или «en».
    pub lang: String,
    /// Напоминать о пыли.
    pub dust: bool,
    /// Расширенный интерфейс вместо простого.
    pub extended: bool,
    /// Держать профиль ещё до входа в Windows.
    pub before_login: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            presets: Vec::new(),
            active: None,
            manual: None,
            cpu: String::new(),
            keep: true,
            close_to_tray: true,
            tray_digits: false,
            rules: Rules::default(),
            told_version: String::new(),
            // до 0.4.0 языка в настройках не было: кто привык к русскому, у того он и остаётся
            lang: "ru".into(),
            dust: false,
            extended: false,
            before_login: false,
        }
    }
}

pub fn path() -> PathBuf {
    crate::setup::data_dir().join("config.json")
}

#[derive(Debug)]
// живёт мгновение при запуске, раскладывать по куче незачем
#[allow(clippy::large_enum_variant)]
pub enum Loaded {
    /// Файла нет: первый запуск.
    Fresh,
    Ok(Config),
    /// Файл испорчен, отложен в сторону; профили создаются заново.
    Broken,
    /// Файл не прочитался. Работаем с профилями по умолчанию и НЕ сохраняем, чтобы не стереть настоящие.
    Unreadable(String),
}

pub fn load(path: &Path) -> Loaded {
    let bytes = match crate::win::retry(|| std::fs::read(path)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded::Fresh,
        Err(e) => return Loaded::Unreadable(e.to_string()),
    };
    match serde_json::from_str(&text(&bytes)) {
        Ok(c) => Loaded::Ok(c),
        Err(e) => {
            crate::win::log(&format!("настройки испорчены: {e}"));
            let _ = std::fs::rename(path, path.with_extension("broken.json"));
            Loaded::Broken
        }
    }
}

/// Язык для вопросов до окна. Обычному пользователю файл не прочитать, ему — как в Windows.
pub fn language() -> String {
    let Ok(bytes) = std::fs::read(path()) else {
        return crate::lang::of_windows().into();
    };
    serde_json::from_str::<Config>(&text(&bytes)).map_or("ru".into(), |c| c.language().into())
}

pub fn save(path: &Path, c: &Config) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(c).map_err(|e| e.to_string())?;
    crate::win::write_atomic(path, &bytes)
}

/// Файл могли пересохранить Блокнотом: UTF-8 с меткой или UTF-16.
fn text(b: &[u8]) -> String {
    match b {
        [0xFF, 0xFE, rest @ ..] => {
            let u: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u)
        }
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

impl Preset {
    pub fn lowers_voltage(&self) -> bool {
        self.voltage_mv.is_some() || self.curve.is_some()
    }

    pub fn tidy(&mut self) {
        shorten(&mut self.name, 64);
    }

    pub fn factory_voltage(&mut self) {
        (self.voltage_mv, self.curve) = (None, None);
    }
}

fn shorten(s: &mut String, chars: usize) {
    if let Some((at, _)) = s.char_indices().nth(chars) {
        s.truncate(at);
    }
}

impl Config {
    /// Подрезать лишнее: настройки мог прислать кто угодно, а на слишком длинных споткнулись бы
    /// окна всех пользователей, и не до перезагрузки, а насовсем.
    pub fn tidy(&mut self) {
        self.presets.truncate(3);
        let all = self.presets.iter_mut().chain(&mut self.manual);
        all.for_each(Preset::tidy);
        self.rules.apps.truncate(64);
        for a in &mut self.rules.apps {
            shorten(&mut a.exe, 255);
            shorten(&mut a.title, 100);
        }
        shorten(&mut self.cpu, 100);
        shorten(&mut self.told_version, 20);
        shorten(&mut self.lang, 8);
    }

    /// Простой интерфейс знает только русский, выбор языка есть в расширенном.
    pub fn language(&self) -> &str {
        if self.extended {
            &self.lang
        } else {
            "ru"
        }
    }

    /// Что держать: выбранный профиль или значения, выставленные вручную.
    pub fn current(&self) -> Option<&Preset> {
        match self.active {
            Some(i) => self.presets.get(i),
            None => self.manual.as_ref(),
        }
    }

    /// То же без возможностей, которых в простом окне не видно и не выключить.
    pub fn held(&self) -> Option<Preset> {
        let mut p = self.current()?.clone();
        if !self.extended {
            (p.hold_temp, p.curve) = (false, None);
        }
        Some(p)
    }

    /// Привести к процессору: создать недостающие профили, вернуть значения в пределы, исправить номера.
    /// true — что-то поменялось, пора сохранить.
    pub fn fit(&mut self, info: &Info) -> bool {
        let was = self.clone();
        if self.presets.len() != 3 || (!self.cpu.is_empty() && self.cpu != info.cpu) {
            if !self.presets.is_empty() {
                // диск переехал в другой ПК: чужие ватты этому процессору не подходят
                (self.active, self.manual) = (None, None);
            }
            self.presets = crate::presets::defaults(info);
        }
        // свой процессор: значения уже подходили, а если сегодня пределы ниже, подрежет limits()
        if self.cpu != info.cpu {
            self.cpu = info.cpu.clone();
            for p in self.presets.iter_mut().chain(&mut self.manual) {
                crate::presets::fit(p, info);
            }
        }
        let ok = |i: usize| if i < 3 { i } else { 0 };
        self.active = self.active.filter(|&i| i < 3);
        let r = &mut self.rules;
        (r.on_battery, r.on_ac, r.hot_preset) = (ok(r.on_battery), ok(r.on_ac), ok(r.hot_preset));
        (r.hot_temp, r.warn_temp) = (r.hot_temp.clamp(60, 105), r.warn_temp.clamp(60, 105));
        r.apps.iter_mut().for_each(|a| a.preset = ok(a.preset));
        *self != was
    }
}

// --- Настройки версий до 0.3.0 ---

#[derive(Deserialize)]
struct OldPreset {
    name: String,
    accent: u8,
    turbo_mode: u8,
    max_freq_ghz: f32,
    pl1: f32,
    pl2: f32,
    max_temp_c: Option<u8>,
}

#[derive(Deserialize)]
struct OldConfig {
    #[serde(default)]
    presets: Vec<OldPreset>,
    active_preset: Option<i64>,
    pl1: Option<f32>,
    #[serde(default = "yes")]
    keep_alive: bool,
    #[serde(default = "yes")]
    close_to_tray: bool,
}

fn yes() -> bool {
    true
}

/// Перенести профили из config.json версий 0.1–0.2. Напряжение не переносим: в тех версиях оно
/// проставлялось само и ни разу не применялось, включать его молча нельзя.
pub fn import_old(json: &[u8]) -> Option<Config> {
    let old: OldConfig = serde_json::from_str(&text(json)).ok()?;
    if old.presets.len() != 3 {
        return None;
    }
    let presets: Vec<Preset> = old
        .presets
        .iter()
        .map(|p| Preset {
            name: if p.name == "Сток" {
                "Турбо".into()
            } else {
                p.name.clone()
            },
            accent: p.accent,
            pl1: p.pl1.round().clamp(0.0, 1000.0) as u32,
            pl2: p.pl2.round().clamp(0.0, 1000.0) as u32,
            max_temp_c: p.max_temp_c.unwrap_or(0),
            freq_mhz: match p.turbo_mode {
                0 => Some(0), // «без турбо»: базовую частоту подставит fit
                1 if p.max_freq_ghz > 0.0 => Some((p.max_freq_ghz * 10.0).round() as u32 * 100),
                _ => None,
            },
            ..Default::default()
        })
        .collect();
    let active = match old.active_preset {
        Some(i @ 0..=2) => Some(i as usize),
        // лимиты стояли вручную, без профиля: берём ближайший по мощности
        _ => old.pl1.map(|w| {
            let far = |p: &Preset| (p.pl1 as f32 - w).abs();
            (0..3)
                .min_by(|&a, &b| far(&presets[a]).total_cmp(&far(&presets[b])))
                .unwrap()
        }),
    };
    Some(Config {
        presets,
        active,
        keep: old.keep_alive,
        close_to_tray: old.close_to_tray,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rt-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_and_missing_fields() {
        let p = dir("rt").join("config.json");
        assert!(matches!(load(&p), Loaded::Fresh));
        let mut c = Config {
            active: Some(2),
            tray_digits: true,
            ..Default::default()
        };
        c.rules.apps.push(AppRule {
            exe: "blender.exe".into(),
            title: "Blender".into(),
            preset: 2,
            on: true,
        });
        save(&p, &c).unwrap();
        assert!(matches!(load(&p), Loaded::Ok(got) if got == c));
        std::fs::write(&p, "{}").unwrap();
        assert!(matches!(load(&p), Loaded::Ok(got) if got == Config::default()));
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn broken_file_is_kept_aside_and_busy_file_is_not_replaced() {
        let d = dir("broken");
        let p = d.join("config.json");
        std::fs::write(&p, "{\"presets\": [").unwrap();
        assert!(matches!(load(&p), Loaded::Broken));
        assert!(d.join("config.broken.json").exists());
        // папка вместо файла — не «файла нет»: пустые настройки поверх писать нельзя
        std::fs::create_dir(&p).unwrap();
        assert!(matches!(load(&p), Loaded::Unreadable(_)));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn notepad_encodings() {
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("{\"keep\":false}".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(text(&utf16), "{\"keep\":false}");
        assert_eq!(text("\u{feff}{}".as_bytes()), "{}");
    }

    #[test]
    fn imports_0_2_15() {
        let json = r#"{"turbo_off":false,"turbo_ratios":[41,41,41,41,41,41,41,41],"pl1":29.78,"pl2":34.74,
            "presets":[
              {"name":"Тихий","accent":0,"turbo_mode":1,"max_freq_ghz":4.06,"pl1":29.78,"pl2":34.74,"link_pl2":false,"epp_mode":1,"voltage_offset_mv":null,"max_temp_c":75,"bd_prochot_off":null},
              {"name":"Баланс","accent":1,"turbo_mode":2,"max_freq_ghz":0.0,"pl1":35.0,"pl2":45.0,"link_pl2":false,"epp_mode":1,"voltage_offset_mv":-30,"max_temp_c":85},
              {"name":"Сток","accent":2,"turbo_mode":0,"max_freq_ghz":0.0,"pl1":54.0,"pl2":65.0,"link_pl2":false,"epp_mode":1}],
            "keep_alive":true,"close_to_tray":true,"active_preset":0,"vendor":"amd"}"#;
        let mut c = import_old(json.as_bytes()).unwrap();
        assert_eq!(c.active, Some(0));
        let p = &c.presets;
        assert_eq!(
            (p[0].pl1, p[0].pl2, p[0].max_temp_c, p[0].freq_mhz),
            (30, 35, 75, Some(4100))
        );
        assert_eq!(
            (p[1].freq_mhz, p[1].voltage_mv, p[1].epp),
            (None, None, None)
        );
        assert_eq!((p[2].name.as_str(), p[2].freq_mhz), ("Турбо", Some(0)));
        c.fit(&crate::presets::tests::ryzen());
        assert_eq!(
            c.presets[2].freq_mhz,
            Some(3800),
            "без турбо — это базовая частота"
        );
        assert_eq!(c.presets[0].pl1, 30);
    }

    #[test]
    fn imports_manual_limits_and_rejects_foreign() {
        let one = |w: f32| {
            format!(
                r#"{{"name":"x","accent":0,"turbo_mode":2,"max_freq_ghz":0,"pl1":{w},"pl2":{w}}}"#
            )
        };
        let json = format!(
            r#"{{"presets":[{},{},{}],"pl1":36,"active_preset":null}}"#,
            one(20.),
            one(35.),
            one(54.)
        );
        assert_eq!(import_old(json.as_bytes()).unwrap().active, Some(1));
        assert!(import_old(b"{}").is_none());
        assert!(import_old(b"junk").is_none());
    }

    #[test]
    fn numbers_are_repaired_once() {
        let info = crate::presets::tests::ryzen();
        let mut c = Config::default();
        assert!(c.fit(&info));
        assert!(!c.fit(&info), "второй раз менять нечего");
        c.active = Some(7);
        c.rules.on_ac = 9;
        c.fit(&info);
        assert_eq!((c.active, c.rules.on_ac), (None, 0));
        // в тихом режиме BIOS процессор назвал меньше — сохранённые профили целы
        let quiet = Info {
            pl_max: 20,
            ..info.clone()
        };
        assert!(!c.fit(&quiet));
        assert_eq!(c.presets[2].pl1, 54);
        // выбор, сделанный без драйвера, переживает появление профилей
        let mut c = Config {
            active: Some(0),
            ..Default::default()
        };
        c.fit(&info);
        assert_eq!(c.active, Some(0));
    }
}
