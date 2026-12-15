//! Трей-иконка: клик (любой кнопкой) открывает попап-окно у курсора
//! (сам попап — TrayPopupWindow в app.slint, живёт в main.rs).
//! Цвет иконки = состояние: Тихий зелёный, Баланс голубой, Сток жёлтый,
//! тревога красная (драйвер не поднялся или пакет ≥ 85 °C). tray-icon
//! требует на Windows свой цикл сообщений — иконка живёт в одном потоке.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use tray_icon::{Icon, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};

#[derive(Clone, Copy, PartialEq)]
pub enum TrayColor {
    Quiet,
    Balance,
    Stock,
    Alarm,
}

enum TrayMsg {
    Color(TrayColor),
    Quit, // снять иконку и завершить тред (чистый выход из программы)
}

/// Ручка трея из основного потока: цвет иконки и команды попапа.
#[derive(Clone)]
pub struct TrayHandle(Sender<TrayMsg>);

impl TrayHandle {
    pub fn set_color(&self, c: TrayColor) {
        let _ = self.0.send(TrayMsg::Color(c));
    }

    /// Снять иконку трея и завершить тред (перед принудительным выходом).
    pub fn quit(&self) {
        let _ = self.0.send(TrayMsg::Quit);
    }
}

pub fn create<P>(initial: TrayColor, popup_cb: P) -> Result<TrayHandle, String>
where
    P: Fn(f64, f64) + Send + Sync + Clone + 'static,
{
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        if let Err(e) = run_tray(initial, rx, popup_cb) {
            eprintln!("трей: {e}");
        }
    });
    Ok(TrayHandle(tx))
}

fn run_tray(
    initial: TrayColor,
    rx: Receiver<TrayMsg>,
    popup_cb: impl Fn(f64, f64) + Send + Sync + Clone + 'static,
) -> Result<(), String> {
    // _tray нельзя ронять: Drop убирает иконку — живёт до конца бесконечного цикла.
    let tray = TrayIconBuilder::new()
        .with_icon(icon_for(initial))
        .with_tooltip("RustyThrottle — клик открывает меню")
        .build()
        .map_err(|e| format!("трей: {e}"))?;

    // Клик по иконке (отпускание любой кнопки) — открыть/закрыть попап у курсора.
    // Обработчик вызывается в момент события (без опроса receiver и каналов) и
    // сразу пробуждает UI-поток: попап открывается мгновенно.
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click { position, button_state: MouseButtonState::Up, .. } = ev {
            popup_cb(position.x, position.y);
        }
    }));
    // quit сейчас приходит из попап-окна (slint quit_event_loop)

    // Цикл: сообщения трей-окна (обязательны на Windows) + смена цвета иконки
    loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        match rx.try_recv() {
            Ok(TrayMsg::Color(c)) => {
                let _ = tray.set_icon(Some(icon_for(c)));
            }
            Ok(TrayMsg::Quit) => {
                return Ok(()); // Drop у tray снимает иконку
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Иконка 32×32 из собранного build.rs варианта (прямая alpha).
fn icon_for(color: TrayColor) -> Icon {
    let bytes: &[u8] = match color {
        TrayColor::Quiet => include_bytes!(concat!(env!("OUT_DIR"), "/tray-quiet.bin")),
        TrayColor::Balance => include_bytes!(concat!(env!("OUT_DIR"), "/tray-balance.bin")),
        TrayColor::Stock => include_bytes!(concat!(env!("OUT_DIR"), "/tray-stock.bin")),
        TrayColor::Alarm => include_bytes!(concat!(env!("OUT_DIR"), "/tray-alarm.bin")),
    };
    Icon::from_rgba(bytes.to_vec(), 32, 32).expect("иконка трея: неверный размер RGBA")
}
