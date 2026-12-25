//! Bulk rename, git status, colour tags, session, bookmarks/mounts,
//! trash restore, default-file-manager, grouping helpers.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ---------- Bulk rename ----------
pub fn bulk_rename_plan(paths: &[PathBuf], pattern: &str) -> Vec<(PathBuf, PathBuf, Option<String>)> {
    // returns (src, dst, error)
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let src_set: HashSet<PathBuf> = paths.iter().cloned().collect();
    for (i, src) in paths.iter().enumerate() {
        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (stem, ext) = match name.rfind('.') {
            Some(p) if p > 0 => (&name[..p], &name[p + 1..]),
            _ => (name.as_str(), ""),
        };
        let parent_name = src.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Single-pass substitution: braces that are literally part of the
        // original name (a file called "{ext}.txt") must not be expanded.
        let mut new_name = String::new();
        let mut rest = pattern;
        while let Some(open) = rest.find('{') {
            new_name.push_str(&rest[..open]);
            let Some(close) = rest[open..].find('}') else { new_name.push_str(&rest[open..]); rest = ""; break };
            let token = &rest[open + 1..open + close];
            match token {
                "n" => new_name.push_str(&(i + 1).to_string()),
                "name" => new_name.push_str(stem),
                "ext" => new_name.push_str(ext),
                "parent" => new_name.push_str(&parent_name),
                _ if token.starts_with("n:") => {
                    // {n:03} zero-padded; width capped so a typo like
                    // {n:999999} cannot allocate a huge name.
                    let width: usize = token[2..].trim_start_matches('0').parse().unwrap_or(0);
                    new_name.push_str(&format!("{:0width$}", i + 1, width = width.min(18)));
                }
                _ => { new_name.push('{'); new_name.push_str(token); new_name.push('}'); }
            }
            rest = &rest[open + close + 1..];
        }
        new_name.push_str(rest);
        // If pattern has no {ext} and original had an extension and pattern
        // doesn't already end with it, keep extension (Explorer-like).
        if !pattern.contains("{ext}") && !ext.is_empty() && !new_name.ends_with(&format!(".{ext}")) {
            new_name = format!("{new_name}.{ext}");
        }
        let dst = src.parent().map(|p| p.join(&new_name)).unwrap_or_else(|| PathBuf::from(&new_name));
        let err = if new_name.is_empty() || new_name.contains('/') || new_name == "." || new_name == ".." {
            Some("invalid name".to_string())
        } else if !seen.insert(dst.clone()) {
            Some("duplicate in plan".to_string())
        } else if dst.symlink_metadata().is_ok() && dst != *src && !src_set.contains(&dst) {
            // symlink_metadata, not exists(): a broken symlink still
            // occupies the name and must not be silently overwritten.
            Some("already exists".to_string())
        } else { None };
        out.push((src.clone(), dst, err));
    }
    out
}

/// Two-phase rename (via temp names) so swaps/chains work. Returns pairs done.
pub fn bulk_rename_execute(plan: &[(PathBuf, PathBuf, Option<String>)]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if plan.iter().any(|(_, _, e)| e.is_some()) { return Err("plan has collisions".into()); }
    let mut temps: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new(); // src, tmp, dst
    // Roll back everything already moved if any step fails, so a failed
    // bulk rename never leaves files stranded under temp names.
    let rollback = |temps: &[(PathBuf, PathBuf, PathBuf)], done: &[(PathBuf, PathBuf)]| {
        for (src, tmp, dst) in temps {
            if done.iter().any(|(s, _)| s == src) {
                let _ = fs::rename(dst, src);
            } else {
                let _ = fs::rename(tmp, src);
            }
        }
    };
    for (i, (src, dst, _)) in plan.iter().enumerate() {
        if src == dst { continue; }
        // Pick a temp name that is actually free (never overwrite a leftover).
        let mut tmp = src.with_file_name(format!(".astro-rename-{}-{i}", std::process::id()));
        let mut n = 0;
        while tmp.symlink_metadata().is_ok() {
            n += 1;
            tmp = src.with_file_name(format!(".astro-rename-{}-{i}-{n}", std::process::id()));
        }
        if let Err(e) = fs::rename(src, &tmp) {
            rollback(&temps, &[]);
            return Err(format!("{}: {e}", src.display()));
        }
        temps.push((src.clone(), tmp, dst.clone()));
    }
    let src_set: HashSet<&Path> = temps.iter().map(|(src, _, _)| src.as_path()).collect();
    for (_, _, dst) in &temps {
        if dst.symlink_metadata().is_ok() && !src_set.contains(dst.as_path()) {
            rollback(&temps, &[]);
            return Err(format!("{} already exists; refusing to overwrite", dst.display()));
        }
    }
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (src, tmp, dst) in &temps {
        if let Err(e) = fs::rename(tmp, dst) {
            rollback(&temps, &done);
            return Err(format!("{}: {e}", dst.display()));
        }
        done.push((src.clone(), dst.clone()));
    }
    Ok(done)
}

