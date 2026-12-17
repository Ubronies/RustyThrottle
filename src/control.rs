//! Пользовательские настройки ограничений, применение к железу и watchdog.
//! MSR 0x1A0/0x770/0x1FC подписанному модулю IntelMSR недоступны: турбо
//! выключается капом множителей 0x1AD на базовую частоту (тот же эффект).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::backend::CpuBackend;
use crate::driver::Driver;
use crate::msr;

/// Действующий потолок частоты, МГц (0 — лимита нет). Живая проверка в цикле
/// телеметрии сравнивает с ним фактическую частоту (жёлтый статус).
pub static FREQ_CAP_MHZ: AtomicU32 = AtomicU32::new(0);

/// Сериализация apply: UI-поток (клик по пресету) и watchdog-поток оба делают
/// read-modify-write MSR — без общей блокировки watchdog со старым клоном
/// настроек откатывал свежие значения UI на 2 с.
pub static APPLY_LOCK: Mutex<()> = Mutex::new(());

/// Захватить APPLY_LOCK (устойчиво к poisoning — состояние MSR не портилось).
pub fn lock_apply() -> std::sync::MutexGuard<'static, ()> {
    match APPLY_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Частота по-русски: «1,80 ГГц» (запятая, всегда 2 знака).
pub fn ghz_text(mhz: u32) -> String {
    format!("{:.2}", mhz as f64 / 1000.0).replace('.', ",")
}

/// Пользовательский профиль: имя/цвет для UI, режим турбо, лимиты.
/// Заполняется с реального железа при первом старте (hardware_presets в main.rs):
/// 10700K (125 Вт) и N100 (6 Вт, пассив) получают разные наборы значений.
#[derive(Serialize, Deserialize, Clone)]
pub struct PresetConfig {
    pub name: String,
    pub accent: u8,     // 0 голубой, 1 изумруд, 2 янтарь, 3 коралл
    pub turbo_mode: u8, // 0 выключен (база), 1 ограничен, 2 максимум
    pub max_freq_ghz: f32,
    pub pl1: f32,
    pub pl2: f32,
    pub link_pl2: bool, // PL2 = PL1 + 15%
    pub epp_mode: u8,   // 0 Плавный(192), 1 Баланс(128), 2 Отзывчивый(32) — только при HWP
    /// Смещение напряжения FIVR (мВ, −120..+50) — применяется при открытом 0x150.
    #[serde(default)]
    pub voltage_offset_mv: Option<i16>,
    /// Температурный потолок, °C (TCC offset = TjMax − потолок) — при незалоченном 0x1A2.
    #[serde(default)]
    pub max_temp_c: Option<u8>,
    /// Отключить внешний троттлинг BD PROCHOT (бит 0 в 0x1FC) — против
    /// «китайских» плат, зажимающих частоту ложным сигналом. None — не трогать.
    #[serde(default)]
    pub bd_prochot_off: Option<bool>,
}

/// Значение EPP (биты 31:24 в 0x774) для режима из профиля.
pub fn epp_value(mode: u8) -> u8 {
    match mode {
        0 => 192,
        2 => 32,
        _ => 128,
    }
}

/// serde-default: пусто — профили появятся из железа при старте (CPU-agnostic).
pub fn default_presets() -> Vec<PresetConfig> {
    Vec::new()
}

