//! Pure-logic file tools for Astro Files v2.1: duplicate finder, checksums,
//! split/join, secure delete, and recent/favorites persistence.
//!
//! No UI in here — every function is plain filesystem logic the main window
//! can call from a worker thread. Long-running calls ([`find_duplicates`],
//! [`split_file`], [`join_parts`], [`secure_delete`] on big trees) block
//! until done, so callers should run them off the UI thread and report
//! through a channel.
//!
//! Only dependencies are `sha2` and `md-5` (already in Cargo.toml); the
//! directory walk is plain `std` so hidden files are included and no
//! `.gitignore` rules are applied.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Streaming buffer size for hashing / copying / overwriting.
const BUF_SIZE: usize = 64 * 1024;

/// Maximum number of entries kept in the recent-files list.
pub const MAX_RECENT: usize = 30;

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------

fn open_regular_file(p: &Path) -> Result<fs::File, String> {
    let md = fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if !md.is_file() {
        return Err(format!("{}: not a regular file", p.display()));
    }
    fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))
}

/// SHA-256 of a file's contents as lowercase hex, streamed in 64 KiB chunks
/// (constant memory regardless of file size). Follows symlinks.
pub fn sha256_file(p: &Path) -> Result<String, String> {
    use sha2::Digest as _;
    let mut f = open_regular_file(p)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; BUF_SIZE];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// MD5 of a file's contents as lowercase hex, streamed in 64 KiB chunks.
/// MD5 is collision-broken — fine for verifying a download against a
/// published checksum, not for security. Follows symlinks.
pub fn md5_file(p: &Path) -> Result<String, String> {
    use md5::Digest as _;
    let mut f = open_regular_file(p)?;
    let mut hasher = md5::Md5::new();
    let mut buf = [0u8; BUF_SIZE];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

// ---------------------------------------------------------------------------
// Duplicate finder
// ---------------------------------------------------------------------------

/// A set of files with identical size and SHA-256 content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupGroup {
    /// Size of each file in the group, in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 shared by every path in the group.
    pub hash: String,
    /// Paths of the duplicate files, sorted ascending. Always len >= 2.
    pub paths: Vec<PathBuf>,
}

impl DupGroup {
    /// Bytes reclaimable by keeping one copy and deleting the rest.
    pub fn wasted(&self) -> u64 {
        self.size * (self.paths.len() as u64).saturating_sub(1)
    }
}

/// Total reclaimable bytes across all duplicate groups.
pub fn wasted_bytes(groups: &[DupGroup]) -> u64 {
    groups.iter().map(|g| g.wasted()).sum()
}

/// Recursively find duplicate files under `root`.
///
/// Strategy: walk the tree (hidden files included, symlinks never
/// followed), group regular files by size, and SHA-256 only the files
/// whose size collides with another file's — unique-size files are never
/// read. Empty files are ignored (everything empty is trivially a
/// "duplicate"). Hard links to the same inode count once, since deleting
/// one name of a hard-linked file frees nothing. Unreadable files and
/// directories are skipped silently.
///
/// `progress` is called after each candidate file is hashed (or fails to
/// hash) with the number hashed so far, starting at 1 and increasing
/// monotonically. It is not called during the initial walk, and not at
/// all when no sizes collide.
///
/// Returns groups with more than one path, sorted by wasted space
/// descending (ties: larger file first, then hash). A nonexistent `root`
/// yields an empty vec.
pub fn find_duplicates(root: &Path, progress: &dyn Fn(usize)) -> Vec<DupGroup> {
    // Walk: collect (size, path) for every non-empty regular file.
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    // Root itself may be a single file.
    if let Ok(md) = fs::symlink_metadata(root) {
        if md.is_file() && md.len() > 0 {
            by_size.entry(md.len()).or_default().push(root.to_path_buf());
        }
    }
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // Unreadable directory: skip it. (Treating the error as "dir is a
        // file" re-queued it as a directory forever — an infinite loop on
        // any permission-denied folder.)
        let entries: Vec<PathBuf> = match fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
            Err(_) => continue,
        };
        for path in entries {
            let md = match fs::symlink_metadata(&path) {
                Ok(md) => md,
                Err(_) => continue,
            };
            let ft = md.file_type();
            if ft.is_symlink() {
                continue; // never follow links: avoids cycles and double-counts
            } else if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() && md.len() > 0 {
                by_size.entry(md.len()).or_default().push(path);
            }
        }
    }

    // Hash only same-size candidates; group by (size, hash).
    let mut by_hash: HashMap<(u64, String), Vec<PathBuf>> = HashMap::new();
    let mut hashed = 0usize;
    for (size, paths) in by_size {
        if paths.len() < 2 {
            continue;
        }
        // Collapse hard links: same (device, inode) is the same data.
        let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
        let mut candidates: Vec<PathBuf> = Vec::new();
        for path in paths {
            match fs::metadata(&path) {
                Ok(md) => {
                    if seen_inodes.insert((md.dev(), md.ino())) {
                        candidates.push(path);
                    }
                }
                Err(_) => continue,
            }
        }
        if candidates.len() < 2 {
            continue;
        }
        for path in candidates {
            if let Ok(hash) = sha256_file(&path) {
                by_hash.entry((size, hash)).or_default().push(path);
            }
            hashed += 1;
            progress(hashed);
        }
    }

    let mut groups: Vec<DupGroup> = by_hash
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|((size, hash), mut paths)| {
            paths.sort();
            DupGroup { size, hash, paths }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.wasted()
            .cmp(&a.wasted())
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });
    groups
}

