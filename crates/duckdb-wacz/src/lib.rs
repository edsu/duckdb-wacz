//! DuckDB extension for querying WACZ web archives.
//!
//! Built on DuckDB's stable C API (v1.5.6+). This crate is the thin adapter;
//! format handling lives in `wacz-core`.

mod expand;
mod fs;
mod functions;
mod scalar;
mod table;

use std::ffi::CString;
use std::ptr;

use libduckdb_sys as ffi;

use functions::{Captures, Errors, Files, Logs, Meta, Pages};
use table::{Table, register};

/// Lowest C API version we need: client context and filesystem access became
/// stable in v1.5.6.
const MIN_CAPI_VERSION: &str = "v1.5.6";

unsafe fn init(info: ffi::duckdb_extension_info, access: *const ffi::duckdb_extension_access) -> Result<bool, String> {
    unsafe {
        if !ffi::duckdb_rs_extension_api_init(info, access, MIN_CAPI_VERSION)? {
            return Ok(false);
        }
        let get_database = (*access).get_database.ok_or("get_database is null")?;
        let db = get_database(info);
        if db.is_null() {
            return Ok(false);
        }
        let mut con: ffi::duckdb_connection = ptr::null_mut();
        if ffi::duckdb_connect(*db, &mut con) != ffi::DuckDBSuccess {
            return Err("could not connect to database".into());
        }
        let result = (|| {
            register::<Meta>(con, Meta::NAME)?;
            register::<Files>(con, Files::NAME)?;
            register::<Captures>(con, Captures::NAME)?;
            register::<Captures>(con, "read_wacz")?;
            register::<Pages>(con, Pages::NAME)?;
            register::<Logs>(con, Logs::NAME)?;
            register::<Errors>(con, Errors::NAME)?;
            scalar::register(con)?;
            Ok(true)
        })();
        ffi::duckdb_disconnect(&mut con);
        result
    }
}

/// Entrypoint called by DuckDB on `LOAD wacz`.
///
/// # Safety
/// Called by DuckDB with valid extension info and access pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wacz_init_c_api(
    info: ffi::duckdb_extension_info,
    access: *const ffi::duckdb_extension_access,
) -> bool {
    let r = std::panic::catch_unwind(|| unsafe { init(info, access) })
        .unwrap_or_else(|_| Err("panic during extension load".into()));
    match r {
        Ok(v) => v,
        Err(msg) => {
            unsafe {
                if let Some(set_error) = (*access).set_error {
                    let c = CString::new(msg.replace('\0', " ")).unwrap();
                    set_error(info, c.as_ptr());
                }
            }
            false
        }
    }
}
