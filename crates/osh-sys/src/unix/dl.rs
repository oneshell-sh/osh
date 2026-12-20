//! Dynamic loadable builtin support (`dlopen`/`dlsym`/`dlclose`) and Bash `strmatch` ABI.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

/// Callback type for Bash's `int strmatch(char *pattern, char *string, int flags)` symbol.
pub type BashStrmatchFn = fn(pattern: &[u8], string: &[u8], flags: i32) -> i32;

static STRMATCH_CB: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());
static LOADED_COUNT: AtomicUsize = AtomicUsize::new(0);
static LOADED_BUILTINS: OnceLock<Mutex<BTreeMap<Vec<u8>, LoadedEntry>>> = OnceLock::new();

type BuiltinCFn = unsafe extern "C" fn(*mut WordList) -> libc::c_int;
type LoadCFn = unsafe extern "C" fn(*const libc::c_char) -> libc::c_int;
type UnloadCFn = unsafe extern "C" fn(*const libc::c_char);

#[derive(Copy, Clone, Debug)]
struct LoadedEntry {
    handle: usize,
    func: usize,
    unload_fn: Option<usize>,
}

#[repr(C)]
struct WordDesc {
    word: *mut libc::c_char,
    flags: libc::c_int,
}

#[repr(C)]
struct WordList {
    next: *mut WordList,
    word: *mut WordDesc,
}

#[repr(C)]
struct BashBuiltin {
    name: *const libc::c_char,
    function: Option<BuiltinCFn>,
    flags: libc::c_int,
    long_doc: *const *const libc::c_char,
    short_doc: *const libc::c_char,
    handle: *mut libc::c_char,
}

fn loaded_map() -> &'static Mutex<BTreeMap<Vec<u8>, LoadedEntry>> {
    LOADED_BUILTINS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

#[used]
static KEEP_STRMATCH: unsafe extern "C" fn(
    *const libc::c_char,
    *const libc::c_char,
    libc::c_int,
) -> libc::c_int = strmatch;

/// Registers the shell's `osh-pattern` matcher for Bash loadable builtins calling `strmatch`.
pub fn register_bash_strmatch(cb: BashStrmatchFn) {
    let _ = std::hint::black_box(KEEP_STRMATCH as usize);
    STRMATCH_CB.store(cb as *mut (), Ordering::Release);
}

/// C ABI `strmatch(pattern, string, flags)` exported by the `osh` binary for Bash loadables.
///
/// # Safety
///
/// `pattern` and `string` must be either null or valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strmatch(
    pattern: *const libc::c_char,
    string: *const libc::c_char,
    flags: libc::c_int,
) -> libc::c_int {
    if pattern.is_null() || string.is_null() {
        return 1;
    }
    let raw_cb = STRMATCH_CB.load(Ordering::Acquire);
    if raw_cb.is_null() {
        return 1;
    }
    // SAFETY: `STRMATCH_CB` only stores function pointers produced by `register_bash_strmatch`.
    let cb: BashStrmatchFn = unsafe { std::mem::transmute(raw_cb) };
    // SAFETY: Caller passes valid NUL-terminated C strings per Bash's `strmatch` ABI.
    let (pat_bytes, str_bytes) = unsafe {
        (
            CStr::from_ptr(pattern).to_bytes(),
            CStr::from_ptr(string).to_bytes(),
        )
    };
    cb(pat_bytes, str_bytes, flags)
}

fn last_dlerror() -> String {
    // SAFETY: `dlerror` returns either NULL or a thread-local NUL-terminated diagnostic string.
    let ptr = unsafe { libc::dlerror() };
    if ptr.is_null() {
        "unknown dynamic linker error".to_owned()
    } else {
        // SAFETY: Non-null `dlerror` pointer is valid and NUL-terminated until the next dl call.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Dynamically loads builtin `name` from shared object `path` via `dlopen`/`dlsym`.
///
/// # Errors
///
/// Returns a human-readable diagnostic if loading or symbol resolution fails.
pub fn load_dynamic_builtin(path: &[u8], name: &[u8]) -> Result<(), String> {
    let c_path = CString::new(path).map_err(|_| "invalid shared object path".to_owned())?;
    let c_name = CString::new(name).map_err(|_| "invalid builtin name".to_owned())?;
    let mut struct_sym = Vec::with_capacity(name.len() + 8);
    struct_sym.extend_from_slice(name);
    struct_sym.extend_from_slice(b"_struct");
    let c_struct_sym = CString::new(struct_sym).map_err(|_| "invalid builtin name".to_owned())?;

    // SAFETY: `c_path` is NUL-terminated; `RTLD_NOW | RTLD_LOCAL` avoids polluting global symbols.
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!(
            "cannot open shared object {}: {}",
            String::from_utf8_lossy(path),
            last_dlerror()
        ));
    }

    // SAFETY: `handle` is an open `dlopen` handle and `c_struct_sym` is NUL-terminated.
    let sym = unsafe { libc::dlsym(handle, c_struct_sym.as_ptr()) };
    if sym.is_null() {
        let err = last_dlerror();
        // SAFETY: `handle` was opened above and is not stored anywhere yet.
        unsafe {
            libc::dlclose(handle);
        }
        return Err(format!(
            "cannot find {} in {}: {err}",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(path)
        ));
    }

    // SAFETY: Bash loadables export `<name>_struct` with `struct builtin` C layout.
    let builtin_ref = unsafe { &*sym.cast::<BashBuiltin>() };
    let Some(func_ptr) = builtin_ref.function else {
        // SAFETY: `handle` was opened above and failed validation.
        unsafe {
            libc::dlclose(handle);
        }
        return Err(format!(
            "{}: missing builtin function",
            String::from_utf8_lossy(name)
        ));
    };

    let mut load_sym = Vec::with_capacity(name.len() + 14);
    load_sym.extend_from_slice(name);
    load_sym.extend_from_slice(b"_builtin_load");
    if let Ok(c_load) = CString::new(load_sym) {
        // SAFETY: `handle` is valid and `c_load` is NUL-terminated.
        let load_ptr = unsafe { libc::dlsym(handle, c_load.as_ptr()) };
        if !load_ptr.is_null() {
            // SAFETY: Optional Bash load hook has signature `int (*)(char *)`.
            let load_fn: LoadCFn = unsafe { std::mem::transmute(load_ptr) };
            // SAFETY: `c_name` is a valid NUL-terminated builtin name string.
            let ok = unsafe { load_fn(c_name.as_ptr()) };
            if ok == 0 {
                // SAFETY: `handle` failed its load hook and is not retained.
                unsafe {
                    libc::dlclose(handle);
                }
                return Err(format!("{}: load failed", String::from_utf8_lossy(name)));
            }
        }
    }

    let mut unload_sym = Vec::with_capacity(name.len() + 16);
    unload_sym.extend_from_slice(name);
    unload_sym.extend_from_slice(b"_builtin_unload");
    let unload_fn = CString::new(unload_sym).ok().and_then(|c_unload| {
        // SAFETY: `handle` is valid and `c_unload` is NUL-terminated.
        let p = unsafe { libc::dlsym(handle, c_unload.as_ptr()) };
        (!p.is_null()).then_some(p as usize)
    });

    let entry = LoadedEntry {
        handle: handle as usize,
        func: func_ptr as usize,
        unload_fn,
    };

    let prev = {
        let mut map = loaded_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = map.insert(name.to_vec(), entry);
        LOADED_COUNT.store(map.len(), Ordering::Release);
        prev
    };
    if let Some(old) = prev {
        close_if_unused(name, old);
    }
    Ok(())
}