// ---------- Git ----------
#[derive(Clone, Default, Debug)]
pub struct GitInfo {
    pub root: PathBuf,
    pub branch: String,
    /// path -> status char (M/A/D/?/R), aggregated to folders too
    pub status: HashMap<PathBuf, char>,
}

pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(d) = cur {
        if d.join(".git").exists() { return Some(d.to_path_buf()); }
        cur = d.parent();
    }
    None
}

pub fn git_branch(root: &Path) -> String {
    let head = root.join(".git/HEAD");
    // worktree: .git is a file with gitdir: path
    let head_path = if head.exists() { head } else {
        let Ok(text) = fs::read_to_string(root.join(".git")) else { return String::new() };
        let Some(dir) = text.trim().strip_prefix("gitdir:") else { return String::new() };
        let dir = PathBuf::from(dir.trim());
        // A relative gitdir is relative to the worktree root, not the CWD.
        if dir.is_absolute() { dir.join("HEAD") } else { root.join(dir).join("HEAD") }
    };
    let Ok(text) = fs::read_to_string(head_path) else { return String::new() };
    let t = text.trim();
    if let Some(b) = t.strip_prefix("ref: refs/heads/") { b.to_string() }
    else { t.chars().take(7).collect() }
}

pub fn git_status(root: &Path) -> GitInfo {
    let mut info = GitInfo { root: root.to_path_buf(), branch: git_branch(root), status: HashMap::new() };
    let out = Command::new("git")
        .args(["-C"]).arg(root)
        .args(["--no-optional-locks", "status", "--porcelain=v1", "-z", "--untracked-files=normal"])
        .stderr(Stdio::null()).output();
    let Ok(out) = out else { return info };
    if !out.status.success() { return info; }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut entries = text.split('\0').peekable();
    while let Some(entry) = entries.next() {
        if entry.len() < 4 { continue; }
        let code = entry.as_bytes();
        let (x, y) = (code[0] as char, code[1] as char);
        let rel = &entry[3..];
        // rename/copy: next NUL field is orig path
        if x == 'R' || x == 'C' { let _ = entries.next(); }
        let ch = if x == '?' { '?' } else if x == 'A' || y == 'A' { 'A' }
            else if x == 'D' || y == 'D' { 'D' } else if x == 'R' { 'R' } else { 'M' };
        let full = root.join(rel.trim_end_matches('/'));
        info.status.insert(full.clone(), ch);
        // aggregate to ancestor folders up to root
        let mut anc = full.parent().map(|p| p.to_path_buf());
        while let Some(a) = anc {
            if a == *root { info.status.entry(a).or_insert(ch); break; }
            info.status.entry(a.clone()).or_insert(ch);
            anc = a.parent().map(|p| p.to_path_buf());
        }
    }
    info
}

// ---------- Colour tags (sidecar) ----------
pub fn tags_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home_dir().join(".config"));
    base.join("astro-files").join("tags.txt")
}
pub fn load_tags() -> HashMap<PathBuf, u8> {
    let mut m = HashMap::new();
    if let Ok(text) = fs::read_to_string(tags_path()) {
        for line in text.lines() {
            if let Some((c, p)) = line.split_once('\t') {
                if let Ok(c) = c.parse::<u8>() { m.insert(PathBuf::from(p), c); }
            }
        }
    }
    m
}
pub fn save_tags(tags: &HashMap<PathBuf, u8>) {
    let path = tags_path();
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    let text: String = tags.iter().map(|(p, c)| format!("{c}\t{}\n", p.display())).collect();
    let _ = fs::write(path, text);
}
pub const TAG_COLORS: [(u8, &str, (u8, u8, u8)); 6] = [
    (1, "Green", (0x35, 0xc2, 0x6e)),
    (2, "Blue", (0x4a, 0x90, 0xd9)),
    (3, "Orange", (0xe0, 0x8a, 0x3d)),
    (4, "Red", (0xd6, 0x45, 0x41)),
    (5, "Yellow", (0xd9, 0xb8, 0x3d)),
    (6, "Teal", (0x3d, 0xb8, 0xc9)),
];

