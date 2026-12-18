//! RustyThrottle — русский аналог ThrottleStop на Rust + Slint.
//! Один exe: драйвер вшит, служба и автозапуск ставятся самой программой.
// GUI-приложение без консольного окна; --selftest работает под перенаправлением вывода.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
pub(crate) mod backend;
mod config;
pub(crate) mod control;
pub(crate) mod driver;
pub(crate) mod msr;
pub(crate) mod power;
mod tray;
mod updater;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use backend::{AmdBackend, CpuBackend, IntelBackend};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use slint::CloseRequestResponse;
use windows::core::{HSTRING, w};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITOR_DEFAULTTONEAREST, MONITORINFO};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, FindWindowW, GetCursorPos,
    BringWindowToTop, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    LoadImageW, SendMessageW,
    SetForegroundWindow, SetWindowsHookExW, SetWindowLongPtrW,
    UnhookWindowsHookEx, GWL_EXSTYLE, HHOOK, ICON_BIG, ICON_SMALL,
    IMAGE_ICON, LR_DEFAULTCOLOR, MSLLHOOKSTRUCT, SM_CXSMICON, SW_SHOWNORMAL, WH_MOUSE_LL,
    WM_LBUTTONDOWN, WM_RBUTTONDOWN, WM_SETICON, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOW};
use windows::core::PCWSTR;

slint::include_modules!();

fn app_state(settings: control::Settings) -> Arc<control::AppState> {
    Arc::new(control::AppState {
        driver: Mutex::new(None),
        settings: Mutex::new(settings),
        keep_alive: AtomicBool::new(false),
        tjmax: Mutex::new(100),
        stock_tdp: Mutex::new(0),
        base_mhz: Mutex::new(0),
        stock_ratios: Mutex::new(None),
        hwp_stock: Mutex::new(None),
        fivr_unlocked: AtomicBool::new(false),
        bd_prochot_unlocked: AtomicBool::new(false),
        backend: OnceLock::new(),
    })
}

/// Хендл single-instance мьютекса: держим до смерти процесса — закрытый
/// хендл уничтожает объект ядра, и «единственность» перестаёт работать.
static INSTANCE_HANDLE: AtomicIsize = AtomicIsize::new(0);
/// Старт с --minimized (автозапуск): окно не вскакивает само даже когда
/// найдено обновление — баннер покажется при первом открытии окна.
static START_MINIMIZED: AtomicBool = AtomicBool::new(false);

/// Отпустить мьютекс заранее — перед спавном обновлённой копии, чтобы новая
/// копия не ждала нашу смерть (5 с повтора в --after-update — лишь страховка).
fn release_instance_mutex() {
    let h = INSTANCE_HANDLE.swap(0, Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
                h as *mut core::ffi::c_void,
            ));
        }
    }
}

pub fn main() {
    if std::env::args().any(|a| a == "--selftest") {
        std::process::exit(selftest());
    }
    if std::env::args().any(|a| a == "--uninstall") {
        std::process::exit(uninstall_cli());
    }
    if std::env::args().any(|a| a == "--install") {
        std::process::exit(install_cli());
    }
    if std::env::args().any(|a| a == "--dry-run-amd") {
        std::process::exit(dry_run_amd());
    }
    let minimized = std::env::args().any(|a| a == "--minimized");
    let after_update = std::env::args().any(|a| a == "--after-update");
    START_MINIMIZED.store(minimized, Ordering::Relaxed);

    // Один экземпляр. Чужой мьютекс может освободиться через мгновение: старый
    // exe при обновлении ещё умирает, пока новая копия стартует (гонка спавна
    // и exit_app). Даём грейс 2 с (6 с после обновления) и только потом
    // считаем себя «вторым»: активируем чужое окно и выходим.
    let deadline = Instant::now() + Duration::from_secs(if after_update { 6 } else { 2 });
    while INSTANCE_HANDLE.load(Ordering::SeqCst) == 0 {
        unsafe {
            match CreateMutexW(None, false, w!("Global\\RustyThrottle_SingleInstance")) {
                Ok(h) if GetLastError() != ERROR_ALREADY_EXISTS => {
                    INSTANCE_HANDLE.store(h.0 as isize, Ordering::SeqCst);
                    break;
                }
                Ok(h) => {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
                Err(_) => break,
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if INSTANCE_HANDLE.load(Ordering::SeqCst) == 0 {
        // Мьютекс не наш: другая копия работает — показываем её и выходим.
        // Копия может висеть в трее (--minimized): главное окно не создано,
        // поэтому fallback — предсозданный попап трея («RustyThrottle Tray»).
        unsafe {
            let shown = if let Ok(hwnd) = FindWindowW(None, w!("RustyThrottle — контроль мощности CPU")) {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                true
            } else {
                false
            };
            if !shown {
                if let Ok(hwnd) = FindWindowW(None, w!("RustyThrottle Tray")) {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
        std::process::exit(0);
    }

    // Неповышенный экземпляр бесполезен (драйвер MSR требует админа): так
    // стартует задача планировщика у стандартного юзера — HighestAvailable для
    // него даёт обычные права, сервис UAC-манифест exe не поднимает. Прежний
    // Startup-ярлык на этот случай давал ВТОРОЙ запрос UAC при входе и гонку с
    // задачей, где побеждал бесполезный неповышенный экземпляр. Теперь сами
    // запрашиваем повышение (тот же UAC, что раньше показывал ярлык) и
    // уступаем место повышенной копии. Ручной запуск мимо задачи сюда не
    // попадает: exe с requireAdministrator Windows и так поднимает через UAC.
    if !is_elevated() {
        autostart::diag_log(&format!(
            "старт без повышения (USERNAME={:?}) — запрашиваю UAC",
            std::env::var("USERNAME").unwrap_or_default()
        ));
        let exe = std::env::current_exe().unwrap_or_default();
        let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let ok = unsafe {
            ShellExecuteW(
                None,
                w!("runas"),
                &HSTRING::from(exe.as_os_str()),
                w!("--minimized"),
                &HSTRING::from(dir.as_os_str()),
                SW_SHOWNORMAL,
            )
        };
        // Успех = код возврата > 32; иначе юзер отклонил UAC или ошибка —
        // остаёмся в телеметрии-only (лучше, чем ничего), при следующем входе
        // запрос повторится.
        if ok.0 as isize > 32 {
            autostart::diag_log("UAC подтверждён — выхожу из неповышенной копии");
            std::process::exit(0);
        }
        autostart::diag_log("UAC отклонён/ошибка — работаю без управления MSR");
    }

    let vendor = driver::detect_vendor();
    let is_amd = vendor == driver::Vendor::Amd;

    let ui = MainWindow::new().expect("UI не создался");
    ui.set_cpu_name(SharedString::from(msr::cpu_name()));
    ui.set_app_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    ui.set_is_amd(is_amd);
    // До открытия драйвера отключаем управление AMD.
    if is_amd {
        ui.set_turbo_supported(false);
        ui.set_freq_cap_supported(false);
        ui.set_limits_supported(false);
    }

    // Ядра в две колонки (левая/правая половины логических процессоров)
    let n = msr::logical_count().min(16) as usize;
    let nl = n / 2;
    let model_l = Rc::new(VecModel::from(
        (0..nl).map(|i| CoreInfo { id: i as i32, temp: 0, mhz: 0 }).collect::<Vec<_>>(),
    ));
    let model_r = Rc::new(VecModel::from(
        (nl..n).map(|i| CoreInfo { id: i as i32, temp: 0, mhz: 0 }).collect::<Vec<_>>(),
    ));
    ui.set_cores_l(ModelRc::from(model_l.clone()));
    ui.set_cores_r(ModelRc::from(model_r.clone()));

    let (settings, config_warning) = config::load();
    let state = app_state(settings);
    if let Some(w) = config_warning {
        // битый config.json: дефолт применён, но юзер узнаёт (а битый файл
        // сохранён рядом — лимиты можно вспомнить/перенести)
        autostart::diag_log(&format!("конфиг: {w}"));
        ui.set_status(SharedString::from(w));
    }

    // Конфиг, скопированный с машины другого вендора, не применяем к железу:
    // переносим в config.json.bak и создаём пресеты заново под этот CPU
    if let Some(msg) = migrate_config_vendor(&state, vendor) {
        // сообщение покажем после инициализации UI-статуса
        ui.set_status(SharedString::from(msg));
    }

    match driver::Driver::open(vendor) {
        Ok(d) => {
            *state.driver.lock().unwrap() = Some(d);
            ui.set_driver_ok(true);
            let backend: Arc<dyn CpuBackend> = if is_amd {
                match AmdBackend::init(state.driver.lock().unwrap().as_ref().unwrap()) {
                    Ok(b) => Arc::new(b),
                    Err(e) => {
                        ui.set_status(SharedString::from(format!("AMD: {e} — без телеметрии")));
                        Arc::new(AmdBackend::fallback())
                    }
                }
            } else {
                init_baseline(&ui, &state);
                Arc::new(IntelBackend::new())
            };
            let caps = backend.caps();
            ui.set_limits_supported(caps.limits_supported);
            ui.set_co_supported(caps.co_supported);
            ui.set_freq_cap_supported(caps.freq_cap_supported);
            if is_amd {
                apply_amd_baseline(&ui, &state, backend.as_ref());
                if !caps.limits_supported {
                    ui.set_status(SharedString::from(format!(
                        "AMD {}: лимиты мощности SMU недоступны",
                        caps.codename
                    )));
                }
            }
            let _ = state.backend.set(backend);
        }
        Err(e) => {
            ui.set_driver_ok(false);
            ui.set_status(SharedString::from(if is_amd {
                format!("Модуль RyzenSMU не загрузился: {e}")
            } else {
                format!("Драйвер MSR не загрузился: {e}")
            }));
        }
    }

    if !is_amd {
        if let Err(e) = power::set_max_mhz(0) {
            ui.set_status(format!("Сброс лимита частоты Windows: {e}").into());
        }
    }

    // Профили: при первом запуске заполняются с реального железа (N100 ≠ 10700K)
    ensure_presets(&ui, &state);
    load_preset_props(&ui, &state);

    apply_config_to_ui(&ui, &state);

    // Стартовый журнал — сразу (дёшево)
    autostart::diag_log(&format!(
        "старт v{}: exe={:?}, интерактивный юзер={:?}, автозапуск включён={}",
        env!("CARGO_PKG_VERSION"),
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
        interactive_user().unwrap_or_else(|| "-".into()),
        autostart::is_enabled(),
    ));

    // Установка (ProgramData\RustyThrottle) уходит в ФОН: раньше тут синхронно
    // гонялись копия exe, icacls, два PowerShell-ярлыка и три schtasks — окно
    // на холодной машине появлялось через несколько секунд. Итог — в статус
    // (только если он пуст: не затираем ошибки драйвера/конфига).
    {
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let mut install_notes: Vec<String> = Vec::new();
            match autostart::self_install() {
                Ok(Some(m)) => install_notes.push(m),
                Ok(None) => {}
                Err(e) => install_notes.push(format!("установка: {e}")),
            }
            if autostart::is_enabled() {
                // Пересоздаём задачу при каждом запуске: она дёшева и гарантирует,
                // что указывает на свежую установленную копию (idempotent /Create /F)
                if let Err(e) = autostart::enable() {
                    install_notes.push(format!("задача планировщика: {e}"));
                }
                // Стандартному юзеру повышение при входе запрашивает сам
                // неповышенный экземпляр (см. ShellExecuteW runas в main) —
                // Startup-ярлык больше не нужен: он давал второй запрос UAC.
            }
            match autostart::cleanup_stale_tasks() {
                Ok(list) if !list.is_empty() => {
                    install_notes.push(format!("из планировщика удалены прошлые задачи: {}", list.join(", ")))
                }
                Ok(_) => {}
                Err(e) => install_notes.push(format!("чистка задач: {e}")),
            }
            // Старая папка установки (до ярлыков в Пуске) — убираем, если запущены не из неё
            if let Some(m) = autostart::remove_legacy() {
                install_notes.push(m);
            }
            if !install_notes.is_empty() {
                autostart::diag_log(&format!("установка: {}", install_notes.join("; ")));
                let text = install_notes.join("; ");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        if ui.get_status().is_empty() {
                            ui.set_status(SharedString::from(text));
                        }
                    }
                });
            }
        });
    }

    wire_callbacks(&ui, &state);
    wire_update(&ui);

    // Попап трея предсоздаётся и прогревается сразу: первый клик открывает мгновенно
    if let Err(e) = prime_popup(&ui, &state) {
        ui.set_status(SharedString::from(format!("Попап: {e}")));
    }

    // Трей: стартовый цвет — по состоянию драйвера (дальше красит мониторинг)
    let tray = {
        let weak = ui.as_weak();
        let st = state.clone();
        let initial = if ui.get_driver_ok() { tray::TrayColor::Quiet } else { tray::TrayColor::Alarm };
        match tray::create(initial, move |x, y| {
            let st = st.clone();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                toggle_tray_popup(&ui, &st, x, y);
            });
        }) {
            Ok(h) => {
                let _ = TRAY_HANDLE.set(h.clone());
                Some(h)
            }
            Err(e) => { ui.set_status(SharedString::from(format!("Трей: {e}"))); None }
        }
    };

    let timer = slint::Timer::default();
    start_monitoring(&timer, &ui, &state, &model_l, &model_r, nl, &tray);

    {
        let st = state.clone();
        let weak = ui.as_weak();
        control::spawn_watchdog(st, move |msg| {
            let (level, text) = status_level(&msg);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let shown = if level > 0 {
                    format!("● {text}")
                } else {
                    format!("watchdog: {msg}")
                };
                ui.set_status(SharedString::from(shown));
                ui.set_status_level(level);
            });
        });
    }

    // .old от прошлого обновления убрать; проверка релиза — в фоне (окно не ждёт)
    if let Ok(exe) = std::env::current_exe() {
        updater::cleanup(&exe);
    }
    update_check(&ui, false);

    if !minimized {
        let _ = ui.show();
    }
    // Подсистема окон может выдать дескриптор лишь на первом тике Slint.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(100), move || {
        if let Some(ui) = weak.upgrade() {
            apply_titlebar_icon(&ui);
        }
    });
    // until_quit: скрытие окна в трей не завершает цикл событий (иначе крестик убивает процесс)
    slint::run_event_loop_until_quit().unwrap();
}

