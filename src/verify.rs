//! Copy verification, resume planning, GVfs mounts, and columns-view data
//! for Astro Files v2.3.
//!
//! Nothing in here mutates the filesystem: verification and resume planning
//! only read, so the caller decides what to copy, skip, or clean up. The
//! hashing calls ([`verify_pairs`], [`plan_resume`]) block on disk I/O and
//! should run on a worker thread, not the UI thread. Files are hashed with
//! SHA-256 (the `sha2` crate, already a dependency) in parallel across
//! files, and results always come back in deterministic (sorted-walk)
//! order regardless of which worker finished first.
//!
//! Pair semantics match `engine::copy_pairs`: each `(src, dst)` pair may
//! name a file, a symlink, or a whole directory tree, which is expanded
//! recursively (hidden files included, symlinked directories not followed).
//! Verification is one-directional — it proves everything under `src`
//! arrived intact at `dst`; extra files that exist only under `dst` are
//! not reported, and permissions/mtimes are not compared.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Suffix the copy engine appends to a destination while it is being
/// written (`engine::copy_one_file` writes `dst` + this, then renames).
pub const PARTIAL_SUFFIX: &str = ".astro-partial";

/// Streaming buffer size for hashing.
const BUF_SIZE: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Hashing
// ---------------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// SHA-256 of the first `limit` bytes of a file (whole file if `None`).
fn hash_file(path: &Path, limit: Option<u64>) -> io::Result<[u8; 32]> {
    use sha2::Digest as _;
    let mut f = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; BUF_SIZE];
    let mut remaining = limit.unwrap_or(u64::MAX);
    while remaining > 0 {
        let want = remaining.min(BUF_SIZE as u64) as usize;
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finalize().into())
}

/// SHA-256 of a regular file's contents as lowercase hex, streamed in
/// 64 KiB chunks. Follows symlinks; directories are an error.
pub fn file_sha256(path: &Path) -> Result<String, String> {
    let md = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    hash_file(path, None)
        .map(|h| hex(&h))
        .map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Pair expansion (shared by verify + resume)
// ---------------------------------------------------------------------------

fn kind_name(md: &fs::Metadata) -> &'static str {
    let ft = md.file_type();
    if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "directory"
    } else if ft.is_file() {
        "file"
    } else if ft.is_fifo() {
        "fifo"
    } else if ft.is_socket() {
        "socket"
    } else if ft.is_block_device() {
        "block device"
    } else if ft.is_char_device() {
        "char device"
    } else {
        "special file"
    }
}

/// One leaf of an expanded pair: a file, symlink, or empty directory.
/// Non-empty directories are implicit in their children's paths.
#[derive(Clone, Debug)]
enum LeafKind {
    File { size: u64 },
    Symlink { target: PathBuf },
    EmptyDir,
}

#[derive(Clone, Debug)]
struct Leaf {
    src: PathBuf,
    dst: PathBuf,
    kind: LeafKind,
}

/// Expand pairs into leaves plus structural problems (missing/unreadable
/// source, special files, a non-directory sitting where a directory must
/// go). A structural problem prunes its subtree so one root cause does not
/// flood the result with one entry per descendant.
fn expand_pairs(pairs: &[(PathBuf, PathBuf)]) -> (Vec<Leaf>, Vec<Mismatch>) {
    let mut leaves = Vec::new();
    let mut problems = Vec::new();
    for (src, dst) in pairs {
        expand_one(src, dst, &mut leaves, &mut problems);
    }
    (leaves, problems)
}

fn expand_one(src: &Path, dst: &Path, leaves: &mut Vec<Leaf>, problems: &mut Vec<Mismatch>) {
    let md = match fs::symlink_metadata(src) {
        Ok(md) => md,
        Err(e) => {
            let kind = if e.kind() == io::ErrorKind::NotFound {
                MismatchKind::MissingSource
            } else {
                MismatchKind::IoError(e.to_string())
            };
            problems.push(Mismatch { src: src.to_path_buf(), dst: dst.to_path_buf(), kind });
            return;
        }
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        match fs::read_link(src) {
            Ok(target) => leaves.push(Leaf {
                src: src.to_path_buf(),
                dst: dst.to_path_buf(),
                kind: LeafKind::Symlink { target },
            }),
            Err(e) => problems.push(Mismatch {
                src: src.to_path_buf(),
                dst: dst.to_path_buf(),
                kind: MismatchKind::IoError(e.to_string()),
            }),
        }
    } else if ft.is_dir() {
        // If something non-directory (or a broken symlink) occupies the
        // destination directory path, every child would fail the same
        // way — report the conflict once and prune. A symlink *to* a
        // directory is fine: the engine's create_dir_all follows it.
        if let Ok(dmd) = fs::symlink_metadata(dst) {
            let dst_is_dir = fs::metadata(dst).map(|m| m.is_dir()).unwrap_or(false);
            if !dst_is_dir {
                problems.push(Mismatch {
                    src: src.to_path_buf(),
                    dst: dst.to_path_buf(),
                    kind: MismatchKind::TypeMismatch {
                        src_kind: "directory",
                        dst_kind: kind_name(&dmd),
                    },
                });
                return;
            }
        }
        let mut children: Vec<PathBuf> = match fs::read_dir(src) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(e) => {
                problems.push(Mismatch {
                    src: src.to_path_buf(),
                    dst: dst.to_path_buf(),
                    kind: MismatchKind::IoError(e.to_string()),
                });
                return;
            }
        };
        if children.is_empty() {
            leaves.push(Leaf {
                src: src.to_path_buf(),
                dst: dst.to_path_buf(),
                kind: LeafKind::EmptyDir,
            });
            return;
        }
        children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for child in children {
            let name = child.file_name().expect("read_dir child has a name");
            expand_one(&child, &dst.join(name), leaves, problems);
        }
    } else if ft.is_file() {
        leaves.push(Leaf {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            kind: LeafKind::File { size: md.len() },
        });
    } else {
        problems.push(Mismatch {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            kind: MismatchKind::UnsupportedSource { src_kind: kind_name(&md) },
        });
    }
}

