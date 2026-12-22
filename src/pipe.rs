//! Канал между службой и окнами: по одной строке JSON на сообщение.
//!
//! С той стороны канала может оказаться любая программа пользователя, а служба работает от имени
//! системы. Поэтому канал открыт только тем, кто сидит за этим компьютером, длина сообщений ограничена,
//! а кто пришёл, служба узнаёт у Windows, а не со слов программы.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::IntoRawHandle;
use std::ptr::{null, null_mut};
use std::sync::Arc;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThread, OpenThreadToken};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::config::{Config, Preset};
use crate::engine::{Event, Watch};
use crate::win::{wide, Owned};

/// Самое длинное сообщение. Настройки занимают около 2 КБ, отчёт об ошибке — до 40.
const LIMIT: u64 = 256 * 1024;

/// Читать, писать и ждать. Без права создавать экземпляры канала: иначе программа пользователя
/// могла бы отвечать другим окнам вместо службы.
const CLIENT_RIGHTS: u32 = SYNCHRONIZE | FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES;

/// О чём окно просит службу.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Ask {
    /// Держать профиль; None — вернуть заводские значения.
    Apply(Option<Preset>),
    Watch(Watch),
    TryCurve,
    Save(Config),
    /// Запускать окно при входе в Windows.
    Autostart(bool),
    Update,
    Report,
    /// Человек вышел из программы: вернуть заводские лимиты.
    Leave,
}

/// Что служба говорит окнам.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Tell {
    /// Первое сообщение. `cfg` пуст — настроек ещё нет.
    Hello {
        cfg: Option<Config>,
        /// Учётная запись администратора: только ей можно снижать напряжение.
        admin: bool,
        autostart: bool,
        /// Что случилось с настройками, пока окна не было.
        notice: Option<String>,
    },
    Engine(Event),
    /// Настройки поменяло другое окно или служба приняла их не целиком.
    Config(Config),
    Autostart(bool),
    /// Просьба не выполнена: почему.
    Failed(String),
    Updating {
        share: f32,
        step: usize,
    },
    UpdateFailed(String),
    Report(Result<String, String>),
}

/// Кто на том конце канала.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caller {
    pub session: u32,
    pub admin: bool,
}

/// Один конец канала. Читать и писать можно одновременно из разных потоков.
#[derive(Clone)]
pub struct Pipe(Arc<Owned>);

/// Новый экземпляр канала. `first` — имя ещё не должно быть занято никем.
pub fn listen(name: &str, first: bool) -> Result<Pipe, String> {
    // система и владелец — всё; вошедшие за этим компьютером — читать и писать; сеть и программы
    // в песочнице (низкий уровень) не пройдут
    let acl = wide(&format!(
        "D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;OW)(A;;{CLIENT_RIGHTS:#x};;;IU)S:(ML;;NW;;;ME)"
    ));
    let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: описание прав живёт до создания канала, потом его освобождает LocalFree
    unsafe {
        let mut sd = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(acl.as_ptr(), 1, &mut sd, null_mut())
            == 0
        {
            return Err(io::Error::last_os_error().to_string());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = CreateNamedPipeW(
            wide(name).as_ptr(),
            open,
            PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &sa,
        );
        let e = io::Error::last_os_error();
        LocalFree(sd);
        if h == INVALID_HANDLE_VALUE {
            return Err(e.to_string());
        }
        Ok(Pipe(Arc::new(Owned(h))))
    }
}

/// Подключиться к каналу, который держит процесс `server`: имя могла занять и чужая программа.
pub fn dial(name: &str, server: u32) -> Result<Pipe, String> {
    let f = std::fs::OpenOptions::new()
        .access_mode(CLIENT_RIGHTS)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        // узнать, кто мы, можно; действовать от нашего имени — нет
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)
        .map_err(|e| e.to_string())?;
    let p = Pipe(Arc::new(Owned(f.into_raw_handle().cast())));
    let mut actual = 0;
    // SAFETY: хэндл открыт, выходной параметр
    let ok = unsafe { GetNamedPipeServerProcessId(p.0 .0, &mut actual) } != 0;
    if !ok || actual != server {
        return Err("на канале отвечает чужая программа".into());
    }
    Ok(p)
}

