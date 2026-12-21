//! Значок в трее, горячие клавиши, уведомления и просьбы от второй копии. Живёт в своём потоке
//! со своим скрытым окном: если окно программы занято, трей и выход всё равно работают.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::icon::{self, Look};
use crate::lang::t;
use crate::win::wide;

const CLASS: &str = "RustyThrottleShell";
/// Щелчки по значку.
const WM_TRAY: u32 = WM_APP + 1;
/// Перерисовать значок, показать уведомление, сменить горячие клавиши: что именно — в `WANT`.
const WM_REFRESH: u32 = WM_APP + 2;
/// Убрать значок и закончить поток.
const WM_LEAVE: u32 = WM_APP + 3;
// Просьбы от других копий программы, в том числе запущенных без прав администратора.
const WM_SHOW: u32 = WM_APP + 10;
const WM_EXIT: u32 = WM_APP + 11;
const WM_PING: u32 = WM_APP + 12;

const ICON_ID: u32 = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Msg {
    /// Щелчок по значку: маленькое окно.
    Popup,
    /// Двойной щелчок или запуск второй копии: главное окно.
    Open,
    Hotkey(usize),
    Exit {
        restore: bool,
    },
    /// Сочетания заняты другой программой.
    HotkeysBusy,
}

#[derive(Default)]
struct Want {
    look: Option<Look>,
    tip: String,
    note: Option<(String, String)>,
    hotkeys: bool,
}

static WANT: Mutex<Want> = Mutex::new(Want {
    look: None,
    tip: String::new(),
    note: None,
    hotkeys: false,
});
static WINDOW: OnceLock<usize> = OnceLock::new();
/// Когда окно программы последний раз отвечало, мс с её запуска.
static BEAT: AtomicU64 = AtomicU64::new(0);

fn started() -> Instant {
    static AT: OnceLock<Instant> = OnceLock::new();
    *AT.get_or_init(Instant::now)
}

/// Поток окна жив. Зовётся по таймеру.
pub fn beat() {
    BEAT.store(started().elapsed().as_millis() as u64, Ordering::Relaxed);
}

fn ui_is_alive() -> bool {
    started().elapsed().as_millis() as u64
        - BEAT
            .load(Ordering::Relaxed)
            .min(started().elapsed().as_millis() as u64)
        < 20_000
}

type OnMsg = Box<dyn Fn(Msg)>;

struct Local {
    on: OnMsg,
    /// Windows выключается: успеть вернуть настройки прямо здесь.
    on_shutdown: Box<dyn Fn()>,
    taskbar_created: u32,
    shown: bool,
    look: Option<Look>,
    icon: HICON,
    hotkeys: bool,
    double_click: Option<Instant>,
}

thread_local! {
    static LOCAL: RefCell<Option<Local>> = const { RefCell::new(None) };
}

/// Запустить поток. Возвращается, когда окно уже есть: дальше вторая копия нас найдёт.
pub fn start(on: impl Fn(Msg) + Send + 'static, on_shutdown: impl Fn() + Send + 'static) {
    beat();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        LOCAL.with(|l| {
            *l.borrow_mut() = Some(Local {
                on: Box::new(on),
                on_shutdown: Box::new(on_shutdown),
                // SAFETY: строка с NUL
                taskbar_created: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
                shown: false,
                look: None,
                icon: null_mut(),
                hotkeys: false,
                double_click: None,
            })
        });
        // SAFETY: класс и окно создаём и обслуживаем в одном потоке
        unsafe {
            let class = wide(CLASS);
            let inst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: inst,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let h = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            if h.is_null() {
                crate::win::log("не создалось служебное окно трея");
                let _ = tx.send(());
                return;
            }
            // Проводник и вторая копия работают с обычными правами: без разрешения Windows их не пропустит
            let created = LOCAL.with(|l| l.borrow().as_ref().map_or(0, |l| l.taskbar_created));
            for m in [created, WM_TRAY, WM_SHOW, WM_PING] {
                ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, null_mut());
            }
            let _ = WINDOW.set(h as usize);
            let _ = tx.send(());
            SetTimer(h, 1, 2000, None);
            refresh(h);
            let mut m: MSG = std::mem::zeroed();
            while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&m);
            }
        }
    });
    let _ = rx.recv_timeout(Duration::from_secs(5));
}

