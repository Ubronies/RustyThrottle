//! Конфиг: %APPDATA%\RustyThrottle\config.json

use std::path::PathBuf;

use crate::control::Settings;

pub fn config_path() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("RustyThrottle").join("config.json")
}

/// Загрузить настройки. Второе значение — предупреждение для статуса: битый
/// config.json раньше молча подменялся дефолтом (пресеты пользователя исчезали
/// без следа) — теперь он сохраняется в config.json.bak-corrupt и сообщается.
pub fn load() -> (Settings, Option<String>) {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(s) => (s, None),
            Err(e) => {
                let bak = config_path().with_extension("json.bak-corrupt");
                let _ = std::fs::rename(config_path(), &bak);
                (
                    Settings::default(),
                    Some(format!(
                        "config.json повреждён ({e}) — сохранён как {}, настройки сброшены",
                        bak.display()
                    )),
                )
            }
        },
        Err(_) => (Settings::default(), None),
    }
}

/// Атомарная запись: tmp + rename (обрыв питания больше не режет файл пополам).
pub fn save(s: &Settings) {
    let p = config_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            // rename на Windows не перезаписывает существующий файл
            let _ = std::fs::remove_file(&p);
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}