// ---------- Session (tabs + pinned) ----------
pub fn session_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home_dir().join(".config"));
    base.join("astro-files").join("session.txt")
}
/// lines: tab<TAB>path, pinned<TAB>path, active<TAB>n, dual<TAB>0/1, pane2<TAB>path
pub fn save_session(tabs: &[PathBuf], pinned: &HashSet<PathBuf>, active: usize, dual: bool, pane2: &Path) {
    let path = session_path();
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    let mut s = String::new();
    for t in tabs { s.push_str(&format!("tab\t{}\n", t.display())); }
    let mut pinned_sorted: Vec<&PathBuf> = pinned.iter().collect();
    pinned_sorted.sort();
    for t in pinned_sorted { s.push_str(&format!("pinned\t{}\n", t.display())); }
    s.push_str(&format!("active\t{active}\ndual\t{}\npane2\t{}\n", dual as u8, pane2.display()));
    let _ = fs::write(path, s);
}
pub fn load_session() -> Option<(Vec<PathBuf>, HashSet<PathBuf>, usize, bool, Option<PathBuf>)> {
    let text = fs::read_to_string(session_path()).ok()?;
    parse_session(&text)
}

fn parse_session(text: &str) -> Option<(Vec<PathBuf>, HashSet<PathBuf>, usize, bool, Option<PathBuf>)> {
    let mut tabs = Vec::new(); let mut pinned = HashSet::new();
    let mut active = 0usize; let mut dual = false; let mut pane2 = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('\t') else { continue };
        match k {
            "tab" => { let p = PathBuf::from(v); if p.is_dir() { tabs.push(p); } }
            "pinned" => { pinned.insert(PathBuf::from(v)); }
            "active" => active = v.parse().unwrap_or(0),
            "dual" => dual = v == "1",
            "pane2" => { let p = PathBuf::from(v); if p.is_dir() { pane2 = Some(p); } }
            _ => {}
        }
    }
    if tabs.is_empty() { None } else {
        // Clamp: a stale/corrupt active index must not point past the tabs
        // that still exist (some saved tabs may have been deleted since).
        let active = active.min(tabs.len() - 1);
        Some((tabs, pinned, active, dual, pane2))
    }
}

// ---------- GTK bookmarks + mounts ----------
pub fn gtk_bookmarks() -> Vec<(String, PathBuf)> {
    let path = crate::home_dir().join(".config/gtk-3.0/bookmarks");
    let mut out = Vec::new();
    if let Ok(text) = fs::read_to_string(path) {
        for line in text.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("file://") else { continue };
            let (uri, label) = match rest.split_once(' ') {
                Some((u, l)) => (u, Some(l.trim().to_string())),
                None => (rest, None),
            };
            let p = PathBuf::from(crate::percent_decode(uri));
            if p.is_dir() {
                let label = label.filter(|l| !l.is_empty()).unwrap_or_else(|| {
                    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
                });
                out.push((label, p));
            }
        }
    }
    out
}

pub fn mounts() -> Vec<(String, PathBuf)> {
    // /proc/mounts: show user/removable mounts under /media, /run/media, /mnt
    match fs::read_to_string("/proc/mounts") {
        Ok(text) => parse_mounts(&text),
        Err(_) => Vec::new(),
    }
}

fn parse_mounts(text: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    {
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 3 { continue; }
            // /proc/mounts escapes space/tab/newline/backslash as octal.
            let mp = cols[1]
                .replace("\\040", " ").replace("\\011", "\t")
                .replace("\\012", "\n").replace("\\134", "\\");
            let fstype = cols[2];
            if matches!(fstype, "proc"|"sysfs"|"devtmpfs"|"tmpfs"|"cgroup"|"cgroup2"|"devpts"|"mqueue"|"securityfs"|"debugfs"|"tracefs"|"fusectl"|"configfs"|"pstore"|"bpf"|"hugetlbfs"|"autofs"|"binfmt_misc"|"efivarfs"|"ramfs"|"squashfs") { continue; }
            if mp.starts_with("/media/") || mp.starts_with("/run/media/") || mp.starts_with("/mnt/") {
                let label = Path::new(&mp).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(mp.clone());
                out.push((label, PathBuf::from(mp)));
            }
        }
    }
    out.sort(); out.dedup();
    out
}

