//! Archive browsing, creation (ZIP / 7Z / TAR family) and safe extraction.
//!
//! Safety model (creation): sources are scanned first (duplicate top-level
//! names renamed unique for native formats, rejected for external 7z),
//! output is written to a fresh unique temp dir beside the destination,
//! and the finished archive is moved in with a no-replace link/rename —
//! an existing file is never overwritten and a failure/cancel leaves no
//! partial archive behind.
//!
//! Safety model (extraction): entries are extracted into a fresh staging
//! dir, never directly into the destination. Traversal names, duplicate
//! file entries, file/dir collisions and symlink escapes are rejected,
//! cumulative *actual* bytes are capped (headers can lie), and only a
//! fully validated staging tree is moved into the destination with
//! no-overwrite checks. Any error removes the staging dir.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine::OpControl;

#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub inner: String, // posix-style inner path, no leading /
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<i64>, // unix secs
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArchiveKind { Zip, Tar, TarGz, TarXz, TarZst, TarBz2, Ext }

pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    // First part of a split archive (what create_archive's split option
    // produces): only .001 is openable, and it must go through the
    // external tool — a split ZIP's central directory lives in the last
    // part, so the native ZIP reader cannot open part one alone.
    if let Some(base) = name.strip_suffix(".001") {
        return if base.ends_with(".zip") || base.ends_with(".7z") || base.ends_with(".rar") {
            Some(ArchiveKind::Ext)
        } else {
            None
        };
    }
    if name.ends_with(".zip") { Some(ArchiveKind::Zip) }
    else if name.ends_with(".tar.gz") || name.ends_with(".tgz") { Some(ArchiveKind::TarGz) }
    else if name.ends_with(".tar.xz") || name.ends_with(".txz") { Some(ArchiveKind::TarXz) }
    else if name.ends_with(".tar.zst") || name.ends_with(".tzst") { Some(ArchiveKind::TarZst) }
    else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz") { Some(ArchiveKind::TarBz2) }
    else if name.ends_with(".tar") { Some(ArchiveKind::Tar) }
    else if name.ends_with(".7z") || name.ends_with(".rar") || name.ends_with(".iso") { Some(ArchiveKind::Ext) }
    else { None }
}
pub fn is_archive(path: &Path) -> bool { archive_kind(path).is_some() }
fn is_tar_kind(k: ArchiveKind) -> bool {
    matches!(k, ArchiveKind::Tar | ArchiveKind::TarGz | ArchiveKind::TarXz | ArchiveKind::TarZst | ArchiveKind::TarBz2)
}

// ---------------------------------------------------------------------------
// Compress formats / options / progress
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompressFormat { Zip, SevenZip, Tar, TarGz, TarXz, TarZst, TarBz2 }

impl CompressFormat {
    pub const ALL: [CompressFormat; 7] = [
        CompressFormat::Zip, CompressFormat::SevenZip, CompressFormat::TarGz,
        CompressFormat::Tar, CompressFormat::TarXz, CompressFormat::TarZst,
        CompressFormat::TarBz2,
    ];
    /// Stable index used by Act::CompressFormat / the dialog dropdown.
    pub fn from_index(i: u8) -> Option<Self> { Self::ALL.get(i as usize).copied() }
    pub fn index(self) -> u8 { Self::ALL.iter().position(|f| *f == self).unwrap_or(0) as u8 }
    pub fn label(self) -> &'static str {
        match self {
            CompressFormat::Zip => "ZIP",
            CompressFormat::SevenZip => "7Z",
            CompressFormat::Tar => "TAR",
            CompressFormat::TarGz => "TAR.GZ",
            CompressFormat::TarXz => "TAR.XZ",
            CompressFormat::TarZst => "TAR.ZST",
            CompressFormat::TarBz2 => "TAR.BZ2",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            CompressFormat::Zip => ".zip",
            CompressFormat::SevenZip => ".7z",
            CompressFormat::Tar => ".tar",
            CompressFormat::TarGz => ".tar.gz",
            CompressFormat::TarXz => ".tar.xz",
            CompressFormat::TarZst => ".tar.zst",
            CompressFormat::TarBz2 => ".tar.bz2",
        }
    }
    pub fn supports_password(self) -> bool {
        matches!(self, CompressFormat::Zip | CompressFormat::SevenZip)
    }
    pub fn supports_split(self) -> bool {
        matches!(self, CompressFormat::Zip | CompressFormat::SevenZip)
    }
    /// Honest per-format warning shown in the Compress… dialog.
    pub fn warning(self) -> &'static str {
        match self {
            CompressFormat::Zip => "ZIP keeps names, times and Unix permissions. Symlinks are stored as links (some other tools extract them as plain files). Videos/photos barely shrink — use level 0 (Store) for speed.",
            CompressFormat::SevenZip => "7Z usually compresses best but needs 7-Zip to open. Password also encrypts file names. Videos/photos barely shrink — use level 0 (Store) for speed.",
            CompressFormat::Tar => "TAR only bundles files, it does not compress. It keeps permissions, times and symlinks.",
            CompressFormat::TarGz => "TAR.GZ keeps permissions, times and symlinks and opens everywhere. No password or split support.",
            CompressFormat::TarXz => "TAR.XZ compresses strongly but is slow at high levels. Level 0 is fastest, not stored. No password or split support.",
            CompressFormat::TarZst => "TAR.ZST is fast with good ratio, but older tools may not open it. Level 0 is fastest, not stored. No password or split support.",
            CompressFormat::TarBz2 => "TAR.BZ2 is slow and rarely better than XZ/ZST. Level 0 is fastest, not stored. No password or split support.",
        }
    }
    /// External tool this format needs for the given options, if any.
    /// Returns the install hint when the tool is missing.
    pub fn missing_tool_hint(self, opts: &CompressOptions) -> Option<String> {
        match self {
            CompressFormat::SevenZip if seven_zip_tool().is_none() => {
                Some("7Z needs 7-Zip — install p7zip-full".into())
            }
            CompressFormat::Zip if (opts.password.is_some() || opts.split_mb.is_some())
                && seven_zip_tool().is_none() => {
                Some("ZIP password/split needs 7-Zip — install p7zip-full".into())
            }
            CompressFormat::TarXz if which_tool("xz").is_none() => {
                Some("TAR.XZ needs xz — install xz-utils".into())
            }
            CompressFormat::TarZst if which_tool("zstd").is_none() => {
                Some("TAR.ZST needs zstd — install zstd".into())
            }
            CompressFormat::TarBz2 if which_tool("bzip2").is_none() => {
                Some("TAR.BZ2 needs bzip2 — install bzip2".into())
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompressOptions {
    pub format: CompressFormat,
    /// 0 = store (zip/7z/gzip) or fastest (xz/zstd/bzip2), 1 fast,
    /// 6 default, 9 maximum.
    pub level: u8,
    pub password: Option<String>,
    pub split_mb: Option<u64>,
}
impl CompressOptions {
    pub fn new(format: CompressFormat) -> Self {
        CompressOptions { format, level: 6, password: None, split_mb: None }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ArchiveProgress {
    pub done_bytes: u64,
    pub total_bytes: u64, // 0 = unknown (tar-family extraction)
    pub done_files: u64,
    pub total_files: u64, // 0 = unknown
    pub current: String,
}
pub type ProgressFn<'a> = dyn FnMut(&ArchiveProgress) + 'a;

pub const CANCELLED: &str = "cancelled";

pub fn which_tool(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if fs::metadata(&cand).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false) {
            return Some(cand);
        }
    }
    None
}
pub fn seven_zip_tool() -> Option<PathBuf> {
    which_tool("7z").or_else(|| which_tool("7zz")).or_else(|| which_tool("7za"))
}
/// RAR is extract-only (proprietary compressor). The dialog shows the
/// disabled note only when a rar/unrar tool is actually installed.
pub fn rar_tool_installed() -> bool {
    which_tool("rar").is_some() || which_tool("unrar").is_some()
}

fn check_ctl(ctl: &OpControl) -> Result<(), String> {
    if ctl.wait_if_paused() { Ok(()) } else { Err(CANCELLED.into()) }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
/// Fresh unique private (0700) directory inside `parent` (create_dir is
/// the atomic claim). Staging/cache contents must not be readable by
/// other local users while an operation is in flight.
fn unique_temp_dir(parent: &Path, tag: &str) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let cand = parent.join(format!(".astro-{tag}-{}-{n}-{nanos:x}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create temporary folder in {}: {e}", parent.display())),
        }
    }
    Err("could not create a unique temporary folder".into())
}

/// Move `src` to `dst` refusing to replace anything already at `dst`.
/// Files go through link(2)+unlink (atomic no-replace on one filesystem);
/// folders are checked then renamed (staging is always same-filesystem).
fn move_no_replace(src: &Path, dst: &Path) -> Result<(), String> {
    let md = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if md.is_dir() && !md.file_type().is_symlink() {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(format!("{} already exists — not overwriting", dst.display()));
        }
        fs::rename(src, dst).map_err(|e| format!("cannot move into {}: {e}", dst.display()))
    } else {
        match fs::hard_link(src, dst) {
            Ok(()) => { let _ = fs::remove_file(src); Ok(()) }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(format!("{} already exists — not overwriting", dst.display()))
            }
            Err(_) => {
                // Cross-device or filesystem without hard links: check+rename.
                if fs::symlink_metadata(dst).is_ok() {
                    return Err(format!("{} already exists — not overwriting", dst.display()));
                }
                fs::rename(src, dst).map_err(|e| format!("cannot move into {}: {e}", dst.display()))
            }
        }
    }
}

fn dir_actual_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                if let Ok(md) = e.metadata() {
                    // metadata() follows links; use symlink_metadata so a
                    // planted link cannot inflate/deflate the count.
                    if let Ok(lmd) = fs::symlink_metadata(e.path()) {
                        if lmd.is_dir() && !lmd.file_type().is_symlink() { stack.push(e.path()); }
                        else if lmd.is_file() { total = total.saturating_add(lmd.len()); }
                    }
                    let _ = md;
                }
            }
        }
    }
    total
}

