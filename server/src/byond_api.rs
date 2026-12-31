//! Load operator-configured DM extensions and serve BYONDAPI callbacks for workers.
//! DM objects stay in the VM. Worker sessions are shared by all calls to a library.
use crate::fast;
use crate::gc::TemporaryRoots;
use crate::interp::{err, CallArgs, Frame, Kind, Place, RtResult, Vm};
use crate::value::{Key, ObjId, Value};
use serde_json::{json, Value as Json};
use std::cell::{Cell, LazyCell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

const AWAIT_PREFIX: &str = "byond,await:";
const WAITING_PROC: u64 = 88;
const SEEN_REFS_PRUNE_INITIAL: usize = 131_072;

// Never search the process loader's library paths. The caller must select a trusted root.
pub(crate) fn relative_library_path(library: &str) -> Option<&Path> {
    #[cfg(windows)]
    if library.contains(':') {
        return None;
    }
    let path = Path::new(library);
    (!library.contains(['\\', '\0'])
        && path.components().all(|part| {
            matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }))
    .then_some(path)
}

fn library_paths_for(library: &str, windows: bool) -> Option<Vec<PathBuf>> {
    let path = relative_library_path(library)?;
    let name = path.file_name()?.to_str()?;
    if windows {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("dll") => Some(vec![path.to_owned()]),
            // Unix aliases prefer the native DLL spelling. A bare name prefers
            // its exact spelling. Never rewrite an explicit DLL name.
            Some("so") => {
                let stem = path.file_stem()?.to_str()?;
                let base = stem.strip_prefix("lib").unwrap_or(stem);
                if base.is_empty() {
                    return None;
                }
                let mut paths = vec![path.with_file_name(format!("{base}.dll"))];
                if base != stem {
                    paths.push(path.with_file_name(format!("{stem}.dll")));
                }
                Some(paths)
            }
            None => {
                let mut paths = vec![path.with_file_name(format!("{name}.dll"))];
                if let Some(base) = name.strip_prefix("lib").filter(|s| !s.is_empty()) {
                    paths.push(path.with_file_name(format!("{base}.dll")));
                }
                Some(paths)
            }
            _ => None,
        }
    } else {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("so") => Some(vec![path.to_owned()]),
            Some("dll") => Some(vec![path.with_file_name(format!(
                "lib{}.so",
                path.file_stem()?.to_str()?
            ))]),
            None => Some(vec![
                path.with_file_name(format!("{name}.so")),
                path.with_file_name(format!("lib{name}.so")),
            ]),
            _ => None,
        }
    }
}

fn library_paths(library: &str) -> Option<Vec<PathBuf>> {
    library_paths_for(library, cfg!(windows))
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(path: &str) -> std::borrow::Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return std::borrow::Cow::Borrowed(path);
    };
    if rest.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"UNC\")) {
        let tail = &rest[4..];
        if !tail.is_empty() && 2 + tail.encode_utf16().count() < 260 {
            return std::borrow::Cow::Owned(format!(r"\\{tail}"));
        }
        return std::borrow::Cow::Borrowed(path);
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
        && rest.encode_utf16().count() < 260
    {
        return std::borrow::Cow::Borrowed(rest);
    }
    std::borrow::Cow::Borrowed(path)
}

#[cfg(windows)]
fn normalize_windows_library_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(strip_windows_verbatim_str(text).as_ref()),
        None => path.to_owned(),
    }
}

fn resolve_library(dir: &Path, paths: &[PathBuf]) -> std::io::Result<Option<PathBuf>> {
    let dir = dir.canonicalize()?;
    for path in paths {
        let file = match dir.join(path).canonicalize() {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !file.starts_with(&dir) || !file.is_file() {
            return Err(std::io::Error::other(
                "extension must be a file inside the configured directory",
            ));
        }
        return Ok(Some(file));
    }
    Ok(None)
}

#[derive(Copy, Clone)]
enum Abi<'a> {
    Classic(&'a str),
    Byond(&'a str),
    Await(&'a str),
}

impl<'a> Abi<'a> {
    fn parse(symbol: &'a str) -> Self {
        if let Some(name) = symbol.strip_prefix(AWAIT_PREFIX) {
            Self::Await(name)
        } else if let Some(name) = symbol.strip_prefix("byond:") {
            Self::Byond(name)
        } else {
            Self::Classic(symbol)
        }
    }

    fn name(self) -> &'a str {
        match self {
            Self::Classic(name) | Self::Byond(name) | Self::Await(name) => name,
        }
    }
}

fn is_clear_ref_userdata(abi: Abi<'_>) -> bool {
    matches!(
        abi,
        Abi::Byond("clear_ref_userdata") | Abi::Classic("clear_ref_userdata")
    )
}

fn is_dreamluau_library(paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| {
        let path = path.strip_prefix(".").unwrap_or(path);
        path == Path::new("libdreamluau.so")
            || path
                .to_str()
                .is_some_and(|p| p.eq_ignore_ascii_case("dreamluau.dll"))
    })
}

#[derive(Copy, Clone)]
enum ExtensionDir<'a> {
    None,
    GameDir,
    Path(&'a Path),
}

enum Architecture {
    I686,
    Host,
}

#[cfg(windows)]
fn library_architecture(path: &Path) -> std::io::Result<Architecture> {
    use std::io::{Seek, SeekFrom};
    let invalid = || std::io::Error::other("unsupported extension PE architecture or invalid DLL");
    let mut file = std::fs::File::open(path)?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos)?;
    if !dos.starts_with(b"MZ") {
        return Err(invalid());
    }
    let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap());
    file.seek(SeekFrom::Start(offset.into()))?;
    let mut pe = [0; 24];
    file.read_exact(&mut pe)?;
    // PE signature followed by the COFF header. Require IMAGE_FILE_DLL.
    if !pe.starts_with(b"PE\0\0") || u16::from_le_bytes([pe[22], pe[23]]) & 0x2000 == 0 {
        return Err(invalid());
    }
    match (u16::from_le_bytes([pe[4], pe[5]]), std::env::consts::ARCH) {
        (0x014c, "x86" | "x86_64" | "aarch64") => Ok(Architecture::I686),
        (0x8664, "x86_64") | (0xaa64, "aarch64") => Ok(Architecture::Host),
        _ => Err(invalid()),
    }
}

#[cfg(not(windows))]
fn library_architecture(path: &Path) -> std::io::Result<Architecture> {
    let mut header = [0; 20];
    std::fs::File::open(path)?.read_exact(&mut header)?;
    let invalid = || std::io::Error::other("unsupported extension ELF architecture");
    if !header.starts_with(b"\x7fELF") {
        return Err(invalid());
    }
    let machine = match header[5] {
        1 => u16::from_le_bytes([header[18], header[19]]),
        2 => u16::from_be_bytes([header[18], header[19]]),
        _ => return Err(invalid()),
    };
    let architecture = match (header[4], machine, std::env::consts::ARCH) {
        (1, 3, "x86" | "x86_64") => Architecture::I686,
        (2, 62, "x86_64")
        | (2, 183, "aarch64")
        | (2, 243, "riscv64")
        | (2, 21, "powerpc64")
        | (2, 22, "s390x")
        | (2, 258, "loongarch64") => Architecture::Host,
        _ => return Err(invalid()),
    };
    Ok(architecture)
}

fn configured_host(architecture: Architecture, executable: Option<&Path>) -> Option<PathBuf> {
    let (variable, names) = match architecture {
        Architecture::I686 => (
            "DMRUN_EXTENSION_HOST",
            ["dmrun-byondapi-host", "dmrun-extension-host"],
        ),
        Architecture::Host => (
            "DMRUN_EXTENSION_HOST64",
            ["dmrun-byondapi-host64", "dmrun-extension-host64"],
        ),
    };
    find_host(
        crate::settings::env_var_os(variable)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
        executable,
        &names,
    )
}

fn find_host(
    explicit: Option<PathBuf>,
    executable: Option<&Path>,
    names: &[&str],
) -> Option<PathBuf> {
    explicit
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
        let dir = executable?.parent()?;
        names
            .iter()
            .map(|name| dir.join(name))
            .map(|path| {
                if cfg!(windows) {
                    path.with_extension("exe")
                } else {
                    path
                }
            })
            .find(|path| path.is_file())
    })
}

fn classic_arg(value: &Value) -> std::rc::Rc<str> {
    match value {
        Value::Text(s) => s.flat(),
        _ => "".into(),
    }
}

#[cfg(target_os = "linux")]
struct NativeLibrary(std::ptr::NonNull<libc::c_void>);

#[cfg(target_os = "linux")]
impl NativeLibrary {
    fn open(path: &Path) -> Result<Self, String> {
        use std::os::unix::ffi::OsStrExt;
        let path =
            std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: this canonical path came from the operator's extension directory.
        unsafe {
            // Keep code mapped even if an extension leaves background threads running.
            let handle = libc::dlopen(
                path.as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
            );
            std::ptr::NonNull::new(handle).map(Self).ok_or_else(|| {
                std::ffi::CStr::from_ptr(libc::dlerror())
                    .to_string_lossy()
                    .into_owned()
            })
        }
    }

