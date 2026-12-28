//! Обновление с GitHub Releases — единственное, что программа берёт из сети. Новый exe встаёт на место
//! прежнего, прежний ждёт рядом, пока новый не откроет своё окно: не открыл — всё возвращается назад.

/// Репозиторий программы на GitHub (исходники и релизы — один открытый репозиторий).
pub const REPO: &str = "Ubronies/RustyThrottle";
pub const PAGE: &str = "https://github.com/Ubronies/RustyThrottle";
/// Открытая половина общего ключа «Rusty Inc», которым подписаны выпуски.
const RELEASE_KEY: [u8; 32] = [
    0xed, 0x48, 0xd4, 0xaf, 0x78, 0x04, 0x9c, 0x3a, 0x37, 0xc2, 0x68, 0x2f,
    0x52, 0x5f, 0xd8, 0x6d, 0x18, 0x51, 0x42, 0x30, 0xe7, 0xfb, 0x8e, 0x6d,
    0xfa, 0x13, 0x64, 0x25, 0x91, 0x32, 0x31, 0xb2,
];
const NOT_FOUND: &str = "GitHub ответил 404";

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// «0.2.0» без «v»
    pub version: String,
    /// ссылка на exe среди файлов релиза (только нашего репозитория)
    pub exe_url: Option<String>,
    pub digest: Option<String>,
    /// ссылка на подпись рядом с exe
    pub sig_url: Option<String>,
}

/// «v1.2.3» / «1.2» → (1, 2, 3); хвост вроде «-beta» отбрасывается.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u32>());
    let major = it.next()?.ok()?;
    let minor = it.next().unwrap_or(Ok(0)).ok()?;
    let patch = it.next().unwrap_or(Ok(0)).ok()?;
    Some((major, minor, patch))
}

/// Версия релиза новее нашей.
pub fn is_newer(release: &str, current: &str) -> bool {
    matches!((parse_version(release), parse_version(current)), (Some(r), Some(c)) if r > c)
}

/// Ответ `releases/latest` → версия и exe. Чужие ссылки не берём: только файлы релизов нашего репозитория.
pub fn parse_release(json: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v.get("tag_name")?.as_str()?;
    parse_version(tag)?;
    if !tag.starts_with('v')
        || !tag[1..].bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || tag.split('.').count() != 3
        || v["draft"] == true
        || v["prerelease"] == true
    {
        return None;
    }
    let expected =
        format!("https://github.com/{REPO}/releases/download/{tag}/RustyThrottle.User.exe");
    let sig_url = format!("{expected}.sig");
    let assets = v.get("assets")?.as_array()?;
    let find = |url: &str| assets.iter().find(|a| a["browser_download_url"] == url);
    let asset = find(&expected);
    let digest = asset
        .and_then(|a| a["digest"].as_str())
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    Some(Release {
        version: tag[1..].to_string(),
        digest,
        sig_url: find(&sig_url).map(|_| sig_url.clone()),
        exe_url: asset.map(|_| expected.clone()),
    })
}

pub fn verify(bytes: &[u8], digest: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(bytes)) != digest {
        return Err("SHA-256 не совпадает с опубликованным на GitHub".into());
    }
    Ok(())
}

/// Файл подписан ключом выпусков — именно как RustyThrottle этой версии: старую сборку за новую не выдать.
fn verify_signature(
    key: &[u8; 32],
    version: &str,
    bytes: &[u8],
    sig: &[u8],
) -> Result<(), String> {
    use sha2::Digest;
    let signed = [format!("RustyThrottle\n{version}\n").as_bytes(), &sha2::Sha256::digest(bytes)[..]].concat();
    let key = ed25519_dalek::VerifyingKey::from_bytes(key).map_err(|e| e.to_string())?;
    let sig = ed25519_dalek::Signature::from_slice(sig).map_err(|_| "Подпись выпуска испорчена")?;
    key.verify_strict(&signed, &sig)
        .map_err(|_| "Подпись выпуска не сошлась".into())
}

/// Больше этого не скачиваем: программа весит два десятка мегабайт.
const BODY_CAP: usize = 256 * 1024 * 1024;

