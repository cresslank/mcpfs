use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::credential::{BearerToken, TokenCommand, valid_token};
use crate::policy::{self, HelperEnv, Policy};
use crate::tool::ScriptPaths;
use crate::{mcp, tree};

type StartedServer = (Option<String>, tree::Tree, ServerSession);
type ServerSession = (String, mcp::Session);
type CompletedServer = (String, Result<(), tokio::task::JoinError>);

const LEGACY_TOKEN_ENV: &str = "MCPFS_BEARER_TOKEN";

pub struct Server {
    name: Option<String>,
    uri: String,
    resources: Vec<String>,
    allow_tools: Vec<String>,
    deny_tools: Vec<String>,
    policy_command: Option<PathBuf>,
    token_env: Option<String>,
    token_command: Option<PathBuf>,
    request_timeout: Option<Duration>,
    command: Vec<OsString>,
}

impl Server {
    fn parse(name: Option<String>, uri: &OsStr, mut options: &[OsString]) -> Result<Self> {
        let uri = uri.to_str().context("server URI must be UTF-8")?.into();
        let command_flag = if name.is_some() { "--command" } else { "--" };
        let mut server = Self {
            name,
            uri,
            resources: Vec::new(),
            allow_tools: Vec::new(),
            deny_tools: Vec::new(),
            policy_command: None,
            token_env: None,
            token_command: None,
            request_timeout: None,
            command: Vec::new(),
        };
        while !options.is_empty() {
            match options {
                [flag, value, tail @ ..] if flag == "--resource" => {
                    let resource = value.to_str().context("resource URI must be UTF-8")?;
                    server.resources.push(resource.into());
                    options = tail;
                }
                [flag, value, tail @ ..] if flag == "--allow-tool" || flag == "--deny-tool" => {
                    let pattern = value.to_str().context("tool pattern must be UTF-8")?;
                    let patterns = if flag == "--allow-tool" {
                        &mut server.allow_tools
                    } else {
                        &mut server.deny_tools
                    };
                    patterns.push(pattern.into());
                    options = tail;
                }
                [flag, value, tail @ ..] if flag == "--policy-command" => {
                    ensure!(
                        server.policy_command.is_none(),
                        "duplicate --policy-command"
                    );
                    server.policy_command = Some(policy::executable(value, "--policy-command")?);
                    options = tail;
                }
                [flag, value, tail @ ..]
                    if flag == "--bearer-token-env" && server.name.is_some() =>
                {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-env is only valid for HTTP servers"
                    );
                    ensure!(server.token_env.is_none(), "duplicate --bearer-token-env");
                    let env = value
                        .to_str()
                        .context("environment variable name must be UTF-8")?;
                    ensure!(
                        !env.is_empty() && !env.contains(['=', '\0']),
                        "invalid bearer token environment variable name"
                    );
                    server.token_env = Some(env.into());
                    options = tail;
                }
                [flag, value, tail @ ..] if flag == "--bearer-token-command" => {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-command is only valid for HTTP servers"
                    );
                    ensure!(
                        server.token_command.is_none(),
                        "duplicate --bearer-token-command"
                    );
                    server.token_command =
                        Some(policy::executable(value, "--bearer-token-command")?);
                    options = tail;
                }
                [flag, value, tail @ ..] if flag == "--request-timeout" => {
                    ensure!(
                        server.request_timeout.is_none(),
                        "duplicate --request-timeout"
                    );
                    let seconds = value
                        .to_str()
                        .and_then(|value| value.parse::<u32>().ok())
                        .filter(|&seconds| seconds > 0)
                        .context("--request-timeout expects a positive number of seconds")?;
                    server.request_timeout = Some(Duration::from_secs(seconds.into()));
                    options = tail;
                }
                [flag, command @ ..] if flag == command_flag => {
                    ensure!(
                        !command.is_empty() || server.name.is_none(),
                        "--command requires a program"
                    );
                    server.command = command.to_vec();
                    break;
                }
                _ => bail!("expected MCP server options"),
            }
        }
        ensure!(
            server.token_env.is_none() || server.token_command.is_none(),
            "use either --bearer-token-env or --bearer-token-command, not both"
        );
        if server.uri == "stdio://" {
            ensure!(
                !server.command.is_empty(),
                "stdio:// requires {command_flag} PROGRAM [ARGS...]"
            );
        } else {
            ensure!(
                server.command.is_empty(),
                "{command_flag} is only valid for stdio://"
            );
        }
        Ok(server)
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.request_timeout.unwrap_or(mcp::REQUEST_TIMEOUT)
    }

    fn bearer_token(&self) -> Result<Option<String>> {
        let env = match self.token_env.as_deref() {
            Some(env) => env,
            None if self.name.is_none() && self.uri != "stdio://" => LEGACY_TOKEN_ENV,
            None => return Ok(None),
        };
        match std::env::var(env) {
            Err(std::env::VarError::NotPresent) if self.token_env.is_none() => Ok(None),
            Ok(token) if valid_token(&token) => {
                ensure!(
                    self.token_command.is_none(),
                    "use either {env} or --bearer-token-command, not both"
                );
                Ok(Some(token))
            }
            _ => bail!("missing or invalid bearer token in {env:?}"),
        }
    }
}

