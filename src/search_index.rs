//! Instant home search index: parallel name-only walk, binary cache,
//! stale-while-revalidate, ranked as-you-type query.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Default)]
pub struct Index {
    pub paths: Vec<String>,       // full paths
    pub names_lower: Vec<String>, // basename lowercase
    pub paths_lower: Vec<String>, // full path lowercase (query: no per-keystroke alloc)
    pub is_dir: Vec<bool>,
    pub built_at: Option<SystemTime>,
}
impl Index {
    pub fn len(&self) -> usize { self.paths.len() }
    pub fn is_empty(&self) -> bool { self.paths.is_empty() }
}

const DENY: &[&str] = &[".cache", "Trash", ".local/share/Trash", "flatpak", ".var/app", "snap", ".steam", ".mozilla", ".config/google-chrome", "node_modules/.cache"];

fn denied(path: &Path, home: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(home) else { return false };
    let s = rel.to_string_lossy();
    DENY.iter().any(|d| s == *d || (s.len() > d.len() && s.starts_with(d) && s.as_bytes()[d.len()] == b'/'))
        || s.starts_with(".cache/")
        || s.contains("/.cache/")
}

/// Parallel walk of home (name-only, no per-file stat beyond file_type).
pub fn build_index(home: &Path) -> Index {
    let mut idx = Index::default();
    let walker = ignore::WalkBuilder::new(home)
        .hidden(false).git_ignore(false).git_global(false).git_exclude(false)
        .follow_links(false).max_depth(Some(24))
        .threads(0)
        .filter_entry({
            let home = home.to_path_buf();
            move |e| !denied(e.path(), &home)
        })
        .build_parallel();
    let (tx, rx) = crossbeam_channel::unbounded::<(String, String, bool)>();
    let home_s = home.to_string_lossy().into_owned();
    walker.run(|| {
        let tx = tx.clone(); let home_s = home_s.clone();
        Box::new(move |res| {
            if let Ok(e) = res {
                let p = e.path();
                if p.as_os_str() == home_s.as_str() { return ignore::WalkState::Continue; }
                let is_dir = e.file_type().map(|f| f.is_dir()).unwrap_or(false);
                let name = e.file_name().to_string_lossy().to_lowercase();
                let _ = tx.send((p.to_string_lossy().into_owned(), name, is_dir));
            }
            ignore::WalkState::Continue
        })
    });
    drop(tx);
    for (p, n, d) in rx { idx.paths_lower.push(p.to_lowercase()); idx.paths.push(p); idx.names_lower.push(n); idx.is_dir.push(d); }
    idx.built_at = Some(SystemTime::now());
    idx
}

pub fn cache_path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home_dir().join(".cache"));
    base.join("astro-files").join("index-v1.bin")
}

// Binary format: magic ASTROIDX1, u64 built_unix, u32 count,
// then per entry: u8 is_dir, u32 path_len, path bytes, u32 name_len, name bytes.
pub fn save_cache(idx: &Index, path: &Path) {
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    let mut buf: Vec<u8> = Vec::with_capacity(21 + idx.paths.iter().zip(&idx.names_lower).map(|(p, n)| p.len() + n.len() + 9).sum::<usize>());
    buf.extend_from_slice(b"ASTROIDX1");
    let built = idx.built_at.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    buf.extend_from_slice(&built.to_le_bytes());
    buf.extend_from_slice(&(idx.paths.len() as u32).to_le_bytes());
    for i in 0..idx.paths.len() {
        buf.push(idx.is_dir[i] as u8);
        buf.extend_from_slice(&(idx.paths[i].len() as u32).to_le_bytes());
        buf.extend_from_slice(idx.paths[i].as_bytes());
        buf.extend_from_slice(&(idx.names_lower[i].len() as u32).to_le_bytes());
        buf.extend_from_slice(idx.names_lower[i].as_bytes());
    }
    let tmp = path.with_extension("bin.tmp");
    if fs::write(&tmp, &buf).is_ok() { let _ = fs::rename(&tmp, path); }
}