/// Run an external tool (arg array, never a shell) with stdout drained on
/// a side thread, pause = SIGSTOP/SIGCONT, cancel = kill, and an optional
/// watch directory whose actual size is capped while the tool runs
/// (external extractors write unchecked, so the cap is enforced live).
/// `on_line` receives stdout tokens split on CR/LF (7z progress uses CR).
pub(crate) fn run_child_monitored(
    cmd: &mut Command,
    ctl: &OpControl,
    watch: Option<(&Path, u64)>,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| e.to_string())?;
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(mut pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        while let Some(pos) = pending.iter().position(|b| *b == b'\n' || *b == b'\r') {
                            let line: Vec<u8> = pending.drain(..=pos).collect();
                            let s = String::from_utf8_lossy(&line).trim().to_string();
                            if !s.is_empty() && tx.send(s).is_err() { return; }
                        }
                        if pending.len() > 64 * 1024 { pending.clear(); }
                    }
                }
            }
            if !pending.is_empty() {
                let _ = tx.send(String::from_utf8_lossy(&pending).trim().to_string());
            }
        });
    }
    let mut stderr_thread = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut keep: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        keep.extend_from_slice(&chunk[..n]);
                        if keep.len() > 8192 { keep.drain(..keep.len() - 8192); }
                    }
                }
            }
            String::from_utf8_lossy(&keep).into_owned()
        })
    });
    let mut stopped = false;
    let mut last_watch = Instant::now();
    let result = loop {
        while let Ok(line) = rx.try_recv() { on_line(&line); }
        if ctl.cancelled.load(Ordering::Relaxed) {
            if stopped { unsafe { libc::kill(pid, libc::SIGCONT); } }
            let _ = child.kill();
            let _ = child.wait();
            break Err(CANCELLED.to_string());
        }
        let paused = ctl.paused.load(Ordering::Relaxed);
        if paused && !stopped {
            unsafe { libc::kill(pid, libc::SIGSTOP); }
            stopped = true;
        } else if !paused && stopped {
            unsafe { libc::kill(pid, libc::SIGCONT); }
            stopped = false;
        }
        if let Some((dir, cap)) = watch {
            if last_watch.elapsed() > Duration::from_millis(300) {
                last_watch = Instant::now();
                if dir_actual_bytes(dir) > cap {
                    if stopped { unsafe { libc::kill(pid, libc::SIGCONT); } }
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("archive is larger than the safety limit — stopped".to_string());
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                while let Ok(line) = rx.try_recv() { on_line(&line); }
                if status.success() { break Ok(()); }
                let stderr = stderr_thread.take().and_then(|t| t.join().ok()).unwrap_or_default();
                let detail: String = stderr.trim().chars().rev().take(300).collect::<String>()
                    .chars().rev().collect();
                break Err(if detail.is_empty() {
                    format!("tool failed ({status})")
                } else { detail });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => break Err(e.to_string()),
        }
    };
    if result.is_err() && result.as_ref().err().map(|e| e.as_str()) != Some(CANCELLED) {
        // stderr thread may still be draining; it ends with the child.
        if let Some(t) = stderr_thread.take() { let _ = t.join(); }
    }
    result
}

// ---------------------------------------------------------------------------
// Listing / browsing
// ---------------------------------------------------------------------------

fn clean_inner(name: &str) -> Option<String> {
    let n = name.replace('\\', "/");
    // Reject traversal in listings too (never present unsafe entries as openable).
    // "." and empty components are folded away so listing, children() and
    // extraction all agree on one canonical inner path.
    let mut parts: Vec<&str> = Vec::new();
    for c in n.split('/') {
        match c {
            "" | "." => {}
            ".." => return None,
            _ => parts.push(c),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

/// A raw entry name that must refuse extraction outright (not just skip):
/// absolute, drive-prefixed, or containing a `..` component.
fn raw_name_unsafe(raw: &str) -> bool {
    let n = raw.replace('\\', "/");
    let bytes = n.as_bytes();
    n.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || n.split('/').any(|c| c == "..")
}

/// Reader over a tar stream, decompressing via an external tool when the
/// format needs one (xz/zstd/bzip2). The child is killed on drop if the
/// reader is abandoned early; `finish` checks its exit status.
struct TarReader {
    inner: Option<Box<dyn Read>>,
    child: Option<Child>,
}
impl Read for TarReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            Some(r) => r.read(buf),
            None => Ok(0),
        }
    }
}
impl Drop for TarReader {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
impl TarReader {
    fn finish(mut self) -> Result<(), String> {
        drop(self.inner.take());
        if let Some(mut c) = self.child.take() {
            let status = c.wait().map_err(|e| e.to_string())?;
            if !status.success() {
                return Err(format!("decompressor failed ({status}) — archive may be corrupt"));
            }
        }
        Ok(())
    }
}

fn tar_reader(path: &Path, kind: ArchiveKind) -> Result<TarReader, String> {
    let f = fs::File::open(path).map_err(|e| e.to_string())?;
    match kind {
        ArchiveKind::Tar => Ok(TarReader { inner: Some(Box::new(f)), child: None }),
        ArchiveKind::TarGz => Ok(TarReader {
            inner: Some(Box::new(flate2::read::GzDecoder::new(f))), child: None,
        }),
        ArchiveKind::TarXz | ArchiveKind::TarZst | ArchiveKind::TarBz2 => {
            let (tool, hint) = match kind {
                ArchiveKind::TarXz => ("xz", "install xz-utils"),
                ArchiveKind::TarZst => ("zstd", "install zstd"),
                _ => ("bzip2", "install bzip2"),
            };
            let exe = which_tool(tool)
                .ok_or_else(|| format!("{tool} not found — {hint} to open this archive"))?;
            let mut cmd = Command::new(exe);
            cmd.arg("-dc").stdin(Stdio::from(f)).stdout(Stdio::piped()).stderr(Stdio::null());
            if kind == ArchiveKind::TarZst { cmd.arg("--no-progress"); }
            let mut child = cmd.spawn().map_err(|e| e.to_string())?;
            let out = child.stdout.take().ok_or("decompressor has no stdout")?;
            Ok(TarReader { inner: Some(Box::new(out)), child: Some(child) })
        }
        _ => Err("not a tar archive".into()),
    }
}

pub fn list_archive(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    match archive_kind(path).ok_or("not a supported archive")? {
        ArchiveKind::Zip => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
            check_entry_count(ar.len())?;
            let mut out = Vec::with_capacity(ar.len());
            for i in 0..ar.len() {
                let e = ar.by_index(i).map_err(|e| e.to_string())?;
                let raw = e.name().map_err(|e| e.to_string())?.to_string();
                let is_dir = e.is_dir() || raw.ends_with('/');
                if let Some(inner) = clean_inner(&raw) {
                    out.push(ArchiveEntry { inner, is_dir, size: e.size(), modified: None });
                }
            }
            Ok(out)
        }
        ArchiveKind::Ext => {
            // 7z/RAR/ISO via 7z/bsdtar CLI (media2), graceful install hint.
            let entries = crate::media2::list_ext_archive(path)?;
            check_entry_count(entries.len())?;
            Ok(entries.into_iter().filter_map(|e| clean_inner(&e.name).map(|inner| ArchiveEntry { inner, is_dir: e.is_dir, size: e.size, modified: e.modified })).collect())
        }
        kind if is_tar_kind(kind) => {
            let reader = tar_reader(path, kind)?;
            let mut ar = tar::Archive::new(reader);
            let mut out = Vec::new();
            let mut count = 0usize;
            for entry in ar.entries().map_err(|e| e.to_string())? {
                count += 1;
                check_entry_count(count)?;
                let e = entry.map_err(|e| e.to_string())?;
                let raw = e.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
                let is_dir = e.header().entry_type().is_dir() || raw.ends_with('/');
                if let Some(inner) = clean_inner(&raw) {
                    out.push(ArchiveEntry { inner, is_dir, size: e.size(), modified: e.header().mtime().ok().map(|v| v as i64) });
                }
            }
            ar.into_inner().finish()?;
            Ok(out)
        }
        _ => Err("not a supported archive".into()),
    }
}

/// Direct children of `inner_dir` ("" = archive root), synthesizing folders.
pub fn children(entries: &[ArchiveEntry], inner_dir: &str) -> Vec<ArchiveEntry> {
    let prefix = if inner_dir.is_empty() { String::new() } else { format!("{inner_dir}/") };
    let mut out: Vec<ArchiveEntry> = Vec::new();
    let mut seen_dirs = std::collections::HashSet::new();
    for e in entries {
        let Some(rest) = e.inner.strip_prefix(&prefix) else { continue };
        if rest.is_empty() { continue; }
        match rest.split_once('/') {
            Some((dir, _)) => {
                if seen_dirs.insert(dir.to_string()) {
                    out.push(ArchiveEntry { inner: format!("{prefix}{dir}"), is_dir: true, size: 0, modified: None });
                }
            }
            None => {
                // Dedupe files as well as folders: archives with duplicate
                // entries must not show the same row twice.
                if seen_dirs.insert(rest.to_string()) { out.push(e.clone()); }
            }
        }
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.inner.to_lowercase().cmp(&b.inner.to_lowercase())));
    out
}

fn safe_join(dest: &Path, inner: &str) -> Option<PathBuf> {
    let mut out = dest.to_path_buf();
    for comp in Path::new(inner).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            _ => return None, // .., /, prefix
        }
    }
    if out.starts_with(dest) { Some(out) } else { None }
}

const MAX_TOTAL_EXTRACT: u64 = 20 * 1024 * 1024 * 1024; // zip-bomb guard
const MAX_RATIO: u64 = 200;
/// Entry-count cap for listing/extraction: a crafted archive with
/// millions of tiny entries exhausts memory/inodes long before the byte
/// cap trips. Matches media2's listing cap.
pub(crate) const MAX_ARCHIVE_ENTRIES: usize = 100_000;

fn check_entry_count(count: usize) -> Result<(), String> {
    if count > MAX_ARCHIVE_ENTRIES {
        Err(format!(
            "archive has more than {MAX_ARCHIVE_ENTRIES} entries — refused for safety"
        ))
    } else {
        Ok(())
    }
}
/// Cap for opening a single entry into the temp cache.
const MAX_ENTRY_TEMP: u64 = 4 * 1024 * 1024 * 1024;

/// Create the parent folders of `out` (which must be under `dest`), refusing
/// to pass through a symlinked folder inside the destination — a planted or
/// previously-extracted link must not redirect writes outside `dest`.
fn ensure_safe_parent(dest: &Path, out: &Path) -> Result<(), String> {
    let rel = out.strip_prefix(dest).map_err(|_| "entry escapes destination".to_string())?;
    let mut cur = dest.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(format!("refusing to extract through a link inside the destination: {}", cur.display()));
            }
            Ok(md) if !md.is_dir() => {
                return Err(format!("{} exists and is not a folder", cur.display()));
            }
            Ok(_) => {}
            Err(_) => fs::create_dir(&cur).map_err(|e| e.to_string())?,
        }
    }
    Ok(())
}

/// Copy at most `cap` bytes; error (having written at most cap+1) if the
/// source yields more than the cap — header sizes can lie, this cannot.
fn copy_capped(r: &mut dyn Read, w: &mut dyn Write, cap: u64) -> Result<u64, String> {
    let n = std::io::copy(&mut r.take(cap.saturating_add(1)), w).map_err(|e| e.to_string())?;
    if n > cap { return Err("archive entry is larger than the safety limit — stopped".into()); }
    Ok(n)
}

fn set_mtime_mode(path: &Path, mtime: Option<i64>, mode: Option<u32>) {
    if let Some(mode) = mode {
        // Never restore setuid/setgid/sticky from an archive.
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777));
    }
    if let Some(mtime) = mtime {
        if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
            let times = [
                libc::timespec { tv_sec: mtime, tv_nsec: 0 },
                libc::timespec { tv_sec: mtime, tv_nsec: 0 },
            ];
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW); }
        }
    }
}

// ---------------------------------------------------------------------------
// Creation
// ---------------------------------------------------------------------------

/// Throttled progress emitter shared by create/extract.
struct Reporter<'a> {
    prog: ArchiveProgress,
    cb: &'a mut ProgressFn<'a>,
    last: Instant,
}
impl<'a> Reporter<'a> {
    fn new(total_bytes: u64, total_files: u64, cb: &'a mut ProgressFn<'a>) -> Self {
        let mut r = Reporter {
            prog: ArchiveProgress { total_bytes, total_files, ..Default::default() },
            cb,
            last: Instant::now() - Duration::from_millis(200),
        };
        r.emit(true);
        r
    }
    fn emit(&mut self, force: bool) {
        if force || self.last.elapsed() >= Duration::from_millis(60) {
            self.last = Instant::now();
            (self.cb)(&self.prog);
        }
    }
    fn current(&mut self, name: &str) {
        self.prog.current = name.to_string();
        self.emit(false);
    }
    fn add_bytes(&mut self, n: u64) {
        self.prog.done_bytes = self.prog.done_bytes.saturating_add(n);
        self.emit(false);
    }
    fn done_file(&mut self) {
        self.prog.done_files += 1;
        self.emit(false);
    }
    fn finish(&mut self) {
        if self.prog.total_bytes > 0 {
            self.prog.done_bytes = self.prog.done_bytes.max(self.prog.total_bytes);
        }
        if self.prog.total_files > 0 {
            self.prog.done_files = self.prog.done_files.max(self.prog.total_files);
        }
        self.emit(true);
    }
}

enum ScanKind {
    File { size: u64, mode: u32, mtime: i64 },
    Dir { mode: u32, mtime: i64 },
    Symlink { target: PathBuf, mtime: i64 },
}
struct ScanEntry {
    src: PathBuf,
    inner: String,
    kind: ScanKind,
}

/// Deepest folder nesting the compress scan will descend. The scan is
/// iterative (explicit stack), so this is a sanity bound on inner path
/// length, not a stack-overflow guard.
const MAX_SCAN_DEPTH: usize = 512;

