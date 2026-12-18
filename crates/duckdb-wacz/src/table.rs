//! A small generic layer over DuckDB's C table-function API.
//!
//! duckdb-rs's `VTab` wrapper doesn't expose the raw bind info, which we need
//! to reach the client context and its filesystem, so this talks to the C API
//! directly. Each function describes its columns, opens a row iterator, and
//! says how to read a column from a row; this module handles bind, init,
//! projection pushdown, chunk writing, and turning errors and panics into
//! query errors.

use std::ffi::{CStr, CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use libduckdb_sys as ffi;
use wacz_core::Wacz;

use crate::fs::DuckFile;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Rows<R> = Box<dyn Iterator<Item = wacz_core::Result<R>> + Send>;

#[derive(Clone, Copy, Debug)]
pub enum ColType {
    Varchar,
    BigInt,
    Integer,
    Timestamp,
    Boolean,
}

impl ColType {
    fn duckdb_type(self) -> ffi::duckdb_type {
        match self {
            ColType::Varchar => ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR,
            ColType::BigInt => ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT,
            ColType::Integer => ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTEGER,
            ColType::Timestamp => ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP,
            ColType::Boolean => ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN,
        }
    }
}

/// A cell value, borrowed from the row where possible.
pub enum Val<'a> {
    Null,
    Str(&'a str),
    I64(i64),
    I32(i32),
    /// Microseconds since the epoch.
    Ts(i64),
    Bool(bool),
}

impl<'a> From<Option<&'a str>> for Val<'a> {
    fn from(v: Option<&'a str>) -> Self {
        v.map_or(Val::Null, Val::Str)
    }
}
impl From<Option<i64>> for Val<'_> {
    fn from(v: Option<i64>) -> Self {
        v.map_or(Val::Null, Val::I64)
    }
}
impl From<Option<i32>> for Val<'_> {
    fn from(v: Option<i32>) -> Self {
        v.map_or(Val::Null, Val::I32)
    }
}
impl From<Option<bool>> for Val<'_> {
    fn from(v: Option<bool>) -> Self {
        v.map_or(Val::Null, Val::Bool)
    }
}

/// What a bound function call knows: the source string and the opened WACZ.
pub struct Source {
    pub src: String,
    pub wacz: Wacz,
}

pub trait Table: 'static {
    type Row: Send + 'static;

    const NAME: &'static str;

    fn columns() -> &'static [(&'static str, ColType)];

    fn rows(source: &Source) -> Result<Rows<Self::Row>, BoxError>;

    /// The value of column `col` (an index into [`Table::columns`]).
    fn value<'a>(source: &'a Source, row: &'a Self::Row, col: usize) -> Val<'a>;
}

struct BindData {
    source: Arc<Source>,
}

struct InitData<R> {
    /// Projected columns, as indices into `Table::columns()`, in output order.
    cols: Vec<usize>,
    rows: Mutex<Option<Rows<R>>>,
}

unsafe extern "C" fn drop_box<T>(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p.cast::<T>()) });
    }
}

fn panic_message(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

/// Run `f`, converting errors and panics into a message for DuckDB.
fn guarded(f: impl FnOnce() -> Result<(), BoxError>) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(p) => Err(format!("internal error (panic): {}", panic_message(p))),
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap()
}

unsafe fn get_string_param(info: ffi::duckdb_bind_info, idx: u64) -> Result<String, BoxError> {
    unsafe {
        let mut v = ffi::duckdb_bind_get_parameter(info, idx);
        if v.is_null() {
            return Err("missing parameter".into());
        }
        let p = ffi::duckdb_get_varchar(v);
        ffi::duckdb_destroy_value(&mut v);
        if p.is_null() {
            return Err("parameter must be a string".into());
        }
        let s = CStr::from_ptr(p).to_string_lossy().into_owned();
        ffi::duckdb_free(p.cast());
        Ok(s)
    }
}

unsafe extern "C" fn bind<T: Table>(info: ffi::duckdb_bind_info) {
    let r = guarded(|| unsafe {
        let src = get_string_param(info, 0)?;
        let file = DuckFile::open(info, &src)?;
        let wacz = Wacz::open(Arc::new(file)).map_err(|e| format!("{src}: {e}"))?;
        for (name, ty) in T::columns() {
            let mut lt = ffi::duckdb_create_logical_type(ty.duckdb_type());
            let cname = cstring(name);
            ffi::duckdb_bind_add_result_column(info, cname.as_ptr(), lt);
            ffi::duckdb_destroy_logical_type(&mut lt);
        }
        let data = Box::new(BindData { source: Arc::new(Source { src, wacz }) });
        ffi::duckdb_bind_set_bind_data(info, Box::into_raw(data).cast(), Some(drop_box::<BindData>));
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_bind_set_error(info, c.as_ptr()) };
    }
}

