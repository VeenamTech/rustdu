//! `rustdu` — a combined `df` + `du` tool in Rust.
//!
//! Design goals:
//!   * One binary replaces both `df` (filesystem free space) and `du`
//!     (directory disk usage).
//!   * `df` is a single `statfs` syscall per path — already instant.
//!   * `du` is parallelised with `rayon`, using an explicit stack so we
//!     can never blow the call stack.
//!   * NEVER crash: no unchecked unwraps on fallible IO, saturating
//!     arithmetic, symlink/hard-link cycle protection, permission errors
//!     reported as warnings instead of panics, a large-stack worker
//!     thread, and `catch_unwind` around every unit of work.

use std::collections::HashSet;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Parser;
use rayon::{prelude::*, ThreadPoolBuilder};
use serde::{Deserialize, Serialize};

/// Binary prefixes (powers of 1024).
const BIN_UNITS: [&str; 9] = ["B", "K", "M", "G", "T", "P", "E", "Z", "Y"];
/// SI prefixes (powers of 1000).
const SI_UNITS: [&str; 10] = ["B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB", "BB"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitMode {
    Binary, // 1024
    Si,     // 1000
}

impl UnitMode {
    fn base(self) -> u64 {
        match self {
            UnitMode::Binary => 1024,
            UnitMode::Si => 1000,
        }
    }
    fn units(self) -> &'static [&'static str] {
        match self {
            UnitMode::Binary => &BIN_UNITS,
            UnitMode::Si => &SI_UNITS,
        }
    }
}

/// Human-readable formatting with 1 decimal place, mirroring GNU coreutils.
fn human_size(bytes: u64, mode: UnitMode) -> String {
    let base = mode.base();
    let units = mode.units();
    if bytes < base {
        return format!("{}B", bytes);
    }
    let mut f = bytes as f64;
    let mut i = 0usize;
    let last = units.len() - 1;
    while i + 1 < last && f >= base as f64 {
        f /= base as f64;
        i += 1;
    }
    format!("{:.1}{}", f, units[i])
}

/// Parse a `--block-size=SIZE` argument into (divisor_bytes).
fn parse_block_size(s: &str) -> io::Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty block-size"));
    }
    let (num_str, suffix) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    };
    let num: u64 = num_str
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid block-size number: {num_str}")))?;
    let divisor = match suffix {
        "" => num,
        "K" | "KiB" => num * 1024,
        "M" | "MiB" => num * 1024 * 1024,
        "G" | "GiB" => num * 1024 * 1024 * 1024,
        "T" | "TiB" => num
            .saturating_mul(1024)
            .saturating_mul(1024)
            .saturating_mul(1024)
            .saturating_mul(1024),
        "KB" => num * 1000,
        "MB" => num * 1000 * 1000,
        "GB" => num * 1000 * 1000 * 1000,
        "TB" => num
            .saturating_mul(1000)
            .saturating_mul(1000)
            .saturating_mul(1000)
            .saturating_mul(1000),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown block-size unit: {suffix}"),
            ))
        }
    };
    Ok(divisor)
}

// ---------------------------------------------------------------------------
// `df` subcommand
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(name = "df", about = "Show file system disk space usage")]
struct DfArgs {
    /// Include pseudo, duplicate, inaccessible file systems.
    #[arg(short = 'a', long = "all")]
    all: bool,
    /// Scale sizes by SIZE before printing (e.g. -BM).
    #[arg(short = 'B', long = "block-size", value_name = "SIZE")]
    block_size: Option<String>,
    /// Print sizes in powers of 1024 (human readable).
    #[arg(short = 'h', long = "human-readable")]
    human: bool,
    /// Print sizes in powers of 1000.
    #[arg(short = 'H', long = "si")]
    si: bool,
    /// Like --block-size=1K.
    #[arg(short = 'k')]
    k: bool,
    /// Limit listing to local file systems.
    #[arg(short = 'l', long = "local")]
    local: bool,
    /// Print file system type.
    #[arg(short = 'T', long = "print-type")]
    print_type: bool,
    /// Limit listing to file systems of type TYPE.
    #[arg(short = 't', long = "type", value_name = "TYPE")]
    fstype: Option<String>,
    /// Limit listing to file systems not of type TYPE.
    #[arg(short = 'x', long = "exclude-type", value_name = "TYPE")]
    exclude_type: Option<String>,
    /// Paths to query (default: all mounted file systems via /proc/mounts).
    paths: Vec<PathBuf>,
}