impl Pipe {
    /// Начать операцию и дождаться её конца.
    fn wait(&self, start: impl FnOnce(*mut OVERLAPPED) -> i32) -> io::Result<usize> {
        // SAFETY: структура и событие живут до конца операции: GetOverlappedResult ждёт его
        unsafe {
            let event = Owned(CreateEventW(null(), 1, 0, null()));
            if event.0.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut o: OVERLAPPED = std::mem::zeroed();
            o.hEvent = event.0;
            if start(&mut o) == 0 {
                match GetLastError() {
                    ERROR_IO_PENDING => {}
                    ERROR_PIPE_CONNECTED => return Ok(0),
                    e => return Err(io::Error::from_raw_os_error(e as i32)),
                }
            }
            let mut n = 0;
            if GetOverlappedResult(self.0 .0, &o, &mut n, 1) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n as usize)
        }
    }

    /// Дождаться, пока кто-нибудь подключится.
    pub fn accept(&self) -> io::Result<()> {
        // SAFETY: хэндл канала, структура живёт до конца ожидания
        self.wait(|o| unsafe { ConnectNamedPipe(self.0 .0, o) })
            .map(drop)
    }

    /// Разорвать связь: оба ждущих потока получат ошибку.
    pub fn hang_up(&self) {
        // SAFETY: хэндл открыт; у клиента второй вызов просто вернёт ошибку
        unsafe {
            CancelIoEx(self.0 .0, null());
            DisconnectNamedPipe(self.0 .0);
        }
    }

    /// Из какого сеанса подключились.
    pub fn session(&self) -> Option<u32> {
        let mut s = 0;
        // SAFETY: хэндл открыт, выходной параметр
        (unsafe { GetNamedPipeClientSessionId(self.0 .0, &mut s) } != 0).then_some(s)
    }

    /// Кто подключился. Звать после первого прочитанного сообщения: раньше Windows не отвечает.
    pub fn caller(&self) -> Result<Caller, String> {
        let session = self.session().ok_or("сеанс неизвестен")?;
        // SAFETY: чужие права берём только на время чтения токена и тут же возвращаем свои
        unsafe {
            if ImpersonateNamedPipeClient(self.0 .0) == 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            let mut t = null_mut();
            let ok = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut t) != 0;
            let e = io::Error::last_os_error();
            if RevertToSelf() == 0 {
                // остаться с чужими правами нельзя
                std::process::abort();
            }
            if !ok {
                return Err(e.to_string());
            }
            let admin = is_administrator(&Owned(t));
            Ok(Caller { session, admin })
        }
    }

    pub fn send<T: Serialize>(&self, message: &T) -> io::Result<()> {
        let mut to = self;
        to.write_all(&line(message))
    }

    pub fn lines(&self) -> Lines {
        Lines(BufReader::new(self.clone()))
    }
}

/// Сообщение одной строкой.
pub fn line<T: Serialize>(message: &T) -> Vec<u8> {
    let mut v = serde_json::to_vec(message).expect("сообщение сериализуется");
    v.push(b'\n');
    v
}