/// Only Some(x) values are actively managed; None = показываем текущее состояние железа.
#[derive(Serialize, Deserialize, Clone)]
pub struct Settings {
    pub turbo_off: Option<bool>,
    pub turbo_ratios: Option<[u8; 8]>,
    pub pl1: Option<f64>,
    pub pl2: Option<f64>,
    #[serde(default = "default_presets")]
    pub presets: Vec<PresetConfig>,
    /// EPP (0..255) через 0x774 — применяется только при доступном HWP.
    #[serde(default)]
    pub epp: Option<u8>,
    /// Смещение напряжения FIVR, мВ (−120..+50) — только при открытом 0x150.
    #[serde(default)]
    pub voltage_offset_mv: Option<i16>,
    /// TCC Activation Offset (0..63): троттлинг при TjMax − offset.
    #[serde(default)]
    pub tcc_offset: Option<u8>,
    /// BD PROCHOT выключен (бит 0 в 0x1FC сброшен) — только при открытой записи.
    #[serde(default)]
    pub bd_prochot_off: Option<bool>,
    /// Абсолютный потолок температуры, °C — для AMD Tctl Limit (SMU).
    #[serde(default)]
    pub tctl_target: Option<u8>,
    /// Вендор, под который создан конфиг ("intel"/"amd", "" — конфиг до 0.2.0).
    #[serde(default)]
    pub vendor: String,
    /// Сигнатура CPU (CPUID leaf 1 EAX) на момент создания конфига.
    #[serde(default)]
    pub cpu_signature: String,
    pub keep_alive: bool,
    pub close_to_tray: bool,
    pub active_preset: Option<i32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            turbo_off: None,
            turbo_ratios: None,
            pl1: None,
            pl2: None,
            presets: Vec::new(),
            epp: None,
            voltage_offset_mv: None,
            tcc_offset: None,
            bd_prochot_off: None,
            tctl_target: None,
            vendor: String::new(),
            cpu_signature: String::new(),
            keep_alive: true,
            close_to_tray: true,
            active_preset: None,
        }
    }
}

pub struct AppState {
    pub driver: Mutex<Option<Driver>>,
    pub settings: Mutex<Settings>,
    pub keep_alive: AtomicBool,
    pub tjmax: Mutex<u32>,
    pub stock_tdp: Mutex<u32>,
    pub base_mhz: Mutex<u32>,
    /// Заводское содержимое 0x1AD, снятое при старте — чтобы «Сток»/турбо ON возвращали его.
    pub stock_ratios: Mutex<Option<u64>>,
    /// Заводское содержимое 0x774 (HWP), снятое при старте; None — регистр недоступен.
    pub hwp_stock: Mutex<Option<u64>>,
    /// FIVR (0x150) открыт для записи — проба при старте (no-op запись/чтение).
    pub fivr_unlocked: AtomicBool,
    /// BD PROCHOT (0x1FC) открыт на запись — проба при старте (no-op запись).
    pub bd_prochot_unlocked: AtomicBool,
    /// Бэкенд CPU (Intel/AMD), инициализируется в main.rs после открытия драйвера.
    pub backend: OnceLock<Arc<dyn CpuBackend>>,
}