/// Map over items on a small worker pool, preserving input order.
/// Hashing many files is the bottleneck in verify/resume, so this is
/// where the parallelism lives; a single huge file is still one stream.
fn map_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let workers = items.len().min(cores).min(8);
    if workers <= 1 {
        return items.iter().map(&f).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]);
                results.lock().unwrap()[i] = Some(r);
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every item was processed"))
        .collect()
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Why one source item does not match its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MismatchKind {
    /// Source does not exist (anymore).
    MissingSource,
    /// Destination does not exist.
    MissingDestination,
    /// Both are regular files but of different sizes (contents not hashed).
    SizeMismatch { src_size: u64, dst_size: u64 },
    /// Same size, different SHA-256.
    ContentMismatch { src_sha256: String, dst_sha256: String },
    /// Different filesystem types, e.g. file vs symlink.
    TypeMismatch { src_kind: &'static str, dst_kind: &'static str },
    /// Both are symlinks but point at different targets.
    SymlinkMismatch { src_target: PathBuf, dst_target: PathBuf },
    /// Source is a fifo/socket/device — the copy engine skips these too.
    UnsupportedSource { src_kind: &'static str },
    /// Reading either side failed.
    IoError(String),
}

/// One verified mismatch between a source item and its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub kind: MismatchKind,
}

impl Mismatch {
    /// One-line human-readable summary, e.g. for an error list in the UI.
    pub fn reason(&self) -> String {
        let detail = match &self.kind {
            MismatchKind::MissingSource => "source missing".to_string(),
            MismatchKind::MissingDestination => "destination missing".to_string(),
            MismatchKind::SizeMismatch { src_size, dst_size } => {
                format!("size differs ({src_size} != {dst_size} bytes)")
            }
            MismatchKind::ContentMismatch { src_sha256, dst_sha256 } => format!(
                "content differs (sha256 {}… != {}…)",
                &src_sha256[..12.min(src_sha256.len())],
                &dst_sha256[..12.min(dst_sha256.len())]
            ),
            MismatchKind::TypeMismatch { src_kind, dst_kind } => {
                format!("type differs (source is {src_kind}, destination is {dst_kind})")
            }
            MismatchKind::SymlinkMismatch { src_target, dst_target } => format!(
                "symlink target differs ({} != {})",
                src_target.display(),
                dst_target.display()
            ),
            MismatchKind::UnsupportedSource { src_kind } => {
                format!("unsupported source type ({src_kind})")
            }
            MismatchKind::IoError(e) => e.clone(),
        };
        format!("{} -> {}: {detail}", self.src.display(), self.dst.display())
    }
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason())
    }
}

/// Compare one expanded leaf against its destination.
fn verify_leaf(leaf: &Leaf) -> Option<Mismatch> {
    let mismatch = |kind: MismatchKind| {
        Some(Mismatch { src: leaf.src.clone(), dst: leaf.dst.clone(), kind })
    };
    let dmd = match fs::symlink_metadata(&leaf.dst) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return mismatch(MismatchKind::MissingDestination);
        }
        Err(e) => return mismatch(MismatchKind::IoError(e.to_string())),
    };
    match &leaf.kind {
        LeafKind::File { size } => {
            if !dmd.file_type().is_file() {
                return mismatch(MismatchKind::TypeMismatch {
                    src_kind: "file",
                    dst_kind: kind_name(&dmd),
                });
            }
            if dmd.len() != *size {
                return mismatch(MismatchKind::SizeMismatch {
                    src_size: *size,
                    dst_size: dmd.len(),
                });
            }
            // Same inode (hard link / src == dst): contents are identical
            // by construction, skip hashing both sides.
            if let Ok(smd) = fs::metadata(&leaf.src) {
                if smd.dev() == dmd.dev() && smd.ino() == dmd.ino() {
                    return None;
                }
            }
            match (hash_file(&leaf.src, None), hash_file(&leaf.dst, None)) {
                (Ok(a), Ok(b)) if a == b => None,
                (Ok(a), Ok(b)) => mismatch(MismatchKind::ContentMismatch {
                    src_sha256: hex(&a),
                    dst_sha256: hex(&b),
                }),
                (Err(e), _) | (_, Err(e)) => mismatch(MismatchKind::IoError(e.to_string())),
            }
        }
        LeafKind::Symlink { target } => {
            if !dmd.file_type().is_symlink() {
                return mismatch(MismatchKind::TypeMismatch {
                    src_kind: "symlink",
                    dst_kind: kind_name(&dmd),
                });
            }
            match fs::read_link(&leaf.dst) {
                Ok(dst_target) if dst_target == *target => None,
                Ok(dst_target) => mismatch(MismatchKind::SymlinkMismatch {
                    src_target: target.clone(),
                    dst_target,
                }),
                Err(e) => mismatch(MismatchKind::IoError(e.to_string())),
            }
        }
        LeafKind::EmptyDir => {
            // A symlink to a directory counts as the directory being there.
            if fs::metadata(&leaf.dst).map(|m| m.is_dir()).unwrap_or(false) {
                None
            } else {
                mismatch(MismatchKind::TypeMismatch {
                    src_kind: "directory",
                    dst_kind: kind_name(&dmd),
                })
            }
        }
    }
}