fn init_baseline(ui: &MainWindow, state: &Arc<control::AppState>) {
    let guard = state.driver.lock().unwrap();
    let Some(d) = guard.as_ref() else { return };

    let tjmax = msr::on_cpu(0, || {
        d.read_msr(msr::MSR_TEMPERATURE_TARGET).map(msr::tjmax_from_target).unwrap_or(100)
    }).clamp(40, 150);
    *state.tjmax.lock().unwrap() = tjmax;

    let n100 = msr::cpu_name().split_whitespace().any(|part| part == "N100");
    // Базовая частота и поддержка турбо — MSR_PLATFORM_INFO (0xCE, биты 15:8)
    match msr::on_cpu(0, || d.read_msr(msr::MSR_PLATFORM_INFO)) {
        Ok(ce) => {
            let base = ((ce >> 8) & 0xFF) as u32 * 100;
            *state.base_mhz.lock().unwrap() = base;
            ui.set_base_mhz(base as i32);
            ui.set_base_freq_label(SharedString::from(format!("база {:.1} ГГц", base as f64 / 1000.0)));
            ui.set_turbo_supported(true);
        }
        Err(_) => ui.set_turbo_supported(false),
    }

    if n100 && *state.base_mhz.lock().unwrap() == 0 {
        *state.base_mhz.lock().unwrap() = 800;
        ui.set_base_mhz(800);
        ui.set_base_freq_label("база 0.8 ГГц".into());
        ui.set_turbo_supported(true);
    }

    // Заводской TDP (0x614) и динамическая шкала ватт
    if let Ok(u) = d.read_msr(msr::MSR_RAPL_POWER_UNIT) {
        let unit = msr::power_unit(u);
        let tdp = d
            .read_msr(msr::MSR_PKG_POWER_INFO)
            .map(|i| (i & 0x7FFF) as f64 * unit)
            .ok()
            .filter(|&v| !n100 || (1.0..=15.0).contains(&v))
            .unwrap_or(if n100 { 6.0 } else { 0.0 });
        *state.stock_tdp.lock().unwrap() = tdp.round() as u32;
        ui.set_stock_tdp(tdp.round() as i32);
        // Шкала ватт от железа: мобильные ≤ 18 Вт (нано-ПК и U-серия) должны
        // уметь экономные 5–12 Вт — порог 15 Вт съедал «Тихий» клампом к 15
        let (min_w, max_w) = if tdp > 0.0 && tdp <= 18.0 {
            (5.0, 25.0)
        } else {
            (15.0, (tdp * 1.25).max(60.0))
        };
        // «Нано-класс» — явный флаг (раньше маркером было min_watts == 5.0)
        ui.set_nano_class(min_w == 5.0);
        ui.set_max_watts(max_w as f32);
        ui.set_min_watts(min_w);
        // Текущие PL → ползунки (без управления, пока пользователь не тронет)
        if let Ok(v) = d.read_msr(msr::MSR_PKG_POWER_LIMIT) {
            let (pl1, pl2, _) = msr::parse_pkg_power_limit(v, unit);
            ui.set_pl1_watts(pl1 as f32);
            ui.set_pl2_watts(pl2 as f32);
        }
    }

    if n100 && *state.stock_tdp.lock().unwrap() == 0 {
        *state.stock_tdp.lock().unwrap() = 6;
        ui.set_stock_tdp(6);
        ui.set_min_watts(5.);
        ui.set_nano_class(true);
        ui.set_max_watts(25.);
        ui.set_pl1_watts(6.);
        ui.set_pl2_watts(8.);
    }

    // Заводские множители — для восстановления в «Стоке» и при включении турбо
    let stock = d.read_msr(msr::MSR_TURBO_RATIO_LIMIT).ok().filter(|v| !n100 && *v != 0);
    *state.stock_ratios.lock().unwrap() = stock;
    let base_mhz_val = *state.base_mhz.lock().unwrap();
    let base_ratio = (base_mhz_val / 100).max(1) as i32;
    let mut max_ratio = stock
        .map(|v| msr::turbo_ratios(v).iter().copied().max().unwrap_or(0) as i32)
        .unwrap_or(0);
    // Гибриды (N100 и др.): 0x1AD может быть пуст — потолок берём из 0x771
    if max_ratio <= base_ratio {
        if let Ok(hc) = d.read_msr(msr::MSR_HWP_CAPABILITIES) {
            max_ratio = max_ratio.max((hc & 0xFF) as i32);
        }
    }
    if n100 {
        max_ratio = 34;
    }
    let max_ratio = max_ratio.max(base_ratio);
    let r: [u32; 8] = stock.map(msr::turbo_ratios).unwrap_or([max_ratio as u32; 8]);
    ui.set_ratio_1(r[0] as i32);
    ui.set_ratio_2(r[1] as i32);
    ui.set_ratio_3(r[2] as i32);
    ui.set_ratio_4(r[3] as i32);
    ui.set_ratio_5(r[4] as i32);
    ui.set_ratio_6(r[5] as i32);
    ui.set_ratio_7(r[6] as i32);
    ui.set_ratio_8(r[7] as i32);
    // Предел частоты: диапазон [база..заводской максимум]
    ui.set_max_ratio(max_ratio);
    ui.set_base_ratio(base_ratio);
    ui.set_freq_cap(max_ratio as f32);
    ui.set_base_ghz(base_mhz_val as f32 / 1000.0);
    ui.set_max_ghz(max_ratio as f32 / 10.0);

    // HWP 0x774: проба «чтение + запись того же значения». Подписанный модуль
    // IntelMSR 0x774 пока не пропускает — слой молчит, всё идёт через 0x1AD;
    // при доступном регистре каскад 0x1AD→0x774 включается сам (N100 и др.).
    let hwp = msr::on_cpu(0, || {
        d.read_msr(msr::MSR_HWP_REQUEST)
            .ok()
            .filter(|&v| d.write_msr(msr::MSR_HWP_REQUEST, v).is_ok())
    });
    *state.hwp_stock.lock().unwrap() = hwp;
    ui.set_hwp_available(hwp.is_some());
    if let Some(v) = hwp {
        ui.set_epp_value(msr::hwp_epp(v) as i32);
    }

    // Температурный предохранитель: текущий TCC offset (0x1A2 биты 29:24)
    ui.set_tj_max_c(tjmax as i32);
    if let Ok(v) = d.read_msr(msr::MSR_TEMPERATURE_TARGET) {
        ui.set_tcc_locked(msr::tcc_locked(v));
        let off = msr::tcc_offset(v) as i32;
        ui.set_max_temp_c((tjmax as i32 - off).clamp(40, tjmax as i32));
    }

    // FIVR (0x150): проба — чтение текущего смещения Core и запись того же
    // значения (no-op). Запись не подтвердилась — андервольт закрыт BIOS.
    let fivr: Result<i32, String> = msr::on_cpu(0, || {
        let cur = msr::oc_read_offset(d, msr::OC_DOMAIN_CORE)?;
        msr::oc_write_offset(d, msr::OC_DOMAIN_CORE, cur)?;
        Ok(cur)
    });
    match fivr {
        Ok(cur) => {
            state.fivr_unlocked.store(true, Ordering::Relaxed);
            ui.set_fivr_unlocked(true);
            ui.set_voltage_offset_mv(cur);
        }
        Err(_) => {
            ui.set_fivr_unlocked(false);
        }
    }

    // BD PROCHOT (0x1FC): проба «чтение + no-op запись». Подписанный модуль
    // IntelMSR 2.2.0 его не пропускает (ни чтение, ни запись) — переключатель
    // появляется сам, если регистр открыт (иная версия модуля / unrestricted).
    let bd: Result<bool, String> = msr::on_cpu(0, || {
        let cur = d.read_msr(msr::MSR_POWER_CTL)?;
        d.write_msr(msr::MSR_POWER_CTL, cur)?;
        Ok(d.read_msr(msr::MSR_POWER_CTL)? == cur)
    });
    match bd {
        Ok(true) => {
            state.bd_prochot_unlocked.store(true, Ordering::Relaxed);
            ui.set_bd_supported(true);
        }
        _ => ui.set_bd_supported(false),
    }

    // Зона разгона: принимает ли 0x1AD запись (no-op запись заводского значения)?
    // Если да — редактор открывает +400 МГц сверх заводского максимума.
    let oc: Result<bool, String> = msr::on_cpu(0, || {
        let cur = d.read_msr(msr::MSR_TURBO_RATIO_LIMIT)?;
        d.write_msr(msr::MSR_TURBO_RATIO_LIMIT, cur)?;
        Ok(d.read_msr(msr::MSR_TURBO_RATIO_LIMIT)? == cur)
    });
    let oc_ok = !n100 && oc.unwrap_or(false);
    ui.set_oc_unlocked(oc_ok);
    ui.set_slider_max_ghz(max_ratio as f32 / 10.0 + if oc_ok { 0.4 } else { 0.0 });

    ui.set_limits_line(SharedString::from(read_limits_line(d)));
}

fn amd_tdp(value: Option<f32>, mobile: bool) -> u32 {
    if mobile {
        // Нижняя граница 3 Вт: у слабых APU STAPM 4.5–5 Вт (Dali, Athlon 3015e) —
        // фильтр от 15 Вт подменял их заводу на 45 Вт с чужими пресетами
        value.filter(|v| (3.0..=65.0).contains(v)).unwrap_or(45.0).round() as u32
    } else {
        value.filter(|v| (5.0..=350.0).contains(v)).unwrap_or(0.0).round() as u32
    }
}

/// Базовая линия AMD: шкала ватт по классу, «заводской TDP» из STAPM-лимита
/// PM Table, фиктивный TjMax (Tctl — абсолютная температура), флаги.
fn apply_amd_baseline(ui: &MainWindow, state: &Arc<control::AppState>, b: &dyn CpuBackend) {
    let caps = b.caps();

    let base = b.base_mhz(state);
    *state.base_mhz.lock().unwrap() = base;
    ui.set_turbo_supported(caps.freq_cap_supported);
    ui.set_base_mhz(base as i32);
    if base > 0 {
        ui.set_base_freq_label(SharedString::from(format!("база {:.1} ГГц", base as f64 / 1000.0)));
        ui.set_base_ghz(base as f32 / 1000.0);
    }

    let mobile = backend::mobile_amd(std::arch::x86_64::__cpuid(1).eax) || caps.limits_supported;
    let measured = b.as_amd().and_then(|amd| amd.stapm_limit());
    let tdp = amd_tdp(measured, mobile);
    // Шкала ватт: слабые APU (Athlon/Dali, 4.5–18 Вт) — от 5 Вт, остальные
    // мобильные — 10–65, десктоп — 25–170. До 0.2.10 минимум 10 Вт съедал
    // «Тихий» слабых APU клампом.
    let (min_w, max_w) = if !mobile {
        (25.0, 170.0)
    } else if tdp > 0 && tdp <= 18 {
        (5.0, 65.0)
    } else {
        (10.0, 65.0)
    };
    ui.set_nano_class(min_w == 5.0);
    ui.set_min_watts(min_w);
    ui.set_max_watts(max_w);
    *state.stock_tdp.lock().unwrap() = tdp;
    ui.set_stock_tdp(tdp as i32);
    ui.set_pl1_watts(tdp as f32);
    ui.set_pl2_watts((tdp as f32 * 1.25).min(max_w));
    ui.set_max_temp_c(95);
    // На AMD Tctl — абсолютная температура; tjmax не участвует
    *state.tjmax.lock().unwrap() = 95;
    ui.set_tj_max_c(95);
    ui.set_tcc_locked(false);
    ui.set_hwp_available(false);
    ui.set_fivr_unlocked(false);
    ui.set_oc_unlocked(false);
    // Множители не управляются — держим нейтральные значения для UI
    let r = (base / 100).max(1) as i32;
    ui.set_base_ratio(r);
    // Верхняя точка шкалы Windows снимает ограничение, это не обещание разгона.
    ui.set_max_ratio(60);
    ui.set_max_ghz(6.0);
    ui.set_slider_max_ghz(6.0);
    ui.set_freq_cap(60.0);
    for i in 1..=8 {
        match i {
            1 => ui.set_ratio_1(r),
            2 => ui.set_ratio_2(r),
            3 => ui.set_ratio_3(r),
            4 => ui.set_ratio_4(r),
            5 => ui.set_ratio_5(r),
            6 => ui.set_ratio_6(r),
            7 => ui.set_ratio_7(r),
            _ => ui.set_ratio_8(r),
        }
    }
}

