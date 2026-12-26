//! Fast copy/move engine: scan-first plan, parallel workers, reflink ->
//! copy_file_range -> buffered fallback, atomic partial rename.
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct OpControl {
    pub paused: Arc<AtomicBool>,
    pub cancelled: Arc<AtomicBool>,
}
impl OpControl {
    pub fn new() -> Self { Self::default() }
    pub fn wait_if_paused(&self) -> bool {
        while self.paused.load(Ordering::Relaxed) && !self.cancelled.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(40));
        }
        !self.cancelled.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
pub struct ProgressSnap {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: u64,
    pub total_files: u64,
    pub speed_bps: f64,
    pub eta_secs: Option<f64>,
    pub current: String,
}
impl ProgressSnap {
    pub fn frac(&self) -> f32 {
        if self.total_bytes > 0 { (self.done_bytes as f64 / self.total_bytes as f64).min(1.0) as f32 }
        else if self.total_files > 0 { self.done_files as f32 / self.total_files as f32 } else { 0.0 }
    }
}

/// Stable speed/ETA estimator (3.0.5). The old per-100ms instant rate
/// with a fast EMA made ETA jump 10s -> 100h on every stall/burst
/// (16 MiB copy_file_range chunks, many-small-files overhead).
///
/// Work is measured in bytes plus a per-file overhead equivalent, so
/// 10,000 tiny files do not look "done" by bytes while file creation
/// is the real cost. Speed is a 3-second rolling window blended with
/// the whole-operation average: a momentary stall lowers it gently,
/// never to ~0, so ETA stays in a sane band. No estimate is shown
/// for the first second ("Calculating…").
pub struct RateEstimator {
    samples: std::collections::VecDeque<(f64, f64)>, // (t_secs, work)
    start_t: Option<f64>,
    last_t: f64,
}

const FILE_OVERHEAD_BYTES: f64 = 128.0 * 1024.0;
const RATE_WINDOW_SECS: f64 = 3.0;

impl RateEstimator {
    pub fn new() -> Self {
        RateEstimator { samples: std::collections::VecDeque::new(), start_t: None, last_t: 0.0 }
    }

    fn work(done_bytes: u64, done_files: u64) -> f64 {
        done_bytes as f64 + done_files as f64 * FILE_OVERHEAD_BYTES
    }

    /// Feed one sample. `t` is seconds since the operation started
    /// (monotonic). Returns (speed_bytes_per_sec, eta_secs); speed 0
    /// and eta None while still calculating / paused / unknown total.
    pub fn update(
        &mut self,
        t: f64,
        done_bytes: u64,
        done_files: u64,
        total_bytes: u64,
        total_files: u64,
        paused: bool,
    ) -> (f64, Option<f64>) {
        let start = *self.start_t.get_or_insert(t);
        if paused {
            // Freeze the clock: shift samples so paused time never
            // counts as a stall.
            let dt = (t - self.last_t).max(0.0);
            if dt > 0.0 {
                for s in &mut self.samples { s.0 += dt; }
                self.start_t = Some(start + dt);
            }
            self.last_t = t;
            return (0.0, None);
        }
        self.last_t = t;
        let work = Self::work(done_bytes, done_files);
        let total_work = Self::work(total_bytes, total_files);
        if total_work > 0.0 && work >= total_work {
            return (0.0, Some(0.0));
        }
        self.samples.push_back((t, work));
        // Keep the window plus one sample just before it.
        while self.samples.len() > 2 && self.samples[1].0 <= t - RATE_WINDOW_SECS {
            self.samples.pop_front();
        }
        let elapsed = t - start;
        if elapsed < 1.0 || work <= 0.0 || total_work <= 0.0 {
            return (0.0, None);
        }
        let (t0, w0) = *self.samples.front().unwrap();
        let span = t - t0;
        let window_rate = if span >= 0.5 {
            (work - w0).max(0.0) / span
        } else {
            work / elapsed
        };
        let overall_rate = work / elapsed;
        // Blend: window reacts, overall anchors. A full stall for the
        // whole window still leaves 35% of the average rate.
        let rate = 0.65 * window_rate + 0.35 * overall_rate;
        if rate <= 1.0 {
            return (0.0, None);
        }
        let remaining = (total_work - work).max(0.0);
        // Clamp to a sane display band; a real >48h copy is "48h+",
        // never a jittery 100h from one bad sample.
        let eta = (remaining / rate).min(48.0 * 3600.0);
        // Convert work-rate back to bytes/sec for display.
        let byte_frac = if total_work > 0.0 { total_bytes as f64 / total_work } else { 1.0 };
        (rate * byte_frac, Some(eta))
    }
}

impl Default for RateEstimator {
    fn default() -> Self { Self::new() }
}

#[derive(Clone, Debug)]
enum TaskKind { File { size: u64, mode: u32, mtime: i64, mtime_nsec: i64 }, Symlink { target: PathBuf }, Dir { mode: u32, mtime: i64 }, Other }
#[derive(Clone, Debug)]
struct Task { src: PathBuf, dst: PathBuf, kind: TaskKind, pair: usize, root_dst: PathBuf }

pub struct Plan {
    tasks: Vec<Task>, pub total_bytes: u64, pub total_files: u64,
    errors: Vec<(usize, String)>, pair_count: usize,
    /// Cross-device move: fsync each file before rename and its parent
    /// directory after, so the source is only deleted once the copy is
    /// durable. Plain copies skip this (speed).
    durable: bool,
}

/// Result of a copy/move: human errors plus, per input pair, whether that
/// item completed fully. Callers doing replace-with-backup must settle
/// each backup from its own pair's result, never from the global list.
pub struct OpReport { pub errors: Vec<String>, pub pair_ok: Vec<bool> }

/// True if anything occupies `p` — including a broken symlink, which
/// `Path::exists` reports as absent.
pub(crate) fn occupied(p: &Path) -> bool { fs::symlink_metadata(p).is_ok() }

pub(crate) fn fsync_dir(p: &Path) {
    if let Ok(f) = fs::File::open(p) { let _ = f.sync_all(); }
}