fn scan_one(
    src: &Path,
    inner: String,
    out: &mut Vec<ScanEntry>,
    total_bytes: &mut u64,
    total_files: &mut u64,
) -> Result<(), String> {
    // Iterative pre-order walk (sorted children, parent before contents —
    // same order the old recursion produced) so deeply nested trees
    // cannot overflow the call stack.
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(src.to_path_buf(), inner, 0)];
    while let Some((src, inner, depth)) = stack.pop() {
        if depth > MAX_SCAN_DEPTH {
            return Err(format!(
                "{}: folder nesting is deeper than {MAX_SCAN_DEPTH} levels — cannot compress safely",
                src.display()
            ));
        }
        let md = fs::symlink_metadata(&src)
            .map_err(|e| format!("{}: {e}", src.display()))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&src).map_err(|e| format!("{}: {e}", src.display()))?;
            out.push(ScanEntry { src: src.clone(), inner, kind: ScanKind::Symlink { target, mtime: md.mtime() } });
        } else if ft.is_dir() {
            out.push(ScanEntry {
                src: src.clone(),
                inner: inner.clone(),
                kind: ScanKind::Dir { mode: md.permissions().mode(), mtime: md.mtime() },
            });
            let rd = fs::read_dir(&src)
                .map_err(|e| format!("{}: could not read folder ({e})", src.display()))?;
            // Propagate per-entry read errors: silently skipping an entry
            // (the old flatten()) would produce an archive missing files
            // with no indication anything was left out.
            let mut children: Vec<PathBuf> = Vec::new();
            for entry in rd {
                let entry = entry.map_err(|e| {
                    format!("{}: could not read folder entry ({e})", src.display())
                })?;
                children.push(entry.path());
            }
            children.sort();
            // Push reversed so children pop in sorted order.
            for child in children.into_iter().rev() {
                let name = child.file_name().and_then(|n| n.to_str()).map(|n| n.to_string()).ok_or_else(|| {
                    format!("{}: file name is not valid UTF-8 — cannot store it safely in an archive", child.display())
                })?;
                stack.push((child, format!("{inner}/{name}"), depth + 1));
            }
        } else if ft.is_file() {
            *total_bytes = total_bytes.saturating_add(md.len());
            *total_files += 1;
            out.push(ScanEntry {
                src: src.clone(),
                inner,
                kind: ScanKind::File { size: md.len(), mode: md.permissions().mode(), mtime: md.mtime() },
            });
        } else {
            return Err(format!("{}: special files (device/fifo/socket) cannot be compressed", src.display()));
        }
    }
    Ok(())
}

/// Scan all sources. Duplicate top-level names are renamed `name (2)` for
/// native formats; external 7z gets real paths, so duplicates are rejected.
fn scan_sources(
    paths: &[PathBuf],
    external: bool,
) -> Result<(Vec<ScanEntry>, u64, u64), String> {
    if paths.is_empty() {
        return Err("nothing selected to compress".into());
    }
    let mut out = Vec::new();
    let (mut total_bytes, mut total_files) = (0u64, 0u64);
    let mut used: HashSet<String> = HashSet::new();
    for src in paths {
        let name = src.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            format!("{}: cannot compress this path (no usable file name)", src.display())
        })?.to_string();
        let inner = if used.insert(name.clone()) {
            name
        } else if external {
            return Err(format!(
                "two selected items are both named “{name}” — compress them separately or rename one first (7Z/password ZIP cannot rename entries)"
            ));
        } else {
            let mut n = 2;
            loop {
                let cand = format!("{name} ({n})");
                if used.insert(cand.clone()) { break cand; }
                n += 1;
            }
        };
        scan_one(src, inner, &mut out, &mut total_bytes, &mut total_files)?;
    }
    Ok((out, total_bytes, total_files))
}

/// Unix seconds -> ZIP DateTime (UTC civil time; the extended-timestamp
/// extra field carries the exact unix time for tools that read it).
fn zip_datetime(mtime: i64) -> zip::DateTime {
    // Howard Hinnant's civil-from-days algorithm.
    let days = mtime.div_euclid(86_400);
    let secs = mtime.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    zip::DateTime::from_date_and_time(
        year.clamp(1980, 2107) as u16,
        m as u8,
        d as u8,
        (secs / 3600) as u8,
        ((secs % 3600) / 60) as u8,
        (secs % 60) as u8,
    )
    .unwrap_or_default()
}

fn zip_options(level: u8, mode: u32, mtime: i64, stored: bool) -> zip::write::FullFileOptions<'static, 'static> {
    let opts = zip::write::FileOptions::default()
        .compression_method(if stored || level == 0 {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        })
        .compression_level(if stored || level == 0 { None } else { Some(level as i64) })
        .unix_permissions(mode & 0o777)
        .last_modified_time(zip_datetime(mtime))
        .large_file(true);
    // Exact unix mtime in the extended-timestamp field when representable.
    match u32::try_from(mtime) {
        Ok(v) => opts.into_full_options().with_extended_timestamp(Some(v), None, None)
            .unwrap_or_else(|_| zip::write::FileOptions::default().into_full_options()),
        Err(_) => opts.into_full_options(),
    }
}

fn write_zip(
    out_path: &Path,
    entries: &[ScanEntry],
    level: u8,
    ctl: &OpControl,
    rep: &mut Reporter,
) -> Result<(), String> {
    let file = fs::File::create(out_path).map_err(|e| e.to_string())?;
    let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(file)).set_auto_large_file();
    let mut buf = vec![0u8; 256 * 1024];
    for e in entries {
        check_ctl(ctl)?;
        rep.current(&e.inner);
        match &e.kind {
            ScanKind::Dir { mode, mtime } => {
                zw.add_directory(&e.inner, zip_options(level, *mode, *mtime, true))
                    .map_err(|e| e.to_string())?;
            }
            ScanKind::Symlink { target, mtime } => {
                let target_s = target.to_str().ok_or_else(|| {
                    format!("{}: link target is not valid UTF-8", e.src.display())
                })?;
                zw.add_symlink(&e.inner, target_s, zip_options(level, 0o777, *mtime, true))
                    .map_err(|e| e.to_string())?;
            }
            ScanKind::File { mode, mtime, .. } => {
                zw.start_file(&e.inner, zip_options(level, *mode, *mtime, false))
                    .map_err(|e| e.to_string())?;
                let mut f = fs::File::open(&e.src)
                    .map_err(|err| format!("{}: {err}", e.src.display()))?;
                loop {
                    check_ctl(ctl)?;
                    let n = f.read(&mut buf).map_err(|err| err.to_string())?;
                    if n == 0 { break; }
                    zw.write_all(&buf[..n]).map_err(|err| err.to_string())?;
                    rep.add_bytes(n as u64);
                }
                rep.done_file();
            }
        }
    }
    let mut inner = zw.finish().map_err(|e| e.to_string())?;
    inner.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/// Reader adapter so tar writing reports progress inside large files and
/// honours pause/cancel mid-file (an io error carries the reason out).
struct CountingReader<'a, 'b> {
    inner: fs::File,
    rep: &'a mut Reporter<'b>,
    ctl: &'a OpControl,
}
impl Read for CountingReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.ctl.wait_if_paused() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, CANCELLED));
        }
        let n = self.inner.read(buf)?;
        self.rep.add_bytes(n as u64);
        Ok(n)
    }
}

fn write_tar<W: Write>(
    writer: W,
    entries: &[ScanEntry],
    ctl: &OpControl,
    rep: &mut Reporter,
) -> Result<W, String> {
    let mut builder = tar::Builder::new(writer);
    for e in entries {
        check_ctl(ctl)?;
        rep.current(&e.inner);
        let mut header = tar::Header::new_gnu();
        match &e.kind {
            ScanKind::Dir { mode, mtime } => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(mode & 0o7777);
                header.set_mtime((*mtime).max(0) as u64);
                builder.append_data(&mut header, &e.inner, std::io::empty())
                    .map_err(|e| e.to_string())?;
            }
            ScanKind::Symlink { target, mtime } => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                header.set_mtime((*mtime).max(0) as u64);
                header.set_link_name(target).map_err(|e| e.to_string())?;
                builder.append_data(&mut header, &e.inner, std::io::empty())
                    .map_err(|e| e.to_string())?;
            }
            ScanKind::File { size, mode, mtime } => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(*size);
                header.set_mode(mode & 0o7777);
                header.set_mtime((*mtime).max(0) as u64);
                let f = fs::File::open(&e.src)
                    .map_err(|err| format!("{}: {err}", e.src.display()))?;
                // Cap at the scanned size: if the file grows mid-read the
                // archive stays consistent; if it shrinks, tar errors.
                let reader = CountingReader { inner: f, rep, ctl }.take(*size);
                match builder.append_data(&mut header, &e.inner, reader) {
                    Ok(()) => {}
                    Err(_err) if ctl.cancelled.load(Ordering::Relaxed) => {
                        return Err(CANCELLED.into());
                    }
                    Err(err) => return Err(format!("{}: {err}", e.src.display())),
                }
                rep.done_file();
            }
        }
    }
    builder.finish().map_err(|e| e.to_string())?;
    builder.into_inner().map_err(|e| e.to_string())
}