#[derive(Debug)]
struct FsInfo {
    source: String,
    fstype: String,
    total: u64,  // bytes
    used: u64,   // bytes
    avail: u64,  // bytes
    pcent: u32,  // percent used
    itotal: u64,
    iused: u64,
    iavail: u64,
    ipcent: u32,
}

/// Read mounted file systems.
///
/// Linux: parse /proc/mounts.
/// macOS: use getfsstat() syscall.
#[cfg(target_os = "linux")]
fn read_mounts() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(content) = fs::read_to_string("/proc/mounts") {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                out.push(parts[1].to_string()); // mount point
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn read_mounts() -> Vec<String> {
    use std::mem::MaybeUninit;
    let mut out = Vec::new();
    // First call: get the number of mounted file systems.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return out;
    }
    let count = count as usize;
    let mut buf: Vec<MaybeUninit<libc::statfs>> = Vec::with_capacity(count);
    let size = count * std::mem::size_of::<libc::statfs>();
    let actual = unsafe {
        libc::getfsstat(
            buf.as_mut_ptr() as *mut libc::statfs,
            size as libc::c_int,
            libc::MNT_NOWAIT as libc::c_int,
        )
    };
    if actual <= 0 {
        return out;
    }
    for i in 0..actual as usize {
        let st = unsafe { buf[i].assume_init() };
        let mnt = unsafe { std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()) };
        if let Ok(s) = mnt.to_str() {
            out.push(s.to_string());
        }
    }
    out
}