/// Unloads a dynamically loaded builtin by `name`, returning `false` if not dynamically loaded.
pub fn unload_dynamic_builtin(name: &[u8]) -> bool {
    if LOADED_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let removed = {
        let mut map = loaded_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = map.remove(name);
        LOADED_COUNT.store(map.len(), Ordering::Release);
        removed
    };
    let Some(entry) = removed else {
        return false;
    };
    close_if_unused(name, entry);
    true
}

fn close_if_unused(name: &[u8], entry: LoadedEntry) {
    if let Some(unload_addr) = entry.unload_fn
        && let Ok(c_name) = CString::new(name)
    {
        // SAFETY: `unload_addr` came from `dlsym` on the still-open `entry.handle`.
        let unload_fn: UnloadCFn = unsafe { std::mem::transmute(unload_addr) };
        // SAFETY: `c_name` is a valid NUL-terminated C string.
        unsafe { unload_fn(c_name.as_ptr()) };
    }
    let still_in_use = loaded_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .any(|e| e.handle == entry.handle);
    if !still_in_use && entry.handle != 0 {
        // SAFETY: `entry.handle` is an open `dlopen` handle with no remaining loaded entries.
        unsafe {
            libc::dlclose(entry.handle as *mut libc::c_void);
        }
    }
}

/// Returns `true` if `name` is currently loaded as a dynamic Bash builtin.
#[inline]
#[must_use]
pub fn has_loaded_builtin(name: &[u8]) -> bool {
    if LOADED_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    loaded_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(name)
}

/// Returns sorted names of all currently loaded dynamic builtins.
#[must_use]
pub fn loaded_builtin_names() -> Vec<Vec<u8>> {
    if LOADED_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    loaded_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .cloned()
        .collect()
}

/// Invokes a previously loaded dynamic builtin with `args` (excluding `argv[0]`).
///
/// # Errors
///
/// Returns an error string if the builtin is no longer loaded.
pub fn call_loaded_builtin(name: &[u8], args: &[&[u8]]) -> Result<i32, String> {
    let func_addr = {
        let map = loaded_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(name)
            .map(|e| e.func)
            .ok_or_else(|| format!("{}: not loaded", String::from_utf8_lossy(name)))?
    };

    let mut c_strings: Vec<CString> = Vec::with_capacity(args.len());
    for &arg in args {
        let end = arg.iter().position(|&b| b == 0).unwrap_or(arg.len());
        let cstr = CString::new(&arg[..end]).unwrap_or_default();
        c_strings.push(cstr);
    }

    let mut descs: Vec<WordDesc> = c_strings
        .iter()
        .map(|s| WordDesc {
            word: s.as_ptr().cast_mut(),
            flags: 0,
        })
        .collect();
    let mut nodes: Vec<WordList> = descs
        .iter_mut()
        .map(|d| WordList {
            next: ptr::null_mut(),
            word: ptr::from_mut(d),
        })
        .collect();
    for i in 0..nodes.len().saturating_sub(1) {
        let next_ptr = ptr::from_mut(&mut nodes[i + 1]);
        nodes[i].next = next_ptr;
    }
    let head = nodes.first_mut().map_or(ptr::null_mut(), ptr::from_mut);

    // SAFETY: `func_addr` is a non-null `int (*)(WORD_LIST *)` resolved from `<name>_struct`.
    let func: BuiltinCFn = unsafe { std::mem::transmute(func_addr) };
    // SAFETY: `head` is NULL or a valid singly-linked `WORD_LIST` whose `WordDesc` and
    // `CString` storage outlives this call.
    let rc = unsafe { func(head) };
    Ok(rc as i32)
}
