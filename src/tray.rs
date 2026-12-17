//! Трей-иконка: клик (любой кнопкой) открывает попап-окно у курсора
//! (сам попап — TrayPopupWindow в app.slint, живёт в main.rs).
//! Цвет иконки = состояние: Тихий зелёный, Баланс голубой, Сток жёлтый,
//! тревога красная (драйвер не поднялся или пакет ≥ 85 °C). tray-icon
//! требует на Windows свой цикл сообщений — иконка живёт в одном потоке.

use std::sync::mpsc::{channel, Receiver, Sender};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;

use tray_icon::{Icon, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_APP,
};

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
pub struct TrayHandle(Sender<TrayMsg>, u32);

impl TrayHandle {
    fn send(&self, msg: TrayMsg) {
        if self.0.send(msg).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.1, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn set_color(&self, c: TrayColor) {
        self.send(TrayMsg::Color(c));
    }

    /// Снять иконку трея и завершить тред (перед принудительным выходом).
    pub fn quit(&self) {
        self.send(TrayMsg::Quit);
    }
}

pub fn create<P>(initial: TrayColor, popup_cb: P) -> Result<TrayHandle, String>
where
    P: Fn(f64, f64) + Send + Sync + Clone + 'static,
{
    let (tx, rx) = channel();
    let (ready, id) = channel();
    std::thread::spawn(move || {
        if let Err(e) = run_tray(initial, rx, popup_cb, ready) {
            eprintln!("трей: {e}");
        }
    });
    Ok(TrayHandle(
        tx,
        id.recv().map_err(|_| "не удалось создать трей")?,
    ))
}

fn run_tray(
    initial: TrayColor,
    rx: Receiver<TrayMsg>,
    popup_cb: impl Fn(f64, f64) + Send + Sync + Clone + 'static,
    ready: Sender<u32>,
) -> Result<(), String> {
    // thread_id отдаём ДО build(): иконка при входе в систему может не
    // добавиться (Explorer ещё поднимается) — main не должен висеть вечно
    // на recv с уже занятым single-instance мьютексом (зомби-процесс).
    let _ = ready.send(unsafe { GetCurrentThreadId() });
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
        if let TrayIconEvent::Click {
            position,
            button_state: MouseButtonState::Up,
            ..
        } = ev
        {
            popup_cb(position.x, position.y);
        }
    }));
    // Окно и очередь сообщений созданы. В простое поток не просыпается.
    loop {
        unsafe {
            let mut msg = MSG::default();
            if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                return Ok(());
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        while let Ok(msg) = rx.try_recv() {
            match msg {
                TrayMsg::Color(c) => {
                    let _ = tray.set_icon(Some(icon_for(c)));
                }
                TrayMsg::Quit => return Ok(()),
            }
        }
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
