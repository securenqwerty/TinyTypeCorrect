//! GitHub release auto-update checker (Windows only runtime).

use serde_json::Value;

pub const GITHUB_LATEST_API: &str =
    "https://api.github.com/repos/securenqwerty/TinyTypeCorrect/releases/latest";
pub const WINDOWS_INSTALLER_ASSET: &str = "TinyTypeCorrect-Setup.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub download_url: String,
}

/// Parse a semantic version string such as `"v0.2.1"` or `"0.2.1-beta"` into `(major, minor, patch)`.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch_raw = parts.next()?;
    let patch_num = patch_raw.split(['-', '+']).next()?;
    let patch = patch_num.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

/// Return `true` when `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Verify that a download URL belongs to this GitHub repository or GitHub release asset CDN.
pub fn is_trusted_download_url(url: &str) -> bool {
    url.starts_with("https://github.com/securenqwerty/TinyTypeCorrect/")
        || url.starts_with("https://objects.githubusercontent.com/")
        || url.starts_with("https://release-assets.githubusercontent.com/")
}

/// Parse GitHub Releases `/latest` JSON payload and extract the Windows installer release info.
pub fn parse_latest_release(json: &str) -> Option<ReleaseInfo> {
    let root: Value = serde_json::from_str(json).ok()?;
    let tag = root.get("tag_name")?.as_str()?.trim();
    if tag.is_empty() {
        return None;
    }
    let assets = root.get("assets")?.as_array()?;

    let mut fallback_exe: Option<String> = None;
    for asset in assets {
        let Some(name) = asset.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = asset.get("browser_download_url").and_then(Value::as_str) else {
            continue;
        };
        if !is_trusted_download_url(url) {
            continue;
        }
        if name.eq_ignore_ascii_case(WINDOWS_INSTALLER_ASSET) {
            return Some(ReleaseInfo {
                version: tag.to_owned(),
                download_url: url.to_owned(),
            });
        }
        if fallback_exe.is_none() && name.to_ascii_lowercase().ends_with(".exe") {
            fallback_exe = Some(url.to_owned());
        }
    }

    fallback_exe.map(|download_url| ReleaseInfo {
        version: tag.to_owned(),
        download_url,
    })
}

#[cfg(windows)]
mod win {
    use super::*;
    use anyhow::{bail, Context, Result};
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::ptr::null_mut;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Networking::WinInet::{
        InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetReadFile,
        INTERNET_FLAG_RELOAD, INTERNET_FLAG_SECURE, INTERNET_OPEN_TYPE_PRECONFIG,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO,
    };

    const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);
    const INITIAL_DELAY: Duration = Duration::from_secs(5);

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn http_get_bytes(url: &str) -> Result<Vec<u8>> {
        let ua = to_wide(&format!("TinyTypeCorrect/{}", env!("CARGO_PKG_VERSION")));
        let url_w = to_wide(url);
        let headers = to_wide("Accept: application/vnd.github+json\r\n");

        // SAFETY: valid null-terminated UTF-16 strings passed to WinINet.
        unsafe {
            let internet = InternetOpenW(
                ua.as_ptr(),
                INTERNET_OPEN_TYPE_PRECONFIG,
                null_mut(),
                null_mut(),
                0,
            );
            if internet.is_null() {
                bail!("InternetOpenW failed");
            }

            let handle = InternetOpenUrlW(
                internet,
                url_w.as_ptr(),
                headers.as_ptr(),
                u32::MAX,
                INTERNET_FLAG_RELOAD | INTERNET_FLAG_SECURE,
                0,
            );
            if handle.is_null() {
                InternetCloseHandle(internet);
                bail!("InternetOpenUrlW failed for {url}");
            }

            let mut out = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let mut read: u32 = 0;
                let ok = InternetReadFile(
                    handle,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut read,
                );
                if ok == 0 {
                    InternetCloseHandle(handle);
                    InternetCloseHandle(internet);
                    bail!("InternetReadFile failed");
                }
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..read as usize]);
            }

            InternetCloseHandle(handle);
            InternetCloseHandle(internet);
            Ok(out)
        }
    }

    fn download_to_file(url: &str, path: &Path) -> Result<()> {
        if !is_trusted_download_url(url) {
            bail!("untrusted update URL: {url}");
        }
        let bytes = http_get_bytes(url)?;
        if bytes.is_empty() {
            bail!("downloaded installer is empty");
        }
        fs::write(path, &bytes).with_context(|| format!("cannot write {}", path.display()))?;
        Ok(())
    }

    fn prompt_update_dialog(current: &str, latest: &str) -> bool {
        let title = to_wide("TinyTypeCorrect — доступно обновление");
        let text = to_wide(&format!(
            "Доступна новая версия TinyTypeCorrect: {latest} (сейчас установлена v{current}).\n\nСкачать и установить обновление сейчас?"
        ));
        // SAFETY: valid null-terminated UTF-16 strings passed to MessageBoxW.
        let res = unsafe {
            MessageBoxW(
                null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONINFORMATION | MB_SETFOREGROUND,
            )
        };
        res == IDYES
    }

    fn show_error_dialog(msg: &str) {
        let title = to_wide("TinyTypeCorrect — ошибка обновления");
        let text = to_wide(msg);
        // SAFETY: valid null-terminated UTF-16 strings passed to MessageBoxW.
        unsafe {
            MessageBoxW(
                null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
            );
        }
    }

    pub fn spawn_windows_update_checker() {
        let _ = thread::Builder::new()
            .name("tinytc-updater".into())
            .spawn(|| {
                thread::sleep(INITIAL_DELAY);
                let current = env!("CARGO_PKG_VERSION");
                let mut declined_version: Option<String> = None;

                loop {
                    if let Ok(bytes) = http_get_bytes(GITHUB_LATEST_API) {
                        if let Ok(json) = std::str::from_utf8(&bytes) {
                            if let Some(info) = parse_latest_release(json) {
                                if is_newer_version(current, &info.version)
                                    && declined_version.as_deref() != Some(info.version.as_str())
                                {
                                    if prompt_update_dialog(current, &info.version) {
                                        let safe_ver: String = info
                                            .version
                                            .chars()
                                            .filter(|c| {
                                                c.is_ascii_alphanumeric() || *c == '.' || *c == '-'
                                            })
                                            .collect();
                                        let path = std::env::temp_dir()
                                            .join(format!("TinyTypeCorrect-Setup-{safe_ver}.exe"));
                                        match download_to_file(&info.download_url, &path) {
                                            Ok(()) => {
                                                match Command::new(&path)
                                                    .args([
                                                        "/SILENT",
                                                        "/CLOSEAPPLICATIONS",
                                                        "/RESTARTAPPLICATIONS",
                                                    ])
                                                    .spawn()
                                                {
                                                    Ok(_) => std::process::exit(0),
                                                    Err(err) => show_error_dialog(&format!(
                                                        "Не удалось запустить установщик:\n{err}"
                                                    )),
                                                }
                                            }
                                            Err(err) => show_error_dialog(&format!(
                                                "Не удалось скачать обновление:\n{err}"
                                            )),
                                        }
                                    } else {
                                        declined_version = Some(info.version);
                                    }
                                }
                            }
                        }
                    }
                    thread::sleep(CHECK_INTERVAL);
                }
            });
    }
}