unsafe extern "C" fn init<T: Table>(info: ffi::duckdb_init_info) {
    let r = guarded(|| unsafe {
        let bind = &*ffi::duckdb_init_get_bind_data(info).cast::<BindData>();
        let n = ffi::duckdb_init_get_column_count(info);
        let cols = (0..n).map(|i| ffi::duckdb_init_get_column_index(info, i) as usize).collect();
        let rows = T::rows(&bind.source)?;
        let data = Box::new(InitData::<T::Row> { cols, rows: Mutex::new(Some(rows)) });
        ffi::duckdb_init_set_init_data(info, Box::into_raw(data).cast(), Some(drop_box::<InitData<T::Row>>));
        ffi::duckdb_init_set_max_threads(info, 1);
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_init_set_error(info, c.as_ptr()) };
    }
}

unsafe extern "C" fn func<T: Table>(info: ffi::duckdb_function_info, output: ffi::duckdb_data_chunk) {
    let r = guarded(|| unsafe {
        let bind = &*ffi::duckdb_function_get_bind_data(info).cast::<BindData>();
        let init = &*ffi::duckdb_function_get_init_data(info).cast::<InitData<T::Row>>();
        let cap = ffi::duckdb_vector_size() as usize;

        let mut batch = Vec::with_capacity(cap);
        {
            let mut guard = init.rows.lock().map_err(|_| "scan state poisoned")?;
            if let Some(rows) = guard.as_mut() {
                while batch.len() < cap {
                    match rows.next() {
                        Some(Ok(r)) => batch.push(r),
                        Some(Err(e)) => {
                            *guard = None;
                            return Err(format!("{}: {e}", bind.source.src).into());
                        }
                        None => {
                            *guard = None;
                            break;
                        }
                    }
                }
            }
        }

        let columns = T::columns();
        for (out_idx, &col) in init.cols.iter().enumerate() {
            let vec = ffi::duckdb_data_chunk_get_vector(output, out_idx as u64);
            // Projection can ask for virtual columns (e.g. rowid); emit NULLs.
            let ty = columns.get(col).map(|c| c.1);
            for (row_idx, row) in batch.iter().enumerate() {
                let v = match ty {
                    Some(_) => T::value(&bind.source, row, col),
                    None => Val::Null,
                };
                write(vec, row_idx, ty, v);
            }
        }
        ffi::duckdb_data_chunk_set_size(output, batch.len() as u64);
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_function_set_error(info, c.as_ptr()) };
    }
}

unsafe fn set_null(vec: ffi::duckdb_vector, row: usize) {
    unsafe {
        ffi::duckdb_vector_ensure_validity_writable(vec);
        let validity = ffi::duckdb_vector_get_validity(vec);
        ffi::duckdb_validity_set_row_invalid(validity, row as u64);
    }
}

unsafe fn write(vec: ffi::duckdb_vector, row: usize, ty: Option<ColType>, v: Val<'_>) {
    unsafe {
        let data = ffi::duckdb_vector_get_data(vec);
        match (ty, v) {
            (Some(ColType::Varchar), Val::Str(s)) => {
                ffi::duckdb_vector_assign_string_element_len(vec, row as u64, s.as_ptr().cast(), s.len() as u64)
            }
            (Some(ColType::BigInt), Val::I64(x)) | (Some(ColType::Timestamp), Val::Ts(x)) => {
                *data.cast::<i64>().add(row) = x
            }
            (Some(ColType::Integer), Val::I32(x)) => *data.cast::<i32>().add(row) = x,
            (Some(ColType::Boolean), Val::Bool(x)) => *data.cast::<bool>().add(row) = x,
            (_, Val::Null) | (None, _) => set_null(vec, row),
            (Some(t), _) => panic!("value does not match column type {t:?}"),
        }
    }
}

/// Register `T` on `con` as `name(src VARCHAR)`.
///
/// # Safety
/// `con` must be a live connection.
pub unsafe fn register<T: Table>(con: ffi::duckdb_connection, name: &str) -> Result<(), String> {
    unsafe {
        let mut tf = ffi::duckdb_create_table_function();
        let cname = cstring(name);
        ffi::duckdb_table_function_set_name(tf, cname.as_ptr());
        let mut varchar = ffi::duckdb_create_logical_type(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR);
        ffi::duckdb_table_function_add_parameter(tf, varchar);
        ffi::duckdb_destroy_logical_type(&mut varchar);
        ffi::duckdb_table_function_set_bind(tf, Some(bind::<T>));
        ffi::duckdb_table_function_set_init(tf, Some(init::<T>));
        ffi::duckdb_table_function_set_function(tf, Some(func::<T>));
        ffi::duckdb_table_function_supports_projection_pushdown(tf, true);
        let rc = ffi::duckdb_register_table_function(con, tf);
        ffi::duckdb_destroy_table_function(&mut tf);
        if rc != ffi::DuckDBSuccess {
            return Err(format!("failed to register {name}"));
        }
        Ok(())
    }
}