/// Применить все включённые ограничения. Ошибки — в лог-строки.
/// base_ratio = 0 означает «база не определена» (кап не применяем).
/// hwp_stock = None — регистр 0x774 недоступен (проба при старте), HWP-слой молчит.
/// fivr_unlocked = false — андервольт 0x150 закрыт BIOS, секция напряжения молчит.
/// bd_unlocked = false — 0x1FC закрыт модулем, BD PROCHOT-слой молчит.
#[allow(clippy::too_many_arguments)]
pub fn apply(
    d: &Driver,
    s: &Settings,
    stock_ratios: Option<u64>,
    base_ratio: u8,
    hwp_stock: Option<u64>,
    fivr_unlocked: bool,
    bd_unlocked: bool,
    tjmax: u32,
    log: &mut dyn FnMut(String),
) {
    if let Some(turbo_off) = s.turbo_off {
        // Каскад потолка частоты: 0x1AD (десктопы без OC Lock) → 0x774 HWP
        // (ноутбуки/N100, где 0x1AD почти всегда залочен BIOS). Слои независимы:
        // сработавший 0x774 считается успехом, даже если 0x1AD отказал.
        let managed = turbo_off || s.turbo_ratios.is_some();
        let cap: Option<u32> = if turbo_off {
            (base_ratio > 0).then_some(base_ratio as u32)
        } else {
            s.turbo_ratios
                .as_ref()
                .map(|r| *r.iter().max().unwrap_or(&0) as u32)
        };

        // Слой 1: множители турбо 0x1AD (кап до базы / свои множители / заводские)
        let mut res_1ad: Option<Result<bool, String>> = None;
        if stock_ratios.is_some_and(|v| v != 0) {
            let res = d.read_msr(msr::MSR_TURBO_RATIO_LIMIT).and_then(|cur| {
                let target = if turbo_off {
                    msr::clamp_turbo_ratios(cur, cap.ok_or("базовая частота не определена")?)
                } else if let Some(r) = s.turbo_ratios {
                    msr::build_turbo_ratios(cur, r)
                } else {
                    stock_ratios.unwrap_or(cur)
                };
                if target == cur {
                    return Ok(true);
                }
                d.write_msr(msr::MSR_TURBO_RATIO_LIMIT, target)?;
                Ok(d.read_msr(msr::MSR_TURBO_RATIO_LIMIT)? == target)
            });
            res_1ad = Some(res);
        }

        // Слой 2: HWP 0x774 — Max_Performance (биты 15:8) + EPP (биты 31:24).
        // 0x774 — регистр ЛОГИЧЕСКОГО ЯДРА: пишем и верифицируем на каждом
        // CPU (раньше писали только на ядре текущего потока — лимит стоял
        // на одном ядре, остальные продолжали бустить).
        let mut res_hwp: Option<Result<bool, String>> = None;
        if let Some(stock774) = hwp_stock {
            let mut all_ok = true;
            let mut err: Option<String> = None;
            for cpu in 0..msr::logical_count() {
                let r = msr::on_cpu(cpu, || {
                    d.read_msr(msr::MSR_HWP_REQUEST).and_then(|cur| {
                        let target = if managed {
                            let t =
                                msr::hwp_with_max_perf(cur, cap.ok_or("потолок частоты не определён")?);
                            msr::hwp_with_epp(t, s.epp.unwrap_or_else(|| msr::hwp_epp(cur)))
                        } else if s.epp.is_some() {
                            msr::hwp_with_epp(stock774, s.epp.unwrap())
                        } else {
                            stock774
                        };
                        if cur == target {
                            return Ok(true);
                        }
                        d.write_msr(msr::MSR_HWP_REQUEST, target)?;
                        Ok(d.read_msr(msr::MSR_HWP_REQUEST)? == target)
                    })
                });
                match r {
                    Ok(true) => {}
                    Ok(false) => all_ok = false,
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
            res_hwp = Some(match err {
                Some(e) => Err(e),
                None => Ok(all_ok),
            });
        }

        // Сводка для пользователя: результат, а не названия регистров. Уровень
        // передаётся маркером в начале строки: OK| зелёный, WARN| жёлтый,
        // FAIL| красный (маркеры снимает UI в main.rs).
        let ok_1ad = matches!(res_1ad, Some(Ok(true)));
        // MSR-слой: множители 0x1AD подтверждены чтением. HWP (0x774) в учёт
        // потолка не идёт: он режет только буст, база остаётся ниже лимита.
        let msr_cap_mhz = if turbo_off {
            base_ratio as u32 * 100
        } else if let Some(r) = &s.turbo_ratios {
            (*r.iter().max().unwrap_or(&0) as u32) * 100
        } else {
            0
        };
        // Фоллбэк частоты через профиль питания Windows (PROCFREQMAX): на CPU,
        // где запись множителей недоступна (N100: 0x1AD нет физически, 0x774
        // закрыт подписанным модулем), режет потолок честно. MSR-слой сработал —
        // снимаем power-ограничение (0 = без ограничения частоты).
        let msr_freq_ok = ok_1ad;
        let cap_mhz = if msr_freq_ok {
            0u32
        } else if turbo_off {
            base_ratio as u32 * 100
        } else if let Some(r) = &s.turbo_ratios {
            (*r.iter().max().unwrap_or(&0) as u32) * 100
        } else {
            0
        };
        // Действующий потолок для живой проверки: MSR сильнее power-профиля
        let eff_cap = if msr_freq_ok { msr_cap_mhz } else { cap_mhz };
        // turbo_off при неопределённой базе (0xCE = 0): 0 в PROCFREQMAX
        // значит «снять ограничение», а пользователь просил ограничить.
        // Не пишем 0 и не трогаем действующий потолок — честный FAIL.
        if turbo_off && cap_mhz == 0 && !msr_freq_ok {
            log("FAIL| Ограничение частоты не применено: базовая частота CPU не определена.".into());
        } else {
            let power = crate::power::set_max_mhz(cap_mhz);
            let prev_cap = FREQ_CAP_MHZ.swap(eff_cap, Ordering::Relaxed);
            let power_ok = power.is_ok();
            if eff_cap > 0 && (msr_freq_ok || power_ok) {
                log(format!("OK| Ограничение {} ГГц применено.", ghz_text(eff_cap)));
            } else if eff_cap == 0 && prev_cap > 0 {
                log("OK| Ограничение частоты снято.".into());
            }
            match power {
                Err(e) if eff_cap > 0 && !msr_freq_ok => {
                    let detail = match (&res_1ad, &res_hwp) {
                        (Some(Err(e)), _) => e.clone(),
                        (_, Some(Err(e))) => e.clone(),
                        _ => "запись не подтвердилась".into(),
                    };
                    log(format!("FAIL| Не удалось применить ограничение ({detail}; профиль питания: {e})."));
                }
                Err(e) if eff_cap == 0 => {
                    log(format!("FAIL| Не удалось снять ограничение частоты ({e})."));
                }
                _ => {}
            }
        }
    }
    if s.pl1.is_some() || s.pl2.is_some() {
        let res = d.read_msr(msr::MSR_RAPL_POWER_UNIT).and_then(|u| {
            let unit = msr::power_unit(u);
            d.read_msr(msr::MSR_PKG_POWER_LIMIT).and_then(|v| {
                let (_, _, locked) = msr::parse_pkg_power_limit(v, unit);
                if locked {
                    return Err("BIOS заблокировал лимиты мощности (lock-бит): запись невозможна".into());
                }
                let (cur_pl1, cur_pl2, _) = msr::parse_pkg_power_limit(v, unit);
                let pl1 = s.pl1.unwrap_or(cur_pl1);
                let pl2 = s.pl2.unwrap_or(cur_pl2);
                // watchdog тикает каждые 2 с: если лимиты уже стоят — не пишем
                if (pl1 - cur_pl1).abs() < 0.05 && (pl2 - cur_pl2).abs() < 0.05 {
                    return Ok(());
                }
                d.write_msr(msr::MSR_PKG_POWER_LIMIT, msr::build_pkg_power_limit(v, pl1, pl2, unit))
            })
        });
        match res {
            Ok(_) => log(format!(
                "лимиты мощности: PL1={} Вт PL2={} Вт",
                s.pl1.map(|x| x.to_string()).unwrap_or("—".into()),
                s.pl2.map(|x| x.to_string()).unwrap_or("—".into())
            )),
            Err(e) => log(format!("PL-лимиты: {e}")),
        }
    }
    // Андервольт FIVR через OC Mailbox (0x150): Core и Cache одним значением.
    if let Some(mv) = s.voltage_offset_mv {
        if fivr_unlocked {
            for (name, dom) in [("Core", msr::OC_DOMAIN_CORE), ("Cache", msr::OC_DOMAIN_CACHE)] {
                match msr::oc_write_offset(d, dom, mv as i32) {
                    Ok(v) => log(format!("напряжение {name}: {v} мВ")),
                    Err(e) => log(format!("напряжение {name}: {e}")),
                }
            }
        } else {
            log("напряжение: FIVR закрыт в BIOS — не применяется".to_string());
        }
    }
    // Температурный предохранитель: TCC Activation Offset (0x1A2 биты 29:24).
    if let Some(off) = s.tcc_offset {
        let res = d.read_msr(msr::MSR_TEMPERATURE_TARGET).and_then(|cur| {
            if msr::tcc_locked(cur) {
                return Err("залочен BIOS (бит 31)".into());
            }
            let target = msr::tcc_with_offset(cur, off as u32);
            if target == cur {
                return Ok(true);
            }
            d.write_msr(msr::MSR_TEMPERATURE_TARGET, target)?;
            Ok(d.read_msr(msr::MSR_TEMPERATURE_TARGET)? == target)
        });
        match res {
            Ok(true) if tjmax > off as u32 => log(format!(
                "порог троттлинга: {} °C (TCC offset {})",
                tjmax.saturating_sub(off as u32),
                off
            )),
            Ok(true) => log("порог троттлинга: записан, но TjMax не определён (0x1A2 не читается)".to_string()),
            Ok(false) => log("порог троттлинга: запись не подтвердилась".to_string()),
            Err(e) => log(format!("порог троттлинга: {e}")),
        }
    }
    // BD PROCHOT (0x1FC, бит 0): внешний сигнал троттлинга. «Китайские» платы
    // зажимают его постоянно — частота срезается до ~80 % базы без перегрева.
    // Сброс бита — единственный способ снять это зажим программно; watchdog
    // удерживает (плата может переутверждать сигнал).
    if let Some(off) = s.bd_prochot_off {
        if bd_unlocked {
            // 0x1FC — тоже регистр логического ядра: пишем на каждом CPU
            // (плата может переутверждать сигнал на отдельных ядрах).
            let mut all_ok = true;
            let mut err: Option<String> = None;
            for cpu in 0..msr::logical_count() {
                let r = msr::on_cpu(cpu, || {
                    let cur = d.read_msr(msr::MSR_POWER_CTL)?;
                    let target = if off { cur & !1 } else { cur | 1 };
                    if target == cur {
                        return Ok(true);
                    }
                    d.write_msr(msr::MSR_POWER_CTL, target)?;
                    Ok(d.read_msr(msr::MSR_POWER_CTL)? == target)
                });
                match r {
                    Ok(true) => {}
                    Ok(false) => all_ok = false,
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
            let res: Result<bool, String> = match err {
                Some(e) => Err(e),
                None => Ok(all_ok),
            };
            match res {
                Ok(true) if off => log("OK| Внешний троттлинг (BD PROCHOT) отключён.".into()),
                Ok(true) => log("OK| Внешний троттлинг (BD PROCHOT) включён (сток).".into()),
                Ok(false) => log("FAIL| Не удалось отключить BD PROCHOT: запись не подтвердилась.".into()),
                Err(e) => log(format!("FAIL| Не удалось отключить BD PROCHOT: {e}.")),
            }
        }
    }
}

/// Фоновый поток: раз в 2 с переприменяет значения (Windows/DPTF любит их сбрасывать).
pub fn spawn_watchdog(state: Arc<AppState>, report: impl Fn(String) + Send + 'static) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last = String::new();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            if !state.keep_alive.load(Ordering::Relaxed) {
                continue;
            }
            let mut lines: Vec<String> = Vec::new();
            if let Some(d) = state.driver.lock().unwrap().as_ref() {
                let s = state.settings.lock().unwrap().clone();
                // Клон settings делаем ДО блокировки apply — не держим mutex
                // настроек, пока пишем MSR (внутри apply он не нужен)
                let _apply_guard = lock_apply();
                match state.backend.get() {
                    // Основной путь: бэкенд сам знает, что переприменять (Intel —
                    // контроль::apply, AMD — перепосылка STAPM/Slow/Fast/Tctl в SMU).
                    Some(b) => b.apply(d, &s, &state, &mut |m| lines.push(m)),
                    None => {
                        let stock = *state.stock_ratios.lock().unwrap();
                        let hwp = *state.hwp_stock.lock().unwrap();
                        let fivr = state.fivr_unlocked.load(Ordering::Relaxed);
                        let bd = state.bd_prochot_unlocked.load(Ordering::Relaxed);
                        let tjmax = *state.tjmax.lock().unwrap();
                        let base_ratio = (*state.base_mhz.lock().unwrap() / 100) as u8;
                        apply(d, &s, stock, base_ratio, hwp, fivr, bd, tjmax, &mut |m| lines.push(m));
                    }
                }
            }
            // Показываем только изменения: одна и та же ошибка/успех не должна
            // висеть в статусе «маяком» каждые 2 с
            let text = lines.join("; ");
            if !lines.is_empty() && text != last {
                last = text.clone();
                report(text);
            }
        }
    })
}

pub fn set_keep_alive(state: &Arc<AppState>, on: bool) {
    state.keep_alive.store(on, Ordering::Relaxed);
}
