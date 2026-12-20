//! Scalar functions that read WARC records: `wacz_warc_headers`,
//! `wacz_http_headers`, `wacz_body`, plus `wacz_header` for picking a value
//! out of a header list.
//!
//! The record functions take the `wacz`, `warc_file`, `offset` and `length`
//! columns of `wacz_captures`, so they run only on the rows a query keeps.
//! Each thread keeps a few opened WACZs (their central directories) for the
//! length of the query, with a file handle open only for the one in use.

use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::{Arc, Mutex};

use libduckdb_sys as ffi;
use wacz_core::Wacz;
use wacz_core::warc::{Headers, Options, Record};

use crate::fs::{DuckFile, FileSystem};
use crate::table::{BoxError, guarded};

/// Setting that caps `wacz_body`.
pub const MAX_BODY_SETTING: &str = "wacz_max_body_bytes";
const DEFAULT_MAX_BODY: i64 = 16 << 20;

/// Opened WACZs kept per thread.
const CACHE: usize = 8;

struct Opened {
    wacz: Wacz,
    /// The file under `wacz`, closed when another WACZ is used.
    file: Arc<DuckFile>,
}

struct State {
    fs: Arc<FileSystem>,
    max_body: u64,
    /// Most recently used last.
    cache: Vec<(String, Arc<Opened>)>,
}

impl State {
    fn open(&mut self, src: &str) -> Result<Arc<Opened>, String> {
        // One handle per thread: a query over many WACZs stays under the
        // open-file limit. Closed files reopen on their next read.
        if let Some((last, o)) = self.cache.last()
            && last != src
        {
            o.file.close();
        }
        if let Some(i) = self.cache.iter().position(|(s, _)| s == src) {
            let e = self.cache.remove(i);
            let o = e.1.clone();
            self.cache.push(e);
            return Ok(o);
        }
        let path = crate::expand::expand_home(src);
        let file = Arc::new(DuckFile::open_in(self.fs.clone(), &path).map_err(|e| format!("{src}: {e}"))?);
        let wacz = Wacz::open(file.clone()).map_err(|e| format!("{src}: {e}"))?;
        let o = Arc::new(Opened { wacz, file });
        if self.cache.len() == CACHE {
            self.cache.remove(0);
        }
        self.cache.push((src.to_string(), o.clone()));
        Ok(o)
    }
}

unsafe extern "C" fn drop_box<T>(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p.cast::<T>()) });
    }
}

/// Read the setting, as a positive byte count.
unsafe fn max_body(ctx: ffi::duckdb_client_context) -> Result<u64, BoxError> {
    unsafe {
        let name = CString::new(MAX_BODY_SETTING).unwrap();
        let mut scope = ffi::duckdb_config_option_scope_DUCKDB_CONFIG_OPTION_SCOPE_INVALID;
        let mut v = ffi::duckdb_client_context_get_config_option(ctx, name.as_ptr(), &mut scope);
        if v.is_null() {
            return Ok(DEFAULT_MAX_BODY as u64);
        }
        let n = if ffi::duckdb_is_null_value(v) { None } else { Some(ffi::duckdb_get_int64(v)) };
        ffi::duckdb_destroy_value(&mut v);
        match n {
            None => Ok(DEFAULT_MAX_BODY as u64),
            Some(n) if n > 0 => Ok(n as u64),
            Some(n) => Err(format!("{MAX_BODY_SETTING} must be positive, not {n}").into()),
        }
    }
}

