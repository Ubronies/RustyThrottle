//! Один рабочий поток обслуживает канал службы и PDH. Вызовов драйвера из Slint нет.
use super::{
    service::{self, Info, Reply, Request, Sample},
    *,
};
use std::sync::mpsc::{sync_channel, SyncSender};

static INFO: Mutex<Option<Info>> = Mutex::new(None);
static QUEUE: OnceLock<SyncSender<Request>> = OnceLock::new();
static POLLING: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static LAST: Mutex<Option<(Sample, Vec<u32>)>> = Mutex::new(None);

pub fn sample(details: bool) -> Option<(Sample, Vec<u32>)> {
    if !POLLING.swap(true, Ordering::Relaxed)
        && QUEUE
            .get()
            .is_none_or(|q| q.try_send(Request::Sample(details)).is_err())
    {
        POLLING.store(false, Ordering::Relaxed);
    }
    LAST.lock().unwrap().take()
}
pub fn apply(mut s: control::Settings) -> Result<(), String> {
    s.presets.clear();
    s.voltage_offset_mv = None;
    s.epp = None;
    s.bd_prochot_off = None;
    if !READY.load(Ordering::Acquire) {
        return Err("Нет связи со службой. Настройки не применены.".into());
    }
    service::validate(
        &s,
        INFO.lock()
            .unwrap()
            .as_ref()
            .ok_or("Нет сведений о процессоре")?,
    )?;
    QUEUE
        .get()
        .ok_or("Служба не запущена")?
        .try_send(Request::Apply(s))
        .map_err(|_| "Служба занята. Повторите выбор профиля.".to_string())
}
fn error(ui: &MainWindow, msg: String) {
    ui.set_driver_ok(false);
    ui.set_status_level(3);
    ui.set_status(msg.into());
    ui.set_temperature(0);
    ui.set_current_power(-1);
    ui.set_current_freq("—".into());
}
pub fn start(ui: &MainWindow, st: Arc<control::AppState>) {
    let weak = ui.as_weak();
    let (tx, rx) = sync_channel(8);
    let _ = QUEUE.set(tx);
    let _ = QUEUE.get().unwrap().send(Request::Info);
    std::thread::spawn(move || {
        let mut connection = None;
        let mut base = 0;
        let mut previous = String::new();
        for r in rx {
            let poll = matches!(r, Request::Sample(_));
            let result = (|| -> Result<(), String> {
                if connection.is_none() {
                    let mut pipe = service::connect()?;
                    let Reply::Info(info) = service::call(&mut pipe, Request::Info)? else {
                        return Err("Несовместимая служба".into());
                    };
                    base = info.base;
                    *INFO.lock().unwrap() = Some(info.clone());
                    let state = st.clone();
                    READY.store(true, Ordering::Release);
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_driver_ok(true);
                        ui.set_status_level(0);
                        ui.set_status("Служба подключена".into());
                        baseline(&ui, &state, info);
                        ensure_presets(&ui, &state);
                        load_preset_props(&ui, &state);
                        apply_config_to_ui(&ui, &state);
                    });
                    connection = Some(pipe);
                }
                if matches!(r, Request::Info) {
                    return Ok(());
                }
                match service::call(connection.as_mut().unwrap(), r)? {
                    Reply::Sample(mut data) => {
                        let freq = msr::current_freqs_mhz(base);
                        control::FREQ_CAP_MHZ.store(data.cap, Ordering::Relaxed);
                        if !data.notice.is_empty() {
                            let msg = std::mem::take(&mut data.notice);
                            let _ = weak.upgrade_in_event_loop(move |ui| {
                                let (level, text) = status_level(&msg);
                                ui.set_status_level(level);
                                ui.set_status(text.into());
                            });
                        }
                        *LAST.lock().unwrap() = Some((data, freq));
                    }
                    Reply::Applied(lines, line) => {
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            let mut level = 0;
                            let summary = lines
                                .iter()
                                .map(|s| {
                                    let (lv, t) = status_level(s);
                                    level = level.max(lv);
                                    t
                                })
                                .collect::<Vec<_>>()
                                .join("; ");
                            ui.set_limits_line(line.into());
                            ui.set_status_level(level);
                            ui.set_status(summary.into());
                        });
                    }
                    _ => return Err("Неожиданный ответ службы".into()),
                }
                Ok(())
            })();
            if poll {
                POLLING.store(false, Ordering::Relaxed)
            }
            if let Err(e) = result {
                connection = None;
                READY.store(false, Ordering::Release);
                if e != previous {
                    previous = e.clone();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        error(&ui, format!("Служба RustyThrottle: {e}"))
                    });
                }
            } else {
                previous.clear()
            }
        }
    });
}
fn baseline(ui: &MainWindow, st: &Arc<control::AppState>, i: Info) {
    *st.base_mhz.lock().unwrap() = i.base;
    *st.stock_tdp.lock().unwrap() = i.tdp;
    *st.tjmax.lock().unwrap() = i.tj;
    let nano = (1..=18).contains(&i.tdp);
    let (min, max) = if i.amd {
        (if nano { 5. } else { 10. }, 65.)
    } else if nano {
        (5., 25.)
    } else {
        (15., (i.tdp as f32 * 1.25).max(60.))
    };
    ui.set_nano_class(nano);
    ui.set_stock_tdp(i.tdp as i32);
    ui.set_min_watts(min);
    ui.set_max_watts(max);
    ui.set_limits_supported(i.limits);
    ui.set_limits_line(i.line.into());
    let (a, b) =
        i.pl.unwrap_or((i.tdp as f32, (i.tdp as f32 * 1.25).min(max)));
    ui.set_pl1_watts(a);
    ui.set_pl2_watts(b);
    ui.set_tj_max_c(i.tj as i32);
    ui.set_max_temp_c(i.target.unwrap_or(i.tj) as i32);
    ui.set_tcc_locked(!i.amd && i.target.is_none());
    ui.set_base_mhz(i.base as i32);
    ui.set_base_ghz(i.base as f32 / 1000.);
    ui.set_base_freq_label(format!("база {:.1} ГГц", i.base as f32 / 1000.).into());
    ui.set_base_ratio((i.base / 100).max(1) as i32);
    ui.set_max_ratio(i.max_ratio as i32);
    ui.set_freq_cap(i.max_ratio as f32);
    ui.set_max_ghz(i.max_ratio as f32 / 10.);
    ui.set_slider_max_ghz(i.max_ratio as f32 / 10.);
    ui.set_turbo_supported(i.base > 0);
    ui.set_freq_cap_supported(i.base > 0);
    ui.set_co_supported(false);
    ui.set_oc_unlocked(false);
    // Секции применяются службой только при подтверждённых пробах (Info):
    // напряжение 0x150, BD PROCHOT 0x1FC, EPP 0x774. Исходные значения —
    // из реальных регистров; сохранённые в config восстановит
    // apply_config_to_ui (вызывается сразу после baseline).
    ui.set_hwp_available(i.hwp);
    ui.set_fivr_unlocked(i.fivr);
    if i.fivr {
        ui.set_voltage_offset_mv(i.voltage_current);
    }
    if i.hwp {
        ui.set_epp_value(i.epp_current as i32);
    }
    ui.set_bd_supported(i.bd);
    let r = i.stock.map(msr::turbo_ratios).unwrap_or([i.max_ratio; 8]);
    ui.set_ratio_1(r[0] as i32);
    ui.set_ratio_2(r[1] as i32);
    ui.set_ratio_3(r[2] as i32);
    ui.set_ratio_4(r[3] as i32);
    ui.set_ratio_5(r[4] as i32);
    ui.set_ratio_6(r[5] as i32);
    ui.set_ratio_7(r[6] as i32);
    ui.set_ratio_8(r[7] as i32);
}
