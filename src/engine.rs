//! Fast copy/move engine: scan-first plan, parallel workers, reflink ->
//! copy_file_range -> buffered fallback, atomic partial rename.
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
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

#[derive(Clone, Debug)]
enum TaskKind { File { size: u64, mode: u32, mtime: i64 }, Symlink { target: PathBuf }, Dir { mode: u32, mtime: i64 }, Other }
#[derive(Clone, Debug)]
struct Task { src: PathBuf, dst: PathBuf, kind: TaskKind }

pub struct Plan { tasks: Vec<Task>, pub total_bytes: u64, pub total_files: u64 }

fn scan_one(src: &Path, dst: PathBuf, tasks: &mut Vec<Task>, total: &mut u64) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src).map_err(|e| e.to_string())?;
        tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::Symlink { target } });
    } else if ft.is_dir() {
        tasks.push(Task { src: src.to_path_buf(), dst: dst.clone(), kind: TaskKind::Dir { mode: meta.permissions().mode(), mtime: meta.mtime() } });
        let mut children: Vec<_> = fs::read_dir(src).map_err(|e| e.to_string())?.flatten().collect();
        children.sort_by_key(|c| c.file_name());
        for c in children { scan_one(&c.path(), dst.join(c.file_name()), tasks, total)?; }
    } else if ft.is_file() {
        *total += meta.len();
        tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::File { size: meta.len(), mode: meta.permissions().mode(), mtime: meta.mtime() } });
    } else {
        tasks.push(Task { src: src.to_path_buf(), dst, kind: TaskKind::Other });
    }
    Ok(())
}