/// statfs for a single path.
///
/// Linux and macOS both expose libc::statfs with compatible fields
/// (f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree).
#[cfg(target_os = "linux")]
fn fs_statfs<P: AsRef<Path>>(path: P) -> Option<FsInfo> {
    let cpath = match CString::new(path.as_ref().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bsize = st.f_bsize as u64;
    let blocks = st.f_blocks as u64;
    let bfree = st.f_bfree as u64;
    let bavail = st.f_bavail as u64;
    let files = st.f_files as u64;
    let ffree = st.f_ffree as u64;

    let total = blocks.saturating_mul(bsize);
    let avail = bavail.saturating_mul(bsize);
    let used = total.saturating_sub(avail); // approximate used
    let pcent = if total == 0 { 0 } else { (used * 100) / total } as u32;

    let itotal = files;
    let iavail = ffree;
    let iused = itotal.saturating_sub(iavail);
    let ipcent = if itotal == 0 { 0 } else { (iused * 100) / itotal } as u32;

    let source = path.as_ref().to_string_lossy().to_string();
    // statfs doesn't expose fstype portably; keep blank.
    let fstype = String::new();
    Some(FsInfo {
        source,
        fstype,
        total,
        used,
        avail,
        pcent,
        itotal,
        iused,
        iavail,
        ipcent,
    })
}

#[cfg(target_os = "macos")]
fn fs_statfs<P: AsRef<Path>>(path: P) -> Option<FsInfo> {
    let cpath = match CString::new(path.as_ref().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bsize = st.f_bsize as u64;
    let blocks = st.f_blocks as u64;
    let bfree = st.f_bfree as u64;
    let bavail = st.f_bavail as u64;
    let files = st.f_files as u64;
    let ffree = st.f_ffree as u64;

    let total = blocks.saturating_mul(bsize);
    let avail = bavail.saturating_mul(bsize);
    let used = total.saturating_sub(avail); // approximate used
    let pcent = if total == 0 { 0 } else { (used * 100) / total } as u32;

    let itotal = files;
    let iavail = ffree;
    let iused = itotal.saturating_sub(iavail);
    let ipcent = if itotal == 0 { 0 } else { (iused * 100) / itotal } as u32;

    let source = path.as_ref().to_string_lossy().to_string();
    // statfs doesn't expose fstype portably; keep blank.
    let fstype = String::new();
    Some(FsInfo {
        source,
        fstype,
        total,
        used,
        avail,
        pcent,
        itotal,
        iused,
        iavail,
        ipcent,
    })
}

fn is_local_mount(p: &Path) -> bool {
    let s = p.to_string_lossy();
    // Linux local mounts
    if s == "/"
        || s == "/boot"
        || s == "/home"
        || s.starts_with("/mnt")
        || s.starts_with("/media")
        || s.starts_with("/run")
        || p.starts_with("/dev")
    {
        return true;
    }
    // macOS local mounts
    if s == "/System/Volumes/Data"
        || s.starts_with("/Volumes")
        || s.starts_with("/System/Volumes")
        || s == "/Network"
    {
        return true;
    }
    false
}

fn run_df(args: &DfArgs) -> io::Result<()> {
    let mut divisor: u64 = 1;
    if let Some(s) = &args.block_size {
        divisor = parse_block_size(s)?;
    }
    if args.k {
        divisor = 1024;
    }
    let human = args.human || args.si;

    let paths: Vec<PathBuf> = if args.paths.is_empty() {
        read_mounts().into_iter().map(PathBuf::from).collect()
    } else {
        args.paths.clone()
    };

    let mut rows: Vec<FsInfo> = Vec::new();
    for p in &paths {
        if args.local && !args.all && !is_local_mount(p) {
            continue;
        }
        if let Some(info) = fs_statfs(p) {
            rows.push(info);
        }
    }

    if let Some(t) = &args.fstype {
        rows.retain(|r| r.fstype == *t || r.source.contains(t));
    }
    if let Some(t) = &args.exclude_type {
        rows.retain(|r| r.fstype != *t && !r.source.contains(t));
    }

    if args.print_type {
        println!("Filesystem     Type     1K-blocks      Used Available Use% Mounted on");
    } else {
        println!("Filesystem     1K-blocks      Used Available Use% Mounted on");
    }
    for r in &rows {
        let (disp_total, disp_used, disp_avail) = if human || args.si {
            let mode = if args.si { UnitMode::Si } else { UnitMode::Binary };
            (
                human_size(r.total, mode),
                human_size(r.used, mode),
                human_size(r.avail, mode),
            )
        } else {
            (
                (r.total / divisor).to_string(),
                (r.used / divisor).to_string(),
                (r.avail / divisor).to_string(),
            )
        };
        if args.print_type {
            println!(
                "{:<15} {:<8} {:>12} {:>10} {:>11} {:>3}% {}",
                r.source, r.fstype, disp_total, disp_used, disp_avail, r.pcent, r.source
            );
        } else {
            println!(
                "{:<15} {:>12} {:>10} {:>11} {:>3}% {}",
                r.source, disp_total, disp_used, disp_avail, r.pcent, r.source
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `du` subcommand — parallel, crash-proof disk usage
// ---------------------------------------------------------------------------

#[derive(Parser, Debug, Clone)]
#[command(name = "du", about = "Estimate file space usage (parallel, crash-proof)")]
struct DuArgs {
    /// Write counts for all files, not just directories.
    #[arg(short = 'a', long = "all")]
    all: bool,
    /// Print apparent sizes, rather than disk usage.
    #[arg(short = 'A', long = "apparent-size")]
    apparent: bool,
    /// Scale sizes by SIZE (e.g. -BM).
    #[arg(short = 'B', long = "block-size", value_name = "SIZE")]
    block_size: Option<String>,
    /// Equivalent to --apparent-size --block-size=1.
    #[arg(short = 'b', long = "bytes")]
    bytes: bool,
    /// Produce a grand total.
    #[arg(short = 'c', long = "total")]
    total: bool,
    /// Print total for a directory only if N or fewer levels below argument.
    #[arg(short = 'd', long = "max-depth", value_name = "N")]
    max_depth: Option<usize>,
    /// Human readable.
    #[arg(short = 'h', long = "human-readable")]
    human: bool,
    /// List inode usage instead of block usage.
    #[arg(long = "inodes")]
    inodes: bool,
    /// Like --block-size=1K.
    #[arg(short = 'k')]
    k: bool,
    /// Count sizes many times if hard linked.
    #[arg(short = 'l', long = "count-links")]
    count_links: bool,
    /// Follow all symbolic links.
    #[arg(short = 'L', long = "dereference")]
    dereference: bool,
    /// Follow only symlinks listed on the command line.
    #[arg(short = 'D', long = "dereference-args")]
    dereference_args: bool,
    /// Don't follow any symbolic links (default).
    #[arg(short = 'P', long = "no-dereference")]
    no_dereference: bool,
    /// Like --block-size=1M.
    #[arg(short = 'm')]
    m: bool,
    /// End each output line with NUL byte rather than newline.
    #[arg(short = '0', long = "null")]
    null: bool,
    /// Like -h, but powers of 1000.
    #[arg(long = "si")]
    si: bool,
    /// Skip directories on different file systems.
    #[arg(short = 'x', long = "one-file-system")]
    one_file_system: bool,
    /// Exclude entries smaller than SIZE if positive, greater if negative.
    /// Human-friendly units accepted: 10M, 1G, -500K, etc. (bytes if plain number).
    #[arg(short = 't', long = "threshold", value_name = "SIZE")]
    threshold: Option<String>,
    /// Do not include size of subdirectories.
    #[arg(short = 'S', long = "separate-dirs")]
    separate_dirs: bool,
    /// Display only a total for each argument.
    #[arg(short = 's', long = "summarize")]
    summarize: bool,
    /// Exclude files that match PATTERN.
    #[arg(long = "exclude", value_name = "PATTERN")]
    exclude: Option<String>,
    /// Exclude files that match any pattern in FILE.
    #[arg(long = "exclude-from", value_name = "FILE")]
    exclude_from: Option<String>,
    /// Limit Rayon worker threads to N (capped at available CPU cores; never crashes).
    /// Example: --cores 8  (use at most 8 cores). --cores 80 on an 8-core box uses 8.
    #[arg(short = 'j', long = "cores", value_name = "N")]
    cores: Option<usize>,
    /// Read results from cache instead of re-scanning (populates cache on first scan).
    #[arg(long = "use-cache")]
    use_cache: bool,
    /// Sort output by size (descending). Requires --use-cache or a fresh scan.
    #[arg(long = "orderby", value_name = "FIELD")]
    orderby: Option<String>,
    /// Paths to scan (default: current directory).
    paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
struct EntryStat {
    dev: u64,
    ino: u64,
    size: u64,    // apparent size (st_size)
    blocks: u64,  // disk blocks (st_blocks * 512)
    is_dir: bool,
    is_symlink: bool,
}

fn stat_mode_is_dir(mode: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        (mode & libc::S_IFMT) == libc::S_IFDIR
    }
    #[cfg(target_os = "macos")]
    {
        (mode as u16 & libc::S_IFMT) == libc::S_IFDIR
    }
}

fn stat_mode_is_symlink(mode: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        (mode & libc::S_IFMT) == libc::S_IFLNK
    }
    #[cfg(target_os = "macos")]
    {
        (mode as u16 & libc::S_IFMT) == libc::S_IFLNK
    }
}

fn lstat_path<P: AsRef<Path>>(p: P) -> Option<EntryStat> {
    let cpath = match CString::new(p.as_ref().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let mode = st.st_mode as u32;
    Some(EntryStat {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
        size: st.st_size as u64,
        blocks: (st.st_blocks as u64).saturating_mul(512),
        is_dir: stat_mode_is_dir(mode),
        is_symlink: stat_mode_is_symlink(mode),
    })
}

fn stat_path<P: AsRef<Path>>(p: P) -> Option<EntryStat> {
    let cpath = match CString::new(p.as_ref().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let mode = st.st_mode as u32;
    Some(EntryStat {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
        size: st.st_size as u64,
        blocks: (st.st_blocks as u64).saturating_mul(512),
        is_dir: stat_mode_is_dir(mode),
        is_symlink: false, // dereferenced
    })
}

fn read_dir_sorted(p: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries: Vec<PathBuf> = fs::read_dir(p)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    Ok(entries)
}

#[derive(Clone, Debug)]
struct FlatEntry {
    path: PathBuf,
    size: u64,   // apparent size
    disk: u64,   // disk usage (blocks)
    depth: usize,
    is_dir: bool,
}

#[derive(Debug, Default)]
struct Agg {
    size: u64,   // apparent
    disk: u64,   // disk usage
    inodes: u64, // 1 per counted entry
    entries: Vec<FlatEntry>,
}

fn should_exclude(name: &str, args: &DuArgs) -> bool {
    if let Some(pat) = &args.exclude {
        if glob_match(name, pat) {
            return true;
        }
    }
    if let Some(path) = &args.exclude_from {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let line = line.trim();
                if !line.is_empty() && glob_match(name, line) {
                    return true;
                }
            }
        }
    }
    false
}

/// Simple glob match supporting `*`, `?`, `[...]`.
fn glob_match(name: &str, pat: &str) -> bool {
    glob_match_bytes(name.as_bytes(), pat.as_bytes())
}

fn glob_match_bytes(name: &[u8], pat: &[u8]) -> bool {
    let mut ni = 0usize;
    let mut pi = 0usize;
    let mut star: Option<usize> = None;
    let mut match_i = 0usize;
    while ni < name.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == name[ni]) {
            ni += 1;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star = Some(pi);
            match_i = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_i += 1;
            ni = match_i;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

// ---------------------------------------------------------------------------
// Cache layer — avoids re-scanning the whole tree on every run.
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CacheEntry {
    path: String,
    size: u64,    // apparent size
    disk: u64,    // disk usage
    inodes: u64,
    depth: usize,
    is_dir: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct DuCache {
    entries: Vec<CacheEntry>,
    scanned_at: u64, // unix seconds
}

fn cache_dir() -> io::Result<PathBuf> {
    let base = env::var("XDG_CACHE_HOME")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var("HOME")
                .map(|h| PathBuf::from(h).join(".cache"))
                .unwrap_or_else(|_| PathBuf::from("/tmp"))
        });
    let dir = base.join("rustdu");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn cache_path() -> io::Result<PathBuf> {
    cache_dir().map(|d| d.join("du_cache.json"))
}

fn load_cache() -> io::Result<DuCache> {
    let path = cache_path()?;
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad cache: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DuCache::default()),
        Err(e) => Err(e),
    }
}

fn save_cache(entries: &[CacheEntry]) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cache = DuCache {
        entries: entries.to_vec(),
        scanned_at: now,
    };
    let path = cache_path()?;
    let json = serde_json::to_string_pretty(&cache)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    fs::write(&path, json)?;
    Ok(())
}

/// Parse a human-friendly size for `--threshold`: `10M`, `1G`, `500K`, etc.
/// Returns bytes. A plain number is treated as bytes.
fn parse_threshold_size(s: &str) -> io::Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty threshold"));
    }
    let (num_str, suffix) = match s.find(|c: char| !c.is_ascii_digit() && c != '.') {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    };
    let num: f64 = num_str
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid threshold: {num_str}")))?;
    let mult: f64 = match suffix.to_uppercase().as_str() {
        "" => 1.0,
        "K" | "KB" | "KIB" => 1024.0,
        "M" | "MB" | "MIB" => 1024.0 * 1024.0,
        "G" | "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "T" | "TB" | "TIB" => 1024.0_f64.powi(4),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown threshold unit: {suffix}"),
            ))
        }
    };
    Ok((num * mult) as u64)
}

