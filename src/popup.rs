//! Маленькое окно у значка в трее. Живёт, только пока открыто.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use slint::winit_030::winit::window::WindowAttributes;
use slint::ComponentHandle;
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, SetForegroundWindow,
};

use crate::app::{self, App};
use crate::ui::{App as Ui, ClassicPopup, Popup};
use crate::{classic, shell, win};

/// Размер из popup в app.slint, логические точки.
pub const SIZE: (f32, f32) = (264.0, 335.0);
/// То же для меню простого интерфейса.
const CLASSIC: (f32, f32) = (260.0, 292.0);

enum Small {
    Full(Popup),
    Classic(ClassicPopup),
}

impl Small {
    fn window(&self) -> &slint::Window {
        match self {
            Self::Full(w) => w.window(),
            Self::Classic(w) => w.window(),
        }
    }

    fn copy(&self) -> Self {
        match self {
            Self::Full(w) => Self::Full(w.clone_strong()),
            Self::Classic(w) => Self::Classic(w.clone_strong()),
        }
    }
}

thread_local! {
    static WINDOW: RefCell<Option<Small>> = const { RefCell::new(None) };
    static FOCUS: slint::Timer = slint::Timer::default();
    /// Щелчок по значку сначала снимает фокус с открытого окна, а потом приходит сам:
    /// без этой отметки окно закрывалось бы и тут же открывалось снова.
    static CLOSED: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Место следующего создаваемого окна, точки экрана.
    static PLACE: Cell<Option<(i32, i32, u32, u32)>> = const { Cell::new(None) };
}

pub fn select_backend() -> Result<(), slint::PlatformError> {
    // программный рендер не зависит от видеодрайвера и работает в удалённом сеансе
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(attributes)
        .select()
}

/// Окна сразу рождаются такими, какими нужны: тёмный заголовок и значок из exe у главного,
/// без рамки и кнопки на панели задач у маленького.
fn attributes(a: WindowAttributes) -> WindowAttributes {
    use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};
    use slint::winit_030::winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
    use slint::winit_030::winit::window::{Icon, Theme};
    if let Some((x, y, w, h)) = PLACE.with(Cell::take) {
        return a
            .with_position(PhysicalPosition::new(x, y))
            .with_inner_size(PhysicalSize::new(w, h))
            .with_decorations(false)
            .with_skip_taskbar(true);
    }
    a.with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_taskbar_icon(Icon::from_resource(1, Some(PhysicalSize::new(48, 48))).ok())
}

/// Windows 10 углы окнам не скругляет: шапку и рамку там рисуем сами. Windows 11 справляется без нас.
pub fn own_frame() -> bool {
    (1..22000).contains(&win::windows_build())
}

/// Тащить окно за нарисованную шапку, как за обычную.
pub fn drag(w: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    let _ = w.with_winit_window(|w| w.drag_window());
}

fn hwnd(w: &slint::Window) -> isize {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    w.with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    })
    .unwrap_or(0)
}

pub fn to_front(w: &slint::Window) {
    // SAFETY: своё окно
    unsafe { SetForegroundWindow(hwnd(w) as _) };
}

pub fn is_open() -> bool {
    WINDOW.with(|w| w.borrow().is_some())
}

/// Обновить открытое окно.
pub fn fill_with(full: impl FnOnce(&Ui), classic: impl FnOnce(&ClassicPopup)) {
    match opened() {
        Some(Small::Full(w)) => full(&w.global::<Ui>()),
        Some(Small::Classic(w)) => classic(&w),
        None => {}
    }
}

fn opened() -> Option<Small> {
    WINDOW.with(|w| w.borrow().as_ref().map(Small::copy))
}

pub fn close() {
    FOCUS.with(|t| t.stop());
    if let Some(w) = WINDOW.with(|w| w.borrow_mut().take()) {
        CLOSED.with(|c| c.set(Some(Instant::now())));
        let _ = w.window().hide();
        app::with(App::watch);
    }
}

pub fn toggle(app: &App) {
    if is_open() {
        return close();
    }
    if CLOSED
        .with(Cell::get)
        .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
    {
        return;
    }
    if let Err(e) = show(app) {
        PLACE.with(|p| p.set(None));
        win::log(&format!("окно у значка не открылось: {e}"));
        // без него до профилей всё равно должно быть можно добраться
        app.show();
    }
}

