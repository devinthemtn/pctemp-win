//! "Check for updates": looks up the latest GitHub release, and on request downloads its
//! `pctemp.exe`, checks it against the SHA-256 digest GitHub publishes for the asset, and
//! swaps it in for the running program. Nothing here runs unless the user asks.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::core::PCWSTR;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST_API: &str = "https://api.github.com/repos/devinthemtn/pctemp-win/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/devinthemtn/pctemp-win/releases";
const ASSET: &str = "pctemp.exe";
/// Far above the ~0.5 MB program; guards against downloading something unexpected.
const MAX_DOWNLOAD: usize = 32 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// Without the leading "v", e.g. "0.8.0".
    pub version: String,
    pub url: String,
    pub size: usize,
    /// Lowercase hex.
    pub sha256: String,
}

/// What the background thread reports back to the window.
#[derive(Debug)]
pub enum Outcome {
    UpToDate,
    Available(Release),
    Installed(PathBuf),
    Failed(String),
}

/// Looks up the latest release.
pub fn check() -> Outcome {
    let body = match get(LATEST_API, "Accept: application/vnd.github+json\r\n") {
        Ok(b) => b,
        Err(e) => return Outcome::Failed(format!("Couldn't reach GitHub: {e}")),
    };
    match parse_release(&String::from_utf8_lossy(&body)) {
        Some(r) if is_newer(&r.version, CURRENT) => Outcome::Available(r),
        Some(_) => Outcome::UpToDate,
        None => Outcome::Failed("The latest release has no verifiable pctemp.exe.".into()),
    }
}

/// Downloads and verifies the release, then puts it in place of the running program.
pub fn download_and_install(r: &Release) -> Outcome {
    let bytes = match get(&r.url, "") {
        Ok(b) => b,
        Err(e) => return Outcome::Failed(format!("The download failed: {e}")),
    };
    if bytes.len() != r.size || sha256_hex(&bytes).as_deref() != Some(r.sha256.as_str()) {
        return Outcome::Failed("The download didn't match GitHub's checksum, so it wasn't installed.".into());
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(format!("Couldn't find the running program: {e}")),
    };
    match install(&exe, &bytes) {
        Ok(()) => Outcome::Installed(exe),
        Err(e) => Outcome::Failed(format!("Couldn't replace {}: {e}", exe.display())),
    }
}

/// `pctemp.exe` -> `pctemp.exe.<ext>`, next to it.
fn sibling(exe: &Path, ext: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(ext);
    exe.with_file_name(name)
}

/// Writes `exe.new`, moves the running `exe` aside to `exe.old` (Windows allows renaming
/// a running program, not overwriting it), then moves `exe.new` into its place.
fn install(exe: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let new = sibling(exe, "new");
    let old = sibling(exe, "old");
    let _ = std::fs::remove_file(&old);
    std::fs::write(&new, bytes)?;
    if let Err(e) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    Ok(())
}

/// Removes the `.old` copy a previous update left behind. The old process may still be
/// exiting when the new one starts, so this retries for a few seconds in the background.
pub fn clean_up_old() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = sibling(&exe, "old");
    if !old.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            if std::fs::remove_file(&old).is_ok() || !old.exists() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Picks the version and the `pctemp.exe` asset out of GitHub's "latest release" JSON.
/// Without a SHA-256 digest the download can't be checked, so that counts as no release.
pub fn parse_release(json: &str) -> Option<Release> {
    let v: Value = serde_json::from_str(json).ok()?;
    let version = v["tag_name"].as_str()?.trim_start_matches('v').to_string();
    let asset = v["assets"].as_array()?.iter().find(|a| a["name"] == ASSET)?;
    let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(Release {
        version,
        url: asset["browser_download_url"].as_str()?.to_string(),
        size: asset["size"].as_u64()? as usize,
        sha256,
    })
}

/// "0.10.0" is newer than "0.9.9"; a leading "v" is ignored.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0)).collect()
    };
    let (mut a, mut b) = (parts(latest), parts(current));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a > b
}

pub fn sha256_hex(data: &[u8]) -> Option<String> {
    let mut out = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) }.ok().ok()?;
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

