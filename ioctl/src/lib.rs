use std::collections::HashMap;
use std::ffi::{CString, OsString};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mcpfs_vfs::{FsError, MAX_TOOL_INPUT, ToolOutput, ToolStatus, Vfs};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

pub const FRAME: usize = 4096;
const HEADER: usize = 4;
const PAYLOAD: usize = FRAME - HEADER;
pub const APPEND: u32 = nix::request_code_write!(b'M', 0x70, FRAME) as u32;
pub const RUN: u32 = nix::request_code_none!(b'M', 0x71) as u32;
pub const NEXT: u32 = nix::request_code_read!(b'M', 0x72, FRAME) as u32;
pub const RUN_JSON: u32 = nix::request_code_none!(b'M', 0x73) as u32;
pub const RESULT_JSON: i32 = 1;
pub const RESULT_FAILED: i32 = 2;
pub const RESULT_TEXT: i32 = 3;
pub const RESULT_UNKNOWN: i32 = 4;
pub const RESULT_NOT_SENT: i32 = 5;

fn result_status(status: ToolStatus) -> i32 {
    match status {
        ToolStatus::Json => RESULT_JSON,
        ToolStatus::Failed => RESULT_FAILED,
        ToolStatus::Text => RESULT_TEXT,
        ToolStatus::Unknown => RESULT_UNKNOWN,
        ToolStatus::NotSent => RESULT_NOT_SENT,
    }
}

pub fn errno(error: FsError) -> i32 {
    match error {
        FsError::NotFound => libc::ENOENT,
        FsError::NotDirectory => libc::ENOTDIR,
        FsError::IsDirectory => libc::EISDIR,
        FsError::BadHandle => libc::EBADF,
        FsError::TooManyOpenFiles => libc::EMFILE,
        FsError::SnapshotBudget => libc::ENOSPC,
        FsError::NoAttribute => libc::ENODATA,
        FsError::NotTool => libc::ENOTTY,
        FsError::Io => libc::EIO,
    }
}

pub fn listxattr(vfs: &Vfs, ino: u64) -> Result<Vec<u8>, i32> {
    let names = vfs.listxattr(ino).map_err(errno)?;
    Ok(names
        .into_iter()
        .flat_map(|name| name.bytes().chain([0]))
        .collect())
}

fn fill_frame(frame: &mut [u8], data: &[u8]) {
    frame[..HEADER].copy_from_slice(&(data.len() as u32).to_le_bytes());
    frame[HEADER..HEADER + data.len()].copy_from_slice(data);
}

fn frame(data: &[u8]) -> [u8; FRAME] {
    let mut frame = [0; FRAME];
    fill_frame(&mut frame, data);
    frame
}

fn payload(frame: &[u8]) -> Result<&[u8], i32> {
    let header = frame.get(..HEADER).ok_or(libc::EINVAL)?;
    let len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    frame[HEADER..].get(..len).ok_or(libc::EINVAL)
}

#[derive(Clone, Debug, Default)]
struct ByteBudget(Option<Arc<Semaphore>>);

impl ByteBudget {
    fn reserve(&self, bytes: usize) -> Result<Option<OwnedSemaphorePermit>, i32> {
        self.0
            .as_ref()
            .map(|budget| {
                budget
                    .clone()
                    .try_acquire_many_owned(bytes.try_into().map_err(|_| libc::ENOSPC)?)
                    .map_err(|_| libc::ENOSPC)
            })
            .transpose()
    }
}

