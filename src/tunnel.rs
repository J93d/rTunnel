use crate::config::TunnelConfig;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyBase64, PublicKeyOrCertificate};
use russh::*;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

const MAX_LOG_ENTRIES: usize = 200;
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            LogLevel::Info => "INFO ",
            LogLevel::Warn => "WARN ",
            LogLevel::Error => "ERROR",
        }
    }
}

struct LoggerInner {
    start_time: Instant,
    entries: VecDeque<String>,
}

pub struct TunnelLogger {
    inner: std::sync::Mutex<LoggerInner>,
    version: AtomicU64,
}

impl Default for TunnelLogger {
    fn default() -> Self {
        Self::new()
    }
}

impl TunnelLogger {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(LoggerInner {
                start_time: Instant::now(),
                entries: VecDeque::with_capacity(64),
            }),
            version: AtomicU64::new(0),
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.start_time = Instant::now();
        inner.entries.clear();
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn log(&self, level: LogLevel, msg: impl AsRef<str>) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let elapsed = inner.start_time.elapsed();
        let total_secs = elapsed.as_secs();
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        let tenths = elapsed.subsec_millis() / 100;
        let line = format!(
            "[+{:02}:{:02}.{}] {} {}",
            mins,
            secs,
            tenths,
            level.as_str(),
            msg.as_ref()
        );
        if inner.entries.len() >= MAX_LOG_ENTRIES {
            inner.entries.pop_front();
        }
        inner.entries.push_back(line);
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn info(&self, msg: impl AsRef<str>) {
        self.log(LogLevel::Info, msg);
    }

    pub fn warn(&self, msg: impl AsRef<str>) {
        self.log(LogLevel::Warn, msg);
    }

    pub fn error(&self, msg: impl AsRef<str>) {
        self.log(LogLevel::Error, msg);
    }

    pub fn snapshot(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.entries.is_empty() {
            String::new()
        } else {
            inner
                .entries
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub enum TunnelError {
    Message(String),
    AuthenticationFailed,
    UnknownHostKey(String, String), // fingerprint, base64_line
}

impl From<String> for TunnelError {
    fn from(s: String) -> Self {
        TunnelError::Message(s)
    }
}

impl From<russh::Error> for TunnelError {
    fn from(e: russh::Error) -> Self {
        TunnelError::Message(e.to_string())
    }
}

impl From<russh::keys::Error> for TunnelError {
    fn from(e: russh::keys::Error) -> Self {
        TunnelError::Message(e.to_string())
    }
}

impl From<std::io::Error> for TunnelError {
    fn from(e: std::io::Error) -> Self {
        TunnelError::Message(e.to_string())
    }
}

pub struct TunnelTelemetry {
    pub start_time: Instant,
    pub tx_bytes: AtomicU64,
    pub rx_bytes: AtomicU64,
}

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts_path: std::path::PathBuf,
    key_error: Arc<Mutex<Option<TunnelError>>>,
    logger: Arc<TunnelLogger>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Extract the public key from the enum (could be a key or certificate)
        let public_key = server_public_key.public_key();

        let mut found = false;

        let pub_key_bytes = public_key.public_key_bytes();
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let b64_key = STANDARD.encode(&pub_key_bytes);

        if let Ok(file) = std::fs::File::open(&self.known_hosts_path) {
            let reader = std::io::BufReader::new(file);
            for line in reader.lines().map_while(Result::ok) {
                if line.contains(&b64_key) {
                    found = true;
                    break;
                }
            }
        }

        if found {
            self.logger.info("Server host key verified against known_hosts");
            return Ok(true);
        }

        // Compute fingerprint
        let mut hasher = Sha256::new();
        hasher.update(pub_key_bytes);
        let hash = hasher.finalize();
        let fingerprint = hash
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        let algorithm = public_key.algorithm();
        let key_type_str = algorithm.as_str(); // e.g., ssh-ed25519

        let port_str = if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        };
        let base64_line = format!("{} {} {}", port_str, key_type_str, b64_key);

        self.logger.warn(format!(
            "Unknown server host key ({}, SHA256: {})",
            key_type_str, fingerprint
        ));

        let mut lock = self.key_error.lock().await;
        *lock = Some(TunnelError::UnknownHostKey(fingerprint, base64_line));

        Ok(false) // Reject to halt connection
    }
}

