//! 讓 Firefox 信任本機 Root CA，並在伺服器啟動後開啟頁面。
//!
//! 憑證信任與 port 無關：所有網站共用同一個 Root CA，匯入一次即可。

use std::fs::{File, OpenOptions};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// 跨行程的檔案鎖（需 Rust 1.89+）。
/// 回傳的 File 被 drop 或行程結束時，作業系統會自動解鎖。
pub fn lock(dir: &Path, name: &str) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    file.lock()?;
    Ok(file)
}

pub struct TrustOptions {
    pub install_ca: bool,
    pub open_browser: bool,
    pub firefox: Option<PathBuf>,
    pub firefox_profile: Option<PathBuf>,
}

/// 讀取單一設定：環境變數 CMS_<KEY> 優先，其次 config/setup.ini。
fn setting(ini: &str, key: &str) -> Option<String> {
    let env = std::env::var(format!("CMS_{}", key.to_uppercase())).ok();
    let from_ini = || {
        ini.lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#') && !l.starts_with(';'))
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| v.to_string())
            .last()
    };
    env.or_else(from_ini)
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').trim().to_string())
        .filter(|v| !v.is_empty())
}

fn flag(value: Option<String>) -> bool {
    !matches!(
        value.map(|v| v.to_lowercase()).as_deref(),
        Some("false" | "0" | "no" | "off")
    )
}

pub fn load_options(base_dir: &Path) -> TrustOptions {
    let ini = std::fs::read_to_string(base_dir.join("config").join("setup.ini"))
        .unwrap_or_default();
    TrustOptions {
        install_ca: flag(setting(&ini, "install_ca")),
        open_browser: flag(setting(&ini, "open_browser")),
        firefox: setting(&ini, "firefox").map(PathBuf::from),
        firefox_profile: setting(&ini, "firefox_profile").map(PathBuf::from),
    }
}

/// 瀏覽器要開啟的網址。綁定本機或 0.0.0.0 時一律使用 localhost。
pub fn site_url(ip: IpAddr, port: u16) -> String {
    let host = if ip.is_loopback() || ip.is_unspecified() {
        "localhost".to_string()
    } else if ip.is_ipv6() {
        format!("[{}]", ip)
    } else {
        ip.to_string()
    };
    format!("https://{}:{}/", host, port)
}

/// Firefox（依 Fetch 標準）拒絕連線的 port。
pub fn is_restricted_port(port: u16) -> bool {
    const BLOCKED: &[u16] = &[
        1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95,
        101, 102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161,
        179, 389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563,
        587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060,
        5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
    ];
    BLOCKED.contains(&port)
}

/// 將 Root CA 加入 Firefox 會讀取的信任庫。失敗只記錄警告，不影響伺服器啟動。
pub fn install_root_ca(cert_dir: &Path, ca_pem: &str, options: &TrustOptions) {
    let ca_path = cert_dir.join("ca_cert.pem");
    if !options.install_ca {
        return;
    }
    // 多個網站同時啟動時，只讓一個行程執行匯入
    let _guard = match lock(cert_dir, "trust.lock") {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!("無法取得憑證匯入鎖: {}", e);
            return;
        }
    };
    let id = hex::encode(Sha256::digest(ca_pem.as_bytes()));

    if let Err(e) = platform_install(cert_dir, &ca_path, &id, options) {
        tracing::warn!("自動匯入 Root CA 失敗: {}", e);
        tracing::warn!(
            "請手動匯入：Firefox 設定 → 搜尋「憑證」→ 檢視憑證 → 憑證機構 → 匯入 {}",
            ca_path.display()
        );
    }
}

fn run(command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|e| format!("無法執行 {:?}: {}", command.get_program(), e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{:?} 結束狀態: {}", command.get_program(), status))
    }
}

/// Windows：匯入「目前使用者」的受信任根憑證（不需系統管理員權限）。
#[cfg(windows)]
fn platform_install(
    cert_dir: &Path,
    ca_path: &Path,
    id: &str,
    options: &TrustOptions,
) -> Result<(), String> {
    if let Some(profile) = &options.firefox_profile {
        enable_enterprise_roots(profile)?;
    }

    let marker = cert_dir.join("trusted_windows.txt");
    if std::fs::read_to_string(&marker).is_ok_and(|s| s == id) {
        return Ok(());
    }

    // 使用完整路徑，避免呼叫到 PATH 中同名的 NSS certutil
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let certutil = PathBuf::from(system_root)
        .join("System32")
        .join("certutil.exe");

    tracing::info!("匯入 Root CA；若 Windows 跳出安全性警告，請按「是」");
    run(Command::new(certutil)
        .args(["-user", "-addstore", "Root"])
        .arg(ca_path))?;

    std::fs::write(&marker, id).map_err(|e| e.to_string())?;
    tracing::info!("Root CA 已匯入；若 Firefox 正在執行，請完全關閉後重開一次");
    Ok(())
}

