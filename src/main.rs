
mod auth;
mod content;
mod routes;
mod templates;
mod trust;

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use axum_server::tls_rustls::RustlsConfig;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};

use rcgen::{
    BasicConstraints,
    CertificateParams,
    DistinguishedName,
    DnType,
    ExtendedKeyUsagePurpose,
    IsCa,
    Issuer,
    KeyPair,
    KeyUsagePurpose,
    SanType,
};

use time::{Duration, OffsetDateTime};

use tracing_subscriber::{
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

#[derive(Clone)]
pub struct AppState {
    pub base_dir: PathBuf,
    pub ip: String,
    pub port: u16,
    pub content_path: PathBuf,
}

// =====================================================
// 1. Read setup.ini
// =====================================================

fn load_setup(
    base_dir: &Path,
) -> (String, u16, Vec<String>) {
    let path = base_dir.join("config").join("setup.ini");

    let mut ip = "127.0.0.1".to_string();
    let mut port: u16 = 5000;

    let mut san_list = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ];

    if let Ok(content) = std::fs::read_to_string(&path) {
        for line in content.lines() {
            let line = line.trim();

            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with(';')
            {
                continue;
            }

            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim().to_lowercase();

                let value = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim();

                match key.as_str() {
                    "ip" if !value.is_empty() => {
                        ip = value.to_string();
                    }

                    "port" => {
                        if let Ok(p) = value.parse::<u16>() {
                            if p != 0 {
                                port = p;
                            }
                        }
                    }

                    "san" => {
                        san_list = value
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }

                    _ => {}
                }
            }
        }
    } else {
        std::fs::create_dir_all(
            path.parent().unwrap()
        ).ok();

        let default = r#"ip = "127.0.0.1"
port = 5000
san = "localhost,127.0.0.1"
# 自動將 Root CA 匯入 Firefox 信任庫
install_ca = true
# 啟動後自動以 Firefox 開啟本站
open_browser = true
# firefox = "C:\Program Files\Mozilla Firefox\firefox.exe"
# firefox_profile = ""
"#;

        std::fs::write(&path, default).ok();

        tracing::info!("Created default setup.ini");
    }

    if let Ok(value) = std::env::var("CMS_IP") {
        if !value.trim().is_empty() {
            ip = value.trim().to_string();
        }
    }

    if let Ok(value) = std::env::var("CMS_PORT") {
        if let Ok(p) = value.parse::<u16>() {
            if p != 0 {
                port = p;
            }
        }
    }

    if let Ok(value) = std::env::var("CMS_SAN") {
        san_list = value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    tracing::info!(
        "CMS configuration: ip={}, port={}, san={:?}",
        ip,
        port,
        san_list
    );

    (ip, port, san_list)
}

// =====================================================
// 2. Application root directory
// =====================================================

fn get_application_root()
    -> Result<PathBuf, Box<dyn std::error::Error>>
{
    let exe_path = std::env::current_exe()?;

    let exe_dir = exe_path
        .parent()
        .ok_or("Cannot determine executable directory")?;

    let app_root = exe_dir
        .parent()
        .ok_or("Cannot determine parent directory")?;

    Ok(app_root.to_path_buf())
}

// =====================================================
// 3. Certificate directory
// =====================================================

fn get_certificate_dir(
    app_root: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {

    // 憑證放在固定的使用者目錄：重新解壓縮、搬移專案或 cargo clean
    // 都不會產生新的 Root CA，瀏覽器只需匯入一次。
    let cert_dir = std::env::var_os("CMS_CERT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| user_config_dir().map(|d| d.join("cms-rust").join("certs")))
        .unwrap_or_else(|| app_root.join("certs"));

    std::fs::create_dir_all(&cert_dir)?;

    Ok(cert_dir)
}

/// Windows: %APPDATA%；Linux / macOS: $HOME/.config
fn user_config_dir() -> Option<PathBuf> {
    let name = if cfg!(windows) { "APPDATA" } else { "HOME" };
    let base = PathBuf::from(std::env::var_os(name).filter(|v| !v.is_empty())?);

    Some(if cfg!(windows) { base } else { base.join(".config") })
}

// =====================================================
// 4. Private key permissions
// =====================================================

#[cfg(unix)]
fn restrict_private_key(
    path: &Path,
) -> std::io::Result<()> {

    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(0o600),
    )
}

#[cfg(not(unix))]
fn restrict_private_key(
    _path: &Path,
) -> std::io::Result<()> {
    Ok(())
}

/// 私鑰檔案從建立的瞬間就只允許擁有者讀寫。
fn write_private_key(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)?;
    restrict_private_key(path)
}

// =====================================================
// 5. Create Root CA
// =====================================================

