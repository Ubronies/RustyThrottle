//! Язык окна. Все тексты в коде русские, переводим перед самым показом. Словарь один на программу
//! и на .slint: `lang/en/LC_MESSAGES/rusty-throttle.po`. В русском режиме тексты не трогаются вовсе.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

const PO: &str = include_str!("../lang/en/LC_MESSAGES/rusty-throttle.po");

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// Включить язык: «ru» или «en».
pub fn set(code: &str) {
    ENGLISH.store(code == "en", Ordering::Relaxed);
}

/// Перевести и окна. Звать после создания первого окна.
pub fn select_ui() {
    let _ = slint::select_bundled_translation(if english() { "en" } else { "" });
}

/// Язык для первого запуска. Русский понятнее английского и тем, у кого Windows украинская,
/// белорусская или казахская.
pub fn of_windows() -> &'static str {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    // SAFETY: без аргументов
    let primary = unsafe { GetUserDefaultUILanguage() } & 0x3FF;
    match primary {
        0x19 | 0x22 | 0x23 | 0x3F => "ru",
        _ => "en",
    }
}

struct Book {
    exact: HashMap<String, String>,
    /// Фразы со вставками «{}», самые определённые впереди: куски текста и перевод.
    patterns: Vec<(Vec<String>, String)>,
}

fn book() -> &'static Book {
    static BOOK: OnceLock<Book> = OnceLock::new();
    BOOK.get_or_init(|| {
        let (mut exact, mut patterns) = (HashMap::new(), Vec::new());
        for (ru, en) in entries() {
            if ru.contains("{}") {
                patterns.push((ru.split("{}").map(String::from).collect::<Vec<_>>(), en));
            } else {
                exact.insert(ru, en);
            }
        }
        patterns.sort_by_key(|(p, _)| std::cmp::Reverse(p.iter().map(String::len).sum::<usize>()));
        Book { exact, patterns }
    })
}

/// Пары «русский, английский». Файл ведём сами: каждая запись — две строки без переносов.
fn entries() -> impl Iterator<Item = (String, String)> {
    let text = |l: &str, key: &str| {
        let s = l.strip_prefix(key)?.trim().strip_prefix('"')?;
        Some(unescape(s.strip_suffix('"')?))
    };
    let mut ru = None;
    PO.lines().filter_map(move |l| {
        if let Some(t) = text(l, "msgid ") {
            ru = Some(t);
            return None;
        }
        let en = text(l, "msgstr ")?;
        ru.take().filter(|r| !r.is_empty()).map(|r| (r, en))
    })
}

fn unescape(s: &str) -> String {
    s.replace("\\n", "\n").replace("\\\"", "\"")
}

/// Текст на языке окна. Незнакомый (имя профиля, название программы) остаётся как есть.
pub fn t(text: &str) -> String {
    if english() {
        translate(text)
    } else {
        text.into()
    }
}

fn translate(text: &str) -> String {
    let b = book();
    if let Some(en) = b.exact.get(text) {
        return en.clone();
    }
    let number = !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit() || c == b',');
    if number {
        return text.replace(',', ".");
    }
    if !text.chars().any(|c| matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё')) {
        return text.into();
    }
    for (parts, en) in &b.patterns {
        if let Some(inserts) = capture(text, parts) {
            return fill(en, inserts.into_iter().map(translate));
        }
    }
    // ошибка внутри ошибки: «Кратковременный пик: процессор не ответил»
    if let Some((what, why)) = text.split_once(": ") {
        return format!("{}: {}", translate(what), translate(why));
    }
    text.into()
}

/// Что стоит в тексте на местах «{}».
fn capture<'a>(text: &'a str, parts: &[String]) -> Option<Vec<&'a str>> {
    let (first, rest) = parts.split_first()?;
    let (last, middle) = rest.split_last()?;
    let mut left = text.strip_prefix(first.as_str())?.strip_suffix(last.as_str())?;
    let mut out = Vec::new();
    for m in middle {
        let (insert, tail) = left.split_once(m.as_str())?;
        out.push(insert);
        left = tail;
    }
    out.push(left);
    Some(out)
}