/// Re-verify checked duplicates immediately before they are trashed.
///
/// [`find_duplicates`] results can sit in a dialog for minutes; a file
/// may have been edited, replaced, or turned into a symlink since it
/// was hashed, and trashing it on the stale scan would destroy data
/// that is no longer a duplicate of anything. This re-checks, at trash
/// time, that every checked path is still a regular file (not a
/// symlink) with the group's size and SHA-256, and that at least one
/// *unchecked* copy in the group still verifies as a keeper — so the
/// last surviving copy of the content is never trashed, even if the
/// user checked every copy.
///
/// Returns `(safe_to_trash, errors)`: only paths in the first list may
/// be trashed; everything else is explained in `errors` and must be
/// left alone. Checked paths that belong to no group are refused.
///
/// NOTE: the trash call site itself lives in main.rs (duplicate dialog),
/// which must call this and trash only `safe_to_trash`.
#[allow(dead_code)] // wired from main.rs; kept here so the check is testable
pub fn reverify_before_trash(
    groups: &[DupGroup],
    checked: &HashSet<PathBuf>,
) -> (Vec<PathBuf>, Vec<String>) {
    fn still_matches(path: &Path, group: &DupGroup) -> bool {
        match fs::symlink_metadata(path) {
            Ok(md) if md.is_file() && md.len() == group.size => {
                sha256_file(path).map(|h| h == group.hash).unwrap_or(false)
            }
            _ => false,
        }
    }
    let mut safe: Vec<PathBuf> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut accounted: HashSet<&Path> = HashSet::new();
    for group in groups {
        let mut to_trash = Vec::new();
        for path in &group.paths {
            if checked.contains(path) {
                accounted.insert(path.as_path());
                if still_matches(path, group) {
                    to_trash.push(path.clone());
                } else {
                    errors.push(format!(
                        "{} changed since the duplicate scan; left alone",
                        path.display()
                    ));
                }
            }
        }
        if to_trash.is_empty() {
            continue;
        }
        // Only now hash unchecked copies, stopping at the first keeper.
        let has_keeper = group.paths.iter()
            .filter(|p| !checked.contains(*p))
            .any(|p| still_matches(p, group));
        if !has_keeper {
            errors.push(format!(
                "refusing to trash the last verified copy of {} ({} bytes); keep at least one copy unchecked",
                group.paths.first().map(|p| p.display().to_string()).unwrap_or_default(),
                group.size
            ));
            continue;
        }
        for path in to_trash {
            if !safe.contains(&path) {
                safe.push(path);
            }
        }
    }
    for path in checked {
        if !accounted.contains(path.as_path()) {
            errors.push(format!(
                "{} is not a verified duplicate; left alone",
                path.display()
            ));
        }
    }
    safe.sort();
    (safe, errors)
}

// ---------------------------------------------------------------------------
// Split / join
// ---------------------------------------------------------------------------

/// `<dir>/<name>.partNNN` for 1-based part index `i` (zero-padded to at
/// least 3 digits: part001 … part999, part1000, …).
fn part_path(dir: &Path, name: &str, i: u64) -> PathBuf {
    dir.join(format!("{name}.part{i:03}"))
}