/// Verify copied pairs byte-for-byte (SHA-256) and return every mismatch,
/// sorted by source path. An empty result means the copy is complete and
/// intact. Size is checked before hashing, so truncated/extended files
/// are reported without reading them.
pub fn verify_pairs(pairs: &[(PathBuf, PathBuf)]) -> Vec<Mismatch> {
    let (leaves, mut mismatches) = expand_pairs(pairs);
    mismatches.extend(map_parallel(&leaves, verify_leaf).into_iter().flatten());
    mismatches.sort_by(|a, b| a.src.cmp(&b.src).then_with(|| a.dst.cmp(&b.dst)));
    mismatches
}

// ---------------------------------------------------------------------------
// Resume planning + partial detection
// ---------------------------------------------------------------------------

/// The partial-file path the engine writes for a destination:
/// `dst` with [`PARTIAL_SUFFIX`] appended to the full file name
/// (`photo.jpg` -> `photo.jpg.astro-partial`, not `photo.astro-partial`).
pub fn partial_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_os_string();
    s.push(PARTIAL_SUFFIX);
    PathBuf::from(s)
}

/// True if `path`'s file name ends with [`PARTIAL_SUFFIX`].
pub fn is_partial_path(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.as_bytes().ends_with(PARTIAL_SUFFIX.as_bytes()))
        .unwrap_or(false)
}

/// Every `*.astro-partial` file under `root` (recursive, symlinked
/// directories not followed), sorted. For spotting leftovers of an
/// interrupted copy anywhere in a destination tree, including orphans
/// whose source pair is no longer known.
pub fn find_partials(root: &Path) -> Vec<PathBuf> {
    // The root itself may be the partial file being asked about.
    if is_partial_path(root) && root.symlink_metadata().map(|m| !m.is_dir()).unwrap_or(false) {
        return vec![root.to_path_buf()];
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if is_partial_path(&dir) && dir != root {
            out.push(dir);
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if is_partial_path(&path) {
                out.push(path);
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    out.sort();
    out
}

/// A leftover `.astro-partial` file found next to a planned destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialInfo {
    pub src: PathBuf,
    pub dst: PathBuf,
    /// The partial file itself (`partial_path(dst)`).
    pub partial: PathBuf,
    /// Bytes already present in the partial file (0 if it is not a
    /// regular file).
    pub partial_bytes: u64,
    /// Full source size.
    pub src_bytes: u64,
    /// Whether the partial file's bytes are exactly the first
    /// `partial_bytes` of the source. `None` when not checked
    /// (see [`ResumeOptions::check_partial_prefix`]) or unreadable.
    pub valid_prefix: Option<bool>,
    /// Byte offset a future append-style resume could continue from:
    /// `Some(partial_bytes)` iff `valid_prefix == Some(true)`.
    /// Note the current engine deletes partials and recopies whole
    /// files, so this is information for the caller, not yet acted on.
    pub resume_offset: Option<u64>,
}

/// Knobs for [`plan_resume_with_options`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeOptions {
    /// Hash same-size files to prove they are complete. With this off,
    /// "complete" means only "destination exists with the same size" —
    /// much faster on huge trees, but a same-size corruption or a
    /// different file of equal size is treated as done.
    pub verify_hash: bool,
    /// Hash each partial file against the source prefix to fill in
    /// [`PartialInfo::valid_prefix`] / `resume_offset`. Off by default:
    /// it reads the partial plus an equal slice of the source, which is
    /// wasted work while the engine recopies whole files anyway.
    pub check_partial_prefix: bool,
}

impl Default for ResumeOptions {
    fn default() -> Self {
        ResumeOptions { verify_hash: true, check_partial_prefix: false }
    }
}

/// The result of planning a resumed copy. `complete` and `needs_copy`
/// hold expanded leaf pairs (files, symlinks, empty directories), so
/// `needs_copy` can be handed straight to `engine::copy_pairs` — it
/// creates parent directories as needed. Non-empty directories appear in
/// neither list; they are implied by their children.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResumePlan {
    /// Already at the destination with matching size and hash: skip.
    pub complete: Vec<(PathBuf, PathBuf)>,
    /// Missing, truncated, or different at the destination: copy these.
    pub needs_copy: Vec<(PathBuf, PathBuf)>,
    /// Leftover `.astro-partial` files next to planned destinations,
    /// whether the destination itself is complete (stale, safe to
    /// delete) or still needs copying.
    pub partials: Vec<PartialInfo>,
    /// Items that can neither be skipped nor copied as-is (missing
    /// source, non-directory blocking a directory, unreadable source).
    pub errors: Vec<String>,
    /// Sum of source sizes in `complete`.
    pub bytes_complete: u64,
    /// Sum of source sizes in `needs_copy`.
    pub bytes_to_copy: u64,
}

impl ResumePlan {
    /// True when there is nothing left to copy and nothing went wrong.
    /// Stale partials alone do not block completion.
    pub fn is_fully_complete(&self) -> bool {
        self.needs_copy.is_empty() && self.errors.is_empty()
    }
}

