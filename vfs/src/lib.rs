mod cache;
mod catalog_budget;
mod catalog_result;
mod credential;
mod http;
mod mcp;
mod policy;
mod search;
mod session;
mod stdio;
mod tool;
mod tree;

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::cache::{Cache, FetchTime};
use crate::tree::{Kind, MIME, Node, Tree};

pub use search::run as search_script;
pub use session::{Server, Sessions, parse_mount};
pub use tool::{ScriptPaths, input as tool_input};

pub const ROOT: u64 = tree::ROOT;
pub const MAX_TOOL_INPUT: usize = 8 * 1024 * 1024;
const MAX_OBSERVED_MIME_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FsError {
    NotFound,
    NotDirectory,
    IsDirectory,
    BadHandle,
    NoAttribute,
    NotTool,
    TooManyOpenFiles,
    SnapshotBudget,
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    Directory,
    File,
}

impl FileKind {
    fn of(node: &Node) -> Self {
        match node.entry.kind {
            Kind::Directory => Self::Directory,
            _ => Self::File,
        }
    }
}

pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub perm: u16,
    pub kind: FileKind,
    pub nlink: u32,
    pub timestamp: SystemTime,
    pub modified: SystemTime,
}

pub struct DirEntry<'a> {
    pub name: &'a str,
    pub ino: u64,
    pub kind: FileKind,
    pub next_offset: usize,
}

pub struct Opened {
    pub fh: u64,
    pub immutable: bool,
}

pub struct ReadBytes {
    file: Arc<OpenFile>,
    range: Range<usize>,
}

impl AsRef<[u8]> for ReadBytes {
    fn as_ref(&self) -> &[u8] {
        &self.file.bytes[self.range.clone()]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolStatus {
    Json,
    Failed,
    Unknown,
    NotSent,
    Text,
}

pub struct ToolOutput {
    /// A compact JSON projection, complete tool result, or error diagnostic.
    pub bytes: Vec<u8>,
    pub status: ToolStatus,
}

impl ToolStatus {
    fn outcome(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::NotSent => "not_sent",
            Self::Json | Self::Text => unreachable!("successful tool result"),
        }
    }
}

impl ToolOutput {
    pub fn diagnostic(status: ToolStatus, message: impl std::fmt::Display) -> Self {
        let error = json!({"message": message.to_string(), "outcome": status.outcome()});
        Self {
            bytes: serde_json::to_vec(&json!({"error": error})).unwrap(),
            status,
        }
    }
}

struct OpenFile {
    ino: u64,
    bytes: Arc<[u8]>,
    modified: SystemTime,
    _handle: Option<OwnedSemaphorePermit>,
    _snapshot: Option<OwnedSemaphorePermit>,
}

/// Optional limits for concurrent file opens and their retained snapshots.
pub struct OpenLimits {
    pub handles: usize,
    pub snapshot_bytes: usize,
}

struct OpenBudget {
    handles: Arc<Semaphore>,
    snapshots: Arc<Semaphore>,
}

struct ObservedResource {
    size: u64,
    mime: Option<String>,
    digest: [u8; 32],
    fetched: FetchTime,
    modified: SystemTime,
}

#[derive(Default)]
struct Handles {
    open: HashMap<u64, Arc<OpenFile>>,
    // Attributes remain available after the cached bytes are evicted.
    observed: HashMap<u64, ObservedResource>,
    observed_mime_bytes: usize,
}

impl Handles {
    fn observe(&mut self, ino: u64, mut resource: ObservedResource) -> SystemTime {
        let previous = self.observed.get(&ino);
        if let Some(previous) = previous {
            let unchanged = previous.digest == resource.digest;
            // An in-flight fetch can finish after a newer one if invalidation
            // detached its cache slot. Give it a snapshot without rolling back stat.
            if previous.fetched.started > resource.fetched.started {
                return if unchanged {
                    previous.modified
                } else {
                    resource.fetched.timestamp
                };
            }
            resource.modified = if unchanged {
                if resource.mime.is_none() {
                    resource.mime = previous.mime.clone();
                }
                previous.modified
            } else {
                resource
                    .fetched
                    .timestamp
                    .max(previous.modified + Duration::from_nanos(1))
            };
        }
        self.observed_mime_bytes -= previous
            .and_then(|entry| entry.mime.as_ref())
            .map_or(0, String::capacity);
        if self.observed_mime_bytes + resource.mime.as_ref().map_or(0, String::capacity)
            > MAX_OBSERVED_MIME_BYTES
        {
            resource.mime = None;
        }
        self.observed_mime_bytes += resource.mime.as_ref().map_or(0, String::capacity);
        let modified = resource.modified;
        self.observed.insert(ino, resource);
        modified
    }
}

struct Backend {
    client: mcp::Client,
    cache: Cache,
    request_timeout: Duration,
    policy: Option<policy::Policy>,
}

/// A frozen MCP namespace with live clients, cached resource reads and open handles.
pub struct Vfs {
    tree: Tree,
    backends: Vec<Backend>,
    handles: Mutex<Handles>,
    open_budget: Option<OpenBudget>,
    next: AtomicU64,
    mounted: SystemTime,
}

impl Vfs {
    /// Discover the namespace, embed the script paths and apply any open-file limits.
    pub async fn connect(
        servers: Vec<Server>,
        scripts: &ScriptPaths,
        limits: Option<OpenLimits>,
    ) -> anyhow::Result<(Arc<Self>, Sessions)> {
        let open_budget = if let Some(limits) = limits {
            anyhow::ensure!(
                limits.handles <= Semaphore::MAX_PERMITS
                    && limits.snapshot_bytes <= Semaphore::MAX_PERMITS,
                "open limits exceed semaphore capacity"
            );
            Some(OpenBudget {
                handles: Arc::new(Semaphore::new(limits.handles)),
                snapshots: Arc::new(Semaphore::new(limits.snapshot_bytes)),
            })
        } else {
            None
        };
        // Sessions keep the order of the servers they were started from.
        let timeouts: Vec<_> = servers.iter().map(Server::request_timeout).collect();
        let policies: Vec<_> = session::tool_policies(&servers).collect();
        let (tree, services) = session::start_servers(servers, scripts).await?;
        let backends = services
            .iter()
            .map(|(_, service)| service)
            .zip(timeouts)
            .zip(policies)
            .map(|((service, request_timeout), policy)| Backend {
                client: service.peer().clone(),
                cache: service.service().clone(),
                request_timeout,
                policy,
            })
            .collect();
        let vfs = Self {
            tree,
            backends,
            handles: Mutex::default(),
            open_budget,
            next: AtomicU64::new(1),
            mounted: SystemTime::now(),
        };
        Ok((Arc::new(vfs), Sessions::new(services)))
    }

