//! Обновление с GitHub Releases по мотивам RustShoter (update.rs): единственное,
//! что программа берёт из сети. Проверка — последний релиз через API; обновление —
//! скачать exe, текущий переименовать в `.old`, новый на его место, перезапуск.
//! Сеть — WinHTTP (прокси системы, без новых крейтов).

use std::path::{Path, PathBuf};

/// Репозиторий программы на GitHub (исходники и релизы — один открытый репозиторий).
pub const REPO: &str = "Ubronies/RustyThrottle";
pub const PAGE: &str = "https://github.com/Ubronies/RustyThrottle";
const NOT_FOUND: &str = "GitHub ответил 404";

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// «0.2.0» без «v»
    pub version: String,
    /// ссылка на exe среди файлов релиза (только нашего репозитория)
    pub exe_url: Option<String>,
    pub digest: Option<String>,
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
    let asset = v
        .get("assets")?
        .as_array()?
        .iter()
        .find(|a| a["browser_download_url"] == expected);
    let digest = asset
        .and_then(|a| a["digest"].as_str())
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    Some(Release {
        version: tag[1..].to_string(),
        exe_url: asset.map(|_| expected),
        digest,
    })
}

pub fn verify(bytes: &[u8], digest: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(bytes)) != digest {
        return Err("SHA-256 не совпадает с опубликованным на GitHub".into());
    }
    Ok(())
}

/// GET по https через WinHTTP (прокси системы, редиректы сам). Тело ответа целиком;
/// `progress(скачано, всего)`, всего = 0 — размер неизвестен.
/// Кап тела ответа: exe ~21 МБ, но сервер/прокси может лить что угодно —
/// без лимита медленная отдача копится в память бесконечно.
const BODY_CAP: usize = 256 * 1024 * 1024;

pub fn https_get(url: &str, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let rest = url.strip_prefix("https://").ok_or("только https")?;
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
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
    let err = |what: &str| format!("{what}: ошибка {}", std::io::Error::last_os_error());
    // SAFETY: строки с NUL живут до конца функции, хэндлы закрывает H
    unsafe {
        let s = H(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ));
        if s.0.is_null() {
            return Err(err("WinHTTP"));
        }
        // зависшая сеть — ошибка через полминуты, а не бесконечное «скачиваю»
        if WinHttpSetTimeouts(s.0, 4000, 5000, 5000, 12000) == 0 {
            return Err(err("таймаут WinHTTP"));
        }
        let started = std::time::Instant::now();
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
            if started.elapsed().as_secs() > 150 {
                return Err("Истекло время загрузки".into());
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

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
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

/// Новый exe на место `exe`: текущий → `.old` (запущенный exe переименовать можно, удалить — нет).
pub fn swap_in(exe: &Path, new_bytes: &[u8]) -> Result<(), String> {
    // exe Windows начинается с «MZ»: страница с ошибкой вместо файла не заменит программу
    if new_bytes.len() < 64 * 1024 || !new_bytes.starts_with(b"MZ") {
        return Err("скачался не exe".into());
    }
    if !is_x64_pe(new_bytes) {
        return Err("скачанный exe не для Windows x64".into());
    }
    let tmp = exe.with_extension("exe.new");
    use std::io::Write;
    let mut file =
        std::fs::File::create_new(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    file.write_all(new_bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())?;
    drop(file);
    let old = old_path(exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).map_err(|e| format!("{}: {e}", exe.display()))?;
    if let Err(e) = std::fs::rename(&tmp, exe) {
        // не вышло — вернуть как было, программа не должна пропасть
        let _ = std::fs::rename(&old, exe);
        return Err(format!("{}: {e}", exe.display()));
    }
    Ok(())
}

pub fn install_and_launch(
    exe: &Path,
    bytes: &[u8],
    launch: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let tmp = exe.with_extension("exe.new");
    if tmp.exists() {
        std::fs::remove_file(tmp).map_err(|e| e.to_string())?;
    }
    swap_in(exe, bytes)?;
    if let Err(e) = launch() {
        let old = old_path(exe);
        std::fs::rename(&old, exe)
            .map_err(|cause| format!("{e}. Резервная копия {}: {cause}", old.display()))?;
        return Err(format!("{e}. Восстановлена предыдущая версия"));
    }
    Ok(())
}

/// На старте: убрать `.old`/`.new`, оставшиеся от прошлого обновления.
pub fn cleanup(exe: &Path) {
    let _ = std::fs::remove_file(old_path(exe));
    let _ = std::fs::remove_file(exe.with_extension("exe.new"));
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn failed_launch_restores_old_binary() {
        let d = std::env::temp_dir().join(format!("rt-rollback-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let exe = d.join("RustyThrottle.exe");
        std::fs::write(&exe, b"previous").unwrap();
        assert!(install_and_launch(&exe, &fake_exe(5), || Err("blocked".into())).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"previous");
        std::fs::remove_file(exe).unwrap();
        std::fs::remove_dir(d).unwrap();
    }
    #[test]
    fn swap_replaces_exe_and_keeps_old() {
        let d = std::env::temp_dir().join(format!("rusty-throttle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("RustyThrottle.exe");
        std::fs::write(&exe, b"MZold").unwrap();
        let new = fake_exe(7);
        swap_in(&exe, &new).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"MZold");
        cleanup(&exe);
        assert!(!old_path(&exe).exists());
        // мусор вместо exe — программа не тронута
        assert!(swap_in(&exe, b"<html>not found</html>").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        let _ = std::fs::remove_dir_all(&d);
    }
}