enum LeafPlan {
    Complete,
    NeedsCopy,
    Error(String),
}

fn classify_leaf(leaf: &Leaf, opts: &ResumeOptions) -> (LeafPlan, Option<PartialInfo>) {
    // Partial detection is orthogonal to completeness: a finished file
    // can still have a stale partial beside it.
    let partial = match &leaf.kind {
        LeafKind::File { size } => detect_partial(leaf, *size, opts),
        _ => None,
    };
    let plan = match &leaf.kind {
        LeafKind::File { size } => classify_file(leaf, *size, opts),
        LeafKind::Symlink { target } => {
            // A directory in the way cannot be replaced by a symlink (the
            // engine would fail on it), so report it instead of planning a
            // copy that is guaranteed to error.
            if fs::symlink_metadata(&leaf.dst).map(|m| m.is_dir()).unwrap_or(false) {
                LeafPlan::Error(format!(
                    "{}: destination is a folder, source is a link",
                    leaf.dst.display()
                ))
            } else {
                match fs::read_link(&leaf.dst) {
                    Ok(dst_target) if dst_target == *target => LeafPlan::Complete,
                    // Missing, different target, or a plain file: the engine
                    // replaces it, so just copy.
                    _ => LeafPlan::NeedsCopy,
                }
            }
        }
        LeafKind::EmptyDir => {
            if fs::metadata(&leaf.dst).map(|m| m.is_dir()).unwrap_or(false) {
                LeafPlan::Complete
            } else if fs::symlink_metadata(&leaf.dst).is_ok() {
                LeafPlan::Error(format!(
                    "{}: destination exists and is not a directory",
                    leaf.dst.display()
                ))
            } else {
                LeafPlan::NeedsCopy
            }
        }
    };
    (plan, partial)
}

fn classify_file(leaf: &Leaf, size: u64, opts: &ResumeOptions) -> LeafPlan {
    let dmd = match fs::symlink_metadata(&leaf.dst) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LeafPlan::NeedsCopy,
        Err(_) => return LeafPlan::NeedsCopy, // let the copy attempt surface it
    };
    if dmd.file_type().is_dir() {
        return LeafPlan::Error(format!(
            "{}: destination is a directory, source is a file",
            leaf.dst.display()
        ));
    }
    if !dmd.file_type().is_file() || dmd.len() != size {
        // Symlink/other in the way, or wrong size: recopy (the engine
        // renames over the destination). No hashing needed.
        return LeafPlan::NeedsCopy;
    }
    if !opts.verify_hash {
        return LeafPlan::Complete;
    }
    if let Ok(smd) = fs::metadata(&leaf.src) {
        if smd.dev() == dmd.dev() && smd.ino() == dmd.ino() {
            return LeafPlan::Complete;
        }
    }
    match (hash_file(&leaf.src, None), hash_file(&leaf.dst, None)) {
        (Ok(a), Ok(b)) if a == b => LeafPlan::Complete,
        (Ok(_), Ok(_)) => LeafPlan::NeedsCopy,
        (Err(e), _) => LeafPlan::Error(format!("{}: {e}", leaf.src.display())),
        // Destination unreadable but source fine: overwriting may fix it.
        (_, Err(_)) => LeafPlan::NeedsCopy,
    }
}

fn detect_partial(leaf: &Leaf, src_bytes: u64, opts: &ResumeOptions) -> Option<PartialInfo> {
    let partial = partial_path(&leaf.dst);
    let md = fs::symlink_metadata(&partial).ok()?;
    let partial_bytes = if md.file_type().is_file() { md.len() } else { 0 };
    let valid_prefix = if opts.check_partial_prefix && md.file_type().is_file() {
        if partial_bytes > src_bytes {
            Some(false)
        } else {
            match (hash_file(&partial, None), hash_file(&leaf.src, Some(partial_bytes))) {
                (Ok(a), Ok(b)) => Some(a == b),
                _ => None,
            }
        }
    } else {
        None
    };
    let resume_offset = if valid_prefix == Some(true) { Some(partial_bytes) } else { None };
    Some(PartialInfo {
        src: leaf.src.clone(),
        dst: leaf.dst.clone(),
        partial,
        partial_bytes,
        src_bytes,
        valid_prefix,
        resume_offset,
    })
}

/// Plan a resumed copy with default options (hash-verified completeness).
/// See [`ResumePlan`]. Reads only; deletes nothing.
pub fn plan_resume(pairs: &[(PathBuf, PathBuf)]) -> ResumePlan {
    plan_resume_with_options(pairs, &ResumeOptions::default())
}

/// Plan a resumed copy: which expanded leaf pairs are already complete
/// (same size, and same SHA-256 unless disabled) versus still need
/// copying, plus any `.astro-partial` leftovers beside destinations.
pub fn plan_resume_with_options(
    pairs: &[(PathBuf, PathBuf)],
    opts: &ResumeOptions,
) -> ResumePlan {
    let (leaves, problems) = expand_pairs(pairs);
    let classified = map_parallel(&leaves, |leaf| classify_leaf(leaf, opts));
    let mut plan = ResumePlan {
        errors: problems.iter().map(|m| m.reason()).collect(),
        ..ResumePlan::default()
    };
    for (leaf, (leaf_plan, partial)) in leaves.iter().zip(classified) {
        let size = match leaf.kind {
            LeafKind::File { size } => size,
            _ => 0,
        };
        match leaf_plan {
            LeafPlan::Complete => {
                plan.bytes_complete += size;
                plan.complete.push((leaf.src.clone(), leaf.dst.clone()));
            }
            LeafPlan::NeedsCopy => {
                plan.bytes_to_copy += size;
                plan.needs_copy.push((leaf.src.clone(), leaf.dst.clone()));
            }
            LeafPlan::Error(e) => plan.errors.push(e),
        }
        if let Some(partial) = partial {
            plan.partials.push(partial);
        }
    }
    plan
}