fn poke(msg: u32) {
    if let Some(&h) = WINDOW.get() {
        // SAFETY: окно может быть уже закрыто — тогда вызов просто вернёт ошибку
        unsafe { PostMessageW(h as HWND, msg, 0, 0) };
    }
}

fn want(f: impl FnOnce(&mut Want)) {
    f(&mut WANT.lock().unwrap_or_else(|e| e.into_inner()));
    poke(WM_REFRESH);
}

pub fn set_icon(look: Look, tip: String) {
    want(|w| (w.look, w.tip) = (Some(look), tip));
}

pub fn notify(title: &str, text: &str) {
    want(|w| w.note = Some((t(title), t(text))));
}

/// Ctrl+Alt+1, 2, 3 — профили.
pub fn set_hotkeys(on: bool) {
    want(|w| w.hotkeys = on);
}

/// Убрать значок и подождать, пока он исчезнет.
pub fn leave() {
    poke(WM_LEAVE);
    let until = Instant::now() + Duration::from_secs(1);
    while icon_rect().is_some() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Где на экране значок; None — его нет.
pub fn icon_rect() -> Option<RECT> {
    let h = *WINDOW.get()?;
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: h as HWND,
        uID: ICON_ID,
        // SAFETY: GUID из чисел, нули — «не задан»
        guidItem: unsafe { std::mem::zeroed() },
    };
    // SAFETY: структура с размером, выходной прямоугольник
    unsafe {
        let mut r = std::mem::zeroed();
        (Shell_NotifyIconGetRect(&id, &mut r) == 0).then_some(r)
    }
}

// --- Разговор между копиями ---

#[derive(PartialEq, Debug)]
pub enum Running {
    No,
    Woken,
    /// Работает, но окно не отвечает.
    Hung,
}

/// Есть ли в этом сеансе работающая копия; `show` — пусть покажет окно (автозапуску этого не надо).
pub fn wake_running(show: bool) -> Running {
    // SAFETY: чужое окно может исчезнуть в любой момент — вызовы вернут ошибку
    unsafe {
        let h = FindWindowW(wide(CLASS).as_ptr(), null());
        if h.is_null() {
            return Running::No;
        }
        let mut answer = 0usize;
        let ok = SendMessageTimeoutW(h, WM_PING, 0, 0, SMTO_ABORTIFHUNG, 3000, &mut answer);
        if ok == 0 || answer != 1 {
            return Running::Hung;
        }
        if show {
            AllowSetForegroundWindow(ASFW_ANY);
            PostMessageW(h, WM_SHOW, 0, 0);
        }
        Running::Woken
    }
}

/// Попросить все копии этого сеанса выйти.
pub fn ask_to_exit(restore: bool) {
    let class = wide(CLASS);
    let mut h: HWND = null_mut();
    // SAFETY: перебор окон верхнего уровня по классу
    unsafe {
        loop {
            h = FindWindowExW(null_mut(), h, class.as_ptr(), null());
            if h.is_null() {
                break;
            }
            PostMessageW(h, WM_EXIT, restore as usize, 0);
        }
    }
}

// --- Окно ---

fn tell(m: Msg) {
    LOCAL.with(|l| {
        if let Some(l) = &*l.borrow() {
            (l.on)(m);
        }
    });
}