/// `https://host/path` -> (host, /path). Only HTTPS is accepted.
fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    match rest.find('/') {
        Some(i) => Some((&rest[..i], &rest[i..])),
        None => Some((rest, "/")),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void) -> Result<Handle, String> {
        if h.is_null() { Err(windows::core::Error::from_thread().message()) } else { Ok(Handle(h)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// HTTPS GET through WinHTTP (system proxy settings, follows redirects). Returns the body
/// of a 200 response.
fn get(url: &str, headers: &str) -> Result<Vec<u8>, String> {
    let (host, path) = split_url(url).ok_or("not an https URL")?;
    let err = |e: windows::core::Error| e.message();
    unsafe {
        let agent = wide(&format!("pctemp/{CURRENT}"));
        let session = Handle::new(WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 30_000).map_err(err)?;
        let host = wide(host);
        let connect = Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), INTERNET_DEFAULT_HTTPS_PORT, 0))?;
        let path = wide(path);
        let request = Handle::new(WinHttpOpenRequest(
            connect.0,
            windows::core::w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let headers: Vec<u16> = headers.encode_utf16().collect();
        let headers = (!headers.is_empty()).then_some(&headers[..]);
        WinHttpSendRequest(request.0, headers, None, 0, 0, 0).map_err(err)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(err)?;

        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
        .map_err(err)?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }

        let mut body = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            WinHttpReadData(request.0, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut read).map_err(err)?;
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&buf[..read as usize]);
            if body.len() > MAX_DOWNLOAD {
                return Err("the response is too large".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATEST: &str = r#"{
        "tag_name": "v0.7.1",
        "html_url": "https://github.com/devinthemtn/pctemp-win/releases/tag/v0.7.1",
        "assets": [
            {"name": "notes.txt", "size": 1, "digest": null,
             "browser_download_url": "https://example.invalid/notes.txt"},
            {"name": "pctemp.exe", "size": 431616,
             "digest": "sha256:723ed9315420ff15278588b3978860098797e12e2e4b8d0c059cfc2b6471e485",
             "browser_download_url": "https://github.com/devinthemtn/pctemp-win/releases/download/v0.7.1/pctemp.exe"}
        ]
    }"#;

    #[test]
    fn parses_the_latest_release() {
        let r = parse_release(LATEST).unwrap();
        assert_eq!(r.version, "0.7.1");
        assert_eq!(r.size, 431616);
        assert_eq!(r.sha256, "723ed9315420ff15278588b3978860098797e12e2e4b8d0c059cfc2b6471e485");
        assert_eq!(r.url, "https://github.com/devinthemtn/pctemp-win/releases/download/v0.7.1/pctemp.exe");
    }

    #[test]
    fn a_release_without_a_checkable_exe_is_ignored() {
        assert_eq!(parse_release(&LATEST.replace("pctemp.exe\"", "other.exe\"")), None);
        assert_eq!(parse_release(&LATEST.replace("sha256:723e", "md5:723e")), None);
        assert_eq!(parse_release(&LATEST.replace("\"digest\": \"sha256", "\"no_digest\": \"sha256")), None);
        assert_eq!(parse_release("not json"), None);
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(is_newer("0.8.0", "0.7.1"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("1.0", "0.99.99"));
        assert!(!is_newer("v0.7.1", "0.7.1"));
        assert!(!is_newer("0.7.0", "0.7.1"));
    }

    #[test]
    fn sha256_matches_the_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn urls_split_into_host_and_path() {
        assert_eq!(split_url("https://api.github.com/repos/x"), Some(("api.github.com", "/repos/x")));
        assert_eq!(split_url("https://example.com"), Some(("example.com", "/")));
        assert_eq!(split_url("http://example.com/"), None);
    }

    /// Talks to GitHub: `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn the_live_release_downloads_and_verifies() {
        let body = get(LATEST_API, "Accept: application/vnd.github+json\r\n").unwrap();
        let r = parse_release(&String::from_utf8_lossy(&body)).unwrap();
        let exe = get(&r.url, "").unwrap();
        assert_eq!(exe.len(), r.size);
        assert_eq!(sha256_hex(&exe).unwrap(), r.sha256);
        assert!(matches!(check(), Outcome::UpToDate | Outcome::Available(_)));
    }

    #[test]
    fn install_swaps_the_files_and_keeps_the_old_one_aside() {
        let dir = std::env::temp_dir().join(format!("pctemp-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pctemp.exe");
        std::fs::write(&exe, b"old").unwrap();
        install(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(sibling(&exe, "old")).unwrap(), b"old");
        assert!(!sibling(&exe, "new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