// ---------------------------------------------------------------------------
// GVfs mounts
// ---------------------------------------------------------------------------

/// Parse `gio mount -l` output into `(label, local_path)` pairs. Only
/// mounts with a FUSE `local path:` line are returned — mounts without
/// one (some cloud backends) have no plain filesystem path to browse.
/// Drive/Volume sections and duplicate paths are ignored.
pub fn parse_gio_mount_list(text: &str) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut label: Option<String> = None;
    for line in text.lines() {
        let line = line.trim_end();
        if line.starts_with("Mount(") {
            // "Mount(1): sftp on host -> sftp://user@host/"
            // The URI contains no spaces, so split on the last arrow in
            // case the label itself contains one.
            let rest = line.split_once("):").map(|(_, r)| r.trim()).unwrap_or("");
            let (name, uri) = match rest.rsplit_once(" -> ") {
                Some((name, uri)) => (name.trim(), uri.trim()),
                None => (rest, ""),
            };
            label = Some(if name.is_empty() { uri.to_string() } else { name.to_string() });
        } else if line.starts_with("Drive(") || line.starts_with("Volume(") {
            label = None;
        } else if let Some(path) = line.trim().strip_prefix("local path:") {
            if let Some(name) = label.take() {
                let path = PathBuf::from(path.trim());
                if !name.is_empty() && !out.iter().any(|(_, p)| p == &path) {
                    out.push((name, path));
                }
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Human label for a gvfs FUSE directory name such as
/// `smb-share:server=nas,share=media` or `sftp:host=example.com,user=tasvir`.
/// Falls back to the raw directory name for schemes it does not know.
fn gvfs_label(dir_name: &str) -> String {
    let Some((scheme, rest)) = dir_name.split_once(':') else {
        return dir_name.to_string();
    };
    let params: HashMap<&str, String> = rest
        .split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k, percent_decode(v)))
        .collect();
    let get = |k: &str| params.get(k).map(|s| s.as_str());
    match scheme {
        "smb-share" => match (get("share"), get("server")) {
            (Some(share), Some(server)) => format!("{share} on {server}"),
            (Some(share), None) => share.to_string(),
            _ => dir_name.to_string(),
        },
        "sftp" | "ftp" | "dav" | "davs" | "ssh" => match (get("user"), get("host")) {
            (Some(user), Some(host)) => format!("{user}@{host}"),
            (None, Some(host)) => host.to_string(),
            _ => dir_name.to_string(),
        },
        "google-drive" => match get("user") {
            Some(user) => format!("Google Drive ({user})"),
            None => "Google Drive".to_string(),
        },
        _ => dir_name.to_string(),
    }
}

/// Mounts found by listing a gvfs FUSE directory (each entry is one
/// mount root), labelled via [`gvfs_label`]. Missing/unreadable
/// directory yields an empty list.
pub fn gvfs_dir_mounts(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for entry in rd.flatten() {
        // Mount roots are directories (or symlinks to them); skip files.
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        out.push((gvfs_label(&name), entry.path()));
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.1.cmp(&b.1)));
    out
}

/// The gvfs FUSE directory for this user: `$XDG_RUNTIME_DIR/gvfs`, or
/// `/run/user/<uid>/gvfs` when the variable is unset.
pub fn gvfs_dir() -> Option<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let runtime = PathBuf::from(runtime);
        if runtime.is_absolute() {
            return Some(runtime.join("gvfs"));
        }
    }
    let uid = fs::metadata("/proc/self").ok()?.uid();
    Some(PathBuf::from(format!("/run/user/{uid}/gvfs")))
}

/// Run `gio mount -l`, giving up after 2 s so a stuck gvfs daemon can
/// never hang the caller. Returns stdout even on a non-zero exit, since
/// a partial listing is still useful.
fn gio_mount_list_output() -> Option<String> {
    let mut child = Command::new("gio")
        .args(["mount", "-l"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    rx.recv_timeout(Duration::from_millis(500)).ok()
}

/// All GVfs mounts (network shares, phones, cloud drives) as
/// `(label, path)` pairs sorted by label, merging `gio mount -l`
/// (authoritative labels) with the FUSE directory listing (catches
/// mounts gio did not report a local path for). Either source failing
/// just means the other one is used. Blocks up to ~2 s worst case, so
/// call it off the UI thread and cache the result.
pub fn gvfs_mounts() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = gio_mount_list_output()
        .map(|text| parse_gio_mount_list(&text))
        .unwrap_or_default();
    if let Some(dir) = gvfs_dir() {
        for (label, path) in gvfs_dir_mounts(&dir) {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let known = out.iter().any(|(_, p)| {
                fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == key
            });
            if !known {
                out.push((label, path));
            }
        }
    }
    out.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.1.cmp(&b.1)));
    out
}

// ---------------------------------------------------------------------------
// Columns view (Miller columns)
// ---------------------------------------------------------------------------