fn create_root_ca()
    -> Result<(String, String), Box<dyn std::error::Error>>
{
    let mut params = CertificateParams::default();

    params.distinguished_name = DistinguishedName::new();

    // 每個 CA 使用不同名稱。同名但金鑰不同的舊 CA 若留在瀏覽器中，
    // 會造成「Peer's certificate has an invalid signature」。
    let mut suffix = [0u8; 4];
    getrandom::getrandom(&mut suffix)?;

    params.distinguished_name.push(
        DnType::CommonName,
        format!("CMS-Rust Root CA {}", hex::encode(suffix)),
    );

    params.distinguished_name.push(
        DnType::OrganizationName,
        "CMS-Rust",
    );

    params.distinguished_name.push(
        DnType::CountryName,
        "TW",
    );

    params.is_ca = IsCa::Ca(
        BasicConstraints::Unconstrained,
    );

    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];

    let now = OffsetDateTime::now_utc();

    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(3650);

    let ca_key = KeyPair::generate()?;

    let ca_cert = params.self_signed(&ca_key)?;

    Ok((
        ca_cert.pem(),
        ca_key.serialize_pem(),
    ))
}

// =====================================================
// 6. Load or create Root CA
// =====================================================

fn load_or_create_root_ca(
    cert_dir: &Path,
) -> Result<(Issuer<'static, KeyPair>, String), Box<dyn std::error::Error>>
{
    // 多個網站同時首次啟動時，避免各自產生 CA 並互相覆蓋
    let _lock = trust::lock(cert_dir, "ca.lock")?;

    let ca_cert_path = cert_dir.join("ca_cert.pem");
    let ca_key_path = cert_dir.join("ca_key.pem");

    let cert_exists = ca_cert_path.exists();
    let key_exists = ca_key_path.exists();

    let (cert_pem, key_pem) = match (cert_exists, key_exists) {

        (true, true) => {
            tracing::info!("Loading existing Root CA");

            (
                std::fs::read_to_string(&ca_cert_path)?,
                std::fs::read_to_string(&ca_key_path)?,
            )
        }

        (false, false) => {
            tracing::info!("Creating new Root CA");

            let (cert, key) = create_root_ca()?;

            std::fs::write(&ca_cert_path, &cert)?;
            write_private_key(&ca_key_path, key.as_bytes())?;

            (cert, key)
        }

        _ => {
            return Err(
                "Root CA certificate or private key is missing. \
                 Restore the matching CA files before continuing."
                    .into()
            );
        }
    };

    // rcgen 0.14 parses an existing CA certificate directly into an
    // Issuer. CertificateParams::from_ca_cert_pem was removed from the
    // public API, so do not attempt to reconstruct CertificateParams here.
    // Keep the existing CA key and certificate together when constructing
    // the issuer used to sign the server certificate.
    let ca_key = KeyPair::from_pem(&key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(&cert_pem, ca_key)?;

    tracing::info!("Root CA loaded");

    Ok((issuer, cert_pem))
}

// =====================================================
// 7. Build Subject Alternative Names
// =====================================================

fn build_server_sans(
    bind_ip: &str,
    configured_sans: &[String],
) -> Result<Vec<SanType>, Box<dyn std::error::Error>> {

    let mut names = BTreeSet::<String>::new();

    names.insert("localhost".to_string());
    names.insert("127.0.0.1".to_string());

    if let Ok(addr) = bind_ip.parse::<IpAddr>() {

        if !addr.is_unspecified() {
            names.insert(addr.to_string());
        }

    } else {
        names.insert(bind_ip.to_string());
    }

    for item in configured_sans {

        let name = item.trim();

        if name.is_empty() {
            continue;
        }

        if let Ok(addr) = name.parse::<IpAddr>() {

            if addr.is_unspecified() {
                return Err(
                    format!(
                        "Unspecified IP cannot be used as SAN: {}",
                        name
                    ).into()
                );
            }

            names.insert(addr.to_string());

        } else {

            if name.contains("://")
                || name.contains('/')
                || name.contains(':')
                || name.contains('*')
            {
                return Err(
                    format!("Invalid DNS SAN: {}", name).into()
                );
            }

            names.insert(name.to_lowercase());
        }
    }

    let mut sans = Vec::new();

    for name in names {

        if let Ok(addr) = name.parse::<IpAddr>() {

            sans.push(SanType::IpAddress(addr));

        } else {

            sans.push(
                SanType::DnsName(name.try_into()?)
            );
        }
    }

    tracing::info!(
        "Generated SAN entries: {:?}",
        sans
    );

    Ok(sans)
}

// =====================================================
// 8. Generate HTTPS Server Certificate
// =====================================================

fn generate_server_certificate(
    bind_ip: &str,
    configured_sans: &[String],
    ca_issuer: &Issuer<'_, KeyPair>,
) -> Result<(Vec<u8>, Vec<u8>), Box<dyn std::error::Error>> {

    let mut params = CertificateParams::default();

    params.distinguished_name = DistinguishedName::new();

    params.distinguished_name.push(
        DnType::CommonName,
        "CMS-Rust HTTPS Server",
    );

    params.distinguished_name.push(
        DnType::OrganizationName,
        "CMS-Rust",
    );

    params.is_ca = IsCa::NoCa;

    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
    ];

    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
    ];

    params.use_authority_key_identifier_extension = true;

    params.subject_alt_names = build_server_sans(
        bind_ip,
        configured_sans,
    )?;

    let now = OffsetDateTime::now_utc();

    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(90);

    let server_key = KeyPair::generate()?;

    let server_cert = params.signed_by(
        &server_key,
        ca_issuer,
    )?;

    Ok((
        server_cert.pem().into_bytes(),
        server_key.serialize_pem().into_bytes(),
    ))
}

