use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::AsyncWriteExt;
use tokio::io::unix::AsyncFd;
use tokio::net::unix::pipe::Sender;
use tokio::process::{Child, ChildStdout, Command};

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
            .stderr(Stdio::null());
        command
    }
}

pub(crate) struct HelperChild {
    child: Option<Child>,
    group: Option<libc::pid_t>,
}

impl HelperChild {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.process_group(0).kill_on_drop(true).spawn()?;
        let group = child.id().expect("child has not been reaped") as libc::pid_t;
        Ok(Self {
            child: Some(child),
            group: Some(group),
        })
    }

    pub(crate) fn take_stdout(&mut self) -> ChildStdout {
        self.child
            .as_mut()
            .expect("child has not been reaped")
            .stdout
            .take()
            .expect("piped stdout")
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(group) = self.group {
            // Observe exit without reaping the leader. Keep its PID reserved
            // until after signaling the group, even if the group is empty.
            // SAFETY: pidfd_open takes a PID and zero flags.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, group, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pidfd_open returned a new owned descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
            // SAFETY: OwnedFd holds the same live descriptor until deregistration.
            let pidfd =
                unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }?;
            let _exited = pidfd.readable().await?;
            self.kill_group()?;
        }
        let status = self
            .child
            .as_mut()
            .expect("child has not been reaped")
            .wait()
            .await?;
        self.child = None;
        Ok(status)
    }

    fn kill_group(&mut self) -> io::Result<()> {
        let Some(group) = self.group else {
            return Ok(());
        };
        // SAFETY: the leader's positive PID is still reserved; a negative PID
        // addresses that process group rather than the daemon's own group.
        let result = errno(unsafe { libc::kill(-group, libc::SIGKILL) });
        if result
            .as_ref()
            .is_err_and(|error| error.raw_os_error() != Some(libc::ESRCH))
        {
            return result;
        }
        self.group = None;
        Ok(())
    }
}

impl Drop for HelperChild {
    fn drop(&mut self) {
        let killed = self.kill_group();
        if let Some(mut child) = self.child.take() {
            if killed.is_err() {
                let _ = child.start_kill();
            }
            // Cancellation must not leave a zombie while the mount keeps running.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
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
        let mut child =
            HelperChild::spawn(self.env.command(&self.path).stdin(reader.try_clone()?))?;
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
            status = child.wait() => {
                status?;
                return Ok(false);
            }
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