pub(crate) fn tool_policies(servers: &[Server]) -> impl Iterator<Item = Option<Policy>> {
    let mut env = None;
    servers.iter().map(move |server| {
        let path = server.policy_command.clone()?;
        let env = env.get_or_insert_with(|| {
            HelperEnv::new(
                servers
                    .iter()
                    .filter_map(|server| server.token_env.as_deref()),
            )
        });
        Some(Policy {
            path,
            server: server.name.clone(),
            env: env.clone(),
        })
    })
}

pub fn parse_mount(args: &[OsString]) -> Result<(&Path, Vec<Server>)> {
    match args {
        [mount, flag, specs @ ..] if flag == "--server" => {
            let mut names = HashSet::new();
            let mut servers = Vec::new();
            for spec in specs.split(|arg| arg == "--server") {
                let [name, uri, options @ ..] = spec else {
                    bail!("--server requires NAME and URI");
                };
                let name = name.to_str().context("server name must be UTF-8")?;
                ensure!(!name.is_empty(), "server name must not be empty");
                ensure!(names.insert(name), "duplicate server name {name}");
                servers.push(Server::parse(Some(name.into()), uri, options)?);
            }
            Ok((Path::new(mount), servers))
        }
        [uri, mount, options @ ..] => {
            Ok((Path::new(mount), vec![Server::parse(None, uri, options)?]))
        }
        _ => bail!("expected MCP server options"),
    }
}

struct StartupFailure {
    error: anyhow::Error,
    service: Option<Box<mcp::Session>>,
}

async fn start_server(
    mut server: Server,
    token: Option<String>,
    token_envs: &[String],
    mut cancelled: watch::Receiver<()>,
    scripts: &ScriptPaths,
    paths: tree::Paths,
) -> Result<StartedServer, StartupFailure> {
    let label = server.name.as_deref().unwrap_or("MCP server");
    let auth = if let Some(path) = server.token_command.take() {
        let env = HelperEnv::new(token_envs.iter().map(String::as_str));
        Some(BearerToken::Command(Arc::new(TokenCommand::new(path, env))))
    } else {
        token.map(|token| BearerToken::Static(token.into()))
    };
    let connect = mcp::connect(&server.uri, &server.command, auth, token_envs);
    let service = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(anyhow!("startup cancelled")),
        result = connect => result.with_context(|| format!("connecting to {label}")),
    }
    .map_err(|error| StartupFailure {
        error,
        service: None,
    })?;
    let discover = async {
        tokio::time::timeout(
            mcp::TIMEOUT,
            mcp::catalog(
                service.peer(),
                &server.resources,
                mcp::ToolFilter {
                    server: label,
                    allow: &server.allow_tools,
                    deny: &server.deny_tools,
                },
                scripts,
                paths,
            ),
        )
        .await?
    };
    let tree = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(anyhow!("startup cancelled")),
        result = discover => result.with_context(|| format!("discovering {label}")),
    };
    match tree {
        Ok(tree) => {
            let label = server
                .name
                .clone()
                .or_else(|| {
                    server
                        .command
                        .first()
                        .map(|program| program.to_string_lossy().into_owned())
                })
                .or_else(|| {
                    service
                        .peer_info()
                        .and_then(|info| info.server_info.as_ref().map(|info| info.name.clone()))
                })
                .unwrap_or_else(|| label.into());
            Ok((server.name, tree, (label, service)))
        }
        Err(error) => Err(StartupFailure {
            error,
            service: Some(Box::new(service)),
        }),
    }
}

/// Keeps the MCP clients and their resource watchers alive for a mounted VFS.
pub struct Sessions {
    cancellations: Vec<rmcp::service::RunningServiceCancellationToken>,
    running: JoinSet<CompletedServer>,
}

impl Sessions {
    pub(crate) fn new(services: Vec<ServerSession>) -> Self {
        let mut cancellations = Vec::with_capacity(services.len());
        let mut running = JoinSet::new();
        for (label, service) in services {
            cancellations.push(service.cancellation_token());
            running.spawn(async move { (label, service.waiting().await.map(|_| ())) });
        }
        Self {
            cancellations,
            running,
        }
    }

    /// Report the first session to end while the mount is still in use.
    pub async fn ended(&mut self) -> Result<()> {
        let (label, _) = self
            .running
            .join_next()
            .await
            .context("no MCP sessions")??;
        bail!("MCP server {label:?} disconnected")
    }

