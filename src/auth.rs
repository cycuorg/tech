use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::content::atomic_write;

static COOKIE_NAME: OnceLock<String> = OnceLock::new();
const SESSION_TTL: Duration = Duration::from_secs(8 * 60 * 60);

/// 伺服器端 session：token -> 到期時間
static SESSIONS: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn sessions() -> MutexGuard<'static, HashMap<String, Instant>> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cookie 依主機名稱區分、不依 port，因此名稱需包含 port。
pub fn set_cookie_port(port: u16) {
    let _ = COOKIE_NAME.set(format!("cms_session_{}", port));
}

fn cookie_name() -> &'static str {
    COOKIE_NAME.get_or_init(|| "cms_session".to_string())
}

pub fn load_sitetitle(base: &Path) -> String {
    match fs::read_to_string(base.join("config").join("sitetitle")) {
        Ok(s) => {
            let t = s.trim().to_string();
            if t.is_empty() {
                "CMS-Rust".into()
            } else {
                t
            }
        }
        Err(_) => "CMS-Rust".into(),
    }
}

pub fn save_sitetitle(base: &Path, title: &str) -> std::io::Result<()> {
    fs::create_dir_all(base.join("config"))?;
    atomic_write(&base.join("config").join("sitetitle"), title.trim().as_bytes())
}

pub fn encode_password(password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"cmsimde-salt-");
    hasher.update(password.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn load_password_hash(base: &Path) -> String {
    let path = base.join("config").join("config");
    match fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => return s.trim().to_string(),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            // 讀取失敗（權限、I/O 錯誤）時絕不可重設成預設密碼
            tracing::error!("無法讀取密碼檔 {}: {}", path.display(), e);
            return String::new();
        }
    }
    let default = encode_password("admin");
    if let Err(e) = save_password(base, "admin") {
        tracing::error!("無法建立密碼檔: {}", e);
    }
    default
}

pub fn save_password(base: &Path, plain: &str) -> std::io::Result<()> {
    fs::create_dir_all(base.join("config"))?;
    atomic_write(
        &base.join("config").join("config"),
        encode_password(plain).as_bytes(),
    )
}

pub fn check_password(base: &Path, input: &str) -> bool {
    encode_password(input) == load_password_hash(base)
}

/// 取出請求中的 session token。HTTP/2 允許多個 cookie header，需全部檢查。
fn session_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| *name == cookie_name())
        .map(|(_, value)| value)
}

pub fn is_admin(headers: &HeaderMap) -> bool {
    let now = Instant::now();
    let mut map = sessions();
    map.retain(|_, expires| *expires > now);
    session_tokens(headers).any(|t| map.contains_key(t))
}

/// 建立新 session，回傳 Set-Cookie 內容。
pub fn create_session() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)?;
    let token = hex::encode(bytes);
    sessions().insert(token.clone(), Instant::now() + SESSION_TTL);
    Ok(format!(
        "{}={}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
        cookie_name(),
        token,
        SESSION_TTL.as_secs()
    ))
}

pub fn destroy_session(headers: &HeaderMap) {
    let mut map = sessions();
    for token in session_tokens(headers) {
        map.remove(token);
    }
}

/// 變更密碼後，撤銷目前操作者以外的所有 session。
pub fn destroy_other_sessions(headers: &HeaderMap) {
    let keep: Vec<&str> = session_tokens(headers).collect();
    sessions().retain(|token, _| keep.contains(&token.as_str()));
}

pub fn clear_admin_cookie() -> String {
    format!("{}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax", cookie_name())
}