fn fill(template: &str, inserts: impl Iterator<Item = String>) -> String {
    let mut pieces = template.split("{}");
    let mut s = pieces.next().unwrap_or_default().to_string();
    for (piece, insert) in pieces.zip(inserts) {
        s += &insert;
        s += piece;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn phrases_with_numbers_and_nested_errors() {
        assert_eq!(translate("Тихий"), "Quiet");
        assert_eq!(translate("Ограничен: 3,8 ГГц"), "Limited: 3.8 GHz");
        assert_eq!(translate("Ограничен: пик 45 Вт"), "Limited: 45 W peak");
        assert_eq!(translate("Мои игры"), "Мои игры", "своё имя не трогаем");
        assert_eq!(translate("Blender"), "Blender");
        let nested = translate("Кратковременный пик: процессор не ответил");
        assert_eq!(nested, "Short peak: the CPU did not respond");
    }

    /// Русские строки из исходника: сколько бы ни было вставок и как бы они ни назывались, здесь «{}».
    fn literals(code: &str, slint: bool) -> Vec<String> {
        let mut out = Vec::new();
        let code = code.split("#[cfg(test)]").next().unwrap();
        let mut rest = code;
        while let Some(at) = rest.find(['"', '/', '\'']) {
            if rest[at..].starts_with("//") {
                rest = rest[at..].split_once('\n').map_or("", |x| x.1);
                continue;
            }
            if !rest[at..].starts_with('"') {
                // символ '"' в кавычках строку не открывает
                let skip = if rest[at..].starts_with("'\"'") { 3 } else { 1 };
                rest = &rest[at + skip..];
                continue;
            }
            let before = rest[..at].rsplit('\n').next().unwrap();
            let logged = ["log(", "expect(", "assert!("].iter().any(|w| before.contains(w))
                || rest[..at].trim_end().ends_with("log(&format!(");
            let marked = !slint || before.ends_with("@tr(");
            let body = &rest[at + 1..];
            let mut end = 0;
            if before.ends_with("r#") {
                end = body.find("\"#").unwrap();
            } else {
                let escapes = !before.ends_with('r');
                while body.as_bytes()[end] != b'"' {
                    end += if escapes && body.as_bytes()[end] == b'\\' { 2 } else { 1 };
                }
            }
            let raw = &body[..end];
            rest = &body[end + 1..];
            if logged || !raw.chars().any(|c| matches!(c, 'А'..='я')) {
                continue;
            }
            // название языка не переводят
            if raw == "Русский" {
                continue;
            }
            assert!(marked, "в .slint без @tr: {raw}");
            // «\» в конце строки склеивает её со следующей
            let mut s = String::new();
            for (i, line) in raw.split("\\\n").enumerate() {
                s += if i == 0 { line } else { line.trim_start() };
            }
            let mut plain = String::new();
            let mut inside = false;
            for c in unescape(&s).chars() {
                match c {
                    '{' => {
                        inside = true;
                        plain += "{}";
                    }
                    '}' => inside = false,
                    c if !inside => plain.push(c),
                    _ => {}
                }
            }
            out.push(plain);
        }
        out
    }

    /// Строки, которые видит не пользователь, а разработчик: журнал измерений переводится отдельно,
    /// подробности отчёта и имена старых ярлыков не переводятся.
    const NOT_SHOWN: &[&str] = &[
        "Сток",
        "Удалить RustyThrottle.lnk",
        "семейство: {} (номер {})",
        "таблица PM: версия {}, понятна: {}",
        "пределы и сейчас: {}",
        "управление: {}",
        "счётчик энергии: {}",
        "заводские значения: {}",
        "загрузка и частота: {}",
        "ошибка 50",
        "установка {} из {}",
        "ярлык или запись в «Приложениях» не создались: {}",
        "старая служба: остановлена {}, удалена {}",
        "непонятный файл",
        "0xCE платформа",
        "0x610 лимиты мощности",
        "0x614 заводская мощность",
        "0x1A2 потолок температуры",
        "0x1AD множители",
        "0x64F причины",
        "отчёт обрезан",
        "правило включило: {}",
        "заводские лимиты",
    ];

    #[test]
    fn every_text_is_translated_and_nothing_is_extra() {
        let root = env!("CARGO_MANIFEST_DIR");
        let mut used = BTreeSet::new();
        for (dir, slint) in [("src", false), ("ui", true)] {
            for f in std::fs::read_dir(format!("{root}/{dir}")).unwrap() {
                let path = f.unwrap().path();
                // простой интерфейс только русский
                if ["test_ui.rs", "lang.rs", "msr.rs", "classic.rs", "classic.slint"].iter().any(|n| path.ends_with(n)) {
                    continue;
                }
                let code = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                used.extend(literals(&code, slint));
            }
        }
        for s in NOT_SHOWN {
            used.remove(*s);
        }
        let known: BTreeSet<String> = entries().map(|e| e.0).collect();
        let missing: Vec<_> = used.difference(&known).collect();
        assert!(missing.is_empty(), "нет перевода: {missing:#?}");
        let extra: Vec<_> = known.difference(&used).collect();
        // msr.rs проверяем вручную: его ошибки перемешаны с названиями регистров
        let extra: Vec<_> = extra.iter().filter(|s| !include_str!("msr.rs").contains(s.split("{}").next().unwrap())).collect();
        assert!(extra.is_empty(), "лишнее в словаре: {extra:#?}");
        for (ru, en) in entries() {
            assert_eq!(ru.matches("{}").count(), en.matches("{}").count(), "{ru}");
            assert!(!en.is_empty() && !en.chars().any(|c| matches!(c, 'А'..='я')), "{ru} → {en}");
        }
    }
}