/// One Miller column: a directory, its entry names, and which entry is
/// selected (the child the next column, or the target file, hangs off).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub dir: PathBuf,
    /// Entry names, directories first, then case-insensitive by name
    /// (matching the main view's default sort). Hidden entries are
    /// included; the UI filters them per its show-hidden setting.
    /// Empty if the directory cannot be read.
    pub entries: Vec<String>,
    /// Name within `entries` that is on the path to the target, or
    /// `None` for the rightmost column when the target is that
    /// directory itself.
    pub selected: Option<String>,
}

/// Lexically normalize a path: drop `.`, resolve `..` against preceding
/// normal components (never touching the filesystem, so symlinks are
/// preserved). Leading `..` in a relative path is kept.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
            Component::Prefix(_) => {}
        }
    }
    out
}

/// Pure ancestor chain of `path`, root first, including `path` itself:
/// `/a/b/c` -> `["/", "/a", "/a/b", "/a/b/c"]`. Lexical only (see
/// [`normalize_lexical`]); a relative path stays relative, and an empty
/// path yields `["."]`.
pub fn ancestor_chain(path: &Path) -> Vec<PathBuf> {
    let normalized = normalize_lexical(path);
    if normalized.as_os_str().is_empty() {
        return vec![PathBuf::from(".")];
    }
    let mut chain = Vec::new();
    let mut current = PathBuf::new();
    for component in normalized.components() {
        current.push(component.as_os_str());
        chain.push(current.clone());
    }
    chain
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut entries: Vec<(bool, String)> = rd
        .flatten()
        .map(|e| {
            let is_dir = e.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            (is_dir, e.file_name().to_string_lossy().into_owned())
        })
        .collect();
    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });
    entries.into_iter().map(|(_, name)| name).collect()
}

