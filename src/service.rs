//! Версия протокола 1. Только локальный клиент с SID, подтверждённым при установке.
//! Ни путей, ни команд ОС, ни произвольных адресов регистров в протоколе нет.
use super::{
    app_state,
    backend::{self, AmdBackend, CpuBackend, IntelBackend},
    control,
    driver::{Driver, Vendor},
    msr, power,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicPtr, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{Pipes::*, Services::*, Threading::*},
};
type Res<T> = Result<T, String>;
const NAME: &str = "RustyThrottleHardwareV1";
const PIPE: &str = r"\\.\pipe\RustyThrottleHardwareV1";
const LIMIT: usize = 16384;
fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn last() -> String {
    std::io::Error::last_os_error().to_string()
}
pub fn protected_dir() -> Res<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
            .map_err(|e| e.to_string())?;
        let path = p.to_string().map_err(|e| e.to_string());
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0.cast()));
        Ok(PathBuf::from(path?).join("RustyThrottle Service"))
    }
}
pub fn sid() -> Res<String> {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(last());
        }
        let mut buf = [0usize; 128];
        let mut size = 0;
        let result = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut size,
        );
        CloseHandle(token);
        if result == 0 {
            return Err("Не удалось определить SID".into());
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut p = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut p) == 0 {
            return Err(last());
        }
        let value = windows::core::PWSTR(p)
            .to_string()
            .map_err(|e| e.to_string());
        LocalFree(p.cast());
        value
    }
}
fn valid_sid(s: &str) -> bool {
    s.len() < 160
        && (s.starts_with("S-1-5-21-") || s.starts_with("S-1-12-1-"))
        && s[2..].split('-').all(|n| {
            !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) && n.parse::<u32>().is_ok()
        })
}
struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}
fn manager(rights: u32) -> Res<Sc> {
    let h = unsafe { OpenSCManagerW(null(), null(), rights) };
    if h.is_null() {
        Err(last())
    } else {
        Ok(Sc(h))
    }
}
pub fn service_pid() -> Res<u32> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    unsafe {
        let h = OpenServiceW(scm.0, w(NAME).as_ptr(), SERVICE_QUERY_STATUS);
        if h.is_null() {
            return Err(last());
        }
        let svc = Sc(h);
        let mut status: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut len = 0;
        if QueryServiceStatusEx(
            svc.0,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of_val(&status) as u32,
            &mut len,
        ) == 0
        {
            return Err(last());
        }
        Ok(status.dwProcessId)
    }
}
fn old_logon(xml: &str, program_data: &std::path::Path) -> bool {
    let path = program_data.join(r"RustyThrottle\RustyThrottle.exe");
    xml.lines().any(|l| {
        l.trim()
            .eq_ignore_ascii_case(&format!("<Command>{}</Command>", path.display()))
    }) && xml
        .lines()
        .any(|l| l.trim() == "<Arguments>--minimized</Arguments>")
        && xml.matches("<Exec>").count() == 1
}
// Только во время явной установки администратором. Задачу можно включить обратно.
pub fn retire_legacy_task() -> Res<()> {
    use std::os::windows::process::CommandExt;
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramData, FOLDERID_System, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
    };
    let known = |id| unsafe {
        let p = SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
        let path = p.to_string().map_err(|e| e.to_string());
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0.cast()));
        path.map(PathBuf::from)
    };
    let tool = known(FOLDERID_System)?.join("schtasks.exe");
    let run = |args: &[&str]| {
        std::process::Command::new(&tool)
            .args(args)
            .creation_flags(0x08000000)
            .output()
            .map_err(|e| e.to_string())
    };
    let out = run(&["/Query", "/TN", r"\RustyThrottle", "/XML"])?;
    if !out.status.success() {
        return Ok(());
    }
    let bytes = out.stdout;
    let xml = if bytes.contains(&0) {
        String::from_utf16_lossy(
            &bytes
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if !old_logon(&xml, &known(FOLDERID_ProgramData)?) {
        return Err("Путь прежней версии не подтверждён, задача оставлена без изменений".into());
    }
    if !run(&["/Change", "/TN", r"\RustyThrottle", "/Disable"])?
        .status
        .success()
    {
        return Err("Не удалось отключить старый автозапуск".into());
    }
    Ok(())
}
pub fn install(user: &str) -> Res<()> {
    use std::os::windows::fs::MetadataExt;
    if !super::is_elevated() || !valid_sid(user) {
        return Err("Требуется подтверждение администратора и SID пользователя".into());
    }
    let scm = manager(SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT)?;
    let dir = protected_dir()?;
    if dir.exists() {
        if dir
            .symlink_metadata()
            .map_err(|e| e.to_string())?
            .file_attributes()
            & FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err("Недопустимый каталог службы".into());
        }
        if service_pid().is_ok() {
            return Err("Служба уже установлена. Проверьте её состояние и пользователя.".into());
        }
        return Err("Каталог службы уже существует. Проверьте предыдущую установку.".into());
    }
    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
    let exe = dir.join("Hardware.exe");
    let result = (|| -> Res<()> {
        std::fs::copy(std::env::current_exe().map_err(|e| e.to_string())?, &exe)
            .map_err(|e| e.to_string())?;
        drop(Driver::open(super::driver::detect_vendor())?);
        let command = w(&format!("\"{}\" --service {user}", exe.display()));
        unsafe {
            let h = CreateServiceW(
                scm.0,
                w(NAME).as_ptr(),
                w("RustyThrottle Hardware").as_ptr(),
                SERVICE_START | DELETE,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            );
            if h.is_null() {
                return Err(last());
            }
            let svc = Sc(h);
            if StartServiceW(svc.0, 0, null()) == 0 {
                let e = last();
                DeleteService(svc.0);
                return Err(e);
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(dir.join("PawnIO_setup.exe"));
    if result.is_err() {
        let _ = std::fs::remove_file(exe);
        let _ = std::fs::remove_dir(dir);
    }
    result
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Info {
    pub amd: bool,
    pub base: u32,
    pub tdp: u32,
    pub tj: u32,
    pub max_ratio: u32,
    pub stock: Option<u64>,
    pub pl: Option<(f32, f32)>,
    pub target: Option<u32>,
    pub limits: bool,
    pub line: String,
    // Возможности, подтверждённые пробами «чтение + no-op запись» в службе:
    // HWP 0x774 (EPP), FIVR 0x150 (напряжение), BD PROCHOT 0x1FC.
    // #[serde(default)] — старый клиент/служба не падают на новых полях.
    #[serde(default)]
    pub hwp: bool,
    #[serde(default)]
    pub fivr: bool,
    #[serde(default)]
    pub bd: bool,
    #[serde(default)]
    pub voltage_current: i32,
    #[serde(default)]
    pub epp_current: u8,
}
#[derive(Serialize, Deserialize, Default)]
pub struct Sample {
    pub temp: Option<f32>,
    pub watts: Option<f32>,
    pub therm: u64,
    pub cores: Vec<u32>,
    pub cap: u32,
    pub notice: String,
}
#[derive(Serialize, Deserialize)]
pub enum Request {
    Info,
    Sample(bool),
    Apply(control::Settings),
    Close,
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Info(Info),
    Sample(Sample),
    Applied(Vec<String>, String),
    Closed,
}
pub fn validate(s: &control::Settings, i: &Info) -> Res<()> {
    let bad = || "Параметры вне допустимого диапазона службы".to_owned();
    // Регистры записываются службой только при подтверждённой пробе при старте
    // движка: напряжение — 0x150 (−120..+50 мВ, как в UI), BD PROCHOT — 0x1FC,
    // EPP — 0x774 (HWP). Пресеты клиент хранит в своём config — службе не нужны.
    if s.voltage_offset_mv
        .is_some_and(|v| !i.fivr || !(-120..=50).contains(&v))
        || s.bd_prochot_off.is_some_and(|_| !i.bd)
        || s.epp.is_some_and(|_| !i.hwp)
        || !s.presets.is_empty()
        || s.tctl_target
            .is_some_and(|v| !i.amd || !(70..=95).contains(&v))
        || s.tcc_offset
            .is_some_and(|v| i.amd || v > 40 || i.tj.saturating_sub(v as u32) < 60)
    {
        return Err(bad());
    }
    if let Some(r) = s.turbo_ratios {
        if r.iter().any(|&v| v == 0 || v as u32 > i.max_ratio.min(80)) {
            return Err(bad());
        }
    }
    let max = if i.amd {
        65.
    } else if i.tdp <= 18 {
        32.
    } else {
        (i.tdp as f64 * 2.).clamp(75., 600.)
    };
    match (s.pl1, s.pl2) {
        (None, None) => {}
        (Some(a), Some(b)) if i.limits && (5.0..=max).contains(&a) && (a..=max).contains(&b) => {}
        _ => return Err(bad()),
    }
    Ok(())
}
struct Engine {
    st: Arc<control::AppState>,
    info: Info,
    notice: Arc<std::sync::Mutex<String>>,
}
impl Engine {
    fn new() -> Res<Self> {
        let vendor = super::driver::detect_vendor();
        let d = Driver::open_existing(vendor)?;
        let st = app_state(control::Settings::default());
        let mut i = Info::default();
        let backend: Arc<dyn CpuBackend> = if vendor == Vendor::Amd {
            let b = AmdBackend::init(&d).unwrap_or_else(|_| AmdBackend::fallback());
            i.amd = true;
            i.tj = 95;
            i.base = b.base_mhz(&st);
            i.limits = b.caps().limits_supported;
            let mobile = backend::mobile_amd(std::arch::x86_64::__cpuid(1).eax) || i.limits;
            i.tdp = super::amd_tdp(b.stapm_limit(), mobile);
            i.max_ratio = 60;
            Arc::new(b)
        } else {
            let n100 = msr::cpu_name().split_whitespace().any(|v| v == "N100");
            let target = d.read_msr(msr::MSR_TEMPERATURE_TARGET).ok();
            i.tj = target
                .map(msr::tjmax_from_target)
                .unwrap_or(100)
                .clamp(60, 150);
            i.target = target
                .filter(|v| !msr::tcc_locked(*v))
                .map(|v| i.tj.saturating_sub(msr::tcc_offset(v) as u32));
            i.base = d
                .read_msr(msr::MSR_PLATFORM_INFO)
                .map(|v| ((v >> 8) & 255) as u32 * 100)
                .unwrap_or(0);
            if n100 && i.base == 0 {
                i.base = 800
            }
            if let Ok(u) = d.read_msr(msr::MSR_RAPL_POWER_UNIT) {
                let unit = msr::power_unit(u);
                i.tdp = d
                    .read_msr(msr::MSR_PKG_POWER_INFO)
                    .map(|v| ((v & 0x7fff) as f64 * unit).round() as u32)
                    .unwrap_or(0);
                if let Ok(v) = d.read_msr(msr::MSR_PKG_POWER_LIMIT) {
                    let (a, b, locked) = msr::parse_pkg_power_limit(v, unit);
                    i.pl = Some((a as f32, b as f32));
                    i.limits = !locked;
                }
            }
            if n100 && !(1..=15).contains(&i.tdp) {
                i.tdp = 6
            }
            i.stock = d
                .read_msr(msr::MSR_TURBO_RATIO_LIMIT)
                .ok()
                .filter(|v| !n100 && *v != 0);
            i.max_ratio = if n100 {
                34
            } else {
                i.stock
                    .map(|v| *msr::turbo_ratios(v).iter().max().unwrap())
                    .unwrap_or(0)
                    .max(i.base / 100)
            };
            i.line = super::read_limits_line(&d);
            // Пробы возможностей: «чтение + no-op запись того же значения».
            // Регистр закрыт BIOS или модулем — флаг false, секция UI молчит.
            // HWP 0x774 (какой EPP в стоке), FIVR 0x150 (текущее смещение мВ),
            // BD PROCHOT 0x1FC — как в admin-ветке, всё на cpu 0.
            let hwp = msr::on_cpu(0, || {
                d.read_msr(msr::MSR_HWP_REQUEST)
                    .ok()
                    .filter(|&v| d.write_msr(msr::MSR_HWP_REQUEST, v).is_ok())
            });
            i.hwp = hwp.is_some();
            i.epp_current = hwp.map(msr::hwp_epp).unwrap_or(0);
            *st.hwp_stock.lock().unwrap() = hwp;
            if let Ok(cur) = msr::on_cpu(0, || -> Result<i32, String> {
                let cur = msr::oc_read_offset(&d, msr::OC_DOMAIN_CORE)?;
                msr::oc_write_offset(&d, msr::OC_DOMAIN_CORE, cur)?;
                Ok(cur)
            }) {
                i.fivr = true;
                i.voltage_current = cur;
                st.fivr_unlocked.store(true, Ordering::Relaxed);
            }
            if msr::on_cpu(0, || -> Result<bool, String> {
                let cur = d.read_msr(msr::MSR_POWER_CTL)?;
                d.write_msr(msr::MSR_POWER_CTL, cur)?;
                Ok(d.read_msr(msr::MSR_POWER_CTL)? == cur)
            })
            .unwrap_or(false)
            {
                i.bd = true;
                st.bd_prochot_unlocked.store(true, Ordering::Relaxed);
            }
            Arc::new(IntelBackend::new())
        };
        *st.base_mhz.lock().unwrap() = i.base;
        *st.tjmax.lock().unwrap() = i.tj;
        *st.stock_ratios.lock().unwrap() = i.stock;
        *st.stock_tdp.lock().unwrap() = i.tdp;
        *st.driver.lock().unwrap() = Some(d);
        let _ = st.backend.set(backend);
        let notice = Arc::new(std::sync::Mutex::new(String::new()));
        let output = notice.clone();
        control::spawn_watchdog(st.clone(), move |text| *output.lock().unwrap() = text);
        Ok(Self {
            st,
            info: i,
            notice,
        })
    }
    fn disconnect(&self) {
        control::set_keep_alive(&self.st, false);
        let _guard = self.st.driver.lock().unwrap();
        *self.st.settings.lock().unwrap() = control::Settings::default();
        power::reset_session();
        control::FREQ_CAP_MHZ.store(0, Ordering::Relaxed);
        self.notice.lock().unwrap().clear();
    }
    fn process(&self, r: Request) -> Res<Reply> {
        let guard = self.st.driver.lock().unwrap();
        let d = guard.as_ref().unwrap();
        let b = self.st.backend.get().unwrap();
        match r {
            Request::Info => Ok(Reply::Info(self.info.clone())),
            Request::Sample(details) => {
                let (temp, watts) = b.read_telemetry(d, &self.st);
                let cores = if details && !self.info.amd {
                    b.core_temps(d, msr::logical_count().min(16) as usize, self.info.tj)
                } else {
                    Vec::new()
                };
                let therm = if self.info.amd {
                    0
                } else {
                    d.read_msr(msr::MSR_IA32_THERM_STATUS).unwrap_or(0)
                };
                Ok(Reply::Sample(Sample {
                    temp,
                    watts,
                    therm,
                    cores,
                    cap: control::FREQ_CAP_MHZ.load(Ordering::Relaxed),
                    notice: std::mem::take(&mut *self.notice.lock().unwrap()),
                }))
            }
            Request::Apply(s) => {
                validate(&s, &self.info)?;
                let _guard = control::lock_apply();
                let mut lines = Vec::new();
                power::force_next();
                b.apply(d, &s, &self.st, &mut |v| lines.push(v));
                *self.st.settings.lock().unwrap() = s.clone();
                control::set_keep_alive(&self.st, s.keep_alive);
                self.notice.lock().unwrap().clear();
                Ok(Reply::Applied(
                    lines,
                    if self.info.amd {
                        String::new()
                    } else {
                        super::read_limits_line(d)
                    },
                ))
            }
            Request::Close => Ok(Reply::Closed),
        }
    }
}

fn create_pipe(name: &str, user: &str) -> Res<File> {
    if !valid_sid(user) {
        return Err("Недопустимый SID".into());
    }
    // Без FILE_CREATE_PIPE_INSTANCE. Клиенту нужны только SYNCHRONIZE, READ_DATA, WRITE_DATA, READ_ATTRIBUTES.
    let acl = w(&format!("D:P(A;;GA;;;SY)(A;;0x00100083;;;{user})"));
    unsafe {
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(last());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = CreateNamedPipeW(
            w(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            32768,
            32768,
            500,
            &sa,
        );
        let err = last();
        LocalFree(sd);
        if h == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        Ok(File::from_raw_handle(h))
    }
}
fn send<T: Serialize>(f: &mut File, obj: &T) -> Res<()> {
    let mut bytes = serde_json::to_vec(obj).map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("Слишком большой запрос".into());
    }
    bytes.push(b'\n');
    f.write_all(&bytes).map_err(|e| e.to_string())
}
fn receive<T: serde::de::DeserializeOwned>(f: &mut File, timeout: Duration) -> Res<T> {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut data = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let mut n = 0;
        if Instant::now() >= deadline {
            return Err("Истекло время ответа службы".into());
        }
        if unsafe {
            PeekNamedPipe(
                f.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut n,
                null_mut(),
            )
        } == 0
        {
            return Err(last());
        }
        if n == 0 {
            std::thread::sleep(Duration::from_millis(
                if started.elapsed().as_millis() > 250 {
                    100
                } else {
                    20
                },
            ));
            continue;
        }
        let len = (n as usize).min(buf.len());
        f.read_exact(&mut buf[..len]).map_err(|e| e.to_string())?;
        data.extend_from_slice(&buf[..len]);
        if data.len() > LIMIT + 1 {
            return Err("Слишком длинное сообщение".into());
        }
        if data.last() == Some(&b'\n') {
            return serde_json::from_slice(&data).map_err(|e| e.to_string());
        }
    }
}
fn open_pipe(name: &str, pid: u32) -> Res<File> {
    let f = OpenOptions::new()
        .access_mode(0x00100083)
        .security_qos_flags(SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT)
        .open(name)
        .map_err(|e| e.to_string())?;
    let mut actual = 0;
    if unsafe { GetNamedPipeServerProcessId(f.as_raw_handle(), &mut actual) } == 0
        || actual != pid
        || pid == 0
    {
        return Err("Не подтверждён процесс службы".into());
    }
    Ok(f)
}
pub fn connect() -> Res<File> {
    open_pipe(PIPE, service_pid()?)
}
pub fn call(f: &mut File, r: Request) -> Res<Reply> {
    send(f, &r)?;
    receive::<Res<Reply>>(f, Duration::from_secs(5))?
}
fn serve(mut pipe: File) {
    let mut engine = None;
    loop {
        if unsafe { ConnectNamedPipe(pipe.as_raw_handle(), null_mut()) } == 0
            && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED
        {
            unsafe {
                DisconnectNamedPipe(pipe.as_raw_handle());
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        while let Ok(request) = receive::<Request>(&mut pipe, Duration::from_secs(12)) {
            if matches!(request, Request::Close) {
                break;
            }
            if engine.is_none() {
                match Engine::new() {
                    Ok(e) => engine = Some(e),
                    Err(e) => {
                        let _ = send(&mut pipe, &Res::<Reply>::Err(e));
                        std::thread::sleep(Duration::from_millis(150));
                        break;
                    }
                }
            }
            if send(&mut pipe, &engine.as_ref().unwrap().process(request)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(e) = &engine {
            e.disconnect()
        }
        unsafe {
            DisconnectNamedPipe(pipe.as_raw_handle());
        }
    }
}
static STATUS: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(null_mut());
fn report(state: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    unsafe {
        SetServiceStatus(STATUS.load(Ordering::Acquire), &status);
    }
}
unsafe extern "system" fn handler(code: u32) {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        report(SERVICE_STOP_PENDING);
        power::reset_on_exit();
        report(SERVICE_STOPPED);
        std::process::exit(0);
    }
}
unsafe extern "system" fn start(_: u32, _: *mut *mut u16) {
    let status = RegisterServiceCtrlHandlerW(w(NAME).as_ptr(), Some(handler));
    if status.is_null() {
        return;
    }
    STATUS.store(status, Ordering::Release);
    let user = std::env::args().nth(2).unwrap_or_default();
    if let Ok(pipe) = create_pipe(PIPE, &user) {
        report(SERVICE_RUNNING);
        serve(pipe)
    }
    report(SERVICE_STOPPED);
}
pub fn run() {
    let mut name = w(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(start),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_legacy_task_matches() {
        let path = std::path::Path::new(r"C:\ProgramData");
        let xml = r"<Exec>
          <Command>C:\ProgramData\RustyThrottle\RustyThrottle.exe</Command>
          <Arguments>--minimized</Arguments>
        </Exec>";
        assert!(old_logon(xml, path));
        assert!(!old_logon(&xml.replace("Throttle.exe", "Other.exe"), path));
        assert!(!old_logon(&xml.replace("--minimized", "--install"), path));
        assert!(!old_logon(&xml.repeat(2), path));
    }
    #[test]
    fn rejects_untrusted_settings() {
        let i = Info {
            tdp: 6,
            limits: true,
            max_ratio: 34,
            tj: 100,
            ..Default::default()
        };
        let mut s = control::Settings::default();
        s.pl1 = Some(6.);
        s.pl2 = Some(8.);
        assert!(validate(&s, &i).is_ok());
        s.pl2 = Some(900.);
        assert!(validate(&s, &i).is_err());
        s.pl2 = Some(8.);
        // Пробы не подтверждены — напряжение/BD/EPP отвергаются службой
        s.bd_prochot_off = Some(true);
        assert!(validate(&s, &i).is_err());
        s.bd_prochot_off = None;
        s.voltage_offset_mv = Some(-50);
        assert!(validate(&s, &i).is_err());
        s.voltage_offset_mv = None;
        s.epp = Some(128);
        assert!(validate(&s, &i).is_err());
        s.epp = None;
        assert!(!valid_sid("S-1-5-21-1)(A;;GA;;;WD"));
        // Пробы подтверждены: допустимые значения проходят, вне диапазона — нет
        let full = Info {
            fivr: true,
            hwp: true,
            bd: true,
            ..i
        };
        s.voltage_offset_mv = Some(-50);
        s.epp = Some(128);
        s.bd_prochot_off = Some(true);
        assert!(validate(&s, &full).is_ok());
        s.voltage_offset_mv = Some(80);
        assert!(validate(&s, &full).is_err());
        s.voltage_offset_mv = Some(-120);
        assert!(validate(&s, &full).is_ok());
        s.voltage_offset_mv = Some(50);
        assert!(validate(&s, &full).is_ok());
    }
    #[test]
    fn local_protocol_without_hardware() {
        let name = format!(r"\\.\pipe\RustyThrottleTest{}", std::process::id());
        let mut f = create_pipe(&name, &sid().unwrap()).unwrap();
        let worker = std::thread::spawn(move || {
            unsafe {
                ConnectNamedPipe(f.as_raw_handle(), null_mut());
            }
            assert!(matches!(
                receive::<Request>(&mut f, Duration::from_secs(2)).unwrap(),
                Request::Info
            ));
            send(
                &mut f,
                &Res::Ok(Reply::Info(Info {
                    base: 3200,
                    ..Default::default()
                })),
            )
            .unwrap();
            let _ = receive::<Request>(&mut f, Duration::from_secs(1));
        });
        let mut client = open_pipe(&name, std::process::id()).unwrap();
        assert!(matches!(call(&mut client,Request::Info).unwrap(),Reply::Info(i) if i.base==3200));
        drop(client);
        worker.join().unwrap();
    }
}