#[derive(Debug, Default)]
struct BufferedInput {
    bytes: Box<[u8]>,
    len: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl BufferedInput {
    fn append(&mut self, bytes: &[u8], budget: &ByteBudget) -> Result<(), i32> {
        let end = self.len + bytes.len();
        if end > MAX_TOOL_INPUT {
            return Err(libc::E2BIG);
        }
        if end > self.bytes.len() {
            let capacity = end.max(self.bytes.len() * 2).min(MAX_TOOL_INPUT);
            // Account for both buffers while copying into the larger allocation.
            let permit = budget.reserve(capacity)?;
            let mut buffer = vec![0; capacity].into_boxed_slice();
            buffer[..self.len].copy_from_slice(self.as_slice());
            self.bytes = buffer;
            self.permit = permit;
        }
        self.bytes[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// State belongs to a single open file description. Only RUN may dispatch a remote call.
#[derive(Debug)]
enum Call {
    Input(BufferedInput),
    Running {
        _release: oneshot::Sender<()>,
    },
    Output {
        bytes: Vec<u8>,
        offset: usize,
        status: i32,
        _permit: Option<OwnedSemaphorePermit>,
    },
    Fault(i32),
    Done,
}

impl Call {
    fn append(&mut self, data: &[u8], budget: &ByteBudget) -> Result<(), i32> {
        let Self::Input(input) = self else {
            return Err(libc::EALREADY);
        };
        input.append(payload(data)?, budget)
    }

    fn begin(&mut self) -> Result<(BufferedInput, oneshot::Receiver<()>), i32> {
        let Self::Input(input) = self else {
            return Err(libc::EALREADY);
        };
        let bytes = std::mem::take(input);
        let (release, released) = oneshot::channel();
        *self = Self::Running { _release: release };
        Ok((bytes, released))
    }

    fn finish(&mut self, result: ToolOutput, budget: &ByteBudget) {
        if !matches!(self, Self::Running { .. }) {
            // RELEASE beat the result. Do not retain unreachable output.
            return;
        }
        *self = match budget.reserve(result.bytes.capacity()) {
            Ok(permit) => Self::Output {
                bytes: result.bytes,
                offset: 0,
                status: result_status(result.status),
                _permit: permit,
            },
            Err(error) => Self::Fault(error),
        };
    }

    fn next(&mut self) -> Result<(i32, Vec<u8>), i32> {
        let (bytes, offset, status) = match self {
            Self::Output {
                bytes,
                offset,
                status,
                ..
            } => (bytes, offset, *status),
            Self::Done => return Ok((0, vec![0; FRAME])),
            Self::Fault(error) => return Err(*error),
            _ => return Err(libc::EAGAIN),
        };
        let end = (*offset + PAYLOAD).min(bytes.len());
        let mut result = vec![0; FRAME];
        fill_frame(&mut result, &bytes[*offset..end]);
        if end == bytes.len() {
            *self = Self::Done;
        } else {
            *offset = end;
        }
        Ok((status, result))
    }
}

/// Linux's restricted ioctl framing is shared by the local and guest adapters.
#[derive(Default)]
pub struct Ioctls {
    calls: Mutex<HashMap<u64, Arc<Mutex<Call>>>>,
    budget: ByteBudget,
    call_limit: Option<Arc<Semaphore>>,
}

pub enum Prepared {
    Reply(i32, Vec<u8>),
    Run(Run),
}

pub struct Run {
    ino: u64,
    fh: u64,
    input: BufferedInput,
    released: oneshot::Receiver<()>,
    state: Arc<Mutex<Call>>,
    budget: ByteBudget,
    slot: Option<OwnedSemaphorePermit>,
    full_result: bool,
}

impl Ioctls {
    pub fn with_byte_limit(limit: usize) -> Self {
        Self {
            calls: Mutex::default(),
            budget: ByteBudget(Some(Arc::new(Semaphore::new(limit)))),
            call_limit: None,
        }
    }

    pub fn with_call_limit(mut self, limit: usize) -> Self {
        self.call_limit = Some(Arc::new(Semaphore::new(limit)));
        self
    }

    pub fn clear(&self, vfs: &Vfs) {
        let mut calls = self.calls.lock().unwrap();
        vfs.clear_handles();
        for (_, call) in calls.drain() {
            *call.lock().unwrap() = Call::Done;
        }
    }

    pub fn release(&self, vfs: &Vfs, ino: u64, fh: u64) {
        if vfs.release(ino, fh)
            && let Some(call) = self.calls.lock().unwrap().remove(&fh)
        {
            *call.lock().unwrap() = Call::Done;
        }
    }

    /// Prepare RUN synchronously so a later APPEND cannot race argument decoding.
    pub fn prepare(
        &self,
        vfs: &Vfs,
        ino: u64,
        fh: u64,
        cmd: u32,
        input: &[u8],
        output: u32,
    ) -> Result<Prepared, i32> {
        let state = {
            let mut calls = self.calls.lock().unwrap();
            vfs.validate_tool(ino, fh).map_err(errno)?;
            calls
                .entry(fh)
                .or_insert_with(|| Arc::new(Mutex::new(Call::Input(BufferedInput::default()))))
                .clone()
        };
        let mut call = state.lock().unwrap();
        match cmd {
            APPEND if input.len() == FRAME && output == 0 => {
                if let Err(error) = call.append(input, &self.budget) {
                    if error == libc::ENOSPC && self.call_limit.is_some() {
                        *call = Call::Done;
                    }
                    return Err(error);
                }
                Ok(Prepared::Reply(0, Vec::new()))
            }
            RUN | RUN_JSON if input.is_empty() && output == 0 => {
                let (input, released) = call.begin()?;
                let slot = if let Some(limit) = &self.call_limit {
                    let Ok(slot) = limit.clone().try_acquire_owned() else {
                        *call = Call::Done;
                        return Err(libc::EAGAIN);
                    };
                    Some(slot)
                } else {
                    None
                };
                drop(call);
                Ok(Prepared::Run(Run {
                    ino,
                    fh,
                    input,
                    released,
                    state,
                    budget: self.budget.clone(),
                    slot,
                    full_result: cmd == RUN_JSON,
                }))
            }
            NEXT if input.is_empty() && output as usize == FRAME => {
                let (status, bytes) = call.next()?;
                Ok(Prepared::Reply(status, bytes))
            }
            _ => Err(libc::ENOTTY),
        }
    }
}

impl Run {
    pub async fn execute(self, vfs: &Vfs) {
        let Self {
            ino,
            fh,
            input,
            released,
            state,
            budget,
            slot,
            full_result,
        } = self;
        let parsed = tokio::task::spawn_blocking(move || serde_json::from_slice(input.as_slice()));
        let result = match parsed.await {
            Ok(Ok(arguments)) => vfs
                .invoke(ino, fh, arguments, released, full_result)
                .await
                .map_err(errno),
            Ok(Err(_)) => Err(libc::EINVAL),
            Err(error) => {
                eprintln!("mcpfs: decoding tool arguments: {error}");
                Err(libc::EIO)
            }
        }
        .unwrap_or_else(|error| {
            ToolOutput::diagnostic(ToolStatus::NotSent, io::Error::from_raw_os_error(error))
        });
        let mut call = state.lock().unwrap();
        call.finish(result, &budget);
        drop(slot);
    }
}

fn ioctl(file: &File, cmd: u32, frame: Option<&mut [u8; FRAME]>) -> io::Result<i32> {
    let ptr = frame.map_or(std::ptr::null_mut(), |b| b.as_mut_ptr());
    // SAFETY: cmd describes either no argument or exactly FRAME initialized bytes. The buffer
    // lives through the syscall and the kernel copies it across the restricted FUSE ioctl ABI.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), cmd as _, ptr) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

/// Send one JSON object over the script's own fd and read the complete result and status.
fn invoke(path: &Path, input: &[u8], full_result: bool) -> Result<(Vec<u8>, i32), ToolOutput> {
    let problem =
        |status, action, error| ToolOutput::diagnostic(status, format!("{action}: {error}"));
    let file = File::open(path).map_err(|error| {
        let action = match error.raw_os_error() {
            Some(libc::EMFILE) => "opening mounted tool (open-file limit)",
            Some(libc::EAGAIN) => "opening mounted tool (deferred open limit)",
            _ => "opening mounted tool",
        };
        problem(ToolStatus::NotSent, action, error)
    })?;
    for chunk in input.chunks(PAYLOAD) {
        ioctl(&file, APPEND, Some(&mut frame(chunk))).map_err(|error| {
            let action = match error.raw_os_error() {
                Some(libc::ENOSPC) => "appending ioctl arguments (tool buffer byte limit)",
                Some(libc::E2BIG) => "appending ioctl arguments (tool input size limit)",
                _ => "appending ioctl arguments",
            };
            problem(ToolStatus::NotSent, action, error)
        })?;
    }
    ioctl(&file, if full_result { RUN_JSON } else { RUN }, None).map_err(|error| {
        let status = match error.raw_os_error() {
            Some(
                libc::EAGAIN
                | libc::ENOSPC
                | libc::EALREADY
                | libc::EINVAL
                | libc::ENOTTY
                | libc::EBADF,
            ) => ToolStatus::NotSent,
            _ => ToolStatus::Unknown,
        };
        let action = if error.raw_os_error() == Some(libc::EAGAIN) {
            "starting mounted tool (concurrent tool call limit)"
        } else {
            "starting mounted tool"
        };
        problem(status, action, error)
    })?;
    let mut status = 0;
    let mut bytes = Vec::new();
    let mut delay = Duration::from_millis(1);
    loop {
        let mut buf = [0; FRAME];
        let result = match ioctl(&file, NEXT, Some(&mut buf)) {
            Ok(result) => result,
            Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
                continue;
            }
            Err(error) => {
                let action = if error.raw_os_error() == Some(libc::ENOSPC) {
                    "reading ioctl result (tool buffer byte limit)"
                } else {
                    "reading ioctl result"
                };
                return Err(problem(ToolStatus::Unknown, action, error));
            }
        };
        let chunk = payload(&buf).map_err(|error| {
            problem(
                ToolStatus::Unknown,
                "decoding ioctl result frame",
                io::Error::from_raw_os_error(error),
            )
        })?;
        if chunk.is_empty() {
            break;
        }
        status = result;
        bytes.extend_from_slice(chunk);
    }
    Ok((bytes, status))
}

/// The helper rejected its arguments before opening the mounted tool.
#[derive(Debug)]
pub struct ToolInputError;

impl std::fmt::Display for ToolInputError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("invalid tool arguments")
    }
}

impl std::error::Error for ToolInputError {}

pub fn invoke_cli(file: &Path, mut args: &[OsString]) -> Result<u8> {
    let mut pretty = false;
    let mut json = false;
    let mut media = None;
    loop {
        match args {
            [flag, rest @ ..] if flag == "--pretty" => {
                pretty = true;
                args = rest;
            }
            [flag, rest @ ..] if flag == "--json" => {
                json = true;
                args = rest;
            }
            [flag, dir, rest @ ..] if flag == "--media-dir" => {
                media = Some(MediaDir::open(Path::new(dir)).context(ToolInputError)?);
                args = rest;
            }
            _ => break,
        }
    }
    let input = mcpfs_vfs::tool_input(args).context(ToolInputError)?;
    let (bytes, status) = match invoke(file, &input, json || media.is_some()) {
        Ok(result) => result,
        Err(result) => (result.bytes, result_status(result.status)),
    };
    let deliver = || {
        if status == RESULT_JSON
            && let Some(media) = media
        {
            let mut result = serde_json::from_slice(&bytes).context("invalid tool result")?;
            media.extract(file, &mut result)?;
            write_json(&result, pretty, io::stdout().lock())?;
            return Ok(0);
        }
        write_result(&bytes, pretty, status, io::stdout().lock())
    };
    match deliver() {
        Ok(exit) => Ok(exit),
        Err(error) => {
            eprintln!("mcpfs: delivering tool result: {error:#}");
            Ok(if status == RESULT_NOT_SENT { 4 } else { 3 })
        }
    }
}

struct MediaDir {
    directory: File,
    path: PathBuf,
}

impl MediaDir {
    fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("--media-dir must be an existing directory")?;
        ensure!(
            path.to_str().is_some(),
            "--media-dir must have a UTF-8 path"
        );
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .context("--media-dir must be an existing directory")?;
        Ok(Self { directory, path })
    }

    fn extract(&self, tool: &Path, result: &mut Value) -> Result<()> {
        let blocks = result["content"]
            .as_array_mut()
            .context("invalid tool result content")?;
        let mut stem = None;
        let mut counter = 0u64;
        for block in blocks {
            if !matches!(block["type"].as_str(), Some("image" | "audio")) {
                continue;
            }
            let data = block["data"].as_str().context("invalid media data")?;
            let bytes = STANDARD
                .decode(data)
                .map_err(|_| anyhow::anyhow!("invalid media base64"))?;
            let ext = match block["mimeType"].as_str() {
                Some("image/png") => "png",
                Some("image/jpeg") => "jpg",
                Some("image/gif") => "gif",
                Some("image/webp") => "webp",
                Some("audio/wav") => "wav",
                Some("audio/mpeg") => "mp3",
                Some("audio/ogg") => "ogg",
                Some("audio/flac") => "flac",
                _ => "bin",
            };
            let stem = stem.get_or_insert_with(|| {
                tool.file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("tool"))
                    .as_encoded_bytes()
                    .iter()
                    .take(160)
                    .map(|&byte| {
                        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
                            char::from(byte)
                        } else {
                            '_'
                        }
                    })
                    .collect::<String>()
            });
            let path = loop {
                counter += 1;
                let name = format!("{stem}-{counter}.{ext}");
                match self.create(&name) {
                    Ok(mut file) => {
                        file.set_permissions(Permissions::from_mode(0o600))?;
                        file.write_all(&bytes)?;
                        break self.path.join(name);
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error).context("creating media file"),
                }
            };
            let fields = block.as_object_mut().unwrap();
            fields.remove("data");
            fields.insert(
                "path".into(),
                Value::String(path.into_os_string().into_string().unwrap()),
            );
        }
        Ok(())
    }

    fn create(&self, name: &str) -> io::Result<File> {
        let name = CString::new(name).unwrap();
        // New files are opened relative to the validated directory, never a rebuilt path.
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_CLOEXEC | libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor owned by this file.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn write_json(result: &Value, pretty: bool, mut out: impl Write) -> Result<()> {
    if pretty {
        serde_json::to_writer_pretty(&mut out, result)?;
    } else {
        serde_json::to_writer(&mut out, result)?;
    }
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn write_result(bytes: &[u8], pretty: bool, status: i32, mut out: impl Write) -> Result<u8> {
    if status == RESULT_TEXT {
        let text: String = serde_json::from_slice(bytes).context("invalid text tool result")?;
        out.write_all(text.as_bytes())?;
        out.flush()?;
        return Ok(0);
    }
    let exit = match status {
        RESULT_JSON => 0,
        RESULT_FAILED => 1,
        RESULT_UNKNOWN => 3,
        RESULT_NOT_SENT => 4,
        _ => anyhow::bail!("invalid ioctl result status {status}"),
    };
    if pretty {
        let result: Value = serde_json::from_slice(bytes).context("invalid tool result")?;
        write_json(&result, true, &mut out)?;
    } else {
        out.write_all(bytes)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_output_reports_a_broken_pipe() {
        struct BrokenPipe;

        impl Write for BrokenPipe {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (input, pretty, status) in [
            (br#""short text""#.as_slice(), false, RESULT_TEXT),
            (b"{}", false, RESULT_JSON),
            (b"{}", true, RESULT_JSON),
        ] {
            let output = io::BufWriter::new(BrokenPipe);
            let result = write_result(input, pretty, status, output).unwrap_err();
            assert_eq!(
                result.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn compact_and_pretty_json_preserve_newlines_inside_strings() {
        let input = br#"["one\ntwo\r\n","literal\\n"]"#;
        let cases: &[(bool, &[u8])] = &[
            (false, b"[\"one\\ntwo\\r\\n\",\"literal\\\\n\"]\n"),
            (true, b"[\n  \"one\\ntwo\\r\\n\",\n  \"literal\\\\n\"\n]\n"),
        ];
        for &(pretty, expected) in cases {
            let mut output = Vec::new();
            assert_eq!(
                write_result(input, pretty, RESULT_JSON, &mut output).unwrap(),
                0
            );
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn compact_daemon_output_preserves_bytes_and_status() {
        let input = br#"{"resultType":"complete","content":[],"isError":true}"#;
        let mut output = Vec::new();
        assert_eq!(
            write_result(input, false, RESULT_FAILED, &mut output).unwrap(),
            1
        );
        assert_eq!(output.strip_suffix(b"\n"), Some(input.as_slice()));
    }

    #[test]
    fn frame_state_machine() {
        let budget = ByteBudget::default();
        let mut call = Call::Input(BufferedInput::default());
        assert!(matches!(call.next(), Err(libc::EAGAIN)));
        assert!(call.append(&[0xff; FRAME], &budget).is_err());
        call.append(&frame(b"{"), &budget).unwrap();
        call.append(&frame(b"}"), &budget).unwrap();
        assert_eq!(call.begin().unwrap().0.as_slice(), b"{}");
        assert!(matches!(call.begin(), Err(libc::EALREADY)));
        assert_eq!(call.append(&frame(b"x"), &budget), Err(libc::EALREADY));
        let expected = vec![0xab; FRAME * 3];
        call.finish(
            ToolOutput {
                bytes: expected.clone(),
                status: ToolStatus::Json,
            },
            &budget,
        );
        let mut bytes = Vec::new();
        loop {
            let (_, buf) = call.next().unwrap();
            let chunk = payload(&buf).unwrap();
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(chunk);
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn buffered_inputs_share_the_budget_across_handles_and_running_calls() {
        let budget = Ioctls::with_byte_limit(12).budget;
        let mut first = Call::Input(BufferedInput::default());
        let mut second = Call::Input(BufferedInput::default());
        first.append(&frame(b"one "), &budget).unwrap();
        second.append(&frame(b"other"), &budget).unwrap();
        assert_eq!(first.append(&frame(b"two"), &budget), Err(libc::ENOSPC));

        let running_input = second.begin().unwrap();
        drop(second);
        assert_eq!(first.append(&frame(b"two"), &budget), Err(libc::ENOSPC));
        drop(running_input);
        first.append(&frame(b"two"), &budget).unwrap();
        assert_eq!(first.begin().unwrap().0.as_slice(), b"one two");
    }

    #[test]
    fn last_output_frame_releases_the_budget_before_close() {
        let budget = Ioctls::with_byte_limit(PAYLOAD + 1).budget;
        let mut first = Call::Input(BufferedInput::default());
        first.begin().unwrap();
        first.finish(
            ToolOutput {
                bytes: vec![1; PAYLOAD + 1],
                status: ToolStatus::Json,
            },
            &budget,
        );
        let mut second = Call::Input(BufferedInput::default());
        assert_eq!(second.append(&frame(b"x"), &budget), Err(libc::ENOSPC));
        assert_eq!(payload(&first.next().unwrap().1).unwrap().len(), PAYLOAD);
        let mut completed_call = Call::Input(BufferedInput::default());
        completed_call.begin().unwrap();
        completed_call.finish(
            ToolOutput {
                bytes: vec![1],
                status: ToolStatus::Json,
            },
            &budget,
        );
        assert!(matches!(completed_call.next(), Err(libc::ENOSPC)));
        assert!(matches!(completed_call.begin(), Err(libc::EALREADY)));

        assert_eq!(payload(&first.next().unwrap().1).unwrap(), &[1]);
        second.append(&frame(b"x"), &budget).unwrap();
        assert!(payload(&first.next().unwrap().1).unwrap().is_empty());
        assert!(matches!(first.begin(), Err(libc::EALREADY)));
    }
}