// ---------- Trash restore ----------
#[derive(Clone, Debug)]
pub struct TrashItem { pub name: String, pub original: PathBuf, pub trashed_path: PathBuf, pub info_path: PathBuf, pub deletion_date: String }
pub fn trash_items() -> Vec<TrashItem> {
    let base = crate::home_dir().join(".local/share/Trash");
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(base.join("info")) {
        for e in rd.flatten() {
            let info_path = e.path();
            let fname = e.file_name().to_string_lossy().into_owned();
            let Some(name) = fname.strip_suffix(".trashinfo") else { continue };
            let Ok(text) = fs::read_to_string(&info_path) else { continue };
            let mut original = None; let mut date = String::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("Path=") { original = Some(PathBuf::from(crate::percent_decode(v.trim()))); }
                if let Some(v) = line.strip_prefix("DeletionDate=") { date = v.trim().to_string(); }
            }
            if let Some(original) = original {
                out.push(TrashItem { name: name.to_string(), original, trashed_path: base.join("files").join(name), info_path, deletion_date: date });
            }
        }
    }
    out.sort_by(|a, b| b.deletion_date.cmp(&a.deletion_date));
    out
}
pub fn restore_trash(item: &TrashItem) -> Result<PathBuf, String> {
    if !item.trashed_path.exists() && item.trashed_path.symlink_metadata().is_err() {
        return Err("trashed file missing".into());
    }
    if let Some(p) = item.original.parent() { fs::create_dir_all(p).map_err(|e| e.to_string())?; }
    let dest = if item.original.exists() || item.original.symlink_metadata().is_ok() {
        crate::unique_dest(item.original.parent().unwrap_or(Path::new("/")), &item.original.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| item.name.clone()))
    } else { item.original.clone() };
    crate::move_path(&item.trashed_path, &dest)?;
    let _ = fs::remove_file(&item.info_path);
    Ok(dest)
}
/// Undo-trash restore with a strict no-overwrite rule: if anything —
/// including a broken symlink — now occupies an original path, that item
/// stays in Trash and is reported, never replaced or renamed around.
/// Returns (restored originals, errors).
pub fn restore_by_originals_report(originals: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    restore_by_originals_from(&trash_items(), originals)
}

fn restore_by_originals_from(items: &[TrashItem], originals: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let mut used: HashSet<&Path> = HashSet::new();
    let mut restored = Vec::new();
    let mut errors = Vec::new();
    for orig in originals {
        if orig.symlink_metadata().is_ok() {
            errors.push(format!("{} already exists; left in Trash", orig.display()));
            continue;
        }
        // Newest matching item not already restored in this call.
        match items.iter().find(|i| &i.original == orig && !used.contains(i.info_path.as_path())) {
            Some(item) => {
                used.insert(item.info_path.as_path());
                match crate::move_path(&item.trashed_path, orig) {
                    Ok(()) => { let _ = fs::remove_file(&item.info_path); restored.push(orig.clone()); }
                    Err(e) => errors.push(format!("{}: {e}", orig.display())),
                }
            }
            None => errors.push(format!("{} not found in Trash", orig.display())),
        }
    }
    (restored, errors)
}

// ---------- Default file manager ----------
pub fn default_fm() -> Option<String> {
    Command::new("xdg-mime").args(["query", "default", "inode/directory"]).output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}