/// GET по https через WinHTTP: системный прокси, перенаправления сам. Тело ответа целиком;
/// `progress(скачано, всего)`, всего = 0 — размер неизвестен.
pub fn https_get(url: &str, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let rest = url.strip_prefix("https://").ok_or("только https")?;
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let w = crate::win::wide;
    let (agent, host_w, path_w, get) = (w("RustyThrottle"), w(host), w(&path), w("GET"));
    let hdr = w("Accept: application/vnd.github+json\r\n");
    struct H(*mut core::ffi::c_void);
    // SAFETY: хэндл WinHTTP закрывается один раз
    impl Drop for H {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }
    let err = |what: &str| match std::io::Error::last_os_error() {
        // у кодов WinHTTP нет описаний в Windows, а смысл у них один
        e if matches!(e.raw_os_error(), Some(12000..=12200)) => {
            format!("Нет связи с GitHub (код {})", e.raw_os_error().unwrap_or(0))
        }
        e => format!("{what}: {e}"),
    };
    // SAFETY: строки с NUL живут до конца функции, хэндлы закрывает H
    unsafe {
        let s = H(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ));
        if s.0.is_null() {
            return Err(err("WinHTTP"));
        }
        // общего срока нет: медленный интернет — не ошибка. Ошибка — когда 20 секунд не приходит ни байта
        if WinHttpSetTimeouts(s.0, 8000, 10000, 10000, 20000) == 0 {
            return Err(err("таймаут WinHTTP"));
        }
        let limit = if host == "api.github.com" {
            2 * 1024 * 1024
        } else {
            BODY_CAP
        };
        let c = H(WinHttpConnect(s.0, host_w.as_ptr(), 443, 0));
        if c.0.is_null() {
            return Err(err("соединение"));
        }
        let r = H(WinHttpOpenRequest(
            c.0,
            get.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if r.0.is_null() {
            return Err(err("запрос"));
        }
        if WinHttpSendRequest(r.0, hdr.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0) == 0 {
            return Err(err("нет связи с GitHub"));
        }
        if WinHttpReceiveResponse(r.0, std::ptr::null_mut()) == 0 {
            return Err(err("нет ответа GitHub"));
        }
        let (mut code, mut len) = (0u32, 4u32);
        WinHttpQueryHeaders(
            r.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut code as *mut u32).cast(),
            &mut len,
            std::ptr::null_mut(),
        );
        if code == 404 {
            return Err(NOT_FOUND.into());
        }
        if code != 200 {
            return Err(format!("GitHub ответил {code}"));
        }
        let (mut total, mut len) = (0u32, 4u32);
        WinHttpQueryHeaders(
            r.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut total as *mut u32).cast(),
            &mut len,
            std::ptr::null_mut(),
        );
        let mut body = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0u32;
            if WinHttpReadData(r.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n) == 0 {
                return Err(err("обрыв загрузки"));
            }
            if n == 0 {
                break;
            }
            if body.len() + n as usize > limit {
                return Err("слишком большой ответ сервера".into());
            }
            body.extend_from_slice(&buf[..n as usize]);
            progress(body.len() as u64, total as u64);
        }
        if total > 0 && body.len() != total as usize {
            return Err("Неполный ответ GitHub".into());
        }
        Ok(body)
    }
}

/// Последний релиз на GitHub; `None` — релизов ещё нет (GitHub отвечает 404).
pub fn latest() -> Result<Option<Release>, String> {
    match https_get(
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        |_, _| {},
    ) {
        Ok(body) => parse_release(&String::from_utf8_lossy(&body))
            .map(Some)
            .ok_or_else(|| "непонятный ответ GitHub".into()),
        Err(e) if e == NOT_FOUND => Ok(None),
        Err(e) => Err(e),
    }
}

/// Заголовок PE: machine (offset e_lfanew+4) — x64 = 0x8664. Чужая архитектура
/// (ARM64-сборка в релизе) проходит gate «MZ», свапается и программа не
/// стартует — проверяем до подмены.
fn is_x64_pe(bytes: &[u8]) -> bool {
    if bytes.len() < 0x40 || !bytes.starts_with(b"MZ") {
        return false;
    }
    let e_lfanew = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    let machine_at = e_lfanew + 4;
    bytes.len() >= machine_at + 2
        && bytes[e_lfanew..e_lfanew + 4] == *b"PE\0\0"
        && u16::from_le_bytes(bytes[machine_at..machine_at + 2].try_into().unwrap()) == 0x8664
}