/// Сигнатура CPU (CPUID leaf 1 EAX) — в config.cpu_signature.
fn cpu_signature() -> String {
    let r = std::arch::x86_64::__cpuid(1);
    format!("{:08X}", r.eax)
}

/// Конфиг с другого вендора к железу не применяем: config.json → config.json.bak,
/// настройки и пресеты создаются заново под текущий CPU.
fn migrate_config_vendor(state: &Arc<control::AppState>, vendor: driver::Vendor) -> Option<String> {
    let v = match vendor {
        driver::Vendor::Intel => "intel",
        driver::Vendor::Amd => "amd",
    };
    let sig = cpu_signature();
    {
        let mut s = state.settings.lock().unwrap();
        if s.vendor.is_empty() {
            // первый запуск 0.2.0 — просто помечаем вендора
            s.vendor = v.into();
            s.cpu_signature = sig;
            let saved = s.clone();
            drop(s);
            config::save(&saved);
            return None;
        }
        if s.vendor == v {
            return None;
        }
    }
    let p = config::config_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::rename(&p, dir.join("config.json.bak"));
    }
    let mut fresh = control::Settings::default();
    fresh.vendor = v.into();
    fresh.cpu_signature = sig;
    config::save(&fresh);
    *state.settings.lock().unwrap() = fresh;
    Some(format!(
        "config.json был от другого вендора — сохранён как config.json.bak, пресеты созданы заново для {}",
        v
    ))
}

/// Строка текущих лимитов мощности для «Дополнительно».
fn read_limits_line(d: &driver::Driver) -> String {
    if let Ok(u) = d.read_msr(msr::MSR_RAPL_POWER_UNIT) {
        let unit = msr::power_unit(u);
        if let Ok(v) = d.read_msr(msr::MSR_PKG_POWER_LIMIT) {
            let (pl1, pl2, locked) = msr::parse_pkg_power_limit(v, unit);
            let tdp = d
                .read_msr(msr::MSR_PKG_POWER_INFO)
                .map(|i| (i & 0x7FFF) as f64 * unit)
                .unwrap_or(0.0);
            return format!(
                "Сейчас: PL1 {:.0} Вт · PL2 {:.0} Вт · TDP {:.0} Вт · лимиты {}",
                pl1,
                pl2,
                tdp,
                if locked { "залочены BIOS" } else { "не залочены" }
            );
        }
    }
    "Сейчас: чтение лимитов не удалось".into()
}

fn apply_config_to_ui(ui: &MainWindow, state: &Arc<control::AppState>) {
    let s = state.settings.lock().unwrap().clone();
    if let Some(off) = s.turbo_off {
        ui.set_disable_turbo(off);
    }
    ui.set_manage_ratios(s.turbo_ratios.is_some());
    if let Some(r) = s.turbo_ratios {
        ui.set_ratio_1(r[0] as i32);
        ui.set_ratio_2(r[1] as i32);
        ui.set_ratio_3(r[2] as i32);
        ui.set_ratio_4(r[3] as i32);
        ui.set_ratio_5(r[4] as i32);
        ui.set_ratio_6(r[5] as i32);
        ui.set_ratio_7(r[6] as i32);
        ui.set_ratio_8(r[7] as i32);
    }
    // Ползунок предела частоты: из сохранённых настроек или заводской максимум
    {
        let base_ratio = (*state.base_mhz.lock().unwrap() / 100).max(1) as i32;
        let max_ratio = ui.get_max_ratio().max(base_ratio);
        ui.set_freq_cap(if s.turbo_off == Some(true) {
            base_ratio as f32
        } else if let Some(r) = s.turbo_ratios {
            (*r.iter().max().unwrap_or(&(max_ratio as u8))) as f32
        } else {
            max_ratio as f32
        });
    }
    if let Some(off) = s.tcc_offset.filter(|_| !ui.get_is_amd()) {
        ui.set_max_temp_c(ui.get_tj_max_c().saturating_sub(off as i32));
    }
    if ui.get_bd_supported() {
        ui.set_bd_prochot_off(s.bd_prochot_off.unwrap_or(false));
    }
    if let Some(temp) = s.tctl_target.filter(|_| ui.get_is_amd()) {
        ui.set_max_temp_c(temp.clamp(70, 95) as i32);
    }
    if let Some(v) = s.pl1 {
        ui.set_pl1_watts((v as f32).max(ui.get_min_watts()));
    }
    if let Some(v) = s.pl2 {
        ui.set_pl2_watts(v as f32);
    }
    ui.set_pl_managed(s.pl1.is_some() || s.pl2.is_some());
    ui.set_keep_alive(s.keep_alive);
    control::set_keep_alive(state, s.keep_alive);
    ui.set_close_to_tray(s.close_to_tray);
    ui.set_active_preset(s.active_preset.unwrap_or(-1));
    ui.set_autostart(autostart::is_enabled());

    let managed = s.turbo_off.is_some() || s.turbo_ratios.is_some() || s.pl1.is_some() || s.pl2.is_some();
    if managed {
        apply_and_save(ui, state, "");
    }
}

/// Собрать Settings с текущих свойств UI. tjmax — для пересчёта потолка
/// температуры в TCC offset.
fn collect_settings(ui: &MainWindow, tjmax: u32) -> control::Settings {
    control::Settings {
        turbo_off: Some(ui.get_disable_turbo()),
        turbo_ratios: ui.get_manage_ratios().then(|| [
            ui.get_ratio_1() as u8,
            ui.get_ratio_2() as u8,
            ui.get_ratio_3() as u8,
            ui.get_ratio_4() as u8,
            ui.get_ratio_5() as u8,
            ui.get_ratio_6() as u8,
            ui.get_ratio_7() as u8,
            ui.get_ratio_8() as u8,
        ]),
        pl1: ui.get_pl_managed().then(|| ui.get_pl1_watts() as f64),
        pl2: ui.get_pl_managed().then(|| ui.get_pl2_watts() as f64),
        presets: Vec::new(), // подставляются в apply_and_save из state
        epp: None,           // ставится в apply_and_save (только при доступном HWP)
        voltage_offset_mv: ui.get_fivr_unlocked().then(|| ui.get_voltage_offset_mv().clamp(-120, 50) as i16),
        // Intel: TCC offset = TjMax − потолок; AMD: абсолютный Tctl Limit — дальше
        tcc_offset: (!ui.get_is_amd() && !ui.get_tcc_locked()).then(|| {
            let target = ui.get_max_temp_c().clamp(60, tjmax as i32) as u32;
            tjmax.saturating_sub(target).min(63) as u8
        }),
        bd_prochot_off: (!ui.get_is_amd() && ui.get_bd_supported())
            .then(|| ui.get_bd_prochot_off()),
        tctl_target: ui.get_is_amd().then(|| ui.get_max_temp_c().clamp(70, 110) as u8),
        // вендор/сигнатура не зависят от UI — apply_and_save переносит их из state
        vendor: String::new(),
        cpu_signature: String::new(),
        keep_alive: ui.get_keep_alive(),
        close_to_tray: ui.get_close_to_tray(),
        active_preset: Some(ui.get_active_preset()),
    }
}

/// Применить настройки UI к железу и сохранить конфиг.
fn apply_and_save(ui: &MainWindow, state: &Arc<control::AppState>, note: &str) {
    let tjmax = *state.tjmax.lock().unwrap();
    if ui.get_pl_managed() && (ui.get_is_amd() || ui.get_nano_class()) {
        let max = ui.get_max_watts();
        let pl1 = ui.get_pl1_watts().clamp(ui.get_min_watts(), max);
        ui.set_pl1_watts(pl1);
        ui.set_pl2_watts(ui.get_pl2_watts().clamp(pl1, if ui.get_is_amd() { max } else { max * 1.25 }));
    }
    let mut s = collect_settings(ui, tjmax);
    // Профили/вендор не зависят от свойств UI — переносим из state; EPP — только при HWP
    {
        let cur = state.settings.lock().unwrap();
        s.presets = cur.presets.clone();
        s.vendor = cur.vendor.clone();
        s.cpu_signature = cur.cpu_signature.clone();
    }
    s.epp = state.hwp_stock.lock().unwrap().is_some().then(|| ui.get_epp_value() as u8);
    control::set_keep_alive(state, s.keep_alive);
    let mut lines = Vec::new();
    let driver = state.driver.lock().unwrap();
    power::force_next();
    if let Some(d) = driver.as_ref() {
        // Та же сериализация, что у watchdog (control::lock_apply): без неё
        // watchdog со старым клоном настроек откатывал бы свежие значения UI
        let _apply_guard = control::lock_apply();
        match state.backend.get() {
            Some(b) => b.apply(d, &s, state, &mut |m| lines.push(m)),
            None => {
                let stock = *state.stock_ratios.lock().unwrap();
                let hwp = *state.hwp_stock.lock().unwrap();
                let fivr = state.fivr_unlocked.load(Ordering::Relaxed);
                let bd = state.bd_prochot_unlocked.load(Ordering::Relaxed);
                let base_ratio = (*state.base_mhz.lock().unwrap() / 100) as u8;
                control::apply(d, &s, stock, base_ratio, hwp, fivr, bd, tjmax, &mut |m| lines.push(m));
            }
        }
        // Строка RAPL-лимитов имеет смысл только на Intel
        if !ui.get_is_amd() {
            ui.set_limits_line(SharedString::from(read_limits_line(d)));
        }
    }
    config::save(&s);
    *state.settings.lock().unwrap() = s;
    // Уровень статуса — по самому тяжёлому маркеру применения (OK/WARN/FAIL)
    let mut level = 0;
    let parts = lines
        .into_iter()
        .map(|l| {
            let (lv, t) = status_level(&l);
            if lv > level {
                level = lv;
            }
            if lv > 0 { format!("● {t}") } else { l }
        })
        .collect::<Vec<_>>()
        .join("; ");
    let mut text = parts;
    if !note.is_empty() {
        text = format!("{note}; {text}");
    }
    ui.set_status(SharedString::from(text));
    ui.set_status_level(level);
}

// --- Обновление (по мотивам RustShoter): сеть в фоне, ответ — полоской в окне ---

static UPDATE_BUSY: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Ссылка на exe нового релиза, ждущая кнопки «Обновить» (event-loop поток).
    static UPDATE_PENDING: RefCell<Option<String>> = RefCell::new(None);
}

static TRAY_HANDLE: OnceLock<tray::TrayHandle> = OnceLock::new();

/// Полный выход: снять power-кап, убрать иконку трея, убить процесс.
/// quit_event_loop не гарантирует смерть процесса — даёт дубли в трее.
fn exit_app() {
    // Предохранитель: жалоба 18.12 — старая копия зависла намертво на пути к
    // выходу (поток застрял в драйвере, даже TerminateProcess не взял).
    // Через 8 с процесс умирает принудительно, что бы ни зависло: восстановление
    // питания и трей занимают доли секунды, зомби-окна больше не остаются.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(8));
        std::process::exit(1);
    });
    power::reset_on_exit();
    if let Some(h) = TRAY_HANDLE.get() {
        h.quit();
        std::thread::sleep(Duration::from_millis(150));
    }
    std::process::exit(0);
}

/// Проверка обновлений: `manual` — отвечаем и «у вас последняя», и ошибкой сети.
fn update_check(ui: &MainWindow, manual: bool) {
    if UPDATE_BUSY.swap(true, Ordering::Relaxed) { return; }
    if manual {
        // ручная проверка — только в диалоге «О программе»: баннер окна
        // показываем лишь когда есть реальное обновление/загрузка/ошибка
        ui.set_update_status(SharedString::from("checking"));
        ui.set_update_message(SharedString::from("Проверяю обновления…"));
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let r = updater::latest();
        let _ = slint::invoke_from_event_loop(move || {
            UPDATE_BUSY.store(false, Ordering::Relaxed);
            let Some(ui) = weak.upgrade() else { return };
            let cur = env!("CARGO_PKG_VERSION");
            let rel = match r {
                Ok(Some(rel)) if updater::is_newer(&rel.version, cur) => rel,
                Ok(_) => {
                    ui.set_update_state(0);
                    ui.set_update_status(SharedString::from("latest"));
                    ui.set_update_message(SharedString::from(format!("У вас последняя версия ({cur})")));
                    return;
                }
                Err(e) => {
                    ui.set_update_state(0);
                    ui.set_update_status(SharedString::from("error"));
                    ui.set_update_message(SharedString::from(format!("Не удалось проверить обновления: {e}")));
                    return;
                }
            };
            let Some(url) = rel.exe_url else {
                ui.set_update_status(SharedString::from("error"));
                ui.set_update_message(SharedString::from(format!(
                    "Доступна версия {}, но в релизе нет exe — скачайте со страницы GitHub",
                    rel.version
                )));
                return;
            };
            ui.set_update_state(1);
            ui.set_update_text(SharedString::from(format!("Доступна версия {} (у вас {cur})", rel.version)));
            ui.set_update_status(SharedString::from("available"));
            ui.set_update_message(SharedString::from(format!("Доступна версия {} — нажмите «Обновить»", rel.version)));
            // Старт с --minimized (автозапуск/вход в RDP): окно не выскакивает
            // само при каждом входе — баннер виден при первом открытии окна
            if !START_MINIMIZED.load(Ordering::Relaxed) {
                let _ = ui.show();
            }
            UPDATE_PENDING.with(|p| *p.borrow_mut() = Some(url));
        });
    });
}