/// Входит ли учётная запись в администраторы, даже если сейчас программа работает без их прав.
fn is_administrator(token: &Owned) -> bool {
    let mut admins = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = admins.len() as u32;
    let mut need = 0;
    // SAFETY: буферы нужного размера, выравнивание даёт Vec<usize>
    unsafe {
        if CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            null_mut(),
            admins.as_mut_ptr().cast(),
            &mut size,
        ) == 0
        {
            return false;
        }
        GetTokenInformation(token.0, TokenGroups, null_mut(), 0, &mut need);
        let mut buf = vec![0usize; (need as usize).div_ceil(size_of::<usize>()) + 1];
        let room = size_of_val(&buf[..]) as u32;
        if GetTokenInformation(token.0, TokenGroups, buf.as_mut_ptr().cast(), room, &mut need) == 0 {
            return false;
        }
        let groups = buf.as_ptr().cast::<TOKEN_GROUPS>();
        let list = std::slice::from_raw_parts(
            (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>(),
            (*groups).GroupCount as usize,
        );
        // включена или, без подтверждения UAC, помечена «только для запрета»
        const ENABLED_OR_DENY_ONLY: u32 = 0x4 | 0x10;
        list.iter().any(|g| {
            g.Attributes & ENABLED_OR_DENY_ONLY != 0 && EqualSid(g.Sid, admins.as_ptr().cast_mut().cast()) != 0
        })
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(64 * 1024) as u32;
        // SAFETY: буфер живёт до конца ожидания
        match self.wait(|o| unsafe { ReadFile(self.0 .0, buf.as_mut_ptr(), n, null_mut(), o) }) {
            Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            r => r,
        }
    }
}

impl Write for &Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(64 * 1024) as u32;
        // SAFETY: буфер живёт до конца ожидания
        self.wait(|o| unsafe { WriteFile(self.0 .0, buf.as_ptr(), n, null_mut(), o) })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Lines(BufReader<Pipe>);

impl Lines {
    /// Следующее сообщение. Ошибка — связь кончилась или пришло непонятное.
    pub fn next<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        let mut v = Vec::new();
        (&mut self.0).take(LIMIT).read_until(b'\n', &mut v)?;
        if v.pop() != Some(b'\n') {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(serde_json::from_slice(&v)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(what: &str) -> String {
        format!(r"\\.\pipe\RustyThrottleTest-{what}-{}", std::process::id())
    }

    #[test]
    fn both_sides_talk_at_once_and_windows_names_the_caller() {
        let name = name("talk");
        let server = listen(&name, true).unwrap();
        assert!(listen(&name, true).is_err(), "имя уже занято");
        let s = server.clone();
        let t = std::thread::spawn(move || {
            s.accept().unwrap();
            let mut lines = s.lines();
            assert_eq!(lines.next::<String>().unwrap(), "0.5.0");
            let who = s.caller().unwrap();
            // окно ждёт чтения в другом потоке, а служба в это время пишет
            s.send(&Tell::Autostart(true)).unwrap();
            assert_eq!(lines.next::<Ask>().unwrap(), Ask::Leave);
            who
        });
        let client = dial(&name, std::process::id()).unwrap();
        client.send(&"0.5.0").unwrap();
        assert!(matches!(client.lines().next().unwrap(), Tell::Autostart(true)));
        client.send(&Ask::Leave).unwrap();
        let who = t.join().unwrap();
        assert_eq!(who.session, crate::setup::session(std::process::id()));
    }

    #[test]
    fn stranger_behind_the_name_is_refused() {
        let name = name("stranger");
        let _server = listen(&name, true).unwrap();
        assert!(dial(&name, std::process::id() + 1).is_err());
    }

    #[test]
    fn endless_and_broken_messages_end_the_talk() {
        let name = name("bad");
        for junk in [vec![b'x'; LIMIT as usize + 10], b"{\"Fly\":1}\n".to_vec()] {
            let server = listen(&name, true).unwrap();
            let s = server.clone();
            let t = std::thread::spawn(move || {
                s.accept().unwrap();
                let bad = s.lines().next::<Ask>().is_err();
                s.hang_up();
                bad
            });
            let client = dial(&name, std::process::id()).unwrap();
            let _ = (&client).write_all(&junk);
            assert!(t.join().unwrap());
        }
    }

    #[test]
    fn hanging_up_wakes_a_waiting_reader() {
        let name = name("hang");
        let server = listen(&name, true).unwrap();
        let s = server.clone();
        let t = std::thread::spawn(move || {
            s.accept().unwrap();
            s.lines().next::<Ask>().is_err()
        });
        let _client = dial(&name, std::process::id()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        server.hang_up();
        assert!(t.join().unwrap());
    }
}