    pub async fn shutdown(self) -> Result<()> {
        let Self {
            cancellations,
            mut running,
        } = self;
        for cancellation in cancellations {
            cancellation.cancel();
        }
        let mut stopped = Ok(());
        while let Some(result) = running.join_next().await {
            stopped = stopped.and(result.and_then(|(_, result)| result));
        }
        stopped.context("closing MCP sessions")
    }
}

async fn stop_servers(services: Vec<mcp::Session>) -> Result<()> {
    let mut pending = JoinSet::new();
    for service in services {
        pending.spawn(service.cancel());
    }
    let mut stopped = Ok(());
    while let Some(result) = pending.join_next().await {
        stopped = stopped.and(result.and_then(|result| result).map(|_| ()));
    }
    stopped.context("closing MCP sessions")
}

pub(crate) async fn start_servers(
    servers: Vec<Server>,
    scripts: &ScriptPaths,
) -> Result<(tree::Tree, Vec<ServerSession>)> {
    ensure!(!servers.is_empty(), "at least one MCP server is required");
    ensure!(
        servers.len() == 1 || servers.iter().all(|server| server.name.is_some()),
        "multiple MCP servers require names"
    );
    let paths = tree::Paths::for_mount(servers.len(), servers[0].name.is_some())?;
    let scripts = Arc::new(scripts.clone());
    let tokens: Vec<_> = servers
        .iter()
        .map(Server::bearer_token)
        .collect::<Result<_>>()?;
    // The transport also removes the legacy global key from stdio children.
    let token_envs: Arc<[String]> = servers
        .iter()
        .filter_map(|server| server.token_env.clone())
        .collect();
    let (cancel, cancelled) = watch::channel(());
    let mut pending = JoinSet::new();
    for (index, ((server, token), paths)) in servers.into_iter().zip(tokens).zip(paths).enumerate()
    {
        let token_envs = token_envs.clone();
        let cancelled = cancelled.clone();
        let scripts = scripts.clone();
        pending.spawn(async move {
            (
                index,
                start_server(server, token, &token_envs, cancelled, &scripts, paths).await,
            )
        });
    }
    let mut started = Vec::new();
    let mut failure = None;
    let mut incomplete = Vec::new();
    while let Some(result) = pending.join_next().await {
        let error = match result {
            Ok((index, Ok(server))) => {
                started.push((index, server));
                continue;
            }
            Ok((_, Err(StartupFailure { error, service }))) => {
                incomplete.extend(service.map(|service| *service));
                error
            }
            Err(error) => error.into(),
        };
        if failure.is_none() {
            failure = Some(error);
            cancel.send_replace(());
        }
    }
    if let Some(error) = failure {
        incomplete.extend(started.into_iter().map(|(_, (_, _, (_, service)))| service));
        let _ = stop_servers(incomplete).await;
        return Err(error);
    }
    // The merged tree records each backend by its position in the services slice.
    started.sort_unstable_by_key(|(index, _)| *index);
    let (mut catalogs, services): (Vec<_>, Vec<_>) = started
        .into_iter()
        .map(|(_, (name, tree, service))| ((name, tree), service))
        .unzip();
    let tree = if catalogs.len() == 1 && catalogs[0].0.is_none() {
        Ok(catalogs.pop().unwrap().1)
    } else {
        tree::Tree::merge(
            catalogs
                .into_iter()
                .map(|(name, tree)| (name.expect("server names in a named mount"), tree))
                .collect(),
        )
    };
    let tree = tree.and_then(|mut tree| {
        tree.add_search(&scripts)?;
        Ok(tree)
    });
    match tree {
        Ok(tree) => {
            for (_, service) in &services {
                mcp::watch_resources(service);
            }
            Ok((tree, services))
        }
        Err(error) => {
            let _ = stop_servers(services.into_iter().map(|(_, service)| service).collect()).await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_server_cancels_pending_startup() {
        let args = [
            "/mount",
            "--server",
            "unresponsive",
            "stdio://",
            "--command",
            "/bin/sh",
            "-c",
            "while IFS= read -r line; do :; done",
            "--server",
            "invalid",
            "bad://unsupported",
        ]
        .map(OsString::from);
        let (_, servers) = parse_mount(&args).unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            start_servers(servers, &ScriptPaths::guest("mcpfs".into())),
        )
        .await
        .expect("failure should cancel the unresponsive peer")
        .err()
        .expect("invalid endpoint must fail");
        assert_eq!(error.to_string(), "connecting to invalid");
    }

    #[test]
    fn mount_options_are_scoped_to_their_server() {
        let args = [
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--resource",
            "file://a",
            "--allow-tool",
            "do_*",
            "--allow-tool",
            "lookup",
            "--deny-tool",
            "do_stuff",
            "--deny-tool",
            "bad/*",
            "--command",
            "fixture",
            "--flag",
            "literal",
            "--server",
            "tools",
            "https://example.com/mcp",
            "--bearer-token-env",
            "MCP_REMOTE_TOKEN",
            "--resource",
            "file://b",
            "--deny-tool",
            "bad/*",
        ]
        .map(OsString::from);
        let (mountpoint, servers) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        let [local, remote] = servers.as_slice() else {
            panic!("expected two servers");
        };
        assert_eq!(local.name.as_deref(), Some("local"));
        assert_eq!(local.uri, "stdio://");
        assert_eq!(local.resources, ["file://a"]);
        assert_eq!(local.allow_tools, ["do_*", "lookup"]);
        assert_eq!(local.deny_tools, ["do_stuff", "bad/*"]);
        assert_eq!(local.command, ["fixture", "--flag", "literal"]);
        assert_eq!(remote.name.as_deref(), Some("tools"));
        assert_eq!(remote.uri, "https://example.com/mcp");
        assert_eq!(remote.resources, ["file://b"]);
        assert!(remote.allow_tools.is_empty());
        assert_eq!(remote.deny_tools, ["bad/*"]);
        assert_eq!(remote.token_env.as_deref(), Some("MCP_REMOTE_TOKEN"));
        assert!(remote.command.is_empty());
    }

    #[test]
    fn legacy_mount_options_keep_the_single_server_layout() {
        let args = [
            "stdio://",
            "/mount",
            "--resource",
            "file://a",
            "--deny-tool",
            "bad/*",
            "--allow-tool",
            "*",
            "--deny-tool",
            "lookup",
            "--allow-tool",
            "do_stuff",
            "--",
            "fixture",
        ]
        .map(OsString::from);
        let (mountpoint, servers) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        assert_eq!(servers[0].name, None);
        assert_eq!(servers[0].resources, ["file://a"]);
        assert_eq!(servers[0].allow_tools, ["*", "do_stuff"]);
        assert_eq!(servers[0].deny_tools, ["bad/*", "lookup"]);
        assert_eq!(servers[0].command, ["fixture"]);
    }

    #[test]
    fn request_timeout_is_scoped_to_its_server() {
        let args = [
            "/mount",
            "--server",
            "slow",
            "https://example.com/mcp",
            "--request-timeout",
            "120",
            "--server",
            "fast",
            "https://example.com/mcp",
        ]
        .map(OsString::from);
        let (_, servers) = parse_mount(&args).unwrap();
        assert_eq!(servers[0].request_timeout(), Duration::from_secs(120));
        assert_eq!(servers[1].request_timeout(), mcp::REQUEST_TIMEOUT);

        let args = [
            "stdio://",
            "/mount",
            "--request-timeout",
            "30",
            "--",
            "fixture",
        ];
        let (_, servers) = parse_mount(&args.map(OsString::from)).unwrap();
        assert_eq!(servers[0].request_timeout(), Duration::from_secs(30));
        assert_eq!(servers[0].command, ["fixture"]);

        for value in ["0", "-1", "1.5", "", "seconds", "4294967296"] {
            let args = [
                "https://example.com/mcp",
                "/mount",
                "--request-timeout",
                value,
            ];
            let error = parse_mount(&args.map(OsString::from)).err().unwrap();
            assert!(
                error.to_string().contains("positive number of seconds"),
                "{value}"
            );
        }
        let args = [
            "https://example.com/mcp",
            "/mount",
            "--request-timeout",
            "1",
            "--request-timeout",
            "2",
        ];
        let error = parse_mount(&args.map(OsString::from)).err().unwrap();
        assert!(error.to_string().contains("duplicate --request-timeout"));
    }

    #[test]
    fn legacy_mount_rejects_missing_stdio_program() {
        for args in [&["stdio://", "/mount"][..], &["stdio://", "/mount", "--"]] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let error = parse_mount(&args).err().unwrap();
            assert_eq!(error.to_string(), "stdio:// requires -- PROGRAM [ARGS...]");
        }
    }

    #[test]
    fn legacy_mount_rejects_program_for_http() {
        let args = ["https://example.com/mcp", "/mount", "--", "fixture"].map(OsString::from);
        let error = parse_mount(&args).err().unwrap();
        assert_eq!(error.to_string(), "-- is only valid for stdio://");
    }

    #[test]
    fn named_mount_rejects_duplicate_names() {
        let args = [
            "/mount",
            "--server",
            "same",
            "https://example.com/mcp",
            "--server",
            "same",
            "https://example.com/mcp",
        ]
        .map(OsString::from);
        assert!(
            parse_mount(&args)
                .err()
                .unwrap()
                .to_string()
                .contains("duplicate server name")
        );
    }
}
