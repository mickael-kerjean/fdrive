use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, OpenFlags,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, ReplyXattr,
    Request, TimeOrNow, WriteFlags,
};

use crate::adapter::{Adapter, THUMBNAIL_FH};
use fdrive_core::path::RelPath;

const TTL: Duration = Duration::from_secs(5);
const ROOT: u64 = 1;

#[derive(Clone)]
pub struct MountFs {
    rt: tokio::runtime::Handle,
    wire: Arc<Wire>,
}

struct Wire {
    adapter: Arc<Adapter>,
    inodes: Mutex<InodeTable>,
    directories: Mutex<HashMap<u64, DirectoryListing>>,
    next_directory: AtomicU64,
    uid: u32,
    gid: u32,
}

type DirectoryListing = Vec<(INodeNo, FileType, String)>;

struct InodeTable {
    paths: HashMap<u64, RelPath>,
    inos: HashMap<RelPath, u64>,
    lookups: HashMap<u64, u64>,
    next_ino: u64,
}

impl Filesystem for MountFs {
    fn init(&mut self, _req: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(fuser::InitFlags::FUSE_ATOMIC_O_TRUNC);
        let _ = config.set_max_write(1 << 20);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(path) = self.wire.child(parent.0, name) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| match wire.attr(&path) {
            Some(attr) => {
                wire.bump(attr.ino.0);
                reply.entry(&TTL, &attr, Generation(0));
            }
            None => reply.entry(&Duration::ZERO, &wire.make_attr(0, false, 0, SystemTime::UNIX_EPOCH), Generation(0)),
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.wire.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| match wire.attr(&path) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| {
            if let Some(size) = size {
                log::debug!("truncate path={path} size={size}");
                if let Err(err) = wire.adapter.fs().truncate(&path, size) {
                    return reply.error(Errno::from(err));
                }
            }
            match wire.attr(&path) {
                Some(attr) => reply.attr(&TTL, &attr),
                None => reply.error(Errno::ENOENT),
            }
        });
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let Some(dir) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let pid = req.pid();
        self.go(move |wire| {
            log::debug!(
                "ls path={dir} by={}#{pid}",
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .unwrap_or_default()
                    .trim()
            );
            let listing = match wire.adapter.fs().ls(&dir) {
                Ok(listing) => listing,
                Err(err) => return reply.error(Errno::from(err)),
            };
            let mut items: Vec<(INodeNo, FileType, String)> = vec![
                (ino, FileType::Directory, ".".to_string()),
                (INodeNo(ROOT), FileType::Directory, "..".to_string()),
            ];
            for entry in listing {
                let kind = match entry.kind {
                    fdrive_core::remote::FileType::Directory => FileType::Directory,
                    fdrive_core::remote::FileType::File => FileType::RegularFile,
                };
                let child = dir.join(&entry.name);
                if child.parent_or_root() != dir {
                    continue;
                }
                items.push((INodeNo(wire.ino(&child)), kind, entry.name));
            }
            let fh = wire.next_directory.fetch_add(1, Ordering::Relaxed);
            wire.directories.lock().unwrap().insert(fh, items);
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let directories = self.wire.directories.lock().unwrap();
        let Some(items) = directories.get(&fh.0) else {
            return reply.error(Errno::EBADF);
        };
        for (i, (ino, kind, name)) in items.iter().enumerate().skip(offset as usize) {
            if reply.add(*ino, (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.wire.directories.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let Some(path) = self.wire.child(parent.0, name) else {
            return reply.error(Errno::EINVAL);
        };
        self.go(move |wire| {
            log::debug!("mkdir path={path}");
            if let Err(err) = wire.adapter.fs().mkdir(&path) {
                return reply.error(Errno::from(err));
            }
            match wire.attr(&path) {
                Some(attr) => {
                    wire.bump(attr.ino.0);
                    reply.entry(&TTL, &attr, Generation(0));
                }
                None => reply.error(Errno::EIO),
            }
        });
    }

    fn create(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, _flags: i32, reply: ReplyCreate) {
        let Some(path) = self.wire.child(parent.0, name) else {
            return reply.error(Errno::EINVAL);
        };
        self.go(move |wire| {
            log::debug!("create path={path}");
            if let Err(err) = wire.adapter.fs().create(&path) {
                return reply.error(Errno::from(err));
            }
            let attr = wire.make_attr(wire.ino(&path), false, 0, SystemTime::now());
            wire.bump(attr.ino.0);
            let fh = wire.adapter.fs().opened(&path, true);
            reply.created(&TTL, &attr, Generation(0), FileHandle(fh), FopenFlags::empty());
        });
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let is_thumbnailer = std::fs::read_link(format!("/proc/{}/exe", req.pid())).is_ok_and(|exe| {
            let exe = exe.file_name().and_then(|exe| exe.to_str()).unwrap_or_default();
            exe.ends_with("thumbnailer") || ["tumblerd"].contains(&exe)
        });
        if is_thumbnailer {
            let name = path.name().to_ascii_lowercase();
            if ![".jpg", ".jpeg", ".png"].iter().any(|ext| name.ends_with(ext)) {
                log::debug!("open path={path} refused: thumbnailer");
                return reply.error(Errno::EACCES);
            }
            return reply.opened(FileHandle(THUMBNAIL_FH), FopenFlags::FOPEN_DIRECT_IO);
        }
        self.go(move |wire| {
            log::debug!("open path={path} flags={flags:x}");
            let writable = flags.0 & libc::O_ACCMODE != libc::O_RDONLY;
            let result = if flags.0 & libc::O_TRUNC != 0 {
                wire.adapter.fs().truncate(&path, 0)
            } else if writable {
                wire.adapter.cache().hydrate(&path)
            } else {
                wire.adapter.cache().prefetch(&path)
            };
            match result {
                Ok(()) => reply.opened(FileHandle(wire.adapter.fs().opened(&path, writable)), FopenFlags::empty()),
                Err(err) => reply.error(Errno::from(err)),
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| match wire.adapter.fs().read(fh.0, &path, offset, size) {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(Errno::from(err)),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let data = data.to_vec();
        self.go(move |wire| match wire.adapter.fs().write(fh.0, &path, offset, &data) {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(Errno::from(err)),
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(path) = self.wire.child(parent.0, name) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| {
            log::debug!("rm path={path}");
            match wire.adapter.fs().delete(&path, false) {
                Ok(()) => {
                    wire.release(&path);
                    reply.ok();
                }
                Err(err) => reply.error(Errno::from(err)),
            }
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(path) = self.wire.child(parent.0, name) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| {
            log::debug!("rmdir path={path}");
            match wire.adapter.fs().rmdir(&path) {
                Ok(()) => {
                    wire.release(&path);
                    reply.ok();
                }
                Err(err) => reply.error(Errno::from(err)),
            }
        });
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let (Some(from), Some(to)) = (self.wire.child(parent.0, name), self.wire.child(newparent.0, newname)) else {
            return reply.error(Errno::ENOENT);
        };
        self.go(move |wire| {
            log::debug!("mv from={from} to={to}");
            match wire.adapter.fs().rename(&from, &to) {
                Ok(()) => {
                    wire.remap(&from, &to);
                    reply.ok();
                }
                Err(err) => reply.error(Errno::from(err)),
            }
        });
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.wire.adapter.fs().closed(fh.0);
        reply.ok();
    }

    fn setxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, value: &[u8], flags: i32, _position: u32, reply: ReplyEmpty) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let Some(name) = name.to_str() else {
            return reply.error(Errno::EINVAL);
        };
        match self.wire.adapter.fs().xattr().set(&path, name, value, flags) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        match name.to_str().and_then(|name| self.wire.adapter.fs().xattr().get(&path, name)) {
            Some(value) => xattr_reply(reply, &value, size),
            None => reply.error(Errno::ENODATA),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        xattr_reply(reply, &self.wire.adapter.fs().xattr().list(&path), size);
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(path) = self.wire.path(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let Some(name) = name.to_str() else {
            return reply.error(Errno::EINVAL);
        };
        match self.wire.adapter.fs().xattr().remove(&path, name) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }
}

impl MountFs {
    pub fn new(adapter: Arc<Adapter>, rt: tokio::runtime::Handle) -> Self {
        let root = RelPath::root();
        Self {
            rt,
            wire: Arc::new(Wire {
                adapter,
                inodes: Mutex::new(InodeTable {
                    paths: HashMap::from([(ROOT, root.clone())]),
                    inos: HashMap::from([(root, ROOT)]),
                    lookups: HashMap::new(),
                    next_ino: 2,
                }),
                directories: Mutex::new(HashMap::new()),
                next_directory: AtomicU64::new(1),
                uid: unsafe { libc::getuid() },
                gid: unsafe { libc::getgid() },
            }),
        }
    }

    pub fn watch(&self, notifier: fuser::Notifier) -> fdrive_core::engine::Watch {
        let wire = self.wire.clone();
        self.wire.adapter.watch(move |changes| {
            let (inodes, entries): (Vec<_>, Vec<_>) = {
                let table = wire.inodes.lock().unwrap();
                let paths: Vec<_> = table.inos.keys().filter(|p| changes.affects(p)).collect();
                let inodes = paths.iter().filter_map(|p| table.inos.get(*p).copied()).collect();
                let entries = paths
                    .iter()
                    .filter(|p| !p.is_root())
                    .filter_map(|p| table.inos.get(&p.parent_or_root()).map(|ino| (*ino, p.name().to_owned())))
                    .collect();
                (inodes, entries)
            };
            for ino in inodes {
                if let Err(err) = notifier.inval_inode(INodeNo(ino), 0, 0) {
                    log::debug!("watch invalidate inode {ino}: {err}");
                }
            }
            for (parent, name) in entries {
                if let Err(err) = notifier.inval_entry(INodeNo(parent), OsStr::new(&name)) {
                    log::debug!("watch invalidate entry {parent}/{name}: {err}");
                }
            }
        })
    }

    fn go(&self, task: impl FnOnce(&Wire) + Send + 'static) {
        let wire = self.wire.clone();
        self.rt.spawn_blocking(move || task(&wire));
    }
}

impl InodeTable {
    fn ino(&mut self, path: &RelPath) -> u64 {
        if let Some(ino) = self.inos.get(path) {
            return *ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.inos.insert(path.clone(), ino);
        self.paths.insert(ino, path.clone());
        ino
    }

    fn bump(&mut self, ino: u64) {
        if ino != ROOT {
            *self.lookups.entry(ino).or_insert(0) += 1;
        }
    }

    fn forget(&mut self, ino: u64, n: u64) {
        if let Some(count) = self.lookups.get_mut(&ino) {
            *count = count.saturating_sub(n);
            if *count == 0 {
                self.lookups.remove(&ino);
                // A path keeps its inode number for the life of the mount: when the kernel
                // drops a dentry (cache pressure, invalidation after a remote change) the next
                // lookup must return the same number, or watchers such as KDE's KDirWatch see
                // the directory as deleted. Only numbers released by a delete go away.
                if self.paths.get(&ino).is_some_and(|path| self.inos.get(path) != Some(&ino)) {
                    self.paths.remove(&ino);
                }
            }
        }
    }

    /// Detaches `path` and everything below it from their inode numbers once they no
    /// longer exist, so a file created later under the same name gets a fresh number.
    fn release(&mut self, path: &RelPath) {
        let released: Vec<(RelPath, u64)> = self
            .inos
            .iter()
            .filter(|(p, _)| *p == path || p.is_descendant_of(path))
            .map(|(p, i)| (p.clone(), *i))
            .collect();
        for (p, ino) in released {
            self.inos.remove(&p);
            if !self.lookups.contains_key(&ino) {
                self.paths.remove(&ino);
            }
        }
    }
}

impl Wire {
    fn ino(&self, path: &RelPath) -> u64 {
        self.inodes.lock().unwrap().ino(path)
    }

    fn bump(&self, ino: u64) {
        self.inodes.lock().unwrap().bump(ino);
    }

    fn forget(&self, ino: u64, n: u64) {
        self.inodes.lock().unwrap().forget(ino, n);
    }

    fn path(&self, ino: u64) -> Option<RelPath> {
        self.inodes.lock().unwrap().paths.get(&ino).cloned()
    }

    fn child(&self, parent: u64, name: &OsStr) -> Option<RelPath> {
        let name = name.to_str()?;
        let path = self.path(parent)?.join(name);
        (path.parent_or_root() == self.path(parent)?).then_some(path)
    }

    fn attr(&self, path: &RelPath) -> Option<FileAttr> {
        let (is_dir, size, mtime) = self.adapter.fs().attr(path).ok()??;
        Some(self.make_attr(self.ino(path), is_dir, size, mtime))
    }

    fn make_attr(&self, ino: u64, is_dir: bool, size: u64, mtime: SystemTime) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: if is_dir { FileType::Directory } else { FileType::RegularFile },
            perm: if is_dir { 0o755 } else { 0o644 },
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn release(&self, path: &RelPath) {
        self.inodes.lock().unwrap().release(path);
    }

    fn remap(&self, from: &RelPath, to: &RelPath) {
        let mut inodes = self.inodes.lock().unwrap();
        if to != from {
            inodes.release(to);
        }
        let moved: Vec<(RelPath, u64)> = inodes
            .inos
            .iter()
            .filter(|(p, _)| *p == from || p.is_descendant_of(from))
            .map(|(p, i)| (p.clone(), *i))
            .collect();
        for (old, ino) in moved {
            let new = RelPath::new(&old.as_str().replacen(from.as_str(), to.as_str(), 1));
            inodes.inos.remove(&old);
            inodes.inos.insert(new.clone(), ino);
            inodes.paths.insert(ino, new);
        }
    }
}

fn xattr_reply(reply: ReplyXattr, data: &[u8], size: u32) {
    if size == 0 {
        reply.size(data.len() as u32);
    } else if data.len() as u32 <= size {
        reply.data(data);
    } else {
        reply.error(Errno::ERANGE);
    }
}

#[cfg(test)]
#[path = "wire_test.rs"]
mod tests;
