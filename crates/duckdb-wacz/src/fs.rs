//! [`RangeReader`] over DuckDB's virtual filesystem, so local files, httpfs,
//! S3 (with secrets), and caching layers all work without reimplementation.
//!
//! Uses only the stable C API: seek + read under a mutex. The v2 API's
//! positional `read_at` would remove the lock; see the plan, Phase 3.

use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::Mutex;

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

struct Handle(ffi::duckdb_file_handle);

/// An open file in DuckDB's filesystem.
pub struct DuckFile {
    fs: ffi::duckdb_file_system,
    handle: Mutex<Handle>,
    size: u64,
}

// SAFETY: the file handle is only touched while holding the mutex, and the
// filesystem wrapper is an immutable reference to the connection's
// filesystem, which outlives any query that uses it.
unsafe impl Send for DuckFile {}
unsafe impl Sync for DuckFile {}

impl DuckFile {
    /// Open `path` for reading through the filesystem of the connection that
    /// is binding the table function.
    ///
    /// # Safety
    /// `info` must be a live bind info.
    pub unsafe fn open(info: ffi::duckdb_bind_info, path: &str) -> Result<Self> {
        unsafe {
            let cpath = CString::new(path).map_err(|_| Error::Io("path contains NUL".into()))?;
            let mut ctx: ffi::duckdb_client_context = ptr::null_mut();
            ffi::duckdb_table_function_get_client_context(info, &mut ctx);
            if ctx.is_null() {
                return Err(Error::Io("no client context".into()));
            }
            let mut fs = ffi::duckdb_client_context_get_file_system(ctx);
            ffi::duckdb_destroy_client_context(&mut ctx);
            if fs.is_null() {
                return Err(Error::Io("no filesystem".into()));
            }

            let mut opts = ffi::duckdb_create_file_open_options();
            ffi::duckdb_file_open_options_set_flag(opts, ffi::duckdb_file_flag_DUCKDB_FILE_FLAG_READ, true);
            let mut h: ffi::duckdb_file_handle = ptr::null_mut();
            let rc = ffi::duckdb_file_system_open(fs, cpath.as_ptr(), opts, &mut h);
            ffi::duckdb_destroy_file_open_options(&mut opts);
            if rc != ffi::DuckDBSuccess || h.is_null() {
                let msg = take_error(ffi::duckdb_file_system_error_data(fs), "could not open file");
                ffi::duckdb_destroy_file_system(&mut fs);
                return Err(Error::Io(format!("{path}: {msg}")));
            }
            let size = ffi::duckdb_file_handle_size(h);
            if size < 0 {
                let msg = take_error(ffi::duckdb_file_handle_error_data(h), "could not get file size");
                ffi::duckdb_file_handle_close(h);
                ffi::duckdb_destroy_file_handle(&mut h);
                ffi::duckdb_destroy_file_system(&mut fs);
                return Err(Error::Io(format!("{path}: {msg}")));
            }
            Ok(DuckFile { fs, handle: Mutex::new(Handle(h)), size: size as u64 })
        }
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
        let h = self.handle.lock().map_err(|_| Error::Io("file lock poisoned".into()))?;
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
        unsafe {
            // Close even if a panic poisoned the lock; the handle is still ours.
            let h = self.handle.get_mut().unwrap_or_else(|p| p.into_inner());
            if !h.0.is_null() {
                ffi::duckdb_file_handle_close(h.0);
                ffi::duckdb_destroy_file_handle(&mut h.0);
            }
            ffi::duckdb_destroy_file_system(&mut self.fs);
        }
    }
}
