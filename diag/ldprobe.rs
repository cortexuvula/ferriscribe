//! ldprobe — Windows loader probe for a PE's static import table.
//!
//! Reproduces, in a fresh process whose application directory is the target's
//! own directory, what the Windows loader does when it maps the target:
//! resolve every statically imported DLL *by name* through the default
//! search order (LoadLibraryExW with no flags), then resolve every imported
//! name/ordinal (GetProcAddress). LoadLibraryExW failures carry the loader's
//! own error (126 = ERROR_MOD_NOT_FOUND, 127 = ERROR_PROC_NOT_FOUND, i.e. the
//! NTSTATUS 0xC0000139 the target died with). When a DLL fails to load, its
//! file is located by replaying the search order and its own imports are
//! probed recursively until the leaf with the missing export is reached.
//!
//! The probe never calls into the target and never loads the target image.
//! It also dumps the target's embedded RT_MANIFEST (loaded as a data file)
//! and the load-config DependentLoadFlags, both of which alter loader search
//! behaviour and are therefore relevant to a search-order diagnosis.
//!
//! Usage:
//!   ldprobe.exe <target.exe|target.dll> [--json <out.json>]
//!   ldprobe.exe <target.exe|target.dll> --parse-only
//!
//! Standalone: no crates; `rustc -O --edition 2021 ldprobe.rs`.
//! `--parse-only` builds and runs on any OS (PE parsing only) so the parser
//! can be cross-checked against llvm-readobj/objdump off-Windows.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::ffi::c_void;

type R<T> = Result<T, String>;

fn die(msg: &str) -> ! {
    eprintln!("ldprobe: {msg}");
    std::process::exit(2);
}

fn u16at(d: &[u8], off: usize) -> R<u16> {
    if off + 2 > d.len() {
        return Err(format!("u16 read out of bounds at {off:#x}"));
    }
    Ok(u16::from_le_bytes(d[off..off + 2].try_into().unwrap()))
}

fn u32at(d: &[u8], off: usize) -> R<u32> {
    if off + 4 > d.len() {
        return Err(format!("u32 read out of bounds at {off:#x}"));
    }
    Ok(u32::from_le_bytes(d[off..off + 4].try_into().unwrap()))
}

fn u64at(d: &[u8], off: usize) -> R<u64> {
    if off + 8 > d.len() {
        return Err(format!("u64 read out of bounds at {off:#x}"));
    }
    Ok(u64::from_le_bytes(d[off..off + 8].try_into().unwrap()))
}

// ---------------------------------------------------------------------------
// PE parsing (platform independent)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Import {
    name: Option<String>,
    ordinal: Option<u16>,
}

#[derive(Debug, Clone)]
struct DllImports {
    dll: String,
    delay: bool,
    imports: Vec<Import>,
}

#[derive(Debug)]
struct PeInfo {
    machine: u16,
    pe32plus: bool,
    subsystem: u16,
    dll_characteristics: u16,
    dependent_load_flags: Option<u16>,
    imports: Vec<DllImports>,
    delay_imports: Vec<DllImports>,
}

struct Section {
    va: u32,
    vsize: u32,
    raw_ptr: u32,
    raw_size: u32,
}

struct Pe<'a> {
    d: &'a [u8],
    sections: Vec<Section>,
    image_base: u64,
    pe32plus: bool,
}

