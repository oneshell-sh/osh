//! Dynamic loadable builtin support (`dlopen`/`dlsym`/`dlclose`) and Bash `strmatch` ABI.
//!
//! Each shell session owns its own [`LoadedBuiltins`] registry (zero global builtin map).
//! Only the `strmatch` C ABI callback remains process-wide because Bash loadable `.so`
//! plugins invoke the exported `strmatch(pattern, string, flags)` symbol directly without
//! a session pointer.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

/// Callback type for Bash's `int strmatch(char *pattern, char *string, int flags)` symbol.
pub type BashStrmatchFn = fn(pattern: &[u8], string: &[u8], flags: i32) -> i32;

// Bash loadables call the exported C symbol `strmatch()` directly with no context pointer,
// so this immutable callback slot is the sole unavoidable process-wide ABI hook in `dl.rs`.
static STRMATCH_CB: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());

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
    std::panic::catch_unwind(|| cb(pat_bytes, str_bytes, flags)).unwrap_or(1)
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

fn close_entry(name: &[u8], entry: LoadedEntry) {
    if let Some(unload_addr) = entry.unload_fn
        && let Ok(c_name) = CString::new(name)
    {
        // SAFETY: `unload_addr` came from `dlsym` on the still-open `entry.handle`.
        let unload_fn: UnloadCFn = unsafe { std::mem::transmute(unload_addr) };
        // SAFETY: `c_name` is a valid NUL-terminated C string.
        unsafe { unload_fn(c_name.as_ptr()) };
    }
    // Each `LoadedBuiltins::load` calls `dlopen` once and retains one handle per entry,
    // so every unload/overwrite/drop must call `dlclose` 1:1 to avoid leaking linker refcounts
    // when multiple builtins are loaded from the same shared object.
    if entry.handle != 0 {
        // SAFETY: `entry.handle` came from a matching `dlopen` for this `LoadedEntry`.
        unsafe {
            libc::dlclose(entry.handle as *mut libc::c_void);
        }
    }
}

/// Per-session registry of dynamically loaded Bash builtins (`enable -f` / `enable -d`).
///
/// Not `Clone` so every retained `dlopen` handle has a single unambiguous owner and is
/// released via `dlclose` exactly once.
#[derive(Debug, Default)]
pub struct LoadedBuiltins {
    entries: BTreeMap<Vec<u8>, LoadedEntry>,
}

impl Drop for LoadedBuiltins {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        for (name, entry) in entries {
            close_entry(&name, entry);
        }
    }
}

fn replace_entry(
    entries: &mut BTreeMap<Vec<u8>, LoadedEntry>,
    name: &[u8],
    entry: LoadedEntry,
    invoke_load: impl FnOnce() -> bool,
) -> bool {
    // Unload any previously registered entry for `name` before calling the new load hook so the
    // old unload hook cannot tear down or clobber state initialized by the replacement.
    if let Some(old) = entries.remove(name) {
        close_entry(name, old);
    }
    if !invoke_load() {
        return false;
    }
    entries.insert(name.to_vec(), entry);
    true
}

impl LoadedBuiltins {
    /// Creates an empty registry with zero allocations.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Dynamically loads builtin `name` from shared object `path` via `dlopen`/`dlsym`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable diagnostic if loading or symbol resolution fails.
    pub fn load(&mut self, path: &[u8], name: &[u8]) -> Result<(), String> {
        let c_path = CString::new(path).map_err(|_| "invalid shared object path".to_owned())?;
        let c_name = CString::new(name).map_err(|_| "invalid builtin name".to_owned())?;
        let mut struct_sym = Vec::with_capacity(name.len() + 8);
        struct_sym.extend_from_slice(name);
        struct_sym.extend_from_slice(b"_struct");
        let c_struct_sym =
            CString::new(struct_sym).map_err(|_| "invalid builtin name".to_owned())?;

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
        let load_fn = CString::new(load_sym).ok().and_then(|c_load| {
            // SAFETY: `handle` is valid and `c_load` is NUL-terminated.
            let load_ptr = unsafe { libc::dlsym(handle, c_load.as_ptr()) };
            (!load_ptr.is_null()).then(|| {
                // SAFETY: Optional Bash load hook has signature `int (*)(char *)`.
                unsafe { std::mem::transmute::<*mut libc::c_void, LoadCFn>(load_ptr) }
            })
        });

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

        let loaded = replace_entry(&mut self.entries, name, entry, || match load_fn {
            Some(f) => {
                // SAFETY: `c_name` is a valid NUL-terminated builtin name string.
                unsafe { f(c_name.as_ptr()) != 0 }
            }
            None => true,
        });
        if !loaded {
            // SAFETY: `handle` failed its load hook and is not stored in `self.entries`.
            unsafe {
                libc::dlclose(handle);
            }
            return Err(format!("{}: load failed", String::from_utf8_lossy(name)));
        }
        Ok(())
    }