unsafe extern "system" fn window_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            on_tray(lp as u32 & 0xFFFF);
            0
        }
        WM_REFRESH => {
            refresh(h);
            0
        }
        // Проводник на старте Windows ещё не готов — пробуем, пока значок не встанет
        WM_TIMER => {
            refresh(h);
            0
        }
        WM_HOTKEY => {
            tell(Msg::Hotkey(wp));
            0
        }
        WM_SHOW => {
            tell(Msg::Open);
            0
        }
        WM_EXIT => {
            tell(Msg::Exit { restore: wp != 0 });
            0
        }
        WM_PING => {
            if ui_is_alive() {
                1
            } else {
                2
            }
        }
        WM_LEAVE => {
            // SAFETY: своё окно и свой значок
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &data(h));
                DestroyWindow(h);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: конец цикла сообщений этого потока
            unsafe { PostQuitMessage(0) };
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wp != 0 {
                LOCAL.with(|l| {
                    if let Some(l) = &*l.borrow() {
                        (l.on_shutdown)();
                    }
                });
            }
            0
        }
        _ => {
            let created = LOCAL.with(|l| {
                l.try_borrow()
                    .ok()
                    .and_then(|l| l.as_ref().map(|l| l.taskbar_created))
            });
            if created == Some(msg) {
                // Проводник перезапустился: значков у него больше нет
                LOCAL.with(|l| {
                    if let Some(l) = &mut *l.borrow_mut() {
                        l.shown = false;
                    }
                });
                refresh(h);
                return 0;
            }
            // SAFETY: обычная обработка по умолчанию
            unsafe { DefWindowProcW(h, msg, wp, lp) }
        }
    }
}

fn on_tray(event: u32) {
    const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
    match event {
        NIN_SELECT | NIN_KEYSELECT | WM_CONTEXTMENU => {
            // второй щелчок двойного: окно уже открывается
            let after_double = LOCAL.with(|l| {
                l.borrow()
                    .as_ref()
                    .and_then(|l| l.double_click)
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(600))
            });
            if !after_double {
                tell(Msg::Popup);
            }
        }
        WM_LBUTTONDBLCLK => {
            LOCAL.with(|l| {
                if let Some(l) = &mut *l.borrow_mut() {
                    l.double_click = Some(Instant::now());
                }
            });
            tell(Msg::Open);
        }
        NIN_BALLOONUSERCLICK => tell(Msg::Open),
        _ => {}
    }
}

fn data(h: HWND) -> NOTIFYICONDATAW {
    // SAFETY: структура из чисел и массивов, нули допустимы
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    (d.hWnd, d.uID) = (h, ICON_ID);
    d
}

fn copy(to: &mut [u16], text: &str) {
    let mut n = 0;
    for c in text.chars() {
        let mut b = [0; 2];
        let units = c.encode_utf16(&mut b);
        if n + units.len() >= to.len() {
            break;
        }
        to[n..n + units.len()].copy_from_slice(units);
        n += units.len();
    }
    to[n..].fill(0);
}

