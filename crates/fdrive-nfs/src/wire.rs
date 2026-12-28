use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use fdrive_core::path::RelPath;
use fdrive_linux::adapter::Adapter;
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_size3, specdata3};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

const ROOT: u64 = 1;
const IDLE: Duration = Duration::from_secs(2);
const NO_HANDLE: u64 = u64::MAX;

#[derive(Clone)]
pub struct NfsFs(Arc<Wire>);

struct Wire {
    adapter: Arc<Adapter>,
    ids: Mutex<Ids>,
    writers: Mutex<HashMap<u64, (u64, Instant)>>,
    changed: Mutex<HashMap<u64, SystemTime>>,
}

struct Ids {
    paths: HashMap<u64, RelPath>,
    ids: HashMap<RelPath, u64>,
    next: u64,
}

#[async_trait]
impl NFSFileSystem for NfsFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let path = match &filename[..] {
            b"." => self.0.path(dirid)?,
            b".." => self.0.path(dirid)?.parent_or_root(),
            _ => self.0.child(dirid, filename)?,
        };
        self.go(move |wire| Ok(wire.attr(&path)?.fileid)).await
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let path = self.0.path(id)?;
        self.go(move |wire| wire.attr(&path)).await
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let path = self.0.path(id)?;
        self.go(move |wire| {
            if let set_size3::size(size) = setattr.size {
                log::debug!("truncate path={path} size={size}");
                wire.adapter.fs().truncate(&path, size).map_err(status)?;
                wire.writer(id, &path)?;
            }
            wire.attr(&path)
        })
        .await
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let path = self.0.path(id)?;
        self.go(move |wire| {
            wire.adapter.cache().prefetch(&path).map_err(status)?;
            let fh = wire.writers.lock().unwrap().get(&id).map_or(NO_HANDLE, |(fh, _)| *fh);
            let data = wire.adapter.fs().read(fh, &path, offset, count).map_err(status)?;
            let eof = data.len() < count as usize;
            Ok((data, eof))
        })
        .await
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let path = self.0.path(id)?;
        let data = data.to_vec();
        self.go(move |wire| {
            let fh = wire.writer(id, &path)?;
            wire.adapter.fs().write(fh, &path, offset, &data).map_err(status)?;
            wire.attr(&path)
        })
        .await
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, _attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let path = self.0.child(dirid, filename)?;
        self.go(move |wire| {
            log::debug!("create path={path}");
            let attr = wire.create(&path)?;
            Ok((attr.fileid, attr))
        })
        .await
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let path = self.0.child(dirid, filename)?;
        self.go(move |wire| {
            if wire.adapter.fs().attr(&path).map_err(status)?.is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            Ok(wire.create(&path)?.fileid)
        })
        .await
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let path = self.0.child(dirid, dirname)?;
        self.go(move |wire| {
            log::debug!("mkdir path={path}");
            wire.adapter.fs().mkdir(&path).map_err(status)?;
            wire.touch(&path.parent_or_root());
            let attr = wire.attr(&path)?;
            Ok((attr.fileid, attr))
        })
        .await
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let path = self.0.child(dirid, filename)?;
        self.go(move |wire| {
            let is_dir = matches!(wire.attr(&path)?.ftype, ftype3::NF3DIR);
            log::debug!("rm path={path} dir={is_dir}");
            wire.close_under(&path);
            match is_dir {
                true => wire.adapter.fs().rmdir(&path),
                false => wire.adapter.fs().delete(&path, false),
            }
            .map_err(status)?;
            wire.touch(&path.parent_or_root());
            Ok(())
        })
        .await
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from = self.0.child(from_dirid, from_filename)?;
        let to = self.0.child(to_dirid, to_filename)?;
        self.go(move |wire| {
            log::debug!("mv from={from} to={to}");
            wire.close_under(&from);
            wire.close_under(&to);
            wire.adapter.fs().rename(&from, &to).map_err(status)?;
            wire.remap(&from, &to);
            wire.touch(&from.parent_or_root());
            wire.touch(&to.parent_or_root());
            Ok(())
        })
        .await
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let dir = self.0.path(dirid)?;
        self.go(move |wire| {
            let listing = wire.adapter.fs().ls(&dir).map_err(status)?;
            let mut children: Vec<RelPath> = listing.iter().map(|entry| dir.join(&entry.name)).collect();
            children.retain(|child| child.parent_or_root() == dir);
            children.sort();
            if start_after != 0 {
                let after = wire.path(start_after).map_err(|_| nfsstat3::NFS3ERR_BAD_COOKIE)?;
                children.retain(|child| child.name() > after.name());
            }
            let end = children.len() <= max_entries;
            let entries = children
                .iter()
                .take(max_entries)
                .filter_map(|child| {
                    let attr = wire.attr(child).ok()?;
                    Some(DirEntry {
                        fileid: attr.fileid,
                        name: child.name().as_bytes().into(),
                        attr,
                    })
                })
                .collect();
            Ok(ReadDirResult { entries, end })
        })
        .await
    }

    async fn symlink(&self, _: fileid3, _: &filename3, _: &nfspath3, _: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

impl NfsFs {
    pub fn new(adapter: Arc<Adapter>) -> Self {
        Self(Arc::new(Wire {
            adapter,
            ids: Mutex::new(Ids {
                paths: HashMap::from([(ROOT, RelPath::root())]),
                ids: HashMap::from([(RelPath::root(), ROOT)]),
                next: ROOT + 1,
            }),
            writers: Mutex::default(),
            changed: Mutex::default(),
        }))
    }

    pub fn watch(&self) -> fdrive_core::engine::Watch {
        let wire = self.0.clone();
        self.0.adapter.watch(move |changes| {
            let now = SystemTime::now();
            let ids = wire.ids.lock().unwrap();
            let affected = ids.ids.iter().filter(|(path, _)| changes.affects(path));
            wire.changed.lock().unwrap().extend(affected.map(|(_, id)| (*id, now)));
        })
    }

    pub async fn reap(self) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            self.0.close(|_, at| at.elapsed() >= IDLE);
        }
    }

    pub fn close_all(&self) {
        self.0.close(|_, _| true);
    }

    async fn go<R: Send + 'static>(
        &self,
        task: impl FnOnce(&Wire) -> Result<R, nfsstat3> + Send + 'static,
    ) -> Result<R, nfsstat3> {
        let wire = self.0.clone();
        tokio::task::spawn_blocking(move || task(&wire))
            .await
            .unwrap_or(Err(nfsstat3::NFS3ERR_SERVERFAULT))
    }
}