    /// Unloads a dynamically loaded builtin by `name`, returning `false` if not loaded.
    pub fn unload(&mut self, name: &[u8]) -> bool {
        let Some(entry) = self.entries.remove(name) else {
            return false;
        };
        close_entry(name, entry);
        true
    }

    /// Returns `true` if `name` is currently loaded as a dynamic Bash builtin.
    #[inline]
    #[must_use]
    pub fn contains(&self, name: &[u8]) -> bool {
        !self.entries.is_empty() && self.entries.contains_key(name)
    }

    /// Returns sorted names of all currently loaded dynamic builtins.
    #[must_use]
    pub fn names(&self) -> Vec<Vec<u8>> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        self.entries.keys().cloned().collect()
    }

    /// Invokes a previously loaded dynamic builtin with `args` (excluding `argv[0]`).
    ///
    /// # Errors
    ///
    /// Returns an error string if the builtin is no longer loaded.
    pub fn call(&self, name: &[u8], args: &[&[u8]]) -> Result<i32, String> {
        let func_addr = self
            .entries
            .get(name)
            .map(|e| e.func)
            .ok_or_else(|| format!("{}: not loaded", String::from_utf8_lossy(name)))?;

        // Drop order is reverse of declaration: `nodes`, then `descs`, then `_storage`.
        let (_storage, _descs, _nodes, head) = build_word_list(args);

        // SAFETY: `func_addr` is a non-null `int (*)(WORD_LIST *)` resolved from `<name>_struct`.
        let func: BuiltinCFn = unsafe { std::mem::transmute(func_addr) };
        // SAFETY: `head` is NULL or a valid singly-linked `WORD_LIST` whose `WordDesc` and
        // mutable `Box<[c_char]>` storage outlives this call.
        let rc = unsafe { func(head) };
        Ok(rc as i32)
    }
}

struct RawWordStorage(Vec<*mut [libc::c_char]>);

impl Drop for RawWordStorage {
    fn drop(&mut self) {
        for raw in self.0.drain(..) {
            // SAFETY: Each fat pointer was created via `Box::into_raw` below and is freed once,
            // preserving the original slice length even if C mutated bytes (including NUL) in place.
            unsafe {
                drop(Box::from_raw(raw));
            }
        }
    }
}