/// Miller-columns data for `path`: one [`Column`] per ancestor
/// directory, root first. If `path` is an existing directory its own
/// listing is the rightmost column (nothing selected in it); otherwise
/// `path` is treated as a file (or not-yet-existing) target selected in
/// its parent's column. Relative paths are resolved against the current
/// directory first. Pure data — no UI state — but it does read each
/// ancestor directory, so very wide ancestors (e.g. a huge home folder)
/// cost one listing each.
pub fn ancestor_columns(path: &Path) -> Vec<Column> {
    let absolute = if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        normalize_lexical(&cwd.join(path))
    };
    let chain = ancestor_chain(&absolute);
    let target_is_dir = fs::metadata(&absolute).map(|m| m.is_dir()).unwrap_or(false);
    let column_count = if target_is_dir { chain.len() } else { chain.len().saturating_sub(1) };
    (0..column_count)
        .map(|i| Column {
            entries: list_dir_names(&chain[i]),
            selected: chain
                .get(i + 1)
                .and_then(|next| next.file_name())
                .map(|name| name.to_string_lossy().into_owned()),
            dir: chain[i].clone(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn tmp(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("astro-verify-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// src/{a.txt, sub/b.bin, sub/empty/, link -> a.txt} copied to dst.
    fn sample_tree(base: &Path) -> (PathBuf, PathBuf) {
        let src = base.join("src");
        let dst = base.join("dst");
        for root in [&src, &dst] {
            fs::create_dir_all(root.join("sub/empty")).unwrap();
            fs::write(root.join("a.txt"), b"hello").unwrap();
            fs::write(root.join("sub/b.bin"), vec![7u8; 100_000]).unwrap();
            std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
        }
        (src, dst)
    }

    #[test]
    fn verify_identical_tree_is_clean() {
        let base = tmp("clean");
        let (src, dst) = sample_tree(&base);
        assert!(verify_pairs(&[(src, dst)]).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_reports_each_mismatch_kind() {
        let base = tmp("mismatch");
        let (src, dst) = sample_tree(&base);
        // Same size, different bytes.
        fs::write(dst.join("a.txt"), b"HELLO").unwrap();
        // Truncated.
        fs::write(dst.join("sub/b.bin"), vec![7u8; 50]).unwrap();
        // Symlink retargeted, empty dir removed.
        fs::remove_file(dst.join("link")).unwrap();
        std::os::unix::fs::symlink("sub/b.bin", dst.join("link")).unwrap();
        fs::remove_dir(dst.join("sub/empty")).unwrap();

        let mismatches = verify_pairs(&[(src.clone(), dst.clone())]);
        assert_eq!(mismatches.len(), 4, "{mismatches:?}");
        let by_src: HashMap<&Path, &MismatchKind> =
            mismatches.iter().map(|m| (m.src.as_path(), &m.kind)).collect();
        assert!(matches!(
            by_src[src.join("a.txt").as_path()],
            MismatchKind::ContentMismatch { .. }
        ));
        assert_eq!(
            by_src[src.join("sub/b.bin").as_path()],
            &MismatchKind::SizeMismatch { src_size: 100_000, dst_size: 50 }
        );
        assert!(matches!(
            by_src[src.join("link").as_path()],
            MismatchKind::SymlinkMismatch { .. }
        ));
        assert_eq!(
            by_src[src.join("sub/empty").as_path()],
            &MismatchKind::MissingDestination
        );
        // Sorted by source, and reasons are printable.
        let srcs: Vec<_> = mismatches.iter().map(|m| &m.src).collect();
        assert!(srcs.windows(2).all(|w| w[0] <= w[1]));
        assert!(mismatches[0].reason().contains(" -> "));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_missing_and_type_conflicts() {
        let base = tmp("conflicts");
        let src = base.join("src");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::write(src.join("dir/f.txt"), b"x").unwrap();
        fs::write(src.join("file.txt"), b"y").unwrap();
        let dst = base.join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("dir"), b"blocking file").unwrap(); // dir vs file
        fs::create_dir_all(dst.join("file.txt")).unwrap(); // file vs dir

        let mismatches = verify_pairs(&[
            (src.clone(), dst.clone()),
            (base.join("nope"), base.join("dst2")),
        ]);
        assert_eq!(mismatches.len(), 3, "{mismatches:?}");
        assert!(mismatches.iter().any(|m| matches!(
            &m.kind,
            MismatchKind::TypeMismatch { src_kind: "directory", dst_kind: "file" }
        )));
        assert!(mismatches.iter().any(|m| matches!(
            &m.kind,
            MismatchKind::TypeMismatch { src_kind: "file", dst_kind: "directory" }
        )));
        assert!(mismatches.iter().any(|m| m.kind == MismatchKind::MissingSource));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_splits_complete_from_needs_copy() {
        let base = tmp("resume");
        let (src, dst) = sample_tree(&base);
        // a.txt complete, b.bin same size but corrupted, link missing,
        // empty dir present.
        fs::write(dst.join("sub/b.bin"), vec![9u8; 100_000]).unwrap();
        fs::remove_file(dst.join("link")).unwrap();

        let plan = plan_resume(&[(src.clone(), dst.clone())]);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert!(!plan.is_fully_complete());
        let complete: Vec<_> = plan.complete.iter().map(|(s, _)| s.clone()).collect();
        let needs: Vec<_> = plan.needs_copy.iter().map(|(s, _)| s.clone()).collect();
        assert!(complete.contains(&src.join("a.txt")), "{complete:?}");
        assert!(complete.contains(&src.join("sub/empty")), "{complete:?}");
        assert!(needs.contains(&src.join("sub/b.bin")), "{needs:?}");
        assert!(needs.contains(&src.join("link")), "{needs:?}");
        assert_eq!(plan.bytes_complete, 5);
        assert_eq!(plan.bytes_to_copy, 100_000);
        assert!(plan.partials.is_empty());

        // With hashing off, the same-size corruption looks complete.
        let fast = plan_resume_with_options(
            &[(src.clone(), dst.clone())],
            &ResumeOptions { verify_hash: false, check_partial_prefix: false },
        );
        assert!(fast.complete.iter().any(|(s, _)| s == &src.join("sub/b.bin")));

        // Fully copied tree: everything skips.
        fs::write(dst.join("sub/b.bin"), vec![7u8; 100_000]).unwrap();
        std::os::unix::fs::symlink("a.txt", dst.join("link")).unwrap();
        let done = plan_resume(&[(src, dst)]);
        assert!(done.is_fully_complete(), "{done:?}");
        assert!(done.needs_copy.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_detects_partials() {
        let base = tmp("partials");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(src.join("big.bin"), &data).unwrap();
        fs::write(src.join("done.txt"), b"done").unwrap();
        fs::write(dst.join("done.txt"), b"done").unwrap();
        // Interrupted copy of big.bin: valid 4 000-byte prefix partial,
        // no destination yet. Stale partial beside the finished file.
        fs::write(dst.join("big.bin.astro-partial"), &data[..4_000]).unwrap();
        fs::write(dst.join("done.txt.astro-partial"), b"stale").unwrap();

        let opts = ResumeOptions { verify_hash: true, check_partial_prefix: true };
        let plan = plan_resume_with_options(&[(src.clone(), dst.clone())], &opts);
        assert_eq!(plan.needs_copy.len(), 1);
        assert_eq!(plan.complete.len(), 1);
        assert_eq!(plan.partials.len(), 2, "{:?}", plan.partials);
        let big = plan.partials.iter().find(|p| p.dst.ends_with("big.bin")).unwrap();
        assert_eq!(big.partial_bytes, 4_000);
        assert_eq!(big.src_bytes, 10_000);
        assert_eq!(big.valid_prefix, Some(true));
        assert_eq!(big.resume_offset, Some(4_000));
        // "stale" is not a prefix of "done".
        let stale = plan.partials.iter().find(|p| p.dst.ends_with("done.txt")).unwrap();
        assert_eq!(stale.valid_prefix, Some(false));
        assert_eq!(stale.resume_offset, None);

        // Default options do not pay for prefix hashing.
        let plan = plan_resume(&[(src, dst.clone())]);
        assert!(plan.partials.iter().all(|p| p.valid_prefix.is_none()));

        // Orphan scan finds both, and suffix helpers agree with engine.
        assert_eq!(find_partials(&dst).len(), 2);
        assert_eq!(
            partial_path(Path::new("/x/photo.jpg")),
            PathBuf::from("/x/photo.jpg.astro-partial")
        );
        assert!(is_partial_path(Path::new("/x/photo.jpg.astro-partial")));
        assert!(!is_partial_path(Path::new("/x/photo.jpg")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_gio_mount_list_sample() {
        let sample = "\
Drive(0): SanDisk Cruzer
  Type: GProxyDrive
Volume(0): 16 GB Volume
  Type: GProxyVolume
Mount(0): Google Drive -> google-drive://user%40example.com/
  Type: GDaemonMount
  default_location=google-drive://user%40example.com/
Mount(1): media on nas -> smb://nas/media/
  Type: GDaemonMount
  default_location=smb://nas/media/
  local path: /run/user/1000/gvfs/smb-share:server=nas,share=media
Mount(2): sftp on example.com -> sftp://tasvir@example.com/
  Type: GDaemonMount
  default_location=sftp://tasvir@example.com/
  local path: /run/user/1000/gvfs/sftp:host=example.com,user=tasvir
Mount(3): Pixel 8 -> mtp://Pixel_8/
  Type: GDaemonMount
  local path: /run/user/1000/gvfs/mtp:host=Pixel_8
";
        let mounts = parse_gio_mount_list(sample);
        assert_eq!(
            mounts,
            vec![
                (
                    "media on nas".to_string(),
                    PathBuf::from("/run/user/1000/gvfs/smb-share:server=nas,share=media")
                ),
                (
                    "sftp on example.com".to_string(),
                    PathBuf::from("/run/user/1000/gvfs/sftp:host=example.com,user=tasvir")
                ),
                (
                    "Pixel 8".to_string(),
                    PathBuf::from("/run/user/1000/gvfs/mtp:host=Pixel_8")
                ),
            ]
        );
        assert!(parse_gio_mount_list("").is_empty());
        assert!(parse_gio_mount_list("Mount(0): x -> smb://x/\n").is_empty());
    }

    #[test]
    fn gvfs_dir_mounts_labels_entries() {
        let base = tmp("gvfs");
        let gvfs = base.join("gvfs");
        fs::create_dir_all(gvfs.join("smb-share:server=nas,share=media")).unwrap();
        fs::create_dir_all(gvfs.join("sftp:host=example.com,user=tasvir")).unwrap();
        fs::create_dir_all(gvfs.join("google-drive:host=example.com,user=tasvir%40example.com"))
            .unwrap();
        fs::write(gvfs.join("not-a-mount"), b"x").unwrap();

        let mounts = gvfs_dir_mounts(&gvfs);
        let labels: Vec<&str> = mounts.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, vec!["Google Drive (tasvir@example.com)", "media on nas", "tasvir@example.com"]);
        assert!(mounts.iter().all(|(_, p)| p.starts_with(&gvfs)));
        assert!(gvfs_dir_mounts(&base.join("missing")).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn ancestor_chain_is_pure_and_lexical() {
        assert_eq!(
            ancestor_chain(Path::new("/a/b/c")),
            vec![
                PathBuf::from("/"),
                PathBuf::from("/a"),
                PathBuf::from("/a/b"),
                PathBuf::from("/a/b/c"),
            ]
        );
        assert_eq!(
            ancestor_chain(Path::new("/a/./b/../c")),
            vec![PathBuf::from("/"), PathBuf::from("/a"), PathBuf::from("/a/c")]
        );
        assert_eq!(ancestor_chain(Path::new("/")), vec![PathBuf::from("/")]);
        assert_eq!(
            ancestor_chain(Path::new("a/b")),
            vec![PathBuf::from("a"), PathBuf::from("a/b")]
        );
        assert_eq!(ancestor_chain(Path::new("")), vec![PathBuf::from(".")]);
    }

    #[test]
    fn ancestor_columns_for_dir_and_file() {
        let base = tmp("columns");
        // base/a/{b/{file.txt, z-dir/}, other.txt, .hidden}
        fs::create_dir_all(base.join("a/b/z-dir")).unwrap();
        fs::write(base.join("a/b/file.txt"), b"x").unwrap();
        fs::write(base.join("a/other.txt"), b"y").unwrap();
        fs::write(base.join("a/.hidden"), b"h").unwrap();

        // Directory target: its own listing is the rightmost column.
        let cols = ancestor_columns(&base.join("a/b"));
        let dirs: Vec<&Path> = cols.iter().map(|c| c.dir.as_path()).collect();
        assert_eq!(dirs.last().unwrap(), &base.join("a/b").as_path());
        assert_eq!(cols.first().unwrap().dir, PathBuf::from("/"));
        let a_col = cols.iter().find(|c| c.dir == base.join("a")).unwrap();
        // Directories first, then case-insensitive names; hidden included.
        assert_eq!(a_col.entries, vec!["b", ".hidden", "other.txt"]);
        assert_eq!(a_col.selected.as_deref(), Some("b"));
        let b_col = cols.last().unwrap();
        assert_eq!(b_col.entries, vec!["z-dir", "file.txt"]);
        assert_eq!(b_col.selected, None);

        // File target: selected in its parent's column, no column of its own.
        let cols = ancestor_columns(&base.join("a/b/file.txt"));
        let last = cols.last().unwrap();
        assert_eq!(last.dir, base.join("a/b"));
        assert_eq!(last.selected.as_deref(), Some("file.txt"));

        // Missing target behaves like a file target.
        let cols = ancestor_columns(&base.join("a/b/ghost.txt"));
        assert_eq!(cols.last().unwrap().selected.as_deref(), Some("ghost.txt"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn find_partials_includes_root_file() {
        let base = tmp("partial-root");
        let p = base.join("x.bin.astro-partial");
        fs::write(&p, b"half").unwrap();
        assert_eq!(find_partials(&p), vec![p.clone()]);
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn resume_symlink_onto_nonempty_dir_is_error() {
        let base = tmp("resume-linkdir");
        let src = base.join("link");
        std::os::unix::fs::symlink("target", &src).unwrap();
        let dst = base.join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("keep.txt"), b"k").unwrap();
        let plan = plan_resume(&[(src, dst)]);
        assert!(!plan.errors.is_empty(), "symlink cannot replace a non-empty folder: {plan:?}");
        assert!(plan.needs_copy.is_empty(), "{plan:?}");
        let _ = fs::remove_dir_all(&base);
    }

}
