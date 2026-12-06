use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::AsyncWriteExt;
use tokio::net::unix::pipe::Sender;
use tokio::process::Command;

use crate::tool::executable_file;

const ALLOWED_ENV: &[&str] = &["PATH", "HOME", "LANG", "TZ"];

pub(crate) fn executable(value: &OsStr, flag: &str) -> Result<PathBuf> {
    let path = Path::new(value);
    ensure!(
        path.is_absolute() && executable_file(path),
        "{flag} requires an absolute path to an executable file"
    );
    Ok(path.into())
}

#[derive(Clone)]
pub(crate) struct HelperEnv(Arc<[(&'static str, OsString)]>);

impl HelperEnv {
    pub(crate) fn new<'a>(token_envs: impl Iterator<Item = &'a str> + Clone) -> Self {
        Self(
            ALLOWED_ENV
                .iter()
                .filter(|&&name| !token_envs.clone().any(|secret| secret == name))
                .filter_map(|&name| std::env::var_os(name).map(|value| (name, value)))
                .collect(),
        )
    }

    pub(crate) fn command(&self, path: &Path) -> Command {
        let mut command = Command::new(path);
        command
            .env_clear()
            .envs(self.0.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }
}

pub(crate) struct Policy {
    pub(crate) path: PathBuf,
    pub(crate) server: Option<String>,
    pub(crate) env: HelperEnv,
}

#[derive(Serialize)]
struct ToolCall<'a> {
    version: u8,
    server: Option<&'a str>,
    tool: &'a str,
    arguments: &'a Map<String, Value>,
}

impl Policy {
    pub(crate) async fn allows(&self, tool: &str, arguments: &Map<String, Value>) -> bool {
        let input = serde_json::to_vec(&ToolCall {
            version: 1,
            server: self.server.as_deref(),
            tool,
            arguments,
        });
        let Ok(input) = input else { return false };
        tokio::time::timeout(Duration::from_secs(5), self.run(&input))
            .await
            .is_ok_and(|outcome| outcome.unwrap_or(false))
    }

    async fn run(&self, input: &[u8]) -> io::Result<bool> {
        // A successful pipe write alone does not prove the child read the document.
        // Retain the read end to check for unread bytes after the child exits.
        let (reader, writer) = io::pipe()?;
        let mut writer = Sender::from_owned_fd(writer.into())?;
        let mut child = self
            .env
            .command(&self.path)
            .stdin(reader.try_clone()?)
            .spawn()?;
        let write = async {
            writer.write_all(input).await?;
            let fd = writer.into_nonblocking_fd()?.into_raw_fd();
            // SAFETY: ownership was transferred from the sender. Never retry close.
            errno(unsafe { libc::close(fd) })
        };
        let status = tokio::select! {
            biased;
            result = write => {
                result?;
                child.wait().await?
            }
            _ = child.wait() => return Ok(false),
        };
        if !status.success() {
            return Ok(false);
        }
        let mut unread: libc::c_int = 0;
        // SAFETY: a live pipe descriptor and a writable integer for FIONREAD.
        errno(unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut unread) })?;
        Ok(unread == 0)
    }
}

fn errno(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
