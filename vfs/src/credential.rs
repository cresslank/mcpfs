use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout};

use crate::policy::HelperEnv;

const TIMEOUT: Duration = Duration::from_secs(10);
const BARE_LIFETIME: Duration = Duration::from_secs(60);
const MAX_LIFETIME: Duration = Duration::from_secs(3600);
const MAX_DECLARED_SECONDS: f64 = 365.0 * 24.0 * 3600.0;
const MAX_OUTPUT: u64 = 64 * 1024;
pub(crate) const UNAVAILABLE: &str = "bearer credential unavailable";

#[derive(Clone)]
pub(crate) enum BearerToken {
    Static(Arc<str>),
    Command(Arc<TokenCommand>),
}

struct Cached {
    token: Arc<str>,
    expires: Instant,
    refresh: Instant,
}

pub(crate) struct TokenCommand {
    path: PathBuf,
    env: HelperEnv,
    cached: Mutex<Option<Cached>>,
    refreshing: AsyncMutex<()>,
}

impl fmt::Debug for TokenCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenCommand").finish_non_exhaustive()
    }
}

impl TokenCommand {
    pub(crate) fn new(path: PathBuf, env: HelperEnv) -> Self {
        Self {
            path,
            env,
            cached: Mutex::default(),
            refreshing: AsyncMutex::default(),
        }
    }

    pub(crate) fn cached(&self) -> Option<Arc<str>> {
        let cached = self.cached.lock().unwrap();
        let entry = cached
            .as_ref()
            .filter(|entry| Instant::now() < entry.expires)?;
        Some(entry.token.clone())
    }

    pub(crate) fn invalidate(&self, rejected: &str) {
        let mut cached = self.cached.lock().unwrap();
        if cached
            .as_ref()
            .is_some_and(|entry| entry.token.as_ref() == rejected)
        {
            *cached = None;
        }
    }

    pub(crate) async fn prepare(&self) -> Result<Arc<str>> {
        timeout(TIMEOUT, self.refresh())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| anyhow!(UNAVAILABLE))
    }

    async fn refresh(&self) -> Result<Arc<str>> {
        let _refreshing = self.refreshing.lock().await;
        {
            let mut cached = self.cached.lock().unwrap();
            if let Some(entry) = cached
                .as_ref()
                .filter(|entry| Instant::now() < entry.refresh)
            {
                return Ok(entry.token.clone());
            }
            *cached = None;
        }
        let mut child = self
            .env
            .command(&self.path)
            .stdout(Stdio::piped())
            .spawn()?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .expect("piped stdout")
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut output)
            .await?;
        ensure!(output.len() as u64 <= MAX_OUTPUT);
        ensure!(child.wait().await?.success());
        let (token, lifetime) = parse(&output).ok_or_else(|| anyhow!(UNAVAILABLE))?;
        let now = Instant::now();
        let expires = now + lifetime;
        let margin = (lifetime / 10).min(Duration::from_secs(10));
        *self.cached.lock().unwrap() = Some(Cached {
            token: token.clone(),
            expires,
            refresh: expires - margin,
        });
        Ok(token)
    }
}

pub(crate) fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Deserialize)]
struct Credential<'a> {
    #[serde(borrow)]
    token: std::borrow::Cow<'a, str>,
    expires_in: f64,
}

fn parse(output: &[u8]) -> Option<(Arc<str>, Duration)> {
    let text = std::str::from_utf8(output).ok()?;
    let (token, lifetime) = if text.trim_ascii_start().starts_with('{') {
        let Credential { token, expires_in } = serde_json::from_str(text).ok()?;
        if !(0.0 < expires_in && expires_in <= MAX_DECLARED_SECONDS) || !valid_token(&token) {
            return None;
        }
        let lifetime = Duration::try_from_secs_f64(expires_in)
            .ok()?
            .min(MAX_LIFETIME);
        if lifetime.is_zero() {
            return None;
        }
        (Arc::from(token.as_ref()), lifetime)
    } else {
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        if !valid_token(text) {
            return None;
        }
        (Arc::from(text), BARE_LIFETIME)
    };
    Some((token, lifetime))
}