unsafe extern "C" fn init(info: ffi::duckdb_init_info) {
    let r = guarded(|| unsafe {
        let mut ctx: ffi::duckdb_client_context = ptr::null_mut();
        ffi::duckdb_scalar_function_init_get_client_context(info, &mut ctx);
        let result = (|| {
            let fs = FileSystem::from_context(ctx)?;
            let max_body = max_body(ctx)?;
            Ok::<_, BoxError>(State { fs, max_body, cache: Vec::new() })
        })();
        if !ctx.is_null() {
            ffi::duckdb_destroy_client_context(&mut ctx);
        }
        let state = Box::new(Mutex::new(result?));
        ffi::duckdb_scalar_function_init_set_state(info, Box::into_raw(state).cast(), Some(drop_box::<Mutex<State>>));
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_scalar_function_init_set_error(info, c.as_ptr()) };
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap()
}

/// A flat input vector. Scalar inputs arrive flattened.
struct Input {
    data: *mut c_void,
    validity: *mut u64,
}

impl Input {
    unsafe fn new(chunk: ffi::duckdb_data_chunk, col: u64) -> Self {
        unsafe { Self::of(ffi::duckdb_data_chunk_get_vector(chunk, col)) }
    }

    unsafe fn of(v: ffi::duckdb_vector) -> Self {
        unsafe { Input { data: ffi::duckdb_vector_get_data(v), validity: ffi::duckdb_vector_get_validity(v) } }
    }

    unsafe fn valid(&self, row: usize) -> bool {
        self.validity.is_null() || unsafe { ffi::duckdb_validity_row_is_valid(self.validity, row as u64) }
    }

    unsafe fn str(&self, row: usize) -> Option<String> {
        unsafe {
            if !self.valid(row) {
                return None;
            }
            Some(read_string(self.data.cast::<ffi::duckdb_string_t>().add(row)))
        }
    }

    unsafe fn i64(&self, row: usize) -> Option<i64> {
        unsafe { self.valid(row).then(|| *self.data.cast::<i64>().add(row)) }
    }

    unsafe fn bool(&self, row: usize) -> Option<bool> {
        unsafe { self.valid(row).then(|| *self.data.cast::<bool>().add(row)) }
    }
}

unsafe fn read_string(s: *mut ffi::duckdb_string_t) -> String {
    unsafe {
        let len = ffi::duckdb_string_t_length(*s) as usize;
        let p = ffi::duckdb_string_t_data(s);
        if p.is_null() || len == 0 {
            return String::new();
        }
        String::from_utf8_lossy(std::slice::from_raw_parts(p.cast::<u8>(), len)).into_owned()
    }
}

unsafe fn set_null(vec: ffi::duckdb_vector, row: usize) {
    unsafe {
        ffi::duckdb_vector_ensure_validity_writable(vec);
        let validity = ffi::duckdb_vector_get_validity(vec);
        ffi::duckdb_validity_set_row_invalid(validity, row as u64);
    }
}

#[derive(Clone, Copy)]
enum Part {
    WarcHeaders,
    HttpHeaders,
    Body,
}

/// Read one record per row and hand each to `emit`, as it's read, so a chunk
/// never holds more than one body at a time. NULL in, NULL out.
unsafe fn each_record(
    info: ffi::duckdb_function_info,
    chunk: ffi::duckdb_data_chunk,
    part: Part,
    mut emit: impl FnMut(usize, Option<Record>),
) -> Result<(), BoxError> {
    unsafe {
        let state = &*ffi::duckdb_scalar_function_get_state(info).cast::<Mutex<State>>();
        let mut state = state.lock().map_err(|_| "scalar state poisoned")?;
        let n = ffi::duckdb_data_chunk_get_size(chunk) as usize;
        let cols = ffi::duckdb_data_chunk_get_column_count(chunk);
        let [src, file, off, len] = [0, 1, 2, 3].map(|c| Input::new(chunk, c));
        let decode = (cols > 4).then(|| Input::new(chunk, 4));
        for row in 0..n {
            let (Some(s), Some(f), Some(o), Some(l)) = (src.str(row), file.str(row), off.i64(row), len.i64(row)) else {
                emit(row, None);
                continue;
            };
            let decode = match &decode {
                None => true,
                Some(d) => match d.bool(row) {
                    Some(d) => d,
                    None => {
                        emit(row, None);
                        continue;
                    }
                },
            };
            let (Ok(o), Ok(l)) = (u64::try_from(o), u64::try_from(l)) else {
                return Err(format!("{s}: {f}: negative offset or length ({o}, {l})").into());
            };
            let opts = Options { body: matches!(part, Part::Body), decode, max_body: state.max_body };
            let opened = state.open(&s)?;
            let rec = opened.wacz.record(&f, o, l, &opts).map_err(|e| {
                let mut m = format!("{s}: {f} at {o}: {e}");
                if m.contains("-byte limit") {
                    m.push_str(&format!(" (raise it with SET {MAX_BODY_SETTING} = ...)"));
                }
                m
            })?;
            emit(row, Some(rec));
        }
        Ok(())
    }
}

/// Appends header lists to a `LIST(STRUCT(name, value))` result, row by row.
struct HeaderWriter {
    result: ffi::duckdb_vector,
    at: u64,
}

impl HeaderWriter {
    unsafe fn write(&mut self, row: usize, h: Option<&Headers>) {
        unsafe {
            let entries = ffi::duckdb_vector_get_data(self.result).cast::<ffi::duckdb_list_entry>();
            let Some(h) = h else {
                *entries.add(row) = ffi::duckdb_list_entry { offset: self.at, length: 0 };
                set_null(self.result, row);
                return;
            };
            let end = self.at + h.len() as u64;
            // Reserving can move the child's storage, so fetch it after.
            ffi::duckdb_list_vector_reserve(self.result, end);
            let child = ffi::duckdb_list_vector_get_child(self.result);
            let names = ffi::duckdb_struct_vector_get_child(child, 0);
            let values = ffi::duckdb_struct_vector_get_child(child, 1);
            for (i, (n, v)) in h.iter().enumerate() {
                let at = self.at + i as u64;
                ffi::duckdb_vector_assign_string_element_len(names, at, n.as_ptr().cast(), n.len() as u64);
                ffi::duckdb_vector_assign_string_element_len(values, at, v.as_ptr().cast(), v.len() as u64);
            }
            *entries.add(row) = ffi::duckdb_list_entry { offset: self.at, length: h.len() as u64 };
            ffi::duckdb_list_vector_set_size(self.result, end);
            self.at = end;
        }
    }
}

unsafe extern "C" fn record_fn<const P: u8>(
    info: ffi::duckdb_function_info,
    input: ffi::duckdb_data_chunk,
    result: ffi::duckdb_vector,
) {
    let part = match P {
        0 => Part::WarcHeaders,
        1 => Part::HttpHeaders,
        _ => Part::Body,
    };
    let r = guarded(|| unsafe {
        let mut headers = HeaderWriter { result, at: 0 };
        each_record(info, input, part, |row, rec| match part {
            Part::WarcHeaders => headers.write(row, rec.as_ref().map(|r| &r.warc_headers)),
            Part::HttpHeaders => headers.write(row, rec.as_ref().and_then(|r| r.http_headers.as_ref())),
            Part::Body => match rec.as_ref().and_then(|r| r.body.as_deref()) {
                Some(b) => ffi::duckdb_vector_assign_string_element_len(result, row as u64, b.as_ptr().cast(), b.len() as u64),
                None => set_null(result, row),
            },
        })
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_scalar_function_set_error(info, c.as_ptr()) };
    }
}

/// `wacz_header(headers, name)`: the first value whose name matches,
/// ignoring ASCII case.
unsafe extern "C" fn header_fn(info: ffi::duckdb_function_info, input: ffi::duckdb_data_chunk, result: ffi::duckdb_vector) {
    let r = guarded(|| unsafe {
        let n = ffi::duckdb_data_chunk_get_size(input) as usize;
        let list = ffi::duckdb_data_chunk_get_vector(input, 0);
        let lists = Input::new(input, 0);
        let wanted = Input::new(input, 1);
        let child = ffi::duckdb_list_vector_get_child(list);
        let structs = ffi::duckdb_vector_get_validity(child);
        let field = |i| Input::of(ffi::duckdb_struct_vector_get_child(child, i));
        let (names, values) = (field(0), field(1));
        let entries = lists.data.cast::<ffi::duckdb_list_entry>();
        for row in 0..n {
            let (true, Some(want)) = (lists.valid(row), wanted.str(row)) else {
                set_null(result, row);
                continue;
            };
            let e = *entries.add(row);
            let found = (e.offset..e.offset + e.length).map(|i| i as usize).find(|&i| {
                (structs.is_null() || ffi::duckdb_validity_row_is_valid(structs, i as u64))
                    && names.str(i).is_some_and(|n| n.eq_ignore_ascii_case(&want))
            });
            match found.and_then(|i| values.str(i)) {
                Some(v) => ffi::duckdb_vector_assign_string_element_len(result, row as u64, v.as_ptr().cast(), v.len() as u64),
                None => set_null(result, row),
            }
        }
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_scalar_function_set_error(info, c.as_ptr()) };
    }
}

type ScalarFn = unsafe extern "C" fn(ffi::duckdb_function_info, ffi::duckdb_data_chunk, ffi::duckdb_vector);

unsafe fn ty(t: ffi::duckdb_type) -> ffi::duckdb_logical_type {
    unsafe { ffi::duckdb_create_logical_type(t) }
}

/// `LIST(STRUCT(name VARCHAR, value VARCHAR))`.
unsafe fn headers_type() -> ffi::duckdb_logical_type {
    unsafe {
        let mut members = [ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR), ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR)];
        let names = [c"name".as_ptr(), c"value".as_ptr()];
        let mut st = ffi::duckdb_create_struct_type(members.as_mut_ptr(), names.as_ptr().cast_mut(), 2);
        for m in &mut members {
            ffi::duckdb_destroy_logical_type(m);
        }
        let list = ffi::duckdb_create_list_type(st);
        ffi::duckdb_destroy_logical_type(&mut st);
        list
    }
}