/// macOS：匯入登入鑰匙圈（系統會要求確認）。
#[cfg(target_os = "macos")]
fn platform_install(
    cert_dir: &Path,
    ca_path: &Path,
    id: &str,
    options: &TrustOptions,
) -> Result<(), String> {
    if let Some(profile) = &options.firefox_profile {
        enable_enterprise_roots(profile)?;
    }

    let marker = cert_dir.join("trusted_macos.txt");
    if std::fs::read_to_string(&marker).is_ok_and(|s| s == id) {
        return Ok(());
    }

    let home = std::env::var_os("HOME").ok_or("找不到 HOME")?;
    let keychain = PathBuf::from(home).join("Library/Keychains/login.keychain-db");

    run(Command::new("/usr/bin/security")
        .args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl", "-k"])
        .arg(keychain)
        .arg(ca_path))?;

    std::fs::write(&marker, id).map_err(|e| e.to_string())?;
    tracing::info!("Root CA 已匯入；若 Firefox 正在執行，請完全關閉後重開一次");
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn enable_enterprise_roots(profile: &Path) -> Result<(), String> {
    use std::io::Write;

    const PREF: &str = "user_pref(\"security.enterprise_roots.enabled\", true);";
    let path = profile.join("user.js");
    let current = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("無法讀取 {}: {}", path.display(), e)),
    };
    if current.contains(PREF) {
        return Ok(());
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| write!(f, "\n{}\n", PREF))
        .map_err(|e| format!("無法寫入 {}: {}", path.display(), e))
}

/// Linux：Firefox 使用各 profile 自己的 NSS 資料庫，以 NSS certutil 匯入。
#[cfg(not(any(windows, target_os = "macos")))]
fn platform_install(
    _cert_dir: &Path,
    ca_path: &Path,
    id: &str,
    options: &TrustOptions,
) -> Result<(), String> {
    let mut profiles = Vec::new();

    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for root in [
            ".mozilla/firefox",
            ".config/mozilla/firefox",
            "snap/firefox/common/.mozilla/firefox",
            ".var/app/org.mozilla.firefox/.mozilla/firefox",
            ".var/app/org.mozilla.firefox/config/mozilla/firefox",
        ] {
            if let Ok(entries) = std::fs::read_dir(home.join(root)) {
                profiles.extend(
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.join("cert9.db").is_file()),
                );
            }
        }
    }
    profiles.extend(options.firefox_profile.clone());

    if profiles.is_empty() {
        return Err("找不到 Firefox profile（請先啟動一次 Firefox）".into());
    }

    // 名稱含指紋：不同的 CA 不會互相覆蓋
    let nickname = format!("CMS-Rust Root CA {}", &id[..8]);
    let mut last_error = None;

    for profile in profiles {
        let db = format!("sql:{}", profile.display());

        let exists = Command::new("certutil")
            .args(["-L", "-d", &db, "-n", &nickname])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| {
                format!(
                    "找不到 certutil（Debian/Ubuntu: libnss3-tools；Fedora: nss-tools）: {}",
                    e
                )
            })?
            .success();

        if exists {
            continue;
        }

        match run(Command::new("certutil")
            .args(["-A", "-d", &db, "-n", &nickname, "-t", "C,,", "-i"])
            .arg(ca_path))
        {
            Ok(()) => tracing::info!(
                "Root CA 已匯入 {}（Firefox 若已開啟請重啟一次）",
                profile.display()
            ),
            Err(e) => last_error = Some(e),
        }
    }

    last_error.map_or(Ok(()), Err)
}

fn firefox_command(url: &str, options: &TrustOptions) -> Command {
    let program = options.firefox.clone().or_else(default_firefox);

    // macOS 未指定執行檔時，交給 open 尋找 Firefox
    let mut command = match program {
        Some(path) => Command::new(path),
        None if cfg!(target_os = "macos") => {
            let mut c = Command::new("open");
            c.args(["-a", "Firefox", "--args"]);
            c
        }
        None => Command::new("firefox"),
    };

    if let Some(profile) = &options.firefox_profile {
        command.arg("-profile").arg(profile);
    }
    command.arg("-new-tab").arg(url);
    command
}

fn default_firefox() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|d| PathBuf::from(d).join("Mozilla Firefox").join("firefox.exe"))
        .find(|p| p.is_file())
}

/// 在背景開啟 Firefox；多個網站同時啟動時依序開啟分頁。
pub fn open_firefox(cert_dir: PathBuf, url: String, options: TrustOptions) {
    if !options.open_browser {
        return;
    }
    std::thread::spawn(move || {
        let guard = lock(&cert_dir, "browser.lock").ok();

        let child = firefox_command(&url, &options)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        // 等第一個 Firefox 視窗就緒，避免同時啟動造成「已在執行中」錯誤
        std::thread::sleep(Duration::from_secs(3));
        drop(guard);

        match child {
            Ok(mut c) => {
                let _ = c.wait();
            }
            Err(e) => tracing::warn!("無法啟動 Firefox: {}，請手動開啟 {}", e, url),
        }
    });
}