/// 用磁碟上的 CA 憑證實際驗證剛簽出的伺服器憑證（含簽章與效期）。
/// ca_cert.pem 與 ca_key.pem 不成對時，在啟動階段就會發現。
fn verify_server_certificate(
    ca_pem: &str,
    server_pem: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let ca = CertificateDer::from_pem_slice(ca_pem.as_bytes())
        .map_err(|e| format!("無法解析 CA 憑證: {:?}", e))?;
    let server = CertificateDer::from_pem_slice(server_pem)
        .map_err(|e| format!("無法解析伺服器憑證: {:?}", e))?;

    tracing::info!("Root CA SHA-256: {}", hex::encode(Sha256::digest(&ca)));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca)?;

    // 明確指定加密提供者（不帶 provider 的 builder() 已被棄用）
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());

    let verifier =
        WebPkiServerVerifier::builder_with_provider(std::sync::Arc::new(roots), provider)
            .build()?;

    verifier
        .verify_server_cert(
            &server,
            &[],
            &ServerName::try_from("localhost")?,
            &[],
            UnixTime::now(),
        )
        .map_err(|e| {
            format!(
                "伺服器憑證驗證失敗（ca_cert.pem 與 ca_key.pem 可能不成對）: {}",
                e
            )
        })?;

    Ok(())
}

// =====================================================
// 9. Main
// =====================================================