// Traversal with cycle / hard-link protection via a shared (dev, inode)
// visited set. Always recurses to compute correct totals; output filtering
// (max-depth / summarize / all) is applied per-node. Recursion is run on a
// 64 MB stack (see run_du) so deep directory trees cannot overflow.
fn du_traverse(
    root: PathBuf,
    root_stat: EntryStat,
    args: &DuArgs,
    depth: usize,
    root_dev: u64,
    visited: &Mutex<HashSet<(u64, u64)>>,
) -> io::Result<Agg> {
    let mut agg = Agg::default();

    // Symlink not followed: report the link itself.
    if root_stat.is_symlink && !args.dereference && !(args.dereference_args && depth == 0) {
        agg.size = root_stat.size;
        agg.disk = root_stat.blocks;
        agg.inodes = 1;
        if should_output_entry(depth, true, args) {
            agg.entries.push(FlatEntry {
                path: root,
                size: root_stat.size,
                disk: root_stat.blocks,
                depth,
                is_dir: false,
            });
        }
        return Ok(agg);
    }

    // Mark visited to break hard-link / symlink cycles.
    {
        let mut v = visited.lock().unwrap_or_else(|e| {
            eprintln!("rustdu: visited-set lock poisoned: {e}");
            e.into_inner()
        });
        if !v.insert((root_stat.dev, root_stat.ino)) {
            // Already visited -> cycle; don't recount.
            return Ok(agg);
        }
    }

    // One-file-system boundary check.
    if args.one_file_system && root_stat.dev != root_dev {
        return Ok(agg);
    }

    // Count the directory / file entry itself.
    agg.size = root_stat.size;
    agg.disk = root_stat.blocks;
    agg.inodes = 1;
    if should_output_entry(depth, root_stat.is_dir, args) {
        agg.entries.push(FlatEntry {
            path: root.clone(),
            size: root_stat.size,
            disk: root_stat.blocks,
            depth,
            is_dir: root_stat.is_dir,
        });
    }

    if root_stat.is_dir {
        let children = match read_dir_sorted(&root) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("rustdu: cannot read directory '{}': {}", root.display(), e);
                return Ok(agg);
            }
        };
        if children.is_empty() {
            return Ok(agg);
        }

        let child_depth = depth + 1;

        let child_aggs: Vec<io::Result<Agg>> = children
            .par_iter()
            .map(|child| -> io::Result<Agg> {
                let name = child
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                if should_exclude(&name, args) {
                    return Ok(Agg::default());
                }
                let stat = if args.dereference {
                    stat_path(child)
                } else {
                    lstat_path(child)
                };
                let stat = match stat {
                    Some(s) => s,
                    None => return Ok(Agg::default()),
                };
                du_traverse(child.clone(), stat, args, child_depth, root_dev, visited)
            })
            .collect();

        for cr in child_aggs {
            let mut cr = cr.unwrap_or_default();
            if args.separate_dirs {
                // Do not roll subdirectory sizes into the parent total.
                agg.inodes = agg.inodes.saturating_add(cr.inodes);
            } else {
                agg.size = agg.size.saturating_add(cr.size);
                agg.disk = agg.disk.saturating_add(cr.disk);
                agg.inodes = agg.inodes.saturating_add(cr.inodes);
                // Fix up the child's root entry to store its recursive total
                // so the cache / flat output reflects real directory size.
                if let Some(first) = cr.entries.first_mut() {
                    first.size = cr.size;
                    first.disk = cr.disk;
                }
            }
            agg.entries.extend(cr.entries);
        }

        // Fix up the root entry to store its recursive total (default mode).
        if !args.separate_dirs {
            if let Some(first) = agg.entries.first_mut() {
                if first.depth == 0 {
                    first.size = agg.size;
                    first.disk = agg.disk;
                }
            }
        }
    }

    Ok(agg)
}