/// Flush a whole filesystem once (syncfs). Cross-device move uses
/// this instead of fsync-per-file + fsync-per-directory, which on a
/// USB pendrive measured ~3.5x slower (500 small files: 17.8s vs
/// ~5s sequential) for the same durability-before-source-delete.
pub(crate) fn syncfs_dir(p: &Path) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let f = fs::File::open(p).map_err(|e| e.to_string())?;
    if unsafe { libc::syncfs(f.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// True when `dst` lives on a removable/slow filesystem (exFAT/VFAT
/// pendrive, /media mount): parallel writers thrash flash allocation
/// and exFAT metadata, so copy sequentially there.
fn slow_dest_mount(mounts_text: &str, dst: &Path) -> bool {
    let mut best: Option<(usize, &str, &str)> = None; // (mp len, mp, fstype)
    for line in mounts_text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 { continue; }
        let mp = cols[1].replace("\\040", " ");
        if dst.starts_with(&mp) && best.map(|(l, _, _)| mp.len() > l).unwrap_or(true) {
            // Leak-free: re-borrow from line via cols indexes.
            best = Some((mp.len(), cols[1], cols[2]));
        }
    }
    match best {
        Some((_, mp, fstype)) => {
            matches!(fstype, "exfat" | "vfat" | "msdos" | "ntfs" | "ntfs3")
                || mp.starts_with("/media/")
                || mp.starts_with("/run/media/")
        }
        None => false,
    }
}

fn dest_is_slow(dst: &Path) -> bool {
    fs::read_to_string("/proc/mounts")
        .map(|t| slow_dest_mount(&t, dst))
        .unwrap_or(false)
}

/// rename(2) silently replaces an existing destination. renameat2 with
/// RENAME_NOREPLACE refuses instead, closing the check-then-rename race.
/// The io::Error form keeps the errno, so callers (same-filesystem move)
/// can still tell EXDEV apart from a refused overwrite.
pub(crate) fn rename_noreplace_io(src: &Path, dst: &Path) -> std::io::Result<()> {
    if occupied(dst) {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists,
            format!("{} already exists; refusing to overwrite", dst.display())));
    }
    let csrc = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let cdst = std::ffi::CString::new(dst.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // RENAME_NOREPLACE = 1
    let r = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, csrc.as_ptr(), libc::AT_FDCWD, cdst.as_ptr(), 1u32) };
    if r == 0 { return Ok(()); }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOSYS) || e.raw_os_error() == Some(libc::EINVAL) {
        // Old kernel/filesystem without renameat2: re-check then rename.
        // A narrow race remains on such systems; still never knowingly replace.
        if occupied(dst) {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists,
                format!("{} already exists; refusing to overwrite", dst.display())));
        }
        return fs::rename(src, dst);
    }
    Err(e)
}

pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> Result<(), String> {
    rename_noreplace_io(src, dst).map_err(|e| e.to_string())
}

/// Create `dir` and every level from `guard_from` down to it, refusing to
/// pass through a symlink at any of those levels. Ancestors above
/// `guard_from` are the destination the user chose, so they may be
/// symlinks; levels the copy itself creates/enters may not — a planted
/// symlinked subfolder must not redirect writes outside the destination.
fn ensure_dir_guarded(dir: &Path, guard_from: &Path) -> Result<(), String> {
    if let Some(parent) = guard_from.parent() {
        if !parent.as_os_str().is_empty() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    }
    let rel = dir.strip_prefix(guard_from)
        .map_err(|_| format!("{} is outside the destination folder", dir.display()))?;
    let mut cur = guard_from.to_path_buf();
    let mut levels = vec![cur.clone()];
    for c in rel.components() { cur.push(c); levels.push(cur.clone()); }
    for level in levels {
        match fs::symlink_metadata(&level) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("{} is a symlink; refusing to copy through it", level.display()));
            }
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} exists and is not a folder", level.display())),
            // Created 0700, like partial files 0600: a private source
            // folder's copy must not be world-traversable mid-copy.
            // The exact source mode is applied after the copy finishes.
            Err(_) => match fs::DirBuilder::new().mode(0o700).create(&level) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Lost a race: accept only a real directory.
                    match fs::symlink_metadata(&level) {
                        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
                        _ => return Err(format!("{} appeared during copy; refusing", level.display())),
                    }
                }
                Err(e) => return Err(format!("{}: {e}", level.display())),
            },
        }
    }
    Ok(())
}

/// Ensure the parent folder of a task destination. For a top-level item
/// the parent is the user's chosen destination folder; below that, every
/// level from the item root down is symlink-guarded.
fn ensure_parent(dst: &Path, root_dst: &Path) -> Result<(), String> {
    let Some(parent) = dst.parent() else { return Ok(()) };
    if dst == root_dst {
        if !parent.as_os_str().is_empty() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        Ok(())
    } else {
        ensure_dir_guarded(parent, root_dst)
    }
}

fn scan_one(src: &Path, dst: PathBuf, pair: usize, root_dst: &Path, tasks: &mut Vec<Task>, total: &mut u64, errors: &mut Vec<(usize, String)>) {
    let meta = match fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) => { errors.push((pair, format!("{}: {e}", src.display()))); return; }
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        match fs::read_link(src) {
            Ok(target) => tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::Symlink { target }, pair, root_dst: root_dst.to_path_buf() }),
            Err(e) => errors.push((pair, format!("{}: {e}", src.display()))),
        }
    } else if ft.is_dir() {
        tasks.push(Task { src: src.to_path_buf(), dst: dst.clone(), kind: TaskKind::Dir { mode: meta.permissions().mode(), mtime: meta.mtime() }, pair, root_dst: root_dst.to_path_buf() });
        match fs::read_dir(src) {
            Ok(rd) => {
                let mut children: Vec<_> = rd.flatten().collect();
                children.sort_unstable_by(|a, b| a.file_name().cmp(&b.file_name()));
                for c in children { scan_one(&c.path(), dst.join(c.file_name()), pair, root_dst, tasks, total, errors); }
            }
            // One unreadable subfolder must not abort the whole copy.
            Err(e) => errors.push((pair, format!("{}: could not read folder ({e})", src.display()))),
        }
    } else if ft.is_file() {
        *total += meta.len();
        tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::File { size: meta.len(), mode: meta.permissions().mode(), mtime: meta.mtime(), mtime_nsec: meta.mtime_nsec() }, pair, root_dst: root_dst.to_path_buf() });
    } else {
        tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::Other, pair, root_dst: root_dst.to_path_buf() });
    }
}

/// Lexically absolute form of `path` (no filesystem access): relative paths
/// are joined onto the current directory, `.`/`..` are folded.
fn lexical_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_path_buf() }
        else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        use std::path::Component::*;
        match c {
            RootDir => out.push("/"),
            CurDir => {}
            ParentDir => { out.pop(); }
            Normal(n) => out.push(n),
            Prefix(_) => {}
        }
    }
    out
}

/// Best-effort real location of a path that may not exist yet: canonicalise
/// the longest existing ancestor (resolving symlinks) and append the rest.
/// This catches "paste into a symlinked folder that points back inside the
/// source", which a purely lexical check misses.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let abs = lexical_absolute(path);
    let mut anc: &Path = &abs;
    loop {
        if let Ok(real) = fs::canonicalize(anc) {
            let rest = abs.strip_prefix(anc).unwrap_or(Path::new(""));
            return real.join(rest);
        }
        match anc.parent() { Some(p) => anc = p, None => return abs }
    }
}

