use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyIoctl, ReplyOpen, ReplyXattr, Request,
};
use mcpfs_ioctl::{Ioctls, Prepared, errno, listxattr};
use mcpfs_vfs::{Attr, FileKind, OpenLimits, Vfs};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

const TTL: Duration = Duration::from_secs(1);

pub(crate) const OPEN_LIMITS: OpenLimits = OpenLimits {
    handles: 512,
    snapshot_bytes: 128 * 1024 * 1024,
};
const DEFERRED_OPENS: usize = 64;
const TOOL_CALLS: usize = 64;
const TOOL_BUFFER_BYTES: usize = 256 * 1024 * 1024;

pub(crate) struct Mount {
    vfs: Arc<Vfs>,
    ioctls: Ioctls,
    opens: Arc<Semaphore>,
    runtime: Handle,
    uid: u32,
    gid: u32,
}

fn file_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Directory => FileType::Directory,
        FileKind::File => FileType::RegularFile,
    }
}

impl Mount {
    pub(crate) fn new(vfs: Arc<Vfs>, runtime: Handle) -> Self {
        Self {
            vfs,
            ioctls: Ioctls::with_byte_limit(TOOL_BUFFER_BYTES).with_call_limit(TOOL_CALLS),
            opens: Arc::new(Semaphore::new(DEFERRED_OPENS)),
            runtime,
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
        }
    }

    fn file_attr(&self, attr: Attr) -> FileAttr {
        FileAttr {
            ino: attr.ino,
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: attr.timestamp,
            mtime: attr.modified,
            ctime: attr.modified,
            crtime: attr.timestamp,
            kind: file_type(attr.kind),
            perm: attr.perm,
            nlink: attr.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

fn xattr(reply: ReplyXattr, size: u32, bytes: &[u8]) {
    if bytes.len() > 65_536 {
        reply.error(libc::E2BIG);
    } else if size == 0 {
        reply.size(bytes.len() as u32);
    } else if (size as usize) < bytes.len() {
        reply.error(libc::ERANGE);
    } else {
        reply.data(bytes);
    }
}

impl Filesystem for Mount {
    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        match self.vfs.lookup(parent, name) {
            Ok(attr) => reply.entry(&TTL, &self.file_attr(attr), 0),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn getattr(&mut self, _: &Request<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        match self.vfs.attr(ino, fh) {
            Ok(attr) => reply.attr(&TTL, &self.file_attr(attr)),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let entries = match self.vfs.readdir(ino, offset) {
            Ok(entries) => entries,
            Err(error) => return reply.error(errno(error)),
        };
        for entry in entries {
            if reply.add(
                entry.ino,
                entry.next_offset as i64,
                file_type(entry.kind),
                entry.name,
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        let Ok(slot) = self.opens.clone().try_acquire_owned() else {
            return reply.error(libc::EAGAIN);
        };
        let vfs = self.vfs.clone();
        self.runtime.spawn(async move {
            let _slot = slot;
            match vfs.open(ino).await {
                Ok(opened) => {
                    let flags = if opened.immutable {
                        fuser::consts::FOPEN_KEEP_CACHE
                    } else {
                        fuser::consts::FOPEN_DIRECT_IO
                    };
                    reply.opened(opened.fh, flags);
                }
                Err(error) => reply.error(errno(error)),
            }
        });
    }

    fn read(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        let Ok(offset) = u64::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        match self.vfs.read(ino, fh, offset, size) {
            Ok(bytes) => {
                self.runtime
                    .spawn_blocking(move || reply.data(bytes.as_ref()));
            }
            Err(error) => reply.error(errno(error)),
        }
    }

    fn release(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.ioctls.release(&self.vfs, ino, fh);
        reply.ok();
    }

    fn getxattr(&mut self, _: &Request<'_>, ino: u64, name: &OsStr, size: u32, reply: ReplyXattr) {
        match self.vfs.getxattr(ino, name) {
            Ok(bytes) => xattr(reply, size, bytes.as_ref()),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn listxattr(&mut self, _: &Request<'_>, ino: u64, size: u32, reply: ReplyXattr) {
        match listxattr(&self.vfs, ino) {
            Ok(bytes) => xattr(reply, size, &bytes),
            Err(error) => reply.error(error),
        }
    }

    fn ioctl(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: u32,
        cmd: u32,
        input: &[u8],
        output: u32,
        reply: ReplyIoctl,
    ) {
        match self.ioctls.prepare(&self.vfs, ino, fh, cmd, input, output) {
            Ok(Prepared::Reply(status, bytes)) => reply.ioctl(status, &bytes),
            Ok(Prepared::Run(run)) => {
                let vfs = self.vfs.clone();
                self.runtime.spawn(async move {
                    run.execute(&vfs).await;
                });
                reply.ioctl(0, &[]);
            }
            Err(error) => reply.error(error),
        }
    }
}