/// TAR through an external compressor (xz/zstd/bzip2): tar stream is
/// written to the child's stdin on this thread while a side thread drains
/// stdout into the output file, so neither pipe can deadlock.
fn write_tar_external(
    out_path: &Path,
    tool: &str,
    level: u8,
    entries: &[ScanEntry],
    ctl: &OpControl,
    rep: &mut Reporter,
) -> Result<(), String> {
    let exe = which_tool(tool).ok_or_else(|| format!("{tool} not found"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("-c").arg(format!("-{level}"));
    if tool == "zstd" {
        cmd.arg("--no-progress").arg("-q");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut child_out = child.stdout.take().ok_or("compressor has no stdout")?;
    let out_file = fs::File::create(out_path).map_err(|e| e.to_string())?;
    let drain = std::thread::spawn(move || {
        let mut w = std::io::BufWriter::new(out_file);
        let r = std::io::copy(&mut child_out, &mut w);
        r.and_then(|_| w.flush())
    });
    let stdin = child.stdin.take().ok_or("compressor has no stdin")?;
    let write_result = write_tar(std::io::BufWriter::new(stdin), entries, ctl, rep)
        .and_then(|mut w| w.flush().map_err(|e| e.to_string()));
    // Dropping stdin (inside the BufWriter above) signals EOF; on cancel
    // or error kill the child so the drain thread can finish.
    if write_result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let drain_result = drain.join().map_err(|_| "compressor thread failed".to_string())?;
    write_result?;
    drain_result.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("{tool} failed ({status})"));
    }
    Ok(())
}

fn seven_zip_level(level: u8) -> u8 {
    match level {
        0 => 0,
        1 => 1,
        2 | 3 => 3,
        4..=6 => 5,
        7 => 7,
        _ => 9,
    }
}

/// Argument for one top-level source name passed to 7-Zip. 7z treats
/// `*`/`?` in a file argument as a wildcard pattern even after `--`, so
/// a name containing them could silently pull in *other* files that
/// match the pattern — refuse it with a clear error instead. (Names
/// nested inside a selected folder are fine: 7z stores those literally.)
/// A dash-leading name is passed as `./name` so 7z cannot read it as a
/// switch.
fn seven_zip_source_arg(name: &str) -> Result<String, String> {
    if name.contains(['*', '?']) {
        return Err(format!(
            "“{name}” contains a wildcard character (* or ?) — 7-Zip would treat it as a pattern and may include other files. Rename it first, or use ZIP/TAR format"
        ));
    }
    if name.starts_with('-') {
        Ok(format!("./{name}"))
    } else {
        Ok(name.to_string())
    }
}

/// Create via external 7-Zip (7Z always; ZIP when password/split asked).
/// Sources sharing one parent are passed by name from that folder (links
/// preserved with -snl); mixed parents are staged as symlinks and 7z
/// dereferences them (inner links are then stored as content — noted in
/// the dialog warning only for the common case, this is the fallback).
fn create_with_7z(
    paths: &[PathBuf],
    tmp_out: &Path,
    opts: &CompressOptions,
    total_bytes: u64,
    total_files: u64,
    ctl: &OpControl,
    rep: &mut Reporter,
) -> Result<(), String> {
    let exe = seven_zip_tool().ok_or("7Z needs 7-Zip — install p7zip-full")?;
    // Validate top-level names before creating any staging folder.
    let source_args: Vec<String> = paths
        .iter()
        .map(|p| seven_zip_source_arg(&p.file_name().unwrap_or_default().to_string_lossy()))
        .collect::<Result<_, _>>()?;
    let parents: HashSet<Option<PathBuf>> =
        paths.iter().map(|p| p.parent().map(|x| x.to_path_buf())).collect();
    let (work_dir, _names, staging): (PathBuf, Vec<String>, Option<PathBuf>) =
        if parents.len() == 1 {
            let parent = paths[0].parent().map(|p| p.to_path_buf())
                .ok_or("selected item has no parent folder")?;
            let names = paths.iter()
                .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
                .collect();
            (parent, names, None)
        } else {
            let stage_parent = tmp_out.parent().ok_or("no destination folder")?;
            let stage = unique_temp_dir(stage_parent, "7z-stage")?;
            let mut names = Vec::new();
            for p in paths {
                let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let abs = if p.is_absolute() { p.clone() } else {
                    std::env::current_dir().unwrap_or_default().join(p)
                };
                std::os::unix::fs::symlink(&abs, stage.join(&name))
                    .map_err(|e| e.to_string())?;
                names.push(name);
            }
            (stage.clone(), names, Some(stage))
        };
    let mut cmd = Command::new(&exe);
    cmd.arg("a").arg("-y").arg("-bsp1").arg("-bso1").arg("-bse2");
    match opts.format {
        CompressFormat::SevenZip => {
            cmd.arg("-t7z");
            if opts.password.is_some() {
                cmd.arg("-mhe=on"); // encrypt file names too
            }
        }
        CompressFormat::Zip => {
            cmd.arg("-tzip");
            if opts.password.is_some() {
                cmd.arg("-mem=AES256");
            }
        }
        _ => return Err("internal: 7z used for a non-7z format".into()),
    }
    cmd.arg(format!("-mx={}", seven_zip_level(opts.level)));
    if staging.is_none() {
        cmd.arg("-snl"); // store symlinks as links, don't follow them
    }
    if let Some(pw) = &opts.password {
        // 7-Zip CLI takes the password as an argument; the dialog warns
        // that other local users could see it in the process list.
        cmd.arg(format!("-p{pw}"));
    }
    if let Some(mb) = opts.split_mb {
        cmd.arg(format!("-v{mb}m"));
    }
    cmd.arg("--").arg(tmp_out);
    for n in &source_args {
        cmd.arg(n);
    }
    cmd.current_dir(&work_dir);
    let mut on_line = |line: &str| {
        // -bsp1 progress lines look like " 42% 3 - folder/file.txt"
        let t = line.trim_start();
        if let Some(pct_end) = t.find('%') {
            if let Ok(pct) = t[..pct_end].trim().parse::<u64>() {
                if pct <= 100 {
                    rep.prog.done_bytes = total_bytes.saturating_mul(pct) / 100;
                    rep.prog.done_files = total_files.saturating_mul(pct) / 100;
                    let rest = t[pct_end + 1..].trim();
                    if let Some((_, name)) = rest.split_once(" - ") {
                        rep.prog.current = name.trim().to_string();
                    }
                    rep.emit(false);
                }
            }
        }
    };
    let result = run_child_monitored(&mut cmd, ctl, None, &mut on_line);
    if let Some(stage) = staging {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// Create an archive at `dest` (full file name incl. extension; split
/// parts become `dest.001`, `dest.002`, …). Never overwrites: `dest`
/// must not exist. Returns the created file(s).
pub fn create_archive(
    paths: &[PathBuf],
    dest: &Path,
    opts: &CompressOptions,
    ctl: &OpControl,
    progress: &mut ProgressFn,
) -> Result<Vec<PathBuf>, String> {
    let mut opts = opts.clone();
    opts.level = opts.level.min(9);
    if opts.password.as_deref() == Some("") {
        opts.password = None;
    }
    if opts.password.is_some() && !opts.format.supports_password() {
        return Err(format!("{} does not support passwords", opts.format.label()));
    }
    if let Some(mb) = opts.split_mb {
        if !opts.format.supports_split() {
            return Err(format!("{} does not support splitting", opts.format.label()));
        }
        if mb == 0 {
            return Err("split size must be at least 1 MB".into());
        }
    }
    if let Some(hint) = opts.format.missing_tool_hint(&opts) {
        return Err(hint);
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty())
        .ok_or("destination has no parent folder")?;
    if !parent.is_dir() {
        return Err(format!("{} is not a folder", parent.display()));
    }
    let dest_name = dest.file_name().and_then(|n| n.to_str())
        .ok_or("destination file name is not valid UTF-8")?.to_string();
    if fs::symlink_metadata(dest).is_ok() {
        return Err(format!("{} already exists — not overwriting", dest.display()));
    }
    if opts.split_mb.is_some()
        && fs::symlink_metadata(format!("{}.001", dest.display())).is_ok()
    {
        return Err(format!("{}.001 already exists — not overwriting", dest.display()));
    }
    let external = opts.format == CompressFormat::SevenZip
        || (opts.format == CompressFormat::Zip
            && (opts.password.is_some() || opts.split_mb.is_some()));
    let (entries, total_bytes, total_files) = scan_sources(paths, external)?;
    let mut rep = Reporter::new(total_bytes, total_files, progress);
    let tmp_dir = unique_temp_dir(parent, "compress")?;
    let tmp_out = tmp_dir.join(&dest_name);
    let result = (|| -> Result<Vec<PathBuf>, String> {
        match opts.format {
            CompressFormat::Zip if !external => {
                write_zip(&tmp_out, &entries, opts.level, ctl, &mut rep)?;
            }
            CompressFormat::Tar => {
                let f = fs::File::create(&tmp_out).map_err(|e| e.to_string())?;
                let mut w = write_tar(std::io::BufWriter::new(f), &entries, ctl, &mut rep)?;
                w.flush().map_err(|e| e.to_string())?;
            }
            CompressFormat::TarGz => {
                let f = fs::File::create(&tmp_out).map_err(|e| e.to_string())?;
                let gz = flate2::write::GzEncoder::new(
                    std::io::BufWriter::new(f),
                    flate2::Compression::new(opts.level as u32),
                );
                let gz = write_tar(gz, &entries, ctl, &mut rep)?;
                let mut w = gz.finish().map_err(|e| e.to_string())?;
                w.flush().map_err(|e| e.to_string())?;
            }
            CompressFormat::TarXz => {
                write_tar_external(&tmp_out, "xz", opts.level, &entries, ctl, &mut rep)?;
            }
            CompressFormat::TarZst => {
                write_tar_external(&tmp_out, "zstd", opts.level, &entries, ctl, &mut rep)?;
            }
            CompressFormat::TarBz2 => {
                write_tar_external(&tmp_out, "bzip2", opts.level.max(1), &entries, ctl, &mut rep)?;
            }
            CompressFormat::Zip | CompressFormat::SevenZip => {
                create_with_7z(paths, &tmp_out, &opts, total_bytes, total_files, ctl, &mut rep)?;
            }
        }
        check_ctl(ctl)?;
        // Collect outputs (one file, or split parts dest.001, dest.002, …).
        let mut outputs: Vec<PathBuf> = Vec::new();
        if opts.split_mb.is_some() {
            let mut parts: Vec<PathBuf> = fs::read_dir(&tmp_dir)
                .map_err(|e| e.to_string())?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().map(|n| {
                        let n = n.to_string_lossy();
                        n.len() > dest_name.len() && n.starts_with(&dest_name)
                    }).unwrap_or(false)
                })
                .collect();
            parts.sort();
            if parts.is_empty() {
                return Err("7-Zip produced no split parts".into());
            }
            for part in parts {
                let suffix = part.file_name().unwrap().to_string_lossy()[dest_name.len()..]
                    .to_string();
                outputs.push(PathBuf::from(format!("{}{suffix}", dest.display())));
            }
            // Move parts out; roll back already-moved parts on failure.
            let mut moved: Vec<PathBuf> = Vec::new();
            let part_srcs: Vec<PathBuf> = outputs.iter()
                .map(|o| tmp_dir.join(o.file_name().unwrap()))
                .collect();
            for (src, dst) in part_srcs.iter().zip(outputs.iter()) {
                if let Err(e) = move_no_replace(src, dst) {
                    for m in &moved {
                        let _ = fs::remove_file(m);
                    }
                    return Err(e);
                }
                moved.push(dst.clone());
            }
            Ok(outputs)
        } else {
            if !tmp_out.is_file() {
                return Err("archive creation produced no file".into());
            }
            move_no_replace(&tmp_out, dest)?;
            Ok(vec![dest.to_path_buf()])
        }
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    let created = result?;
    rep.finish();
    Ok(created)
}

#[allow(dead_code)]
/// Back-compat simple ZIP creation (palette / quick action).
pub fn create_zip(paths: &[PathBuf], dest: &Path) -> Result<(), String> {
    let ctl = OpControl::new();
    create_archive(paths, dest, &CompressOptions::new(CompressFormat::Zip), &ctl, &mut |_| {})
        .map(|_| ())
}

// ---------------------------------------------------------------------------
// Extraction (staging + validation + no-overwrite commit)
// ---------------------------------------------------------------------------

/// Effective byte cap: absolute ceiling, and a ratio guard against
/// archive bombs (with a floor so small, very compressible archives
/// of e.g. zero-filled files still extract).
fn extract_cap(archive_path: &Path) -> u64 {
    let mut archive_size = fs::metadata(archive_path).map(|m| m.len()).unwrap_or(0);
    // Split archive: the ratio guard must see every part's size, not
    // just the first part's, or a legitimately large split archive
    // trips the cap.
    let name = archive_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(base) = name.strip_suffix(".001") {
        if let Some(parent) = archive_path.parent() {
            if let Ok(rd) = fs::read_dir(parent) {
                let mut total = 0u64;
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if let Some(suffix) = n.strip_prefix(base).and_then(|s| s.strip_prefix('.')) {
                        if suffix.len() == 3 && suffix.bytes().all(|b| b.is_ascii_digit()) {
                            total = total.saturating_add(e.metadata().map(|m| m.len()).unwrap_or(0));
                        }
                    }
                }
                archive_size = archive_size.max(total);
            }
        }
    }
    MAX_TOTAL_EXTRACT.min((archive_size.saturating_mul(MAX_RATIO)).max(1024 * 1024 * 1024))
}

/// Tracks entry-name collisions while extracting into staging.
#[derive(Default)]
struct NameValidator {
    files: HashSet<String>,
    dirs: HashSet<String>,
}
impl NameValidator {
    fn check_ancestors(&self, inner: &str) -> Result<(), String> {
        // One entry with thousands of path components would create
        // thousands of folders; cap depth like the compress scan does.
        if inner.matches('/').count() > MAX_SCAN_DEPTH {
            return Err(format!(
                "archive entry path is deeper than {MAX_SCAN_DEPTH} levels — refused"
            ));
        }
        let mut prefix = String::new();
        let parts: Vec<&str> = inner.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() { prefix.push('/'); }
            prefix.push_str(part);
            if self.files.contains(&prefix) {
                return Err(format!("archive entry “{inner}” is inside file entry “{prefix}” — refused"));
            }
        }
        Ok(())
    }
    fn add_dir(&mut self, inner: &str) -> Result<(), String> {
        self.check_ancestors(inner)?;
        if self.files.contains(inner) {
            return Err(format!("archive has both a file and a folder named “{inner}” — refused"));
        }
        // Record implicit parents as dirs too.
        let mut prefix = String::new();
        for part in inner.split('/') {
            if !prefix.is_empty() { prefix.push('/'); }
            prefix.push_str(part);
            if self.files.contains(&prefix) {
                return Err(format!("archive entry “{inner}” is inside file entry “{prefix}” — refused"));
            }
            self.dirs.insert(prefix.clone());
        }
        Ok(())
    }
    fn add_file(&mut self, inner: &str) -> Result<(), String> {
        self.check_ancestors(inner)?;
        if self.files.contains(inner) {
            return Err(format!("archive contains “{inner}” twice — refused"));
        }
        if self.dirs.contains(inner) {
            return Err(format!("archive has both a folder and a file named “{inner}” — refused"));
        }
        // Implicit parent dirs.
        let mut prefix = String::new();
        let parts: Vec<&str> = inner.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() { prefix.push('/'); }
            prefix.push_str(part);
            self.dirs.insert(prefix.clone());
        }
        self.files.insert(inner.to_string());
        Ok(())
    }
}