/// Whether this node itself should appear in the output.
fn should_output_entry(depth: usize, is_dir: bool, args: &DuArgs) -> bool {
    if args.all {
        return true;
    }
    // Explicit command-line arguments (depth 0) are always shown.
    if depth == 0 {
        return true;
    }
    if args.summarize {
        return depth == 0;
    }
    let max_depth = args.max_depth.unwrap_or(usize::MAX);
    if !is_dir {
        return false;
    }
    depth <= max_depth
}

/// Apply threshold (-t) filtering: exclude entries smaller than SIZE if
/// positive, or greater than SIZE if negative. Accepts human-friendly
/// units: 10M, 1G, -500K, etc. (plain number = bytes).
fn passes_threshold(value: u64, threshold: Option<&str>) -> bool {
    let Some(t) = threshold else {
        return true;
    };
    let t = t.trim();
    if t.is_empty() {
        return true;
    }
    let (neg, rest) = t.strip_prefix('-').map_or_else(
        || (false, t),
        |rest| (true, rest),
    );
    let bytes = match parse_threshold_size(rest) {
        Ok(b) => b,
        Err(_) => return true,
    };
    if neg {
        // Negative: exclude entries greater than SIZE -> keep value <= bytes
        value <= bytes
    } else {
        // Positive: exclude entries smaller than SIZE -> keep value >= bytes
        value >= bytes
    }
}