/// «Обновить»: скачать со шкалой, подменить exe, запустить новую копию и выйти.
fn update_install(ui: &MainWindow) {
    let Some(url) = UPDATE_PENDING.with(|p| p.borrow_mut().take()) else { return };
    if UPDATE_BUSY.swap(true, Ordering::Relaxed) { return; }
    // Обновляем УСТАНОВЛЕННУЮ копию (%LOCALAPPDATA%\RustyThrottle) — она создаётся
    // при каждом старте, и на неё указывает автозапуск. Свап exe, с которого
    // запущены (флешка/NAS), не нужен и на съёмном носителе не сработает.
    let exe = {
        let installed = autostart::installed_exe();
        if installed.exists() {
            installed
        } else {
            match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => {
                    ui.set_update_state(3);
                    ui.set_update_text(SharedString::from(format!("Не обновилось: не знаю свой exe ({e})")));
                    return;
                }
            }
        }
    };
    ui.set_update_state(2);
    ui.set_update_text(SharedString::from("Скачиваю обновление…"));
    ui.set_update_progress(0.0);
    // диалог «О программе» показывает ход, если открыт
    ui.set_update_status(SharedString::from("checking"));
    ui.set_update_message(SharedString::from("Скачиваю обновление…"));
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let mut shown = u64::MAX;
        let r = updater::https_get(&url, |done, total| {
            // в окно — только когда сменился процент (или мегабайт, если размер неизвестен)
            let step = if total > 0 { done * 100 / total } else { done >> 20 };
            if step == shown { return; }
            shown = step;
            let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
            let text = if total > 0 {
                format!("Скачиваю обновление… {step}% ({:.1} из {:.1} МБ)", mb(done), mb(total))
            } else {
                format!("Скачиваю обновление… {:.1} МБ", mb(done))
            };
            let frac = (total > 0).then(|| done as f32 / total as f32);
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_update_text(SharedString::from(text));
                    if let Some(f) = frac {
                        ui.set_update_progress(f);
                    }
                }
            });
        })
        .and_then(|b| updater::swap_in(&exe, &b));
        let _ = slint::invoke_from_event_loop(move || {
            UPDATE_BUSY.store(false, Ordering::Relaxed);
            let Some(ui) = weak.upgrade() else { return };
            match r {
                Ok(()) => {
                    // новая копия стартует (UAC покажет сама), эта уходит целиком
                    ui.set_update_state(0);
                    ui.set_update_status(SharedString::from(""));
                    ui.set_update_message(SharedString::from(""));
                    // Хвост обновления (запуск новой копии + выход) уходит в ФОН:
                    // жалоба 18.12 — старая копия зависала намертво на пути к
                    // выходу (поток застрял в драйвере, TerminateProcess не брал).
                    // UI-поток возвращается в цикл событий сразу; предохранитель
                    // в exit_app добивает процесс, если что-то на пути зависло.
                    let weak_bg = weak.clone();
                    std::thread::spawn(move || {
                        // Способ рестарта: повышенный процесс спавнит наследником —
                        // токен и сессия сохраняются (задача с HighestAvailable
                        // обычному юзеру повышения не даёт, и exe с
                        // requireAdministrator в его сессии не стартует).
                        // Неповышенный апдейтер — через задачу планировщика, с
                        // ПРОВЕРКОЙ кода выхода (spawn ловил только старт schtasks,
                        // а не результат — программа умирала «в никуда»).
                        let launched = if is_elevated() {
                            std::process::Command::new(&exe)
                                .args(["--minimized", "--after-update"])
                                .spawn()
                                .map(|_| ())
                                .map_err(|e| e.to_string())
                        } else {
                            use std::os::windows::process::CommandExt;
                            std::process::Command::new("schtasks")
                                .args(["/Run", "/TN", "RustyThrottle"])
                                .creation_flags(0x08000000) // CREATE_NO_WINDOW
                                .output()
                                .map_err(|e| e.to_string())
                                .and_then(|o| {
                                    if o.status.success() {
                                        Ok(())
                                    } else {
                                        Err(format!(
                                            "schtasks /Run вернул код {} — задача может быть выключена или недоступна",
                                            o.status.code().unwrap_or(-1)
                                        ))
                                    }
                                })
                        };
                        match launched {
                            Ok(_) => {
                                autostart::diag_log(&format!(
                                    "update: новая копия поднята ({})",
                                    if is_elevated() { "прямой спавн" } else { "задача \\RustyThrottle" }
                                ));
                                // мьютекс отпускаем ТОЛЬКО после подтверждённого
                                // запуска — при неудаче остаёмся живым экземпляром
                                release_instance_mutex();
                                exit_app();
                            }
                            Err(e) => {
                                autostart::diag_log(&format!(
                                    "update: рестарт не удался, остаюсь в старой копии: {e}"
                                ));
                                let _ = slint::invoke_from_event_loop(move || {
                                    let Some(ui) = weak_bg.upgrade() else { return };
                                    ui.set_update_state(3);
                                    let msg = format!("Не удалось запустить обновлённую версию: {e}");
                                    ui.set_update_text(msg.clone().into());
                                    ui.set_update_status(SharedString::from("error"));
                                    ui.set_update_message(SharedString::from(msg));
                                });
                            }
                        }
                    });
                }
                Err(e) => {
                    ui.set_update_state(3);
                    ui.set_update_text(SharedString::from(format!("Не обновилось: {e}")));
                    ui.set_update_status(SharedString::from("error"));
                    ui.set_update_message(SharedString::from(format!("Не обновилось: {e}")));
                }
            }
        });
    });
}

fn open_github() {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd")
        .args(["/c", "start", "", updater::PAGE])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .spawn();
}

fn wire_update(ui: &MainWindow) {
    {
        let weak = ui.as_weak();
        ui.on_update_install(move || {
            if let Some(ui) = weak.upgrade() {
                update_install(&ui);
            }
        });
    }
    ui.on_update_open_page(move || {
        open_github();
    });
    // «О программе»: ручная проверка обновлений и ссылка на GitHub
    {
        let weak = ui.as_weak();
        ui.on_about_check_updates(move || {
            if let Some(ui) = weak.upgrade() {
                update_check(&ui, true);
            }
        });
    }
    ui.on_about_open_github(move || {
        open_github();
    });
}

fn wire_callbacks(ui: &MainWindow, state: &Arc<control::AppState>) {
    // Крестик: сворачивать в трей или закрывать — по настройке.
    {
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            let to_tray = weak.upgrade().map(|w| w.get_close_to_tray()).unwrap_or(true);
            if to_tray {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
                CloseRequestResponse::KeepWindowShown
            } else {
                // полный выход: раньше просто скрывали окно — процесс висел в трее,
                // и при повторном запуске получался дубль
                exit_app();
                CloseRequestResponse::HideWindow
            }
        });
    }

    // Любое изменение настроек
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_apply_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Групповая смена множителей (ползунок частоты): применяем один раз в конце
            if ui.get_batch_applying() {
                return;
            }
            apply_and_save(&ui, &st, "");
        });
    }

    // Пресет: значения из config.json (presets[i]) выставляет apply_preset
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_select_preset(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            apply_preset(&ui, &st, i);
        });
    }

    // Редактор профиля: открыть / отменить / сбросить / сохранить
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_edit_preset(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let p = st.settings.lock().unwrap().presets.get(i as usize).cloned();
            if let Some(p) = p {
                ui.set_editor_index(i);
                ui.set_editor_name(p.name.clone().into());
                ui.set_editor_accent(p.accent as i32);
                ui.set_editor_turbo(p.turbo_mode as i32);
                // Турбо выключен — в редакторе показываем базу, а не сохранённый 0
                ui.set_editor_max_freq(if p.turbo_mode == 0 || p.max_freq_ghz <= 0.0 { ui.get_base_ghz() } else { p.max_freq_ghz });
                ui.set_editor_pl1(p.pl1);
                ui.set_editor_pl2(p.pl2);
                ui.set_editor_link(p.link_pl2);
                ui.set_editor_epp(p.epp_mode as i32);
                ui.set_editor_voltage(p.voltage_offset_mv.unwrap_or(0) as f32);
                ui.set_editor_max_temp(p.max_temp_c.unwrap_or(95) as f32);
                ui.set_show_editor(true);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_editor_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_editor(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_editor_reset(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let idx = i as usize;
            let max_r = ui.get_max_ratio().max(ui.get_base_ratio());
            let defs = if ui.get_is_amd() {
                hardware_presets_amd(*st.stock_tdp.lock().unwrap())
            } else { hardware_presets(
                *st.stock_tdp.lock().unwrap(),
                *st.base_mhz.lock().unwrap(),
                max_r,
            ) };
            let Some(p) = defs.get(idx).cloned() else { return };
            let name = p.name.clone();
            {
                let mut s = st.settings.lock().unwrap();
                if idx < s.presets.len() {
                    s.presets[idx] = p.clone();
                }
            }
            let saved = st.settings.lock().unwrap().clone();
            config::save(&saved);
            load_preset_props(&ui, &st);
            sync_popup_props(&st);
            ui.set_editor_name(p.name.clone().into());
            ui.set_editor_accent(p.accent as i32);
            ui.set_editor_turbo(p.turbo_mode as i32);
            ui.set_editor_max_freq(if p.max_freq_ghz <= 0.0 { ui.get_base_ghz() } else { p.max_freq_ghz });
            ui.set_editor_pl1(p.pl1);
            ui.set_editor_pl2(p.pl2);
            ui.set_editor_link(p.link_pl2);
            ui.set_editor_epp(p.epp_mode as i32);
            ui.set_editor_voltage(p.voltage_offset_mv.unwrap_or(0) as f32);
            ui.set_editor_max_temp(p.max_temp_c.unwrap_or(95) as f32);
            ui.set_status(SharedString::from(format!(
                "Профиль «{name}» сброшен к заводским значениям"
            )));
        });
    }
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_editor_save(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let idx = i as usize;
            let mut name = ui.get_editor_name().trim().to_string();
            if name.is_empty() {
                // пустое имя не сохраняем — оставляем прежнее
                name = st
                    .settings
                    .lock()
                    .unwrap()
                    .presets
                    .get(idx)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
            }
            let p = control::PresetConfig {
                name,
                accent: ui.get_editor_accent().clamp(0, 3) as u8,
                turbo_mode: ui.get_editor_turbo().clamp(0, 2) as u8,
                max_freq_ghz: ui.get_editor_max_freq(),
                pl1: ui.get_editor_pl1(),
                pl2: ui.get_editor_pl2(),
                link_pl2: ui.get_editor_link(),
                epp_mode: ui.get_editor_epp().clamp(0, 2) as u8,
                voltage_offset_mv: (!ui.get_is_amd())
                    .then(|| ui.get_editor_voltage().round().clamp(-120.0, 50.0) as i16),
                max_temp_c: {
                    let tj = *st.tjmax.lock().unwrap() as f32;
                    Some(ui.get_editor_max_temp().round().clamp(60.0, tj) as u8)
                },
                bd_prochot_off: (!ui.get_is_amd() && ui.get_bd_supported())
                    .then(|| ui.get_bd_prochot_off()),
            };
            {
                let mut s = st.settings.lock().unwrap();
                if idx < s.presets.len() {
                    s.presets[idx] = p;
                }
            }
            let saved = st.settings.lock().unwrap().clone();
            config::save(&saved);
            ui.set_show_editor(false);
            load_preset_props(&ui, &st);
            sync_popup_props(&st);
            apply_preset(&ui, &st, i);
        });
    }

    // Автозапуск с Windows: задача всегда на установленную копию.
    // schtasks/PowerShell уходят в фон: тумблер в Slint-колбэке больше не
    // замирает на время работы дочерних процессов.
    {
        let weak = ui.as_weak();
        let st = state.clone();
        ui.on_toggle_autostart(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            let weak_bg = ui.as_weak();
            let st_bg = st.clone();
            std::thread::spawn(move || {
                let res = if on {
                    // Повышение стандартному юзеру при входе запросит сам
                    // неповышенный экземпляр — Startup-ярлык не требуется.
                    autostart::enable()
                } else {
                    let r = autostart::disable();
                    if r.is_ok() {
                        if let Some(u) = interactive_user() {
                            autostart::disable_user_startup(&u);
                        }
                    }
                    r
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_bg.upgrade() else { return };
                    match res {
                        Ok(_) => {
                            ui.set_status(SharedString::from(if on {
                                format!(
                                    "Автозапуск с Windows включён: {} (свернуто в трей)",
                                    autostart::installed_exe().display()
                                )
                            } else {
                                "Автозапуск с Windows отключён".to_string()
                            }));
                            let mut s = st_bg.settings.lock().unwrap().clone();
                            s.close_to_tray = ui.get_close_to_tray();
                            config::save(&s);
                        }
                        Err(e) => {
                            ui.set_autostart(false);
                            ui.set_status(SharedString::from(format!("Автозапуск: {e}")));
                        }
                    }
                });
            });
        });
    }
}