impl Wire {
    fn id(&self, path: &RelPath) -> u64 {
        let mut ids = self.ids.lock().unwrap();
        if let Some(id) = ids.ids.get(path) {
            return *id;
        }
        let id = ids.next;
        ids.next += 1;
        ids.ids.insert(path.clone(), id);
        ids.paths.insert(id, path.clone());
        id
    }

    fn path(&self, id: u64) -> Result<RelPath, nfsstat3> {
        self.ids.lock().unwrap().paths.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn child(&self, dirid: u64, name: &filename3) -> Result<RelPath, nfsstat3> {
        let dir = self.path(dirid)?;
        let name = std::str::from_utf8(name).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let path = dir.join(name);
        match path.parent_or_root() == dir && !path.is_root() {
            true => Ok(path),
            false => Err(nfsstat3::NFS3ERR_INVAL),
        }
    }

    fn attr(&self, path: &RelPath) -> Result<fattr3, nfsstat3> {
        let (is_dir, size, mtime) = self.adapter.fs().attr(path).map_err(status)?.ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let id = self.id(path);
        let mtime = match self.changed.lock().unwrap().get(&id) {
            Some(changed) if is_dir => mtime.max(*changed),
            _ => mtime,
        };
        let since = mtime.duration_since(UNIX_EPOCH).unwrap_or_default();
        let time = nfstime3 {
            seconds: since.as_secs() as u32,
            nseconds: since.subsec_nanos(),
        };
        Ok(fattr3 {
            ftype: if is_dir { ftype3::NF3DIR } else { ftype3::NF3REG },
            mode: if is_dir { 0o755 } else { 0o644 },
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: time,
            mtime: time,
            ctime: time,
        })
    }

    fn touch(&self, dir: &RelPath) {
        let id = self.id(dir);
        self.changed.lock().unwrap().insert(id, SystemTime::now());
    }

    fn create(&self, path: &RelPath) -> Result<fattr3, nfsstat3> {
        self.adapter.fs().create(path).map_err(status)?;
        self.touch(&path.parent_or_root());
        self.writer(self.id(path), path)?;
        self.attr(path)
    }

    fn writer(&self, id: u64, path: &RelPath) -> Result<u64, nfsstat3> {
        if !self.writers.lock().unwrap().contains_key(&id) {
            self.adapter.cache().hydrate(path).map_err(status)?;
        }
        let mut writers = self.writers.lock().unwrap();
        let (fh, at) = writers
            .entry(id)
            .or_insert_with(|| (self.adapter.fs().opened(path, true), Instant::now()));
        *at = Instant::now();
        Ok(*fh)
    }

    fn close(&self, done: impl Fn(u64, Instant) -> bool) {
        let mut closed = Vec::new();
        self.writers.lock().unwrap().retain(|id, (fh, at)| {
            let done = done(*id, *at);
            if done {
                closed.push(*fh);
            }
            !done
        });
        for fh in closed {
            self.adapter.fs().closed(fh);
        }
    }

    fn close_under(&self, path: &RelPath) {
        self.close(|id, _| self.path(id).is_ok_and(|p| p == *path || p.is_descendant_of(path)));
    }

    fn remap(&self, from: &RelPath, to: &RelPath) {
        let mut guard = self.ids.lock().unwrap();
        let Ids { paths, ids, .. } = &mut *guard;
        if let Some(replaced) = ids.remove(to) {
            paths.remove(&replaced);
        }
        for (id, path) in paths {
            if path == from || path.is_descendant_of(from) {
                ids.remove(path);
                *path = RelPath::new(&path.as_str().replacen(from.as_str(), to.as_str(), 1));
                ids.insert(path.clone(), *id);
            }
        }
    }
}

fn status(err: io::Error) -> nfsstat3 {
    match err.kind() {
        io::ErrorKind::NotFound => nfsstat3::NFS3ERR_NOENT,
        io::ErrorKind::PermissionDenied => nfsstat3::NFS3ERR_ACCES,
        io::ErrorKind::AlreadyExists => nfsstat3::NFS3ERR_EXIST,
        io::ErrorKind::DirectoryNotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        io::ErrorKind::NotADirectory => nfsstat3::NFS3ERR_NOTDIR,
        io::ErrorKind::IsADirectory => nfsstat3::NFS3ERR_ISDIR,
        io::ErrorKind::StorageFull => nfsstat3::NFS3ERR_NOSPC,
        io::ErrorKind::WouldBlock => nfsstat3::NFS3ERR_JUKEBOX,
        _ => {
            log::warn!("io error: {err}");
            nfsstat3::NFS3ERR_IO
        }
    }
}