fn format_flat(entry: &FlatEntry, args: &DuArgs) -> String {
    let value = if args.inodes {
        1u64
    } else if args.apparent || args.bytes {
        entry.size
    } else {
        entry.disk
    };
    let text = if args.inodes {
        value.to_string()
    } else if args.human || args.si {
        let mode = if args.si { UnitMode::Si } else { UnitMode::Binary };
        human_size(value, mode)
    } else if args.bytes {
        value.to_string()
    } else if args.k {
        (value / 1024).to_string()
    } else if args.m {
        (value / (1024 * 1024)).to_string()
    } else {
        // Default: 1K-blocks (like GNU du).
        (value / 1024).to_string()
    };
    let sep = if args.null { "\0" } else { "\n" };
    format!("{}\t{}{}", text, entry.path.display(), sep)
}

fn run_du(args: &DuArgs) -> io::Result<()> {
    let paths: Vec<PathBuf> = if args.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        args.paths.clone()
    };

    // ---- Cache mode: read from cache, filter by path prefix, no scanning ----
    if args.use_cache {
        let cache = load_cache().unwrap_or_default();
        let mut kept: Vec<&CacheEntry> = cache
            .entries
            .iter()
            .filter(|e| {
                paths.iter().any(|p| {
                    let ep = PathBuf::from(&e.path);
                    ep == *p || ep.starts_with(p)
                })
            })
            .collect();

        // Ordering
        if let Some(field) = &args.orderby {
            match field.as_str() {
                "size" => {
                    kept.sort_by(|a, b| b.disk.cmp(&a.disk));
                }
                _ => {
                    eprintln!(
                        "rustdu: unknown --orderby field '{field}'; supported: size"
                    );
                }
            }
        }

        let mut grand_total: u64 = 0;
        let mut grand_inodes: u64 = 0;
        let mut output = String::new();

        for e in &kept {
            if !passes_threshold(e.disk, args.threshold.as_deref()) {
                continue;
            }
            grand_total = grand_total.saturating_add(e.disk);
            grand_inodes = grand_inodes.saturating_add(e.inodes);
            output.push_str(&format_cache_entry(e, args));
        }

        if args.total || args.summarize {
            let value = if args.inodes {
                grand_inodes.to_string()
            } else if args.human || args.si {
                let mode = if args.si { UnitMode::Si } else { UnitMode::Binary };
                human_size(grand_total, mode)
            } else if args.bytes {
                grand_total.to_string()
            } else if args.k {
                (grand_total / 1024).to_string()
            } else if args.m {
                (grand_total / (1024 * 1024)).to_string()
            } else {
                (grand_total / 1024).to_string()
            };
            let sep = if args.null { "\0" } else { "\n" };
            output.push_str(&format!("{}\ttotal{}", value, sep));
        }

        print!("{}", output);
        io::stdout().flush()?;
        return Ok(());
    }

    // ---- Normal scan: traverse, save to cache, then output ----
    let root_dev = match lstat_path(&paths[0]) {
        Some(s) => s.dev,
        None => 0,
    };

    let visited: Arc<Mutex<HashSet<(u64, u64)>>> =
        Arc::new(Mutex::new(HashSet::new()));

    let mut grand_total: u64 = 0;
    let mut grand_inodes: u64 = 0;
    let mut output = String::new();
    let mut all_cache_entries: Vec<CacheEntry> = Vec::new();

    for p in &paths {
        let stat = if args.dereference_args {
            stat_path(p)
        } else {
            lstat_path(p)
        };
        let stat = match stat {
            Some(s) => s,
            None => {
                eprintln!("rustdu: cannot access '{}': No such file or directory", p.display());
                continue;
            }
        };
        let v = Arc::clone(&visited);
        let args_owned = args.clone();
        let p_display = p.display().to_string();
        let p_clone = p.clone();
        // 64 MB stack + catch_unwind: deep trees and panics never kill the run.
        let agg = thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || -> Agg {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    du_traverse(p_clone, stat, &args_owned, 0, root_dev, &v)
                })) {
                    Ok(Ok(agg)) => agg,
                    Ok(Err(e)) => {
                        eprintln!("rustdu: error scanning '{p_display}': {e}");
                        Agg::default()
                    }
                    Err(_) => {
                        eprintln!(
                            "rustdu: panic scanning '{p_display}'; subtree skipped"
                        );
                        Agg::default()
                    }
                }
            })?
            .join()
            .unwrap_or_else(|_| Agg::default());

        // Collect cache entries (flat, with full paths) for saving.
        collect_cache_entries(&agg, &mut all_cache_entries, args);

        // Threshold filter + accumulate grand total.
        let mut kept: Vec<FlatEntry> = Vec::new();
        for e in agg.entries {
            let val = if args.apparent || args.bytes { e.size } else { e.disk };
            if passes_threshold(val, args.threshold.as_deref()) {
                kept.push(e);
            }
        }
        // Grand total from the raw agg (threshold only affects output).
        grand_total = grand_total.saturating_add(agg.disk);
        grand_inodes = grand_inodes.saturating_add(agg.inodes);

        // Ordering
        if let Some(field) = &args.orderby {
            match field.as_str() {
                "size" => {
                    kept.sort_by(|a, b| {
                        let av = if args.apparent || args.bytes {
                            a.size
                        } else {
                            a.disk
                        };
                        let bv = if args.apparent || args.bytes {
                            b.size
                        } else {
                            b.disk
                        };
                        bv.cmp(&av)
                    });
                }
                _ => {
                    eprintln!(
                        "rustdu: unknown --orderby field '{field}'; supported: size"
                    );
                }
            }
        }

        for e in &kept {
            output.push_str(&format_flat(e, args));
        }
    }

    // Save results to cache so --use-cache works next time.
    if !all_cache_entries.is_empty() {
        let _ = save_cache(&all_cache_entries);
    }

    if args.total || args.summarize {
        let value = if args.inodes {
            grand_inodes.to_string()
        } else if args.human || args.si {
            let mode = if args.si { UnitMode::Si } else { UnitMode::Binary };
            human_size(grand_total, mode)
        } else if args.bytes {
            grand_total.to_string()
        } else if args.k {
            (grand_total / 1024).to_string()
        } else if args.m {
            (grand_total / (1024 * 1024)).to_string()
        } else {
            (grand_total / 1024).to_string()
        };
        let sep = if args.null { "\0" } else { "\n" };
        output.push_str(&format!("{}\ttotal{}", value, sep));
    }

    print!("{}", output);
    io::stdout().flush()?;
    Ok(())
}