/// One overload: parameter types, return type, function, and whether it
/// needs the per-thread state.
struct Overload {
    params: Vec<ffi::duckdb_logical_type>,
    ret: ffi::duckdb_logical_type,
    func: ScalarFn,
    stateful: bool,
}

/// Register `name` with its overloads. Takes ownership of the types.
unsafe fn register_set(con: ffi::duckdb_connection, name: &str, overloads: Vec<Overload>) -> Result<(), String> {
    unsafe {
        let cname = cstring(name);
        let mut set = ffi::duckdb_create_scalar_function_set(cname.as_ptr());
        let mut ok = true;
        for mut o in overloads {
            let mut f = ffi::duckdb_create_scalar_function();
            ffi::duckdb_scalar_function_set_name(f, cname.as_ptr());
            for p in &mut o.params {
                ffi::duckdb_scalar_function_add_parameter(f, *p);
                ffi::duckdb_destroy_logical_type(p);
            }
            ffi::duckdb_scalar_function_set_return_type(f, o.ret);
            ffi::duckdb_destroy_logical_type(&mut o.ret);
            ffi::duckdb_scalar_function_set_function(f, Some(o.func));
            if o.stateful {
                ffi::duckdb_scalar_function_set_init(f, Some(init));
            }
            ok &= ffi::duckdb_add_scalar_function_to_set(set, f) == ffi::DuckDBSuccess;
            ffi::duckdb_destroy_scalar_function(&mut f);
        }
        ok &= ffi::duckdb_register_scalar_function_set(con, set) == ffi::DuckDBSuccess;
        ffi::duckdb_destroy_scalar_function_set(&mut set);
        if ok { Ok(()) } else { Err(format!("failed to register {name}")) }
    }
}