pub fn load_cache(path: &Path) -> Option<Index> {
    let buf = fs::read(path).ok()?;
    if buf.len() < 9 + 8 + 4 || &buf[..9] != b"ASTROIDX1" { return None; }
    let mut pos = 9usize;
    let rd_u64 = |b: &[u8], p: &mut usize| -> Option<u64> { let v = u64::from_le_bytes(b.get(*p..*p+8)?.try_into().ok()?); *p += 8; Some(v) };
    let rd_u32 = |b: &[u8], p: &mut usize| -> Option<u32> { let v = u32::from_le_bytes(b.get(*p..*p+4)?.try_into().ok()?); *p += 4; Some(v) };
    let built = rd_u64(&buf, &mut pos)?;
    let count = rd_u32(&buf, &mut pos)? as usize;
    let mut idx = Index { built_at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(built)), ..Default::default() };
    let count = count.min(buf.len() / 10 + 1); // corrupt cache cannot force huge alloc
    idx.paths.reserve(count); idx.names_lower.reserve(count); idx.paths_lower.reserve(count); idx.is_dir.reserve(count);
    for _ in 0..count {
        let is_dir = *buf.get(pos)? != 0; pos += 1;
        let pl = rd_u32(&buf, &mut pos)? as usize;
        let p = String::from_utf8_lossy(buf.get(pos..pos+pl)?).into_owned(); pos += pl;
        let nl = rd_u32(&buf, &mut pos)? as usize;
        let n = String::from_utf8_lossy(buf.get(pos..pos+nl)?).into_owned(); pos += nl;
        idx.paths_lower.push(p.to_lowercase());
        idx.paths.push(p); idx.names_lower.push(n); idx.is_dir.push(is_dir);
    }
    Some(idx)
}

pub fn cache_stale(idx: &Index) -> bool {
    idx.built_at.and_then(|t| t.elapsed().ok()).map(|d| d > Duration::from_secs(600)).unwrap_or(true)
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars();
    for c in needle.chars() {
        match it.by_ref().find(|&h| h == c) { Some(_) => {}, None => return false }
    }
    true
}

/// Rank: exact name > prefix > substring name > substring path > fuzzy.
/// Returns indices into idx, best first, capped.
pub fn query(idx: &Index, q_raw: &str, cap: usize) -> Vec<usize> {
    let q = q_raw.trim().to_lowercase();
    if q.is_empty() { return Vec::new(); }
    let qb = q.as_bytes();
    let mut scored: Vec<(u8, usize, usize)> = Vec::new(); // (rank, name_len, i)
    for i in 0..idx.paths.len() {
        let name = &idx.names_lower[i];
        let rank = if name == &q { 0 }
            else if name.starts_with(&q) { 1 }
            else if memchr::memmem::find(name.as_bytes(), qb).is_some() { 2 }
            else if memchr::memmem::find(idx.paths_lower[i].as_bytes(), qb).is_some() { 3 }
            else if q.len() >= 3 && is_subsequence(&q, name) { 4 }
            else { continue };
        scored.push((rank, name.len(), i));
    }
    if scored.len() > cap && cap > 0 {
        scored.select_nth_unstable(cap - 1);
        scored.truncate(cap);
    }
    scored.sort_unstable();
    scored.into_iter().map(|(_, _, i)| i).collect()
}

pub type SharedIndex = Arc<std::sync::RwLock<Option<Arc<Index>>>>;
pub fn shared() -> SharedIndex { Arc::new(std::sync::RwLock::new(None)) }