pub async fn start_tunnel<F: FnOnce() + Send>(
    config: TunnelConfig,
    proxy_pass: Zeroizing<String>,
    is_running: Arc<AtomicBool>,
    telemetry: Arc<TunnelTelemetry>,
    logger: Arc<TunnelLogger>,
    connection_timeout: u64,
    on_auth_success: F,
) -> Result<(), TunnelError> {
    let known_hosts_path = dirs::home_dir()
        .ok_or_else(|| "Cannot determine home directory".to_string())?
        .join(".ssh")
        .join("known_hosts");

    let key_error = Arc::new(Mutex::new(None));

    let handler = ClientHandler {
        host: config.proxy_host.clone(),
        port: config.proxy_port,
        known_hosts_path,
        key_error: key_error.clone(),
        logger: logger.clone(),
    };

    let mut russh_config = russh::client::Config::default();
    russh_config.keepalive_interval = Some(Duration::from_secs(15));
    russh_config.keepalive_max = 3;
    let russh_config = Arc::new(russh_config);

    logger.info(format!(
        "Connecting to {}:{} (timeout: {}s)...",
        config.proxy_host, config.proxy_port, connection_timeout
    ));

    let connect_future = russh::client::connect(
        russh_config,
        (config.proxy_host.as_str(), config.proxy_port),
        handler,
    );
    let connect_result =
        tokio::time::timeout(Duration::from_secs(connection_timeout), connect_future)
            .await
            .map_err(|_| {
                logger.error("Connection timed out");
                TunnelError::Message("Connection timeout".to_string())
            })?;

    // Check if key error was set during connect — must happen before
    // propagating the connect error, because returning Ok(false) from
    // check_server_key causes russh to tear down the connection with a
    // generic error. We want to surface our specific UnknownHostKey error
    // so the UI can show the TOFU accept/reject dialog.
    if let Some(err) = key_error.lock().await.take() {
        return Err(err);
    }

    let mut session = match connect_result {
        Ok(s) => s,
        Err(e) => {
            logger.error(format!("SSH handshake/connect failed: {}", e));
            return Err(e.into());
        }
    };

    // Auth
    let auth_res = if !config.rsa_key_path.is_empty() {
        logger.info(format!(
            "Authenticating as '{}' using private key...",
            config.proxy_username
        ));
        let key_path = std::path::Path::new(&config.rsa_key_path);
        let passphrase = if proxy_pass.is_empty() {
            None
        } else {
            Some(proxy_pass.as_str())
        };
        let key = russh::keys::load_secret_key(key_path, passphrase).map_err(|e| {
            logger.error(format!("Failed to load private key: {}", e));
            TunnelError::from(e)
        })?;
        let hash_alg = session.best_supported_rsa_hash().await?.flatten();
        let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
        session
            .authenticate_publickey(config.proxy_username.clone(), key_with_alg)
            .await?
    } else {
        logger.info(format!(
            "Authenticating as '{}' using password...",
            config.proxy_username
        ));
        session
            .authenticate_password(config.proxy_username.clone(), proxy_pass.as_str())
            .await?
    };

    if !auth_res.success() {
        logger.error("Authentication failed");
        return Err(TunnelError::AuthenticationFailed);
    }

    logger.info("Authentication succeeded");
    on_auth_success();

    let bind_addr = format!("127.0.0.1:{}", config.local_port);
    let listener = TcpListener::bind(&bind_addr).await.map_err(|e| {
        logger.error(format!("Failed to bind {}: {}", bind_addr, e));
        TunnelError::from(e)
    })?;
    logger.info(format!(
        "Tunnel active: {} -> {}:{}",
        bind_addr, config.target_host, config.target_port
    ));

    let session = Arc::new(tokio::sync::Mutex::new(session));

    let mut health_interval = tokio::time::interval(Duration::from_secs(30));
    health_interval.tick().await; // consume immediate first tick

    let session_dead = Arc::new(AtomicBool::new(false));

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if !is_running.load(Ordering::Relaxed) {
                    logger.info("Stop requested, closing session...");
                    break;
                }
                // Immediate reconnect when a real request discovers a dead session
                if session_dead.load(Ordering::Relaxed) {
                    logger.error("Connection lost (forwarding channel failed)");
                    return Err(TunnelError::Message("Connection lost".to_string()));
                }
            },
            _ = health_interval.tick() => {
                let check = tokio::time::timeout(HEALTH_CHECK_TIMEOUT, async {
                    let sess = session.lock().await;
                    sess.channel_open_session().await
                })
                .await;
                match check {
                    Ok(Ok(channel)) => {
                        let _ = tokio::time::timeout(
                            DISCONNECT_TIMEOUT,
                            channel.close(),
                        )
                        .await;
                    }
                    Ok(Err(e)) => {
                        logger.error(format!("Health check failed: {}", e));
                        return Err(TunnelError::Message("Connection lost".to_string()));
                    }
                    Err(_) => {
                        logger.error("Health check timed out");
                        return Err(TunnelError::Message("Connection lost".to_string()));
                    }
                }
            },
            accept_res = listener.accept() => {
                if let Ok((user_tcp, _)) = accept_res {
                    let session_handle = session.clone();
                    let target_host = config.target_host.clone();
                    let target_port = config.target_port;
                    let telemetry_clone = telemetry.clone();
                    let session_dead_clone = session_dead.clone();
                    let logger_clone = logger.clone();

                    tokio::spawn(async move {
                        let channel_res = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, async {
                            let sess = session_handle.lock().await;
                            sess.channel_open_direct_tcpip(
                                target_host,
                                target_port as u32,
                                "localhost",
                                0,
                            )
                            .await
                        })
                        .await;
                        match channel_res {
                            Ok(Ok(channel)) => {
                                let stream = channel.into_stream();

                                let (mut user_rx, mut user_tx) = tokio::io::split(user_tcp);
                                let (mut ch_rx, mut ch_tx) = tokio::io::split(stream);

                                let tel_tx = telemetry_clone.clone();
                                let t1 = tokio::spawn(async move {
                                    let mut buf = [0u8; 8192];
                                    loop {
                                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                        match user_rx.read(&mut buf).await {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                let _: Result<(), _> = ch_tx.write_all(&buf[..n]).await;
                                                tel_tx.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                });

                                let tel_rx = telemetry_clone.clone();
                                let t2 = tokio::spawn(async move {
                                    let mut buf = [0u8; 8192];
                                    loop {
                                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                        match ch_rx.read(&mut buf).await {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                let _: Result<(), _> = user_tx.write_all(&buf[..n]).await;
                                                tel_rx.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                });

                                let _ = tokio::join!(t1, t2);
                            }
                            Ok(Err(e)) => {
                                logger_clone.warn(format!("Failed to open target channel: {}", e));
                                // Signal the main loop to reconnect immediately
                                session_dead_clone.store(true, Ordering::Relaxed);
                            }
                            Err(_) => {
                                logger_clone.warn("Timed out opening target channel");
                                // Signal the main loop to reconnect immediately
                                session_dead_clone.store(true, Ordering::Relaxed);
                            }
                        }
                    });
                }
            }
        }
    }

    // Bound shutdown lock + disconnect so half-open sockets after sleep never hang exit
    let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, async {
        let sess = session.lock().await;
        let _ = sess
            .disconnect(
                russh::Disconnect::ByApplication,
                "rTunnel session closed",
                "en-US",
            )
            .await;
    })
    .await;

    logger.info("Session closed");
    Ok(())
}