pub fn plan_copy(pairs: &[(PathBuf, PathBuf)]) -> Result<Plan, String> {
    let mut tasks = Vec::new(); let mut total = 0u64;
    for (s, d) in pairs { scan_one(s, d.clone(), &mut tasks, &mut total)?; }
    let files = tasks.iter().filter(|t| matches!(t.kind, TaskKind::File{..}|TaskKind::Symlink{..})).count() as u64;
    Ok(Plan { tasks, total_bytes: total, total_files: files })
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

fn copy_one_file(src: &Path, dst: &Path, size: u64, mode: u32, mtime: i64, done: &AtomicU64, ctl: &OpControl) -> Result<(), String> {
    if let Some(p) = dst.parent() { if !p.is_dir() { fs::create_dir_all(p).map_err(|e| e.to_string())?; } }
    let partial = {
        let mut s = dst.as_os_str().to_os_string(); s.push(".astro-partial"); PathBuf::from(s)
    };
    let _ = fs::remove_file(&partial);
    let result = (|| -> Result<(), String> {
        let mut input = fs::File::open(src).map_err(|e| e.to_string())?;
        let mut output = fs::File::create(&partial).map_err(|e| e.to_string())?;
        let sdev = input.metadata().map(|m| m.dev()).unwrap_or(0);
        let ddev = output.metadata().map(|m| m.dev()).unwrap_or(1);
        let cloned = size > 0 && try_ficlone(&input, &output, sdev, ddev);
        if cloned {
            done.fetch_add(size, Ordering::Relaxed);
        } else if size < 128 * 1024 {
            let mut buf = Vec::with_capacity(size as usize);
            input.read_to_end(&mut buf).map_err(|e| e.to_string())?;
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
                let mut buf = vec![0u8; 1024 * 1024];
                loop {
                    if !ctl.wait_if_paused() { return Err("cancelled".into()); }
                    let n = input.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 { break; }
                    output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    done.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
        if mode & 0o777 != 0o644 { output.set_permissions(fs::Permissions::from_mode(mode & 0o7777)).ok(); }
        drop(output);
        // Size verify (default).
        let got = fs::metadata(&partial).map(|m| m.len()).unwrap_or(u64::MAX);
        if got != size { return Err(format!("size verify failed for {} ({got} != {size})", src.display())); }
        fs::rename(&partial, dst).map_err(|e| e.to_string())?;
        set_mtime(dst, mtime);
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&partial); }
    result
}

/// Execute a copy plan in parallel. `on_progress` called ~every 100 ms from
/// a coordinator thread. Returns per-item errors.
pub fn execute_plan(plan: Plan, ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> Vec<String> {
    // Create dirs first (cheap, ordered), collect file/symlink tasks.
    let mut errors: Vec<String> = Vec::new();
    let mut work: Vec<Task> = Vec::new();
    let mut dir_meta: Vec<(PathBuf, u32, i64)> = Vec::new();
    for t in plan.tasks {
        match &t.kind {
            TaskKind::Dir { mode, mtime } => {
                if let Err(e) = fs::create_dir_all(&t.dst) { errors.push(format!("{}: {e}", t.dst.display())); }
                dir_meta.push((t.dst.clone(), *mode, *mtime));
            }
            TaskKind::Other => errors.push(format!("{}: special file skipped", t.src.display())),
            _ => work.push(t),
        }
    }
    let total_bytes = plan.total_bytes; let total_files = plan.total_files;
    // Weighted parallelism: many small files -> more workers; mostly large -> fewer.
    let large = work.iter().filter(|t| matches!(&t.kind, TaskKind::File{size,..} if *size >= 8*1024*1024)).count();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let workers = if work.len() <= 1 { 1 }
        else if large * 2 >= work.len() { cores.min(4).max(1) }
        else { (cores * 4).min(16).max(1) };
    let done_bytes = Arc::new(AtomicU64::new(0));
    let done_files = Arc::new(AtomicU64::new(0));
    let current = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = crossbeam_channel::unbounded::<Task>();
    for t in work { let _ = tx.send(t); }
    drop(tx);
    let stop = Arc::new(AtomicBool::new(false));
    let err_mu = Mutex::new(Vec::<String>::new());
    std::thread::scope(|scope| {
        // Coordinator: 100 ms snapshots with EMA speed + ETA.
        let coord = {
            let done_bytes = done_bytes.clone(); let done_files = done_files.clone();
            let current = current.clone(); let stop = stop.clone();
            scope.spawn(move || {
                let t0 = Instant::now(); let mut last = 0u64; let mut last_t = Instant::now(); let mut ema = 0f64;
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    let d = done_bytes.load(Ordering::Relaxed);
                    let dt = last_t.elapsed().as_secs_f64(); last_t = Instant::now();
                    if dt > 0.0 {
                        let inst = (d.saturating_sub(last)) as f64 / dt;
                        ema = if ema == 0.0 { inst } else { ema * 0.65 + inst * 0.35 };
                    }
                    last = d;
                    let eta = if ema > 1.0 && total_bytes > d { Some((total_bytes - d) as f64 / ema) }
                        else if d >= total_bytes { Some(0.0) } else { None };
                    let _ = t0;
                    on_progress(ProgressSnap { done_bytes: d, total_bytes, done_files: done_files.load(Ordering::Relaxed), total_files, speed_bps: ema, eta_secs: eta, current: current.lock().map(|g| g.clone()).unwrap_or_default() });
                    if stop.load(Ordering::Relaxed) { break; }
                }
            })
        };
        for _ in 0..workers {
            let rx = rx.clone(); let done_bytes = done_bytes.clone(); let done_files = done_files.clone();
            let current = current.clone(); let err_mu = &err_mu;
            scope.spawn(move || {
                while let Ok(t) = rx.recv() {
                    if !ctl.wait_if_paused() { break; }
                    if let Ok(mut g) = current.lock() { *g = t.src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(); }
                    let r = match &t.kind {
                        TaskKind::File { size, mode, mtime } => copy_one_file(&t.src, &t.dst, *size, *mode, *mtime, &done_bytes, ctl),
                        TaskKind::Symlink { target } => {
                            if let Some(p) = t.dst.parent() { let _ = fs::create_dir_all(p); }
                            let _ = fs::remove_file(&t.dst);
                            std::os::unix::fs::symlink(target, &t.dst).map_err(|e| e.to_string())
                        }
                        _ => Ok(()),
                    };
                    if let Err(e) = r { if e != "cancelled" { err_mu.lock().unwrap().push(format!("{}: {e}", t.src.display())); } }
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
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);

    });
    errors.extend(err_mu.into_inner().unwrap_or_default());
    // Directory metadata last (children may have touched mtimes).
    for (p, mode, mtime) in dir_meta.iter().rev() {
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode & 0o7777));
        set_mtime(p, *mtime);
    }
    if ctl.cancelled.load(Ordering::Relaxed) { errors.push("cancelled".into()); }
    errors
}

pub fn copy_pairs(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> Vec<String> {
    match plan_copy(pairs) { Ok(plan) => execute_plan(plan, ctl, on_progress), Err(e) => vec![e] }
}

/// Cut/move: rename same-filesystem, else copy+verify+delete per top item.
pub fn move_pairs(pairs: &[(PathBuf, PathBuf)], ctl: &OpControl, on_progress: &(dyn Fn(ProgressSnap) + Sync)) -> Vec<String> {
    let mut errors = Vec::new();
    let mut cross: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (s, d) in pairs {
        if let Some(p) = d.parent() { let _ = fs::create_dir_all(p); }
        match fs::rename(s, d) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => cross.push((s.clone(), d.clone())),
            Err(_) => cross.push((s.clone(), d.clone())),
        }
    }
    if !cross.is_empty() {
        let errs = copy_pairs(&cross, ctl, on_progress);
        if errs.is_empty() {
            for (s, _) in &cross {
                let r = if s.is_dir() && !s.is_symlink() { fs::remove_dir_all(s) } else { fs::remove_file(s) };
                if let Err(e) = r { errors.push(format!("{}: copied but delete failed: {e}", s.display())); }
            }
        } else { errors.extend(errs); }
    }
    errors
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
}