#[tokio::main]
async fn main() {

    // Logging

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(
                    |_| "cms_rust=info,tower_http=info".into(),
                ),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Application root

    let app_root = get_application_root()
        .expect("Cannot determine application root directory");

    tracing::info!(
        "Application root: {}",
        app_root.display()
    );

    // Certificate directory

    let cert_dir = get_certificate_dir(&app_root)
        .expect("Cannot create certificate directory");

    // CMS base directory

    let current_dir = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."));

    let base_dir = if current_dir.join("config").exists() {

        current_dir

    } else if let Ok(exe) = std::env::current_exe() {

        let parent = exe
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or(current_dir.clone());

        if parent.join("config").exists() {
            parent
        } else {
            current_dir
        }

    } else {
        current_dir
    };

    for dir in &[
        "config",
        "content",
        "static",
        "images",
        "downloads",
    ] {
        std::fs::create_dir_all(
            base_dir.join(dir)
        ).ok();
    }

    let config_dir = base_dir.join("config");

    // Initialize content

    let content_path = config_dir.join("content.htm");

    if !content_path.exists() {

        let _ = std::fs::write(
            &content_path,
            r#"<h1>About</h1>
<p>Welcome to CMS-Rust.</p>
<h2>Features</h2>
<p>Edit and generate static site.</p>
<h1>Second</h1>
<p>Another page.</p>
"#,
        );
    }

    if !config_dir.join("sitetitle").exists() {
        if let Err(e) = auth::save_sitetitle(&base_dir, "Dialog") {
            tracing::warn!("無法寫入 sitetitle: {}", e);
        }
    }

    if auth::check_password(&base_dir, "admin") {
        tracing::warn!("目前仍使用預設密碼 admin，請立即到 Config 變更");
    }

    // Setup

    let (bind_ip, port, san_list) =
        load_setup(&base_dir);

    // Cookie 不區分 port，同在 localhost 的網站需使用不同名稱
    auth::set_cookie_port(port);

    // AppState

    let state = AppState {
        base_dir: base_dir.clone(),
        content_path,
        ip: bind_ip.clone(),
        port,
    };

    // 本站為同源應用，不需要 CORS
    let app = routes::create_router(state);

    // Bind address

    let ip_addr: IpAddr = bind_ip
        .parse()
        .unwrap_or_else(|_| {
            tracing::warn!("ip \"{}\" 不是有效的 IP 位址，改用 127.0.0.1", bind_ip);
            "127.0.0.1".parse().unwrap()
        });

    let addr = SocketAddr::from((
        ip_addr,
        port,
    ));

    // Root CA

    let (ca_issuer, ca_pem) = load_or_create_root_ca(
        &cert_dir
    ).unwrap_or_else(|e| {

        tracing::error!(
            "Root CA initialization failed: {}",
            e
        );

        panic!("Cannot initialize Root CA");
    });

    // Generate server certificate

    let (cert_pem, key_pem) =
        generate_server_certificate(
            &bind_ip,
            &san_list,
            &ca_issuer,
        )
        .unwrap_or_else(|e| {

            tracing::error!(
                "Server certificate generation failed: {}",
                e
            );

            panic!("Cannot generate HTTPS certificate");
        });

    verify_server_certificate(&ca_pem, &cert_pem)
        .unwrap_or_else(|e| {
            tracing::error!("{}", e);
            panic!("Certificate verification failed");
        });

    // Save server certificate

    let server_cert_path =
        cert_dir.join(format!("server_cert_{}.pem", port));

    let server_key_path =
        cert_dir.join(format!("server_key_{}.pem", port));

    std::fs::write(
        &server_cert_path,
        &cert_pem,
    ).expect("Cannot save server certificate");

    write_private_key(&server_key_path, &key_pem)
        .expect("Cannot save server private key");

    // Rustls configuration

    let config = RustlsConfig::from_pem(
        cert_pem,
        key_pem,
    )
    .await
    .expect("Failed to create RustlsConfig");

    // 伺服器憑證效期 90 天：長時間執行時每 30 天自動換發並熱載入
    {
        let config = config.clone();
        let cert_dir = cert_dir.clone();
        let server_cert_path = server_cert_path.clone();
        let server_key_path = server_key_path.clone();
        let bind_ip = bind_ip.clone();
        let san_list = san_list.clone();

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30 * 24 * 60 * 60)).await;

                let renewed = load_or_create_root_ca(&cert_dir)
                    .and_then(|(ca, ca_pem)| {
                        let pair = generate_server_certificate(&bind_ip, &san_list, &ca)?;
                        verify_server_certificate(&ca_pem, &pair.0)?;
                        Ok(pair)
                    })
                    .map_err(|e| e.to_string());

                match renewed {
                    Ok((cert, key)) => {
                        if let Err(e) = std::fs::write(&server_cert_path, &cert)
                            .and_then(|_| write_private_key(&server_key_path, &key))
                        {
                            tracing::warn!("無法儲存新憑證: {}", e);
                        }
                        if let Err(e) = config.reload_from_pem(cert, key).await {
                            tracing::error!("憑證熱載入失敗: {}", e);
                        }
                    }
                    Err(e) => tracing::error!("憑證換發失敗: {}", e),
                }
            }
        });
    }

    // Start server
    // 先佔用 port：成功之後才開啟瀏覽器，避免開到另一個網站

    let listener = std::net::TcpListener::bind(addr)
        .and_then(|l| {
            l.set_nonblocking(true)?;
            Ok(l)
        })
        .unwrap_or_else(|e| {
            tracing::error!(
                "無法使用 {}（{}）。請在此網站的 config/setup.ini 改用其他 port",
                addr,
                e
            );
            std::process::exit(1);
        });

    tracing::info!(
        "CMS-Rust HTTPS listening on: {}",
        addr
    );

    tracing::info!(
        "Root CA: {}",
        cert_dir.join("ca_cert.pem").display()
    );

    tracing::info!(
        "Server certificate: {}",
        server_cert_path.display()
    );

    tracing::info!(
        "Certificate SAN: {:?}",
        san_list
    );

    tracing::info!(
        "CMS config: {}",
        config_dir.display()
    );

    let url = trust::site_url(ip_addr, port);
    tracing::info!("網站網址: {}", url);

    if trust::is_restricted_port(port) {
        tracing::warn!("Firefox 禁止連線 port {}，請改用其他 port（例如 5000-5009）", port);
    }

    let options = trust::load_options(&base_dir);
    trust::install_root_ca(&cert_dir, &ca_pem, &options);
    // listener 已就緒，瀏覽器的連線會排隊等候伺服器接收
    trust::open_firefox(cert_dir.clone(), url, options);

    axum_server::from_tcp_rustls(
        listener,
        config,
    )
    .serve(app.into_make_service())
    .await
    .unwrap();
}
