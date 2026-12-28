use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use super::Adapter;

#[derive(Clone, Copy)]
pub struct System<'a>(pub(super) &'a Adapter);

impl System<'_> {
    pub async fn flush(self, timeout: Duration) {
        if let Err(err) = self.0.deletes.lock().await.flush(&self.0.engine).await {
            log::error!("flush directory deletes: {err}");
        }
        self.0.engine.system().flush(timeout).await;
    }

    /// Capacity of the disk holding the local cache. Every write is staged there before
    /// upload, so it bounds what can be copied into the mount; reporting it (instead of
    /// the all-zero default) keeps file managers from refusing copies for lack of space.
    pub fn statvfs(self) -> io::Result<libc::statvfs> {
        let path = CString::new(self.0.engine.local().cache_dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut st = MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::statvfs(path.as_ptr(), st.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { st.assume_init() })
    }

    pub fn vacuum(self) -> io::Result<()> {
        self.0.engine.system().reset();
        self.0.engine.local().meta.lock().unwrap().clear();
        self.0.prune()?;
        for name in ["xattr.json", "rmdir.json"] {
            match std::fs::remove_file(self.0.engine.local().ledger.with_file_name(name)) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
        }
        Ok(())
    }

    pub async fn logout(self) {
        let _ = self.0.engine.system().logout().await;
    }
}