#[cfg(windows)]
pub use win::spawn_windows_update_checker;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_semver_versions() {
        assert_eq!(parse_version("0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("V2.10.4-rc1"), Some((2, 10, 4)));
        assert_eq!(parse_version("invalid"), None);
        assert_eq!(parse_version("1.2"), None);
    }

    #[test]
    fn compares_versions_properly() {
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.1.0", "bad"));
    }

    #[test]
    fn validates_trusted_download_urls() {
        assert!(is_trusted_download_url(
            "https://github.com/securenqwerty/TinyTypeCorrect/releases/download/v0.2.0/TinyTypeCorrect-Setup.exe"
        ));
        assert!(is_trusted_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123"
        ));
        assert!(is_trusted_download_url(
            "https://release-assets.githubusercontent.com/123"
        ));
        assert!(!is_trusted_download_url(
            "https://evil.example/TinyTypeCorrect-Setup.exe"
        ));
        assert!(!is_trusted_download_url(
            "http://github.com/securenqwerty/TinyTypeCorrect/releases/download/v0.2.0/TinyTypeCorrect-Setup.exe"
        ));
    }

    #[test]
    fn parses_github_release_json_with_exact_and_fallback_assets() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "assets": [
                {
                    "name": "tinytypecorrect_0.2.0_amd64.deb",
                    "browser_download_url": "https://github.com/securenqwerty/TinyTypeCorrect/releases/download/v0.2.0/tinytypecorrect_0.2.0_amd64.deb"
                },
                {
                    "name": "TinyTypeCorrect-Setup.exe",
                    "browser_download_url": "https://github.com/securenqwerty/TinyTypeCorrect/releases/download/v0.2.0/TinyTypeCorrect-Setup.exe"
                }
            ]
        }"#;
        let info = parse_latest_release(json).unwrap();
        assert_eq!(info.version, "v0.2.0");
        assert!(info.download_url.ends_with("TinyTypeCorrect-Setup.exe"));

        let fallback_json = r#"{
            "tag_name": "v0.3.0",
            "assets": [
                {
                    "name": "custom-setup.exe",
                    "browser_download_url": "https://github.com/securenqwerty/TinyTypeCorrect/releases/download/v0.3.0/custom-setup.exe"
                }
            ]
        }"#;
        let fb = parse_latest_release(fallback_json).unwrap();
        assert_eq!(fb.version, "v0.3.0");
        assert!(fb.download_url.ends_with("custom-setup.exe"));

        let untrusted_json = r#"{
            "tag_name": "v0.9.0",
            "assets": [
                {
                    "name": "TinyTypeCorrect-Setup.exe",
                    "browser_download_url": "https://attacker.invalid/setup.exe"
                }
            ]
        }"#;
        assert!(parse_latest_release(untrusted_json).is_none());
    }
}