fn show(app: &App) -> Result<(), slint::PlatformError> {
    let (icon, work, scale) = anchor();
    let extended = app.state.borrow().cfg.extended;
    let size = if extended { SIZE } else { CLASSIC };
    let size = (
        (size.0 * scale).round() as i32,
        (size.1 * scale).round() as i32,
    );
    let (x, y) = if extended {
        shell::place(icon, work, size)
    } else {
        beside(icon, work, size, scale)
    };
    // место нужно до создания: иначе окно родилось бы как главное
    PLACE.with(|p| p.set(Some((x, y, size.0 as u32, size.1 as u32))));
    let w = if extended {
        let w = Popup::new()?;
        app::connect_common(&w.global::<Ui>());
        w.on_dismiss(close);
        Small::Full(w)
    } else {
        let w = ClassicPopup::new()?;
        classic::connect_popup(&w);
        Small::Classic(w)
    };
    WINDOW.with(|c| *c.borrow_mut() = Some(w.copy()));
    app.redraw();
    app.watch();
    if let Err(e) = w.window().show() {
        close();
        return Err(e);
    }
    // не понадобилось — не оставляем следующему окну
    PLACE.with(|p| p.set(None));
    w.window().set_position(slint::PhysicalPosition::new(x, y));
    to_front(w.window());
    // о потере фокуса Slint не сообщает — смотрим сами
    let mut focus = Focus::default();
    FOCUS.with(|t| {
        t.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                let Some(w) = opened() else { return };
                let h = hwnd(w.window());
                // SAFETY: без аргументов
                let ours = h != 0 && unsafe { GetForegroundWindow() } as isize == h;
                match focus.tick(ours) {
                    Tick::Keep => {}
                    Tick::Refocus => to_front(w.window()),
                    Tick::Hide => close(),
                }
            },
        )
    });
    Ok(())
}

/// Меню простого интерфейса: над значком и левее, как в версии 0.2.15.
fn beside(icon: RECT, work: RECT, (w, h): (i32, i32), scale: f32) -> (i32, i32) {
    let (x, y) = ((icon.left + icon.right) / 2, (icon.top + icon.bottom) / 2);
    let gap = (8.0 * scale).round() as i32;
    (
        (x - w).max(work.left).min(work.right - w),
        (y - h - gap).max(work.top).min(work.bottom - h),
    )
}

/// Прямоугольник значка (или указателя мыши), рабочая область его монитора и масштаб.
pub fn anchor() -> (RECT, RECT, f32) {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let icon = shell::icon_rect().unwrap_or_else(|| {
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: выходная структура
        unsafe { GetCursorPos(&mut p) };
        RECT {
            left: p.x,
            top: p.y,
            right: p.x + 1,
            bottom: p.y + 1,
        }
    });
    // SAFETY: выходные структуры нужного размера
    unsafe {
        let mon = MonitorFromRect(&icon, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(mon, &mut mi);
        let (mut dx, mut dy) = (96u32, 96u32);
        GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (icon, mi.rcWork, dx.max(96) as f32 / 96.0)
    }
}

#[derive(Debug, PartialEq)]
enum Tick {
    Keep,
    Refocus,
    Hide,
}

/// Новое окно получает фокус не сразу: «потерю», которой ещё не было, за потерю не считаем.
#[derive(Default)]
struct Focus {
    seen: bool,
    tries: u32,
}

impl Focus {
    fn tick(&mut self, focused: bool) -> Tick {
        if focused {
            self.seen = true;
            return Tick::Keep;
        }
        self.tries += 1;
        if self.seen || self.tries > 6 {
            Tick::Hide
        } else {
            Tick::Refocus
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_menu_stays_on_the_screen() {
        let r = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let work = r(0, 0, 1920, 1040);
        // панель снизу: меню прижато к ней
        let at = beside(r(1700, 1045, 1724, 1069), work, (260, 292), 1.0);
        assert_eq!(at, (1452, 748));
        // панель слева
        let at = beside(r(10, 900, 34, 924), r(48, 0, 1920, 1080), (260, 292), 1.0);
        assert_eq!(at, (48, 612));
    }

    #[test]
    fn waits_for_focus_before_hiding() {
        let mut f = Focus::default();
        assert_eq!(f.tick(false), Tick::Refocus);
        assert_eq!(f.tick(true), Tick::Keep);
        assert_eq!(f.tick(false), Tick::Hide);
        let mut f = Focus::default();
        let n = (0..20)
            .take_while(|_| f.tick(false) == Tick::Refocus)
            .count();
        assert!((3..20).contains(&n), "{n}");
    }
}
