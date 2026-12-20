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
    /// VARCHAR aliased as DuckDB's JSON type, so `col->>'key'` works.
    Json,
}

impl ColType {
    fn duckdb_type(self) -> ffi::duckdb_type {
        match self {
            ColType::Varchar | ColType::Json => ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR,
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

/// One opened WACZ and the path or URL it came from.
pub struct Source {
    pub src: String,
    pub wacz: Wacz,
    /// The file under `wacz`, kept to close it when not in use.
    file: Arc<DuckFile>,
}

pub trait Table: 'static {
    type Row: Send + 'static;

    const NAME: &'static str;

    fn columns() -> &'static [(&'static str, ColType)];

    /// Rows from one WACZ. Multi-WACZ calls chain these lazily.
    fn rows(source: &Source) -> Result<Rows<Self::Row>, BoxError>;

    /// The value of column `col` (an index into [`Table::columns`]).
    fn value<'a>(source: &'a Source, row: &'a Self::Row, col: usize) -> Val<'a>;
}

struct BindData {
    sources: Arc<Vec<Source>>,
}

/// Rows from every source, each tagged with its index in `BindData::sources`.
type TaggedRows<R> = Box<dyn Iterator<Item = Result<(usize, R), String>> + Send>;

struct InitData<R> {
    /// Projected columns, as indices into `Table::columns()`, in output order.
    cols: Vec<usize>,
    rows: Mutex<Option<TaggedRows<R>>>,
}

fn tagged_rows<T: Table>(sources: Arc<Vec<Source>>) -> TaggedRows<T::Row> {
    Box::new((0..sources.len()).flat_map(move |i| {
        let src = &sources[i];
        let it: TaggedRows<T::Row> = match T::rows(src) {
            Ok(rows) => {
                let name = src.src.clone();
                let file = src.file.clone();
                // Close the file once its rows run out, so only the source
                // being scanned holds a handle. Rows that have already been
                // read don't need the file.
                let done = std::iter::once_with(move || {
                    file.close();
                    None
                })
                .flatten();
                Box::new(rows.map(move |r| r.map(|row| (i, row)).map_err(|e| format!("{name}: {e}"))).chain(done))
            }
            Err(e) => {
                src.file.close();
                Box::new(std::iter::once(Err(format!("{}: {e}", src.src))))
            }
        };
        it
    }))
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
pub fn guarded(f: impl FnOnce() -> Result<(), BoxError>) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(p) => Err(format!("internal error (panic): {}", panic_message(p))),
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap()
}

/// The string in `v`, or `None` if it is NULL.
///
/// Check NULL first: the value accessors throw C++ exceptions on NULL values,
/// and an exception unwinding into Rust aborts the whole process.
unsafe fn value_string(v: ffi::duckdb_value) -> Option<String> {
    unsafe {
        if ffi::duckdb_is_null_value(v) {
            return None;
        }
        let p = ffi::duckdb_get_varchar(v);
        if p.is_null() {
            return None;
        }
        let s = CStr::from_ptr(p).to_string_lossy().into_owned();
        ffi::duckdb_free(p.cast());
        Some(s)
    }
}

unsafe fn value_type_id(v: ffi::duckdb_value) -> ffi::duckdb_type {
    unsafe {
        // The value owns its type; don't destroy it.
        ffi::duckdb_get_type_id(ffi::duckdb_get_value_type(v))
    }
}

/// The `src` argument: a path or URL, or a list of them.
unsafe fn get_sources_param(info: ffi::duckdb_bind_info) -> Result<Vec<String>, BoxError> {
    unsafe {
        let mut v = ffi::duckdb_bind_get_parameter(info, 0);
        if v.is_null() {
            return Err("missing src argument".into());
        }
        if ffi::duckdb_is_null_value(v) {
            ffi::duckdb_destroy_value(&mut v);
            return Err("src is NULL".into());
        }
        let result = match value_type_id(v) {
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR => value_string(v).map(|s| vec![s]).ok_or_else(|| "src is NULL".into()),
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_LIST => {
                let n = ffi::duckdb_get_list_size(v);
                let mut out = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let mut child = ffi::duckdb_get_list_child(v, i);
                    let ok = !child.is_null() && value_type_id(child) == ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR;
                    let s = if ok { value_string(child) } else { None };
                    ffi::duckdb_destroy_value(&mut child);
                    match s {
                        Some(s) => out.push(s),
                        None => {
                            out.clear();
                            break;
                        }
                    }
                }
                if out.len() as u64 != n {
                    Err("src list must contain only non-NULL strings".into())
                } else if out.is_empty() {
                    Err("src list is empty".into())
                } else {
                    Ok(out)
                }
            }
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_SQLNULL => Err("src is NULL".into()),
            _ => Err("src must be a string or a list of strings".into()),
        };
        ffi::duckdb_destroy_value(&mut v);
        result
    }
}

unsafe extern "C" fn bind<T: Table>(info: ffi::duckdb_bind_info) {
    let r = guarded(|| unsafe {
        // Opened one after another at bind, because only bind can reach the
        // client context and its filesystem. Parallel opening is Phase 2.
        // Each file is closed once its directory and manifest are read, and
        // reopened when the scan reaches it, so a glob over many files stays
        // under the open-file limit.
        let mut sources = Vec::new();
        for src in crate::expand::expand(get_sources_param(info)?)? {
            let file = Arc::new(DuckFile::open(info, &src)?);
            let wacz = Wacz::open(file.clone()).map_err(|e| format!("{src}: {e}"))?;
            file.close();
            sources.push(Source { src, wacz, file });
        }
        for (name, ty) in T::columns() {
            let mut lt = ffi::duckdb_create_logical_type(ty.duckdb_type());
            if matches!(ty, ColType::Json) {
                ffi::duckdb_logical_type_set_alias(lt, c"JSON".as_ptr());
            }
            let cname = cstring(name);
            ffi::duckdb_bind_add_result_column(info, cname.as_ptr(), lt);
            ffi::duckdb_destroy_logical_type(&mut lt);
        }
        let data = Box::new(BindData { sources: Arc::new(sources) });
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
        let rows = tagged_rows::<T>(bind.sources.clone());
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
                            return Err(e.into());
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
            for (row_idx, (src_idx, row)) in batch.iter().enumerate() {
                let v = match ty {
                    Some(_) => T::value(&bind.sources[*src_idx], row, col),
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
            (Some(ColType::Varchar | ColType::Json), Val::Str(s)) => {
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

/// Register `T` on `con` as `name(src)`, where `src` is a string or a list of
/// strings (checked at bind).
///
/// # Safety
/// `con` must be a live connection.
pub unsafe fn register<T: Table>(con: ffi::duckdb_connection, name: &str) -> Result<(), String> {
    unsafe {
        let mut tf = ffi::duckdb_create_table_function();
        let cname = cstring(name);
        ffi::duckdb_table_function_set_name(tf, cname.as_ptr());
        let mut any = ffi::duckdb_create_logical_type(ffi::DUCKDB_TYPE_DUCKDB_TYPE_ANY);
        ffi::duckdb_table_function_add_parameter(tf, any);
        ffi::duckdb_destroy_logical_type(&mut any);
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