/// Скачать, проверить и поставить новую версию. Лимиты и окно тем временем работают.
/// `progress` — доля скачанного 0..1.
pub fn install(r: &Release, progress: impl Fn(f32), check: impl Fn()) -> Result<(), String> {
    let url = r
        .exe_url
        .as_deref()
        .ok_or("В выпуске на GitHub нет файла программы")?;
    let digest = r
        .digest
        .as_deref()
        .ok_or("GitHub не сообщил контрольную сумму файла")?;
    let sig_url = r.sig_url.as_deref().ok_or("В выпуске на GitHub нет подписи")?;
    let bytes = https_get(url, |n, all| {
        progress(if all > 0 { n as f32 / all as f32 } else { 0.0 })
    })?;
    check();
    verify(&bytes, digest)?;
    verify_signature(
        &RELEASE_KEY,
        &r.version,
        &bytes,
        &https_get(sig_url, |_, _| {})?,
    )?;
    // страница с ошибкой или сборка под ARM не должны встать на место программы
    if bytes.len() < 64 * 1024 || !is_x64_pe(&bytes) {
        return Err("Скачался не тот файл".into());
    }
    crate::setup::put_exe(&bytes)
}

/// Запустить новую версию и дождаться её знака: дальше она сама сменит службу (`service::take_over`).
/// Не вышло — вернуть прежнюю.
pub fn launch_new() -> Result<(), String> {
    let undo = |e: String| match crate::setup::roll_back(std::process::id()) {
        Ok(()) => Err(format!("{e} Прежняя версия на месте.")),
        Err(x) => Err(format!("{e} Вернуть прежнюю не удалось: {x}")),
    };
    let ready = ready_file(std::process::id());
    let _ = std::fs::remove_file(&ready);
    let mut cmd = std::process::Command::new(crate::setup::exe());
    cmd.current_dir(crate::win::system32())
        .args(["--after-update", &std::process::id().to_string()]);
    // антивирус проверяет новый файл и секунду-другую не даёт его открыть
    let mut child = match crate::win::retry(|| cmd.spawn()) {
        Ok(c) => c,
        Err(e) => return undo(format!("Новая версия не запустилась: {e}.")),
    };
    for _ in 0..300 {
        if ready.exists() {
            return Ok(());
        }
        if let Ok(Some(code)) = child.try_wait() {
            return undo(format!("Новая версия сразу закрылась ({code})."));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    undo("Новая версия не ответила за 30 секунд.".into())
}

/// Файл назван номером прежней копии: так его ждут и окно до 0.5.0, и служба всех следующих версий.
fn ready_file(old: u32) -> std::path::PathBuf {
    let me = std::env::current_exe().unwrap_or_default();
    me.with_file_name(format!("ready-{old}"))
}

/// Новая копия — старой: «я работаю, можешь выходить». Старая ждёт файл рядом с exe.
pub fn tell_ready(old: u32) {
    if let Err(e) = std::fs::write(ready_file(old), b"") {
        crate::win::log(&format!("не сказал прежней копии, что запустился: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    /// Версия 0.2.15 ждёт рядом с exe файл со СВОИМ номером процесса; не дождалась — откатится.
    #[test]
    fn ready_file_is_named_by_the_old_copy() {
        tell_ready(4242);
        let file = std::env::current_exe()
            .unwrap()
            .with_file_name("ready-4242");
        assert!(file.exists());
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn rejects_admin_build() {
        let v = serde_json::json!({"tag_name":"v1.0.0","assets":[{"browser_download_url":
            format!("https://github.com/{REPO}/releases/download/v1.0.0/RustyThrottle.exe")}]});
        assert!(parse_release(&v.to_string()).unwrap().exe_url.is_none());
    }
    #[test]
    fn integrity_and_origin() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify(b"abc", hash).is_ok());
        assert!(verify(b"abd", hash).is_err());
        let release = serde_json::json!({"tag_name":"v1.2.3","assets":[{"browser_download_url":
            format!("https://github.com/{REPO}/releases/download/v1.2.2/RustyThrottle.User.exe")}]});
        assert!(parse_release(&release.to_string())
            .unwrap()
            .exe_url
            .is_none());
    }

    #[test]
    fn signature_binds_version_and_file() {
        use ed25519_dalek::Signer;
        let k = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let key = k.verifying_key().to_bytes();
        let sig = k
            .sign(&[&b"RustyThrottle\n1.0.0\n"[..], &sha2::Sha256::digest(b"exe")[..]].concat())
            .to_bytes();
        assert!(verify_signature(&key, "1.0.0", b"exe", &sig).is_ok());
        assert!(
            verify_signature(&key, "1.0.1", b"exe", &sig).is_err(),
            "старая сборка под новым номером"
        );
        assert!(verify_signature(&key, "1.0.0", b"other", &sig).is_err());
        assert!(
            verify_signature(&RELEASE_KEY, "1.0.0", b"exe", &sig).is_err(),
            "чужой ключ"
        );
        assert!(verify_signature(&key, "1.0.0", b"exe", b"").is_err());
    }

    /// После выкладки: `cargo test --lib live_release -- --ignored`. Тот же путь, что у службы, но без замены файла.
    #[test]
    #[ignore = "качает последний выпуск с GitHub"]
    fn live_release_is_accepted() {
        let r = latest().unwrap().unwrap();
        let get = |url: Option<String>| https_get(&url.unwrap(), |_, _| {}).unwrap();
        let bytes = get(r.exe_url);
        verify(&bytes, &r.digest.unwrap()).unwrap();
        verify_signature(&RELEASE_KEY, &r.version, &bytes, &get(r.sig_url)).unwrap();
        println!("{}: {} байт", r.version, bytes.len());
    }

    /// Та же проверка, что у установленных копий; запускает release.ps1 после подписи.
    #[test]
    #[ignore = "нужна собранная и подписанная программа"]
    fn built_exe_is_signed() {
        let exe = concat!(env!("CARGO_MANIFEST_DIR"), "/publish/RustyThrottle.User.exe");
        let sig = std::fs::read(format!("{exe}.sig")).unwrap();
        verify_signature(
            &RELEASE_KEY,
            env!("CARGO_PKG_VERSION"),
            &std::fs::read(exe).unwrap(),
            &sig,
        )
        .unwrap();
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0)));
        assert_eq!(parse_version("v0.10.0-beta"), Some((0, 10, 0)));
        assert_eq!(parse_version("latest"), None);
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("junk", "0.1.0"));
    }

    #[test]
    fn release_takes_only_our_exe() {
        let j = format!(
            r#"{{"tag_name":"v0.2.0","assets":[
            {{"browser_download_url":"https://evil.example/RustyThrottle.User.exe"}},
            {{"browser_download_url":"https://github.com/{REPO}/releases/download/v0.2.0/notes.txt"}},
            {{"browser_download_url":"https://github.com/{REPO}/releases/download/v0.2.0/RustyThrottle.User.exe"}}]}}"#
        );
        let r = parse_release(&j).unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(
            r.exe_url.as_deref(),
            Some(
                format!(
                    "https://github.com/{REPO}/releases/download/v0.2.0/RustyThrottle.User.exe"
                )
                .as_str()
            )
        );
        assert_eq!(
            parse_release(r#"{"tag_name":"v0.3.0","assets":[]}"#)
                .unwrap()
                .exe_url,
            None
        );
        assert_eq!(parse_release("not json"), None);
        assert_eq!(r.sig_url, None, "подписи в выпуске нет");
        let signed = j.replace("notes.txt", "RustyThrottle.User.exe.sig");
        assert!(parse_release(&signed).unwrap().sig_url.is_some());
    }

    /// Минимальный валидный PE x64 (MZ + DOS-стаб + PE\0\0 + machine 0x8664).
    fn fake_exe(fill: u8) -> Vec<u8> {
        let mut v = vec![0x4Du8, 0x5A];
        v.resize(0x40, fill);
        v[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        v.extend_from_slice(b"PE\0\0");
        v.extend_from_slice(&0x8664u16.to_le_bytes());
        v.resize(70 * 1024, fill);
        v
    }

    #[test]
    fn x64_pe_gate() {
        assert!(is_x64_pe(&fake_exe(7)));
        // ARM64 (0xAA64) в релизе не должен пройти свап — программа бы молча не стартовала
        let mut arm = fake_exe(7);
        let machine_at = 0x40 + 4;
        arm[machine_at..machine_at + 2].copy_from_slice(&0xAA64u16.to_le_bytes());
        assert!(!is_x64_pe(&arm));
        assert!(!is_x64_pe(b"MZ"));
        assert!(!is_x64_pe(&[0u8; 32]));
    }
}