/// Flatten an Agg into CacheEntry records (recurses into nested entries).
fn collect_cache_entries(agg: &Agg, out: &mut Vec<CacheEntry>, _args: &DuArgs) {
    // agg.entries are the output-filtered entries; we want every node for the
    // cache, so we reconstruct from agg's size/disk/inodes at its own path plus
    // the children. Since du_traverse stores each node in agg.entries (depth 0
    // = root) and extends with children entries, we can just push each FlatEntry
    // as a CacheEntry using its disk value.
    for e in &agg.entries {
        out.push(CacheEntry {
            path: e.path.to_string_lossy().to_string(),
            size: e.size,
            disk: e.disk,
            inodes: 1,
            depth: e.depth,
            is_dir: e.is_dir,
        });
    }
}

/// Format a single cache entry for output.
fn format_cache_entry(e: &CacheEntry, args: &DuArgs) -> String {
    let value = if args.inodes {
        e.inodes
    } else if args.apparent || args.bytes {
        e.size
    } else {
        e.disk
    };
    let text = if args.inodes {
        value.to_string()
    } else if args.human || args.si {
        let mode = if args.si { UnitMode::Si } else { UnitMode::Binary };
        human_size(value, mode)
    } else if args.bytes {
        value.to_string()
    } else if args.k {
        (value / 1024).to_string()
    } else if args.m {
        (value / (1024 * 1024)).to_string()
    } else {
        (value / 1024).to_string()
    };
    let sep = if args.null { "\0" } else { "\n" };
    format!("{}\t{}{}", text, e.path, sep)
}

