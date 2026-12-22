//! RustyThrottle: лимиты мощности, температуры и частоты для Intel и AMD Ryzen.
//!
//! Одна программа в двух ролях. Служба (`service`) работает от имени системы, одна на компьютер:
//! её рабочий поток (`engine`) — единственный, кто говорит с процессором. Окно (`app`) своё в каждом
//! сеансе и прав администратора не требует: оно показывает, решает и просит службу по каналу (`pipe`).

mod amd;
mod app;
mod classic;
mod config;
mod cores;
mod driver;
mod dust;
mod engine;
mod explain;
mod history;
mod hold;
mod hw;
mod icon;
mod intel;
mod lang;
mod link;
mod msr;
mod pipe;
mod popup;
mod power;
mod presets;
mod report;
mod rules;
mod service;
mod setup;
mod shell;
mod start;
mod stress;
#[cfg(test)]
mod test_ui;
mod tune;
mod updater;
mod win;

#[allow(clippy::all)]
mod ui {
    slint::include_modules!();
}

pub use start::run;
