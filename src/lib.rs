//! RustyThrottle: лимиты мощности, температуры и частоты для Intel и AMD Ryzen.
//!
//! Одна программа с правами администратора. Поток окна (`app`) показывает и решает, рабочий поток
//! (`engine`) — единственный, кто говорит с процессором, поток `shell` держит значок в трее.

mod amd;
mod app;
mod config;
mod cores;
mod driver;
mod engine;
mod explain;
mod history;
mod hold;
mod hw;
mod icon;
mod intel;
mod msr;
mod popup;
mod power;
mod presets;
mod rules;
mod setup;
mod shell;
mod start;
mod stress;
#[cfg(test)]
mod test_ui;
mod updater;
mod win;

#[allow(clippy::all)]
mod ui {
    slint::include_modules!();
}

pub use start::run;