impl<'a> Pe<'a> {
    /// Headers + section table only; `info()` reads the import directories.
    fn new(d: &'a [u8]) -> R<Pe<'a>> {
        if d.len() < 0x40 || &d[0..2] != b"MZ" {
            return Err("not an MZ image".into());
        }
        let e_lfanew = u32at(d, 0x3c)? as usize;
        if e_lfanew + 24 > d.len() || &d[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
            return Err("no PE signature".into());
        }
        let coff = e_lfanew + 4;
        let nsections = u16at(d, coff + 2)? as usize;
        let size_opt = u16at(d, coff + 16)? as usize;
        let opt = coff + 20;
        if size_opt < 0x70 || opt + size_opt > d.len() {
            return Err("bad optional header size".into());
        }
        let pe32plus = match u16at(d, opt)? {
            0x20b => true,
            0x10b => false,
            m => return Err(format!("unknown optional header magic {m:#x}")),
        };
        let image_base = if pe32plus {
            u64at(d, opt + 24)?
        } else {
            u32at(d, opt + 28)? as u64
        };

        let sec0 = opt + size_opt;
        let mut sections = Vec::with_capacity(nsections);
        for i in 0..nsections {
            let s = sec0 + i * 40;
            if s + 40 > d.len() {
                return Err("section header out of bounds".into());
            }
            sections.push(Section {
                vsize: u32at(d, s + 8)?,
                va: u32at(d, s + 12)?,
                raw_size: u32at(d, s + 16)?,
                raw_ptr: u32at(d, s + 20)?,
            });
        }
        Ok(Pe {
            d,
            sections,
            image_base,
            pe32plus,
        })
    }

    /// Import directories, subsystem, DLL characteristics, DependentLoadFlags.
    fn info(&self) -> R<PeInfo> {
        let d = self.d;
        let coff = u32at(d, 0x3c)? as usize + 4; // e_lfanew validated in new()
        let opt = coff + 20;
        let dir_count = if self.pe32plus {
            u32at(d, opt + 108)? as usize
        } else {
            u32at(d, opt + 92)? as usize
        };
        let dir_base = opt + if self.pe32plus { 112 } else { 96 };
        let dir = |idx: usize| -> Option<(u32, u32)> {
            if idx >= dir_count {
                return None;
            }
            let off = dir_base + idx * 8;
            Some((u32at(d, off).ok()?, u32at(d, off + 4).ok()?))
        };
        let imports = match dir(1) {
            Some((rva, size)) if rva != 0 && size != 0 => self.read_imports(rva, size, false)?,
            _ => Vec::new(),
        };
        let delay_imports = match dir(13) {
            Some((rva, size)) if rva != 0 && size != 0 => self.read_imports(rva, size, true)?,
            _ => Vec::new(),
        };
        // IMAGE_LOAD_CONFIG_DIRECTORY{32,64}: DependentLoadFlags sits at +70 and
        // only exists when the directory declares at least 72 bytes.
        let dependent_load_flags = match dir(10) {
            Some((rva, size)) if rva != 0 && size >= 72 => u16at(d, self.rva2off(rva)? + 70).ok(),
            _ => None,
        };
        Ok(PeInfo {
            machine: u16at(d, coff)?,
            pe32plus: self.pe32plus,
            subsystem: u16at(d, opt + 68)?,
            dll_characteristics: u16at(d, opt + 70)?,
            dependent_load_flags,
            imports,
            delay_imports,
        })
    }

    fn rva2off(&self, rva: u32) -> R<usize> {
        for s in &self.sections {
            let span = s.vsize.max(s.raw_size);
            if rva >= s.va && rva < s.va.saturating_add(span) {
                let delta = rva - s.va;
                if delta >= s.raw_size {
                    return Err(format!("rva {rva:#x} has no raw data (section va {:#x})", s.va));
                }
                return Ok((s.raw_ptr + delta) as usize);
            }
        }
        if (rva as usize) < self.d.len() && rva < 0x10000 {
            return Ok(rva as usize); // headers
        }
        Err(format!("rva {rva:#x} not in any section"))
    }

    fn cstr_at(&self, off: usize) -> R<String> {
        let start = off.min(self.d.len());
        let end = self.d[start..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| start + p)
            .unwrap_or(self.d.len());
        Ok(String::from_utf8_lossy(&self.d[start..end]).into_owned())
    }

    fn read_imports(&self, rva: u32, size: u32, delay: bool) -> R<Vec<DllImports>> {
        let desc_size = if delay { 32 } else { 20 };
        let base = self.rva2off(rva)?;
        let count = (size as usize / desc_size).max(1);
        let step = if self.pe32plus { 8 } else { 4 };
        let ordinal_bit = 1u64 << (step * 8 - 1);
        let mut out = Vec::new();
        for i in 0..count {
            let o = base + i * desc_size;
            if o + desc_size > self.d.len() {
                break;
            }
            let (name_rva, int_rva) = if delay {
                // ImgDelayDescr: grAttrs, rvaDLLName, rvahMod, rvaIAT, rvaINT, ...
                let attrs = u32at(self.d, o)?;
                let name_rva = u32at(self.d, o + 4)?;
                let int_rva = u32at(self.d, o + 16)?;
                if name_rva == 0 {
                    break;
                }
                let to_rva = |v: u32| -> u32 {
                    if attrs & 1 == 0 {
                        (v as u64).checked_sub(self.image_base).map(|x| x as u32).unwrap_or(0)
                    } else {
                        v
                    }
                };
                (to_rva(name_rva), to_rva(int_rva))
            } else {
                let oft = u32at(self.d, o)?;
                let name_rva = u32at(self.d, o + 12)?;
                let ft = u32at(self.d, o + 16)?;
                if name_rva == 0 && oft == 0 && ft == 0 {
                    break;
                }
                (name_rva, if oft != 0 { oft } else { ft })
            };
            let dll = self.cstr_at(self.rva2off(name_rva)?)?;
            let mut imports = Vec::new();
            if int_rva != 0 {
                let mut t = self.rva2off(int_rva)?;
                loop {
                    if t + step > self.d.len() {
                        break;
                    }
                    let val = if self.pe32plus {
                        u64at(self.d, t)?
                    } else {
                        u32at(self.d, t)? as u64
                    };
                    if val == 0 {
                        break;
                    }
                    if val & ordinal_bit != 0 {
                        imports.push(Import {
                            name: None,
                            ordinal: Some((val & 0xffff) as u16),
                        });
                    } else {
                        let hn = self.rva2off(val as u32)?;
                        imports.push(Import {
                            name: Some(self.cstr_at(hn + 2)?),
                            ordinal: None,
                        });
                    }
                    t += step;
                }
            }
            out.push(DllImports {
                dll,
                delay,
                imports,
            });
        }
        Ok(out)
    }
}

fn import_label(f: &Import) -> String {
    match (&f.name, f.ordinal) {
        (Some(n), _) => n.clone(),
        (None, Some(o)) => format!("#{o}"),
        (None, None) => String::from("<unnamed>"),
    }
}

fn print_pe(info: &PeInfo) {
    let n_funcs: usize = info.imports.iter().map(|d| d.imports.len()).sum();
    let n_dfuncs: usize = info.delay_imports.iter().map(|d| d.imports.len()).sum();
    println!(
        "PE machine={:#06x} pe32plus={} subsystem={} dll_characteristics={:#06x} dependent_load_flags={}",
        info.machine,
        info.pe32plus,
        info.subsystem,
        info.dll_characteristics,
        info.dependent_load_flags
            .map(|v| format!("{v:#06x}"))
            .unwrap_or_else(|| "<none>".into()),
    );
    println!(
        "static imports: {} dlls / {} functions; delay-load imports: {} dlls / {} functions (delay-loads are NOT resolved at process start)",
        info.imports.len(),
        n_funcs,
        info.delay_imports.len(),
        n_dfuncs
    );
    for d in info.imports.iter().chain(info.delay_imports.iter()) {
        let tag = if d.delay { "delay " } else { "static" };
        println!("  [{tag}] {} ({} functions)", d.dll, d.imports.len());
        for f in &d.imports {
            println!("      {}", import_label(f));
        }
    }
}

// ---------------------------------------------------------------------------
// JSON (manual, no crates)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn jesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
struct Entry {
    dll: String,
    delay: bool,
    depth: usize,
    parent: String,
    load_ok: bool,
    error: Option<u32>,
    resolved: Option<String>,
    file_found: Option<String>,
    checked: usize,
    missing: Vec<String>,
    children: Vec<Entry>,
}

#[cfg(windows)]
impl Entry {
    fn to_json(&self) -> String {
        let missing = self
            .missing
            .iter()
            .map(|m| format!("\"{}\"", jesc(m)))
            .collect::<Vec<_>>()
            .join(",");
        let children = self.children.iter().map(|c| c.to_json()).collect::<Vec<_>>().join(",");
        format!(
            "{{\"dll\":\"{}\",\"delay\":{},\"depth\":{},\"parent\":\"{}\",\"load_ok\":{},\"error\":{},\"resolved\":{},\"file_found\":{},\"checked\":{},\"missing\":[{}],\"children\":[{}]}}",
            jesc(&self.dll),
            self.delay,
            self.depth,
            jesc(&self.parent),
            self.load_ok,
            self.error.map(|e| e.to_string()).unwrap_or_else(|| "null".into()),
            self.resolved.as_ref().map(|p| format!("\"{}\"", jesc(p))).unwrap_or_else(|| "null".into()),
            self.file_found.as_ref().map(|p| format!("\"{}\"", jesc(p))).unwrap_or_else(|| "null".into()),
            self.checked,
            missing,
            children,
        )
    }
}

// ---------------------------------------------------------------------------
// Windows loader interaction
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::HashSet;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, h: *mut c_void, flags: u32) -> *mut c_void;
        fn FreeLibrary(h: *mut c_void) -> i32;
        fn GetProcAddress(h: *mut c_void, proc_: *const u8) -> *mut c_void;
        fn GetLastError() -> u32;
        fn GetModuleFileNameW(h: *mut c_void, buf: *mut u16, size: u32) -> u32;
        fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
        fn GetWindowsDirectoryW(buf: *mut u16, size: u32) -> u32;
        fn SetErrorMode(mode: u32) -> u32;
        fn FindResourceW(h: *mut c_void, name: *const u16, typ: *const u16) -> *mut c_void;
        fn LoadResource(h: *mut c_void, info: *mut c_void) -> *mut c_void;
        fn SizeofResource(h: *mut c_void, info: *mut c_void) -> u32;
        fn LockResource(data: *mut c_void) -> *mut c_void;
    }

    pub const ERROR_MOD_NOT_FOUND: u32 = 126;
    pub const ERROR_PROC_NOT_FOUND: u32 = 127;
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    const LOAD_LIBRARY_AS_DATAFILE: u32 = 0x0002;
    const LOAD_LIBRARY_AS_IMAGE_RESOURCE: u32 = 0x0020;
    const RT_MANIFEST: usize = 24;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn buf_path(fill: impl FnOnce(*mut u16, u32) -> u32) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let len = fill(buf.as_mut_ptr(), buf.len() as u32) as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        Some(String::from(String::from_utf16_lossy(&buf[..len])))
    }

    pub fn suppress_dialogs() {
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        }
    }

    pub fn system_dir() -> String {
        buf_path(|b, n| unsafe { GetSystemDirectoryW(b, n) }).unwrap_or_else(|| "C:\\Windows\\System32".into())
    }

    pub fn windows_dir() -> String {
        buf_path(|b, n| unsafe { GetWindowsDirectoryW(b, n) }).unwrap_or_else(|| "C:\\Windows".into())
    }

    pub fn error_name(e: u32) -> &'static str {
        match e {
            ERROR_MOD_NOT_FOUND => "ERROR_MOD_NOT_FOUND (a DLL in this chain was not found)",
            ERROR_PROC_NOT_FOUND => "ERROR_PROC_NOT_FOUND (an entry point in this chain was not found = STATUS_ENTRYPOINT_NOT_FOUND)",
            5 => "ERROR_ACCESS_DENIED",
            193 => "ERROR_BAD_EXE_FORMAT",
            14001 => "ERROR_SXS_CANT_GEN_ACTCTX (side-by-side configuration)",
            _ => "see WinError.h",
        }
    }

    /// Load `name` exactly as the loader would resolve a static import of the
    /// target: by name, default search order, from this process (whose
    /// application directory is the target's directory).
    pub fn load_by_name(name: &str) -> (*mut c_void, u32) {
        let w = wide(name);
        let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), 0) };
        let err = if h.is_null() { unsafe { GetLastError() } } else { 0 };
        (h, err)
    }

    pub fn module_path(h: *mut c_void) -> Option<String> {
        if h.is_null() {
            return None;
        }
        unsafe { buf_path(|b, n| GetModuleFileNameW(h, b, n)) }
    }

    /// Returns the list of imported labels that could NOT be resolved.
    pub fn missing_exports(h: *mut c_void, imports: &[Import]) -> Vec<String> {
        let mut missing = Vec::new();
        for f in imports {
            let p = match (&f.name, f.ordinal) {
                (Some(n), _) => {
                    let mut b = n.as_bytes().to_vec();
                    b.push(0);
                    unsafe { GetProcAddress(h, b.as_ptr()) }
                }
                (None, Some(o)) => unsafe { GetProcAddress(h, o as usize as *const u8) },
                (None, None) => std::ptr::null_mut(),
            };
            if p.is_null() {
                missing.push(import_label(f));
            }
        }
        missing
    }

    /// Replay the documented search order to locate the file the loader would
    /// have consulted for `name`: application dir (= probe dir = target dir),
    /// System32, Windows dir, current dir, then PATH. (KnownDLLs are always
    /// System32 and are reported as such by the loader path itself.)
    pub fn find_in_search_order(name: &str, app_dir: &Path) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = vec![app_dir.to_path_buf(), PathBuf::from(system_dir()), PathBuf::from(windows_dir())];
        if let Ok(cwd) = env::current_dir() {
            dirs.push(cwd);
        }
        if let Ok(path) = env::var("PATH") {
            for p in path.split(';') {
                if !p.is_empty() {
                    dirs.push(PathBuf::from(p));
                }
            }
        }
        for d in dirs {
            let cand = d.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        None
    }

    pub fn manifest_of(target: &Path) -> Option<(usize, String)> {
        let w = wide(&target.to_string_lossy());
        let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE) };
        if h.is_null() {
            return None;
        }
        let info = unsafe { FindResourceW(h, 1usize as *const u16, RT_MANIFEST as *const u16) };
        if info.is_null() {
            unsafe { FreeLibrary(h) };
            return None;
        }
        let size = unsafe { SizeofResource(h, info) } as usize;
        let res = unsafe { LoadResource(h, info) };
        let ptr = unsafe { LockResource(res) } as *const u8;
        let text = if ptr.is_null() || size == 0 {
            String::new()
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
            String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_string()
        };
        unsafe { FreeLibrary(h) };
        Some((size, text))
    }

    pub struct Ctx {
        pub app_dir: PathBuf,
        pub visited: HashSet<String>,
    }

    fn check_one(name: &str, imports: &[Import], delay: bool, depth: usize, parent: &str, ctx: &mut Ctx) -> Entry {
        let key = name.to_ascii_lowercase();
        let (h, err) = load_by_name(name);
        let resolved = module_path(h);
        let mut e = Entry {
            dll: name.to_string(),
            delay,
            depth,
            parent: parent.to_string(),
            load_ok: !h.is_null(),
            error: if h.is_null() { Some(err) } else { None },
            resolved: resolved.clone(),
            file_found: None,
            checked: 0,
            missing: Vec::new(),
            children: Vec::new(),
        };
        let pad = "  ".repeat(depth + 1);
        if h.is_null() {
            println!(
                "{pad}LOAD_FAIL {name} err={err} {}{}",
                error_name(err),
                resolved.as_deref().map(|r| format!(" (resolved={r})")).unwrap_or_default()
            );
            let file = find_in_search_order(name, &ctx.app_dir);
            match file {
                Some(p) => {
                    println!("{pad}  file found by search-order replay: {}", p.display());
                    e.file_found = Some(p.to_string_lossy().into_owned());
                    if !ctx.visited.insert(key) {
                        println!("{pad}  (already inspected; not recursing again)");
                        return e;
                    }
                    if depth >= 12 {
                        println!("{pad}  (depth limit reached; not recursing)");
                        return e;
                    }
                    let data = match fs::read(&p) {
                        Ok(d) => d,
                        Err(er) => {
                            println!("{pad}  cannot read {p:?}: {er}");
                            return e;
                        }
                    };
                    match PeInfo::parse(&data) {
                        Ok(info) => {
                            println!("{pad}  its own static imports ({} dlls):", info.imports.len());
                            for d in &info.imports {
                                let child = check_one(&d.dll, &d.imports, false, depth + 1, name, ctx);
                                e.children.push(child);
                            }
                        }
                        Err(er) => println!("{pad}  cannot parse PE of {p:?}: {er}"),
                    }
                }
                None => {
                    println!(
                        "{pad}  no file named {name} in the search order (app dir, System32, Windows, cwd, PATH) — API-set names resolve virtually and are never files"
                    );
                }
            }
            return e;
        }
        e.checked = imports.len();
        let missing = missing_exports(h, imports);
        println!(
            "{pad}LOADED    {name} -> {} ({} functions checked, {} missing){}",
            resolved.as_deref().unwrap_or("<path unknown>"),
            imports.len(),
            missing.len(),
            if err != 0 { format!(" lastError={err}") } else { String::new() }
        );
        for m in &missing {
            println!("{pad}  MISSING EXPORT: {name}!{m}");
        }
        e.missing = missing;
        // Keep successfully loaded modules resident: this mirrors the loader,
        // which keeps every resolved import mapped for the process lifetime.
        e
    }

    pub fn run(target: &Path, info: &PeInfo) -> Vec<Entry> {
        let app_dir = target.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        let mut ctx = Ctx {
            app_dir,
            visited: HashSet::new(),
        };
        let mut entries = Vec::new();
        println!("--- static imports (resolved by name, default search order, from this process) ---");
        for d in &info.imports {
            entries.push(check_one(&d.dll, &d.imports, false, 0, "<target>", &mut ctx));
        }
        println!("--- delay-load imports (NOT resolved at process start; probed for information only) ---");
        ctx.visited.clear();
        for d in &info.delay_imports {
            entries.push(check_one(&d.dll, &d.imports, true, 0, "<target delay-load>", &mut ctx));
        }
        entries
    }
}

