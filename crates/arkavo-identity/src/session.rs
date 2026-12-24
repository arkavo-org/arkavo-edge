//! OIDC session: cache, refresh-before-expiry, Creator ceremony.

use crate::discovery::{DEFAULT_IDENTITY_HOST, DEFAULT_PLATFORM_URL};
use crate::error::{IdentityError, Prompt};
use crate::store::StoredTokens;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub trait Clock: Send + Sync {
    fn now(&self) -> i64;
}

pub trait Launcher: Send + Sync {
    fn launch<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), IdentityError>> + Send + 'a>>;
}

pub struct SessionConfig {
    pub http: reqwest::Client,
    pub platform_url: String,
    pub identity_host: String,
    pub token_path: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub launcher: Arc<dyn Launcher>,
}

struct CachedAccess {
    access_token: String,
    expires_at: i64,
}

pub struct IdentitySession {
    http: reqwest::Client,
    platform_url: String,
    identity_host: String,
    token_path: Option<PathBuf>,
    clock: Arc<dyn Clock>,
    launcher: Arc<dyn Launcher>,
    ceremony_lock: tokio::sync::Mutex<()>,
    cache: Mutex<Option<CachedAccess>>,
    force_refresh: AtomicBool,
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }
}

struct CreatorLauncher;

impl Launcher for CreatorLauncher {
    fn launch<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), IdentityError>> + Send + 'a>> {
        Box::pin(crate::broker::launch_creator(url))
    }
}

impl Default for IdentitySession {
    fn default() -> Self {
        Self::new()
    }
}

impl IdentitySession {
    /// # Panics
    ///
    /// Panics if the TLS HTTP client cannot be built.
    pub fn new() -> Self {
        let http = arkavo_tls::kas_http_client(Duration::from_secs(30))
            .expect("arkavo-tls KAS HTTP client");
        Self {
            http,
            platform_url: env_or("ARKAVO_PLATFORM_URL", DEFAULT_PLATFORM_URL),
            identity_host: env_or("ARKAVO_IDENTITY_HOST", DEFAULT_IDENTITY_HOST),
            token_path: crate::store::token_path().ok(),
            clock: Arc::new(SystemClock),
            launcher: Arc::new(CreatorLauncher),
            ceremony_lock: tokio::sync::Mutex::new(()),
            cache: Mutex::new(None),
            force_refresh: AtomicBool::new(false),
        }
    }

    pub fn with_config(cfg: SessionConfig) -> Self {
        Self {
            http: cfg.http,
            platform_url: cfg.platform_url,
            identity_host: cfg.identity_host,
            token_path: Some(cfg.token_path),
            clock: cfg.clock,
            launcher: cfg.launcher,
            ceremony_lock: tokio::sync::Mutex::new(()),
            cache: Mutex::new(None),
            force_refresh: AtomicBool::new(false),
        }
    }

    fn token_file(&self) -> Result<PathBuf, IdentityError> {
        self.token_path
            .clone()
            .ok_or_else(|| IdentityError::Store("Could not determine data directory".into()))
    }

    pub async fn bearer(&self, prompt: Prompt) -> Result<String, IdentityError> {
        let path = self.token_file()?;
        let _guard = self.ceremony_lock.lock().await;
        let force = self.force_refresh.load(Ordering::SeqCst);
        if !force && let Some(token) = self.cached_access() {
            return Ok(token);
        }
        // Held from the read to the write-back, so that no other process
        // presents the refresh token this one is about to spend. Whoever
        // waited here finds the other's fresh tokens in the file and uses
        // them instead of refreshing again.
        let file_lock = crate::store::lock(&path).await?;
        let stored = match crate::store::load(&path) {
            Ok(tokens) => tokens,
            Err(IdentityError::Store(msg)) if msg.contains("parse token file") => {
                let _ = crate::store::delete(&path);
                self.clear_cache();
                None
            }
            Err(e) => return Err(e),
        };
        if !force
            && let Some(tokens) = stored.as_ref()
            && !tokens.access_token.is_empty()
            && self.is_fresh(tokens.expires_at)
        {
            self.remember(tokens);
            return Ok(tokens.access_token.clone());
        }
        if let Some(refresh_token) = stored
            .as_ref()
            .and_then(|t| t.refresh_token.clone())
            .filter(|s| !s.is_empty())
        {
            match self.refresh_and_persist(&refresh_token).await {
                Ok(access) => {
                    self.force_refresh.store(false, Ordering::SeqCst);
                    return Ok(access);
                }
                // Only identity saying the refresh token is finished ends
                // the stored sign-in. A server error, a rate limit or an
                // answer that cannot be read says nothing about the token,
                // and deleting it then would sign the person out for a fault
                // that passes.
                Err(IdentityError::RefreshRejected(_)) => {
                    let _ = crate::store::delete(&path);
                    self.clear_cache();
                }
                Err(e) => return Err(e),
            }
        }
        // A sign-in waits on a person. Other processes are not kept out of
        // the file for that long; the lock is taken again to write the
        // result.
        drop(file_lock);
        match prompt {
            Prompt::Never => Err(IdentityError::LoginRequired("run 'arkavo login'".into())),
            Prompt::Interactive => {
                let access = self.interactive_login().await?;
                self.force_refresh.store(false, Ordering::SeqCst);
                Ok(access)
            }
        }
    }