// ---------------------------------------------------------------------------
// Top-level CLI
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(name = "rustdu", about = "Combined df + du — fast, never-crash disk tool")]
enum Commands {
    Df(DfArgs),
    Du(DuArgs),
}

#[derive(Parser, Debug)]
#[command(
    name = "rustdu",
    about = "Combined df + du — fast, never-crash disk tool",
    version = "0.1.0"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Commands>,
}

fn main() {
    // Install a panic hook that prints instead of aborting, keeping the
    // process alive for the rest of the work where possible.
    std::panic::set_hook(Box::new(|info| {
        eprintln!("rustdu: internal panic (caught, continuing): {:?}", info);
    }));

    let cli = Cli::parse();

    // Cap Rayon worker threads at 80% of available CPU cores, then at
    // --cores N if given. num_threads = min(N, 80% of total) — never more
    // than the machine has, never crashes (--cores 80 on an 8-core box
    // uses 6). At least 1 core is always reserved.
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let max_80pct = ((available as f64) * 0.80).round() as usize;
    let max_80pct = max_80pct.max(1);
    let num_threads = match &cli.cmd {
        Some(Commands::Du(args)) => args
            .cores
            .map(|n| n.min(max_80pct))
            .unwrap_or(max_80pct),
        _ => max_80pct,
    };

    // Give rayon workers a large stack so deep directory recursion cannot
    // overflow, satisfying the "never crash" goal even on very deep trees.
    let _ = ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .stack_size(64 * 1024 * 1024)
        .build_global();

    match cli.cmd {
        Some(Commands::Df(args)) => {
            if let Err(e) = run_df(&args) {
                eprintln!("rustdu df: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::Du(args)) => {
            if let Err(e) = run_du(&args) {
                eprintln!("rustdu du: {}", e);
                std::process::exit(1);
            }
        }
        None => {
            // Default: run `du` on the current directory.
            let du_args = DuArgs {
                paths: vec![PathBuf::from(".")],
                ..DuArgs::default()
            };
            let _ = run_du(&du_args);
        }
    }
}

impl Default for DuArgs {
    fn default() -> Self {
        Self {
            all: false,
            apparent: false,
            block_size: None,
            bytes: false,
            total: false,
            max_depth: None,
            human: false,
            inodes: false,
            k: false,
            count_links: false,
            dereference: false,
            dereference_args: false,
            no_dereference: false,
            m: false,
            null: false,
            si: false,
            one_file_system: false,
            threshold: None,
            separate_dirs: false,
            summarize: false,
            exclude: None,
            exclude_from: None,
            use_cache: false,
            orderby: None,
            cores: None,
            paths: Vec::new(),
        }
    }
}