unsafe fn record_params(decode: bool) -> Vec<ffi::duckdb_logical_type> {
    unsafe {
        let mut v = vec![
            ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
            ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
            ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT),
            ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT),
        ];
        if decode {
            v.push(ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN));
        }
        v
    }
}

unsafe fn register_setting(con: ffi::duckdb_connection) -> Result<(), String> {
    unsafe {
        let mut opt = ffi::duckdb_create_config_option();
        let name = cstring(MAX_BODY_SETTING);
        ffi::duckdb_config_option_set_name(opt, name.as_ptr());
        let mut t = ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT);
        ffi::duckdb_config_option_set_type(opt, t);
        ffi::duckdb_destroy_logical_type(&mut t);
        let mut d = ffi::duckdb_create_int64(DEFAULT_MAX_BODY);
        ffi::duckdb_config_option_set_default_value(opt, d);
        ffi::duckdb_destroy_value(&mut d);
        ffi::duckdb_config_option_set_description(
            opt,
            c"Largest body wacz_body returns, in bytes (after decoding); a larger one is an error".as_ptr(),
        );
        let rc = ffi::duckdb_register_config_option(con, opt);
        ffi::duckdb_destroy_config_option(&mut opt);
        if rc == ffi::DuckDBSuccess { Ok(()) } else { Err(format!("failed to register {MAX_BODY_SETTING}")) }
    }
}

/// Register the scalar functions and the setting on `con`.
///
/// # Safety
/// `con` must be a live connection.
pub unsafe fn register(con: ffi::duckdb_connection) -> Result<(), String> {
    unsafe {
        register_setting(con)?;
        let headers = |func: ScalarFn| Overload { params: record_params(false), ret: headers_type(), func, stateful: true };
        register_set(con, "wacz_warc_headers", vec![headers(record_fn::<0>)])?;
        register_set(con, "wacz_http_headers", vec![headers(record_fn::<1>)])?;
        let body = |decode| Overload {
            params: record_params(decode),
            ret: ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BLOB),
            func: record_fn::<2>,
            stateful: true,
        };
        register_set(con, "wacz_body", vec![body(false), body(true)])?;
        register_set(
            con,
            "wacz_header",
            vec![Overload {
                params: vec![headers_type(), ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR)],
                ret: ty(ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
                func: header_fn,
                stateful: false,
            }],
        )?;
        Ok(())
    }
}
