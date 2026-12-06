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

use crate::policy::{HelperChild, HelperEnv};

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

#[derive(Default)]
struct Tokens {
    cached: Option<Cached>,
    // A resumed request can still carry an error from the previous token.
    // Normal token lifetimes outlast request deadlines; do not retain tokens
    // rotated out more than one generation ago for redaction.
    recent: [Option<Arc<str>>; 2],
}

pub(crate) struct TokenCommand {
    path: PathBuf,
    env: HelperEnv,
    tokens: Mutex<Tokens>,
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
            tokens: Mutex::default(),
            refreshing: AsyncMutex::default(),
        }
    }

    pub(crate) fn cached(&self) -> Option<Arc<str>> {
        let tokens = self.tokens.lock().unwrap();
        let entry = tokens
            .cached
            .as_ref()
            .filter(|entry| Instant::now() < entry.expires)?;
        Some(entry.token.clone())
    }

    pub(crate) fn recent(&self) -> [Option<Arc<str>>; 2] {
        self.tokens.lock().unwrap().recent.clone()
    }

    pub(crate) fn invalidate(&self, rejected: &str) {
        let mut tokens = self.tokens.lock().unwrap();
        if tokens
            .cached
            .as_ref()
            .is_some_and(|entry| entry.token.as_ref() == rejected)
        {
            tokens.cached = None;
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
            // Keep a token that is due for refresh but not expired: a reply to
            // a call that was already sent may still need it while this runs.
            let tokens = self.tokens.lock().unwrap();
            if let Some(entry) = tokens
                .cached
                .as_ref()
                .filter(|entry| Instant::now() < entry.refresh)
            {
                return Ok(entry.token.clone());
            }
        }
        let mut child = HelperChild::spawn(self.env.command(&self.path).stdout(Stdio::piped()))?;
        let mut stdout = child.take_stdout().take(MAX_OUTPUT + 1);
        let mut output = Vec::new();
        let read = async {
            stdout.read_to_end(&mut output).await?;
            ensure!(output.len() as u64 <= MAX_OUTPUT);
            Ok(())
        };
        let wait = async {
            ensure!(child.wait().await?.success());
            Ok(())
        };
        tokio::try_join!(wait, read)?;
        let (token, lifetime) = parse(&output).ok_or_else(|| anyhow!(UNAVAILABLE))?;
        let now = Instant::now();
        let expires = now + lifetime;
        let margin = (lifetime / 10).min(Duration::from_secs(10));
        let mut tokens = self.tokens.lock().unwrap();
        if tokens.recent[0].as_deref() != Some(token.as_ref()) {
            tokens.recent[1] = tokens.recent[0].replace(token.clone());
        }
        tokens.cached = Some(Cached {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_refresh_keeps_an_unexpired_token_for_sent_calls() {
        let command = TokenCommand::new(
            "/nonexistent/mcpfs-credential".into(),
            HelperEnv::new(std::iter::empty()),
        );
        let now = Instant::now();
        command.tokens.lock().unwrap().cached = Some(Cached {
            token: "old".into(),
            expires: now + Duration::from_secs(60),
            refresh: now,
        });
        assert!(command.prepare().await.is_err());
        assert_eq!(command.cached().as_deref(), Some("old"));
    }
}