    fn node(&self, ino: u64) -> Result<&Node, FsError> {
        self.tree.node(ino).ok_or(FsError::NotFound)
    }

    pub fn lookup(&self, parent: u64, name: &OsStr) -> Result<Attr, FsError> {
        let dir = self.node(parent)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        let ino = match name.to_str() {
            Some(".") => parent,
            Some("..") => dir.parent,
            Some(name) => dir.child(name).ok_or(FsError::NotFound)?,
            None => return Err(FsError::NotFound),
        };
        self.attr(ino, None)
    }

    pub fn attr(&self, ino: u64, fh: Option<u64>) -> Result<Attr, FsError> {
        let node = self.node(ino)?;
        let (perm, size, modified) = match &node.entry.kind {
            Kind::Directory => (0o500, 0, self.mounted),
            Kind::Tool(tool) => (0o500, tool.script.len() as u64, self.mounted),
            Kind::Search(script) => (0o500, script.len() as u64, self.mounted),
            Kind::Resource(_) => {
                let handles = self.handles.lock().unwrap();
                let (size, modified) = fh
                    .and_then(|id| handles.open.get(&id))
                    .filter(|file| file.ino == ino)
                    .map(|file| (file.bytes.len() as u64, file.modified))
                    .or_else(|| {
                        handles
                            .observed
                            .get(&ino)
                            .map(|entry| (entry.size, entry.modified))
                    })
                    .unwrap_or((node.entry.size, self.mounted));
                (0o400, size, modified)
            }
        };
        Ok(Attr {
            ino,
            size,
            perm,
            kind: FileKind::of(node),
            nlink: node.nlink,
            timestamp: self.mounted,
            modified,
        })
    }

    pub fn readdir(
        &self,
        ino: u64,
        offset: usize,
    ) -> Result<impl Iterator<Item = DirEntry<'_>>, FsError> {
        let dir = self.node(ino)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok([(".", ino), ("..", dir.parent)]
            .into_iter()
            .skip(offset)
            .chain(
                dir.children
                    .iter()
                    .skip(offset.saturating_sub(2))
                    .map(|(name, child)| (name.as_str(), *child)),
            )
            .enumerate()
            .map(move |(index, (name, ino))| DirEntry {
                name,
                ino,
                kind: FileKind::of(self.tree.node(ino).unwrap()),
                next_offset: offset + index + 1,
            }))
    }