/// Reject plans that would copy/move an item onto itself, into its own
/// subtree (which for a move then deletes the destination with the source),
/// or send two sources to the same destination (parallel writers would race
/// on one `.astro-partial` file).
fn validate_pairs(pairs: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    let mut seen_dst: HashSet<PathBuf> = HashSet::new();
    for (src, dst) in pairs {
        let (s, d) = (resolved(src), resolved(dst));
        if s == d {
            return Err(format!("{}: source and destination are the same", src.display()));
        }
        let src_is_dir = fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false);
        if src_is_dir && d.starts_with(&s) {
            return Err(format!("{}: cannot copy or move a folder into itself", src.display()));
        }
        if !seen_dst.insert(d) {
            return Err(format!("{}: two items would be copied to the same destination", dst.display()));
        }
    }
    Ok(())
}

pub fn plan_copy(pairs: &[(PathBuf, PathBuf)]) -> Result<Plan, String> {
    validate_pairs(pairs)?;
    let mut tasks = Vec::new(); let mut total = 0u64; let mut errors = Vec::new();
    for (i, (s, d)) in pairs.iter().enumerate() { scan_one(s, d.clone(), i, d, &mut tasks, &mut total, &mut errors); }
    let files = tasks.iter().filter(|t| matches!(t.kind, TaskKind::File{..}|TaskKind::Symlink{..})).count() as u64;
    Ok(Plan { tasks, total_bytes: total, total_files: files, errors, pair_count: pairs.len(), durable: false })
}

static CLONE_FAILED: Mutex<Option<HashSet<(u64,u64)>>> = Mutex::new(None);
fn try_ficlone(src: &fs::File, dst: &fs::File, sdev: u64, ddev: u64) -> bool {
    if sdev != ddev { return false; }
    {
        let g = CLONE_FAILED.lock().unwrap();
        if let Some(set) = &*g { if set.contains(&(sdev,ddev)) { return false; } }
    }
    use std::os::unix::io::AsRawFd;
    // FICLONE = _IOW(0x94, 9, int) = 0x40049409
    let r = unsafe { libc::ioctl(dst.as_raw_fd(), 0x40049409u64 as _, src.as_raw_fd()) };
    if r == 0 { true } else {
        let mut g = CLONE_FAILED.lock().unwrap();
        g.get_or_insert_with(HashSet::new).insert((sdev,ddev));
        false
    }
}

fn set_mtime(path: &Path, mtime: i64) {
    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
        let times = [libc::timespec { tv_sec: mtime, tv_nsec: 0 }, libc::timespec { tv_sec: mtime, tv_nsec: 0 }];
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW); }
    }
}

static PARTIAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create a uniquely named partial file next to `dst` with create_new.
/// Never removes or truncates a pre-existing file at a predictable
/// partial path (another operation's partial, or a planted symlink).
/// Created 0600 regardless of umask: the partial holds the source's
/// bytes while copying, so a private (0600) source must not sit
/// world-readable under a temp name until the final chmod. The exact
/// source mode is applied before the rename into place.
fn create_partial(dst: &Path) -> Result<(PathBuf, fs::File), String> {
    let parent = dst.parent().unwrap_or(Path::new("."));
    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    for _ in 0..1000 {
        let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let partial = parent.join(format!(".{name}.astro-partial-{}-{seq}", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial) {
            Ok(f) => return Ok((partial, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("could not create temporary file {}: {e}", partial.display())),
        }
    }
    Err(format!("could not create a unique temporary file next to {}", dst.display()))
}

#[allow(clippy::too_many_arguments)]
fn copy_one_file(src: &Path, dst: &Path, root_dst: &Path, size: u64, mode: u32, mtime: i64, mtime_nsec: i64, durable: bool, done: &AtomicU64, ctl: &OpControl) -> Result<(), String> {
    ensure_parent(dst, root_dst)?;
    if occupied(dst) {
        return Err(format!("{} already exists; refusing to overwrite", dst.display()));
    }
    let (partial, mut output) = create_partial(dst)?;
    let result = (|| -> Result<(), String> {
        let mut input = fs::File::open(src).map_err(|e| e.to_string())?;
        let sdev = input.metadata().map(|m| m.dev()).unwrap_or(0);
        let ddev = output.metadata().map(|m| m.dev()).unwrap_or(1);
        let cloned = size > 0 && try_ficlone(&input, &output, sdev, ddev);
        if cloned {
            done.fetch_add(size, Ordering::Relaxed);
        } else if size < 128 * 1024 {
            // Cap the read at the scanned size: read_to_end on a file
            // that grew (or was swapped for a huge one) after scanning
            // would allocate without bound. Growth is caught by the
            // changed-during-copy check below and the copy discarded.
            let mut buf = Vec::with_capacity(size as usize);
            Read::by_ref(&mut input).take(size).read_to_end(&mut buf).map_err(|e| e.to_string())?;
            output.write_all(&buf).map_err(|e| e.to_string())?;
            done.fetch_add(buf.len() as u64, Ordering::Relaxed);
        } else {
            // copy_file_range in 16 MiB chunks; fall back to buffered on error.
            use std::os::unix::io::AsRawFd;
            let mut remaining = size as i64;
            let mut cfr_ok = true;
            while remaining > 0 {
                if !ctl.wait_if_paused() { return Err("cancelled".into()); }
                let chunk = remaining.min(16 * 1024 * 1024) as usize;
                let n = unsafe { libc::copy_file_range(input.as_raw_fd(), std::ptr::null_mut(), output.as_raw_fd(), std::ptr::null_mut(), chunk, 0) };
                if n > 0 {
                    remaining -= n as i64;
                    done.fetch_add(n as u64, Ordering::Relaxed);
                } else {
                    // Rewind both to what we have and finish buffered.
                    cfr_ok = false; break;
                }
            }
            if !cfr_ok && remaining > 0 {
                use std::io::{Seek, SeekFrom};
                let already = size as i64 - remaining;
                input.seek(SeekFrom::Start(already as u64)).map_err(|e| e.to_string())?;
                output.seek(SeekFrom::Start(already as u64)).map_err(|e| e.to_string())?;
                let mut buf = vec![0u8; 4 * 1024 * 1024];
                // Bounded by the scanned size for the same reason as the
                // small-file path: a grown source must not fill the disk
                // before the changed-during-copy check discards it.
                while remaining > 0 {
                    if !ctl.wait_if_paused() { return Err("cancelled".into()); }
                    let want = (remaining as usize).min(buf.len());
                    let n = input.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                    if n == 0 { break; }
                    output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    remaining -= n as i64;
                    done.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
        // Source changed under us: the copy may be a torn mix. Refuse it
        // (for a move this also keeps the source from being deleted).
        let now = input.metadata().map_err(|e| e.to_string())?;
        if now.len() != size || now.mtime() != mtime || now.mtime_nsec() != mtime_nsec {
            return Err(format!("{} changed during copy; copy discarded", src.display()));
        }
        // Always set the exact source mode (setuid/setgid/sticky
        // stripped): the partial starts 0600, and assuming "0644 is
        // what umask would have made anyway" left copies of 0644 files
        // at 0600 under a restrictive umask. A chmod failure fails the
        // copy rather than silently landing with the wrong mode.
        output.set_permissions(fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| format!("could not set permissions on {}: {e}", dst.display()))?;
        // No per-file fsync even for cross-device move: one syncfs
        // before source deletion gives the same durability (3.0.5).
        let _ = durable;
        drop(output);
        // Size verify (default).
        let got = fs::metadata(&partial).map(|m| m.len()).unwrap_or(u64::MAX);
        if got != size { return Err(format!("size verify failed for {} ({got} != {size})", src.display())); }
        rename_noreplace(&partial, dst)?;
        set_mtime(dst, mtime);
        Ok(())
    })();
    // Only ever remove the partial we created with create_new above.
    if result.is_err() { let _ = fs::remove_file(&partial); }
    result
}

/// Execute a copy plan in parallel. `on_progress` called ~every 100 ms from
/// a coordinator thread. Returns errors plus per-pair completion.
pub fn execute_plan(plan: Plan, ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> OpReport {
    // Create dirs first (cheap, ordered), collect file/symlink tasks.
    let mut pair_errors: Vec<(usize, String)> = plan.errors.clone();
    let pair_count = plan.pair_count;
    let durable = plan.durable;
    // Tasks still outstanding per pair; a pair is only "ok" when every
    // one of its tasks finished without error (cancel leaves some > 0).
    let mut remaining = vec![0usize; pair_count];
    for t in &plan.tasks { remaining[t.pair] += 1; }
    let remaining = Arc::new(Mutex::new(remaining));
    let mut work: Vec<Task> = Vec::new();
    let mut dir_meta: Vec<(PathBuf, u32, i64)> = Vec::new();
    for t in plan.tasks {
        match &t.kind {
            TaskKind::Dir { mode, mtime } => {
                match ensure_dir_guarded(&t.dst, &t.root_dst) {
                    Ok(()) => dir_meta.push((t.dst.clone(), *mode, *mtime)),
                    Err(e) => pair_errors.push((t.pair, format!("{}: {e}", t.dst.display()))),
                }
                remaining.lock().unwrap()[t.pair] -= 1;
            }
            TaskKind::Other => {
                pair_errors.push((t.pair, format!("{}: special file skipped", t.src.display())));
                remaining.lock().unwrap()[t.pair] -= 1;
            }
            _ => work.push(t),
        }
    }
    let total_bytes = plan.total_bytes; let total_files = plan.total_files;
    // Weighted parallelism: many small files -> more workers; mostly large -> fewer.
    let large = work.iter().filter(|t| matches!(&t.kind, TaskKind::File{size,..} if *size >= 8*1024*1024)).count();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let slow_dest = work.first().map(|t| dest_is_slow(&t.dst)).unwrap_or(false);
    let workers = if slow_dest || work.len() <= 1 { 1 }
        else if large * 2 >= work.len() { cores.min(4).max(1) }
        else { (cores * 4).min(16).max(1) };
    let done_bytes = Arc::new(AtomicU64::new(0));
    let done_files = Arc::new(AtomicU64::new(0));
    let current = Arc::new(Mutex::new(String::new()));
    // Throttle current-file updates: coordinator reads it 10x/s, so
    // 16 workers locking+allocating per small file is pure contention.
    let current_at = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let (tx, rx) = crossbeam_channel::unbounded::<Task>();
    for t in work { let _ = tx.send(t); }
    drop(tx);
    let stop = Arc::new(AtomicBool::new(false));
    let err_mu = Mutex::new(Vec::<(usize, String)>::new());
    std::thread::scope(|scope| {
        // Coordinator: 250 ms snapshots (4x/s, no jitter) with the
        // rolling-window RateEstimator for stable speed + ETA.
        let coord = {
            let done_bytes = done_bytes.clone(); let done_files = done_files.clone();
            let current = current.clone(); let stop = stop.clone();
            let paused = ctl.paused.clone();
            scope.spawn(move || {
                let mut est = RateEstimator::new();
                let t0 = Instant::now();
                let mut last_emit = Instant::now() - Duration::from_millis(250);
                loop {
                    // Short sleeps so a tiny copy is not held up by the
                    // reporting interval; emit at 250 ms cadence plus
                    // one final snapshot when stopped.
                    std::thread::sleep(Duration::from_millis(4));
                    let stopped = stop.load(Ordering::Relaxed);
                    if !stopped && last_emit.elapsed() < Duration::from_millis(250) { continue; }
                    last_emit = Instant::now();
                    let d = done_bytes.load(Ordering::Relaxed);
                    let df = done_files.load(Ordering::Relaxed);
                    let (speed, eta) = est.update(
                        t0.elapsed().as_secs_f64(), d, df,
                        total_bytes, total_files,
                        paused.load(Ordering::Relaxed),
                    );
                    on_progress(ProgressSnap { done_bytes: d, total_bytes, done_files: df, total_files, speed_bps: speed, eta_secs: eta, current: current.lock().map(|g| g.clone()).unwrap_or_default() });
                    if stopped { break; }
                }
            })
        };
        for _ in 0..workers {
            let rx = rx.clone(); let done_bytes = done_bytes.clone(); let done_files = done_files.clone();
            let current = current.clone(); let err_mu = &err_mu;
            let current_at = current_at.clone(); let remaining = remaining.clone();
            scope.spawn(move || {
                while let Ok(t) = rx.recv() {
                    if !ctl.wait_if_paused() { break; }
                    {
                        let now_ms = started.elapsed().as_millis() as u64;
                        let last = current_at.load(Ordering::Relaxed);
                        if now_ms.saturating_sub(last) >= 50
                            && current_at.compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                            if let Ok(mut g) = current.lock() { *g = t.src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(); }
                        }
                    }
                    let r = match &t.kind {
                        TaskKind::File { size, mode, mtime, mtime_nsec } =>
                            copy_one_file(&t.src, &t.dst, &t.root_dst, *size, *mode, *mtime, *mtime_nsec, durable, &done_bytes, ctl),
                        TaskKind::Symlink { target } => {
                            // Never delete whatever sits at the destination:
                            // symlink() itself fails if the name is taken.
                            ensure_parent(&t.dst, &t.root_dst).and_then(|()| {
                                if occupied(&t.dst) {
                                    Err(format!("{} already exists; refusing to overwrite", t.dst.display()))
                                } else {
                                    std::os::unix::fs::symlink(target, &t.dst).map_err(|e| e.to_string())
                                }
                            })
                        }
                        _ => Ok(()),
                    };
                    // Record even "cancelled" per-pair: a pair whose last
                    // task was cancelled mid-file must not report ok
                    // (its replace-backup would be deleted). The string
                    // is filtered out of the public error list below.
                    if let Err(e) = r { let msg = if e == "cancelled" { e } else { format!("{}: {e}", t.src.display()) }; err_mu.lock().unwrap().push((t.pair, msg)); }
                    remaining.lock().unwrap()[t.pair] -= 1;
                    done_files.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        // scope joins workers when closure ends? No: join explicitly via drop order.
        // Workers finish when channel drained; coordinator stopped after.
        // (thread::scope waits for all spawned threads at end of scope.)
        // We need stop set before scope end: spawn a watcher is complex, so
        // instead coordinator also exits when done_files==total_files.
        let _ = coord;
        // Poll completion in this thread.
        while done_files.load(Ordering::Relaxed) < total_files && !ctl.cancelled.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(4));
        }
        stop.store(true, Ordering::Relaxed);

    });
    pair_errors.extend(err_mu.into_inner().unwrap_or_default());
    // Directory metadata last (children may have touched mtimes). Only
    // real directories we verified — never follow a symlink here.
    for (p, mode, mtime) in dir_meta.iter().rev() {
        if fs::symlink_metadata(p).map(|m| m.is_dir() && !m.file_type().is_symlink()).unwrap_or(false) {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode & 0o777));
            set_mtime(p, *mtime);
        }
    }
    let remaining = remaining.lock().unwrap();
    let pair_ok: Vec<bool> = (0..pair_count)
        .map(|i| remaining[i] == 0 && !pair_errors.iter().any(|(pi, _)| *pi == i))
        .collect();
    let mut errors: Vec<String> = pair_errors.into_iter().map(|(_, e)| e)
        .filter(|e| e != "cancelled").collect();
    if ctl.cancelled.load(Ordering::Relaxed) { errors.push("cancelled".into()); }
    OpReport { errors, pair_ok }
}

pub fn copy_pairs(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> Vec<String> {
    copy_pairs_report(pairs, ctl, on_progress).errors
}

pub fn copy_pairs_report(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> OpReport {
    match plan_copy(pairs) {
        Ok(plan) => execute_plan(plan, ctl, on_progress),
        Err(e) => OpReport { errors: vec![e], pair_ok: vec![false; pairs.len()] },
    }
}

/// Fingerprint of a scanned source tree, for detecting changes between
/// planning a cross-device move and deleting the source.
fn task_fingerprint(tasks: &[Task]) -> Vec<String> {
    tasks.iter().map(|t| match &t.kind {
        TaskKind::File { size, mtime, mtime_nsec, .. } =>
            format!("F {} {size} {mtime}.{mtime_nsec}", t.src.display()),
        TaskKind::Symlink { target } => format!("L {} -> {}", t.src.display(), target.display()),
        TaskKind::Dir { .. } => format!("D {}", t.src.display()),
        TaskKind::Other => format!("O {}", t.src.display()),
    }).collect()
}

/// Re-scan `src` and compare with the fingerprint taken at plan time.
/// Any added/removed/resized/retimed file means the copy may not match
/// the source any more, so a move must keep the source.
fn verify_source_unchanged(src: &Path, dst: &Path, before: &[String]) -> Result<(), String> {
    let mut tasks = Vec::new(); let mut total = 0u64; let mut errors = Vec::new();
    scan_one(src, dst.to_path_buf(), 0, dst, &mut tasks, &mut total, &mut errors);
    if !errors.is_empty() || task_fingerprint(&tasks) != before {
        return Err(format!("{} changed during move; source kept, copy left at {}", src.display(), dst.display()));
    }
    Ok(())
}

fn fsync_tree_dirs(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        fsync_dir(&d);
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.file_type().map(|f| f.is_dir()).unwrap_or(false) { stack.push(e.path()); }
            }
        }
    }
}

/// Cut/move: rename same-filesystem, else copy+verify+delete per top item.
/// Never replaces an existing destination, and the copy fallback runs
/// only for EXDEV — any other rename failure is reported as-is.
pub fn move_pairs(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> Vec<String> {
    move_pairs_report(pairs, ctl, on_progress).errors
}

pub fn move_pairs_report(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> OpReport {
    if let Err(e) = validate_pairs(pairs) {
        return OpReport { errors: vec![e], pair_ok: vec![false; pairs.len()] };
    }
    let mut errors = Vec::new();
    let mut pair_ok = vec![false; pairs.len()];
    let mut cross: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
    for (i, (s, d)) in pairs.iter().enumerate() {
        if occupied(d) {
            errors.push(format!("{} already exists; refusing to overwrite", d.display()));
            continue;
        }
        if let Some(p) = d.parent() { let _ = fs::create_dir_all(p); }
        // rename_noreplace, not fs::rename: the occupied() check above
        // and a plain rename leave a race where a destination created
        // in between is silently replaced. RENAME_NOREPLACE closes it;
        // the errno is preserved so EXDEV still falls back to copying.
        match rename_noreplace_io(s, d) {
            Ok(()) => {
                if let Some(p) = s.parent() { fsync_dir(p); }
                if let Some(p) = d.parent() { fsync_dir(p); }
                pair_ok[i] = true;
            }
            // Only a cross-filesystem move falls back to copy+delete. Any
            // other rename failure (destination folder not empty, permission,
            // ...) is reported as-is: silently merging into the destination
            // and then deleting the source would destroy data.
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => cross.push((i, s.clone(), d.clone())),
            Err(e) => errors.push(format!("{}: could not move ({e})", s.display())),
        }
    }
    if !cross.is_empty() {
        let cross_pairs: Vec<(PathBuf, PathBuf)> = cross.iter().map(|(_, s, d)| (s.clone(), d.clone())).collect();
        match plan_copy(&cross_pairs) {
            Ok(mut plan) => {
                plan.durable = true;
                // Snapshot each item's source before copying.
                let snapshots: Vec<Vec<String>> = (0..cross.len()).map(|ci| {
                    task_fingerprint(&plan.tasks.iter().filter(|t| t.pair == ci).cloned().collect::<Vec<_>>())
                }).collect();
                let report = execute_plan(plan, ctl, on_progress);
                errors.extend(report.errors);
                for (ci, (i, s, d)) in cross.iter().enumerate() {
                    if !report.pair_ok.get(ci).copied().unwrap_or(false) { continue; }
                    // Delete the source only if it is byte-for-byte the
                    // tree we copied and the copy is durable on disk.
                    if let Err(e) = verify_source_unchanged(s, d, &snapshots[ci]) {
                        errors.push(e);
                        continue;
                    }
                    // One filesystem flush for the whole copy, then
                    // the source may be deleted. If the flush fails,
                    // keep the source.
                    let sync_target = if d.is_dir() { d.as_path() } else { d.parent().unwrap_or(d.as_path()) };
                    if let Err(e) = syncfs_dir(sync_target) {
                        errors.push(format!("{}: copied but flush failed ({e}); source kept", s.display()));
                        continue;
                    }
                    fsync_tree_dirs(d);
                    if let Some(p) = d.parent() { fsync_dir(p); }
                    let r = if s.is_dir() && !s.is_symlink() { fs::remove_dir_all(s) } else { fs::remove_file(s) };
                    match r {
                        Ok(()) => { if let Some(p) = s.parent() { fsync_dir(p); } pair_ok[*i] = true; }
                        Err(e) => errors.push(format!("{}: copied but delete failed: {e}", s.display())),
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    OpReport { errors, pair_ok }
}

/// Folder size on demand: parallel-ish walk, no symlink follow, hardlink dedup.
pub fn folder_size(root: &Path) -> (u64, u64) {
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut total = 0u64; let mut files = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let ft = meta.file_type();
            if ft.is_symlink() { continue; }
            if ft.is_dir() { stack.push(e.path()); }
            else if ft.is_file() {
                if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) { continue; }
                total += meta.len(); files += 1;
            }
        }
    }
    (total, files)
}

/// Immediate children with recursive sizes, sorted desc (disk usage view).
pub fn disk_usage_children(root: &Path) -> Vec<(PathBuf, u64, bool)> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            let is_dir = e.file_type().map(|f| f.is_dir()).unwrap_or(false);
            let size = if is_dir { folder_size(&p).0 } else { e.metadata().map(|m| m.len()).unwrap_or(0) };
            out.push((p, size, is_dir));
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("astro-engine-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d); fs::create_dir_all(&d).unwrap(); d
    }
    #[test]
    fn rate_estimator_eta_stable_through_stall_and_burst() {
        // 1 GB at a steady 100 MB/s, then a 2s stall, then a burst.
        // Old estimator: ETA jumped to 100h in the stall.
        let total = 1_000_000_000u64;
        let mut est = RateEstimator::new();
        let mut etas = Vec::new();
        for i in 0..=40 {
            let t = i as f64 * 0.25;
            let done = if t <= 5.0 {
                (t * 100_000_000.0) as u64
            } else if t <= 7.0 {
                500_000_000 // stall: no progress
            } else {
                (500_000_000.0 + (t - 7.0) * 300_000_000.0) as u64
            }.min(total);
            let (speed, eta) = est.update(t, done, 1, total, 1, false);
            if t < 1.0 {
                assert_eq!(eta, None, "no estimate in first second");
                assert_eq!(speed, 0.0);
            }
            if let Some(e) = eta.filter(|e| *e > 0.0) { etas.push((t, e, speed)); }
        }
        assert!(!etas.is_empty());
        for (t, e, speed) in &etas {
            assert!(*e < 60.0, "t={t} eta={e} exploded");
            assert!(*speed > 0.0 && *speed < 400_000_000.0, "t={t} speed={speed}");
        }
        // During the stall ETA grows gently, never by orders of magnitude.
        let stall: Vec<f64> = etas.iter().filter(|(t, _, _)| *t > 5.0 && *t <= 7.0).map(|(_, e, _)| *e).collect();
        assert!(stall.windows(2).all(|w| w[1] < w[0] * 2.0 + 2.0), "{stall:?}");
    }
    #[test]
    fn rate_estimator_small_files_and_pause() {
        // 10,000 tiny files (1 KB each): bytes say 10 MB, file
        // overhead is the real work. ETA must reflect files, and a
        // pause must not count as a stall.
        let (total_bytes, total_files) = (10_000_000u64, 10_000u64);
        let mut est = RateEstimator::new();
        let mut last = (0.0, None);
        for i in 0..=20 {
            let t = i as f64 * 0.25;
            let files = (t * 1000.0) as u64; // 1000 files/s
            last = est.update(t, files * 1000, files, total_bytes, total_files, false);
        }
        let eta = last.1.expect("eta after 5s");
        assert!((3.0..8.0).contains(&eta), "small-files eta {eta}, want ~5s");
        // Paused 10s: no estimate, and resuming does not crater speed.
        assert_eq!(est.update(15.0, 5_000_000, 5_000, total_bytes, total_files, true), (0.0, None));
        let (speed, eta2) = est.update(15.25, 5_250_000, 5_250, total_bytes, total_files, false);
        assert!(speed > 0.0);
        assert!(eta2.unwrap() < 10.0, "{eta2:?}");
    }
    #[test]
    fn slow_dest_detects_exfat_pendrive_only() {
        let mounts = "/dev/nvme0n1p2 / ext4 rw 0 0\n/dev/sda1 /run/media/austro/7BB4-9139 exfat rw 0 0\n";
        assert!(slow_dest_mount(mounts, Path::new("/run/media/austro/7BB4-9139/folder/file.bin")));
        assert!(!slow_dest_mount(mounts, Path::new("/home/austro/file.bin")));
        assert!(!slow_dest_mount(mounts, Path::new("/run/media-other/file.bin")));
    }
    #[test]
    fn copy_small_and_large_and_symlink() {
        let base = tmp("copy"); let src = base.join("src"); fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/big.bin"), vec![7u8; 3 * 1024 * 1024 + 123]).unwrap();
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
        let dst = base.join("dst");
        let ctl = OpControl::new();
        let errs = copy_pairs(&[(src.clone(), dst.clone())], &ctl, &|_| {});
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::metadata(dst.join("sub/big.bin")).unwrap().len(), 3 * 1024 * 1024 + 123);
        assert_eq!(fs::read_link(dst.join("link")).unwrap(), PathBuf::from("a.txt"));
        assert!(!dst.join("a.txt.astro-partial").exists());
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn cut_move_removes_source() {
        let base = tmp("cut"); let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        for i in 0..50 { fs::write(src.join(format!("f{i}.txt")), format!("data{i}")).unwrap(); }
        let dst = base.join("dst");
        let ctl = OpControl::new();
        let errs = move_pairs(&[(src.clone(), dst.clone())], &ctl, &|_| {});
        assert!(errs.is_empty(), "{errs:?}");
        assert!(!src.exists());
        assert_eq!(fs::read_to_string(dst.join("f49.txt")).unwrap(), "data49");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn cancel_stops() {
        let base = tmp("cancel"); let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"x").unwrap();
        let ctl = OpControl::new(); ctl.cancelled.store(true, Ordering::Relaxed);
        let errs = copy_pairs(&[(src, base.join("dst"))], &ctl, &|_| {});
        assert!(errs.iter().any(|e| e.contains("cancelled")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_into_itself_same_file_and_duplicate_dst_rejected() {
        let base = tmp("guard"); let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"data").unwrap();
        let ctl = OpControl::new();
        let errs = copy_pairs(&[(src.clone(), src.join("sub"))], &ctl, &|_| {});
        assert!(!errs.is_empty(), "copy folder into itself must fail");
        assert!(!src.join("sub").exists());
        let f = src.join("a.txt");
        let errs = copy_pairs(&[(f.clone(), f.clone())], &ctl, &|_| {});
        assert!(!errs.is_empty(), "copy file onto itself must fail");
        assert_eq!(fs::read(&f).unwrap(), b"data");
        let g = base.join("g.txt"); fs::write(&g, b"other").unwrap();
        let dst = base.join("dst.txt");
        let errs = copy_pairs(&[(f, dst.clone()), (g, dst.clone())], &ctl, &|_| {});
        assert!(!errs.is_empty(), "duplicate destination must fail");
        assert!(!dst.exists(), "nothing copied when plan is rejected");
        // move into itself must not delete the source tree
        let errs = move_pairs(&[(src.clone(), src.join("inner"))], &ctl, &|_| {});
        assert!(!errs.is_empty());
        assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"data");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn move_dir_onto_existing_nonempty_dir_does_not_merge() {
        let base = tmp("mvmerge");
        let src = base.join("src"); let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap(); fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), b"new").unwrap();
        fs::write(dst.join("a.txt"), b"old").unwrap();
        let ctl = OpControl::new();
        let errs = move_pairs(&[(src.clone(), dst.clone())], &ctl, &|_| {});
        assert!(!errs.is_empty(), "rename failure must be reported, not merged");
        assert_eq!(fs::read(src.join("a.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn small_copy_not_delayed_and_final_progress_sent() {
        let base = tmp("fast"); let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"x").unwrap();
        let ctl = OpControl::new();
        let snaps = std::sync::Mutex::new(Vec::new());
        let t0 = Instant::now();
        let errs = copy_pairs(&[(src, base.join("dst"))], &ctl, &|s| snaps.lock().unwrap().push(s));
        let elapsed = t0.elapsed();
        assert!(errs.is_empty(), "{errs:?}");
        assert!(elapsed < Duration::from_millis(90), "small copy took {elapsed:?} (progress coordinator floor?)");
        let snaps = snaps.lock().unwrap();
        assert_eq!(snaps.last().map(|s| s.done_files), Some(1), "final progress snapshot");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn setuid_bit_not_copied() {
        let base = tmp("suid"); let src = base.join("s.sh"); fs::write(&src, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o4755)).unwrap();
        let dst = base.join("d.sh"); let ctl = OpControl::new();
        let errs = copy_pairs(&[(src, dst.clone())], &ctl, &|_| {});
        assert!(errs.is_empty(), "{errs:?}");
        let mode = fs::metadata(&dst).unwrap().permissions().mode();
        assert_eq!(mode & 0o7000, 0, "setuid/setgid/sticky must not be copied, mode={mode:o}");
        assert_eq!(mode & 0o777, 0o755);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_refuses_existing_dst_and_broken_symlink() {
        let base = tmp("nooverwrite");
        let src = base.join("src.txt"); fs::write(&src, b"new").unwrap();
        let dst = base.join("dst.txt"); fs::write(&dst, b"old").unwrap();
        let ctl = OpControl::new();
        let report = copy_pairs_report(&[(src.clone(), dst.clone())], &ctl, &|_| {});
        assert!(!report.errors.is_empty() && report.pair_ok == vec![false]);
        assert_eq!(fs::read(&dst).unwrap(), b"old", "existing file must not be replaced");
        // Broken symlink at dst also occupies the name.
        let broken = base.join("broken.txt");
        std::os::unix::fs::symlink(base.join("nowhere"), &broken).unwrap();
        let report = copy_pairs_report(&[(src, broken.clone())], &ctl, &|_| {});
        assert!(!report.errors.is_empty());
        assert_eq!(fs::read_link(&broken).unwrap(), base.join("nowhere"));
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn preexisting_partial_is_never_touched() {
        let base = tmp("partial");
        let src = base.join("a.txt"); fs::write(&src, b"data").unwrap();
        let dst_dir = base.join("out"); fs::create_dir_all(&dst_dir).unwrap();
        // Old predictable partial name, as a file and as a planted symlink.
        let planted = dst_dir.join("a.txt.astro-partial"); fs::write(&planted, b"keep me").unwrap();
        let victim = base.join("victim.txt"); fs::write(&victim, b"victim").unwrap();
        std::os::unix::fs::symlink(&victim, dst_dir.join(".a.txt.astro-partial")).unwrap();
        let ctl = OpControl::new();
        let errs = copy_pairs(&[(src, dst_dir.join("a.txt"))], &ctl, &|_| {});
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(fs::read(dst_dir.join("a.txt")).unwrap(), b"data");
        assert_eq!(fs::read(&planted).unwrap(), b"keep me", "pre-existing partial must survive");
        assert_eq!(fs::read(&victim).unwrap(), b"victim", "must not write through planted symlink");
        // No leftover partial of our own.
        let leftovers: Vec<_> = fs::read_dir(&dst_dir).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(&format!("astro-partial-{}", std::process::id())))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn symlink_task_never_deletes_existing_file() {
        let base = tmp("linkdst");
        let src = base.join("link");
        std::os::unix::fs::symlink("target", &src).unwrap();
        let dst = base.join("dst.txt"); fs::write(&dst, b"precious").unwrap();
        let ctl = OpControl::new();
        let errs = copy_pairs(&[(src, dst.clone())], &ctl, &|_| {});
        assert!(!errs.is_empty());
        assert_eq!(fs::read(&dst).unwrap(), b"precious");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn symlinked_destination_folder_refused() {
        let base = tmp("linkdir");
        let src = base.join("src"); fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f.txt"), b"data").unwrap();
        let elsewhere = base.join("elsewhere"); fs::create_dir_all(&elsewhere).unwrap();
        let ctl = OpControl::new();
        // Whole destination root is a symlink.
        let dst_root = base.join("dstroot");
        std::os::unix::fs::symlink(&elsewhere, &dst_root).unwrap();
        let errs = copy_pairs(&[(src.clone(), dst_root)], &ctl, &|_| {});
        assert!(!errs.is_empty(), "copy through symlinked root must be refused");
        assert!(!elsewhere.join("sub/f.txt").exists());
        // Intermediate subfolder is a symlink.
        let dst = base.join("dst"); fs::create_dir_all(&dst).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dst.join("sub")).unwrap();
        let errs = copy_pairs(&[(src, dst)], &ctl, &|_| {});
        assert!(!errs.is_empty(), "copy through symlinked subfolder must be refused");
        assert!(!elsewhere.join("f.txt").exists(), "nothing may be written outside the destination");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn move_refuses_existing_dst_incl_broken_symlink() {
        let base = tmp("mvrefuse");
        let src = base.join("src.txt"); fs::write(&src, b"new").unwrap();
        let dst = base.join("dst.txt"); fs::write(&dst, b"old").unwrap();
        let ctl = OpControl::new();
        let report = move_pairs_report(&[(src.clone(), dst.clone())], &ctl, &|_| {});
        assert!(!report.errors.is_empty() && report.pair_ok == vec![false]);
        assert_eq!(fs::read(&src).unwrap(), b"new");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        let broken = base.join("broken.txt");
        std::os::unix::fs::symlink(base.join("nowhere"), &broken).unwrap();
        let report = move_pairs_report(&[(src.clone(), broken)], &ctl, &|_| {});
        assert!(!report.errors.is_empty());
        assert_eq!(fs::read(&src).unwrap(), b"new", "source kept when move refused");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn per_pair_report_isolates_failures() {
        let base = tmp("pairreport");
        let a = base.join("a.txt"); fs::write(&a, b"a").unwrap();
        let b = base.join("b.txt"); fs::write(&b, b"b").unwrap();
        let dst_b = base.join("out-b.txt"); fs::write(&dst_b, b"old").unwrap();
        let ctl = OpControl::new();
        let report = copy_pairs_report(
            &[(a, base.join("out-a.txt")), (b, dst_b)], &ctl, &|_| {});
        assert_eq!(report.pair_ok, vec![true, false]);
        assert_eq!(fs::read(base.join("out-a.txt")).unwrap(), b"a");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn source_change_detected_before_delete() {
        let base = tmp("srcchanged");
        let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f.txt"), b"before").unwrap();
        let dst = base.join("dst");
        let plan = plan_copy(&[(src.clone(), dst.clone())]).unwrap();
        let snap = task_fingerprint(&plan.tasks);
        assert!(verify_source_unchanged(&src, &dst, &snap).is_ok());
        // Resized file.
        fs::write(src.join("f.txt"), b"before-but-longer").unwrap();
        assert!(verify_source_unchanged(&src, &dst, &snap).is_err());
        // Added file.
        fs::write(src.join("f.txt"), b"before").unwrap();
        fs::write(src.join("extra.txt"), b"x").unwrap();
        assert!(verify_source_unchanged(&src, &dst, &snap).is_err());
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn rename_noreplace_and_fsync_dir() {
        let base = tmp("noreplace");
        let a = base.join("a.txt"); fs::write(&a, b"a").unwrap();
        let b = base.join("b.txt"); fs::write(&b, b"b").unwrap();
        assert!(rename_noreplace(&a, &b).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"a");
        assert_eq!(fs::read(&b).unwrap(), b"b");
        let c = base.join("c.txt");
        rename_noreplace(&a, &c).unwrap();
        assert_eq!(fs::read(&c).unwrap(), b"a");
        fsync_dir(&base); // must not panic / error path is best-effort
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn partial_created_0600_and_copy_mode_exact() {
        let base = tmp("modes");
        // Partial is 0600 from birth, whatever the umask: a private
        // source must not be readable under its temp name mid-copy.
        let (partial, f) = create_partial(&base.join("out.txt")).unwrap();
        assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(f); let _ = fs::remove_file(&partial);
        // Exact mode always, including plain 0644 (previously skipped
        // on the assumption umask would produce it) and 0600/0640/0755.
        let ctl = OpControl::new();
        for mode in [0o600u32, 0o640, 0o644, 0o755, 0o444] {
            let src = base.join(format!("src-{mode:o}.txt"));
            fs::write(&src, b"data").unwrap();
            fs::set_permissions(&src, fs::Permissions::from_mode(mode)).unwrap();
            let dst = base.join(format!("dst-{mode:o}.txt"));
            let errs = copy_pairs(&[(src, dst.clone())], &ctl, &|_| {});
            assert!(errs.is_empty(), "mode {mode:o}: {errs:?}");
            assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, mode,
                "copy must land with exact mode {mode:o}");
        }
        // Directories likewise: created private, exact mode at the end.
        for mode in [0o700u32, 0o750, 0o755] {
            let src = base.join(format!("srcdir-{mode:o}"));
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("f.txt"), b"x").unwrap();
            fs::set_permissions(&src, fs::Permissions::from_mode(mode)).unwrap();
            let dst = base.join(format!("dstdir-{mode:o}"));
            let errs = copy_pairs(&[(src, dst.clone())], &ctl, &|_| {});
            assert!(errs.is_empty(), "dir mode {mode:o}: {errs:?}");
            assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, mode);
        }
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn small_file_read_capped_at_scanned_size() {
        // Source grew after scanning: copy_one_file is handed the stale
        // smaller size. The read must stop there (no unbounded
        // read_to_end) and the changed-source check must discard the
        // copy instead of landing a truncated file.
        let base = tmp("capped");
        let src = base.join("src.txt");
        fs::write(&src, vec![b'x'; 100_000]).unwrap();
        let meta = fs::metadata(&src).unwrap();
        let dst = base.join("dst.txt");
        let done = AtomicU64::new(0);
        let ctl = OpControl::new();
        let r = copy_one_file(&src, &dst, &dst, 10, 0o644,
            meta.mtime(), meta.mtime_nsec(), false, &done, &ctl);
        assert!(r.is_err(), "grown source must be discarded, got {r:?}");
        assert!(!dst.exists(), "no truncated copy may land");
        assert!(done.load(Ordering::Relaxed) <= 10, "read capped at scanned size");
        let leftovers: Vec<_> = fs::read_dir(&base).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("astro-partial"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn move_same_fs_uses_noreplace_and_keeps_both_on_collision() {
        // Destination appearing at move time (here: already present,
        // incl. as a broken symlink) must refuse, never replace —
        // the rename itself is RENAME_NOREPLACE, so there is no
        // check-then-rename window either.
        let base = tmp("mv-noreplace");
        let src = base.join("src.txt"); fs::write(&src, b"new").unwrap();
        let dst = base.join("dst.txt"); fs::write(&dst, b"old").unwrap();
        let ctl = OpControl::new();
        assert!(!move_pairs(&[(src.clone(), dst.clone())], &ctl, &|_| {}).is_empty());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        // And a clean same-filesystem move still just renames.
        let dst2 = base.join("moved.txt");
        assert!(move_pairs(&[(src.clone(), dst2.clone())], &ctl, &|_| {}).is_empty());
        assert!(!src.exists());
        assert_eq!(fs::read(&dst2).unwrap(), b"new");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn cancelled_report_pair_not_ok() {
        let base = tmp("cancelreport");
        let src = base.join("a.txt"); fs::write(&src, b"x").unwrap();
        let ctl = OpControl::new(); ctl.cancelled.store(true, Ordering::Relaxed);
        let report = copy_pairs_report(&[(src, base.join("dst.txt"))], &ctl, &|_| {});
        assert_eq!(report.pair_ok, vec![false]);
        assert!(report.errors.iter().any(|e| e == "cancelled"));
        let _ = fs::remove_dir_all(&base);
    }

}
