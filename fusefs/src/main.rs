mod fs;

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fuser::{MountOption, Session};
use mcpfs_vfs::{ScriptPaths, Sessions, Vfs, parse_mount};
use tokio::runtime::{Handle, Runtime};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;

const USAGE: &str = "\
mcpfs-fusefs mount SERVER_URI MOUNTPOINT [--resource URI]... [--bearer-token-command PATH] [--request-timeout SECONDS] [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--policy-command PATH] [-- PROGRAM ARG...]
mcpfs-fusefs mount MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-command PATH] [--request-timeout SECONDS] [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--policy-command PATH] [--command PROGRAM ARG...] [--server NAME URI ...]...

Tool filters match original tool names; * is the only wildcard and deny takes precedence.
--policy-command PATH runs an executable with the call as JSON on stdin; only exit 0 allows it.
In a named mount, --command consumes arguments up to the next --server.";

fn mount(args: &[OsString]) -> Result<bool> {
    let (mountpoint, servers) = parse_mount(args)?;
    ensure!(
        mountpoint.is_dir(),
        "mountpoint must be an existing directory"
    );
    let scripts = ScriptPaths::local(std::env::current_exe()?)?;
    Runtime::new()?.block_on(async {
        let mut term = signal(SignalKind::terminate()).context("watching SIGTERM")?;
        let mut interrupt = signal(SignalKind::interrupt()).context("watching SIGINT")?;
        let stop = async {
            tokio::select! {
                _ = term.recv() => {},
                _ = interrupt.recv() => {},
            }
        };
        tokio::pin!(stop);
        let (vfs, mut sessions) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(true),
            result = Vfs::connect(servers, &scripts, Some(fs::OPEN_LIMITS)) => result?,
        };
        let fs = fs::Mount::new(vfs, Handle::current());
        let mounted = serve(fs, mountpoint, &mut sessions, stop).await;
        let stopped = sessions.shutdown().await;
        mounted?;
        stopped?;
        Ok(true)
    })
}

async fn serve(
    fs: fs::Mount,
    mountpoint: &Path,
    sessions: &mut Sessions,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let mut session = Session::new(
        fs,
        mountpoint,
        &[
            MountOption::FSName("mcpfs".into()),
            MountOption::RO,
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::Exec,
        ],
    )
    .context("mounting FUSE filesystem")?;
    let mut unmount = session.unmount_callable();
    let (finished, running) = oneshot::channel();
    std::thread::Builder::new()
        .name("mcpfs-fuse".into())
        .spawn(move || {
            let result = session.run();
            drop(session);
            let _ = finished.send(result);
        })
        .context("starting FUSE dispatcher")?;
    let result = tokio::select! {
        biased;
        result = running => return result.context("FUSE dispatcher stopped")?.context("serving FUSE filesystem"),
        _ = stop => Ok(()),
        result = sessions.ended() => result,
    };
    // Detach before stopping MCP. Existing open files can keep a detached
    // kernel session alive, so don't wait for the FUSE dispatcher here.
    let unmounted = unmount.unmount().context("unmounting FUSE filesystem");
    result.and(unmounted)
}

fn run() -> Result<u8> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] | [_, flag]
            if (flag == "--help" || flag == "-h") && (args.len() == 1 || args[0] == "mount") =>
        {
            println!("{USAGE}");
            Ok(0)
        }
        [op, rest @ ..] if op == "mount" => mount(rest).map(|success| u8::from(!success)),
        _ => mcpfs::run_helper(&args),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("mcpfs-fusefs: {e:#}");
            if mcpfs::is_usage_error(&e) {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