// --- Попап трея ---------------------------------------------------------------
// Хендлы slint не Send/Sync — состояние живёт в thread_local event-loop потока:
// все касания (tray-callback через upgrade_in_event_loop, колбэки slint, proc
// подкласса окна) выполняются на том же потоке.

thread_local! {
    static POPUP: RefCell<Option<PopupState>> = RefCell::new(None);
}

struct PopupState {
    win: TrayPopupWindow,
    hwnd: isize,
    opened_at: Instant,
    /// Момент последнего скрытия: только что скрытый попап не переоткрываем
    /// (кнопку мыши от того же клика мы можем увидеть в опросе позже).
    hidden_at: Option<Instant>,
    // Страховка к LL-хуку (40 мс): закрытие по зажатой кнопке вне окна / Esc.
    focus_timer: slint::Timer,
}

const POPUP_GRACE: Duration = Duration::from_millis(250);
static OUTSIDE_CLICK: AtomicBool = AtomicBool::new(false);

/// Хук мыши установлен, пока попап виден (0 — нет).
static MOUSE_HOOK: AtomicIsize = AtomicIsize::new(0);

fn native_hwnd(window: &slint::Window) -> isize {
    let handle = window.window_handle();
    match handle.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

fn pt_in_window(pt: POINT, hwnd: isize) -> bool {
    if hwnd == 0 {
        return true;
    }
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(HWND(hwnd as *mut core::ffi::c_void), &mut rect).is_err() {
            return true;
        }
        pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom
    }
}

// Короткий клик между тиками опроса. Не вызываем Slint из Win32-хука:
// при show/hide Windows может войти сюда повторно с занятым RefCell.
unsafe extern "system" fn mouse_hook_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> windows::Win32::Foundation::LRESULT {
    if ncode >= 0 {
        record_click(wparam.0 as u32, (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt);
    }
    CallNextHookEx(None, ncode, wparam, lparam)
}

fn record_click(message: u32, pt: POINT) {
    if matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
        let _ = POPUP.try_with(|p| {
            if let Ok(state) = p.try_borrow() {
                if let Some(s) = state.as_ref() {
                    if s.opened_at.elapsed() >= POPUP_GRACE && !pt_in_window(pt, s.hwnd) {
                        OUTSIDE_CLICK.store(true, Ordering::Relaxed);
                    }
                }
            }
        });
    }
}

/// Скрыть попап и прекратить наблюдение за мышью до следующего открытия.
fn hide_popup() {
    let hook = MOUSE_HOOK.swap(0, Ordering::SeqCst);
    if hook != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as *mut core::ffi::c_void));
        }
    }
    POPUP.with(|p| {
        if let Some(state) = p.borrow_mut().as_mut() {
            let _ = state.win.hide();
            state.focus_timer.stop();
            state.hidden_at = Some(Instant::now());
        }
    });
}

fn apply_titlebar_icon(ui: &MainWindow) {
    let raw = native_hwnd(ui.window());
    if raw == 0 { return; }
    let hwnd = HWND(raw as _);
    unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else { return };
        let sm = GetSystemMetrics(SM_CXSMICON).max(16);
        if let Ok(small) = LoadImageW(Some(HINSTANCE(hmod.0)), PCWSTR(1 as _), IMAGE_ICON, sm, sm, LR_DEFAULTCOLOR | windows::Win32::UI::WindowsAndMessaging::LR_SHARED) {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize)));
        }
        if let Ok(big) = LoadImageW(Some(HINSTANCE(hmod.0)), PCWSTR(1 as _), IMAGE_ICON, 32, 32, LR_DEFAULTCOLOR | windows::Win32::UI::WindowsAndMessaging::LR_SHARED) {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize)));
        }
    }
}

fn prime_popup(ui: &MainWindow, state: &Arc<control::AppState>) -> Result<(), String> {
    let win = TrayPopupWindow::new().map_err(|e| e.to_string())?;
    wire_popup(&win, ui, state);
    win.on_dismiss(hide_popup);
    win.window().on_close_requested(|| {
        hide_popup();
        CloseRequestResponse::HideWindow
    });
    // Прогрев вне экрана: кадр не показывается, зато рендер инициализирован
    win.window().set_position(slint::PhysicalPosition::new(-32000, -32000));
    let _ = win.show();
    let _ = win.hide();
    POPUP.with_borrow_mut(|p| {
        *p = Some(PopupState {
            win,
            hwnd: 0,
            opened_at: Instant::now(),
            hidden_at: None,
            focus_timer: slint::Timer::default(),
        });
    });
    Ok(())
}