/// Would a symlink at `inner` (inside staging) pointing to `target`
/// stay inside the staging tree? Absolute targets never do, and any
/// `..` component is refused outright: lexical depth counting is not
/// containment once links chain — e.g. `p/q -> ..` (lexically the root)
/// plus `r -> p/q/../..` resolves *above* the root, because `p/q`
/// resolves first and the following `..` climbs from there. With no
/// `..` and no absolute target, every link in a chain only descends,
/// so the chain cannot leave the tree.
fn symlink_stays_inside(_inner: &str, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    target.components().all(|comp| {
        matches!(comp, Component::Normal(_) | Component::CurDir)
    })
}

/// Chunked copy with progress, pause/cancel and a hard byte cap
/// (actual bytes counted — header sizes can lie).
fn copy_progress_capped(
    r: &mut dyn Read,
    w: &mut dyn Write,
    cap: u64,
    ctl: &OpControl,
    rep: &mut Reporter,
) -> Result<u64, String> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        check_ctl(ctl)?;
        let want = ((cap - done).saturating_add(1)).min(buf.len() as u64) as usize;
        if want == 0 {
            return Err("archive is larger than the safety limit — stopped".into());
        }
        let n = r.read(&mut buf[..want]).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        done += n as u64;
        if done > cap {
            return Err("archive is larger than the safety limit — stopped".into());
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        rep.add_bytes(n as u64);
    }
    Ok(done)
}

struct ExtractState {
    validator: NameValidator,
    cap: u64,
    actual: u64,
    files: usize,
    /// (path, mtime, mode) for dirs, applied after extraction so a
    /// read-only folder cannot block its own contents.
    dir_meta: Vec<(PathBuf, Option<i64>, Option<u32>)>,
}
impl ExtractState {
    fn remaining(&self) -> u64 { self.cap.saturating_sub(self.actual) }
}

fn extract_zip_into(
    path: &Path,
    staging: &Path,
    ctl: &OpControl,
    rep: &mut Reporter,
    st: &mut ExtractState,
) -> Result<(), String> {
    let f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
    check_entry_count(ar.len())?;
    // Totals from headers (progress only; the cap uses actual bytes).
    let (mut total_bytes, mut total_files) = (0u64, 0u64);
    for i in 0..ar.len() {
        if let Ok(e) = ar.by_index(i) {
            if !e.is_dir() {
                total_bytes = total_bytes.saturating_add(e.size());
                total_files += 1;
            }
        }
    }
    rep.prog.total_bytes = total_bytes;
    rep.prog.total_files = total_files;
    rep.emit(true);
    for i in 0..ar.len() {
        check_ctl(ctl)?;
        let mut entry = ar.by_index(i).map_err(|e| e.to_string())?;
        let raw = entry.name().map_err(|e| e.to_string())?.to_string();
        if raw_name_unsafe(&raw) {
            return Err(format!("unsafe entry name “{raw}” — extraction refused"));
        }
        let Some(inner) = clean_inner(&raw) else { continue };
        if entry.encrypted() {
            return Err("this ZIP is password-protected — extracting encrypted archives is not supported yet".into());
        }
        rep.current(&inner);
        let out = safe_join(staging, &inner).ok_or("entry escapes destination")?;
        let mode = entry.unix_mode();
        let mtime = entry.last_modified().and_then(|d| {
            // ZIP naive time treated as UTC for display purposes.
            let (y, mo, da) = (d.year() as i64, d.month() as i64, d.day() as i64);
            let days = days_from_civil(y, mo, da);
            Some(days * 86_400 + d.hour() as i64 * 3600 + d.minute() as i64 * 60 + d.second() as i64)
        });
        if entry.is_dir() || raw.ends_with('/') {
            st.validator.add_dir(&inner)?;
            ensure_safe_parent(staging, &out)?;
            if fs::symlink_metadata(&out).is_err() {
                fs::create_dir(&out).map_err(|e| e.to_string())?;
            }
            st.dir_meta.push((out, mtime, mode.map(|m| m & 0o777)));
        } else if entry.is_symlink() {
            st.validator.add_file(&inner)?;
            let mut target_s = String::new();
            entry.by_ref().take(64 * 1024).read_to_string(&mut target_s)
                .map_err(|e| e.to_string())?;
            let target = PathBuf::from(target_s.trim());
            if !symlink_stays_inside(&inner, &target) {
                return Err(format!("link “{inner}” points outside the destination — refused"));
            }
            ensure_safe_parent(staging, &out)?;
            std::os::unix::fs::symlink(&target, &out).map_err(|e| e.to_string())?;
            set_mtime_mode(&out, mtime, None);
            st.files += 1;
            rep.done_file();
        } else {
            // Reject non-regular unix types (fifo/device/socket).
            if let Some(m) = mode {
                let kind = m & 0o170000;
                if kind != 0 && kind != 0o100000 {
                    return Err(format!("entry “{inner}” is not a regular file — refused"));
                }
            }
            st.validator.add_file(&inner)?;
            ensure_safe_parent(staging, &out)?;
            let mut w = fs::File::create(&out).map_err(|e| e.to_string())?;
            let n = copy_progress_capped(&mut entry, &mut w, st.remaining(), ctl, rep)?;
            st.actual += n;
            drop(w);
            set_mtime_mode(&out, mtime, mode.map(|m| m & 0o777));
            st.files += 1;
            rep.done_file();
        }
    }
    Ok(())
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn extract_tar_into(
    path: &Path,
    kind: ArchiveKind,
    staging: &Path,
    ctl: &OpControl,
    rep: &mut Reporter,
    st: &mut ExtractState,
) -> Result<(), String> {
    // Tar totals are unknown without a pre-pass (would double decompress
    // time); progress shows done bytes/files, speed and elapsed.
    let reader = tar_reader(path, kind)?;
    let mut ar = tar::Archive::new(reader);
    let mut count = 0usize;
    for entry in ar.entries().map_err(|e| e.to_string())? {
        check_ctl(ctl)?;
        count += 1;
        check_entry_count(count)?;
        let mut entry = entry.map_err(|e| e.to_string())?;
        let raw = entry.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
        if raw_name_unsafe(&raw) {
            return Err(format!("unsafe entry name “{raw}” — extraction refused"));
        }
        let Some(inner) = clean_inner(&raw) else { continue };
        rep.current(&inner);
        let out = safe_join(staging, &inner).ok_or("entry escapes destination")?;
        let header = entry.header().clone();
        let entry_type = header.entry_type();
        let mode = header.mode().ok();
        let mtime = header.mtime().ok().map(|v| v as i64);
        if entry_type.is_dir() || raw.ends_with('/') {
            st.validator.add_dir(&inner)?;
            ensure_safe_parent(staging, &out)?;
            if fs::symlink_metadata(&out).is_err() {
                fs::create_dir(&out).map_err(|e| e.to_string())?;
            }
            st.dir_meta.push((out, mtime, mode));
        } else if entry_type.is_symlink() {
            st.validator.add_file(&inner)?;
            let target = header.link_name().ok().flatten()
                .ok_or_else(|| format!("link “{inner}” has no target — refused"))?
                .into_owned();
            if !symlink_stays_inside(&inner, &target) {
                return Err(format!("link “{inner}” points outside the destination — refused"));
            }
            ensure_safe_parent(staging, &out)?;
            std::os::unix::fs::symlink(&target, &out).map_err(|e| e.to_string())?;
            set_mtime_mode(&out, mtime, None);
            st.files += 1;
            rep.done_file();
        } else if entry_type.is_hard_link() {
            st.validator.add_file(&inner)?;
            let target_raw = header.link_name().ok().flatten()
                .ok_or_else(|| format!("hard link “{inner}” has no target — refused"))?
                .to_string_lossy().into_owned();
            if raw_name_unsafe(&target_raw) {
                return Err(format!("hard link “{inner}” points outside — refused"));
            }
            let target_inner = clean_inner(&target_raw)
                .ok_or_else(|| format!("hard link “{inner}” has a bad target — refused"))?;
            if !st.validator.files.contains(&target_inner) {
                return Err(format!(
                    "hard link “{inner}” targets “{target_inner}” which was not extracted first — refused"
                ));
            }
            let target_path = safe_join(staging, &target_inner).ok_or("entry escapes destination")?;
            ensure_safe_parent(staging, &out)?;
            fs::hard_link(&target_path, &out).map_err(|e| e.to_string())?;
            st.files += 1;
            rep.done_file();
        } else if entry_type.is_file() || entry_type == tar::EntryType::Continuous {
            st.validator.add_file(&inner)?;
            ensure_safe_parent(staging, &out)?;
            let mut w = fs::File::create(&out).map_err(|e| e.to_string())?;
            let n = copy_progress_capped(&mut entry, &mut w, st.remaining(), ctl, rep)?;
            st.actual += n;
            drop(w);
            set_mtime_mode(&out, mtime, mode);
            st.files += 1;
            rep.done_file();
        } else {
            // GNU long-name/link extensions are consumed by the tar crate
            // itself; anything else here (fifo, device, pax global…)
            // that carries a name is refused rather than materialised.
            if entry_type == tar::EntryType::XGlobalHeader
                || entry_type == tar::EntryType::XHeader
            {
                continue;
            }
            return Err(format!("entry “{inner}” has an unsupported type — refused"));
        }
    }
    ar.into_inner().finish()
}

/// Link targets from `7z l -slt`: inner path -> (target, is_hard).
/// media2's listing only flags links; targets let us recreate safe
/// links ourselves after excluding them from the external extraction.
fn seven_zip_link_targets(path: &Path) -> HashMap<String, (String, bool)> {
    let mut out = HashMap::new();
    let Some(exe) = seven_zip_tool() else { return out };
    let output = Command::new(exe).args(["l", "-slt"]).arg(path)
        .stdin(Stdio::null()).stderr(Stdio::null()).output();
    let Ok(output) = output else { return out };
    let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    for block in text.split("\n\n") {
        let (mut name, mut target) = (None, None);
        for line in block.lines() {
            let Some((key, value)) = line.split_once(" = ") else { continue };
            match key.trim() {
                "Path" => name = Some(value.trim().to_string()),
                "Symbolic Link" => target = Some((value.trim().to_string(), false)),
                "Hard Link" => target = Some((value.trim().to_string(), true)),
                _ => {}
            }
        }
        if let (Some(name), Some(target)) = (name, target) {
            if let Some(inner) = clean_inner(&name) {
                out.insert(inner, target);
            }
        }
    }
    out
}

/// Learn one link entry's target by extracting *only that entry* into
/// its own fresh folder (no other entry can be written through it).
/// Returns the target if 7z materialised it as a symlink.
fn isolated_link_target(
    archive: &Path,
    inner: &str,
    parent: &Path,
    ctl: &OpControl,
) -> Option<PathBuf> {
    let exe = seven_zip_tool()?;
    let dir = unique_temp_dir(parent, "link-probe").ok()?;
    let abs_archive = if archive.is_absolute() { archive.to_path_buf() } else {
        std::env::current_dir().unwrap_or_default().join(archive)
    };
    let mut cmd = Command::new(exe);
    cmd.args(["x", "-y"]).arg(format!("-o{}", dir.display()))
        .arg(format!("-i!{inner}")).arg("--").arg(&abs_archive);
    let mut noop = |_: &str| {};
    let ok = run_child_monitored(&mut cmd, ctl, Some((&dir, 16 * 1024 * 1024)), &mut noop).is_ok();
    let target = if ok {
        let extracted = safe_join(&dir, inner)?;
        match fs::symlink_metadata(&extracted) {
            Ok(md) if md.file_type().is_symlink() => fs::read_link(&extracted).ok(),
            _ => None,
        }
    } else {
        None
    };
    let _ = fs::remove_dir_all(&dir);
    target
}

/// Refuse an external archive whose *raw* listing (names exactly as the
/// tool reported them) contains an unsafe name or too many entries.
/// This must run on the raw listing, before the extraction tool sees
/// the archive: the cleaned listing strips a leading `/` and drops
/// `..` entries, which would hide exactly the entries the tool would
/// then write outside staging.
fn check_ext_raw_entries(entries: &[crate::media2::ExtArchiveEntry]) -> Result<(), String> {
    check_entry_count(entries.len())?;
    for e in entries {
        if raw_name_unsafe(&e.name) {
            return Err(format!("unsafe entry name “{}” — extraction refused", e.name));
        }
    }
    Ok(())
}

/// External formats (7Z/RAR/ISO/split): raw-listed and validated first,
/// extracted into staging by 7z/bsdtar under a live size cap with
/// cancel, then the staging tree is checked against the listing
/// before commit.
fn extract_ext_into(
    path: &Path,
    staging: &Path,
    ctl: &OpControl,
    rep: &mut Reporter,
    st: &mut ExtractState,
) -> Result<(), String> {
    let entries = crate::media2::list_ext_archive_raw(path)?;
    check_ext_raw_entries(&entries)?;
    let (mut total_bytes, mut total_files) = (0u64, 0u64);
    let mut expected_files: HashSet<String> = HashSet::new();
    let mut expected_dirs: HashSet<String> = HashSet::new();
    let mut links: Vec<String> = Vec::new();
    for e in &entries {
        if raw_name_unsafe(&e.name) {
            return Err(format!("unsafe entry name “{}” — extraction refused", e.name));
        }
        let Some(inner) = clean_inner(&e.name) else { continue };
        if e.is_link {
            // Link entries are excluded from the external extraction
            // (a link followed by a file under it is the classic escape,
            // and external tools give no per-entry control); safe links
            // are recreated by us afterwards from the listing targets.
            st.validator.add_file(&inner)?;
            total_files += 1;
            links.push(inner);
            continue;
        }
        if e.is_dir {
            st.validator.add_dir(&inner)?;
            expected_dirs.insert(inner);
        } else {
            st.validator.add_file(&inner)?;
            total_bytes = total_bytes.saturating_add(e.size);
            total_files += 1;
            expected_files.insert(inner);
        }
    }
    if total_bytes > st.cap {
        return Err("archive is larger than the safety limit — stopped".into());
    }
    for d in &st.validator.dirs {
        expected_dirs.insert(d.clone());
    }
    rep.prog.total_bytes = total_bytes;
    rep.prog.total_files = total_files;
    rep.emit(true);
    if links.iter().any(|n| n.contains(['*', '?', '!', '[', ']'])) {
        return Err("archive contains a link entry whose name cannot be safely excluded — refused".into());
    }
    let abs_archive = if path.is_absolute() { path.to_path_buf() } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut cmd;
    if let Some(exe) = seven_zip_tool() {
        cmd = Command::new(exe);
        cmd.args(["x", "-y", "-bsp1", "-bso1", "-bse2"])
            .arg(format!("-o{}", staging.display()));
        for link in &links {
            cmd.arg(format!("-x!{link}"));
        }
        cmd.arg("--").arg(&abs_archive);
    } else if let Some(exe) = which_tool("bsdtar") {
        cmd = Command::new(exe);
        cmd.args(["-x", "-f"]).arg(&abs_archive)
            .arg("-C").arg(staging)
            .args(["--no-same-owner", "--no-same-permissions", "-v"]);
        for link in &links {
            cmd.arg("--exclude").arg(link);
        }
    } else {
        return Err("Install p7zip-full or libarchive-tools for 7z/RAR/ISO archives".into());
    }
    let mut on_line = |line: &str| {
        let t = line.trim_start();
        if let Some(pct_end) = t.find('%') {
            if let Ok(pct) = t[..pct_end].trim().parse::<u64>() {
                if pct <= 100 {
                    rep.prog.done_bytes = total_bytes.saturating_mul(pct) / 100;
                    rep.prog.done_files = total_files.saturating_mul(pct) / 100;
                    rep.emit(false);
                    return;
                }
            }
        }
        // bsdtar -v prints one name per line.
        if expected_files.contains(t) || expected_dirs.contains(t.trim_end_matches('/')) {
            rep.prog.current = t.trim_end_matches('/').to_string();
            rep.emit(false);
        }
    };
    run_child_monitored(&mut cmd, ctl, Some((staging, st.cap)), &mut on_line)?;
    // Validate the staging tree against the listing before commit.
    let mut stack = vec![staging.to_path_buf()];
    let mut seen_files = 0usize;
    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            let p = item.path();
            let rel = p.strip_prefix(staging).unwrap().to_string_lossy().replace('\\', "/");
            let md = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            if md.file_type().is_symlink() {
                return Err(format!("extracted link “{rel}” was not in the archive listing — refused"));
            } else if md.is_dir() {
                if !expected_dirs.contains(&rel) {
                    return Err(format!("extracted folder “{rel}” was not in the archive listing — refused"));
                }
                stack.push(p);
            } else if md.is_file() {
                if !expected_files.contains(&rel) {
                    return Err(format!("extracted file “{rel}” was not in the archive listing — refused"));
                }
                st.actual = st.actual.saturating_add(md.len());
                if st.actual > st.cap {
                    return Err("archive is larger than the safety limit — stopped".into());
                }
                seen_files += 1;
            } else {
                return Err(format!("extracted entry “{rel}” is not a regular file — refused"));
            }
        }
    }
    // Recreate safe links ourselves; escaping targets refuse the whole
    // extraction (same policy as native formats). Links whose target
    // the listing cannot tell us (bsdtar-only) are dropped, not guessed.
    if !links.is_empty() {
        let targets = seven_zip_link_targets(path);
        for inner in &links {
            // Target from listing fields when present; otherwise probe
            // the single entry in isolation (7z -slt often omits it).
            let probed;
            let (target, is_hard) = match targets.get(inner) {
                Some((t, h)) => (t.clone(), *h),
                None => match staging.parent()
                    .and_then(|parent| isolated_link_target(path, inner, parent, ctl))
                {
                    Some(t) => {
                        probed = t.to_string_lossy().into_owned();
                        (probed, false)
                    }
                    None => continue, // unknown target: drop, never guess
                },
            };
            let target = &target;
            let out = safe_join(staging, inner).ok_or("entry escapes destination")?;
            ensure_safe_parent(staging, &out)?;
            if is_hard {
                if raw_name_unsafe(target) {
                    return Err(format!("hard link “{inner}” points outside — refused"));
                }
                let target_inner = clean_inner(target)
                    .ok_or_else(|| format!("hard link “{inner}” has a bad target — refused"))?;
                if !expected_files.contains(&target_inner) {
                    return Err(format!("hard link “{inner}” targets a file not in the archive — refused"));
                }
                let target_path = safe_join(staging, &target_inner).ok_or("entry escapes destination")?;
                fs::hard_link(&target_path, &out).map_err(|e| e.to_string())?;
            } else {
                let target_path = PathBuf::from(target);
                if !symlink_stays_inside(inner, &target_path) {
                    return Err(format!("link “{inner}” points outside the destination — refused"));
                }
                std::os::unix::fs::symlink(&target_path, &out).map_err(|e| e.to_string())?;
            }
            seen_files += 1;
        }
    }
    st.files = seen_files;
    rep.prog.done_bytes = st.actual;
    rep.prog.done_files = seen_files as u64;
    Ok(())
}