/// Привести трей к тому, что лежит в `WANT`.
fn refresh(h: HWND) {
    let want = || WANT.lock().unwrap_or_else(|e| e.into_inner());
    let (look, tip, hotkeys) = {
        let w = want();
        (w.look, w.tip.clone(), w.hotkeys)
    };
    let busy = LOCAL.with(|l| {
        let mut l = l.borrow_mut();
        let Some(l) = l.as_mut() else { return false };
        // SAFETY: значок и окно свои; прежний значок удаляем после замены
        unsafe {
            if let Some(look) = look {
                let mut d = data(h);
                d.uFlags = NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
                d.uCallbackMessage = WM_TRAY;
                copy(&mut d.szTip, &tip);
                let mut fresh = null_mut();
                if l.look != Some(look) || l.icon.is_null() {
                    fresh = icon::make(look, icon_size());
                }
                let shown = if fresh.is_null() { l.icon } else { fresh };
                if !shown.is_null() {
                    d.uFlags |= NIF_ICON;
                    d.hIcon = shown;
                }
                if !l.shown {
                    l.shown = Shell_NotifyIconW(NIM_ADD, &d) != 0;
                    if l.shown {
                        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                        Shell_NotifyIconW(NIM_SETVERSION, &d);
                    }
                } else if Shell_NotifyIconW(NIM_MODIFY, &d) == 0 {
                    l.shown = false;
                }
                if !fresh.is_null() {
                    if !l.icon.is_null() {
                        DestroyIcon(l.icon);
                    }
                    (l.icon, l.look) = (fresh, Some(look));
                }
            }
            // сразу после входа в Windows значка ещё нет: уведомление ждёт его
            let note = if l.shown { want().note.take() } else { None };
            if let Some((title, text)) = note {
                let mut d = data(h);
                d.uFlags = NIF_INFO | NIF_SHOWTIP;
                copy(&mut d.szInfoTitle, &title);
                copy(&mut d.szInfo, &text);
                if Shell_NotifyIconW(NIM_MODIFY, &d) == 0 {
                    want().note.get_or_insert((title, text));
                }
            }
            if hotkeys == l.hotkeys {
                return false;
            }
            l.hotkeys = hotkeys;
            let mut busy = false;
            for i in 0..3 {
                UnregisterHotKey(h, i);
                let key = u32::from(b'1') + i as u32;
                busy |=
                    hotkeys && RegisterHotKey(h, i, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, key) == 0;
            }
            busy
        }
    });
    if busy {
        tell(Msg::HotkeysBusy);
    }
}

/// Размер значка на панели задач с учётом её масштаба.
fn icon_size() -> i32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
    // SAFETY: чужое окно только спрашиваем о масштабе
    unsafe {
        let bar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
        let dpi = if bar.is_null() {
            GetDpiForSystem()
        } else {
            GetDpiForWindow(bar)
        };
        GetSystemMetricsForDpi(SM_CXSMICON, dpi.max(96))
    }
}

/// Где поставить окно `size` у значка `icon` на мониторе с рабочей областью `work` (точки экрана):
/// с той стороны, где панель задач, правым краем к значку, не выходя за рабочую область.
pub fn place(icon: RECT, work: RECT, size: (i32, i32)) -> (i32, i32) {
    const GAP: i32 = 12;
    let (w, h) = size;
    let (x, y) = if icon.top >= work.bottom {
        (icon.right - w, work.bottom - h - GAP)
    } else if icon.bottom <= work.top {
        (icon.right - w, work.top + GAP)
    } else if icon.right <= work.left {
        (work.left + GAP, icon.bottom - h)
    } else if icon.left >= work.right {
        (work.right - w - GAP, icon.bottom - h)
    } else {
        // значок в свёрнутой части трея
        (icon.right - w, icon.top - h - GAP)
    };
    // max после min: окно больше экрана прижимается к левому верхнему углу
    (
        x.min(work.right - w - GAP).max(work.left + GAP),
        y.min(work.bottom - h - GAP).max(work.top + GAP),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn popup_stays_on_screen() {
        let work = r(0, 0, 1920, 1040);
        assert_eq!(
            place(r(1700, 1048, 1716, 1072), work, (320, 300)),
            (1396, 728)
        );
        assert_eq!(
            place(r(1900, 1048, 1916, 1072), work, (320, 300)),
            (1588, 728)
        );
        let left_bar = r(60, 0, 1920, 1080);
        assert_eq!(place(r(10, 900, 40, 930), left_bar, (320, 300)), (72, 630));
        assert_eq!(
            place(r(0, 0, 1, 1), r(0, 0, 300, 200), (320, 300)),
            (12, 12)
        );
    }

    #[test]
    fn long_text_is_cut_between_letters() {
        let mut b = [1u16; 5];
        copy(&mut b, "аб😀в");
        assert_eq!(b[4], 0);
        assert_eq!(String::from_utf16(&b[..4]).unwrap(), "аб😀");
        copy(&mut b, "абв😀");
        assert_eq!(b, [0x430, 0x431, 0x432, 0, 0]);
    }
}