pub fn set_default_fm(make_default: bool) -> Result<String, String> {
    let cfg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home_dir().join(".config"))
        .join("astro-files").join("prev-default-fm.txt");
    if make_default {
        if let Some(prev) = default_fm() {
            if prev != "astro-files.desktop" {
                if let Some(p) = cfg.parent() { let _ = fs::create_dir_all(p); }
                let _ = fs::write(&cfg, &prev);
            }
        }
        let ok = Command::new("xdg-mime").args(["default", "astro-files.desktop", "inode/directory"])
            .status().map(|s| s.success()).unwrap_or(false);
        if ok { Ok("Astro Files is now the default file manager".into()) } else { Err("xdg-mime failed".into()) }
    } else {
        let prev = fs::read_to_string(&cfg).unwrap_or_else(|_| "nemo.desktop".into());
        let prev = prev.trim();
        let ok = Command::new("xdg-mime").args(["default", prev, "inode/directory"])
            .status().map(|s| s.success()).unwrap_or(false);
        if ok { Ok(format!("Default file manager restored to {prev}")) } else { Err("xdg-mime failed".into()) }
    }
}

// ---------- Grouping ----------
pub fn group_label(cat: crate::Cat, is_dir: bool) -> &'static str {
    if is_dir { return "Folders"; }
    match cat {
        crate::Cat::Image => "Images", crate::Cat::Audio => "Audio", crate::Cat::Video => "Video",
        crate::Cat::Archive => "Archives", crate::Cat::Pdf | crate::Cat::Doc => "Documents",
        crate::Cat::Sheet => "Spreadsheets", crate::Cat::Slides => "Presentations",
        crate::Cat::Code => "Code", crate::Cat::Exec => "Programs", crate::Cat::Link => "Links",
        crate::Cat::Folder => "Folders", crate::Cat::File => "Files", crate::Cat::Package => "Packages", crate::Cat::Disk => "Disk images", crate::Cat::Font => "Fonts", crate::Cat::Text => "Text",
    }
}
pub fn date_group(modified: Option<std::time::SystemTime>) -> &'static str {
    let Some(t) = modified else { return "Older" };
    let Ok(age) = t.elapsed() else { return "Today" };
    let days = age.as_secs() / 86400;
    match days { 0 => "Today", 1 => "Yesterday", 2..=7 => "This week", 8..=31 => "This month", _ => "Older" }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bulk_rename_patterns_and_collisions() {
        let base = std::env::temp_dir().join(format!("astro-bulk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base); fs::create_dir_all(&base).unwrap();
        let paths: Vec<PathBuf> = (0..3).map(|i| { let p = base.join(format!("photo{i}.jpg")); fs::write(&p, b"x").unwrap(); p }).collect();
        let plan = bulk_rename_plan(&paths, "trip-{n:03}");
        assert_eq!(plan[0].1.file_name().unwrap(), "trip-001.jpg");
        assert_eq!(plan[2].1.file_name().unwrap(), "trip-003.jpg");
        assert!(plan.iter().all(|(_, _, e)| e.is_none()));
        let done = bulk_rename_execute(&plan).unwrap();
        assert_eq!(done.len(), 3);
        assert!(base.join("trip-002.jpg").exists());
        // duplicate detection
        let dup = bulk_rename_plan(&[base.join("trip-001.jpg"), base.join("trip-002.jpg")], "same");
        assert!(dup[1].2.is_some());
        // {name} {ext} {parent}
        let p2 = bulk_rename_plan(&[base.join("trip-001.jpg")], "{parent}-{name}.{ext}");
        assert!(p2[0].1.file_name().unwrap().to_string_lossy().contains("trip-001.jpg"));
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn session_parse_clamps_active_and_mounts_decode_escapes() {
        let dir = std::env::temp_dir();
        let text = format!("tab\t{0}\nactive\t9\ndual\t1\n", dir.display());
        let (tabs, _, active, dual, _) = parse_session(&text).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(active, 0, "active must clamp to existing tabs");
        assert!(dual);
        let m = parse_mounts("/dev/sdb1 /media/user/My\\040Drive\\134x vfat rw 0 0\nproc /proc proc rw 0 0\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].1, PathBuf::from("/media/user/My Drive\\x"));
    }
    #[test]
    fn restore_duplicate_originals_never_overwrites() {
        let base = std::env::temp_dir().join(format!("astro-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base); fs::create_dir_all(&base).unwrap();
        let original = base.join("doc.txt");
        let mk = |name: &str, content: &[u8]| {
            let trashed = base.join(name); fs::write(&trashed, content).unwrap();
            let info = base.join(format!("{name}.trashinfo")); fs::write(&info, b"").unwrap();
            TrashItem { name: name.into(), original: original.clone(), trashed_path: trashed, info_path: info, deletion_date: String::new() }
        };
        let items = vec![mk("doc.txt.2", b"newer"), mk("doc.txt.1", b"older")];
        let (restored, errors) = restore_by_originals_from(&items, &[original.clone(), original.clone()]);
        // First copy restores to the original name; the second must not
        // overwrite it — it stays in Trash and is reported.
        assert_eq!(restored.len(), 1);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(fs::read(&original).unwrap(), b"newer");
        assert_eq!(fs::read(base.join("doc.txt.1")).unwrap(), b"older", "second copy kept in Trash");
        // A broken symlink at the original path also blocks restore.
        let orig2 = base.join("gone.txt");
        std::os::unix::fs::symlink(base.join("nowhere"), &orig2).unwrap();
        let trashed = base.join("gone.txt.1"); fs::write(&trashed, b"data").unwrap();
        let info = base.join("gone.txt.1.trashinfo"); fs::write(&info, b"").unwrap();
        let item = TrashItem { name: "gone.txt.1".into(), original: orig2.clone(), trashed_path: trashed.clone(), info_path: info, deletion_date: String::new() };
        let (restored, errors) = restore_by_originals_from(&[item], &[orig2.clone()]);
        assert!(restored.is_empty() && errors.len() == 1);
        assert_eq!(fs::read_link(&orig2).unwrap(), base.join("nowhere"));
        assert_eq!(fs::read(&trashed).unwrap(), b"data");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn trashinfo_parse_logic() {
        // percent_decode integration used by trash restore
        assert_eq!(crate::percent_decode("/home/u/My%20File.txt"), "/home/u/My File.txt");
    }

    #[test]
    fn bulk_rename_literal_braces_width_and_collisions() {
        let base = std::env::temp_dir().join(format!("astro-bulk2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base); fs::create_dir_all(&base).unwrap();
        let weird = base.join("{ext}.txt"); fs::write(&weird, b"x").unwrap();
        let plan = bulk_rename_plan(&[weird], "{name}");
        assert_eq!(plan[0].1.file_name().unwrap(), "{ext}.txt", "braces in the real name must not be re-substituted");
        assert!(plan[0].2.is_none(), "{:?}", plan[0].2);
        let a = base.join("a.txt"); fs::write(&a, b"x").unwrap();
        let plan = bulk_rename_plan(&[a.clone()], "n{n:999999}");
        assert!(plan[0].1.file_name().unwrap().len() < 40, "width must be capped: {:?}", plan[0].1);
        let noext = base.join("noext"); fs::write(&noext, b"x").unwrap();
        let plan = bulk_rename_plan(&[noext], "..");
        assert!(plan[0].2.is_some(), "\"..\" is not a valid new name");
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("taken.txt")).unwrap();
        let plan = bulk_rename_plan(&[a], "taken");
        assert!(plan[0].2.is_some(), "broken symlink at destination is still a collision");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn bulk_rename_execute_rolls_back_on_failure() {
        let base = std::env::temp_dir().join(format!("astro-bulk3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base); fs::create_dir_all(&base).unwrap();
        let src = base.join("a.txt"); fs::write(&src, b"data").unwrap();
        let plan = vec![(src.clone(), base.join("missing-dir/b.txt"), None)];
        assert!(bulk_rename_execute(&plan).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"data", "original name must be restored after failure");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn git_branch_relative_gitdir() {
        let base = std::env::temp_dir().join(format!("astro-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("real-git")).unwrap();
        fs::write(base.join("real-git/HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        fs::write(base.join(".git"), "gitdir: real-git\n").unwrap();
        assert_eq!(git_branch(&base), "feature-x");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bulk_rename_execute_refuses_appeared_destination() {
        let base = std::env::temp_dir().join(format!("astro-bulk4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base); fs::create_dir_all(&base).unwrap();
        let src = base.join("a.txt"); fs::write(&src, b"data").unwrap();
        // Destination appeared after planning (broken symlink counts too).
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("b.txt")).unwrap();
        let plan = vec![(src.clone(), base.join("b.txt"), None)];
        assert!(bulk_rename_execute(&plan).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"data", "source rolled back");
        assert_eq!(fs::read_link(base.join("b.txt")).unwrap(), base.join("nowhere"));
        let _ = fs::remove_dir_all(&base);
    }

}