/// Move a validated staging tree into `dest` without overwriting
/// anything. Rolls back already-moved items if a later one conflicts.
fn commit_staging(staging: &Path, dest: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dest) {
        Err(_) => {
            // Fast path: whole-tree rename (same filesystem by design).
            fs::rename(staging, dest)
                .map_err(|e| format!("cannot move extracted files into {}: {e}", dest.display()))?;
            // Staging is private (0700) while extracting; the committed
            // folder gets the normal folder mode.
            let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o755));
            Ok(())
        }
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {
            let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new(); // (in dest, back in staging)
            let children: Vec<PathBuf> = fs::read_dir(staging)
                .map_err(|e| e.to_string())?
                .flatten()
                .map(|e| e.path())
                .collect();
            for child in children {
                let name = child.file_name().unwrap().to_os_string();
                let target = dest.join(&name);
                if let Err(e) = move_no_replace(&child, &target) {
                    for (in_dest, back) in moved.iter().rev() {
                        let _ = fs::rename(in_dest, back);
                    }
                    return Err(e);
                }
                moved.push((target, child));
            }
            let _ = fs::remove_dir(staging);
            Ok(())
        }
        Ok(_) => Err(format!("{} already exists and is not a folder — not overwriting", dest.display())),
    }
}

/// Extract `path` into `dest` (created if missing; merged without
/// overwriting if it is an existing folder). Returns file count.
pub fn extract_archive_progress(
    path: &Path,
    dest: &Path,
    ctl: &OpControl,
    progress: &mut ProgressFn,
) -> Result<usize, String> {
    let kind = archive_kind(path).ok_or("not a supported archive")?;
    if !path.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty())
        .ok_or("destination has no parent folder")?;
    if !parent.is_dir() {
        return Err(format!("{} is not a folder", parent.display()));
    }
    let mut rep = Reporter::new(0, 0, progress);
    let staging = unique_temp_dir(parent, "extract")?;
    let mut st = ExtractState {
        validator: NameValidator::default(),
        cap: extract_cap(path),
        actual: 0,
        files: 0,
        dir_meta: Vec::new(),
    };
    let result = (|| -> Result<usize, String> {
        match kind {
            ArchiveKind::Zip => extract_zip_into(path, &staging, ctl, &mut rep, &mut st)?,
            ArchiveKind::Ext => extract_ext_into(path, &staging, ctl, &mut rep, &mut st)?,
            tar_kind => extract_tar_into(path, tar_kind, &staging, ctl, &mut rep, &mut st)?,
        }
        check_ctl(ctl)?;
        // Directory modes/times last, deepest first.
        let mut dir_meta = std::mem::take(&mut st.dir_meta);
        dir_meta.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.components().count()));
        for (p, mtime, mode) in &dir_meta {
            set_mtime_mode(p, *mtime, *mode);
        }
        commit_staging(&staging, dest)?;
        Ok(st.files)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    let n = result?;
    rep.finish();
    Ok(n)
}

#[allow(dead_code)]
/// Back-compat extraction without progress/cancel.
pub fn extract_archive(path: &Path, dest: &Path) -> Result<usize, String> {
    let ctl = OpControl::new();
    extract_archive_progress(path, dest, &ctl, &mut |_| {})
}

/// Create `dir` (and parents) and force it private (0700) — cache dirs
/// hold extracted file contents other local users must not read.
fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot make {} private: {e}", dir.display()))
}

/// Create a fresh private (0600) file; create_new so a planted symlink
/// at the path is never followed.
fn create_private_file(path: &Path) -> Result<fs::File, String> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())
}