/// First pre-existing split output for `name` in `dir` — the manifest or
/// any `<name>.partNNN` — if one is present. Broken symlinks count:
/// they occupy the name.
fn existing_split_output(dir: &Path, name: &str) -> Option<PathBuf> {
    let manifest = dir.join(format!("{name}.parts.txt"));
    if manifest.symlink_metadata().is_ok() {
        return Some(manifest);
    }
    let prefix = format!("{name}.part");
    let rd = fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let fname = fname.to_string_lossy();
        if let Some(digits) = fname.strip_prefix(&prefix) {
            if digits.len() >= 3 && digits.bytes().all(|b| b.is_ascii_digit()) {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Split `src` into `<name>.part001`, `<name>.part002`, … of at most
/// `part_size` bytes each, in the same directory as `src`, plus a
/// `<name>.parts.txt` manifest recording the original name, total size,
/// SHA-256, part count and part size.
///
/// An empty file produces a single empty `part001` so it round-trips.
/// Existing part/manifest files are never overwritten: if any
/// `<name>.partNNN` or the manifest already sits next to `src`, the
/// split refuses up front (move or delete the old parts first) instead
/// of destroying them. Returns the part paths in order (the manifest
/// is not included). On failure, any parts already created by this
/// call are removed again; pre-existing files are never touched.
pub fn split_file(src: &Path, part_size: u64) -> Result<Vec<PathBuf>, String> {
    use sha2::Digest as _;
    if part_size == 0 {
        return Err("part size must be greater than zero".to_string());
    }
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{}: no file name", src.display()))?;
    let dir = src
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    // Overwrite guard, checked before creating anything: a previous
    // split's parts/manifest (or anything else with those names,
    // including a broken symlink) must not be destroyed by a re-split.
    if let Some(existing) = existing_split_output(&dir, &name) {
        return Err(format!(
            "{} already exists; refusing to overwrite split output (move or delete the old parts first)",
            existing.display()
        ));
    }
    let file = open_regular_file(src)?;
    let mut reader = BufReader::with_capacity(BUF_SIZE, file);

    let mut hasher = sha2::Sha256::new();
    let mut total: u64 = 0;
    let mut parts: Vec<PathBuf> = Vec::new();

    let result = (|| -> Result<(), String> {
        loop {
            // Stop when the source is exhausted — except before the first
            // part, so an empty file still gets one (empty) part. Peeking
            // with fill_buf also avoids a trailing empty part when the
            // size is an exact multiple of part_size.
            if !parts.is_empty() {
                let more = reader
                    .fill_buf()
                    .map_err(|e| format!("{}: {e}", src.display()))?;
                if more.is_empty() {
                    break;
                }
            }
            let path = part_path(&dir, &name, parts.len() as u64 + 1);
            // create_new only: never remove, truncate, or follow whatever
            // sits at the part name (a symlinked part001 must not
            // redirect the write, and an existing part is not ours to
            // destroy). The up-front guard normally catches this; this
            // also closes the race where a part appears mid-split.
            let out = match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(format!(
                        "{} already exists; refusing to overwrite split output",
                        path.display()
                    ));
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            // Record the part only once we created it, so cleanup on
            // failure removes our parts and never a pre-existing file.
            parts.push(path.clone());
            let mut writer = BufWriter::with_capacity(BUF_SIZE, out);
            let mut written: u64 = 0;
            let mut buf = [0u8; BUF_SIZE];
            while written < part_size {
                let want = ((part_size - written).min(BUF_SIZE as u64)) as usize;
                let n = reader
                    .read(&mut buf[..want])
                    .map_err(|e| format!("{}: {e}", src.display()))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                hasher.update(&buf[..n]);
                written += n as u64;
                total += n as u64;
            }
            writer
                .flush()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if written < part_size {
                break; // EOF reached inside this part
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        for p in &parts {
            let _ = fs::remove_file(p);
        }
        return Err(e);
    }

    let manifest = dir.join(format!("{name}.parts.txt"));
    let text = format!(
        "# Astro Files split manifest v1\nname={name}\nsize={total}\nsha256={}\nparts={}\npart_size={part_size}\n",
        hex(&hasher.finalize()),
        parts.len()
    );
    // Manifest is create-new too: never truncate or follow a symlink
    // at the manifest name. (The up-front guard already refused if it
    // existed; this closes the race where it appears during the split.)
    let manifest_result = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&manifest)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = manifest_result {
        for p in &parts {
            let _ = fs::remove_file(p);
        }
        return Err(if e.kind() == io::ErrorKind::AlreadyExists {
            format!("{} already exists; refusing to overwrite split output", manifest.display())
        } else {
            format!("{}: {e}", manifest.display())
        });
    }
    Ok(parts)
}

/// Strip a trailing `.partNNN` (at least 3 digits) from a file name,
/// returning the original name. `None` if the name has no such suffix.
fn strip_part_suffix(name: &str) -> Option<&str> {
    let idx = name.rfind(".part")?;
    let digits = &name[idx + ".part".len()..];
    if idx > 0 && digits.len() >= 3 && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(&name[..idx])
    } else {
        None
    }
}

struct Manifest {
    size: Option<u64>,
    sha256: Option<String>,
    parts: Option<u64>,
}

fn read_manifest(path: &Path) -> Option<Manifest> {
    let text = fs::read_to_string(path).ok()?;
    let mut m = Manifest {
        size: None,
        sha256: None,
        parts: None,
    };
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "size" => m.size = v.trim().parse().ok(),
                "sha256" => m.sha256 = Some(v.trim().to_ascii_lowercase()),
                "parts" => m.parts = v.trim().parse().ok(),
                _ => {}
            }
        }
    }
    Some(m)
}

/// Reassemble a file split by [`split_file`]. `first_part` is normally the
/// `.part001` file, but any part works — reassembly always starts at
/// part001. The output is written next to the parts under the original
/// name (the part name with `.partNNN` stripped).
///
/// If a `<name>.parts.txt` manifest sits next to the parts, the part count
/// comes from it (so a missing middle part is reported by name) and the
/// reassembled size and SHA-256 are verified against it. Without a
/// manifest, parts are probed sequentially until the first gap.
///
/// The data is written to a temporary file first and renamed into
/// place only after verification. An existing file of the original
/// name (including a broken symlink or a directory) is never
/// overwritten: the join refuses up front, and the final rename is
/// no-replace, so a file appearing mid-join is safe too. Move or
/// delete the existing file first if it is really meant to be replaced.
pub fn join_parts(first_part: &Path) -> Result<PathBuf, String> {
    use sha2::Digest as _;
    let part_name = first_part
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{}: no file name", first_part.display()))?;
    let name = strip_part_suffix(&part_name).ok_or_else(|| {
        format!(
            "{}: not a split part (expected a name ending in .part001, .part002, ...)",
            first_part.display()
        )
    })?;
    let dir = first_part
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let output = dir.join(name);
    if output.symlink_metadata().is_ok() {
        return Err(format!(
            "{} already exists; refusing to overwrite it (move or delete it first)",
            output.display()
        ));
    }

    let manifest = read_manifest(&dir.join(format!("{name}.parts.txt")));
    let count: u64 = match manifest.as_ref().and_then(|m| m.parts) {
        Some(n) if n > 0 => n,
        _ => {
            // No usable manifest: probe part001, part002, … until a gap.
            let mut n = 0u64;
            while part_path(&dir, name, n + 1).exists() {
                n += 1;
            }
            n
        }
    };
    if count == 0 {
        return Err(format!(
            "missing part 1: {}",
            part_path(&dir, name, 1).display()
        ));
    }
    // A corrupt/hostile manifest must not drive a giant allocation or an
    // endless probe loop. A million parts is already far beyond real use.
    if count > 1_000_000 {
        return Err(format!(
            "manifest claims {count} parts, which is not believable — refusing to join"
        ));
    }
    // Check every part up front so a missing one fails before we write.
    let mut part_paths: Vec<PathBuf> = Vec::with_capacity((count as usize).min(1024));
    for i in 1..=count {
        let p = part_path(&dir, name, i);
        match fs::metadata(&p) {
            Ok(md) if md.is_file() => part_paths.push(p),
            Ok(_) => return Err(format!("part {i} is not a regular file: {}", p.display())),
            Err(_) => return Err(format!("missing part {i}: {}", p.display())),
        }
    }

    // Write to a temp file in the same directory, verify, then rename.
    let mut tmp: Option<PathBuf> = None;
    let mut out_file: Option<fs::File> = None;
    for attempt in 0..100u32 {
        let candidate = dir.join(format!(
            ".{name}.joining-{}-{attempt}",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp = Some(candidate);
                out_file = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        }
    }
    let tmp = tmp.ok_or_else(|| "could not create a temporary file for joining".to_string())?;
    let out_file = out_file.expect("temp file opened above");

    let result = (|| -> Result<(), String> {
        let mut writer = BufWriter::with_capacity(BUF_SIZE, out_file);
        let mut hasher = sha2::Sha256::new();
        let mut total: u64 = 0;
        let mut buf = [0u8; BUF_SIZE];
        for p in &part_paths {
            let mut f = fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
            loop {
                let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", p.display()))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("{}: {e}", tmp.display()))?;
                hasher.update(&buf[..n]);
                total += n as u64;
            }
        }
        writer
            .flush()
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        drop(writer);

        if let Some(m) = &manifest {
            if let Some(expected) = m.size {
                if total != expected {
                    return Err(format!(
                        "size mismatch: manifest says {expected} bytes, parts reassembled to {total} bytes"
                    ));
                }
            }
            if let Some(expected) = &m.sha256 {
                let actual = hex(&hasher.finalize());
                if &actual != expected {
                    return Err(format!(
                        "SHA-256 mismatch: manifest says {expected}, reassembled file hashes to {actual} (a part is corrupt or from a different split)"
                    ));
                }
            }
        }
        // No-replace rename: the up-front check alone would leave a
        // race where a file created during the join gets clobbered.
        crate::engine::rename_noreplace(&tmp, &output)
            .map_err(|e| format!("{}: {e}", output.display()))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| output)
}

// ---------------------------------------------------------------------------
// Secure delete
// ---------------------------------------------------------------------------

/// Tiny xorshift64* PRNG — "random-ish" overwrite bytes, not cryptographic.
struct XorShift(u64);

impl XorShift {
    fn seeded(extra: u64) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut seed = nanos ^ ((std::process::id() as u64) << 32) ^ extra;
        if seed == 0 {
            seed = 0x9E37_79B9_7F4A_7C15;
        }
        XorShift(seed)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

/// A random sibling path for `p` that does not currently exist.
fn random_sibling(p: &Path, rng: &mut XorShift) -> PathBuf {
    let parent = p
        .parent()
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    for _ in 0..100 {
        let candidate = parent.join(format!(".astro-del-{:016x}", rng.next_u64()));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!(".astro-del-{:016x}", rng.next_u64()))
}

fn fsync_parent(p: &Path) {
    if let Some(parent) = p.parent() {
        if let Ok(d) = fs::File::open(parent) {
            let _ = d.sync_all();
        }
    }
}

/// Overwrite a regular file in place: zeros pass, random-ish pass, fsync
/// after each, then truncate to zero.
fn overwrite_file(p: &Path) -> Result<(), String> {
    let mut f = match fs::OpenOptions::new().read(true).write(true).open(p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Read-only file: as owner we can still chmod it writable.
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o600));
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .map_err(|e| format!("{}: {e}", p.display()))?
        }
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let len = f
        .metadata()
        .map_err(|e| format!("{}: {e}", p.display()))?
        .len();
    if len > 0 {
        let mut rng = XorShift::seeded(len);
        let mut buf = vec![0u8; BUF_SIZE];
        for pass in 0..2 {
            f.seek(SeekFrom::Start(0))
                .map_err(|e| format!("{}: {e}", p.display()))?;
            let mut remaining = len;
            while remaining > 0 {
                let n = remaining.min(BUF_SIZE as u64) as usize;
                if pass == 0 {
                    buf[..n].fill(0);
                } else {
                    rng.fill(&mut buf[..n]);
                }
                f.write_all(&buf[..n])
                    .map_err(|e| format!("{}: {e}", p.display()))?;
                remaining -= n as u64;
            }
            f.sync_all().map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    f.set_len(0).map_err(|e| format!("{}: {e}", p.display()))?;
    f.sync_all().map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(())
}

/// Securely delete a file or directory tree.
///
/// Regular files are overwritten with zeros, then with random-ish bytes
/// (fsync after each pass), truncated, renamed to a random name (so the
/// original name doesn't linger in directory entries), and unlinked.
/// Directories are processed recursively bottom-up. Symlinks are unlinked
/// only — their targets are never touched. Other special files (FIFOs,
/// sockets, devices) are simply unlinked.
///
/// Honest limitation: on SSDs, wear-leveling and TRIM mean overwriting a
/// file's logical blocks does not guarantee the old physical cells are
/// erased — the data may survive in over-provisioned flash until the
/// drive's garbage collection reclaims it. The same applies to
/// copy-on-write filesystems (btrfs), snapshots, and journaled copies.
/// This is best-effort hygiene (it defeats casual undelete tools and
/// works as advertised on spinning disks), not a guarantee; for truly
/// sensitive data use full-disk encryption and destroy the key, or
/// physically destroy the drive.
///
/// Hard-linked files are unlinked without overwriting (overwriting would
/// destroy the data under the other names); their content survives until
/// the last link goes. The filesystem root, the home directory, and
/// `.`/`..` are refused in every spelling that canonicalises to them
/// (`//`, `/.`, `$HOME/.`, `subdir/..`, a symlinked parent, …).
///
/// If deleting a directory tree partially fails, siblings are still
/// processed and the first error is returned.
pub fn secure_delete(p: &Path) -> Result<(), String> {
    secure_delete_guard(
        p,
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    )?;
    secure_delete_inner(p)
}

/// Refuse paths whose canonical form is the filesystem root, the home
/// directory, the current directory, or its parent — however spelled.
/// Comparing literal strings (`p == "/"`) is bypassed by `//`, `/.`,
/// `$HOME/sub/..`, or a path through a symlinked folder, and shredding
/// any of those recursively is catastrophic and never intended.
///
/// A symlink itself is exempt: deleting it unlinks only the link, never
/// the target, so a link *to* home may still be removed. (`link/.` is
/// not a symlink and is refused.) Nonexistent paths pass the guard and
/// fail later with the usual not-found error.
fn secure_delete_guard(p: &Path, home: Option<&Path>, cwd: &Path) -> Result<(), String> {
    let refuse = || Err(format!("{}: refusing to securely delete this path", p.display()));
    if p.as_os_str().is_empty() {
        return refuse();
    }
    let md = match fs::symlink_metadata(p) {
        Ok(md) => md,
        Err(_) => return Ok(()), // secure_delete_inner reports not-found
    };
    if md.file_type().is_symlink() {
        return Ok(());
    }
    let Ok(canon) = fs::canonicalize(p) else {
        return Ok(());
    };
    if canon == Path::new("/") {
        return refuse();
    }
    let mut protected: Vec<PathBuf> = Vec::new();
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        protected.push(fs::canonicalize(home).unwrap_or_else(|_| crate::engine::resolved(home)));
    }
    if let Ok(c) = fs::canonicalize(cwd) {
        if let Some(parent) = c.parent() {
            protected.push(parent.to_path_buf());
        }
        protected.push(c);
    }
    if protected.iter().any(|dir| *dir == canon) {
        return refuse();
    }
    Ok(())
}

fn secure_delete_inner(p: &Path) -> Result<(), String> {
    let md = fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let ft = md.file_type();
    let mut rng = XorShift::seeded(md.len());

    if ft.is_dir() {
        let mut first_err: Option<String> = None;
        match fs::read_dir(p) {
            Ok(rd) => {
                for entry in rd {
                    match entry {
                        Ok(entry) => {
                            // Children of an already-guarded directory
                            // cannot themselves be root/home/dot (read_dir
                            // never yields `.`/`..`, and symlinks are
                            // unlinked, not followed), so no re-guard —
                            // and no canonicalise per file in a big tree.
                            if let Err(e) = secure_delete_inner(&entry.path()) {
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                            }
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(format!("{}: {e}", p.display()));
                            }
                        }
                    }
                }
            }
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
        // Rename before rmdir so the original name doesn't linger.
        let renamed = random_sibling(p, &mut rng);
        let target = if fs::rename(p, &renamed).is_ok() {
            renamed
        } else {
            p.to_path_buf()
        };
        match fs::remove_dir(&target) {
            Ok(()) => {
                fsync_parent(p);
                match first_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
            Err(e) => Err(first_err.unwrap_or_else(|| format!("{}: {e}", p.display()))),
        }
    } else if ft.is_file() {
        // Hard-linked file: overwriting would destroy the data under every
        // other name too. Unlink this name only and say so in the docs —
        // the content survives until the last link is deleted.
        if md.nlink() > 1 {
            fs::remove_file(p).map_err(|e| format!("{}: {e}", p.display()))?;
            fsync_parent(p);
            return Ok(());
        }
        overwrite_file(p)?;
        let renamed = random_sibling(p, &mut rng);
        let target = if fs::rename(p, &renamed).is_ok() {
            renamed
        } else {
            p.to_path_buf()
        };
        fs::remove_file(&target).map_err(|e| format!("{}: {e}", p.display()))?;
        fsync_parent(p);
        Ok(())
    } else {
        // Symlink, FIFO, socket, device: unlink the name only. Never open
        // it (a FIFO would block; a symlink would hit the target).
        fs::remove_file(p).map_err(|e| format!("{}: {e}", p.display()))?;
        fsync_parent(p);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Recent + favorites persistence
// ---------------------------------------------------------------------------
//
// Both lists are plain text, one path per line, in the app config dir
// (`$XDG_CONFIG_HOME/astro-files/` or `~/.config/astro-files/`, matching
// settings.txt). Paths containing a newline cannot be represented and
// will not round-trip — same limitation as the settings file. Existence
// of the listed paths is not checked on load; the UI can grey out
// missing entries. Callers should store absolute paths.

/// The Astro Files config directory: `$XDG_CONFIG_HOME/astro-files`, or
/// `~/.config/astro-files` when XDG is unset/empty.
pub fn config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("astro-files");
        }
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".config").join("astro-files"),
        _ => PathBuf::from(".config").join("astro-files"),
    }
}

fn load_list(path: &Path) -> Vec<PathBuf> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let p = PathBuf::from(line);
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

/// Write `items` one per line via a temp file + rename, so a crash
/// mid-write can't leave a truncated list behind.
fn save_list(path: &Path, items: &[PathBuf]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for item in items {
        let line = item.to_string_lossy();
        // One path per line: a path containing a newline would corrupt the
        // list (and inject fake entries), so it is simply not stored.
        if line.contains('\n') || line.contains('\r') {
            continue;
        }
        text.push_str(&line);
        text.push('\n');
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "txt.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_file(&tmp);
    {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(text.as_bytes())?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Recent files/folders, newest first, at most [`MAX_RECENT`] entries.
/// Empty if the list doesn't exist yet.
pub fn load_recent_from(dir: &Path) -> Vec<PathBuf> {
    let mut list = load_list(&dir.join("recent.txt"));
    list.truncate(MAX_RECENT);
    list
}

/// [`load_recent_from`] using the real config directory.
pub fn load_recent() -> Vec<PathBuf> {
    load_recent_from(&config_dir())
}

/// Record `p` as the most recent entry in `dir/recent.txt`: moved to the
/// front if already present, list capped at [`MAX_RECENT`]. Best-effort —
/// IO errors are ignored (a file manager shouldn't fail to open a folder
/// because it couldn't update its recent list).
pub fn push_recent_to(dir: &Path, p: &Path) {
    let mut list = load_recent_from(dir);
    list.retain(|x| x != p);
    list.insert(0, p.to_path_buf());
    list.truncate(MAX_RECENT);
    let _ = save_list(&dir.join("recent.txt"), &list);
}

/// [`push_recent_to`] using the real config directory.
pub fn push_recent(p: &Path) {
    push_recent_to(&config_dir(), p);
}

/// Favorite files/folders in saved order, duplicates removed. Empty if
/// the list doesn't exist yet.
pub fn load_favorites_from(dir: &Path) -> Vec<PathBuf> {
    load_list(&dir.join("favorites.txt"))
}

/// [`load_favorites_from`] using the real config directory.
pub fn load_favorites() -> Vec<PathBuf> {
    load_favorites_from(&config_dir())
}

/// Save favorites to `dir/favorites.txt`, duplicates removed (first
/// occurrence wins), order preserved. Best-effort — IO errors are ignored.
pub fn save_favorites_to(dir: &Path, favorites: &[PathBuf]) {
    let mut seen: HashSet<&PathBuf> = HashSet::new();
    let deduped: Vec<PathBuf> = favorites
        .iter()
        .filter(|p| seen.insert(p))
        .cloned()
        .collect();
    let _ = save_list(&dir.join("favorites.txt"), &deduped);
}

/// [`save_favorites_to`] using the real config directory.
pub fn save_favorites(favorites: &[PathBuf]) {
    save_favorites_to(&config_dir(), favorites);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "astro-tools-test-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let p = self.join(name);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, data).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Deterministic pseudo-random bytes.
    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 31 + 7) % 251) as u8).collect()
    }

    // -- checksums --------------------------------------------------------

    #[test]
    fn checksum_known_vectors() {
        let td = TempDir::new("sum");
        let abc = td.write("abc.txt", b"abc");
        assert_eq!(
            sha256_file(&abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            md5_file(&abc).unwrap(),
            "900150983cd24fb0d6963f7d28e17f72"
        );

        let empty = td.write("empty", b"");
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            md5_file(&empty).unwrap(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
    }

    #[test]
    fn checksum_streams_large_file() {
        use sha2::Digest as _;
        let td = TempDir::new("sum-big");
        let data = pattern(200_003); // > 3x the 64 KiB buffer, not aligned
        let p = td.write("big.bin", &data);
        let expected = hex(&sha2::Sha256::digest(&data));
        assert_eq!(sha256_file(&p).unwrap(), expected);
    }

    #[test]
    fn checksum_errors() {
        let td = TempDir::new("sum-err");
        assert!(sha256_file(&td.join("nope")).is_err());
        assert!(md5_file(&td.join("nope")).is_err());
        assert!(sha256_file(&td.0).is_err(), "directory must error");
    }

    // -- duplicates -------------------------------------------------------

    #[test]
    fn duplicates_found_and_ignored() {
        let td = TempDir::new("dup");
        let content = pattern(5_000);
        let a = td.write("a.txt", &content);
        let b = td.write("b.txt", &content);
        let c = td.write("sub/c.txt", &content);
        let hidden = td.write(".hidden", &content); // hidden files included
        td.write("d.txt", &vec![0xAA; 5_000]); // same size, different content
        td.write("unique.txt", b"only one of this size!!");
        td.write("empty1", b"");
        td.write("empty2", b""); // empty files ignored
        #[cfg(unix)]
        std::os::unix::fs::symlink(&a, td.join("link-to-a")).unwrap();

        let calls = RefCell::new(Vec::new());
        let groups = find_duplicates(&td.0, &|n| calls.borrow_mut().push(n));

        assert_eq!(groups.len(), 1, "groups: {groups:?}");
        let g = &groups[0];
        assert_eq!(g.size, 5_000);
        assert_eq!(g.hash, sha256_file(&a).unwrap());
        let mut expected = vec![a, b, c, hidden];
        expected.sort();
        assert_eq!(g.paths, expected);
        assert_eq!(g.wasted(), 15_000);
        assert_eq!(wasted_bytes(&groups), 15_000);

        // Progress: hashed candidates = a, b, c, .hidden, d (same size).
        // unique.txt (unique size) and empties are never hashed; the
        // symlink is skipped.
        assert_eq!(*calls.borrow(), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn duplicates_none_and_missing_root() {
        let td = TempDir::new("dup-none");
        td.write("one", b"1");
        td.write("two", b"22");
        td.write("three", b"333");
        assert!(find_duplicates(&td.0, &|_| {}).is_empty());
        assert!(find_duplicates(&td.join("does-not-exist"), &|_| {}).is_empty());
        assert_eq!(wasted_bytes(&[]), 0);
    }

    #[test]
    fn duplicates_sorted_by_wasted_desc() {
        let td = TempDir::new("dup-sort");
        // Group 1: 100 bytes x2 -> wasted 100. Group 2: 40 bytes x4 -> 120.
        td.write("g1a", &vec![1u8; 100]);
        td.write("g1b", &vec![1u8; 100]);
        for i in 0..4 {
            td.write(&format!("g2-{i}"), &vec![2u8; 40]);
        }
        let groups = find_duplicates(&td.0, &|_| {});
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].wasted(), 120);
        assert_eq!(groups[1].wasted(), 100);
        assert_eq!(wasted_bytes(&groups), 220);
    }

    // -- split / join -----------------------------------------------------

    #[test]
    fn split_join_roundtrip() {
        let td = TempDir::new("split");
        let data = pattern(100_003);
        let src = td.write("movie.mkv", &data);
        let parts = split_file(&src, 10_000).unwrap();
        assert_eq!(parts.len(), 11);
        assert_eq!(parts[0], td.join("movie.mkv.part001"));
        assert_eq!(parts[10], td.join("movie.mkv.part011"));
        assert_eq!(fs::metadata(&parts[0]).unwrap().len(), 10_000);
        assert_eq!(fs::metadata(&parts[10]).unwrap().len(), 3);

        let manifest = fs::read_to_string(td.join("movie.mkv.parts.txt")).unwrap();
        assert!(manifest.contains("name=movie.mkv"), "{manifest}");
        assert!(manifest.contains("size=100003"), "{manifest}");
        assert!(manifest.contains("parts=11"), "{manifest}");
        assert!(
            manifest.contains(&format!("sha256={}", sha256_file(&src).unwrap())),
            "{manifest}"
        );

        fs::remove_file(&src).unwrap();
        let joined = join_parts(&parts[0]).unwrap();
        assert_eq!(joined, src);
        assert_eq!(fs::read(&joined).unwrap(), data);
    }

    #[test]
    fn split_exact_multiple_and_empty() {
        let td = TempDir::new("split-edge");
        let src = td.write("exact.bin", &pattern(20_000));
        let parts = split_file(&src, 10_000).unwrap();
        assert_eq!(parts.len(), 2, "no trailing empty part");
        fs::remove_file(&src).unwrap();
        assert_eq!(fs::read(join_parts(&parts[0]).unwrap()).unwrap(), pattern(20_000));

        let empty = td.write("empty.bin", b"");
        let parts = split_file(&empty, 10_000).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(fs::metadata(&parts[0]).unwrap().len(), 0);
        fs::remove_file(&empty).unwrap();
        let joined = join_parts(&parts[0]).unwrap();
        assert_eq!(fs::read(&joined).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn split_errors() {
        let td = TempDir::new("split-err");
        let src = td.write("x.bin", b"data");
        assert!(split_file(&src, 0).is_err());
        assert!(split_file(&td.join("nope"), 100).is_err());
        assert!(split_file(&td.0, 100).is_err(), "directory must error");
    }

    #[test]
    fn join_missing_part_errors() {
        let td = TempDir::new("join-missing");
        let src = td.write("data.bin", &pattern(30_000));
        let parts = split_file(&src, 10_000).unwrap();
        fs::remove_file(&src).unwrap();
        fs::remove_file(&parts[1]).unwrap();
        let err = join_parts(&parts[0]).unwrap_err();
        assert!(err.contains("missing part 2"), "err: {err}");
        assert!(!src.exists(), "failed join must not create output");
    }

    #[test]
    fn join_without_manifest_and_via_later_part() {
        let td = TempDir::new("join-nomanifest");
        let data = pattern(25_000);
        let src = td.write("data.bin", &data);
        let parts = split_file(&src, 10_000).unwrap();
        fs::remove_file(&src).unwrap();
        fs::remove_file(td.join("data.bin.parts.txt")).unwrap();
        // Passing part002 still reassembles from part001.
        let joined = join_parts(&parts[1]).unwrap();
        assert_eq!(fs::read(&joined).unwrap(), data);
    }

    #[test]
    fn join_corrupt_part_fails_and_preserves_existing() {
        let td = TempDir::new("join-corrupt");
        let src = td.write("data.bin", &pattern(20_000));
        let parts = split_file(&src, 10_000).unwrap();
        fs::remove_file(&src).unwrap();
        // Flip a byte in part002, keeping its size.
        let mut bytes = fs::read(&parts[1]).unwrap();
        bytes[0] ^= 0xFF;
        fs::write(&parts[1], &bytes).unwrap();
        let err = join_parts(&parts[0]).unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "err: {err}");
        assert!(!src.exists(), "failed join must not create output");
        // A pre-existing output is refused up front and survives
        // untouched, even before the corrupt part is examined.
        fs::write(&src, b"sentinel").unwrap();
        let err = join_parts(&parts[0]).unwrap_err();
        assert!(err.contains("already exists"), "err: {err}");
        assert_eq!(fs::read(&src).unwrap(), b"sentinel");
    }

    #[test]
    fn join_rejects_non_part_name() {
        let td = TempDir::new("join-name");
        let p = td.write("regular.txt", b"hi");
        assert!(join_parts(&p).is_err());
        let p2 = td.write("x.part1", b"hi");
        assert!(join_parts(&p2).is_err(), "needs at least 3 digits");
    }

    // -- secure delete ----------------------------------------------------

    #[test]
    fn secure_delete_file_and_tree() {
        let td = TempDir::new("secdel");
        let f = td.write("secret.txt", &pattern(10_000));
        secure_delete(&f).unwrap();
        assert!(!f.exists());

        let outside = td.write("outside.txt", b"keep me");
        td.write("tree/a/b/deep.txt", &pattern(1_000));
        td.write("tree/top.txt", b"top");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, td.join("tree/link")).unwrap();
        secure_delete(&td.join("tree")).unwrap();
        assert!(!td.join("tree").exists());
        assert_eq!(fs::read(&outside).unwrap(), b"keep me", "symlink target untouched");
        // No renamed leftovers in the directory.
        let leftovers: Vec<_> = fs::read_dir(&td.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".astro-del-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[test]
    fn secure_delete_symlink_and_missing() {
        let td = TempDir::new("secdel-link");
        let target = td.write("target.txt", b"data");
        #[cfg(unix)]
        {
            let link = td.join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            secure_delete(&link).unwrap();
            assert!(!link.exists());
            assert_eq!(fs::read(&target).unwrap(), b"data");
        }
        assert!(secure_delete(&td.join("does-not-exist")).is_err());
    }

    #[test]
    fn secure_delete_readonly_file() {
        let td = TempDir::new("secdel-ro");
        let f = td.write("ro.txt", b"read only");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o444)).unwrap();
        secure_delete(&f).unwrap();
        assert!(!f.exists());
    }

    // -- recent / favorites -------------------------------------------------

    #[test]
    fn secure_delete_refuses_root_and_dot() {
        assert!(secure_delete(Path::new("/")).is_err());
        assert!(secure_delete(Path::new(".")).is_err());
        assert!(secure_delete(Path::new("..")).is_err());
        assert!(secure_delete(Path::new("")).is_err());
    }
    #[test]
    fn recent_roundtrip_dedupe_and_cap() {
        let td = TempDir::new("recent");
        let cfg = td.join("cfg");
        assert!(load_recent_from(&cfg).is_empty(), "missing dir -> empty");

        push_recent_to(&cfg, Path::new("/home/user/a"));
        push_recent_to(&cfg, Path::new("/home/user/b"));
        push_recent_to(&cfg, Path::new("/home/user/a")); // moves to front
        assert_eq!(
            load_recent_from(&cfg),
            vec![PathBuf::from("/home/user/a"), PathBuf::from("/home/user/b")]
        );

        for i in 0..35 {
            push_recent_to(&cfg, &PathBuf::from(format!("/tmp/item-{i}")));
        }
        let list = load_recent_from(&cfg);
        assert_eq!(list.len(), MAX_RECENT);
        assert_eq!(list[0], PathBuf::from("/tmp/item-34"), "newest first");
        assert_eq!(list[MAX_RECENT - 1], PathBuf::from("/tmp/item-5"));
    }

    #[test]
    fn favorites_roundtrip() {
        let td = TempDir::new("favs");
        let cfg = td.join("nested/cfg"); // created on save
        assert!(load_favorites_from(&cfg).is_empty());

        let favs = vec![
            PathBuf::from("/home/user/Documents"),
            PathBuf::from("/home/user/Pictures"),
            PathBuf::from("/home/user/Documents"), // duplicate dropped
            PathBuf::from("/mnt/data"),
        ];
        save_favorites_to(&cfg, &favs);
        assert_eq!(
            load_favorites_from(&cfg),
            vec![
                PathBuf::from("/home/user/Documents"),
                PathBuf::from("/home/user/Pictures"),
                PathBuf::from("/mnt/data"),
            ]
        );

        save_favorites_to(&cfg, &[]);
        assert!(load_favorites_from(&cfg).is_empty());
    }

    #[test]
    fn duplicates_unreadable_subdir_terminates() {
        let td = TempDir::new("dup-unreadable");
        td.write("a.bin", b"same-content");
        let sub = td.join("locked");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("b.bin"), b"same-content").unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
        let groups = find_duplicates(&td.0, &|_| {});
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(groups.len() <= 1);
    }
    #[test]
    fn join_huge_manifest_parts_errors_not_panics() {
        let td = TempDir::new("join-huge");
        td.write("x.bin.part001", b"abc");
        td.write("x.bin.parts.txt", b"name=x.bin\nsize=3\nparts=999999999999\n");
        assert!(join_parts(&td.join("x.bin.part001")).is_err());
    }
    #[test]
    fn split_does_not_follow_symlinked_part() {
        let td = TempDir::new("split-symlink");
        let src = td.write("data.bin", b"0123456789");
        let victim = td.write("victim.txt", b"precious");
        std::os::unix::fs::symlink(&victim, td.join("data.bin.part001")).unwrap();
        // Refused outright: never write through, remove, or replace a
        // symlinked part name.
        assert!(split_file(&src, 4).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"precious", "split must not write through a symlinked part name");
        assert_eq!(fs::read_link(td.join("data.bin.part001")).unwrap(), victim);
        assert!(!td.join("data.bin.parts.txt").exists(), "no manifest from a refused split");
    }
    #[test]
    fn secure_delete_hardlink_keeps_other_name() {
        let td = TempDir::new("secdel-hardlink");
        let a = td.write("a.txt", b"shared data");
        let b = td.join("b.txt");
        fs::hard_link(&a, &b).unwrap();
        secure_delete(&a).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read(&b).unwrap(), b"shared data", "overwriting a hard-linked file destroys the other name's data");
    }
    #[test]
    fn recent_newline_path_not_corrupted() {
        let td = TempDir::new("recent-newline");
        push_recent_to(&td.0, Path::new("/tmp/evil\n/tmp/injected"));
        let list = load_recent_from(&td.0);
        assert!(!list.iter().any(|p| p == Path::new("/tmp/injected")), "newline in path must not inject entries: {list:?}");
        assert!(!list.iter().any(|p| p == Path::new("/tmp/evil")), "{list:?}");
    }
    #[test]
    fn split_join_refuse_to_overwrite_existing() {
        let td = TempDir::new("split-guard");
        let src = td.write("data.bin", &pattern(25_000));
        let parts = split_file(&src, 10_000).unwrap();
        let part_bytes: Vec<Vec<u8>> = parts.iter().map(|p| fs::read(p).unwrap()).collect();
        let manifest_bytes = fs::read(td.join("data.bin.parts.txt")).unwrap();
        // Re-split over the old parts/manifest: refused, all intact.
        let err = split_file(&src, 10_000).unwrap_err();
        assert!(err.contains("already exists"), "err: {err}");
        for (p, b) in parts.iter().zip(&part_bytes) {
            assert_eq!(&fs::read(p).unwrap(), b, "existing part must not be overwritten");
        }
        assert_eq!(fs::read(td.join("data.bin.parts.txt")).unwrap(), manifest_bytes);
        // Join while the original still exists: refused, original intact.
        let err = join_parts(&parts[0]).unwrap_err();
        assert!(err.contains("already exists"), "err: {err}");
        assert_eq!(fs::read(&src).unwrap(), pattern(25_000));
        // Broken symlink at the output name also blocks the join.
        fs::remove_file(&src).unwrap();
        std::os::unix::fs::symlink(td.join("nowhere"), &src).unwrap();
        assert!(join_parts(&parts[0]).is_err());
        assert_eq!(fs::read_link(&src).unwrap(), td.join("nowhere"));
        // Removing it lets the join proceed normally.
        fs::remove_file(&src).unwrap();
        assert_eq!(fs::read(join_parts(&parts[0]).unwrap()).unwrap(), pattern(25_000));
    }
    #[test]
    fn split_orphan_manifest_or_stale_part_blocks_and_survives() {
        let td = TempDir::new("split-orphan");
        let src = td.write("data.bin", b"0123456789");
        // Orphan manifest (create-new must not truncate it).
        td.write("data.bin.parts.txt", b"old manifest");
        assert!(split_file(&src, 4).is_err());
        assert_eq!(fs::read(td.join("data.bin.parts.txt")).unwrap(), b"old manifest");
        assert!(!td.join("data.bin.part001").exists(), "refused split creates no parts");
        fs::remove_file(td.join("data.bin.parts.txt")).unwrap();
        // Stale higher part from an earlier, larger split.
        td.write("data.bin.part007", b"stale");
        assert!(split_file(&src, 4).is_err());
        assert_eq!(fs::read(td.join("data.bin.part007")).unwrap(), b"stale");
        assert!(!td.join("data.bin.part001").exists());
    }
    #[test]
    fn secure_delete_guard_canonical_root_home_and_dot() {
        let td = TempDir::new("secdel-guard");
        let home = td.join("home");
        fs::create_dir_all(home.join("sub")).unwrap();
        let cwd = td.join("work");
        fs::create_dir_all(cwd.join("inner")).unwrap();
        let guard = |p: &Path| secure_delete_guard(p, Some(&home), &cwd);
        // Root in every spelling.
        for p in ["/", "//", "/.", "/..", "/tmp/.."] {
            assert!(guard(Path::new(p)).is_err(), "{p} must be refused");
        }
        // Home and dot-equivalents, however spelled.
        assert!(guard(&home).is_err());
        assert!(guard(&home.join(".")).is_err());
        assert!(guard(&home.join("sub/..")).is_err());
        assert!(guard(&cwd).is_err(), "cwd itself");
        assert!(guard(&cwd.join("inner/..")).is_err(), "cwd via ..");
        assert!(guard(&td.0).is_err(), "parent of cwd (.. equivalent)");
        assert!(guard(Path::new("")).is_err());
        // Through a symlinked parent into home.
        let link = td.join("link-home");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        assert!(guard(&link.join(".")).is_err(), "symlinked parent resolving to home");
        // Ordinary paths pass, including a symlink *to* home (unlinking
        // the link never touches the target) and nonexistent paths
        // (reported as not-found by the delete itself).
        assert!(guard(&home.join("sub")).is_ok());
        assert!(guard(&cwd.join("inner")).is_ok());
        assert!(guard(&link).is_ok(), "the symlink itself may be deleted");
        assert!(guard(&td.join("does-not-exist")).is_ok());
        // And the public entry still refuses literal dot spellings.
        assert!(secure_delete(Path::new("./")).is_err());
        assert!(secure_delete(Path::new("../")).is_err());
    }
    #[test]
    fn reverify_before_trash_catches_changes_and_last_copy() {
        let td = TempDir::new("dup-reverify");
        let content = pattern(4_000);
        let a = td.write("a.txt", &content);
        let b = td.write("b.txt", &content);
        let c = td.write("c.txt", &content);
        let groups = find_duplicates(&td.0, &|_| {});
        assert_eq!(groups.len(), 1);
        // Unchanged checked copy with keepers left: safe.
        let (safe, errors) = reverify_before_trash(&groups, &HashSet::from([b.clone()]));
        assert_eq!(safe, vec![b.clone()]);
        assert!(errors.is_empty(), "{errors:?}");
        // File edited after the scan (same size): no longer a duplicate.
        fs::write(&b, vec![0xEE; 4_000]).unwrap();
        let (safe, errors) = reverify_before_trash(&groups, &HashSet::from([b.clone()]));
        assert!(safe.is_empty(), "changed file must not be trashed: {safe:?}");
        assert_eq!(errors.len(), 1);
        // Replaced by a symlink to the keeper: refused.
        fs::remove_file(&b).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let (safe, _) = reverify_before_trash(&groups, &HashSet::from([b.clone()]));
        assert!(safe.is_empty());
        fs::remove_file(&b).unwrap();
        fs::write(&b, &content).unwrap();
        // Every copy checked: refuse to trash the last verified copies.
        let all: HashSet<PathBuf> = [a.clone(), b.clone(), c.clone()].into_iter().collect();
        let (safe, errors) = reverify_before_trash(&groups, &all);
        assert!(safe.is_empty(), "last copy must survive: {safe:?}");
        assert!(errors.iter().any(|e| e.contains("last verified copy")), "{errors:?}");
        // Keeper changed, checked copy unchanged: still refused, since
        // no verified keeper would remain.
        fs::write(&a, vec![0x11; 4_000]).unwrap();
        fs::write(&c, vec![0x22; 4_000]).unwrap();
        let (safe, errors) = reverify_before_trash(&groups, &HashSet::from([b.clone()]));
        assert!(safe.is_empty(), "{safe:?}");
        assert!(!errors.is_empty());
        // Checked path in no group: refused.
        let stray = td.write("stray.txt", b"stray");
        let (safe, errors) = reverify_before_trash(&groups, &HashSet::from([stray]));
        assert!(safe.is_empty() && errors.len() == 1);
    }

}