    pub async fn open(&self, ino: u64) -> Result<Opened, FsError> {
        let node = self.node(ino)?;
        if matches!(node.entry.kind, Kind::Directory) {
            return Err(FsError::IsDirectory);
        }
        let handle = self
            .open_budget
            .as_ref()
            .map(|budget| {
                budget
                    .handles
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| FsError::TooManyOpenFiles)
            })
            .transpose()?;
        let (bytes, metadata) = match &node.entry.kind {
            Kind::Directory => unreachable!(),
            Kind::Tool(tool) => (tool.script.clone(), None),
            Kind::Search(script) => (script.clone(), None),
            Kind::Resource(resource) => {
                let backend = &self.backends[node.server];
                let data = backend
                    .cache
                    .read(&backend.client, resource, backend.request_timeout)
                    .await
                    .map_err(|e| {
                        eprintln!("mcpfs: resources/read: {e:#}");
                        FsError::Io
                    })?;
                (data.bytes, Some((data.mime, data.digest, data.fetched)))
            }
        };
        // The catalog already owns script bytes. Charge each resource snapshot,
        // including shared cache hits, so cache eviction cannot increase this budget.
        let snapshot = self
            .open_budget
            .as_ref()
            .filter(|_| metadata.is_some() && !bytes.is_empty())
            .map(|budget| {
                let size = u32::try_from(bytes.len()).map_err(|_| FsError::SnapshotBudget)?;
                budget
                    .snapshots
                    .clone()
                    .try_acquire_many_owned(size)
                    .map_err(|_| FsError::SnapshotBudget)
            })
            .transpose()?;
        let fh = self.next.fetch_add(1, Ordering::Relaxed);
        let immutable = metadata.is_none();
        let mut handles = self.handles.lock().unwrap();
        let modified = if let Some((mime, digest, fetched)) = metadata {
            handles.observe(
                ino,
                ObservedResource {
                    size: bytes.len() as u64,
                    mime,
                    digest,
                    fetched,
                    modified: self.mounted,
                },
            )
        } else {
            self.mounted
        };
        handles.open.insert(
            fh,
            Arc::new(OpenFile {
                ino,
                bytes,
                modified,
                _handle: handle,
                _snapshot: snapshot,
            }),
        );
        Ok(Opened { fh, immutable })
    }

    pub fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<ReadBytes, FsError> {
        let file = self
            .handles
            .lock()
            .unwrap()
            .open
            .get(&fh)
            .filter(|file| file.ino == ino)
            .cloned()
            .ok_or(FsError::BadHandle)?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(file.bytes.len());
        let end = start.saturating_add(size as usize).min(file.bytes.len());
        Ok(ReadBytes {
            file,
            range: start..end,
        })
    }

    pub fn release(&self, ino: u64, fh: u64) -> bool {
        let file = {
            let mut handles = self.handles.lock().unwrap();
            if !handles.open.get(&fh).is_some_and(|file| file.ino == ino) {
                return false;
            }
            handles.open.remove(&fh)
        };
        file.is_some()
    }

    pub fn clear_handles(&self) {
        let open = std::mem::take(&mut self.handles.lock().unwrap().open);
        drop(open);
    }

    pub fn getxattr(&self, ino: u64, name: &OsStr) -> Result<Cow<'_, [u8]>, FsError> {
        let node = self.node(ino)?;
        if name == MIME
            && let Some(mime) = self
                .handles
                .lock()
                .unwrap()
                .observed
                .get(&ino)
                .and_then(|entry| entry.mime.clone())
        {
            return Ok(Cow::Owned(mime.into_bytes()));
        }
        name.to_str()
            .and_then(|name| node.entry.attrs.get(name))
            .map(|bytes| Cow::Borrowed(bytes.as_slice()))
            .ok_or(FsError::NoAttribute)
    }

    pub fn listxattr(&self, ino: u64) -> Result<Vec<&'static str>, FsError> {
        let node = self.node(ino)?;
        let mut names: Vec<_> = node.entry.attrs.keys().copied().collect();
        if !node.entry.attrs.contains_key(MIME)
            && self
                .handles
                .lock()
                .unwrap()
                .observed
                .get(&ino)
                .is_some_and(|entry| entry.mime.is_some())
        {
            names.push(MIME);
        }
        Ok(names)
    }

    pub fn validate_tool(&self, ino: u64, fh: u64) -> Result<(), FsError> {
        if !matches!(
            self.tree.node(ino).map(|node| &node.entry.kind),
            Some(Kind::Tool(_))
        ) {
            return Err(FsError::NotTool);
        }
        let handles = self.handles.lock().unwrap();
        if !handles.open.get(&fh).is_some_and(|file| file.ino == ino) {
            return Err(FsError::BadHandle);
        }
        Ok(())
    }

    pub async fn invoke(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        mut released: oneshot::Receiver<()>,
        full_result: bool,
    ) -> Result<ToolOutput, FsError> {
        self.validate_tool(ino, fh)?;
        let node = self.node(ino)?;
        let Kind::Tool(tool) = &node.entry.kind else {
            return Err(FsError::NotTool);
        };
        let backend = &self.backends[node.server];
        if let Some(policy) = &backend.policy {
            let allowed = tokio::select! {
                biased;
                _ = &mut released => false,
                allowed = policy.allows(&tool.name, &arguments) => allowed,
            };
            if !allowed {
                return Ok(ToolOutput::diagnostic(
                    ToolStatus::NotSent,
                    "tool call denied by policy",
                ));
            }
        }
        let result = mcp::call(
            &backend.client,
            &backend.cache,
            &tool.name,
            arguments,
            backend.request_timeout,
            Some(released),
            full_result,
        )
        .await;
        // A known failure can also have changed remote state. An unknown
        // result can still be changing it after this invocation returns.
        match result.status {
            ToolStatus::Unknown => backend.cache.quarantine(),
            ToolStatus::NotSent => {}
            _ => backend.cache.clear(),
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, UNIX_EPOCH};

    use super::*;

    #[test]
    fn unchanged_resource_keeps_last_supplied_mime() {
        let started = Instant::now();
        let resource = |ordinal: u64, byte, mime: Option<&str>| {
            let age = Duration::from_secs(ordinal);
            ObservedResource {
                size: 1,
                mime: mime.map(str::to_owned),
                digest: [byte; 32],
                fetched: FetchTime {
                    started: started + age,
                    timestamp: UNIX_EPOCH + age,
                },
                modified: UNIX_EPOCH,
            }
        };
        let mut handles = Handles::default();
        let ino = ROOT + 1;

        handles.observe(ino, resource(0, 1, Some("text/plain")));
        let retained_mime_bytes = handles.observed_mime_bytes;
        handles.observe(ino, resource(1, 1, None));
        assert_eq!(handles.observed[&ino].mime.as_deref(), Some("text/plain"));
        assert_eq!(handles.observed_mime_bytes, retained_mime_bytes);

        handles.observe(ino, resource(2, 1, Some("text/markdown")));
        assert_eq!(
            handles.observed[&ino].mime.as_deref(),
            Some("text/markdown")
        );

        handles.observe(ino, resource(3, 2, None));
        assert!(handles.observed[&ino].mime.is_none());
        assert_eq!(handles.observed_mime_bytes, 0);

        let mime = "m".repeat(MAX_OBSERVED_MIME_BYTES / 16);
        for index in 0..16 {
            handles.observe(ino + index, resource(4, 1, Some(&mime)));
        }
        assert_eq!(
            handles.observed[&(ino + 15)].mime.as_deref(),
            Some(mime.as_str())
        );
        handles.observe(ino + 16, resource(4, 1, Some("text/plain")));
        assert!(handles.observed[&(ino + 16)].mime.is_none());
    }

    #[test]
    fn older_fetch_cannot_rollback_resource_attributes() {
        let started = Instant::now();
        let resource = |ordinal: u8| {
            let age = Duration::from_secs(u64::from(ordinal));
            ObservedResource {
                size: u64::from(ordinal),
                mime: None,
                digest: [ordinal; 32],
                fetched: FetchTime {
                    started: started + age,
                    timestamp: UNIX_EPOCH + age,
                },
                modified: UNIX_EPOCH,
            }
        };
        let mut handles = Handles::default();
        let ino = ROOT + 1;
        handles.observe(ino, resource(0));
        let latest = handles.observe(ino, resource(2));
        let detached = handles.observe(ino, resource(1));
        assert!(detached < latest);
        assert_eq!(handles.observed[&ino].modified, latest);
        assert_eq!(handles.observed[&ino].size, 2);
    }
}