    fn call(&self, name: &str, args: &[Value], execute: bool) -> Option<Value> {
        use std::ffi::{c_char, c_int, CStr, CString};
        let name = CString::new(name).ok()?;
        // SAFETY: the handle lives through this call. The DM caller selects the
        // classic ABI and must use it only with exports of this signature.
        unsafe {
            let symbol = libc::dlsym(self.0.as_ptr(), name.as_ptr());
            if symbol.is_null() {
                return None;
            }
            if !execute {
                return Some(Value::Null);
            }
            let strings: Vec<_> = args
                .iter()
                .map(|arg| {
                    let text = classic_arg(arg);
                    CString::new(text.split('\0').next().unwrap_or_default()).unwrap()
                })
                .collect();
            let pointers: Vec<_> = strings.iter().map(|text| text.as_ptr()).collect();
            let call: unsafe extern "C" fn(c_int, *const *const c_char) -> *const c_char =
                std::mem::transmute(symbol);
            let result = call(pointers.len() as c_int, pointers.as_ptr());
            Some(if result.is_null() {
                Value::str("")
            } else {
                Value::str(&CStr::from_ptr(result).to_string_lossy())
            })
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for NativeLibrary {
    fn drop(&mut self) {
        // SAFETY: each instance owns one reference acquired by dlopen.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

struct Host {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Host {
    fn open(host: &Path, file: &Path) -> Result<Self, String> {
        if !file.is_absolute() || !host.is_absolute() {
            return Err("extension library and host must be absolute".into());
        }
        let mut command = Command::new(host);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        #[cfg(windows)]
        let file = normalize_windows_library_path(file);
        let mut process = command
            .arg(file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let input = process.stdin.take().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        Ok(Self {
            process,
            input,
            output,
        })
    }

    fn send(&mut self, msg: &Json) -> std::io::Result<()> {
        serde_json::to_writer(&mut self.input, msg)?;
        self.input.write_all(b"\n")?;
        self.input.flush()
    }

    fn receive(&mut self) -> std::io::Result<Json> {
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        Ok(serde_json::from_str(&line)?)
    }

    #[cfg(target_os = "linux")]
    fn ready(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: self.output.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Include HUP so an idle crash is noticed without another DM call.
        // SAFETY: fd is initialized and the child stdout owns it throughout poll.
        !self.output.buffer().is_empty() || unsafe { libc::poll(&mut fd, 1, 0) } > 0
    }

    #[cfg(windows)]
    fn ready(&self) -> bool {
        use std::os::windows::io::{AsRawHandle, RawHandle};
        use std::ptr::null_mut;
        #[link(name = "kernel32")]
        extern "system" {
            fn PeekNamedPipe(
                pipe: RawHandle,
                buf: *mut u8,
                size: u32,
                read: *mut u32,
                available: *mut u32,
                remaining: *mut u32,
            ) -> i32;
        }
        if !self.output.buffer().is_empty() {
            return true;
        }
        let mut available = 0;
        // SAFETY: stdout owns the pipe handle, no payload buffer is supplied,
        // and the count is writable. A broken pipe must also wake the poller.
        let ok = unsafe {
            PeekNamedPipe(
                self.output.get_ref().as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        };
        ok == 0 || available != 0
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Session {
    host: RefCell<Option<Host>>,
    opened: Instant,
    in_call: Cell<bool>,
    wake: Cell<bool>,
    classic_supported: Cell<bool>,
    handles: RefCell<Handles>,
    pinned: RefCell<HashMap<Key, (Value, usize)>>,
    waiting: RefCell<HashMap<u32, Option<Value>>>,
    next_waiter: Cell<u32>,
    /// Every `ObjId` that has crossed between the VM and this worker session
    /// (in either direction). Enables O(1) zero-IPC short-circuiting of
    /// `clear_ref_userdata(ref)` for refs never exposed to the worker.
    seen_refs: RefCell<fast::HashSet<u32>>,
    seen_refs_prune_threshold: Cell<usize>,
}
#[derive(Default)]
struct Handles {
    next: u32,
    ids: HashMap<Key, u32>,
    values: HashMap<u32, Value>,
    candidates: Vec<u32>,
}
#[derive(Default)]
pub struct Extensions {
    sessions: HashMap<PathBuf, Rc<Session>>,
    retries: HashMap<PathBuf, Retry>,
    resolved_libraries: fast::HashMap<PathBuf, fast::HashMap<String, PathBuf>>,
    #[cfg(target_os = "linux")]
    native: HashMap<PathBuf, NativeLibrary>,
}
struct Retry {
    failures: u32,
    after: Instant,
    reason: String,
}
impl Extensions {
    fn cached_library_path(&self, dir: &Path, library: &str) -> Option<&PathBuf> {
        self.resolved_libraries
            .get(dir)
            .and_then(|by_lib| by_lib.get(library))
    }

    fn resolve_library_cached(
        &mut self,
        dir: &Path,
        library: &str,
        paths: &[PathBuf],
    ) -> std::io::Result<Option<PathBuf>> {
        if let Some(cached) = self.cached_library_path(dir, library) {
            return Ok(Some(cached.clone()));
        }
        let Some(resolved) = resolve_library(dir, paths)? else {
            return Ok(None);
        };
        self.resolved_libraries
            .entry(dir.to_owned())
            .or_default()
            .insert(library.to_owned(), resolved.clone());
        Ok(Some(resolved))
    }

    fn invalidate_resolved_library(&mut self, canonical: &Path) {
        self.resolved_libraries.retain(|_, by_lib| {
            by_lib.retain(|_, path| path != canonical);
            !by_lib.is_empty()
        });
    }

    fn failed(&mut self, library: &Path, reason: String, opened: Option<Instant>) {
        let now = Instant::now();
        let failures = match self.retries.get(library) {
            Some(previous) if opened.is_none_or(|t| now - t < Duration::from_secs(30)) => {
                previous.failures.saturating_add(1)
            }
            _ => 1,
        };
        // One immediate retry, then exponential backoff capped at 30 seconds.
        let delay = if failures == 1 {
            0
        } else {
            (250 << (failures - 2).min(7)).min(30_000)
        };
        self.retries.insert(
            library.to_owned(),
            Retry {
                failures,
                after: now + Duration::from_millis(delay),
                reason,
            },
        );
    }

    pub fn visit_roots(&self, mut visit: impl FnMut(&Value)) {
        for session in self.sessions.values() {
            for (v, n) in session.pinned.borrow().values() {
                for _ in 0..*n {
                    visit(v);
                }
            }
            for v in session.waiting.borrow().values().flatten() {
                visit(v);
            }
        }
    }
}

struct Call<'a> {
    session: &'a Rc<Session>,
    nested: bool,
}
impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.session.in_call.set(self.nested);
        if self.nested {
            return;
        }
        self.session.prune_handles();
    }
}
/// A native call into DM returns at the first sleep. The coroutine owns all
/// subsequent work; only this synchronous caller may send the IPC reply.
fn run_dm_callback(
    vm: &mut Vm,
    body: impl FnOnce(&mut Vm) -> RtResult<Value> + 'static,
    on_sleep: fn(&Frame) -> Value,
) -> RtResult<Value> {
    let first_frame = vm.frame_stack.len();
    if let Some(result) = vm.run_task(body) {
        return result;
    }
    // run_task just appended the parked coroutine. A deeper DM proc may have
    // slept, so take the outermost registered frame belonging to this call.
    let task = vm.tasks.last().expect("suspended callback task").id;
    let frame = vm
        .frame_stack
        .iter()
        .skip(first_frame)
        .find(|frame| frame.task == Some(task));
    // SAFETY: run_task has parked this task on its own live stack. Its registered
    // frames cannot move or unregister until we give control back to the scheduler.
    Ok(frame.map_or(Value::Null, |frame| on_sleep(unsafe { &*frame.ptr })))
}

impl Call<'_> {
    fn pack(&mut self, vm: &Vm, v: &Value) -> Json {
        let tag = match v {
            Value::Null => return json!([0, 0]),
            Value::Num(n) => return json!([42, n.to_bits()]),
            Value::Text(s) => return json!([6, s.flat().as_ref()]),
            Value::Global => return json!([14, 1]),
            Value::Ref(id) => {
                let Some(o) = vm.obj(*id) else {
                    return json!([0, 0]);
                };
                self.session.record_seen_ref(vm, *id);
                let t = match o.kind {
                    Kind::Turf => 1,
                    Kind::Obj | Kind::Movable | Kind::Atom => 2,
                    Kind::Mob => 3,
                    Kind::Area => 4,
                    Kind::Client => 5,
                    Kind::World => return json!([14, 0]),
                    Kind::Appearance => 58,
                    Kind::Datum if vm.is_subtype_path(*id, "/image") => 13,
                    _ => 33,
                };
                return json!([t, id.0]);
            }
            Value::List(_) => 15,
            Value::ProcRef(_) => 38,
            Value::Path(t) => match vm.type_path(*t).split('/').nth(1) {
                Some("mob") => 8,
                Some("obj") => 9,
                Some("turf") => 10,
                Some("area") => 11,
                _ => 32,
            },
            Value::Resource(_) | Value::Icon(_) => 12,
            Value::Pointer(_) => 60,
            _ => return json!([0, 0]),
        };
        let mut h = self.session.handles.borrow_mut();
        let key = v.key();
        let id = if let Some(id) = h.ids.get(&key) {
            *id
        } else {
            h.next += 1;
            let id = h.next;
            h.ids.insert(key, id);
            h.values.insert(id, v.clone());
            h.candidates.push(id);
            id
        };
        json!([tag, id])
    }
}

fn allocate_dimensional_list(dims: &[usize]) -> RtResult<Value> {
    const MAX_TOTAL_ELEMS: usize = 1 << 26;
    if dims.len() > 255 {
        return err("too many BYONDAPI list dimensions");
    }
    let mut nodes: usize = 1;
    let mut total: usize = 0;
    for &dim in dims {
        if dim > MAX_TOTAL_ELEMS {
            return err("BYONDAPI list allocation failed");
        }
        let Some(level) = nodes.checked_mul(dim) else {
            return err("BYONDAPI list allocation failed");
        };
        let Some(next_total) = total.checked_add(level) else {
            return err("BYONDAPI list allocation failed");
        };
        if next_total > MAX_TOTAL_ELEMS {
            return err("BYONDAPI list allocation failed");
        }
        total = next_total;
        nodes = level;
    }
    fn build(dims: &[usize]) -> RtResult<Value> {
        let [len, rest @ ..] = dims else {
            return Ok(Value::list(Vec::new()));
        };
        let mut items = Vec::new();
        if items.try_reserve_exact(*len).is_err() {
            return err("BYONDAPI list allocation failed");
        }
        if rest.is_empty() {
            items.resize(*len, Value::Null);
            return Ok(Value::list(items));
        }
        for _ in 0..*len {
            items.push(build(rest)?);
        }
        Ok(Value::list(items))
    }
    build(dims)
}

impl Session {
    fn new(host: Host) -> Self {
        Self {
            host: RefCell::new(Some(host)),
            ..Self::disconnected()
        }
    }

    fn disconnected() -> Self {
        Self {
            host: RefCell::new(None),
            opened: Instant::now(),
            in_call: Cell::new(false),
            wake: Cell::new(false),
            classic_supported: Cell::new(false),
            handles: RefCell::default(),
            pinned: RefCell::default(),
            waiting: RefCell::default(),
            next_waiter: Cell::new(0),
            seen_refs: RefCell::default(),
            seen_refs_prune_threshold: Cell::new(SEEN_REFS_PRUNE_INITIAL),
        }
    }

    fn record_seen_ref(&self, vm: &Vm, id: ObjId) {
        let should_prune = {
            let mut seen = self.seen_refs.borrow_mut();
            seen.insert(id.0) && seen.len() >= self.seen_refs_prune_threshold.get()
        };
        if should_prune {
            self.prune_seen_refs(vm);
        }
    }

    fn maybe_prune_seen_refs(&self, vm: &Vm) {
        if self.seen_refs.borrow().len() >= self.seen_refs_prune_threshold.get() {
            self.prune_seen_refs(vm);
        }
    }

    fn prune_seen_refs(&self, vm: &Vm) {
        let mut seen = self.seen_refs.borrow_mut();
        seen.retain(|&id| vm.obj(ObjId(id)).is_some());
        let next = seen
            .len()
            .saturating_mul(2)
            .max(SEEN_REFS_PRUNE_INITIAL);
        self.seen_refs_prune_threshold.set(next);
    }

    fn retain(&self, vm: &mut Vm, v: &Value) {
        vm.gc_retain(v);
        self.pinned
            .borrow_mut()
            .entry(v.key())
            .or_insert_with(|| (v.clone(), 0))
            .1 += 1;
    }

    fn prune_handles(&self) {
        let mut h = self.handles.borrow_mut();
        let pinned = self.pinned.borrow();
        for id in std::mem::take(&mut h.candidates) {
            if h.values
                .get(&id)
                .is_some_and(|v| !pinned.contains_key(&v.key()))
            {
                let v = h.values.remove(&id).unwrap();
                h.ids.remove(&v.key());
            }
        }
    }

    fn unpack(&self, vm: &Vm, j: &Json) -> RtResult<Value> {
        let Some(tag) = j[0].as_u64() else {
            return err("invalid BYONDAPI value");
        };
        if tag == 6 {
            return match j[1].as_str() {
                Some(text) => Ok(Value::str(text)),
                None => err("invalid BYONDAPI string"),
            };
        }
        let Some(id) = j[1].as_u64().and_then(|id| u32::try_from(id).ok()) else {
            return err("invalid BYONDAPI value");
        };
        Ok(match tag {
            0 => Value::Null,
            42 => Value::Num(f32::from_bits(id)),
            14 if id == 0 => {
                self.record_seen_ref(vm, vm.world);
                Value::Ref(vm.world)
            }
            14 if id == 1 => Value::Global,
            WAITING_PROC => return err("invalid use of a BYONDAPI waiting proc"),
            1..=5 | 13 | 33 | 58 => {
                if vm.obj(ObjId(id)).is_some() {
                    self.record_seen_ref(vm, ObjId(id));
                    Value::Ref(ObjId(id))
                } else {
                    Value::Null
                }
            }
            _ => match self.handles.borrow().values.get(&id) {
                Some(v) => v.clone(),
                None => return err("invalid BYONDAPI handle"),
            },
        })
    }
    fn args(&self, vm: &Vm, a: &Json) -> RtResult<Vec<(Option<String>, Value)>> {
        let Some(args) = a.as_array() else {
            return err("invalid BYONDAPI argument list");
        };
        args.iter()
            .map(|v| Ok((None, self.unpack(vm, v)?)))
            .collect()
    }
    /// Only this task's VM values and frame can survive the first sleep. There
    /// is no pipe or reply guard on its stack.
    fn dm_operation(&self, vm: &mut Vm, usr: Value, request: Json) -> RtResult<Value> {
        let op = request[1].as_str().unwrap_or_default();
        let a = &request[2];
        let text = |i: usize| a[i].as_str().unwrap_or_default();
        match op {
            "global" => vm.call_global_pub(
                &mut Frame::new(Value::Null, usr),
                text(0),
                self.args(vm, &a[1])?,
            ),
            "call" => vm.call_proc(self.unpack(vm, &a[0])?, text(1), self.args(vm, &a[2])?, usr),
            "deref" | "set_pointer" => {
                let ptr = self.unpack(vm, &a[0])?;
                let Value::Pointer(target) = &ptr else {
                    return err("expected BYONDAPI pointer");
                };
                let _roots = TemporaryRoots::new(vm);
                vm.gc_push_expression_root(ptr.clone());
                let mut frame = Frame::new(Value::Null, usr);
                let place = Place::Deref(target.clone());
                if op == "deref" {
                    return vm.read(&frame, &place);
                }
                let val = self.unpack(vm, &a[1])?;
                vm.gc_push_expression_root(val.clone());
                vm.write(&mut frame, &place, val)?;
                Ok(Value::Null)
            }
            "remove" => self.dm_remove(vm, a, None).map(|n| Value::Num(n as f32)),
            "get" => vm.get_var(&self.unpack(vm, &a[0])?, text(1)),
            "set" => {
                vm.set_var(&self.unpack(vm, &a[0])?, text(1), self.unpack(vm, &a[2])?)?;
                Ok(Value::Null)
            }
            "index" => vm.index_value(&self.unpack(vm, &a[0])?, &self.unpack(vm, &a[1])?),
            "store" | "replace" => {
                let Value::List(list) = self.unpack(vm, &a[0])? else {
                    return err("expected BYONDAPI list");
                };
                let mut frame = Frame::new(Value::Null, usr);
                if op == "store" {
                    vm.write(
                        &mut frame,
                        &Place::ListIdx(list, self.unpack(vm, &a[1])?),
                        self.unpack(vm, &a[2])?,
                    )?;
                } else {
                    let items = self.args(vm, &a[1])?;
                    let _roots = TemporaryRoots::new(vm);
                    vm.gc_push_expression_root(Value::List(list.clone()));
                    for (_, v) in &items {
                        vm.gc_push_expression_root(v.clone());
                    }
                    vm.set_list_len(&list, Value::Num(0.))?;
                    vm.set_list_len(&list, Value::Num(items.len() as f32))?;
                    for (i, (_, v)) in items.into_iter().enumerate() {
                        vm.write(
                            &mut frame,
                            &Place::ListIdx(list.clone(), Value::Num((i + 1) as f32)),
                            v,
                        )?;
                    }
                }
                Ok(Value::Null)
            }
            "new" | "new_arglist" => {
                let ty = match self.unpack(vm, &a[0])? {
                    Value::Path(ty) => ty,
                    Value::Text(path) => match vm.find_type(&path.flat()) {
                        Some(ty) => ty,
                        None => return err("unknown BYONDAPI type path"),
                    },
                    _ => return err("expected type path"),
                };
                let _roots = TemporaryRoots::new(vm);
                let args = if op == "new_arglist" {
                    let Value::List(list) = self.unpack(vm, &a[1])? else {
                        return err("expected BYONDAPI argument list");
                    };
                    vm.gc_push_expression_root(Value::List(list.clone()));
                    vm.prune_alist_dead_refs(&list);
                    let mut expanded = Vec::new();
                    vm.vm_expand_args(Value::List(list), &mut expanded);
                    expanded
                } else {
                    let args = self.args(vm, &a[1])?;
                    for (_, v) in &args {
                        vm.gc_push_expression_root(v.clone());
                    }
                    args
                };
                vm.new_value(ty, CallArgs::Named(args), usr, None)
            }
            _ => unreachable!("non-DM callback dispatched to task"),
        }
    }

    fn dm_remove(&self, vm: &mut Vm, a: &Json, removed_out: Option<&Rc<Cell<u32>>>) -> RtResult<u32> {
        let Value::List(list) = self.unpack(vm, &a[0])? else {
            return Ok(0);
        };
        let items = self.args(vm, &a[1])?;
        let _roots = TemporaryRoots::new(vm);
        vm.gc_push_expression_root(Value::List(list.clone()));
        for (_, v) in &items {
            vm.gc_push_expression_root(v.clone());
        }
        if !list.borrow().has_index_hooks() {
            vm.prune_alist_dead_refs(&list);
            let mode = vm.gc_list_mode(&list);
            let tracked = mode != crate::gc::GcListMode::None;
            let mut released = Vec::new();
            let mut removed: u32 = 0;
            {
                let mut lm = list.borrow_mut();
                for (_, item) in &items {
                    if lm.remove_one_collecting(item, tracked.then_some(&mut released)) {
                        removed = removed.saturating_add(1);
                    }
                }
            }
            for old in released {
                vm.gc_release_in_mode(mode, &old);
            }
            if let Some(cell) = removed_out {
                cell.set(removed);
            }
            return Ok(removed);
        }
        let mut removed: u32 = 0;
        for (_, item) in items {
            let did_remove = if matches!(item, Value::List(_)) {
                let pos = vm
                    .list_items_vec(&list)
                    .iter()
                    .rposition(|v| v.list_eq(&item));
                if let Some(idx) = pos {
                    vm.call_value_method(
                        Value::List(list.clone()),
                        "Cut",
                        vec![Value::Num((idx + 1) as f32), Value::Num((idx + 2) as f32)],
                    )
                    .is_ok()
                } else {
                    false
                }
            } else {
                vm.call_value_method(Value::List(list.clone()), "Remove", vec![item])
                    .is_ok_and(|v| v.truthy())
            };
            if did_remove {
                removed = removed.saturating_add(1);
                if let Some(cell) = removed_out {
                    cell.set(removed);
                }
            }
        }
        Ok(removed)
    }
}

impl Call<'_> {
    fn pack_result(&mut self, vm: &mut Vm, v: &Value, persistent: bool) -> Json {
        if persistent && v.is_gc() && vm.kind(v) != Some(Kind::Turf) {
            self.session.retain(vm, v);
        } else if v.is_gc() {
            vm.gc_push_expression_root(v.clone());
        }
        self.pack(vm, v)
    }

    fn callback(&mut self, vm: &mut Vm, usr: &Value, request: Json) -> RtResult<Json> {
        let op = request[1].as_str().unwrap_or_default();
        let a = &request[2];
        let persistent = request[3].as_bool().unwrap_or(false);
        let text = |i: usize| a[i].as_str().unwrap_or_default();
        let num = |i: usize| a[i].as_i64().unwrap_or_default() as i32;
        let v = match op {
            "known_string" => {
                return Ok(json!(
                    vm.syms.get(text(0)).is_some() || vm.find_type(text(0)).is_some()
                ))
            }
            "item_count" => {
                let Value::List(l) = self.session.unpack(vm, &a[0])? else {
                    return err("expected list");
                };
                return Ok(json!(
                    vm.list_len(&l) * if a[1].as_bool() == Some(true) { 2 } else { 1 }
                ));
            }
            "locate" => vm
                .grid
                .get(&(num(0), num(1), num(2)))
                .copied()
                .map(Value::Ref)
                .unwrap_or(Value::Null),
            "locate_in" => {
                let needle = self.session.unpack(vm, &a[0])?;
                let container = if a[1].is_null() {
                    None
                } else {
                    Some(self.session.unpack(vm, &a[1])?)
                };
                vm.vm_locate(&needle, container)
            }
            "xyz" => {
                let Some(c) = self
                    .session
                    .unpack(vm, &a[0])?
                    .as_ref()
                    .and_then(|id| vm.coords(id))
                else {
                    return err("not an atom");
                };
                return Ok(json!([c.0, c.1, c.2]));
            }
            "pixloc" | "bound_pixloc" => {
                let src = self.session.unpack(vm, &a[0])?;
                let Some(id) = src
                    .as_ref()
                    .filter(|_| vm.kind(&src).is_some_and(Kind::is_atom))
                else {
                    return err("BYONDAPI pixel coordinates require an atom");
                };
                let kind = vm.kind(&src).unwrap();
                let size = vm.icon_size;
                let tile_pixels = |(x, y, z): (i32, i32, i32)| {
                    (
                        (x - 1) as f32 * f32::from(size.0) + 1.0,
                        (y - 1) as f32 * f32::from(size.1) + 1.0,
                        z,
                    )
                };
                let coords = if op == "pixloc" {
                    // The C API reports the step position without bound_x/y.
                    vm.coords(id).filter(|_| kind != Kind::Area).map(|xyz| {
                        let (x, y, z) = tile_pixels(xyz);
                        let obj = vm.obj(id).unwrap();
                        let step =
                            |sym| obj.vars.get_sym(sym).and_then(Value::as_num).unwrap_or(0.0);
                        (
                            x + step(crate::interp::sym::STEP_X),
                            y + step(crate::interp::sym::STEP_Y),
                            z,
                        )
                    })
                } else {
                    let atom = if kind == Kind::Area {
                        vm.grid.get(&vm.atom_var_coords(id)).copied()
                    } else {
                        Some(id)
                    };
                    let point = vm.native_bound_pixloc(&[
                        atom.map_or(Value::Null, Value::Ref),
                        Value::Num(num(1) as f32),
                    ])?;
                    point.as_ref().map(|id| vm.pixloc_parts(id))
                };
                let (x, y, z) = coords.unwrap_or((0.0, 0.0, 0));
                return Ok(json!([x.to_bits(), y.to_bits(), z]));
            }
            "block" => {
                let range =
                    |i, max| num(i).min(num(i + 3)).max(1)..=num(i).max(num(i + 3)).min(max);
                let capacity = a[6].as_u64().unwrap_or(0) as usize;
                let mut count = 0;
                let mut ids = Vec::new();
                for z in range(2, vm.maxz) {
                    for y in range(1, vm.maxy) {
                        for x in range(0, vm.maxx) {
                            if let Some(&id) = vm.grid.get(&(x, y, z)) {
                                count += 1;
                                if count <= capacity {
                                    ids.push(id);
                                }
                            }
                        }
                    }
                }
                return Ok(if count <= capacity {
                    let mut items = Vec::with_capacity(ids.len());
                    {
                        let mut seen = self.session.seen_refs.borrow_mut();
                        for id in ids {
                            seen.insert(id.0);
                            items.push(json!([1, id.0]));
                        }
                    }
                    self.session.maybe_prune_seen_refs(vm);
                    json!({"count": count, "items": items})
                } else {
                    json!({"count": count})
                });
            }
            "complete" => {
                if a[0][0].as_u64() != Some(WAITING_PROC) {
                    return Ok(json!(false));
                }
                let Some(id) = a[0][1].as_u64().and_then(|id| u32::try_from(id).ok()) else {
                    return Ok(json!(false));
                };
                let mut waiting = self.session.waiting.borrow_mut();
                let Some(slot @ None) = waiting.get_mut(&id) else {
                    return Ok(json!(false));
                };
                let result = self.session.unpack(vm, &a[1])?;
                vm.gc_retain(&result);
                *slot = Some(result);
                return Ok(json!(true));
            }
            "dimlist" | "list" => {
                let shape = if op == "dimlist" { &a[0] } else { a };
                let Some(sizes) = shape.as_array() else {
                    return err("invalid BYONDAPI list dimensions");
                };
                if sizes.len() > 255 {
                    return err("too many BYONDAPI list dimensions");
                }
                let mut dims = Vec::with_capacity(sizes.len());
                for size in sizes {
                    let Some(n) = size.as_u64().and_then(|n| usize::try_from(n).ok()) else {
                        return err("invalid list length");
                    };
                    dims.push(n);
                }
                allocate_dimensional_list(&dims)?
            }
            "string" => return Ok(json!(vm.flat(&self.session.unpack(vm, &a[0])?).as_ref())),
            "length" => {
                let v = self.session.unpack(vm, &a[0])?;
                let name = if vm.compat.byte_string_indices {
                    "length"
                } else {
                    "length_char"
                };
                vm.global_text(&mut Frame::new(Value::Null, usr.clone()), name, &[v])?
                    .unwrap_or(Value::Null)
            }
            "items" => {
                let list = self.session.unpack(vm, &a[0])?;
                let Value::List(l) = &list else {
                    return err("expected BYONDAPI list");
                };
                let borrow = l.borrow();
                if a[2].as_bool() == Some(true)
                    && a[1].as_bool() == Some(false)
                    && !borrow.has_index_hooks()
                    && borrow.items.len() >= 64
                {
                    let mut bytes = Vec::with_capacity(borrow.items.len() * 4);
                    for v in &borrow.items {
                        let Value::Num(n) = v else { break };
                        bytes.extend_from_slice(&n.to_le_bytes());
                    }
                    if bytes.len() / 4 == borrow.items.len() {
                        return Ok(
                            json!({"count":borrow.items.len(),"f32le":crate::natives::base64(&bytes)}),
                        );
                    }
                }
                drop(borrow);
                let items = vm.list_items_vec(l);
                let assoc = a[1].as_bool() == Some(true);
                let count = items.len() * if assoc { 2 } else { 1 };
                if a[3].as_u64().is_some_and(|cap| cap < count as u64) {
                    return Ok(json!({"count": count}));
                }
                let mut out = Vec::with_capacity(count);
                for item in items {
                    out.push(self.pack_result(vm, &item, persistent));
                    if assoc {
                        let assoc = l
                            .borrow()
                            .assoc
                            .get(&item.key())
                            .cloned()
                            .unwrap_or(Value::Null);
                        out.push(self.pack_result(vm, &assoc, persistent));
                    }
                }
                return Ok(Json::Array(out));
            }
            "remove" => {
                let removed = Rc::new(Cell::new(0u32));
                let removed_task = removed.clone();
                let session = self.session.clone();
                run_dm_callback(
                    vm,
                    move |vm| {
                        session
                            .dm_remove(vm, &request[2], Some(&removed_task))
                            .map(|n| Value::Num(n as f32))
                    },
                    |_| Value::Num(0.0),
                )?;
                if self.session.host.borrow().is_none() {
                    return err("extension worker disconnected during callback");
                }
                return Ok(json!(removed.get()));
            }
            // These operations can run arbitrary DM, including through list
            // hooks, variable initializers, client transfers or constructors.
            "get" | "set" | "index" | "store" | "replace" | "call" | "global" | "new"
            | "new_arglist" | "deref" | "set_pointer" => {
                let on_sleep: fn(&Frame) -> Value = match op {
                    "new" | "new_arglist" => |f| f.src.clone(),
                    "set" | "store" | "replace" | "set_pointer" => |_| Value::Null,
                    _ => |f| f.dot.clone(),
                };
                let session = self.session.clone();
                let usr = usr.clone();
                run_dm_callback(
                    vm,
                    move |vm| session.dm_operation(vm, usr, request),
                    on_sleep,
                )
                .and_then(|v| {
                    if self.session.host.borrow().is_none() {
                        return err("extension worker disconnected during callback");
                    }
                    Ok(v)
                })?
            }
            "equiv" => {
                return Ok(json!(self
                    .session
                    .unpack(vm, &a[0])?
                    .dm_eq(&self.session.unpack(vm, &a[1])?)))
            }
            "valid" => {
                if a[0][0].as_u64() == Some(WAITING_PROC) {
                    return Ok(json!(a[0][1]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .is_some_and(|id| self
                            .session
                            .waiting
                            .borrow()
                            .get(&id)
                            .is_some_and(Option::is_none))));
                }
                return Ok(json!(!matches!(
                    self.session.unpack(vm, &a[0])?,
                    Value::Null
                )));
            }
            "istype" => {
                return Ok(json!(self
                    .session
                    .unpack(vm, &a[0])?
                    .as_ref()
                    .is_some_and(|id| vm.is_subtype_path(id, text(1)))))
            }
            "refcount" => {
                return Ok(json!(self
                    .session
                    .unpack(vm, &a[0])?
                    .as_ref()
                    .map_or(0, |id| vm.reference_count(id))))
            }
            "retain" | "release" => {
                let v = if matches!(a[0][0].as_u64(), Some(1..=5 | 13 | 33 | 58)) {
                    // An explicit DM del can precede the extension releasing its handle.
                    Value::Ref(ObjId(a[0][1].as_u64().unwrap_or_default() as u32))
                } else {
                    self.session.unpack(vm, &a[0])?
                };
                let key = v.key();
                if op == "retain" {
                    if v.as_ref().is_none_or(|id| vm.obj(id).is_some()) {
                        if let Some(id) = v.as_ref() {
                            self.session.record_seen_ref(vm, id);
                        }
                        self.session.retain(vm, &v);
                    }
                } else {
                    let mut pins = self.session.pinned.borrow_mut();
                    if let Some((_, n)) = pins.get_mut(&key) {
                        *n -= 1;
                        if *n == 0 {
                            pins.remove(&key);
                            let mut h = self.session.handles.borrow_mut();
                            if let Some(id) = h.ids.get(&key).copied() {
                                h.candidates.push(id);
                            }
                        }
                        vm.gc_release(&v);
                    }
                }
                Value::Null
            }
            _ => return err(format!("unsupported BYONDAPI callback: {op}")),
        };
        Ok(self.pack_result(vm, &v, persistent))
    }
}

impl Vm {
    fn close_extension(&mut self, library: &Path, session: &Rc<Session>, reason: String) {
        // A nested call may already have closed this session. Its outer call
        // must never close a replacement worker or count the same failure twice.
        let sessions = &mut self.ext.byond_api.sessions;
        if !sessions
            .get(library)
            .is_some_and(|s| Rc::ptr_eq(s, session))
        {
            return;
        }
        sessions.remove(library);
        session.host.borrow_mut().take();
        session.handles.take();
        session.seen_refs.take();
        for (_, (v, count)) in session.pinned.take() {
            for _ in 0..count {
                self.gc_release(&v);
            }
        }
        for v in session.waiting.take().into_values().flatten() {
            self.gc_release(&v);
        }
        self.ext.byond_api.invalidate_resolved_library(library);
        self.ext
            .byond_api
            .failed(library, reason, Some(session.opened));
    }

    fn extension_session(&mut self, library: &Path, host: &Path) -> RtResult<Rc<Session>> {
        let ext = &mut self.ext.byond_api;
        if let Some(session) = ext.sessions.get(library) {
            return Ok(session.clone());
        }
        if let Some(retry) = ext
            .retries
            .get(library)
            .filter(|r| Instant::now() < r.after)
        {
            return err(format!(
                "{}: extension worker restart delayed: {}",
                library.display(),
                retry.reason
            ));
        }
        let host = match Host::open(host, library) {
            Ok(host) => host,
            Err(reason) => {
                ext.failed(library, reason.clone(), None);
                return err(format!("{}: {reason}", library.display()));
            }
        };
        let session = Rc::new(Session::new(host));
        ext.sessions.insert(library.to_owned(), session.clone());

        #[cfg(any(target_os = "linux", windows))]
        {
            let weak = Rc::downgrade(&session);
            let library = library.to_owned();
            self.run_task(move |vm| {
                // There is no pipe traffic while idle. A worker thread signals
                // readiness, and the VM services it on a scheduler turn.
                while vm.sleep_task(0.0) {
                    let Some(session) = weak.upgrade().filter(|s| s.host.borrow().is_some()) else {
                        break;
                    };
                    if session.in_call.get() {
                        continue;
                    }
                    if session.wake.replace(false)
                        || session.host.borrow().as_ref().is_some_and(Host::ready)
                    {
                        // The exchange handles worker failure and cleans its roots.
                        let _ = vm.extension_exchange(
                            &library,
                            &session,
                            "poll",
                            "",
                            &[],
                            &Value::Null,
                            None,
                        );
                    }
                }
                Ok(Value::Null)
            });
        }
        Ok(session)
    }

    fn extension_exchange(
        &mut self,
        library: &Path,
        session: &Rc<Session>,
        mode: &str,
        symbol: &str,
        args: &[Value],
        usr: &Value,
        waiter: Option<u32>,
    ) -> RtResult<Option<Value>> {
        let mut call = Call {
            session,
            nested: session.in_call.replace(true),
        };
        let _roots = TemporaryRoots::new(self);
        for v in args.iter().chain([usr]) {
            self.gc_push_expression_root(v.clone());
        }
        let mut msg = match mode {
            "poll" | "capabilities" => json!([mode, ""]),
            "classic" => json!([
                mode,
                symbol,
                args.iter()
                    .map(|arg| classic_arg(arg).to_string())
                    .collect::<Vec<_>>()
            ]),
            _ => {
                let packed: Vec<_> = args.iter().map(|v| call.pack(self, v)).collect();
                json!([
                    mode,
                    symbol,
                    packed,
                    waiter.map(|id| [WAITING_PROC, u64::from(id)])
                ])
            }
        };
        let reason = loop {
            let next = {
                let mut host = session.host.borrow_mut();
                let Some(host) = host.as_mut() else {
                    return err(format!(
                        "{}: extension worker disconnected",
                        library.display()
                    ));
                };
                let result = host.send(&msg);
                result.and_then(|()| loop {
                    let reply = host.receive()?;
                    if reply[0].as_str() != Some("wake") {
                        break Ok(reply);
                    }
                    session.wake.set(true);
                })
            };
            let r = match next {
                Ok(r) => r,
                Err(e) => break format!("extension worker disconnected: {e}"),
            };
            match r[0].as_str() {
                Some("result") if mode != "poll" => match session.unpack(self, &r[1]) {
                    Ok(v) => return Ok(Some(v)),
                    Err(e) => break e.msg,
                },
                Some("idle") if mode == "poll" => return Ok(Some(Value::Null)),
                Some("capabilities") if mode == "capabilities" && r[1] == 1 => {
                    return Ok(Some(Value::Null))
                }
                Some("missing") if mode != "poll" => return Ok(None),
                Some("error") if mode != "poll" => {
                    // Older BYONDAPI workers signaled missing exports as an error.
                    let message = r[1].as_str().unwrap_or_default();
                    if mode == "capabilities" || message == format!("undefined symbol: {symbol}") {
                        return Ok(None);
                    }
                    return err(format!("{}: {message}", library.display()));
                }
                Some("fatal") => break format!("extension worker failed: {}", r[1]),
                Some("callback") => {
                    let op = r[1].as_str().unwrap_or_default().to_owned();
                    msg = match call.callback(self, usr, r) {
                        Ok(v) => json!(["return", v]),
                        Err(e) => {
                            self.audit_extension(&library.to_string_lossy(), &op, "call_failed");
                            json!(["error", e.msg])
                        }
                    };
                }
                _ => break "invalid BYONDAPI worker message".into(),
            }
        };
        self.close_extension(library, session, reason.clone());
        err(format!("{}: {reason}", library.display()))
    }

    pub fn byond_api_call(
        &mut self,
        library: &str,
        symbol: &str,
        args: &[Value],
        usr: Value,
        execute: bool,
    ) -> RtResult<Option<Value>> {
        let explicit = crate::settings::env_var_os("DMRUN_EXTENSION_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let dir = if let Some(dir) = explicit.as_deref() {
            ExtensionDir::Path(dir)
        } else if crate::settings::env_var_os("DMRUN_EXTENSION_GAME_DIR").as_deref()
            == Some("1".as_ref())
        {
            ExtensionDir::GameDir
        } else {
            ExtensionDir::None
        };
        self.byond_api_call_in_dir(dir, library, symbol, args, usr, execute)
    }

    fn byond_api_call_in_dir(
        &mut self,
        dir: ExtensionDir<'_>,
        library: &str,
        symbol: &str,
        args: &[Value],
        usr: Value,
        execute: bool,
    ) -> RtResult<Option<Value>> {
        let abi = Abi::parse(symbol);
        let valid_symbol = !abi.name().is_empty() && !abi.name().contains('\0');

        // Fast path: already-resolved library in cache avoids library_paths()
        // allocation, canonicalize()/is_file() syscalls, and host discovery.
        let cached_path = if valid_symbol {
            let dir_ref = match dir {
                ExtensionDir::None => None,
                ExtensionDir::GameDir => Some(self.rsc_root.as_path()),
                ExtensionDir::Path(p) => Some(p),
            };
            if let Some(dir_ref) = dir_ref {
                if let Some(cached) = self.ext.byond_api.cached_library_path(dir_ref, library) {
                    if let Some(session) = self.ext.byond_api.sessions.get(cached) {
                        if execute && is_clear_ref_userdata(abi) {
                            if let [Value::Ref(id)] = args {
                                if !session.seen_refs.borrow().contains(&id.0) {
                                    return Ok(Some(Value::Null));
                                }
                            }
                        }
                        let session = session.clone();
                        let path = cached.to_owned();
                        return self.invoke_extension(&path, &session, abi, args, &usr, execute);
                    }
                    if execute && is_clear_ref_userdata(abi) && matches!(args, [Value::Ref(_)]) {
                        #[cfg(target_os = "linux")]
                        let has_native = self.ext.byond_api.native.contains_key(cached);
                        #[cfg(not(target_os = "linux"))]
                        let has_native = false;
                        if !has_native {
                            return Ok(Some(Value::Null));
                        }
                    }
                    Some(cached.to_owned())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Discover workers only if this call needs one. Keep the results local so
        // the next call still observes changes to the executable directory.
        let executable = LazyCell::new(|| std::env::current_exe().ok());
        let host32 = LazyCell::new(|| configured_host(Architecture::I686, executable.as_deref()));
        let host64 = LazyCell::new(|| configured_host(Architecture::Host, executable.as_deref()));

        let (path, clear_userdata) = if let Some(path) = cached_path {
            let clear_userdata = is_clear_ref_userdata(abi)
                && library_paths(library).is_some_and(|paths| is_dreamluau_library(&paths));
            (path, clear_userdata)
        } else {
            let Some(paths) = library_paths(library) else {
                return err(format!("{library}: invalid extension path"));
            };
            if !valid_symbol {
                return err(format!("{library}: invalid extension symbol"));
            }
            let clear_userdata = is_clear_ref_userdata(abi) && is_dreamluau_library(&paths);
            let resolved = match dir {
                ExtensionDir::None => return Ok(clear_userdata.then_some(Value::Null)),
                ExtensionDir::GameDir => self.ext.byond_api.resolve_library_cached(
                    self.rsc_root.as_path(),
                    library,
                    &paths,
                ),
                ExtensionDir::Path(dir) => {
                    self.ext.byond_api.resolve_library_cached(dir, library, &paths)
                }
            };
            match resolved {
                Ok(Some(path)) => (path, clear_userdata),
                Ok(None) => {
                    return Ok(
                        (clear_userdata && host32.is_none() && host64.is_none())
                            .then_some(Value::Null),
                    );
                }
                Err(error) => {
                    if clear_userdata && host32.is_none() && host64.is_none() {
                        return Ok(Some(Value::Null));
                    }
                    return err(format!("{library}: {error}"));
                }
            }
        };

        if let Some(session) = self.ext.byond_api.sessions.get(&path).cloned() {
            return self.invoke_extension(&path, &session, abi, args, &usr, execute);
        }
        if execute && is_clear_ref_userdata(abi) && matches!(args, [Value::Ref(_)]) {
            #[cfg(target_os = "linux")]
            let has_native = self.ext.byond_api.native.contains_key(&path);
            #[cfg(not(target_os = "linux"))]
            let has_native = false;
            if !has_native {
                return Ok(Some(Value::Null));
            }
        }
        if clear_userdata && host32.is_none() && host64.is_none() {
            return Ok(Some(Value::Null));
        }
        #[cfg(target_os = "linux")]
        if let Abi::Classic(name) = abi {
            if let Some(native) = self.ext.byond_api.native.get(&path) {
                return Ok(native.call(name, args, execute));
            }
        }
        let arch = library_architecture(&path).map_err(|error| crate::interp::RtError {
            msg: format!("{library}: {error}"),
            ..Default::default()
        })?;
        let (host, variable) = match arch {
            Architecture::I686 => (host32.as_deref(), "DMRUN_EXTENSION_HOST"),
            Architecture::Host => (host64.as_deref(), "DMRUN_EXTENSION_HOST64"),
        };
        if let Some(host) = host {
            let session = self.extension_session(&path, host)?;
            return self.invoke_extension(&path, &session, abi, args, &usr, execute);
        }
        #[cfg(target_os = "linux")]
        if let (Architecture::Host, Abi::Classic(name)) = (arch, abi) {
            let native = NativeLibrary::open(&path).map_err(|error| crate::interp::RtError {
                msg: format!("{library}: {error}"),
                ..Default::default()
            })?;
            let result = native.call(name, args, execute);
            self.ext.byond_api.native.insert(path, native);
            return Ok(result);
        }
        err(format!("{library}: {variable} is unset"))
    }

    fn invoke_extension(
        &mut self,
        library: &Path,
        session: &Rc<Session>,
        abi: Abi<'_>,
        args: &[Value],
        usr: &Value,
        execute: bool,
    ) -> RtResult<Option<Value>> {
        let name = abi.name();
        if !execute {
            return self.extension_exchange(library, session, "resolve", name, args, usr, None);
        }
        let clear_ref_id = if is_clear_ref_userdata(abi) {
            if let [Value::Ref(id)] = args {
                if !session.seen_refs.borrow().contains(&id.0) {
                    return Ok(Some(Value::Null));
                }
                Some(*id)
            } else {
                None
            }
        } else {
            None
        };
        match abi {
            Abi::Classic(_) => {
                if !session.classic_supported.get() {
                    session.classic_supported.set(
                        self.extension_exchange(
                            library,
                            session,
                            "capabilities",
                            "",
                            &[],
                            usr,
                            None,
                        )?
                        .is_some(),
                    );
                    if !session.classic_supported.get() {
                        return err("extension worker needs an update for classic C-ABI calls");
                    }
                }
                let result =
                    self.extension_exchange(library, session, "classic", name, args, usr, None)?;
                if let (Some(id), Some(_)) = (clear_ref_id, &result) {
                    session.seen_refs.borrow_mut().remove(&id.0);
                }
                return Ok(result);
            }
            Abi::Byond(_) => {
                let result =
                    self.extension_exchange(library, session, "invoke", name, args, usr, None)?;
                if let (Some(id), Some(_)) = (clear_ref_id, &result) {
                    session.seen_refs.borrow_mut().remove(&id.0);
                }
                return Ok(result);
            }
            Abi::Await(_) => {}
        }

        if !cfg!(target_os = "linux") || !self.in_task() {
            return err("asynchronous BYONDAPI calls require a Linux VM task");
        }
        let id = session.next_waiter.get();
        let Some(next) = id.checked_add(1) else {
            return err("exhausted BYONDAPI waiting proc IDs");
        };
        session.next_waiter.set(next);
        session.waiting.borrow_mut().insert(id, None);
        let started = self.extension_exchange(library, session, "await", name, args, usr, Some(id));
        if !matches!(started, Ok(Some(_))) {
            if let Some(Some(v)) = session.waiting.borrow_mut().remove(&id) {
                self.gc_release(&v);
            }
            return started;
        }
        loop {
            // Even a completion from inside the native function resumes the
            // calling proc through the scheduler.
            self.sleep_task(0.0);
            let mut waiting = session.waiting.borrow_mut();
            match waiting.get(&id) {
                Some(Some(_)) => {
                    let v = waiting.remove(&id).unwrap().unwrap();
                    self.gc_release(&v);
                    return Ok(Some(v));
                }
                Some(None) => continue,
                None => {
                    return err(format!(
                        "{}: extension worker disconnected during await",
                        library.display()
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_vm() -> (tempfile::TempDir, Vm) {
        let root = tempfile::tempdir().unwrap();
        let dme = root.path().join("test.dme");
        std::fs::write(
            &dme,
            concat!(
                "/world\n    maxx = 3\n    maxy = 3\n    maxz = 2\n",
                "/obj/probe\n    var/mark\n    New(loc, a, b)\n        mark = a * 10 + b\n"
            ),
        )
        .unwrap();
        let (ctx, tree, _) = crate::load(&dme, false, None).unwrap();
        let mut vm = Vm::new(ctx, tree, root.path().into(), Default::default());
        vm.boot(&[]).unwrap();
        (root, vm)
    }

    #[test]
    fn typed_callbacks_use_dm_pointer_targets_and_remove_nested_lists_as_items() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let nested = Value::list(vec![Value::Num(17.0)]);
        let Value::List(items) = Value::list(vec![
            nested.clone(),
            Value::Num(17.0),
            Value::Num(6.0),
            nested.clone(),
        ]) else {
            unreachable!()
        };
        let ptr = Value::Pointer(Rc::new(crate::interp::PointerTarget {
            place: Place::ListIdx(items.clone(), Value::Num(3.0)),
            frame: 0,
        }));
        let pointer = call.pack(&vm, &ptr);
        let list = call.pack(&vm, &Value::List(items.clone()));
        let child = call.pack(&vm, &nested);
        let number = call.pack(&vm, &Value::Num(42.0));
        let mut dm =
            |op, args| session.dm_operation(&mut vm, Value::Null, json!(["callback", op, args]));
        assert_eq!(dm("deref", json!([pointer])).unwrap().as_num(), Some(6.0));
        dm("set_pointer", json!([pointer, number])).unwrap();
        assert_eq!(
            dm("remove", json!([list, [child, number]]))
                .unwrap()
                .as_num(),
            Some(2.0)
        );
        assert!(matches!(
            vm.list_items_vec(&items).as_slice(),
            [Value::List(_), Value::Num(17.0)]
        ));
    }

    #[test]
    fn typed_callbacks_expand_constructor_arguments_and_distinguish_locate_scopes() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let ty = call.pack(&vm, &Value::Path(vm.find_type("/obj/probe").unwrap()));
        let turf = Value::Ref(*vm.grid.get(&(2, 2, 1)).unwrap());
        let params = Value::list(vec![turf.clone()]);
        let Value::List(l) = &params else {
            unreachable!()
        };
        for (key, n) in [("b", 2.0), ("a", 4.0)] {
            l.borrow_mut()
                .put_plain_assoc(&Value::str(key), Value::Num(n), || {});
        }
        let args = call.pack(&vm, &params);
        let obj = session
            .dm_operation(
                &mut vm,
                Value::Null,
                json!(["callback", "new_arglist", [ty, args]]),
            )
            .unwrap();
        assert!(vm.get_var(&obj, "loc").unwrap().dm_eq(&turf));
        assert_eq!(vm.get_var(&obj, "mark").unwrap().as_num(), Some(42.0));
        let expected = call.pack(&vm, &obj);
        vm.compat.byte_string_indices = true;
        let mut cb = |op, args| call.callback(&mut vm, &Value::Null, json!(["callback", op, args]));
        assert_eq!(cb("locate_in", json!([ty, null])).unwrap(), expected);
        assert_eq!(cb("locate_in", json!([ty, args])).unwrap(), json!([0, 0]));
        assert!(cb("dimlist", json!([[-1]])).is_err());
        assert!(cb("dimlist", json!([vec![1; 256]])).is_err());
        assert_eq!(
            cb("length", json!([[6, "éΩ"]])).unwrap(),
            json!([42, 4f32.to_bits()])
        );
        let grid = cb("dimlist", json!([[2, 3]])).unwrap();
        let Value::List(rows) = session.unpack(&vm, &grid).unwrap() else {
            panic!()
        };
        assert_eq!(vm.list_len(&rows), 2);
        let row = |i: usize| vm.list_items_vec(&rows)[i].clone();
        assert!(!row(0).list_eq(&row(1)));
        let Value::List(cells) = row(1) else { panic!() };
        assert_eq!(vm.list_len(&cells), 3);
    }

    #[test]
    fn alist_remove_handles_nested_lists_and_ignores_pruned_dead_refs() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let nested = Value::list(vec![Value::Num(17.0)]);
        let keep = Value::str("keep");
        let Value::List(alist) = Value::list(vec![]) else {
            unreachable!()
        };
        {
            let mut lm = alist.borrow_mut();
            lm.alist = true;
            lm.items.push(nested.clone());
            lm.assoc.insert(nested.key(), Value::Num(99.0));
            lm.items.push(keep.clone());
            lm.assoc.insert(keep.key(), Value::Num(5.0));
        }
        let packed_alist = call.pack(&vm, &Value::List(alist.clone()));
        let packed_nested = call.pack(&vm, &nested);
        assert_eq!(
            session
                .dm_operation(
                    &mut vm,
                    Value::Null,
                    json!(["callback", "remove", [packed_alist, [packed_nested]]]),
                )
                .unwrap()
                .as_num(),
            Some(1.0)
        );
        assert_eq!(alist.borrow().items.len(), 1);
        assert!(alist.borrow().items[0].dm_eq(&keep));
        assert!(alist.borrow().assoc.get(&nested.key()).is_none());

        // Inject a dead ObjId key into the /alist and verify removing an absent
        // item prunes the dead ref without miscounting it as a removal.
        let dead_id = ObjId(999_999);
        assert!(vm.obj(dead_id).is_none());
        alist.borrow_mut().items.push(Value::Ref(dead_id));
        assert_eq!(alist.borrow().items.len(), 2);
        let absent = call.pack(&vm, &Value::Num(123.0));
        assert_eq!(
            session
                .dm_operation(
                    &mut vm,
                    Value::Null,
                    json!(["callback", "remove", [packed_alist, [absent]]]),
                )
                .unwrap()
                .as_num(),
            Some(0.0)
        );
        assert_eq!(alist.borrow().items.len(), 1);
        assert!(alist.borrow().items[0].dm_eq(&keep));
    }

    #[test]
    fn special_list_remove_never_fails_on_readonly_and_preserves_nested_lists() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let turf = Value::Ref(*vm.grid.get(&(2, 2, 1)).unwrap());
        let ty = vm.find_type("/obj").unwrap();
        let obj = Value::Ref(
            vm.create(ty, vec![(None, turf.clone())], Value::Null)
                .unwrap(),
        );
        let nested_with_obj = Value::list(vec![obj.clone()]);
        let world_contents = vm.get_var(&Value::Ref(vm.world), "contents").unwrap();
        let obj_vars = vm.get_var(&obj, "vars").unwrap();
        let turf_contents = vm.get_var(&turf, "contents").unwrap();

        let p_world_contents = call.pack(&vm, &world_contents);
        let p_obj_vars = call.pack(&vm, &obj_vars);
        let p_turf_contents = call.pack(&vm, &turf_contents);
        let p_obj = call.pack(&vm, &obj);
        let p_nested = call.pack(&vm, &nested_with_obj);
        let p_key = call.pack(&vm, &Value::str("name"));

        let dm = |vm: &mut Vm, args| {
            session.dm_operation(vm, Value::Null, json!(["callback", "remove", args]))
        };
        assert_eq!(
            dm(&mut vm, json!([p_world_contents, [p_obj, p_nested]]))
                .unwrap()
                .as_num(),
            Some(0.0)
        );
        assert_eq!(
            dm(&mut vm, json!([p_obj_vars, [p_key, p_nested]]))
                .unwrap()
                .as_num(),
            Some(0.0)
        );
        // Removing a nested list from turf.contents must not expand it to remove `obj`.
        assert_eq!(
            dm(&mut vm, json!([p_turf_contents, [p_nested]]))
                .unwrap()
                .as_num(),
            Some(0.0)
        );
        assert!(vm.get_var(&obj, "loc").unwrap().dm_eq(&turf));
        // Removing `obj` directly from turf.contents removes it and returns 1.
        assert_eq!(
            dm(&mut vm, json!([p_turf_contents, [p_obj]]))
                .unwrap()
                .as_num(),
            Some(1.0)
        );
        assert!(matches!(vm.get_var(&obj, "loc").unwrap(), Value::Null));
    }

    #[test]
    fn dimlist_rejects_overflowing_inner_dimensions_and_excess_rank() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let mut cb = |vm: &mut Vm, args| {
            call.callback(vm, &Value::Null, json!(["callback", "dimlist", args]))
        };
        // Inner dimension exceeding MAX_TOTAL_ELEMS must error, never return [null, null].
        assert!(cb(&mut vm, json!([[2, 100_000_000]])).is_err());
        // Cumulative total exceeding MAX_TOTAL_ELEMS even when each dimension fits must error.
        assert!(cb(&mut vm, json!([[2, 40_000_000]])).is_err());
        // More than 255 dimensions must error.
        assert!(cb(&mut vm, json!([vec![1; 256]])).is_err());
        // Empty dimensions and zero-length inner dimensions succeed cleanly.
        let empty = cb(&mut vm, json!([[]])).unwrap();
        let Value::List(empty_list) = session.unpack(&vm, &empty).unwrap() else {
            panic!()
        };
        assert_eq!(vm.list_len(&empty_list), 0);
        let zero_inner = cb(&mut vm, json!([[2, 0, 5]])).unwrap();
        let Value::List(outer) = session.unpack(&vm, &zero_inner).unwrap() else {
            panic!()
        };
        assert_eq!(vm.list_len(&outer), 2);
        for row in vm.list_items_vec(&outer) {
            let Value::List(inner) = row else { panic!() };
            assert_eq!(vm.list_len(&inner), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_callback_returns_exact_json_count() {
        let (dir, mut vm) = test_vm();
        let host = Host::open(
            &worker(dir.path(), "read -r call"),
            &dir.path().join("test.so"),
        )
        .unwrap();
        let session = Rc::new(Session::new(host));
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let nested = Value::list(vec![Value::Num(3.0)]);
        let Value::List(alist) = Value::list(vec![nested.clone()]) else {
            unreachable!()
        };
        alist.borrow_mut().alist = true;
        let p_alist = call.pack(&vm, &Value::List(alist));
        let p_nested = call.pack(&vm, &nested);
        assert_eq!(
            call.callback(
                &mut vm,
                &Value::Null,
                json!(["callback", "remove", [p_alist, [p_nested]]])
            )
            .unwrap(),
            json!(1)
        );
        assert_eq!(
            call.callback(
                &mut vm,
                &Value::Null,
                json!(["callback", "remove", [p_alist, [p_nested]]])
            )
            .unwrap(),
            json!(0)
        );
    }

    #[test]
    fn dreamluau_clear_ref_userdata_noops_when_extension_dir_unset() {
        if crate::settings::env_var_os("DMRUN_EXTENSION_DIR").is_some()
            && configured_host(Architecture::I686, std::env::current_exe().ok().as_deref())
                .is_some()
        {
            return;
        }
        let (_root, mut vm) = test_vm();
        for library in [
            "libdreamluau.so",
            "./libdreamluau.so",
            "dreamluau.dll",
            "./dreamluau.dll",
        ] {
            assert!(
                matches!(
                    vm.byond_api_call(
                        library,
                        "byond:clear_ref_userdata",
                        &[Value::Null],
                        Value::Null,
                        true
                    ),
                    Ok(Some(Value::Null))
                ),
                "{library}"
            );
        }
        assert!(vm
            .byond_api_call(
                "plugins/libdreamluau.so",
                "byond:clear_ref_userdata",
                &[Value::Null],
                Value::Null,
                true
            )
            .unwrap()
            .is_none());
        assert!(vm
            .byond_api_call("libdreamluau.so", "byond:new_state", &[], Value::Null, true)
            .unwrap()
            .is_none());
    }

    #[test]
    fn normalizes_windows_verbatim_library_paths() {
        // The fourth byte of a drive path may be part of a multibyte character.
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Игры\mods\example.dll"),
            r"C:\Игры\mods\example.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\сервер\мир\example.dll"),
            r"\\сервер\мир\example.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\game\ext\dreamluau.dll"),
            r"C:\game\ext\dreamluau.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\c:\game\ext\dreamluau.dll"),
            r"c:\game\ext\dreamluau.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\dreamluau.dll"),
            r"\\server\share\dreamluau.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\unc\server\share\dreamluau.dll"),
            r"\\server\share\dreamluau.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"C:\game\ext\dreamluau.dll"),
            r"C:\game\ext\dreamluau.dll"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\Volume{1234}\dreamluau.dll"),
            r"\\?\Volume{1234}\dreamluau.dll"
        );
        let exact_259 = format!(r"\\?\C:\{}.dll", "a".repeat(252));
        assert_eq!(exact_259.len() - 4, 259);
        assert_eq!(strip_windows_verbatim_str(&exact_259), &exact_259[4..]);
        let long_drive = format!(r"\\?\C:\{}.dll", "a".repeat(253));
        assert_eq!(long_drive.len() - 4, 260);
        assert_eq!(strip_windows_verbatim_str(&long_drive), long_drive);
        let long_unc = format!(r"\\?\UNC\srv\sh\{}.dll", "a".repeat(250));
        assert_eq!(strip_windows_verbatim_str(&long_unc), long_unc);
    }

    #[test]
    fn windows_library_name_mapping_handles_so_prefixes_and_empty_stems() {
        let expected = vec![PathBuf::from("plugins/example.dll")];
        for name in [
            "plugins/example",
            "plugins/example.dll",
            "plugins/example.so",
        ] {
            assert_eq!(library_paths_for(name, true).unwrap(), expected, "{name}");
        }
        let plain = PathBuf::from("plugins/example.dll");
        let prefixed = PathBuf::from("plugins/libexample.dll");
        assert_eq!(
            library_paths_for("plugins/libexample.so", true).unwrap(),
            [plain.clone(), prefixed.clone()]
        );
        assert_eq!(
            library_paths_for("plugins/libexample", true).unwrap(),
            [prefixed, plain]
        );
        assert_eq!(
            library_paths_for("plugins/libexample.so", false).unwrap(),
            [PathBuf::from("plugins/libexample.so")]
        );
        assert!(library_paths_for("lib.so", true).is_none());
        assert!(library_paths_for("plugins/lib.so", true).is_none());
        assert!(library_paths_for("example.DLL", true).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_library_names_resolve_under_the_operator_root() {
        let expected = vec![PathBuf::from("plugins/example.dll")];
        for name in [
            "plugins/example",
            "plugins/example.dll",
            "plugins/example.so",
        ] {
            assert_eq!(library_paths(name).unwrap(), expected);
        }
        assert!(library_paths("lib.so").is_none());
        assert!(library_paths("example.DLL").is_some());
        for name in [
            "../bad.dll",
            "/bad.dll",
            "C:/bad.dll",
            "file:stream.dll",
            "bad.exe",
        ] {
            assert!(library_paths(name).is_none(), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_lib_prefix_fallback_preserves_explicit_names_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        std::fs::create_dir(&plugins).unwrap();
        let lookup = |name| resolve_library(dir.path(), &library_paths(name).unwrap()).unwrap();
        let plain = plugins.join("example.dll");
        let prefixed = plugins.join("libexample.dll");

        std::fs::write(dir.path().join("example.dll"), []).unwrap();
        assert_eq!(lookup("plugins/libexample"), None);
        std::fs::write(&plain, []).unwrap();
        let plain = plain.canonicalize().unwrap();
        assert_eq!(lookup("plugins/libexample"), Some(plain.clone()));
        assert_eq!(lookup("plugins/libexample.dll"), None);
        std::fs::write(&prefixed, []).unwrap();
        let prefixed = prefixed.canonicalize().unwrap();
        assert_eq!(lookup("plugins/libexample"), Some(prefixed.clone()));
        assert_eq!(lookup("plugins/libexample.so"), Some(plain.clone()));
        std::fs::remove_file(plain).unwrap();
        assert_eq!(lookup("plugins/libexample.so"), Some(prefixed));
        assert_eq!(lookup("plugins/example.dll"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_worker_selection_requires_a_dll_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.dll");
        let mut header = [0u8; 120];
        header[..2].copy_from_slice(b"MZ");
        header[60] = 96;
        header[96..100].copy_from_slice(b"PE\0\0");
        header[100..102].copy_from_slice(&0x014cu16.to_le_bytes());
        std::fs::write(&path, header).unwrap();
        assert!(library_architecture(&path).is_err());
        header[119] = 0x20;
        std::fs::write(&path, header).unwrap();
        assert!(matches!(
            library_architecture(&path),
            Ok(Architecture::I686)
        ));
        header[100..102].fill(0);
        std::fs::write(&path, header).unwrap();
        assert!(library_architecture(&path).is_err());
        std::fs::write(&path, &header[..63]).unwrap();
        assert!(library_architecture(&path).is_err());
    }

    #[test]
    fn discovers_host_beside_executable_and_honors_override() {
        let root = tempfile::tempdir().unwrap();
        let dmrun = root.path().join("dmrun");
        let sibling = root.path().join(format!(
            "dmrun-byondapi-host{}",
            std::env::consts::EXE_SUFFIX
        ));
        let explicit = root.path().join("custom");
        let names = ["dmrun-byondapi-host", "dmrun-extension-host"];
        assert!(find_host(None, Some(&dmrun), &names).is_none());
        std::fs::write(&sibling, "").unwrap();
        assert_eq!(find_host(None, Some(&dmrun), &names), Some(sibling.clone()));
        assert_eq!(
            find_host(Some(PathBuf::new()), Some(&dmrun), &names),
            Some(sibling)
        );
        assert_eq!(
            find_host(Some(explicit.clone()), Some(&dmrun), &names),
            Some(explicit)
        );
    }

    #[cfg(unix)]
    fn worker(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let (draft, path) = (dir.join("host.draft"), dir.join("host"));
        std::fs::write(&draft, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Linux refuses to start a file while a process forked by another test still has it open for writing.
        let _ = std::fs::remove_file(&path);
        assert!(Command::new("cp").arg(&draft).arg(&path).status().unwrap().success());
        path
    }

    #[cfg(unix)]
    #[test]
    fn crashes_release_retained_and_pending_refs_and_respawn_with_backoff() {
        let (dir, mut vm) = test_vm();
        let lib = dir.path().join("test.so");
        let path = worker(
            dir.path(),
            r#"
printf '+\n' >> "$1.attempts"
read -r call
case "$call" in
  *'"crash"'*) ;;
  *) printf '%s\n' '["error","unknown symbol"]'; read -r call ;;
esac
printf '%s\n' '["callback","retain",[[33,9999]]]'
read -r reply
exit 17
"#,
        );
        let first = vm.extension_session(&lib, &path).unwrap();
        let ty = vm.find_type("/datum").unwrap();
        let id = vm.instantiate(ty).unwrap();
        let value = Value::Ref(id);
        let baseline = vm.reference_count(id);
        first.retain(&mut vm, &value);
        first.retain(&mut vm, &value);
        let mut call = Call {
            session: &first,
            nested: true,
        };
        let list = Value::list(vec![value.clone()]);
        let handle = call.pack(&vm, &list);
        first.retain(&mut vm, &list);
        first.waiting.borrow_mut().insert(4, None);
        assert_eq!(
            call.callback(
                &mut vm,
                &Value::Null,
                json!(["callback", "complete", [[WAITING_PROC, 4], handle]])
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(vm.reference_count(id), baseline + 3);
        drop(call);

        let error = vm
            .invoke_extension(&lib, &first, Abi::Byond("missing"), &[], &Value::Null, true)
            .unwrap_err();
        assert!(error.msg.contains("unknown symbol"));
        assert!(vm.ext.byond_api.sessions.contains_key(&lib));
        let error = vm
            .invoke_extension(&lib, &first, Abi::Byond("crash"), &[], &Value::Null, true)
            .unwrap_err();
        assert!(error.msg.contains("disconnected"));
        assert!(!vm.ext.byond_api.sessions.contains_key(&lib));
        assert!(first.host.borrow().is_none());
        assert!(first.handles.borrow().values.is_empty());
        assert!(first.pinned.borrow().is_empty());
        assert!(first.waiting.borrow().is_empty());
        assert_eq!(vm.reference_count(id), baseline);

        let second = vm.extension_session(&lib, &path).unwrap();
        assert!(!Rc::ptr_eq(&first, &second));
        vm.close_extension(&lib, &first, "old nested call".into());
        assert!(Rc::ptr_eq(&second, &vm.ext.byond_api.sessions[&lib]));
        assert!(vm
            .invoke_extension(&lib, &second, Abi::Byond("crash"), &[], &Value::Null, true)
            .is_err());
        for _ in 0..8 {
            assert!(vm
                .extension_session(&lib, &path)
                .err()
                .unwrap()
                .msg
                .contains("restart delayed"));
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("test.so.attempts")).unwrap(),
            "+\n+\n"
        );

        vm.ext.byond_api.retries.get_mut(&lib).unwrap().after = Instant::now();
        worker(
            dir.path(),
            "read -r call\nprintf '%s\\n' '[\"result\",[42,1109917696]]'\nread -r call",
        );
        let recovered = vm.extension_session(&lib, &path).unwrap();
        let answer = vm
            .invoke_extension(
                &lib,
                &recovered,
                Abi::Byond("after"),
                &[],
                &Value::Null,
                true,
            )
            .unwrap();
        assert_eq!(answer.unwrap().as_num(), Some(42.0));
    }

    #[cfg(unix)]
    #[test]
    fn spatial_callbacks_use_stock_pixel_coordinates_and_block_order() {
        let (dir, mut vm) = test_vm();
        let host = Host::open(
            &worker(dir.path(), "read -r call"),
            &dir.path().join("test.so"),
        )
        .unwrap();
        let session = Rc::new(Session::new(host));
        let mut call = Call {
            session: &session,
            nested: false,
        };
        let turf = *vm.grid.get(&(2, 2, 2)).unwrap();
        let ty = vm.find_type("/obj").unwrap();
        let movable = Value::Ref(
            vm.create(ty, vec![(None, Value::Ref(turf))], Value::Null)
                .unwrap(),
        );
        for (name, number) in [("bound_x", 3.0), ("step_x", 2.0), ("bound_width", 13.0)] {
            vm.set_var(&movable, name, Value::Num(number)).unwrap();
        }
        let atom = call.pack(&vm, &movable);
        let mut callback =
            |op, args| call.callback(&mut vm, &Value::Null, json!(["callback", op, args]));
        assert_eq!(
            callback("pixloc", json!([atom])).unwrap(),
            json!([35f32.to_bits(), 33f32.to_bits(), 2])
        );
        assert_eq!(
            callback("bound_pixloc", json!([atom, 0])).unwrap(),
            json!([44.5f32.to_bits(), 49f32.to_bits(), 2])
        );
        assert!(callback("pixloc", json!([[0, 0]])).is_err());
        assert_eq!(
            callback("block", json!([2, 2, 2, 1, 1, 1, 7])).unwrap(),
            json!({"count": 8})
        );
        let block = callback("block", json!([2, 2, 2, 1, 1, 1, 8])).unwrap();
        let coords = [
            (1, 1, 1),
            (2, 1, 1),
            (1, 2, 1),
            (2, 2, 1),
            (1, 1, 2),
            (2, 1, 2),
            (1, 2, 2),
            (2, 2, 2),
        ];
        assert_eq!(
            block,
            json!({"count": 8, "items": coords.map(|xyz| [1, vm.grid.get(&xyz).unwrap().0])})
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn await_completes_once_through_the_scheduler() {
        let (dir, mut vm) = test_vm();
        let lib = dir.path().join("test.so");
        let host = worker(
            dir.path(),
            r#"
read -r call
case "$call" in *'"await","work"'*) ;; *) exit 1 ;; esac
printf '%s\n' '["result",[0,0]]' '["wake"]'
read -r poll
printf '%s\n' '["callback","complete",[[88,0],[42,1109917696]],true]'
read -r reply
test "$reply" = '["return",true]'
printf '%s\n' '["callback","complete",[[88,0],[42,0]],true]'
read -r reply
test "$reply" = '["return",false]'
printf '%s\n' '["idle"]'
read -r poll
printf '%s\n' '["idle"]'
read -r remaining
"#,
        );
        let session = vm.extension_session(&lib, &host).unwrap();
        let answer = Rc::new(Cell::new(None));
        let result = answer.clone();
        let worker = session.clone();
        assert!(vm
            .run_task(move |vm| {
                let v = vm.invoke_extension(
                    &lib,
                    &worker,
                    Abi::Await("work"),
                    &[],
                    &Value::Null,
                    true,
                )?;
                result.set(v.unwrap().as_num());
                Ok(Value::Null)
            })
            .is_none());
        assert_eq!(answer.get(), None);
        for _ in 0..100 {
            vm.run_scheduler();
            if answer.get().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(answer.get(), Some(42.0));
        assert!(session.waiting.borrow().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn idle_worker_crash_resumes_pending_await_with_an_error() {
        let (dir, mut vm) = test_vm();
        let lib = dir.path().join("test.so");
        let path = worker(
            dir.path(),
            r#"
read -r call
printf '%s\n' '["result",[0,0]]'
exit 17
"#,
        );
        let session = vm.extension_session(&lib, &path).unwrap();
        let worker_path = lib.clone();
        let done = Rc::new(Cell::new(false));
        let result = done.clone();
        let worker = session.clone();
        assert!(vm
            .run_task(move |vm| {
                let error = vm
                    .invoke_extension(
                        &worker_path,
                        &worker,
                        Abi::Await("work"),
                        &[],
                        &Value::Null,
                        true,
                    )
                    .unwrap_err();
                result.set(error.msg.contains("disconnected during await"));
                Ok(Value::Null)
            })
            .is_none());
        for _ in 0..100 {
            vm.run_scheduler();
            if done.get() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(done.get());
        assert!(session.waiting.borrow().is_empty());
        assert!(!vm.ext.byond_api.sessions.contains_key(&lib));
    }

    #[test]
    fn library_path_resolution_caches_resolved_paths_and_invalidates_on_close() {
        let (dir_a, mut vm) = test_vm();
        let dir_b = tempfile::tempdir().unwrap();
        let paths = library_paths("libdreamluau.so").unwrap();
        let ty = vm.find_type("/datum").unwrap();
        let datum = vm.instantiate(ty).unwrap();

        // Missing file is not cached.
        assert_eq!(
            vm.ext
                .byond_api
                .resolve_library_cached(dir_a.path(), "libdreamluau.so", &paths)
                .unwrap(),
            None
        );

        let file_name = &paths[0];
        let lib_a = dir_a.path().join(file_name);
        std::fs::write(&lib_a, b"not-a-real-binary").unwrap();
        let canonical_a = lib_a.canonicalize().unwrap();

        // First call resolves and populates cache; unspawned clear_ref_userdata
        // returns Null without spawning a worker or inspecting the binary header.
        assert!(matches!(
            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir_a.path()),
                "libdreamluau.so",
                "byond:clear_ref_userdata",
                &[Value::Ref(datum)],
                Value::Null,
                true,
            ),
            Ok(Some(Value::Null))
        ));
        assert!(vm.ext.byond_api.sessions.is_empty());
        assert_eq!(
            vm.ext
                .byond_api
                .cached_library_path(dir_a.path(), "libdreamluau.so"),
            Some(&canonical_a)
        );

        // Remove the file from disk: a cache hit still resolves without calling
        // canonicalize()/is_file() again, while a separate directory misses.
        std::fs::remove_file(&lib_a).unwrap();
        assert_eq!(
            vm.ext
                .byond_api
                .resolve_library_cached(dir_a.path(), "libdreamluau.so", &paths)
                .unwrap(),
            Some(canonical_a.clone())
        );
        assert!(matches!(
            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir_a.path()),
                "libdreamluau.so",
                "clear_ref_userdata",
                &[Value::Ref(datum)],
                Value::Null,
                true,
            ),
            Ok(Some(Value::Null))
        ));
        assert_eq!(
            vm.ext
                .byond_api
                .resolve_library_cached(dir_b.path(), "libdreamluau.so", &paths)
                .unwrap(),
            None
        );

        // Invalidating the canonical path forces a fresh filesystem check.
        vm.ext.byond_api.invalidate_resolved_library(&canonical_a);
        assert_eq!(
            vm.ext
                .byond_api
                .resolve_library_cached(dir_a.path(), "libdreamluau.so", &paths)
                .unwrap(),
            None
        );
    }

    #[test]
    fn seen_refs_prunes_dead_objects_at_threshold() {
        let (_dir, mut vm) = test_vm();
        let session = Rc::new(Session::disconnected());
        session.seen_refs_prune_threshold.set(4);

        let ty = vm.find_type("/datum").unwrap();
        let live_a = vm.instantiate(ty).unwrap();
        let live_b = vm.instantiate(ty).unwrap();
        let dead_a = ObjId(999_991);
        let dead_b = ObjId(999_992);
        assert!(vm.obj(dead_a).is_none());
        assert!(vm.obj(dead_b).is_none());

        session.record_seen_ref(&vm, live_a);
        session.record_seen_ref(&vm, dead_a);
        session.record_seen_ref(&vm, live_b);
        assert_eq!(session.seen_refs.borrow().len(), 3);

        // Reaching threshold prunes dead IDs while retaining live ones.
        session.record_seen_ref(&vm, dead_b);
        let seen = session.seen_refs.borrow();
        assert_eq!(seen.len(), 2);
        assert!(seen.contains(&live_a.0));
        assert!(seen.contains(&live_b.0));
        assert!(!seen.contains(&dead_a.0));
        assert!(!seen.contains(&dead_b.0));
        assert_eq!(session.seen_refs_prune_threshold.get(), SEEN_REFS_PRUNE_INITIAL);
    }

    #[cfg(unix)]
    #[test]
    fn clear_ref_userdata_short_circuits_unseen_refs_and_forwards_all_exposed_refs() {
        let (dir, mut vm) = test_vm();
        let lib_file = dir.path().join("libdreamluau.so");
        std::fs::write(&lib_file, b"placeholder").unwrap();
        let lib = lib_file.canonicalize().unwrap();
        let log_file = dir.path().join("libdreamluau.so.calls");

        let ty = vm.find_type("/datum").unwrap();
        let unseen = vm.instantiate(ty).unwrap();
        let arg_ref = vm.instantiate(ty).unwrap();
        let classic_ref = vm.instantiate(ty).unwrap();
        let callback_ref = vm.instantiate(ty).unwrap();
        let unpacked_ref = vm.instantiate(ty).unwrap();
        let retained_ref = vm.instantiate(ty).unwrap();
        let block_turf = *vm.grid.get(&(1, 1, 1)).unwrap();

        // Store callback_ref on an obj var so the worker can fetch it via a "get" callback
        // without receiving callback_ref as a direct call argument.
        let holder_ty = vm.find_type("/obj/probe").unwrap();
        let holder = vm.instantiate(holder_ty).unwrap();
        vm.set_var(&Value::Ref(holder), "mark", Value::Ref(callback_ref))
            .unwrap();

        // 1. Before any session is spawned, clear_ref_userdata short-circuits without spawning.
        assert!(matches!(
            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir.path()),
                "libdreamluau.so",
                "byond:clear_ref_userdata",
                &[Value::Ref(unseen)],
                Value::Null,
                true,
            ),
            Ok(Some(Value::Null))
        ));
        assert!(vm.ext.byond_api.sessions.is_empty());

        // 2. Spawn a counting worker session that logs every received IPC request.
        let host = worker(
            dir.path(),
            &format!(
                r#"
while IFS= read -r call; do
  printf '%s\n' "$call" >> "$1.calls"
  case "$call" in
    *'["capabilities",'*)
      printf '%s\n' '["capabilities",1]'
      ;;
    *'"fetch_via_get"'*)
      printf '%s\n' '["callback","get",[[2,{holder}],"mark"],false]'
      IFS= read -r _reply
      printf '%s\n' '["result",[0,0]]'
      ;;
    *'"fetch_via_block"'*)
      printf '%s\n' '["callback","block",[1,1,1,1,1,1,1],false]'
      IFS= read -r _reply
      printf '%s\n' '["result",[0,0]]'
      ;;
    *'"synth_via_valid"'*)
      printf '%s\n' '["callback","valid",[[33,{unpacked}]],false]'
      IFS= read -r _reply
      printf '%s\n' '["result",[0,0]]'
      ;;
    *'"synth_via_retain"'*)
      printf '%s\n' '["callback","retain",[[33,{retained}]],false]'
      IFS= read -r _reply
      printf '%s\n' '["result",[0,0]]'
      ;;
    *)
      printf '%s\n' '["result",[0,0]]'
      ;;
  esac
done
"#,
                holder = holder.0,
                unpacked = unpacked_ref.0,
                retained = retained_ref.0,
            ),
        );
        let session = vm.extension_session(&lib, &host).unwrap();
        let ipc_count = || -> usize {
            std::fs::read_to_string(&log_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // 3. Unseen ref short-circuits with ZERO IPC for both byond: and unprefixed forms.
        for sym in ["byond:clear_ref_userdata", "clear_ref_userdata"] {
            assert!(matches!(
                vm.byond_api_call_in_dir(
                    ExtensionDir::Path(dir.path()),
                    "libdreamluau.so",
                    sym,
                    &[Value::Ref(unseen)],
                    Value::Null,
                    true,
                ),
                Ok(Some(Value::Null))
            ));
        }
        assert_eq!(ipc_count(), 0);

        // 4. Ref exposed via direct call arg is tracked, forwarded once, then cleared.
        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "byond:touch",
            &[Value::Ref(arg_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        assert_eq!(ipc_count(), 1);
        assert!(session.seen_refs.borrow().contains(&arg_ref.0));

        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "byond:clear_ref_userdata",
            &[Value::Ref(arg_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        assert_eq!(ipc_count(), 2);
        assert!(!session.seen_refs.borrow().contains(&arg_ref.0));

        // Second clear_ref_userdata for the same ref short-circuits with zero IPC.
        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "byond:clear_ref_userdata",
            &[Value::Ref(arg_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        assert_eq!(ipc_count(), 2);

        // 5. Unprefixed "clear_ref_userdata" also forwards for seen refs and clears them.
        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "byond:touch",
            &[Value::Ref(classic_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        let before_classic_clear = ipc_count();
        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "clear_ref_userdata",
            &[Value::Ref(classic_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        let after_classic_clear = ipc_count();
        assert!(after_classic_clear > before_classic_clear);
        assert!(!session.seen_refs.borrow().contains(&classic_ref.0));
        vm.byond_api_call_in_dir(
            ExtensionDir::Path(dir.path()),
            "libdreamluau.so",
            "clear_ref_userdata",
            &[Value::Ref(classic_ref)],
            Value::Null,
            true,
        )
        .unwrap();
        assert_eq!(ipc_count(), after_classic_clear);

        // 6. Refs exposed via callbacks ("get" pack, "block", "valid" unpack, "retain")
        // are all tracked, forwarded once, and short-circuited on subsequent clears.
        for (trigger, exposed) in [
            ("byond:fetch_via_get", callback_ref),
            ("byond:fetch_via_block", block_turf),
            ("byond:synth_via_valid", unpacked_ref),
            ("byond:synth_via_retain", retained_ref),
        ] {
            assert!(!session.seen_refs.borrow().contains(&exposed.0), "{trigger}");
            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir.path()),
                "libdreamluau.so",
                trigger,
                &[],
                Value::Null,
                true,
            )
            .unwrap();
            assert!(session.seen_refs.borrow().contains(&exposed.0), "{trigger}");

            let before = ipc_count();
            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir.path()),
                "libdreamluau.so",
                "byond:clear_ref_userdata",
                &[Value::Ref(exposed)],
                Value::Null,
                true,
            )
            .unwrap();
            assert_eq!(ipc_count(), before + 1, "{trigger} first clear must forward");
            assert!(!session.seen_refs.borrow().contains(&exposed.0), "{trigger}");

            vm.byond_api_call_in_dir(
                ExtensionDir::Path(dir.path()),
                "libdreamluau.so",
                "byond:clear_ref_userdata",
                &[Value::Ref(exposed)],
                Value::Null,
                true,
            )
            .unwrap();
            assert_eq!(ipc_count(), before + 1, "{trigger} second clear must short-circuit");
        }
    }
}