/// Колбэки попапа (ставятся один раз при предсоздании окна).
fn wire_popup(win: &TrayPopupWindow, ui: &MainWindow, state: &Arc<control::AppState>) {
    {
        let weak = ui.as_weak();
        let st = state.clone();
        win.on_select_preset(move |i| {
            if let Some(ui) = weak.upgrade() {
                apply_preset(&ui, &st, i);
                POPUP.with_borrow_mut(|p| {
                    if let Some(state) = p.as_mut() {
                        state.win.set_active_preset(i);
                    }
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        win.on_open_main_window(move || {
            hide_popup();
            if let Some(ui) = weak.upgrade() {
                let _ = ui.show();
                apply_titlebar_icon(&ui);
            }
        });
    }
    win.on_quit_app(move || {
        exit_app();
    });
}

/// Открыть/закрыть попап у курсора трея (x, y — физические пиксели).
fn toggle_tray_popup(ui: &MainWindow, state: &Arc<control::AppState>, x: f64, y: f64) {
    // Клик по иконке при открытом попапе — закрываем; только что скрытый сами
    // (опрос увидел кнопку мыши) — не переоткрываем: это ещё тот же клик
    let (visible, recently_hidden) = POPUP.with_borrow(|p| {
        let s = p.as_ref();
        (
            s.map(|s| s.win.window().is_visible()).unwrap_or(false),
            s.and_then(|s| s.hidden_at)
                .map(|t| t.elapsed() < Duration::from_millis(350))
                .unwrap_or(false),
        )
    });
    if visible {
        hide_popup();
        return;
    }
    if recently_hidden {
        return;
    }
    // Обычный путь — окно уже предсоздано при старте; это fallback на случай сбоя
    if POPUP.with_borrow(|p| p.is_none()) {
        if let Err(e) = prime_popup(ui, state) {
            ui.set_status(SharedString::from(format!("Попап: {e}")));
            return;
        }
    }
    sync_popup_props(state);

    POPUP.with_borrow_mut(|p| {
        let Some(s) = p.as_mut() else { return };
        let win = &s.win;
        // Телеметрия — из кэша свойств главного окна, без обращения к драйверу
        win.set_temperature(ui.get_temperature());
        win.set_current_power(ui.get_current_power() as f32);
        win.set_current_freq(ui.get_current_freq());
        win.set_active_preset(ui.get_active_preset());

        // Позиция: над и левее курсора, с клампом в рабочую область монитора.
        // shortcut: масштаб берём от главного окна (на однопанельной машине совпадает)
        let scale = ui.window().scale_factor() as f64;
        let w = 260.0 * scale;
        let h = 292.0 * scale;
        let mut px = (x - w).round() as i32;
        let mut py = (y - h - 8.0 * scale).round() as i32;
        unsafe {
            let mut mi = MONITORINFO::default();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            let hmon = MonitorFromPoint(POINT { x: x as i32, y: y as i32 }, MONITOR_DEFAULTTONEAREST);
            if !hmon.is_invalid() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                px = px.max(mi.rcWork.left).min(mi.rcWork.right - w as i32);
                py = py.max(mi.rcWork.top).min(mi.rcWork.bottom - h as i32);
            }
        }
        win.window().set_position(slint::PhysicalPosition::new(px, py));
        if win.show().is_err() { return; }
        // После hide() backend может пересоздать HWND. Запрашиваем именно
        // показанное окно, не ищем его по заголовку до открытия.
        s.hwnd = native_hwnd(win.window());
        s.opened_at = Instant::now();
        OUTSIDE_CLICK.store(false, Ordering::Relaxed);
        unsafe {
            if s.hwnd != 0 {
                let hwnd = HWND(s.hwnd as _);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ((ex | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0) as isize);
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
            }
            let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
            if let Ok(h) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), module, 0) {
                MOUSE_HOOK.store(h.0 as isize, Ordering::SeqCst);
            }
        }
        // Страховка к хуку (подход EarTrumpet/FanControl): раз в 40 мс смотрим,
        // зажата ли ЛКМ/ПКМ прямо сейчас (старший бит GetAsyncKeyState), и если
        // с открытия прошло > 250 мс — это не наш клик по иконке — а курсор
        // вне окна, закрываем. Esc закрывает независимо от фокуса.
        s.focus_timer.start(slint::TimerMode::Repeated, Duration::from_millis(40), || {
            let close = POPUP.with_borrow_mut(|p| {
                p.as_mut().is_some_and(|s| {
                    if s.hwnd == 0 {
                        s.hwnd = native_hwnd(s.win.window());
                    }
                    if !s.win.window().is_visible() {
                        return false;
                    }
                    unsafe {
                        let down = |vk: i32| (GetAsyncKeyState(vk) as u16 & 0x8000) != 0;
                        if OUTSIDE_CLICK.swap(false, Ordering::Relaxed) || down(VK_ESCAPE.0 as i32) {
                            return true;
                        }
                        if !down(VK_LBUTTON.0 as i32) && !down(VK_RBUTTON.0 as i32) {
                            return false;
                        }
                        if s.opened_at.elapsed() < POPUP_GRACE {
                            return false;
                        }
                        let mut pt = POINT::default();
                        if GetCursorPos(&mut pt).is_err() {
                            return false;
                        }
                        !pt_in_window(pt, s.hwnd)
                    }
                })
            });
            if close {
                hide_popup();
            }
        });
    });
}

/// Пресет i (0..2): значения из config.json → свойства UI → применить и сохранить.
/// Чипы и попап трея оба ведут сюда; каскад 0x1AD→0x774 и PL считает control::apply.
fn apply_preset(ui: &MainWindow, state: &Arc<control::AppState>, i: i32) {
    let p = state.settings.lock().unwrap().presets.get(i as usize).cloned();
    let Some(p) = p else { return };
    ui.set_batch_applying(true);
    match p.turbo_mode {
        0 => {
            ui.set_disable_turbo(true);
            ui.set_manage_ratios(false);
            // Ползунок «Максимальная частота» следует за базой (турбо выключен)
            let base_ratio = (*state.base_mhz.lock().unwrap() / 100).max(1) as i32;
            ui.set_freq_cap(base_ratio as f32);
        }
        1 => {
            ui.set_disable_turbo(false);
            ui.set_manage_ratios(true);
            let base_ratio = (*state.base_mhz.lock().unwrap() / 100).max(1) as i32;
            let min = if ui.get_is_amd() || ui.get_nano_class() { 8 } else { base_ratio };
            let r = ((p.max_freq_ghz * 10.0).round() as i32).max(min);
            ui.set_ratio_1(r);
            ui.set_ratio_2(r);
            ui.set_ratio_3(r);
            ui.set_ratio_4(r);
            ui.set_ratio_5(r);
            ui.set_ratio_6(r);
            ui.set_ratio_7(r);
            ui.set_ratio_8(r);
            ui.set_freq_cap(r as f32);
        }
        _ => {
            ui.set_disable_turbo(false);
            ui.set_manage_ratios(false);
            // Пик без ограничений — ползунок возвращается к заводскому максимуму
            let base_ratio = (*state.base_mhz.lock().unwrap() / 100).max(1) as i32;
            ui.set_freq_cap(ui.get_max_ratio().max(base_ratio) as f32);
        }
    }
    ui.set_batch_applying(false);
    ui.set_active_preset(i);
    ui.set_pl1_watts(p.pl1.clamp(ui.get_min_watts(), ui.get_max_watts()));
    ui.set_pl2_watts(p.pl2.max(ui.get_pl1_watts()));
    ui.set_pl_managed(true);
    if ui.get_hwp_available() {
        ui.set_epp_value(control::epp_value(p.epp_mode) as i32);
    }
    if ui.get_fivr_unlocked() {
        if let Some(v) = p.voltage_offset_mv {
            ui.set_voltage_offset_mv(v.clamp(-120, 50) as i32);
        }
    }
    if !ui.get_tcc_locked() {
        if let Some(t) = p.max_temp_c {
            let tj = *state.tjmax.lock().unwrap() as i32;
            ui.set_max_temp_c((t as i32).clamp(60, tj));
        }
    }
    // BD PROCHOT: профиль задаёт явно (None — оставить как есть)
    if let Some(off) = p.bd_prochot_off {
        if ui.get_bd_supported() {
            ui.set_bd_prochot_off(off);
        }
    }
    apply_and_save(ui, state, &format!("Профиль «{}» применён", p.name));
}

/// Цвет акцента профиля (0 голубой, 1 изумруд, 2 янтарь, 3 коралл).
fn accent_color(i: u8) -> slint::Color {
    let (r, g, b) = match i {
        1 => (0x34, 0xD3, 0x99),
        2 => (0xFB, 0xBF, 0x24),
        3 => (0xF8, 0x71, 0x71),
        _ => (0x38, 0xBD, 0xF8),
    };
    slint::Color::from_rgb_u8(r, g, b)
}

/// Подпись чипа/попапа: ватты и смысл режима — из значений профиля, не формулы.
fn preset_subtitle(p: &control::PresetConfig) -> String {
    let tag = match p.turbo_mode {
        0 => "Без турбо".to_string(),
        1 => format!("до {:.1} ГГц", p.max_freq_ghz),
        _ => "Максимум".to_string(),
    };
    // диапазон PL1–PL2: у «Турбо» постоянный лимит ниже, чем у «Баланса»,
    // но пик выше — без диапазона это выглядело как «Турбо слабее»
    if p.pl2 > p.pl1 {
        format!("{}–{} Вт • {}", p.pl1.round() as i32, p.pl2.round() as i32, tag)
    } else {
        format!("{} Вт • {}", p.pl1.round() as i32, tag)
    }
}

fn load_preset_props(ui: &MainWindow, state: &Arc<control::AppState>) {
    let s = state.settings.lock().unwrap();
    if s.presets.len() != 3 {
        return;
    }
    for i in 0..3 {
        let p = &s.presets[i];
        let name = p.name.clone();
        let sub = preset_subtitle(p);
        let c = accent_color(p.accent);
        match i {
            0 => { ui.set_preset_name_0(name.into()); ui.set_preset_sub_0(sub.into()); ui.set_preset_accent_c_0(c); }
            1 => { ui.set_preset_name_1(name.into()); ui.set_preset_sub_1(sub.into()); ui.set_preset_accent_c_1(c); }
            _ => { ui.set_preset_name_2(name.into()); ui.set_preset_sub_2(sub.into()); ui.set_preset_accent_c_2(c); }
        }
    }
}

/// Имена/цвета профилей в открытом попапе трея — зеркало главного окна.
fn sync_popup_props(state: &Arc<control::AppState>) {
    let s = state.settings.lock().unwrap();
    if s.presets.len() != 3 {
        return;
    }
    POPUP.with_borrow(|p| {
        if let Some(st) = p {
            let w = &st.win;
            for i in 0..3 {
                let pr = &s.presets[i];
                let name = pr.name.clone();
                let sub = preset_subtitle(pr);
                let c = accent_color(pr.accent);
                match i {
                    0 => { w.set_preset_name_0(name.into()); w.set_preset_sub_0(sub.into()); w.set_preset_accent_c_0(c); }
                    1 => { w.set_preset_name_1(name.into()); w.set_preset_sub_1(sub.into()); w.set_preset_accent_c_1(c); }
                    _ => { w.set_preset_name_2(name.into()); w.set_preset_sub_2(sub.into()); w.set_preset_accent_c_2(c); }
                }
            }
        }
    });
}

/// Профили по умолчанию — из реального железа: 10700K (125 Вт) и N100 (6 Вт,
/// пассив) получают разные наборы. Никаких констант конкретного CPU.
fn hardware_presets(stock_tdp: u32, base_mhz: u32, max_ratio: i32) -> Vec<control::PresetConfig> {
    let stock = stock_tdp as f32;
    let base_ghz = base_mhz as f32 / 1000.0;
    let max_ghz = max_ratio as f32 / 10.0;
    let mid_ghz = (((base_ghz + max_ghz) / 2.0) * 10.0).round() / 10.0;
    // Старые мобильные U (Skylake и др., 12–18 Вт) без Turbo Boost: потолок
    // множителей равен базе — занижать частоту нечему и нельзя, Турбо снимает
    // китайский зажим (BD PROCHOT) и берёт полную базовую частоту.
    let no_turbo = (max_ratio.max(0) as u32 * 100) <= base_mhz;
    let bd_default_off = stock_tdp <= 15 && base_ghz <= 2.5;
    if stock_tdp > 0 && stock_tdp <= 11 {
        // Пассивные нано-ПК (N100/N95): турбо 3.4 ГГц мгновенно уводит пассив
        // в троттлинг — Тихий/Баланс держат и ватты, и потолок частоты.
        vec![
            control::PresetConfig { name: "Тихий".into(), accent: 0, turbo_mode: 1, max_freq_ghz: 1.8, pl1: 6.0, pl2: 8.0, link_pl2: false, epp_mode: 0, voltage_offset_mv: Some(-50), max_temp_c: Some(85), bd_prochot_off: None },
            control::PresetConfig { name: "Баланс".into(), accent: 1, turbo_mode: 1, max_freq_ghz: 2.0, pl1: 8.0, pl2: 12.0, link_pl2: false, epp_mode: 1, voltage_offset_mv: Some(-30), max_temp_c: Some(90), bd_prochot_off: None },
            control::PresetConfig { name: "Турбо".into(), accent: 2, turbo_mode: 2, max_freq_ghz: max_ghz, pl1: 12.0, pl2: 15.0, link_pl2: false, epp_mode: 2, voltage_offset_mv: Some(-30), max_temp_c: Some(100), bd_prochot_off: bd_default_off.then_some(true) },
        ]
    } else if stock_tdp <= 18 && no_turbo {
        // 15-ваттные U без турбо (i3-6100U и пр.): Тихий — эконом, Баланс —
        // полный заводской TDP на полной базе, Турбо — разблокировка 20/25.
        vec![
            control::PresetConfig { name: "Тихий".into(), accent: 0, turbo_mode: 1, max_freq_ghz: (base_ghz * 0.8 * 10.0).round() / 10.0, pl1: 10.0, pl2: 12.0, link_pl2: false, epp_mode: 0, voltage_offset_mv: None, max_temp_c: Some(85), bd_prochot_off: None },
            control::PresetConfig { name: "Баланс".into(), accent: 1, turbo_mode: 1, max_freq_ghz: base_ghz, pl1: 15.0, pl2: 18.0, link_pl2: false, epp_mode: 1, voltage_offset_mv: None, max_temp_c: Some(90), bd_prochot_off: None },
            control::PresetConfig { name: "Турбо".into(), accent: 2, turbo_mode: 2, max_freq_ghz: base_ghz, pl1: 20.0, pl2: 25.0, link_pl2: false, epp_mode: 2, voltage_offset_mv: None, max_temp_c: Some(95), bd_prochot_off: bd_default_off.then_some(true) },
        ]
    } else if stock_tdp <= 18 {
        // 12–18 Вт С Turbo Boost (i5-8250U, Jasper N5095, Y-серия и пр.):
        // Тихий — эконом 10/12 с потолком 0.8×базы, Баланс — заводские 15/20
        // без капа, Турбо — разблокировка 20/25. До 0.2.10 они попадали в
        // десктопную ветку с «Тихим» = полный TDP (без снижения мощности).
        vec![
            control::PresetConfig { name: "Тихий".into(), accent: 0, turbo_mode: 1, max_freq_ghz: (base_ghz * 0.8 * 10.0).round() / 10.0, pl1: 10.0, pl2: 12.0, link_pl2: false, epp_mode: 0, voltage_offset_mv: None, max_temp_c: Some(85), bd_prochot_off: None },
            control::PresetConfig { name: "Баланс".into(), accent: 1, turbo_mode: 1, max_freq_ghz: max_ghz, pl1: 15.0, pl2: 20.0, link_pl2: false, epp_mode: 1, voltage_offset_mv: None, max_temp_c: Some(90), bd_prochot_off: None },
            control::PresetConfig { name: "Турбо".into(), accent: 2, turbo_mode: 2, max_freq_ghz: max_ghz, pl1: 20.0, pl2: 25.0, link_pl2: false, epp_mode: 2, voltage_offset_mv: None, max_temp_c: Some(95), bd_prochot_off: bd_default_off.then_some(true) },
        ]
    } else {
        vec![
            control::PresetConfig { name: "Тихий".into(), accent: 0, turbo_mode: 0, max_freq_ghz: base_ghz, pl1: (stock * 0.4).round().max(15.0), pl2: (stock * 0.4 * 1.15).round(), link_pl2: true, epp_mode: 0, voltage_offset_mv: Some(-50), max_temp_c: Some(85), bd_prochot_off: None },
            control::PresetConfig { name: "Баланс".into(), accent: 1, turbo_mode: 1, max_freq_ghz: mid_ghz, pl1: (stock * 0.65).round(), pl2: (stock * 0.65 * 1.2).round(), link_pl2: true, epp_mode: 1, voltage_offset_mv: Some(-30), max_temp_c: Some(95), bd_prochot_off: None },
            // Турбо: множители без ограничений, лимиты сняты (PL1 = 125% TDP)
            control::PresetConfig { name: "Турбо".into(), accent: 2, turbo_mode: 2, max_freq_ghz: max_ghz, pl1: (stock * 1.25).round(), pl2: stock * 2.0, link_pl2: false, epp_mode: 2, voltage_offset_mv: Some(-30), max_temp_c: Some(100), bd_prochot_off: bd_default_off.then_some(true) },
        ]
    }
}

/// Профили по умолчанию для AMD (мини-ПК/ноутбуки, по спеку владельца):
/// Тихий 20/25 Вт и Tctl 75, Баланс 35/45 и 85, Турбо 54/65 и 95.
fn hardware_presets_amd(stock_tdp: u32) -> Vec<control::PresetConfig> {
    let mk = |name: &str, accent: u8, pl1: f32, pl2: f32, temp: u8| control::PresetConfig {
        name: name.into(),
        accent,
        turbo_mode: if accent == 0 { 0 } else { 2 },
        max_freq_ghz: 0.0,
        pl1,
        pl2,
        link_pl2: false,
        epp_mode: 1,
        voltage_offset_mv: None, // Curve Optimizer в v0.2.0 не верифицирован
        max_temp_c: Some(temp),
        bd_prochot_off: None,
    };
    // Слабые APU (Athlon Silver/Gold, Dali — 4.5–18 Вт): фиксированная таблица
    // рассчитана на 45–54-ваттные APU, Баланс 35/45 на 15-ваттном Athlon
    // абсурден — масштабируем от STAPM. Заводской TDP: Тихий — эконом,
    // Баланс — заводской STAPM, Турбо — разблокировка +25/+65 %.
    if (1..=18).contains(&stock_tdp) {
        let s = stock_tdp as f32;
        let q = (s * 0.6).round().max(4.0);
        return vec![
            mk("Тихий", 0, q, q.max((s * 0.8).round()), 75),
            mk("Баланс", 1, s, (s * 1.35).round(), 85),
            mk("Турбо", 2, (s * 1.25).round(), (s * 1.65).round(), 95),
        ];
    }
    vec![mk("Тихий", 0, 20.0, 25.0, 75), mk("Баланс", 1, 35.0, 45.0, 85), mk("Турбо", 2, 54.0, 65.0, 95)]
}

// Меняем только прежние стандартные сочетания. Сохраняем пользовательские параметры.
fn upgrade_low_power(p: &mut [control::PresetConfig], stock: u32) -> bool {
    let mut changed = false;
    if p[0].name == "Тихий" && p[0].turbo_mode == 1
        && (p[0].max_freq_ghz, p[0].pl1, p[0].pl2) == (1.6, 5.0, 7.0)
    {
        (p[0].max_freq_ghz, p[0].pl1, p[0].pl2) = (1.8, 6.0, 8.0);
        changed = true;
    }
    if p[2].name == "Турбо" && p[2].turbo_mode == 2
        && (p[2].pl1, p[2].pl2) == (stock as f32, (stock as f32 * 2.0).max(15.0))
    {
        (p[2].pl1, p[2].pl2) = (12.0, 15.0);
        changed = true;
    }
    changed
}

/// Заполнить профили из железа при первом запуске (в config нет секции presets)
/// и мигрировать конфиги прошлых версий («Сток» → «Турбо», напряжение/потолок).
fn ensure_presets(ui: &MainWindow, state: &Arc<control::AppState>) {
    let is_amd = state.backend.get().map_or(ui.get_is_amd(), |b| b.caps().vendor == "amd");
    let fill = {
        let mut s = state.settings.lock().unwrap();
        if s.presets.len() == 3 {
            let mut changed = false;
            if s.presets[2].name == "Сток" {
                s.presets[2].name = "Турбо".into();
                changed = true;
            }
            // До 0.2.5 у AMD turbo_mode=0 был заглушкой, регулировки частоты не было.
            if is_amd && s.presets.iter().all(|p| p.turbo_mode == 0 && p.max_freq_ghz == 0.0) {
                for p in &mut s.presets[1..] { p.turbo_mode = 2; }
                if matches!(s.active_preset, Some(1 | 2)) { s.turbo_off = Some(false); }
                changed = true;
            }
            // у конфигов до 0.1.4 напряжения/потолки не заданы — проставляем (только Intel)
            if !is_amd {
                let stock = *state.stock_tdp.lock().unwrap();
                if (1..=15).contains(&stock) {
                    changed |= upgrade_low_power(&mut s.presets, stock);
                }
                let defs = [(-50i16, 85u8), (-30, 95), (-30, 100)];
                for i in 0..3 {
                    if s.presets[i].voltage_offset_mv.is_none() {
                        s.presets[i].voltage_offset_mv = Some(defs[i].0);
                        changed = true;
                    }
                    if s.presets[i].max_temp_c.is_none() {
                        s.presets[i].max_temp_c = Some(defs[i].1);
                        changed = true;
                    }
                }
            }
            changed
        } else {
            let stock = *state.stock_tdp.lock().unwrap();
            let base = *state.base_mhz.lock().unwrap();
            if is_amd && stock > 0 {
                s.presets = hardware_presets_amd(stock);
                true
            } else if stock == 0 || base == 0 {
                false // нет драйвера — остаются подписи по умолчанию из slint
            } else {
                let max_r = ui.get_max_ratio().max(ui.get_base_ratio());
                s.presets = hardware_presets(stock, base, max_r);
                true
            }
        }
    };
    if fill {
        let s = state.settings.lock().unwrap().clone();
        config::save(&s);
    }
}

fn start_monitoring(
    timer: &slint::Timer,
    ui: &MainWindow,
    state: &Arc<control::AppState>,
    model_l: &Rc<VecModel<CoreInfo>>,
    model_r: &Rc<VecModel<CoreInfo>>,
    nl: usize,
    tray: &Option<tray::TrayHandle>,
) {
    let weak = ui.as_weak();
    let st = state.clone();
    let ml = model_l.clone();
    let mr = model_r.clone();
    let tray = tray.clone();
    let prev_color: RefCell<Option<tray::TrayColor>> = RefCell::new(None);
    // Жёлтая проверка лимита: сколько тиков подряд частота выше потолка
    let over_ticks: Cell<u32> = Cell::new(0);
    let over_active: Cell<bool> = Cell::new(false);
    // Предупреждение о троттлинге (0x19C) — только при смене состояния
    let throttle_active: Cell<bool> = Cell::new(false);
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(1500), move || {
        let guard = st.driver.lock().unwrap();
        let Some(d) = guard.as_ref() else { return };
        let Some(ui) = weak.upgrade() else { return };
        let backend = st.backend.get();
        let tjmax = *st.tjmax.lock().unwrap();
        let total = nl + mr.row_count();

        let details = !ui.get_is_amd() && ui.get_advanced() && ui.window().is_visible();
        let base_mhz = *st.base_mhz.lock().unwrap();
        let freqs = msr::current_freqs_mhz(base_mhz);
        if details {
            let temps = backend.map(|b| b.core_temps(d, total, tjmax)).unwrap_or_default();
            for i in 0..total {
                let (model, row) = if i < nl { (&ml, i) } else { (&mr, i - nl) };
                model.set_row_data(row, CoreInfo {
                    id: i as i32,
                    temp: temps.get(i).copied().unwrap_or(0) as i32,
                    mhz: freqs.get(i).copied().unwrap_or(0) as i32,
                });
            }
        }

        // Пакетная температура и потребление — через бэкенд вендора
        let (pkg, watts) = backend.map(|b| b.read_telemetry(d, &st)).unwrap_or((None, None));
        let pkg_c = pkg.unwrap_or(0.0).round() as i32;
        let watts = watts.unwrap_or(-1.0);
        // Троттлинг прямо сейчас (IA32_THERM_STATUS 0x19C, SDM табл. 2-47):
        // бит 0 — Thermal Status (перегрев), бит 2 — PROCHOT/FORCEPR#
        // (внешний зажим — те самые «китайские» 80 % частоты)
        if !ui.get_is_amd() {
            let therm = msr::on_cpu(0, || d.read_msr(msr::MSR_IA32_THERM_STATUS)).unwrap_or(0);
            let hot = therm & 1 != 0;
            let prochot = therm & (1 << 2) != 0;
            if (hot || prochot) && !throttle_active.get() {
                throttle_active.set(true);
                let why = match (hot, prochot) {
                    (true, true) => "перегрев + внешний сигнал (PROCHOT)",
                    (false, true) => "внешний сигнал (PROCHOT)",
                    _ => "перегрев",
                };
                ui.set_status(SharedString::from(format!(
                    "● Процессор зажат троттлингом: {why}."
                )));
                ui.set_status_level(2);
            } else if !hot && !prochot && throttle_active.get() {
                throttle_active.set(false);
            }
        }
        drop(guard);
        {
            ui.set_temperature(pkg_c);
            // Цвет трея: тревога (драйвер/перегрев) → цвет активного профиля
            let color = if !ui.get_driver_ok() || (pkg_c >= 85 && pkg_c < 115) {
                tray::TrayColor::Alarm
            } else {
                match ui.get_active_preset() {
                    0 => tray::TrayColor::Quiet,
                    2 => tray::TrayColor::Stock,
                    _ => tray::TrayColor::Balance,
                }
            };
            if prev_color.borrow().as_ref() != Some(&color) {
                if let Some(t) = &tray {
                    t.set_color(color);
                }
                *prev_color.borrow_mut() = Some(color);
            }
            ui.set_current_power(watts.round() as i32);
            let text = frequency_label(&freqs);
            ui.set_current_freq(text.clone());
            POPUP.with_borrow(|p| {
                if let Some(state) = p.as_ref().filter(|s| s.win.window().is_visible()) {
                    state.win.set_temperature(pkg_c);
                    state.win.set_current_power(watts);
                    state.win.set_current_freq(text);
                }
            });
            // Жёлтая проверка лимита: частота выше потолка 2 тика подряд
            // (запас 5 % — не мигаем на коротких пиках)
            let valid: Vec<u32> = freqs.iter().copied().filter(|&v| v > 0).collect();
            let avg_mhz = if valid.is_empty() {
                0
            } else {
                valid.iter().sum::<u32>() / valid.len() as u32
            };
            let cap = control::FREQ_CAP_MHZ.load(Ordering::Relaxed);
            let over = cap > 0 && avg_mhz > cap + cap / 20;
            over_ticks.set(if over { over_ticks.get() + 1 } else { 0 });
            if over_ticks.get() >= 2 && !over_active.get() {
                over_active.set(true);
                ui.set_status(SharedString::from(
                    "● Windows приняла настройку, но процессор превышает лимит.",
                ));
                ui.set_status_level(2);
            } else if !over && over_active.get() {
                over_active.set(false);
                ui.set_status(SharedString::from(format!(
                    "● Ограничение {} ГГц применено.",
                    control::ghz_text(cap)
                )));
                ui.set_status_level(1);
            }
        }
    });
}

fn frequency_label(samples: &[u32]) -> SharedString {
    let count = samples.iter().filter(|&&v| v > 0).count();
    if count == 0 { return "—".into(); }
    let freq = samples.iter().sum::<u32>() as f64 / count as f64 / 1000.0;
    format!("{:.2} ГГц", freq).into()
}

/// Маркеры уровня из control::apply: OK| зелёный, WARN| жёлтый, FAIL| красный.
/// Нейтральные строки — без маркера, уровень 0.
fn status_level(msg: &str) -> (i32, String) {
    if let Some(t) = msg.strip_prefix("OK| ") {
        return (1, t.to_string());
    }
    if let Some(t) = msg.strip_prefix("WARN| ") {
        return (2, t.to_string());
    }
    if let Some(t) = msg.strip_prefix("FAIL| ") {
        return (3, t.to_string());
    }
    (0, msg.to_string())
}

/// Интерактивный юзер сессии, в которой работает программа: UAC сохраняет
/// сессию вызывавшего, поэтому на split-profile машинах (юзер + сисадмин)
/// это НЕ аккаунт, под которым запущен процесс.
fn interactive_user() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTS_INFO_CLASS, WTS_CURRENT_SESSION,
        WTS_CURRENT_SERVER_HANDLE, WTSUserName,
    };
    unsafe {
        let mut buf: PWSTR = PWSTR::null();
        let mut len: u32 = 0;
        let ok = WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTS_INFO_CLASS(WTSUserName.0),
            &mut buf,
            &mut len,
        );
        if ok.is_ok() && !buf.as_ptr().is_null() {
            let name = buf.to_string().unwrap_or_default();
            WTSFreeMemory(buf.as_ptr().cast());
            (!name.is_empty()).then_some(name)
        } else {
            None
        }
    }
}