/// Extract one entry to a private cache file for opening. The returned
/// path keeps the entry's file name so the right app opens it.
pub fn extract_entry_to_temp(archive_path: &Path, inner: &str) -> Result<PathBuf, String> {
    let kind = archive_kind(archive_path).ok_or("not a supported archive")?;
    let inner = clean_inner(inner).ok_or("bad archive entry name")?;
    let base = inner.rsplit('/').next().unwrap_or("file").to_string();
    let cache_root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        })
        .join("astro-files")
        .join("archive-temp");
    if let Some(app_cache) = cache_root.parent() {
        ensure_private_dir(app_cache)?;
    }
    ensure_private_dir(&cache_root)?;
    // Best-effort prune of day-old cache dirs so this cannot grow forever.
    if let Ok(rd) = fs::read_dir(&cache_root) {
        let cutoff = SystemTime::now() - Duration::from_secs(24 * 3600);
        for e in rd.flatten() {
            if e.metadata().and_then(|m| m.modified()).map(|t| t < cutoff).unwrap_or(false) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    let dir = unique_temp_dir(&cache_root, "entry")?;
    let out = dir.join(&base);
    let result = (|| -> Result<(), String> {
        match kind {
            ArchiveKind::Zip => {
                let f = fs::File::open(archive_path).map_err(|e| e.to_string())?;
                let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
                check_entry_count(ar.len())?;
                let mut found = false;
                for i in 0..ar.len() {
                    let mut entry = ar.by_index(i).map_err(|e| e.to_string())?;
                    let raw = entry.name().map_err(|e| e.to_string())?.to_string();
                    if clean_inner(&raw).as_deref() != Some(inner.as_str()) {
                        continue;
                    }
                    if entry.is_dir() || entry.is_symlink() {
                        return Err("that entry is not a regular file".into());
                    }
                    if entry.encrypted() {
                        return Err("this ZIP is password-protected — not supported yet".into());
                    }
                    let mut w = create_private_file(&out)?;
                    copy_capped(&mut entry, &mut w, MAX_ENTRY_TEMP)?;
                    found = true;
                    break;
                }
                if !found {
                    return Err(format!("“{inner}” not found in archive"));
                }
                Ok(())
            }
            ArchiveKind::Ext => {
                // Whole-archive extract into staging, then pick the entry.
                let stage = unique_temp_dir(&cache_root, "ext-stage")?;
                let ctl = OpControl::new();
                let r = extract_archive_progress(archive_path, &stage.join("out"), &ctl, &mut |_| {});
                let picked = r.and_then(|_| {
                    let src = safe_join(&stage.join("out"), &inner)
                        .ok_or("entry escapes destination")?;
                    let md = fs::symlink_metadata(&src)
                        .map_err(|_| format!("“{inner}” not found in archive"))?;
                    if !md.is_file() || md.file_type().is_symlink() {
                        return Err("that entry is not a regular file".into());
                    }
                    if md.len() > MAX_ENTRY_TEMP {
                        return Err("entry is larger than the safety limit — stopped".into());
                    }
                    fs::rename(&src, &out).or_else(|_| fs::copy(&src, &out).map(|_| ()))
                        .map_err(|e| e.to_string())?;
                    // Cache file is private regardless of the mode the
                    // archive/tool gave the extracted entry.
                    fs::set_permissions(&out, fs::Permissions::from_mode(0o600))
                        .map_err(|e| e.to_string())
                });
                let _ = fs::remove_dir_all(&stage);
                picked
            }
            tar_kind => {
                let reader = tar_reader(archive_path, tar_kind)?;
                let mut ar = tar::Archive::new(reader);
                let mut found = false;
                let mut count = 0usize;
                for entry in ar.entries().map_err(|e| e.to_string())? {
                    count += 1;
                    check_entry_count(count)?;
                    let mut entry = entry.map_err(|e| e.to_string())?;
                    let raw = entry.path().map_err(|e| e.to_string())?
                        .to_string_lossy().into_owned();
                    if clean_inner(&raw).as_deref() != Some(inner.as_str()) {
                        continue;
                    }
                    if !entry.header().entry_type().is_file() {
                        return Err("that entry is not a regular file".into());
                    }
                    let mut w = create_private_file(&out)?;
                    copy_capped(&mut entry, &mut w, MAX_ENTRY_TEMP)?;
                    found = true;
                    break;
                }
                if !found {
                    return Err(format!("“{inner}” not found in archive"));
                }
                Ok(())
            }
        }
    })();
    match result {
        Ok(()) => Ok(out),
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "astro-archive-test-{tag}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Source tree: folder with nested file, empty dir, symlink, exec file.
    fn make_source(root: &Path) -> PathBuf {
        let src = root.join("mydir");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(src.join("hello.txt"), b"hello astro\n".repeat(500)).unwrap();
        fs::write(src.join("sub/data.bin"), (0u8..=255).collect::<Vec<_>>().repeat(40)).unwrap();
        let script = src.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("hello.txt", src.join("link.txt")).unwrap();
        src
    }

    fn assert_tree(out: &Path) { assert_tree_mode(out, true) }
    fn assert_tree_mode(out: &Path, exact_mode: bool) {
        let base = out.join("mydir");
        assert_eq!(fs::read(base.join("hello.txt")).unwrap(), b"hello astro\n".repeat(500));
        assert_eq!(
            fs::read(base.join("sub/data.bin")).unwrap(),
            (0u8..=255).collect::<Vec<_>>().repeat(40)
        );
        assert!(base.join("empty").is_dir());
        let mode = fs::metadata(base.join("run.sh")).unwrap().permissions().mode();
        if exact_mode {
            assert_eq!(mode & 0o777, 0o755, "exec bit preserved");
        } else {
            // External 7z extraction applies the umask to stored modes.
            assert_eq!(mode & 0o700, 0o700, "owner rwx preserved");
        }
        let link = base.join("link.txt");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "symlink preserved");
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("hello.txt"));
    }

    fn roundtrip(format: CompressFormat, level: u8) {
        let root = temp_root(format.label());
        let src = make_source(&root);
        let dest = root.join(format!("out{}", format.extension()));
        let opts = CompressOptions { format, level, password: None, split_mb: None };
        let ctl = OpControl::new();
        let mut last = ArchiveProgress::default();
        let created = create_archive(&[src], &dest, &opts, &ctl, &mut |p| last = p.clone())
            .unwrap_or_else(|e| panic!("create {} failed: {e}", format.label()));
        assert_eq!(created, vec![dest.clone()]);
        assert!(dest.is_file() && fs::metadata(&dest).unwrap().len() > 0);
        assert_eq!(last.done_files, last.total_files);
        assert!(last.total_files >= 3);
        // Interop: system tools must read what we wrote.
        match format {
            CompressFormat::Zip => {
                if which_tool("python3").is_some() {
                    let ok = Command::new("python3")
                        .args(["-c", "import sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; assert 'mydir/hello.txt' in z.namelist()"])
                        .arg(&dest).status().map(|st| st.success()).unwrap_or(false);
                    assert!(ok, "python zipfile cannot read our ZIP");
                }
            }
            CompressFormat::Tar | CompressFormat::TarGz | CompressFormat::TarXz
            | CompressFormat::TarZst | CompressFormat::TarBz2 => {
                if which_tool("tar").is_some() {
                    let out = Command::new("tar").arg("-tf").arg(&dest).output().unwrap();
                    assert!(out.status.success(), "GNU tar cannot read {}: {}",
                        format.label(), String::from_utf8_lossy(&out.stderr));
                    assert!(String::from_utf8_lossy(&out.stdout).contains("mydir/hello.txt"));
                }
            }
            CompressFormat::SevenZip => {}
        }
        // Listing sees the tree.
        let entries = list_archive(&dest).unwrap();
        assert!(entries.iter().any(|e| e.inner == "mydir/hello.txt"), "{entries:?}");
        // Extract + verify.
        let out = root.join("extracted");
        let mut ep = ArchiveProgress::default();
        let n = extract_archive_progress(&dest, &out, &ctl, &mut |p| ep = p.clone()).unwrap();
        assert!(n >= 3, "extracted {n}");
        assert!(ep.done_bytes > 0);
        assert_tree_mode(&out, format != CompressFormat::SevenZip);
        // No staging/temp leftovers beside dest.
        for e in fs::read_dir(&root).unwrap().flatten() {
            assert!(!e.file_name().to_string_lossy().starts_with(".astro-"),
                "leftover temp: {:?}", e.path());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn roundtrip_zip_levels() {
        roundtrip(CompressFormat::Zip, 0);
        roundtrip(CompressFormat::Zip, 6);
        roundtrip(CompressFormat::Zip, 9);
    }
    #[test]
    fn roundtrip_tar_family() {
        roundtrip(CompressFormat::Tar, 6);
        roundtrip(CompressFormat::TarGz, 1);
        roundtrip(CompressFormat::TarGz, 9);
        if which_tool("xz").is_some() { roundtrip(CompressFormat::TarXz, 1); }
        if which_tool("zstd").is_some() { roundtrip(CompressFormat::TarZst, 3); }
        if which_tool("bzip2").is_some() { roundtrip(CompressFormat::TarBz2, 1); }
    }
    #[test]
    fn roundtrip_7z_if_installed() {
        if seven_zip_tool().is_none() {
            // Honest error, not a silent ZIP.
            let root = temp_root("7z-missing");
            let src = make_source(&root);
            let err = create_archive(
                &[src], &root.join("out.7z"),
                &CompressOptions::new(CompressFormat::SevenZip),
                &OpControl::new(), &mut |_| {},
            ).unwrap_err();
            assert!(err.contains("p7zip"), "{err}");
            let _ = fs::remove_dir_all(&root);
            return;
        }
        roundtrip(CompressFormat::SevenZip, 5);
        // Password + split ZIP via 7z.
        let root = temp_root("7z-pw-split");
        let src = make_source(&root);
        let dest = root.join("secret.zip");
        let opts = CompressOptions {
            format: CompressFormat::Zip, level: 0,
            password: Some("test-password".into()), split_mb: Some(1),
        };
        let created = create_archive(&[src], &dest, &opts, &OpControl::new(), &mut |_| {}).unwrap();
        assert!(!created.is_empty());
        assert!(created[0].file_name().unwrap().to_string_lossy().ends_with(".001"));
        for p in &created { assert!(p.is_file()); }
        // Split parts verify with the password, and fail without it.
        let exe = seven_zip_tool().unwrap();
        let with_pw = Command::new(&exe).args(["t", "-ptest-password"])
            .arg(&created[0]).stdin(Stdio::null())
            .stdout(Stdio::null()).stderr(Stdio::null())
            .status().map(|st| st.success()).unwrap_or(false);
        assert!(with_pw, "7z cannot verify our password/split ZIP");
        let without_pw = Command::new(&exe).arg("t")
            .arg(&created[0]).stdin(Stdio::null())
            .stdout(Stdio::null()).stderr(Stdio::null())
            .status().map(|st| st.success()).unwrap_or(false);
        assert!(!without_pw, "password ZIP verified without password!");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_top_names_renamed_native_rejected_external() {
        let root = temp_root("dup");
        for sub in ["a", "b"] {
            fs::create_dir_all(root.join(sub)).unwrap();
            fs::write(root.join(sub).join("same.txt"), sub).unwrap();
        }
        let paths = vec![root.join("a/same.txt"), root.join("b/same.txt")];
        let dest = root.join("dup.zip");
        create_archive(&paths, &dest, &CompressOptions::new(CompressFormat::Zip),
            &OpControl::new(), &mut |_| {}).unwrap();
        let out = root.join("out");
        extract_archive(&dest, &out).unwrap();
        assert_eq!(fs::read(out.join("same.txt")).unwrap(), b"a");
        assert_eq!(fs::read(out.join("same.txt (2)")).unwrap(), b"b");
        // External path rejects duplicates before needing the tool check
        // order: with 7z missing the hint fires first, which is also fine.
        let err = create_archive(&paths, &root.join("dup.7z"),
            &CompressOptions::new(CompressFormat::SevenZip),
            &OpControl::new(), &mut |_| {}).unwrap_err();
        assert!(err.contains("same.txt") || err.contains("p7zip"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn never_overwrites_and_cancel_leaves_nothing() {
        let root = temp_root("no-overwrite");
        let src = make_source(&root);
        let dest = root.join("out.zip");
        fs::write(&dest, b"keep me").unwrap();
        let err = create_archive(&[src.clone()], &dest,
            &CompressOptions::new(CompressFormat::Zip),
            &OpControl::new(), &mut |_| {}).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"keep me");
        // Cancelled before start: no archive, no temp leftovers.
        let ctl = OpControl::new();
        ctl.cancelled.store(true, Ordering::Relaxed);
        let dest2 = root.join("cancelled.tar.gz");
        let err = create_archive(&[src], &dest2,
            &CompressOptions::new(CompressFormat::TarGz), &ctl, &mut |_| {}).unwrap_err();
        assert_eq!(err, CANCELLED);
        assert!(!dest2.exists());
        for e in fs::read_dir(&root).unwrap().flatten() {
            assert!(!e.file_name().to_string_lossy().starts_with(".astro-"));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_refuses_traversal_and_escaping_links() {
        let root = temp_root("evil");
        // Hand-build a tar with ../evil and an escaping symlink.
        for (tag, build) in [
            ("traversal", 0u8),
            ("link", 1u8),
        ] {
            let archive = root.join(format!("evil-{tag}.tar"));
            {
                let f = fs::File::create(&archive).unwrap();
                let mut b = tar::Builder::new(f);
                let mut h = tar::Header::new_gnu();
                if build == 0 {
                    // tar crate refuses to write .. paths, so hand-craft
                    // the 512-byte header like a hostile archive would.
                    drop(b);
                    let mut hdr = [0u8; 512];
                    hdr[..11].copy_from_slice(b"../evil.txt");
                    hdr[100..108].copy_from_slice(b"0000644\0");
                    hdr[124..136].copy_from_slice(b"00000000004\0");
                    hdr[136..148].copy_from_slice(b"00000000000\0");
                    hdr[156] = b'0';
                    hdr[257..263].copy_from_slice(b"ustar\0");
                    for c in &mut hdr[148..156] { *c = b' '; }
                    let sum: u32 = hdr.iter().map(|c| *c as u32).sum();
                    hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
                    let mut f = fs::File::create(&archive).unwrap();
                    f.write_all(&hdr).unwrap();
                    f.write_all(b"evil").unwrap();
                    f.write_all(&[0u8; 508]).unwrap();
                    f.write_all(&[0u8; 1024]).unwrap();
                    b = tar::Builder::new(fs::File::create(root.join("unused.tmp")).unwrap());
                } else {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    h.set_mode(0o777);
                    h.set_link_name("/etc").unwrap();
                    b.append_data(&mut h, "escape", std::io::empty()).unwrap();
                }
                b.finish().unwrap();
            }
            let out = root.join(format!("out-{tag}"));
            let err = extract_archive(&archive, &out).unwrap_err();
            assert!(!out.exists(), "staging must not commit on refusal: {err}");
            assert!(!root.join("evil.txt").exists());
        }
        // Duplicate file entries in a zip are refused.
        let archive = root.join("dup-entries.zip");
        {
            // zip crate refuses duplicate start_file, so craft via two
            // archives is not possible; instead test validator directly.
            let mut v = NameValidator::default();
            v.add_file("a/b.txt").unwrap();
            assert!(v.add_file("a/b.txt").is_err());
            assert!(v.add_dir("a/b.txt").is_err());
            assert!(v.add_file("a").is_err());
            let _ = archive;
        }
        for e in fs::read_dir(&root).unwrap().flatten() {
            assert!(!e.file_name().to_string_lossy().starts_with(".astro-"),
                "leftover staging {:?}", e.path());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_merges_without_overwriting() {
        let root = temp_root("merge");
        let src = make_source(&root);
        let dest = root.join("out.zip");
        create_zip(&[src], &dest).unwrap();
        let out = root.join("existing");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), b"keep").unwrap();
        extract_archive(&dest, &out).unwrap();
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep");
        assert_tree(&out);
        // Second extract into same place conflicts and changes nothing.
        let err = extract_archive(&dest, &out).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep");
        assert_tree(&out);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_entry_to_temp_works() {
        let root = temp_root("entry-temp");
        let src = make_source(&root);
        for format in [CompressFormat::Zip, CompressFormat::TarGz] {
            let dest = root.join(format!("e{}", format.extension()));
            create_archive(&[src.clone()], &dest, &CompressOptions::new(format),
                &OpControl::new(), &mut |_| {}).unwrap();
            let tmp = extract_entry_to_temp(&dest, "mydir/hello.txt").unwrap();
            assert_eq!(tmp.file_name().unwrap(), "hello.txt");
            assert_eq!(fs::read(&tmp).unwrap(), b"hello astro\n".repeat(500));
            let _ = fs::remove_dir_all(tmp.parent().unwrap());
            assert!(extract_entry_to_temp(&dest, "mydir/nope.txt").is_err());
            assert!(extract_entry_to_temp(&dest, "../etc/passwd").is_err());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn format_metadata_is_consistent() {
        for f in CompressFormat::ALL {
            assert_eq!(CompressFormat::from_index(f.index()), Some(f));
            assert!(f.extension().starts_with('.'));
            assert!(!f.warning().is_empty());
        }
        assert!(CompressFormat::Zip.supports_password());
        assert!(!CompressFormat::TarGz.supports_password());
        assert!(!CompressFormat::Tar.supports_split());
        // Password on tar format is an error, not silently dropped.
        let root = temp_root("pw-tar");
        let src = make_source(&root);
        let opts = CompressOptions {
            format: CompressFormat::TarGz, level: 6,
            password: Some("x".into()), split_mb: None,
        };
        assert!(create_archive(&[src], &root.join("x.tar.gz"), &opts,
            &OpControl::new(), &mut |_| {}).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_archive_first_part_recognised() {
        assert_eq!(archive_kind(Path::new("a.zip.001")), Some(ArchiveKind::Ext));
        assert_eq!(archive_kind(Path::new("a.7z.001")), Some(ArchiveKind::Ext));
        assert_eq!(archive_kind(Path::new("a.ZIP.001")), Some(ArchiveKind::Ext));
        assert_eq!(archive_kind(Path::new("a.rar.001")), Some(ArchiveKind::Ext));
        // Later parts are not openable alone; unrelated .001 is not an archive.
        assert_eq!(archive_kind(Path::new("a.zip.002")), None);
        assert_eq!(archive_kind(Path::new("a.tar.gz.001")), None);
        assert_eq!(archive_kind(Path::new("a.001")), None);
        assert!(is_archive(Path::new("backup.7z.001")));
    }

    #[test]
    fn split_zip_opens_via_first_part() {
        if seven_zip_tool().is_none() { return; }
        let root = temp_root("split-open");
        // Incompressible-ish data so a 1 MB split yields multiple parts.
        let mut data = Vec::with_capacity(1_300_000);
        let mut x: u32 = 0x1234_5678;
        while data.len() < 1_300_000 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            data.extend_from_slice(&x.to_le_bytes());
        }
        let src = root.join("big.bin");
        fs::write(&src, &data).unwrap();
        let dest = root.join("split.zip");
        let opts = CompressOptions {
            format: CompressFormat::Zip, level: 0, password: None, split_mb: Some(1),
        };
        let created = create_archive(&[src], &dest, &opts, &OpControl::new(), &mut |_| {}).unwrap();
        assert!(created.len() >= 2, "expected split parts: {created:?}");
        assert!(created[0].to_string_lossy().ends_with(".zip.001"));
        let entries = list_archive(&created[0]).unwrap();
        assert!(entries.iter().any(|e| e.inner == "big.bin"), "{entries:?}");
        let out = root.join("out");
        extract_archive(&created[0], &out).unwrap();
        assert_eq!(fs::read(out.join("big.bin")).unwrap(), data);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seven_zip_wildcard_names_refused_dash_names_prefixed() {
        assert!(seven_zip_source_arg("star*file.txt").unwrap_err().contains("wildcard"));
        assert!(seven_zip_source_arg("what?.txt").unwrap_err().contains("Rename"));
        assert_eq!(seven_zip_source_arg("-dash.txt").unwrap(), "./-dash.txt");
        assert_eq!(seven_zip_source_arg("plain.txt").unwrap(), "plain.txt");
        if seven_zip_tool().is_none() { return; }
        let root = temp_root("7z-names");
        fs::write(root.join("-dash.txt"), b"dash").unwrap();
        fs::write(root.join("star*file.txt"), b"star").unwrap();
        // Wildcard source: refused, no archive created.
        let dest = root.join("wild.7z");
        let err = create_archive(&[root.join("star*file.txt")], &dest,
            &CompressOptions::new(CompressFormat::SevenZip), &OpControl::new(), &mut |_| {})
            .unwrap_err();
        assert!(err.contains("wildcard"), "{err}");
        assert!(!dest.exists());
        // Dash-leading source: stored under its real name.
        let dest = root.join("dash.7z");
        create_archive(&[root.join("-dash.txt")], &dest,
            &CompressOptions::new(CompressFormat::SevenZip), &OpControl::new(), &mut |_| {})
            .unwrap();
        let entries = list_archive(&dest).unwrap();
        assert!(entries.iter().any(|e| e.inner == "-dash.txt"), "{entries:?}");
        let out = root.join("out");
        extract_archive(&dest, &out).unwrap();
        assert_eq!(fs::read(out.join("-dash.txt")).unwrap(), b"dash");
        // Committed extraction folder gets the normal mode, not staging's 0700.
        assert_eq!(fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_dotdot_targets_refused() {
        // Any .. is refused, even one that lexically stays inside:
        // chained links make lexical depth counting unsound.
        assert!(!symlink_stays_inside("dir/link", Path::new("../hello.txt")));
        assert!(!symlink_stays_inside("link", Path::new("sub/../hello.txt")));
        assert!(!symlink_stays_inside("a/b/link", Path::new("../../etc")));
        assert!(!symlink_stays_inside("link", Path::new("/etc/passwd")));
        assert!(symlink_stays_inside("link", Path::new("dir/hello.txt")));
        assert!(symlink_stays_inside("dir/link", Path::new("./hello.txt")));
        // Integration: tar whose link points up one level is refused whole.
        let root = temp_root("link-dotdot");
        let archive = root.join("links.tar");
        {
            let f = fs::File::create(&archive).unwrap();
            let mut b = tar::Builder::new(f);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(2); h.set_mode(0o644);
            b.append_data(&mut h, "hello.txt", &b"hi"[..]).unwrap();
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0); h.set_mode(0o777);
            h.set_link_name("../hello.txt").unwrap();
            b.append_data(&mut h, "dir/link", std::io::empty()).unwrap();
            b.finish().unwrap();
        }
        let out = root.join("out");
        let err = extract_archive(&archive, &out).unwrap_err();
        assert!(err.contains("outside"), "{err}");
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ext_raw_entries_checked_before_tool() {
        let mk = |name: &str| crate::media2::ExtArchiveEntry {
            name: name.to_string(), is_dir: false, size: 1, modified: None, is_link: false,
        };
        // Names the cleaned listing would strip/drop must refuse here.
        assert!(check_ext_raw_entries(&[mk("ok.txt"), mk("../evil.txt")]).is_err());
        assert!(check_ext_raw_entries(&[mk("/abs.txt")]).is_err());
        assert!(check_ext_raw_entries(&[mk("a/../../evil")]).is_err());
        assert!(check_ext_raw_entries(&[mk("C:/evil")]).is_err());
        assert!(check_ext_raw_entries(&[mk("dir/"), mk("dir/ok.txt")]).is_ok());
    }

    #[test]
    fn entry_count_cap_enforced() {
        assert!(check_entry_count(0).is_ok());
        assert!(check_entry_count(MAX_ARCHIVE_ENTRIES).is_ok());
        let err = check_entry_count(MAX_ARCHIVE_ENTRIES + 1).unwrap_err();
        assert!(err.contains("entries"), "{err}");
        // Absurdly deep single entry paths are refused too.
        let mut v = NameValidator::default();
        let deep = vec!["d"; MAX_SCAN_DEPTH + 2].join("/");
        assert!(v.add_file(&deep).is_err());
    }

    #[test]
    fn temp_dirs_and_cache_files_are_private() {
        let root = temp_root("private");
        let dir = unique_temp_dir(&root, "probe").unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let src = make_source(&root);
        let dest = root.join("e.zip");
        create_archive(&[src], &dest, &CompressOptions::new(CompressFormat::Zip),
            &OpControl::new(), &mut |_| {}).unwrap();
        let tmp = extract_entry_to_temp(&dest, "mydir/hello.txt").unwrap();
        assert_eq!(fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o600,
            "cache file must be 0600");
        assert_eq!(fs::metadata(tmp.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700, "cache dir must be 0700");
        let _ = fs::remove_dir_all(tmp.parent().unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_is_iterative_ordered_and_depth_capped() {
        let root = temp_root("scan");
        let src = make_source(&root);
        let (entries, _, _) = scan_sources(&[src], false).unwrap();
        let inners: Vec<&str> = entries.iter().map(|e| e.inner.as_str()).collect();
        assert_eq!(inners, vec![
            "mydir", "mydir/empty", "mydir/hello.txt", "mydir/link.txt",
            "mydir/run.sh", "mydir/sub", "mydir/sub/data.bin",
        ]);
        // Nesting past the cap is a clear error, not a stack overflow.
        let mut deep = root.join("deep");
        for _ in 0..(MAX_SCAN_DEPTH + 10) { deep = deep.join("d"); }
        fs::create_dir_all(&deep).unwrap();
        let err = scan_sources(&[root.join("deep")], false).err().unwrap();
        assert!(err.contains("deeper"), "{err}");
        let _ = Command::new("rm").arg("-rf").arg(&root).status();
    }

    #[test]
    fn scan_propagates_unreadable_folder() {
        if unsafe { libc::geteuid() } == 0 { return; } // root ignores modes
        let root = temp_root("scan-unreadable");
        let src = root.join("tree");
        fs::create_dir_all(src.join("secret")).unwrap();
        fs::write(src.join("secret/file.txt"), b"x").unwrap();
        fs::set_permissions(src.join("secret"), fs::Permissions::from_mode(0o000)).unwrap();
        let result = scan_sources(&[src.clone()], false);
        fs::set_permissions(src.join("secret"), fs::Permissions::from_mode(0o755)).unwrap();
        let err = result.err().unwrap();
        assert!(err.contains("could not read folder"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
