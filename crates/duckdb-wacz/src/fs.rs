//! [`RangeReader`] over DuckDB's virtual filesystem, so local files, httpfs,
//! S3 (with secrets), and caching layers all work without reimplementation.
//!
//! Uses only the stable C API: seek + read under a mutex. The v2 API's
//! positional `read_at` would remove the lock; see the plan, Phase 3.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{Arc, Mutex};

use libduckdb_sys as ffi;
use wacz_core::{Error, RangeReader, Result};

/// Take the message out of a `duckdb_error_data` and free it.
unsafe fn take_error(mut e: ffi::duckdb_error_data, fallback: &str) -> String {
    unsafe {
        if e.is_null() {
            return fallback.to_string();
        }
        let msg = ffi::duckdb_error_data_message(e);
        let s = if msg.is_null() {
            fallback.to_string()
        } else {
            CStr::from_ptr(msg).to_string_lossy().into_owned()
        };
        ffi::duckdb_destroy_error_data(&mut e);
        if s.is_empty() { fallback.to_string() } else { s }
    }
}

/// An open DuckDB file handle, closed on drop.
struct Handle(ffi::duckdb_file_handle);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            ffi::duckdb_file_handle_close(self.0);
            ffi::duckdb_destroy_file_handle(&mut self.0);
        }
    }
}

/// A connection's filesystem, destroyed on drop. It refers to the
/// connection's filesystem, which outlives any query that uses it.
pub struct FileSystem(ffi::duckdb_file_system);

// SAFETY: DuckDB's filesystem is safe to use from several threads; the
// wrapper itself is never mutated after creation.
unsafe impl Send for FileSystem {}
unsafe impl Sync for FileSystem {}

impl FileSystem {
    /// The filesystem of `ctx`. The context can be destroyed afterwards.
    ///
    /// # Safety
    /// `ctx` must be a live client context.
    pub unsafe fn from_context(ctx: ffi::duckdb_client_context) -> Result<Arc<Self>> {
        if ctx.is_null() {
            return Err(Error::Io("no client context".into()));
        }
        let fs = unsafe { ffi::duckdb_client_context_get_file_system(ctx) };
        if fs.is_null() {
            return Err(Error::Io("no filesystem".into()));
        }
        Ok(Arc::new(FileSystem(fs)))
    }
}

impl Drop for FileSystem {
    fn drop(&mut self) {
        unsafe { ffi::duckdb_destroy_file_system(&mut self.0) };
    }
}

/// A file in DuckDB's filesystem.
///
/// The handle is opened lazily and can be closed with [`DuckFile::close`]
/// while the file stays usable: the next read reopens it. A query over many
/// WACZs keeps only the one being scanned open. The filesystem is kept, so
/// reopening doesn't need the bind info.
pub struct DuckFile {
    fs: Arc<FileSystem>,
    path: String,
    cpath: CString,
    handle: Mutex<Option<Handle>>,
    size: u64,
}

// SAFETY: the file handle is only touched while holding the mutex.
unsafe impl Send for DuckFile {}
unsafe impl Sync for DuckFile {}

impl DuckFile {
    /// Open `path` for reading through the filesystem of the connection that
    /// is binding the table function.
    ///
    /// # Safety
    /// `info` must be a live table-function bind info.
    pub unsafe fn open(info: ffi::duckdb_bind_info, path: &str) -> Result<Self> {
        unsafe {
            let mut ctx: ffi::duckdb_client_context = ptr::null_mut();
            ffi::duckdb_table_function_get_client_context(info, &mut ctx);
            let fs = FileSystem::from_context(ctx);
            if !ctx.is_null() {
                ffi::duckdb_destroy_client_context(&mut ctx);
            }
            Self::open_in(fs?, path)
        }
    }

    /// Open `path` for reading through `fs`.
    pub fn open_in(fs: Arc<FileSystem>, path: &str) -> Result<Self> {
        let cpath = CString::new(path).map_err(|_| Error::Io("path contains NUL".into()))?;
        let mut file = DuckFile { fs, path: path.to_string(), cpath, handle: Mutex::new(None), size: 0 };
        let h = file.open_handle()?;
        let size = unsafe { ffi::duckdb_file_handle_size(h.0) };
        if size < 0 {
            let msg = unsafe { take_error(ffi::duckdb_file_handle_error_data(h.0), "could not get file size") };
            return Err(Error::Io(format!("{path}: {msg}")));
        }
        file.size = size as u64;
        *file.handle.get_mut().unwrap_or_else(|p| p.into_inner()) = Some(h);
        Ok(file)
    }

    fn open_handle(&self) -> Result<Handle> {
        unsafe {
            let mut opts = ffi::duckdb_create_file_open_options();
            ffi::duckdb_file_open_options_set_flag(opts, ffi::duckdb_file_flag_DUCKDB_FILE_FLAG_READ, true);
            let mut h: ffi::duckdb_file_handle = ptr::null_mut();
            let rc = ffi::duckdb_file_system_open(self.fs.0, self.cpath.as_ptr(), opts, &mut h);
            ffi::duckdb_destroy_file_open_options(&mut opts);
            if rc != ffi::DuckDBSuccess || h.is_null() {
                let msg = take_error(ffi::duckdb_file_system_error_data(self.fs.0), "could not open file");
                return Err(Error::Io(format!("{}: {msg}", self.path)));
            }
            Ok(Handle(h))
        }
    }

    /// Close the handle, if open. The next read reopens it.
    pub fn close(&self) {
        let mut h = self.handle.lock().unwrap_or_else(|p| p.into_inner());
        *h = None;
    }
}

impl RangeReader for DuckFile {
    fn size(&self) -> Result<u64> {
        Ok(self.size)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset.checked_add(buf.len() as u64).is_none_or(|e| e > self.size) {
            return Err(Error::Io(format!(
                "read past end of file ({offset}+{} > {})",
                buf.len(),
                self.size
            )));
        }
        let mut guard = self.handle.lock().map_err(|_| Error::Io("file lock poisoned".into()))?;
        let h = match guard.as_ref() {
            Some(h) => h,
            None => {
                let h = self.open_handle()?;
                // Offsets come from the central directory read at bind.
                let size = unsafe { ffi::duckdb_file_handle_size(h.0) };
                if size != self.size as i64 {
                    return Err(Error::Io(format!("{}: file changed during the query", self.path)));
                }
                guard.insert(h)
            }
        };
        unsafe {
            if ffi::duckdb_file_handle_seek(h.0, offset as i64) != ffi::DuckDBSuccess {
                return Err(Error::Io(take_error(ffi::duckdb_file_handle_error_data(h.0), "seek failed")));
            }
            let mut done = 0usize;
            while done < buf.len() {
                let n = ffi::duckdb_file_handle_read(
                    h.0,
                    buf[done..].as_mut_ptr().cast(),
                    (buf.len() - done) as i64,
                );
                if n < 0 {
                    return Err(Error::Io(take_error(ffi::duckdb_file_handle_error_data(h.0), "read failed")));
                }
                if n == 0 {
                    return Err(Error::Io(format!("unexpected end of file at {}", offset + done as u64)));
                }
                done += n as usize;
            }
        }
        Ok(())
    }
}

impl Drop for DuckFile {
    fn drop(&mut self) {
        // Close the handle before the filesystem it was opened from (which
        // `fs` may be the last reference to). Close even if a panic poisoned
        // the lock; the handle is still ours.
        *self.handle.get_mut().unwrap_or_else(|p| p.into_inner()) = None;
    }
}