/// Повышен ли текущий процесс (TokenElevation) — от этого зависит способ
/// рестарта после обновления: повышенный спавнит наследником (токен и сессия
/// сохраняются), неповышенный — только через задачу планировщика.
fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        );
        let _ = CloseHandle(token);
        ok.is_ok() && elev.TokenIsElevated != 0
    }
}

/// --uninstall: убрать задачу автозапуска, ярлыки «Rusty Inc» и папки
/// установки (без GUI; вызывается ярлыком «Удалить RustyThrottle»).
fn uninstall_cli() -> i32 {
    match autostart::uninstall(interactive_user().as_deref()) {
        Ok(m) => println!("удалено: {m}"),
        Err(e) => {
            eprintln!("удаление: {e}");
            return 1;
        }
    }
    0
}

/// Установка без GUI и без записей MSR: скопировать exe в общую папку машины,
/// пересоздать задачу автозапуска (если включена), удалить задачи прошлых версий.
fn install_cli() -> i32 {
    autostart::diag_log("--install (CLI): установка из командной строки");
    match autostart::self_install() {
        Ok(Some(m)) => println!("{m}"),
        Ok(None) => println!("уже установлена: {}", autostart::installed_exe().display()),
        Err(e) => {
            eprintln!("установка: {e}");
            return 1;
        }
    }
    if autostart::is_enabled() {
        if let Err(e) = autostart::enable() {
            eprintln!("задача планировщика: {e}");
            return 1;
        }
        println!("задача \\RustyThrottle → {}", autostart::installed_exe().display());
    } else {
        println!("автозапуск выключен — задача не пересоздаётся");
    }
    match autostart::cleanup_stale_tasks() {
        Ok(list) => {
            if list.is_empty() {
                println!("задачи прошлых версий: не найдены");
            } else {
                println!("удалены задачи прошлых версий: {}", list.join(", "));
            }
        }
        Err(e) => {
            eprintln!("чистка задач: {e}");
            return 1;
        }
    }
    0
}

/// --dry-run-amd [код_имени]: показать SMU-команды, которые были бы отправлены.
/// Драйвер не открывается и в железо ничего не пишется — для проверки кодов.
fn dry_run_amd() -> i32 {
    // 23 = Phoenix (Ryzen 7040/8040) — самый частый мини-ПК/ноутбук
    let code: u32 = std::env::args().nth(2).and_then(|a| a.parse().ok()).unwrap_or(23);
    let b = AmdBackend::dry_run(code);
    let caps = b.caps();
    let on = |v: bool| if v { "да" } else { "нет" };
    println!("Симуляция AMD: {} (id {code})", caps.codename);
    println!(
        "Возможности: запись лимитов {} · потолок Tctl {} · фиксация частоты {} · Curve Optimizer {}",
        on(caps.limits_supported),
        on(caps.temp_limit_supported),
        on(caps.freq_cap_supported),
        on(caps.co_supported)
    );
    if !caps.limits_supported {
        println!("Семейство не поддерживает запись лимитов — режим «Только телеметрия».");
        println!("При изменении настроек в статус попало бы:");
        println!(
            "  AMD {}: лимиты мощности SMU недоступны",
            caps.codename
        );
        return 0;
    }
    // Пример профиля «Тихий» (по спеку AMD-пресетов)
    let s = control::Settings { pl1: Some(20.0), pl2: Some(25.0), tctl_target: Some(75), ..Default::default() };
    println!("Профиль «Тихий» (20/25 Вт, Tctl 75 °C) превратился бы в команды:");
    for line in b.dry_log(&s) {
        println!("  {line}");
    }
    println!("dry-run: в железо ничего не записано (драйвер не открывался)");
    0
}