fn build_word_list(
    args: &[&[u8]],
) -> (RawWordStorage, Vec<WordDesc>, Vec<WordList>, *mut WordList) {
    let mut storage = RawWordStorage(Vec::with_capacity(args.len()));
    let mut descs = Vec::with_capacity(args.len());
    for &arg in args {
        let end = arg.iter().position(|&b| b == 0).unwrap_or(arg.len());
        let mut buf: Vec<libc::c_char> = Vec::with_capacity(end + 1);
        buf.extend(arg[..end].iter().map(|&b| b as libc::c_char));
        buf.push(0);
        let raw = Box::into_raw(buf.into_boxed_slice());
        storage.0.push(raw);
        descs.push(WordDesc {
            word: raw.cast::<libc::c_char>(),
            flags: 0,
        });
    }
    let descs_ptr = descs.as_mut_ptr();
    let mut nodes: Vec<WordList> = (0..args.len())
        .map(|i| WordList {
            next: ptr::null_mut(),
            // SAFETY: `descs` is already populated to `args.len()` elements and won't reallocate.
            word: unsafe { descs_ptr.add(i) },
        })
        .collect();
    let nodes_ptr = nodes.as_mut_ptr();
    for i in 0..nodes.len().saturating_sub(1) {
        // SAFETY: `i` and `i + 1` are both within `0..nodes.len()`.
        unsafe {
            (*nodes_ptr.add(i)).next = nodes_ptr.add(i + 1);
        }
    }
    let head = if nodes.is_empty() {
        ptr::null_mut()
    } else {
        nodes_ptr
    };
    (storage, descs, nodes, head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_list_buffers_support_in_place_mutation_and_drop_cleanly() {
        let args: &[&[u8]] = &[b"alpha", b"", b"be\0ignored"];
        let (_storage, _descs, _nodes, head) = build_word_list(args);
        assert!(!head.is_null());

        // SAFETY: Walk the generated linked list and mutate the first word in place (including
        // writing an interior NUL) to verify mutable provenance and size-preserving deallocation.
        unsafe {
            let first = &mut *(*head).word;
            assert_eq!(CStr::from_ptr(first.word).to_bytes(), b"alpha");
            *first.word = b'X' as libc::c_char;
            *first.word.add(1) = 0;
            assert_eq!(CStr::from_ptr(first.word).to_bytes(), b"X");

            let second_node = (*head).next;
            assert!(!second_node.is_null());
            assert_eq!(CStr::from_ptr((*(*second_node).word).word).to_bytes(), b"");

            let third_node = (*second_node).next;
            assert!(!third_node.is_null());
            assert_eq!(CStr::from_ptr((*(*third_node).word).word).to_bytes(), b"be");
            assert!((*third_node).next.is_null());
        }
    }

    #[test]
    fn reload_unloads_old_entry_before_new_load_and_preserves_on_dlopen_error() {
        use std::cell::RefCell;

        thread_local! {
            static EVENTS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        }
        unsafe extern "C" fn old_unload(_name: *const libc::c_char) {
            EVENTS.with(|e| e.borrow_mut().push("old_unload"));
        }

        EVENTS.with(|e| e.borrow_mut().clear());
        let mut builtins = LoadedBuiltins::new();
        builtins.entries.insert(
            b"demo".to_vec(),
            LoadedEntry {
                handle: 0,
                func: 1,
                unload_fn: Some(old_unload as *const () as usize),
            },
        );

        // Failed `dlopen` must leave the existing entry untouched.
        assert!(
            builtins
                .load(b"/nonexistent/osh_missing.so", b"demo")
                .is_err()
        );
        assert!(builtins.contains(b"demo"));
        EVENTS.with(|e| assert!(e.borrow().is_empty()));

        // Reload runs `old_unload` strictly before `new_load`.
        let new_entry = LoadedEntry {
            handle: 0,
            func: 2,
            unload_fn: None,
        };
        assert!(replace_entry(
            &mut builtins.entries,
            b"demo",
            new_entry,
            || {
                EVENTS.with(|e| e.borrow_mut().push("new_load"));
                true
            }
        ));
        EVENTS.with(|e| assert_eq!(*e.borrow(), vec!["old_unload", "new_load"]));
        assert_eq!(
            builtins.entries.get(b"demo".as_slice()).map(|e| e.func),
            Some(2)
        );

        // If the replacement load hook fails, the old entry is already unloaded and not replaced.
        EVENTS.with(|e| e.borrow_mut().clear());
        builtins.entries.insert(
            b"demo".to_vec(),
            LoadedEntry {
                handle: 0,
                func: 3,
                unload_fn: Some(old_unload as *const () as usize),
            },
        );
        assert!(!replace_entry(
            &mut builtins.entries,
            b"demo",
            new_entry,
            || {
                EVENTS.with(|e| e.borrow_mut().push("new_load_fail"));
                false
            }
        ));
        EVENTS.with(|e| assert_eq!(*e.borrow(), vec!["old_unload", "new_load_fail"]));
        assert!(!builtins.contains(b"demo"));
    }
}