/// Load cache instantly; rebuild in background if stale/missing.
/// Calls `on_ready(count, ms)` after each (re)build.
pub fn start_indexer(shared: SharedIndex, on_ready: impl Fn(usize, f64) + Send + 'static) {
    std::thread::spawn(move || {
        let cache = cache_path();
        if let Some(idx) = load_cache(&cache) {
            let stale = cache_stale(&idx);
            let n = idx.len();
            *shared.write().unwrap() = Some(Arc::new(idx));
            on_ready(n, 0.0);
            if !stale { 
                // Dir-mtime poll: rebuild if home/Downloads mtime newer than build.
                std::thread::sleep(Duration::from_secs(2));
                // fall through to rebuild check below only if mtimes moved
                let home = crate::home_dir();
                let built = shared.read().unwrap().as_ref().and_then(|i| i.built_at);
                let newer = [home.clone(), home.join("Downloads"), home.join("Documents")]
                    .iter().any(|d| fs::metadata(d).and_then(|m| m.modified()).map(|m| Some(m) > built).unwrap_or(false));
                if !newer { return; }
            }
        }
        let t0 = Instant::now();
        let idx = build_index(&crate::home_dir());
        save_cache(&idx, &cache);
        let n = idx.len();
        *shared.write().unwrap() = Some(Arc::new(idx));
        on_ready(n, t0.elapsed().as_secs_f64() * 1000.0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (PathBuf, Index) {
        // Unique per call: parallel tests must not share/remove the dir.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("astro-idx-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("docs")).unwrap();
        fs::create_dir_all(base.join(".cache/junk")).unwrap();
        fs::write(base.join("report.txt"), b"x").unwrap();
        fs::write(base.join("docs/report-final.pdf"), b"x").unwrap();
        fs::write(base.join("docs/myreportnotes.md"), b"x").unwrap();
        fs::write(base.join(".cache/junk/report-cached.txt"), b"x").unwrap();
        fs::write(base.join("photo.png"), b"x").unwrap();
        let idx = build_index(&base);
        (base, idx)
    }
    #[test]
    fn build_query_ranking_and_denylist() {
        let (base, idx) = fixture();
        assert!(idx.paths.iter().all(|p| !p.contains(".cache")), "denylist: {:?}", idx.paths);
        let hits = query(&idx, "report", 200);
        let names: Vec<&str> = hits.iter().map(|&i| idx.names_lower[i].as_str()).collect();
        // prefix (report.txt, report-final.pdf) before substring (myreportnotes)
        assert_eq!(names.last().unwrap(), &"myreportnotes.md", "{names:?}");
        assert!(names.contains(&"report.txt"));
        let exact = query(&idx, "photo.png", 200);
        assert_eq!(idx.names_lower[exact[0]], "photo.png");
        let fuzzy = query(&idx, "rpt", 200);
        assert!(!fuzzy.is_empty());
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn denied_table() {
        let home = Path::new("/home/x");
        assert!(denied(Path::new("/home/x/.cache"), home));
        assert!(denied(Path::new("/home/x/.cache/y"), home));
        assert!(denied(Path::new("/home/x/a/.cache/y"), home));
        assert!(!denied(Path::new("/home/x/.cachefile"), home));
        assert!(denied(Path::new("/home/x/snap/pkg"), home));
        assert!(!denied(Path::new("/home/x/snapshot/a"), home));
        assert!(!denied(Path::new("/home/x/Documents/a.pdf"), home));
    }
    #[test]
    fn query_cap_keeps_best() {
        let mut idx = Index::default();
        for i in 0..500 {
            let p = format!("/h/report{i:03}.txt");
            idx.paths_lower.push(p.clone()); idx.paths.push(p);
            idx.names_lower.push(format!("report{i:03}.txt")); idx.is_dir.push(false);
        }
        let hits = query(&idx, "report", 10);
        assert_eq!(hits.len(), 10);
        assert_eq!(idx.names_lower[hits[0]], "report000.txt");
    }
    #[test]
    fn cache_roundtrip() {
        let (base, idx) = fixture();
        let cache = base.join("index-v1.bin");
        save_cache(&idx, &cache);
        let loaded = load_cache(&cache).unwrap();
        assert_eq!(loaded.len(), idx.len());
        assert_eq!(loaded.paths, idx.paths);
        let _ = fs::remove_dir_all(&base);
    }
}