    pub async fn login(&self) -> Result<String, IdentityError> {
        let access = self.bearer(Prompt::Interactive).await?;
        crate::cwt::sub(&access)
    }

    pub async fn logout(&self) -> Result<(), IdentityError> {
        let path = self.token_file()?;
        let _guard = self.ceremony_lock.lock().await;
        let _file_lock = crate::store::lock(&path).await?;
        self.force_refresh.store(false, Ordering::SeqCst);
        self.clear_cache();
        crate::store::delete(&path)
    }

    pub fn invalidate(&self) {
        // The token file still holds the rejected access; the next bearer
        // must refresh (or login) instead of reloading it.
        self.force_refresh.store(true, Ordering::SeqCst);
        self.clear_cache();
    }

    fn is_fresh(&self, expires_at: i64) -> bool {
        self.clock.now().saturating_add(60) < expires_at
    }

    fn cached_access(&self) -> Option<String> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let token = cache.as_ref().and_then(|cached| {
            self.is_fresh(cached.expires_at)
                .then(|| cached.access_token.clone())
        });
        drop(cache);
        token
    }

    fn remember(&self, tokens: &StoredTokens) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedAccess {
            access_token: tokens.access_token.clone(),
            expires_at: tokens.expires_at,
        });
    }

    fn clear_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn refresh_and_persist(&self, refresh_token: &str) -> Result<String, IdentityError> {
        let endpoints =
            crate::discovery::discover(&self.http, &self.platform_url, &self.identity_host).await?;
        let mut tokens =
            crate::token::refresh(&self.http, &endpoints.token_endpoint, refresh_token).await?;
        if tokens.refresh_token.is_none() {
            tokens.refresh_token = Some(refresh_token.to_owned());
        }
        crate::store::save(&tokens, &self.token_file()?)?;
        self.remember(&tokens);
        Ok(tokens.access_token)
    }

    /// One Creator ceremony for `scope`: the tokens identity answers with,
    /// neither stored nor cached.
    async fn ceremony(&self, scope: &str) -> Result<StoredTokens, IdentityError> {
        let endpoints =
            crate::discovery::discover(&self.http, &self.platform_url, &self.identity_host).await?;
        let bound = crate::loopback::bind()?;
        let redirect_uri = bound.redirect_uri.clone();
        let pkce = crate::pkce::Pkce::generate();
        println!(
            "Pairing code: {}",
            crate::pkce::Pkce::pairing_code(&pkce.state)
        );
        let authorize = crate::broker::authorize_url(&endpoints, &pkce, &redirect_uri, scope);
        let creator = crate::broker::creator_url(&authorize);
        self.launcher.launch(&creator).await?;
        let callback = crate::loopback::wait_for_callback(
            bound,
            &pkce.state,
            crate::loopback::CALLBACK_DEADLINE,
        )
        .await?;
        match callback {
            crate::loopback::Callback::Error { error, .. } if error == "access_denied" => {
                Err(IdentityError::AccessDenied)
            }
            // Anything else on the redirect is identity's answer, not the
            // person's: `invalid_scope` when it will not give this client
            // what was asked for.
            crate::loopback::Callback::Error { error, .. } => Err(IdentityError::Token(format!(
                "identity server refused the sign-in: {error}"
            ))),
            crate::loopback::Callback::Code { code, .. } => {
                crate::token::exchange_code(
                    &self.http,
                    &endpoints.token_endpoint,
                    &code,
                    &redirect_uri,
                    &pkce.verifier,
                )
                .await
            }
        }
    }

    async fn interactive_login(&self) -> Result<String, IdentityError> {
        let tokens = self.ceremony(crate::broker::SCOPE).await?;
        let path = self.token_file()?;
        let _file_lock = crate::store::lock(&path).await?;
        crate::store::save(&tokens, &path)?;
        self.remember(&tokens);
        Ok(tokens.access_token)
    }

    /// A fresh Creator ceremony for `openid <scope>`, for one privileged call.
    ///
    /// Used for [`crate::DELEGATE_SCOPE`], which lets its bearer authorize
    /// agents for the person. The token is returned and never stored or
    /// cached, and `offline_access` is not asked for, so nothing on disk can
    /// authorize an agent after the command that asked has ended.
    pub async fn step_up(&self, scope: &str) -> Result<String, IdentityError> {
        let _guard = self.ceremony_lock.lock().await;
        let tokens = self.ceremony(&format!("openid {scope}")).await?;
        let granted = tokens
            .scope
            .as_deref()
            .is_some_and(|granted| granted.split_whitespace().any(|s| s == scope));
        if !granted {
            return Err(IdentityError::Token(format!(
                "identity server did not grant {scope}"
            )));
        }
        Ok(tokens.access_token)
    }
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // #[tokio::test] expands to Runtime::block_on
mod tests {
    use super::{Clock, IdentitySession, Launcher, SessionConfig};
    use crate::error::{IdentityError, Prompt};
    use crate::store::StoredTokens;
    use arkavo_test_macros::spec;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now(&self) -> i64 {
            self.0
        }
    }

    struct FlagLauncher {
        called: Arc<AtomicBool>,
    }

    impl Launcher for FlagLauncher {
        fn launch<'a>(
            &'a self,
            _url: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), IdentityError>> + Send + 'a>> {
            self.called.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn http_client() -> reqwest::Client {
        arkavo_tls::http_client(std::time::Duration::from_secs(2)).unwrap()
    }

    fn session(
        token_path: std::path::PathBuf,
        now: i64,
        launcher: Arc<FlagLauncher>,
        platform_url: String,
        identity_host: String,
    ) -> IdentitySession {
        IdentitySession::with_config(SessionConfig {
            http: http_client(),
            platform_url,
            identity_host,
            token_path,
            clock: Arc::new(FixedClock(now)),
            launcher,
        })
    }

    async fn serve_idp(
        access: &str,
        refresh: &str,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        serve_idp_token_status(access, refresh, 200, "").await
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&buf[..header_end]).unwrap_or("");
                let content_length = headers.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                });
                let body_start = header_end + 4;
                let want = content_length.unwrap_or(0);
                while buf.len() < body_start + want {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                break;
            }
            if buf.len() > 64 * 1024 {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn write_json(stream: &mut tokio::net::TcpStream, body: &str) {
        write_json_status(stream, 200, body).await;
    }

    async fn write_json_status(stream: &mut tokio::net::TcpStream, status: u16, body: &str) {
        let reason = if (200..300).contains(&status) {
            "OK"
        } else {
            "Error"
        };
        let header = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes()).await;
        let _ = stream.write_all(body.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn serve_idp_token_status(
        access: &str,
        refresh: &str,
        token_status: u16,
        token_body: &str,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_task = posts.clone();
        let well_known = serde_json::json!({
            "idp": {
                "issuer": format!("http://{addr}"),
                "authorization_endpoint": format!("http://{addr}/oauth/authorize"),
                "token_endpoint": format!("http://{addr}/oauth/token"),
            },
            "kas": { "uri": "https://platform.arkavo.net" }
        })
        .to_string();
        let success_body = serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": 3600,
        })
        .to_string();
        let token_body = if token_status == 200 {
            success_body
        } else {
            token_body.to_owned()
        };
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let well_known = well_known.clone();
                let token_body = token_body.clone();
                let posts_task = posts_task.clone();
                tokio::spawn(async move {
                    let req = read_request(&mut stream).await;
                    if req.starts_with("POST ") {
                        posts_task.fetch_add(1, Ordering::SeqCst);
                        write_json_status(&mut stream, token_status, &token_body).await;
                    } else {
                        write_json(&mut stream, &well_known).await;
                    }
                });
            }
        });
        (addr, posts, handle)
    }

    #[spec("IDS-015")]
    #[tokio::test]
    async fn never_prompt_without_tokens_is_login_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path,
            0,
            launcher,
            "http://127.0.0.1:1".into(),
            "127.0.0.1".into(),
        );
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("empty store + Never must fail");
        match err {
            IdentityError::LoginRequired(_) => {
                assert!(
                    err.kas_denied_message().contains("run 'arkavo login'"),
                    "{}",
                    err.kas_denied_message()
                );
            }
            other => panic!("expected LoginRequired, got {other:?}"),
        }
        assert!(
            !called.load(Ordering::SeqCst),
            "launcher must not run on Prompt::Never"
        );
    }

    #[spec("IDS-015", "IDS-016")]
    #[tokio::test]
    async fn refresh_before_expiry_uses_injected_clock_and_persists_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) = serve_idp("new", "r2").await;
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            950,
            launcher,
            format!("http://{addr}"),
            "127.0.0.1".into(),
        );
        let token = session.bearer(Prompt::Never).await.expect("refresh");
        assert_eq!(token, "new");
        let stored = crate::store::load(&path).unwrap().unwrap();
        assert_eq!(stored.access_token, "new");
        assert_eq!(stored.refresh_token.as_deref(), Some("r2"));
        assert!(
            !called.load(Ordering::SeqCst),
            "refresh must not launch Creator"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        handle.abort();
    }

    #[spec("IDS-015", "IDS-018")]
    #[tokio::test]
    async fn invalidate_drops_cached_access_but_refresh_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1_000_000_000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) = serve_idp("new", "r2").await;
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path,
            100,
            launcher,
            format!("http://{addr}"),
            "127.0.0.1".into(),
        );
        let first = session.bearer(Prompt::Never).await.unwrap();
        assert_eq!(first, "old");
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        let second = session.bearer(Prompt::Never).await.unwrap();
        assert_eq!(second, "old");
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        session.invalidate();
        let third = session.bearer(Prompt::Never).await.unwrap();
        assert_eq!(third, "new");
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert!(!called.load(Ordering::SeqCst));
        handle.abort();
    }

    async fn serve_idp_token_drop() -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_task = posts.clone();
        let well_known = serde_json::json!({
            "idp": {
                "issuer": format!("http://{addr}"),
                "authorization_endpoint": format!("http://{addr}/oauth/authorize"),
                "token_endpoint": format!("http://{addr}/oauth/token"),
            },
            "kas": { "uri": "https://platform.arkavo.net" }
        })
        .to_string();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let well_known = well_known.clone();
                let posts_task = posts_task.clone();
                tokio::spawn(async move {
                    let req = read_request(&mut stream).await;
                    if req.starts_with("POST ") {
                        posts_task.fetch_add(1, Ordering::SeqCst);
                        // Accept then close with no HTTP response → Transport.
                        drop(stream);
                    } else {
                        write_json(&mut stream, &well_known).await;
                    }
                });
            }
        });
        (addr, posts, handle)
    }

    #[spec("IDS-016")]
    #[tokio::test]
    async fn transport_error_on_refresh_keeps_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) = serve_idp_token_drop().await;
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            950,
            launcher,
            format!("http://{addr}"),
            "127.0.0.1".into(),
        );
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("transport blip + Never must fail");
        match err {
            IdentityError::Transport(_) => {}
            other => panic!("expected Transport, got {other:?}"),
        }
        assert!(
            path.exists(),
            "network blip must not delete the refresh token file"
        );
        let stored = crate::store::load(&path).unwrap().unwrap();
        assert_eq!(stored.refresh_token.as_deref(), Some("r1"));
        assert!(
            !called.load(Ordering::SeqCst),
            "launcher must not run on Prompt::Never"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        handle.abort();
    }

    #[spec("IDS-016")]
    #[tokio::test]
    async fn dead_refresh_never_prompt_is_login_required_and_file_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) =
            serve_idp_token_status("new", "r2", 400, r#"{"error":"invalid_grant"}"#).await;
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            950,
            launcher,
            format!("http://{addr}"),
            "127.0.0.1".into(),
        );
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("dead refresh + Never must fail");
        match err {
            IdentityError::LoginRequired(_) => {
                assert!(
                    err.kas_denied_message().contains("run 'arkavo login'"),
                    "{}",
                    err.kas_denied_message()
                );
            }
            other => panic!("expected LoginRequired, got {other:?}"),
        }
        assert!(!path.exists(), "dead refresh must delete the token file");
        assert!(
            !called.load(Ordering::SeqCst),
            "launcher must not run on Prompt::Never"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        handle.abort();
    }

    #[spec("IDS-017")]
    #[tokio::test]
    async fn corrupt_store_never_prompt_is_login_required_and_file_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        std::fs::write(&path, b"not-json{{{").unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            0,
            launcher,
            "http://127.0.0.1:1".into(),
            "127.0.0.1".into(),
        );
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("corrupt store + Never must fail");
        match err {
            IdentityError::LoginRequired(_) => {}
            other => panic!("expected LoginRequired, got {other:?}"),
        }
        assert!(!path.exists(), "corrupt store must delete the token file");
        assert!(!called.load(Ordering::SeqCst));
    }

    async fn serve_idp_token_without_rotation(
        access: &str,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_task = posts.clone();
        let well_known = serde_json::json!({
            "idp": {
                "issuer": format!("http://{addr}"),
                "authorization_endpoint": format!("http://{addr}/oauth/authorize"),
                "token_endpoint": format!("http://{addr}/oauth/token"),
            },
            "kas": { "uri": "https://platform.arkavo.net" }
        })
        .to_string();
        let token_body = serde_json::json!({
            "access_token": access,
            "expires_in": 3600,
        })
        .to_string();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let well_known = well_known.clone();
                let token_body = token_body.clone();
                let posts_task = posts_task.clone();
                tokio::spawn(async move {
                    let req = read_request(&mut stream).await;
                    if req.starts_with("POST ") {
                        posts_task.fetch_add(1, Ordering::SeqCst);
                        write_json(&mut stream, &token_body).await;
                    } else {
                        write_json(&mut stream, &well_known).await;
                    }
                });
            }
        });
        (addr, posts, handle)
    }

    #[spec("IDS-016")]
    #[tokio::test]
    async fn refresh_without_rotated_refresh_token_keeps_previous() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) = serve_idp_token_without_rotation("new").await;
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            950,
            launcher,
            format!("http://{addr}"),
            "127.0.0.1".into(),
        );
        let token = session.bearer(Prompt::Never).await.expect("refresh");
        assert_eq!(token, "new");
        let stored = crate::store::load(&path).unwrap().unwrap();
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("r1"),
            "a response omitting refresh_token must keep the previous one"
        );
        // force_refresh cleared and the new access cached: no second POST.
        let again = session.bearer(Prompt::Never).await.unwrap();
        assert_eq!(again, "new");
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert!(!called.load(Ordering::SeqCst));
        handle.abort();
    }

    #[spec("IDS-017")]
    #[tokio::test]
    async fn unreadable_token_file_propagates_without_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        // A directory at the token path fails read_to_string, a Store error
        // that is not "parse token file" and must not self-heal.
        std::fs::create_dir(&path).unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            0,
            launcher,
            "http://127.0.0.1:1".into(),
            "127.0.0.1".into(),
        );
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("read failure must propagate");
        match err {
            IdentityError::Store(msg) => {
                assert!(msg.contains("read token file"), "got {msg}");
            }
            other => panic!("expected Store, got {other:?}"),
        }
        assert!(
            path.exists(),
            "non-parse store errors must not delete the token path"
        );
        assert!(!called.load(Ordering::SeqCst));
    }

    #[spec("IDS-018")]
    #[tokio::test]
    async fn invalidate_skips_fresh_stored_access_and_keeps_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "old".into(),
                refresh_token: None,
                expires_at: 1_000_000_000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(FlagLauncher {
            called: called.clone(),
        });
        let session = session(
            path.clone(),
            100,
            launcher,
            "http://127.0.0.1:1".into(),
            "127.0.0.1".into(),
        );
        let first = session.bearer(Prompt::Never).await.unwrap();
        assert_eq!(first, "old", "fresh stored access is served as-is");
        session.invalidate();
        let err = session
            .bearer(Prompt::Never)
            .await
            .expect_err("fresh stored access must be skipped after invalidate");
        assert!(
            matches!(err, IdentityError::LoginRequired(_)),
            "expected LoginRequired, got {err:?}"
        );
        assert!(path.exists(), "invalidate must leave the token file intact");
        assert!(!called.load(Ordering::SeqCst));
    }
    /// Regression: any refusal of a refresh deleted the stored sign-in, so a
    /// server fault or a rate limit signed the person out. The file is kept
    /// unless identity says the refresh token itself is finished, and a
    /// sign-in is not started for a fault a sign-in would not cure.
    #[spec("IDS-016")]
    #[tokio::test]
    async fn a_refresh_identity_could_not_serve_keeps_the_token_file() {
        for (status, body) in [
            (503, r#"{"error":"temporarily_unavailable"}"#),
            (500, ""),
            (429, "slow down"),
            (400, r#"{"error":"invalid_request"}"#),
        ] {
            for prompt in [Prompt::Never, Prompt::Interactive] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("identity_token");
                crate::store::save(
                    &StoredTokens {
                        access_token: "old".into(),
                        refresh_token: Some("r1".into()),
                        expires_at: 1000,
                        scope: None,
                    },
                    &path,
                )
                .unwrap();
                let (addr, posts, handle) = serve_idp_token_status("new", "r2", status, body).await;
                let called = Arc::new(AtomicBool::new(false));
                let session = session(
                    path.clone(),
                    950,
                    Arc::new(FlagLauncher {
                        called: called.clone(),
                    }),
                    format!("http://{addr}"),
                    "127.0.0.1".into(),
                );

                let err = session
                    .bearer(prompt)
                    .await
                    .expect_err("a refresh that was not served must fail");

                assert!(
                    matches!(err, IdentityError::Token(_)),
                    "status {status}: {err:?}"
                );
                let stored = crate::store::load(&path).unwrap().expect("token file kept");
                assert_eq!(stored.refresh_token.as_deref(), Some("r1"));
                assert!(
                    !called.load(Ordering::SeqCst),
                    "status {status}: no sign-in for a fault that passes"
                );
                assert_eq!(posts.load(Ordering::SeqCst), 1);
                handle.abort();
            }
        }
    }

    /// An identity provider that, like the real one, replaces the refresh
    /// token each time it is used and refuses one already spent. It answers
    /// slowly enough that two sessions started together overlap.
    async fn serve_rotating_idp() -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_task = posts.clone();
        let current = Arc::new(AtomicUsize::new(1));
        let well_known = serde_json::json!({
            "idp": {
                "issuer": format!("http://{addr}"),
                "authorization_endpoint": format!("http://{addr}/oauth/authorize"),
                "token_endpoint": format!("http://{addr}/oauth/token"),
            },
            "kas": { "uri": "https://platform.arkavo.net" }
        })
        .to_string();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let well_known = well_known.clone();
                let posts_task = posts_task.clone();
                let current = current.clone();
                tokio::spawn(async move {
                    let req = read_request(&mut stream).await;
                    if !req.starts_with("POST ") {
                        write_json(&mut stream, &well_known).await;
                        return;
                    }
                    posts_task.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let live = current.load(Ordering::SeqCst);
                    let presented = format!("refresh_token=r{live}&");
                    let spent = !req.contains(&presented)
                        || current
                            .compare_exchange(live, live + 1, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err();
                    if spent {
                        write_json_status(&mut stream, 400, r#"{"error":"invalid_grant"}"#).await;
                    } else {
                        let next = live + 1;
                        let body = serde_json::json!({
                            "access_token": format!("a{next}"),
                            "refresh_token": format!("r{next}"),
                            "expires_in": 3600,
                        })
                        .to_string();
                        write_json(&mut stream, &body).await;
                    }
                });
            }
        });
        (addr, posts, handle)
    }

    /// Regression: the token file had no lock, so two processes that found
    /// the same stale tokens both presented the one refresh token. Identity
    /// refuses the second, and the refused process then deleted the file the
    /// first had just written. Two sessions on one file stand in for the two
    /// processes: one refreshes, the other waits and uses what it wrote.
    #[spec("IDS-023")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sessions_sharing_a_token_file_spend_a_refresh_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity_token");
        crate::store::save(
            &StoredTokens {
                access_token: "a1".into(),
                refresh_token: Some("r1".into()),
                expires_at: 1000,
                scope: None,
            },
            &path,
        )
        .unwrap();
        let (addr, posts, handle) = serve_rotating_idp().await;
        let called = Arc::new(AtomicBool::new(false));
        let make = || {
            session(
                path.clone(),
                950,
                Arc::new(FlagLauncher {
                    called: called.clone(),
                }),
                format!("http://{addr}"),
                "127.0.0.1".into(),
            )
        };
        let (first, second) = (make(), make());

        let (one, two) = tokio::join!(first.bearer(Prompt::Never), second.bearer(Prompt::Never));

        assert_eq!(one.expect("first session"), "a2");
        assert_eq!(two.expect("second session"), "a2");
        assert_eq!(
            posts.load(Ordering::SeqCst),
            1,
            "the refresh token must be presented once"
        );
        let stored = crate::store::load(&path).unwrap().expect("token file kept");
        assert_eq!(stored.refresh_token.as_deref(), Some("r2"));
        assert!(!called.load(Ordering::SeqCst));
        handle.abort();
    }
}