impl PeInfo {
    fn parse(d: &[u8]) -> R<PeInfo> {
        Pe::new(d)?.info()
    }
}

fn usage() -> ! {
    eprintln!("usage: ldprobe <target.exe|target.dll> [--json <out.json>] [--parse-only]");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut target: Option<String> = None;
    let mut json_out: Option<String> = None;
    let mut parse_only = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                i += 1;
                json_out = args.get(i).cloned().or_else(|| usage());
            }
            "--parse-only" => parse_only = true,
            a if !a.starts_with("--") && target.is_none() => target = Some(a.to_string()),
            a => {
                eprintln!("unexpected argument {a:?}");
                usage();
            }
        }
        i += 1;
    }
    let target = target.unwrap_or_else(|| usage());
    let target_path = PathBuf::from(&target);
    #[cfg(not(windows))]
    let _ = &json_out; // only consumed by the Windows loader-probing path
    let data = match fs::read(&target_path) {
        Ok(d) => d,
        Err(e) => die(&format!("cannot read {target}: {e}")),
    };
    let info = match PeInfo::parse(&data) {
        Ok(i) => i,
        Err(e) => die(&format!("PE parse of {target}: {e}")),
    };

    println!("ldprobe 0.1 (built with rustc {})", rustc_version());
    println!("target={target} size={}", data.len());
    let cwd = env::current_dir().map(|c| c.display().to_string()).unwrap_or_default();
    println!("cwd={cwd}");
    if let Ok(exe) = env::current_exe() {
        println!("probe={}", exe.display());
        println!(
            "probe_dir_is_target_dir={}",
            exe.parent().map(|p| p == target_path.parent().unwrap_or(Path::new(""))).unwrap_or(false)
        );
    }
    print_pe(&info);

    if parse_only || !cfg!(windows) {
        if !parse_only {
            eprintln!("(non-Windows host: PE parsing only; loader probing requires Windows)");
        }
        return;
    }

    #[cfg(windows)]
    {
        win::suppress_dialogs();
        println!("system_dir={} windows_dir={}", win::system_dir(), win::windows_dir());
        let entries = win::run(&target_path, &info);

        let mut failed_loads = 0usize;
        let mut missing_exports = 0usize;
        let mut first_missing: Option<String> = None;
        fn walk(e: &Entry, failed_loads: &mut usize, missing_exports: &mut usize, first_missing: &mut Option<String>) {
            if !e.load_ok {
                *failed_loads += 1;
            }
            if !e.missing.is_empty() && first_missing.is_none() {
                *first_missing = Some(format!("{}!{}", e.dll, e.missing[0]));
            }
            *missing_exports += e.missing.len();
            for c in &e.children {
                walk(c, failed_loads, missing_exports, first_missing);
            }
        }
        for e in &entries {
            walk(e, &mut failed_loads, &mut missing_exports, &mut first_missing);
        }
        println!(
            "SUMMARY entries={} failed_loads={failed_loads} missing_exports={missing_exports} first_missing={}",
            entries.len(),
            first_missing.as_deref().unwrap_or("<none>")
        );

        let (msize, mtext) = win::manifest_of(&target_path).unwrap_or((0, String::new()));
        println!("--- RT_MANIFEST (id 1) ---");
        if msize == 0 {
            println!("<no embedded manifest>");
        } else {
            println!("{mtext}");
        }

        if let Some(out) = json_out {
            let entries_json = entries.iter().map(|e| e.to_json()).collect::<Vec<_>>().join(",");
            let doc = format!(
                "{{\"probe\":\"ldprobe 0.1\",\"target\":\"{}\",\"target_size\":{},\"cwd\":\"{}\",\"pe32plus\":{},\"machine\":{},\"subsystem\":{},\"dll_characteristics\":{},\"dependent_load_flags\":{},\"summary\":{{\"entries\":{},\"failed_loads\":{failed_loads},\"missing_exports\":{missing_exports},\"first_missing\":\"{}\"}},\"manifest_bytes\":{msize},\"manifest\":\"{}\",\"entries\":[{entries_json}]}}",
                jesc(&target),
                data.len(),
                jesc(&cwd),
                info.pe32plus,
                info.machine,
                info.subsystem,
                info.dll_characteristics,
                info.dependent_load_flags.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
                entries.len(),
                jesc(first_missing.as_deref().unwrap_or("")),
                jesc(&mtext),
            );
            if let Err(e) = fs::write(&out, doc) {
                eprintln!("ldprobe: cannot write {out}: {e}");
                std::process::exit(3);
            }
            println!("JSON written to {out}");
        }
    }
}

fn rustc_version() -> &'static str {
    option_env!("LDPROBE_RUSTC_VERSION").unwrap_or("unknown (set LDPROBE_RUSTC_VERSION at build time)")
}