/// Чтение всего доступного железа без UI: для диагностики (запуск от администратора).
/// Ничего не пишет в MSR.
fn selftest() -> i32 {
    let vendor = driver::detect_vendor();
    let d = match driver::Driver::open(vendor) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("драйвер: ошибка — {e}");
            return 1;
        }
    };
    println!("CPU: {}", msr::cpu_name());
    println!("Логических процессоров: {}", msr::logical_count());

    // AMD: диагностика через RyzenSMU (кодовое имя, PM Table, телеметрия)
    if vendor == driver::Vendor::Amd {
        println!("Вендор: AMD — модуль RyzenSMU");
        let b = match AmdBackend::init(&d) {
            Ok(b) => b,
            Err(e) => {
                println!("RyzenSMU init: {e} — продолжаем без PM Table");
                AmdBackend::fallback()
            }
        };
        for line in b.selftest_info(&d) {
            println!("{line}");
        }
        println!("selftest: ОК (только чтение)");
        return 0;
    }

    let tjmax = msr::on_cpu(0, || {
        d.read_msr(msr::MSR_TEMPERATURE_TARGET).map(msr::tjmax_from_target).unwrap_or(100)
    });
    println!("TjMax: {tjmax} °C");

    if let Ok(v) = d.read_msr(msr::MSR_TURBO_RATIO_LIMIT) {
        let r = msr::turbo_ratios(v);
        println!(
            "Множители турбо (1C..8C): {}",
            r.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("/")
        );
    }
    // HWP-регистры: доступ определяет каскад ограничения частоты на ноутбуках
    for (name, reg) in [
        ("PM_ENABLE 0x770", msr::MSR_PM_ENABLE),
        ("HWP_CAPABILITIES 0x771", msr::MSR_HWP_CAPABILITIES),
        ("HWP_REQUEST 0x774", msr::MSR_HWP_REQUEST),
    ] {
        match msr::on_cpu(0, || d.read_msr(reg)) {
            Ok(v) => println!("{name}: чтение ОК = {v:#x}"),
            Err(e) => println!("{name}: доступ запрещён модулем ({e})"),
        }
    }
    // FIVR (OC Mailbox 0x150): текущие смещения напряжения (чтение не меняет их)
    for (name, dom) in [("Core", msr::OC_DOMAIN_CORE), ("Cache", msr::OC_DOMAIN_CACHE)] {
        match msr::on_cpu(0, || msr::oc_read_offset(&d, dom)) {
            Ok(mv) => println!("FIVR offset {name}: {mv} мВ"),
            Err(e) => println!("FIVR offset {name}: недоступно ({e})"),
        }
    }
    if let Ok(v) = d.read_msr(msr::MSR_TEMPERATURE_TARGET) {
        println!(
            "TCC offset: {} °C ниже TjMax (залочен BIOS: {})",
            msr::tcc_offset(v),
            if msr::tcc_locked(v) { "ДА" } else { "нет" }
        );
    }
    if let Ok(u) = d.read_msr(msr::MSR_RAPL_POWER_UNIT) {
        let unit = msr::power_unit(u);
        if let Ok(v) = d.read_msr(msr::MSR_PKG_POWER_LIMIT) {
            let (pl1, pl2, locked) = msr::parse_pkg_power_limit(v, unit);
            println!(
                "PL1: {:.1} Вт, PL2: {:.1} Вт, lock: {}",
                pl1,
                pl2,
                if locked { "ДА (BIOS)" } else { "нет" }
            );
        }
        if let Ok(info) = d.read_msr(msr::MSR_PKG_POWER_INFO) {
            println!("TDP (thermal spec): {:.1} Вт", (info & 0x7FFF) as f64 * unit);
        }
    }

    let pkg = msr::temp_from_status(d.read_msr(msr::MSR_PACKAGE_THERM_STATUS).unwrap_or(0), tjmax);
    println!("Пакет: {} °C", pkg.map(|t| t.to_string()).unwrap_or("—".into()));
    let base_mhz = msr::on_cpu(0, || d.read_msr(msr::MSR_PLATFORM_INFO))
        .map(|ce| (((ce >> 8) & 0xFF) as u32).max(1) * 100)
        .unwrap_or(0);
    // первый сэмпл PDH невалиден: прогревочный вызов + пауза между collect-ами
    let _ = msr::current_freqs_mhz(base_mhz);
    std::thread::sleep(std::time::Duration::from_millis(600));
    let freqs = msr::current_freqs_mhz(base_mhz);
    let n = msr::logical_count().min(16);
    for i in 0..n {
        let t = msr::on_cpu(i, || d.read_msr(msr::MSR_IA32_THERM_STATUS))
            .ok()
            .and_then(|v| msr::temp_from_status(v, tjmax))
            .map(|t| t.to_string())
            .unwrap_or_else(|| "—".into());
        let f = freqs.get(i as usize).copied().unwrap_or(0);
        println!("Ядро {} : {} °C, {} МГц", i + 1, t, f);
    }
    println!("selftest: ОК (только чтение, MSR не менялись)");
    0
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    #[test]
    #[ignore = "требуется интерактивный рабочий стол Windows"]
    fn popup_lifecycle() {
        let ui = MainWindow::new().unwrap();
        let state = app_state(control::Settings::default());
        prime_popup(&ui, &state).unwrap();
        let pump = || {
            slint::Timer::single_shot(Duration::from_millis(160), || slint::quit_event_loop().unwrap());
            slint::run_event_loop_until_quit().unwrap();
        };
        for click in [WM_LBUTTONDOWN, WM_RBUTTONDOWN] {
            toggle_tray_popup(&ui, &state, 510., 540.);
            pump();
            let mut rect = RECT::default();
            POPUP.with_borrow_mut(|p| {
                let s = p.as_mut().unwrap();
                assert!(s.win.window().is_visible());
                assert_ne!(s.hwnd, 0);
                unsafe { GetWindowRect(HWND(s.hwnd as _), &mut rect).unwrap(); }
                assert!(rect.right > rect.left);
                assert!(pt_in_window(POINT { x: rect.left + 5, y: rect.top + 5 }, s.hwnd));
                s.opened_at -= POPUP_GRACE;
            });
            assert_ne!(MOUSE_HOOK.load(Ordering::SeqCst), 0);
            record_click(click, POINT { x: rect.left + 8, y: rect.top + 8 });
            assert!(!OUTSIDE_CLICK.load(Ordering::Relaxed));
            record_click(click, POINT { x: rect.right + 4, y: rect.bottom });
            pump();
            POPUP.with_borrow_mut(|p| {
                let s = p.as_mut().unwrap();
                assert!(!s.win.window().is_visible());
                assert!(!s.focus_timer.running());
                s.hidden_at = None;
            });
            assert_eq!(MOUSE_HOOK.load(Ordering::SeqCst), 0);
        }
        toggle_tray_popup(&ui, &state, 510., 540.);
        pump();
        let win = POPUP.with_borrow(|p| p.as_ref().unwrap().win.clone_strong());
        win.window().dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
        assert!(!win.window().is_visible());
        POPUP.with_borrow_mut(|p| *p = None);
    }

    #[test]
    #[ignore = "запрос GitHub Releases по сети"]
    fn latest_release() {
        let r = updater::latest().unwrap().unwrap();
        assert!(r.exe_url.unwrap().ends_with("/RustyThrottle.exe"));
        println!("GitHub v{}", r.version);
    }

    #[test]
    fn stable_frequency() {
        assert_eq!(frequency_label(&[1900, 0]).as_str(), "1.90 ГГц");
        assert_eq!(frequency_label(&[1900, 1920]).as_str(), "1.91 ГГц");
        assert_eq!(frequency_label(&[]).as_str(), "—");
    }
    #[test]
    fn mobile_defaults() {
        for v in [None, Some(f32::NAN), Some(0.0), Some(125.0)] {
            assert_eq!(amd_tdp(v, true), 45);
        }
        for v in [15, 35, 65] { assert_eq!(amd_tdp(Some(v as f32), true), v); }
        // слабые APU: STAPM 4.5–5 Вт больше не подменяется заводом на 45 Вт
        assert_eq!(amd_tdp(Some(4.5f32), true), 5);
        assert_eq!(amd_tdp(Some(2.5f32), true), 45); // вне 3–65 → завод 45
        let p = hardware_presets_amd(45);
        assert_eq!(p.iter().map(|p| (p.pl1,p.pl2,p.turbo_mode)).collect::<Vec<_>>(),
            [(20.,25.,0), (35.,45.,2), (54.,65.,2)]);
    }
    #[test]
    fn n100_profiles_and_migration() {
        let mut p = hardware_presets(6, 800, 34);
        assert_eq!((p[0].pl1,p[0].pl2,p[0].max_freq_ghz), (6.,8.,1.8));
        assert_eq!((p[1].pl1,p[1].pl2,p[1].max_freq_ghz), (8.,12.,2.));
        assert_eq!((p[2].pl1,p[2].pl2,p[2].turbo_mode), (12.,15.,2));
        p[0].pl1 = 7.;
        p[2].pl1 = 6.;
        assert!(upgrade_low_power(&mut p, 6));
        assert_eq!(p[0].pl1, 7.);
        assert_eq!(p[2].pl1, 12.);
        assert!(!upgrade_low_power(&mut p, 6));
    }

    #[test]
    fn u_chip_no_turbo_profiles() {
        // i3-6100U (Skylake-U, 15 Вт, турбо нет: множитель 23x == база 2300 МГц)
        let p = hardware_presets(15, 2300, 23);
        // Тихий: 10/12 Вт, потолок 80 % базы
        assert_eq!((p[0].pl1, p[0].pl2), (10., 12.));
        assert_eq!(p[0].max_freq_ghz, 1.8);
        // Баланс: полный заводской TDP, частота не ниже базовой
        assert_eq!((p[1].pl1, p[1].pl2, p[1].max_freq_ghz), (15., 18., 2.3));
        // Турбо-разблокировка: 20/25, лимита частоты нет, BD PROCHOT снят
        assert_eq!((p[2].pl1, p[2].pl2, p[2].turbo_mode), (20., 25., 2));
        assert_eq!(p[2].bd_prochot_off, Some(true));
        // 18-ваттный чип не получает BD-дефолт (правило ≤ 15 Вт)
        let q = hardware_presets(18, 2400, 24);
        assert_eq!(q[2].bd_prochot_off, None);
    }

    #[test]
    fn mobile_turbo_profiles() {
        // i5-8250U (15 Вт, база 1.6, турбо 3.4): до 0.2.10 попадал в десктопную
        // ветку, где «Тихий» был равен полному TDP (guard max(15))
        let p = hardware_presets(15, 1600, 34);
        assert_eq!((p[0].pl1, p[0].pl2), (10., 12.));
        assert_eq!(p[0].max_freq_ghz, 1.3); // 80 % базы
        assert_eq!((p[1].pl1, p[1].pl2), (15., 20.));
        assert_eq!(p[1].max_freq_ghz, 3.4);
        assert_eq!((p[2].pl1, p[2].pl2, p[2].turbo_mode), (20., 25., 2));
        // база 1.6 ≤ 2.5 ГГц и TDP 15 Вт → в Турбо снимаем BD PROCHOT
        assert_eq!(p[2].bd_prochot_off, Some(true));
        // Jasper Lake N5095 (15 Вт, база 2.0, burst 2.9) — тот же класс
        let q = hardware_presets(15, 2000, 29);
        assert_eq!(q[0].max_freq_ghz, 1.6);
        assert_eq!(q[1].pl2, 20.);
        // десктопный турбо-чип (> 18 Вт) по-прежнему в десктопной ветке
        let d = hardware_presets(65, 3400, 50);
        assert_eq!(d[0].turbo_mode, 0);
        assert_eq!(d[0].pl1, 26.); // 40 % от 65
    }

    #[test]
    fn desktop_pentium_no_turbo() {
        // Pentium Gold G5400 (58 Вт, фиксированный множитель 37 == базе):
        // пресеты масштабируются от заводских 58 Вт, частоты — на базе
        let p = hardware_presets(58, 3700, 37);
        assert_eq!((p[0].pl1, p[0].pl2, p[0].turbo_mode), (23., 27., 0));
        assert_eq!((p[1].pl1, p[1].pl2, p[1].max_freq_ghz), (38., 45., 3.7));
        assert_eq!((p[2].pl1, p[2].pl2, p[2].max_freq_ghz), (73., 116., 3.7));
    }

    #[test]
    fn weak_amd_scaled_profiles() {
        // Athlon Silver 3050U (STAPM 15 Вт): масштабированные пресеты вместо
        // таблицы под 45–54-ваттные APU (Баланс 35/45 был выше заводского)
        let p = hardware_presets_amd(15);
        assert_eq!((p[0].pl1, p[0].pl2), (9., 12.));
        assert_eq!((p[1].pl1, p[1].pl2), (15., 20.));
        assert_eq!((p[2].pl1, p[2].pl2), (19., 25.));
        // Dali (STAPM ~5 Вт): Тихий не ниже 4 Вт, Баланс — заводской STAPM
        let d = hardware_presets_amd(5);
        assert_eq!((d[0].pl1, d[0].pl2), (4., 4.));
        assert_eq!((d[1].pl1, d[1].pl2), (5., 7.));
        assert_eq!((d[2].pl1, d[2].pl2), (6., 8.));
        // 45-ваттные APU — прежняя фиксированная таблица (по спеку владельца)
        let h = hardware_presets_amd(45);
        assert_eq!((h[0].pl1, h[1].pl1, h[2].pl1), (20., 35., 54.));
    }

    #[test]
    fn status_markers() {
        // маркеры control::apply красят статус (уровни 1/2/3) — опечатка
        // префикса прятала бы красный FAIL за нейтральным серым
        assert_eq!(status_level("OK| Ограничение применено"), (1, "Ограничение применено".into()));
        assert_eq!(status_level("WARN| превышает лимит"), (2, "превышает лимит".into()));
        assert_eq!(status_level("FAIL| не удалось"), (3, "не удалось".into()));
        assert_eq!(status_level("лимиты мощности: PL1=65 Вт"), (0, "лимиты мощности: PL1=65 Вт".into()));
    }
}
