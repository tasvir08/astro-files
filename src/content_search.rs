//! Content search + structured query filters (v2.3 workstream A).
//!
//! Query syntax (whitespace-separated, `"quoted phrases"` stay together):
//!
//! ```text
//! budget ext:pdf size:>10mb modified:>2026-01-01 type:document
//! "annual report" ext:md,txt size:<1mb date:2026-01-01..2026-01-31
//! type:image size:>=500kb after:2025-12-01 name:IMG content:invoice
//! ```
//!
//! * Free-text terms must all match, case-insensitively, in the file name
//!   and/or the file content (a term may match in either place).
//! * `ext:pdf` / `ext:pdf,docx` — extension filter (leading dot optional,
//!   repeatable; multiple values are OR-ed).
//! * `size:>10mb`, `size:<=500kb`, `size:1mb..20mb`, `size:1024` — units
//!   `b`, `kb`, `mb`, `gb`, `tb` (also `kib`/`mib`/…); 1 kb = 1024 bytes.
//!   Decimals allowed (`size:>1.5mb`). Bare number = bytes, exact match.
//! * `date:…` / `modified:…` / `mtime:…` — `YYYY-MM-DD` (also `YYYY-MM`,
//!   `YYYY`), with `>`, `>=`, `<`, `<=`, `=` or a `a..b` range, plus
//!   `after:YYYY-MM-DD` / `before:YYYY-MM-DD` aliases. Comparisons are at
//!   day granularity (UTC): `=2026-01-01` is that whole day, `>2026-01-01`
//!   starts 2026-01-02, `<=2026-01-01` ends at the end of that day.
//! * `type:image|video|audio|document|pdf|archive|code|text|folder|other`
//!   (aliases: `img`, `photo`, `music`, `doc`, `dir`, …; repeatable, OR-ed).
//! * `name:term` forces a name match, `content:term` forces a content match.
//! * Unknown `key:value` tokens are treated as plain free text. A known key
//!   with an unparseable value is ignored and recorded in
//!   [`ParsedQuery::invalid_filters`] so the UI can warn instead of silently
//!   returning nothing.
//!
//! Content matching reads text-like files up to
//! [`SearchOptions::max_content_bytes`] (default 2 MiB); larger files are
//! name-matched only. Known-binary extensions are never opened, and unknown
//! files containing a NUL byte in the first 8 KiB are treated as binary.
//! Matching is case-insensitive (ASCII fast path via `memchr::memmem`,
//! Unicode-aware fallback for non-ASCII needles).
//!
//! The walk is recursive, deterministic (entries sorted per directory),
//! does not follow symlinks, skips `.git` by default, and honours an
//! `AtomicBool` cancellation flag checked for every entry.
//!
//! Integrator wiring: `mod content_search;` in main.rs — no new deps
//! (`memchr` is already in Cargo.toml).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default per-file cap for content search: 2 MiB.
pub const DEFAULT_MAX_CONTENT_BYTES: u64 = 2 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Query model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Document,
    Pdf,
    Archive,
    Code,
    Text,
    Folder,
    Other,
}

impl FileKind {
    pub fn parse(s: &str) -> Option<FileKind> {
        Some(match s.to_ascii_lowercase().as_str() {
            "image" | "img" | "photo" | "picture" | "pic" => FileKind::Image,
            "video" | "movie" | "film" => FileKind::Video,
            "audio" | "music" | "sound" => FileKind::Audio,
            "document" | "doc" | "docs" => FileKind::Document,
            "pdf" => FileKind::Pdf,
            "archive" | "zip" | "compressed" => FileKind::Archive,
            "code" | "source" | "programming" => FileKind::Code,
            "text" | "txt" => FileKind::Text,
            "folder" | "dir" | "directory" => FileKind::Folder,
            "other" => FileKind::Other,
            _ => return None,
        })
    }

    /// Classify by (already lower-cased, dot-less) extension.
    pub fn from_extension(ext: &str) -> FileKind {
        match ext {
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" | "tif" | "tiff"
            | "avif" | "heic" | "heif" => FileKind::Image,
            "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" => {
                FileKind::Video
            }
            "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "opus" | "wma" => {
                FileKind::Audio
            }
            "pdf" => FileKind::Pdf,
            "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp"
            | "epub" | "tex" | "pages" | "numbers" | "key" => FileKind::Document,
            "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "lz4" | "iso" | "dmg"
            | "deb" | "rpm" | "apk" | "jar" => FileKind::Archive,
            "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs"
            | "java" | "kt" | "kts" | "go" | "rb" | "php" | "html" | "htm" | "css" | "scss"
            | "json" | "toml" | "yaml" | "yml" | "xml" | "sh" | "bash" | "zsh" | "fish" | "lua"
            | "sql" | "swift" | "scala" | "hs" | "ml" | "pl" | "r" | "jl" | "dart" | "vue"
            | "svelte" => FileKind::Code,
            "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "ini" | "cfg" | "conf" | "rst"
            | "org" | "text" => FileKind::Text,
            _ => FileKind::Other,
        }
    }

    /// Does this kind match a `type:` filter value? `document` includes
    /// PDFs; everything else is exact.
    fn matches_filter(self, filter: FileKind) -> bool {
        self == filter || (filter == FileKind::Document && self == FileKind::Pdf)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Gt,
    Gte,
    Lt,
    Lte,
    Eq,
}

impl Cmp {
    fn test<T: PartialOrd>(self, lhs: T, rhs: T) -> bool {
        match self {
            Cmp::Gt => lhs > rhs,
            Cmp::Gte => lhs >= rhs,
            Cmp::Lt => lhs < rhs,
            Cmp::Lte => lhs <= rhs,
            Cmp::Eq => lhs == rhs,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeFilter {
    pub cmp: Cmp,
    pub bytes: u64,
}

/// Date filter, stored as a half-open `[start, end)` Unix-second interval
/// test: `modified >= start && modified < end` (either bound optional).
/// Day-granularity semantics are baked in at parse time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateFilter {
    pub start: Option<i64>, // inclusive, unix seconds
    pub end: Option<i64>,   // exclusive, unix seconds
}

impl DateFilter {
    fn test(&self, modified: SystemTime) -> bool {
        let secs = match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        };
        self.start.map_or(true, |s| secs >= s) && self.end.map_or(true, |e| secs < e)
    }
}

/// A parsed search query: free-text terms plus structured filters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedQuery {
    /// Free-text terms; each must match in name and/or content.
    pub terms: Vec<String>,
    /// `name:term` — must match in the file name.
    pub name_terms: Vec<String>,
    /// `content:term` — must match in the file content.
    pub content_terms: Vec<String>,
    /// `ext:` values, lower-cased, dot-less. OR-ed.
    pub extensions: Vec<String>,
    /// `type:` values. OR-ed.
    pub types: Vec<FileKind>,
    /// `size:` filters. AND-ed.
    pub sizes: Vec<SizeFilter>,
    /// `date:`/`modified:` filters. AND-ed.
    pub dates: Vec<DateFilter>,
    /// Known-key tokens whose value could not be parsed (filter ignored).
    pub invalid_filters: Vec<String>,
}

impl ParsedQuery {
    pub fn parse(input: &str) -> ParsedQuery {
        let mut q = ParsedQuery::default();
        for token in tokenize(input) {
            let Some((key, value)) = token.split_once(':') else {
                q.terms.push(token);
                continue;
            };
            let key_l = key.to_ascii_lowercase();
            let value = value.trim_matches('"');
            match key_l.as_str() {
                "ext" | "extension" => {
                    let mut any = false;
                    for e in value.split(',') {
                        let e = e.trim().trim_start_matches('.').to_ascii_lowercase();
                        if !e.is_empty() {
                            q.extensions.push(e);
                            any = true;
                        }
                    }
                    if !any {
                        q.invalid_filters.push(token);
                    }
                }
                "type" | "kind" => {
                    let mut any = false;
                    for t in value.split(',') {
                        match FileKind::parse(t.trim()) {
                            Some(k) => {
                                q.types.push(k);
                                any = true;
                            }
                            None => q.invalid_filters.push(format!("type:{}", t.trim())),
                        }
                    }
                    if !any && value.is_empty() {
                        q.invalid_filters.push(token);
                    }
                }
                "size" => match parse_size_filter(value) {
                    Some(fs) => q.sizes.extend(fs),
                    None => q.invalid_filters.push(token),
                },
                "date" | "modified" | "mtime" => match parse_date_filter(value) {
                    Some(f) => q.dates.push(f),
                    None => q.invalid_filters.push(token),
                },
                "after" => match parse_date_filter(&format!(">{value}")) {
                    Some(f) => q.dates.push(f),
                    None => q.invalid_filters.push(token),
                },
                "before" => match parse_date_filter(&format!("<{value}")) {
                    Some(f) => q.dates.push(f),
                    None => q.invalid_filters.push(token),
                },
                "name" if !value.is_empty() => q.name_terms.push(value.to_string()),
                "content" | "text" if !value.is_empty() => {
                    q.content_terms.push(value.to_string())
                }
                // Unknown key (e.g. "http://…", "note:foo"): plain free text.
                _ => q.terms.push(token),
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.name_terms.is_empty()
            && self.content_terms.is_empty()
            && !self.has_filters()
    }

    pub fn has_filters(&self) -> bool {
        !self.extensions.is_empty()
            || !self.types.is_empty()
            || !self.sizes.is_empty()
            || !self.dates.is_empty()
    }

    pub fn has_text(&self) -> bool {
        !self.terms.is_empty() || !self.name_terms.is_empty() || !self.content_terms.is_empty()
    }

    /// Test only the structured filters (`ext:`/`type:`/`size:`/`date:`)
    /// against entry metadata. Also useful to filter the current folder
    /// listing without walking. Directories never match `ext:` or `size:`
    /// filters (directory size metadata is meaningless).
    pub fn matches_filters(
        &self,
        file_name: &str,
        is_dir: bool,
        size: u64,
        modified: Option<SystemTime>,
    ) -> bool {
        let ext = extension_of(file_name);
        if !self.extensions.is_empty() {
            // Compound extensions work too: ext:tar.gz matches "x.tar.gz"
            // but not "x.gz" or "x.tar.gzx".
            let name_lower = file_name.to_ascii_lowercase();
            let hit = self.extensions.iter().any(|e| {
                e == &ext || (e.contains('.') && name_lower.ends_with(&format!(".{e}")))
            });
            if is_dir || !hit {
                return false;
            }
        }
        if !self.types.is_empty() {
            let kind = if is_dir {
                FileKind::Folder
            } else {
                FileKind::from_extension(&ext)
            };
            if !self.types.iter().any(|t| kind.matches_filter(*t)) {
                return false;
            }
        }
        if !self.sizes.is_empty() {
            if is_dir || !self.sizes.iter().all(|f| f.cmp.test(size, f.bytes)) {
                return false;
            }
        }
        if !self.dates.is_empty() {
            match modified {
                Some(m) if self.dates.iter().all(|f| f.test(m)) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Lower-cased, dot-less extension of a file name ("" if none / dotfile).
pub fn extension_of(file_name: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Split on whitespace, keeping `"quoted phrases"` (and `key:"a b"`) intact.
/// Quote characters are stripped from the resulting tokens.
fn tokenize(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in input.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_cmp(s: &str) -> (Cmp, &str) {
    for (prefix, cmp) in [
        (">=", Cmp::Gte),
        ("<=", Cmp::Lte),
        (">", Cmp::Gt),
        ("<", Cmp::Lt),
        ("=", Cmp::Eq),
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return (cmp, rest);
        }
    }
    (Cmp::Eq, s)
}

/// `10mb`, `1.5gb`, `500kb`, `1024`, `10mib` → bytes (1024-based units).
fn parse_size_value(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let num_end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(num_end);
    let value: f64 = num.parse().ok()?;
    if value < 0.0 {
        return None;
    }
    let mult: f64 = match unit.trim() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * mult).round() as u64)
}

fn parse_size_filter(value: &str) -> Option<Vec<SizeFilter>> {
    if let Some((a, b)) = value.split_once("..") {
        let lo = parse_size_value(a)?;
        let hi = parse_size_value(b)?;
        if lo > hi {
            return None; // reversed range: flag it, don't match nothing silently
        }
        return Some(vec![
            SizeFilter { cmp: Cmp::Gte, bytes: lo },
            SizeFilter { cmp: Cmp::Lte, bytes: hi },
        ]);
    }
    let (cmp, rest) = split_cmp(value);
    Some(vec![SizeFilter { cmp, bytes: parse_size_value(rest)? }])
}

/// Days from civil date (Howard Hinnant's algorithm), proleptic Gregorian.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Parse `YYYY`, `YYYY-MM` or `YYYY-MM-DD` into the half-open unix-second
/// interval `[start, end)` it denotes (UTC).
fn parse_date_interval(s: &str) -> Option<(i64, i64)> {
    let parts: Vec<&str> = s.trim().split('-').collect();
    let year: i64 = parts.first()?.parse().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let (month, day, span_days) = match parts.len() {
        1 => (1, 1, if days_in_month(year, 2) == 29 { 366 } else { 365 }),
        2 => {
            let m: u32 = parts[1].parse().ok()?;
            if !(1..=12).contains(&m) {
                return None;
            }
            (m, 1, days_in_month(year, m) as i64)
        }
        3 => {
            let m: u32 = parts[1].parse().ok()?;
            let d: u32 = parts[2].parse().ok()?;
            if !(1..=12).contains(&m) || d == 0 || d > days_in_month(year, m) {
                return None;
            }
            (m, d, 1)
        }
        _ => return None,
    };
    let start = days_from_civil(year, month, day) * 86_400;
    Some((start, start + span_days * 86_400))
}

fn parse_date_filter(value: &str) -> Option<DateFilter> {
    if let Some((a, b)) = value.split_once("..") {
        let (start, _) = parse_date_interval(a)?;
        let (_, end) = parse_date_interval(b)?;
        if start >= end {
            return None; // reversed range
        }
        return Some(DateFilter { start: Some(start), end: Some(end) });
    }
    let (cmp, rest) = split_cmp(value);
    let (start, end) = parse_date_interval(rest)?;
    Some(match cmp {
        // Day granularity: >2026-01-01 means from 2026-01-02 onward,
        // <=2026-01-01 includes the whole of that day.
        Cmp::Gt => DateFilter { start: Some(end), end: None },
        Cmp::Gte => DateFilter { start: Some(start), end: None },
        Cmp::Lt => DateFilter { start: None, end: Some(start) },
        Cmp::Lte => DateFilter { start: None, end: Some(end) },
        Cmp::Eq => DateFilter { start: Some(start), end: Some(end) },
    })
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// All text terms matched in the file name.
    Name,
    /// Text matched only in the file content.
    Content,
    /// Some terms in the name, the rest in the content (or both places).
    Both,
    /// No text terms; matched structured filters only.
    FilterOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub kind: MatchKind,
    /// 1-based line of the first content match, if any.
    pub line: Option<usize>,
    /// Trimmed line containing the first content match (≤ ~160 chars).
    pub snippet: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SearchOptions {
    /// Files larger than this are name-matched only. Default 2 MiB.
    pub max_content_bytes: u64,
    /// Search inside text files at all. Default true.
    pub search_content: bool,
    /// Even if the name already matches every term, still scan content
    /// (so hits can be reported as [`MatchKind::Both`]). Default false.
    pub check_content_even_if_name_matches: bool,
    /// Include dotfiles/dot-directories. Default true (matches the
    /// existing home index, which indexes hidden files).
    pub include_hidden: bool,
    /// Directory names never descended into (the root itself is exempt).
    /// Default: `[".git"]`. Set empty to search everything.
    pub skip_dirs: Vec<String>,
    /// Maximum recursion depth below the root (`None` = unlimited).
    pub max_depth: Option<usize>,
    /// Stop after this many hits (`0` = unlimited). Default 10,000.
    pub max_results: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            max_content_bytes: DEFAULT_MAX_CONTENT_BYTES,
            search_content: true,
            check_content_even_if_name_matches: false,
            include_hidden: true,
            skip_dirs: vec![".git".to_string()],
            max_depth: None,
            max_results: 10_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    /// True if the cancellation flag stopped the walk early (hits partial).
    pub cancelled: bool,
    /// True if `max_results` stopped the walk early.
    pub truncated: bool,
    /// The `max_results` cap in effect for this search (0 = unlimited).
    /// Carried in the outcome so the UI's truncation message can name
    /// the real cap instead of hard-coding a number that may not match
    /// the options actually used.
    pub result_limit: usize,
    /// Entries examined (files + directories, root excluded).
    pub scanned: usize,
    /// Files whose content was actually read and searched.
    pub content_searched: usize,
    /// Files skipped for content search as binary / known-binary type.
    pub skipped_binary: usize,
    /// Files skipped for content search for exceeding the size cap.
    pub skipped_too_large: usize,
    /// Entries that could not be read (permissions etc.).
    pub errors: usize,
}

impl SearchOutcome {
    /// User-facing truncation message naming the actual cap, or `None`
    /// if the search was not truncated.
    pub fn truncation_message(&self) -> Option<String> {
        if !self.truncated {
            return None;
        }
        if self.result_limit > 0 {
            Some(format!(
                "Search stopped at {} results. Narrow the query.",
                self.result_limit
            ))
        } else {
            Some("Search stopped early. Narrow the query.".to_string())
        }
    }
}

/// Extensions whose content is never searched.
fn is_known_binary_ext(ext: &str) -> bool {
    matches!(
        FileKind::from_extension(ext),
        FileKind::Image | FileKind::Video | FileKind::Audio | FileKind::Archive | FileKind::Pdf
    ) || matches!(
        ext,
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "epub"
            | "exe" | "dll" | "so" | "dylib" | "o" | "a" | "bin" | "dat" | "db" | "sqlite"
            | "class" | "wasm" | "pyc" | "ico" | "woff" | "woff2" | "ttf" | "otf"
    )
}

/// One text needle, prepared for case-insensitive search.
struct Needle {
    lower: String, // Unicode-lowercased
}

impl Needle {
    fn new(term: &str) -> Needle {
        Needle { lower: term.to_lowercase() }
    }

    fn in_name(&self, name_lower: &str) -> bool {
        name_lower.contains(&self.lower)
    }

    /// Byte offset of the first match in `haystack` (original case), if any.
    /// `haystack_lower_ascii` is the ASCII-lowercased copy of `haystack`.
    fn in_content(&self, haystack: &[u8], haystack_lower_ascii: &[u8]) -> Option<usize> {
        if self.lower.is_ascii() {
            memchr::memmem::find(haystack_lower_ascii, self.lower.as_bytes())
        } else {
            {
                // Non-ASCII needle: Unicode-lowercase the (lossy) text.
                // Byte offsets may drift slightly after multi-byte chars;
                // good enough for snippet/line purposes.
                let text = String::from_utf8_lossy(haystack).to_lowercase();
                text.find(&self.lower)
            }
        }
    }
}

struct Prepared {
    terms: Vec<Needle>,
    name_terms: Vec<Needle>,
    content_terms: Vec<Needle>,
}

impl Prepared {
    fn new(q: &ParsedQuery) -> Prepared {
        Prepared {
            terms: q.terms.iter().map(|t| Needle::new(t)).collect(),
            name_terms: q.name_terms.iter().map(|t| Needle::new(t)).collect(),
            content_terms: q.content_terms.iter().map(|t| Needle::new(t)).collect(),
        }
    }
    fn needs_content(&self) -> bool {
        !self.terms.is_empty() || !self.content_terms.is_empty()
    }
}

/// Recursive search under `root` (or `root` itself if it is a file).
/// Returns hits in deterministic walk order. Honours `cancel`.
pub fn search(
    root: &Path,
    query: &ParsedQuery,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> SearchOutcome {
    let mut outcome = SearchOutcome::default();
    let mut hits = Vec::new();
    search_each(root, query, options, cancel, &mut outcome, &mut |hit| {
        hits.push(hit);
        true
    });
    outcome.hits = hits;
    outcome
}

/// Streaming variant for the UI: `on_hit` is called per hit as found;
/// return `false` from it to stop early. Stats accumulate into `outcome`
/// (its `hits` field is left untouched).
pub fn search_each(
    root: &Path,
    query: &ParsedQuery,
    options: &SearchOptions,
    cancel: &AtomicBool,
    outcome: &mut SearchOutcome,
    on_hit: &mut dyn FnMut(SearchHit) -> bool,
) {
    outcome.result_limit = options.max_results;
    if query.is_empty() {
        return;
    }
    let prepared = Prepared::new(query);
    let mut state = WalkState {
        query,
        prepared: &prepared,
        options,
        cancel,
        outcome,
        found: 0,
        stopped: false,
    };
    match fs::symlink_metadata(root) {
        Ok(md) if md.is_dir() => state.walk_dir(root, 0, on_hit),
        Ok(md) => {
            // Root is a single file (or symlink): test it directly.
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            state.consider(root, &name, false, md.is_file(), md.len(), md.modified().ok(), on_hit);
        }
        Err(_) => state.outcome.errors += 1,
    }
    if cancel.load(Ordering::Relaxed) {
        state.outcome.cancelled = true;
    }
}

struct WalkState<'a> {
    query: &'a ParsedQuery,
    prepared: &'a Prepared,
    options: &'a SearchOptions,
    cancel: &'a AtomicBool,
    outcome: &'a mut SearchOutcome,
    found: usize,
    stopped: bool, // max_results reached or callback asked to stop
}

impl WalkState<'_> {
    fn walk_dir(&mut self, dir: &Path, depth: usize, on_hit: &mut dyn FnMut(SearchHit) -> bool) {
        if self.stopped || self.cancel.load(Ordering::Relaxed) {
            return;
        }
        // max_depth counts entry levels below the root: Some(1) = the root's
        // children only, Some(0) = nothing at all.
        if self.options.max_depth == Some(0) {
            return;
        }
        let entries = match fs::read_dir(dir) {
            Ok(rd) => {
                let mut v: Vec<_> = rd.filter_map(|e| e.ok()).collect();
                v.sort_by_key(|e| e.file_name());
                v
            }
            Err(_) => {
                self.outcome.errors += 1;
                return;
            }
        };
        for entry in entries {
            if self.stopped || self.cancel.load(Ordering::Relaxed) {
                return;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !self.options.include_hidden && name.starts_with('.') {
                continue;
            }
            // symlink_metadata: never follow symlinks (avoids cycles and
            // wandering out of the searched tree).
            let md = match entry.metadata() {
                Ok(md) => md,
                Err(_) => {
                    self.outcome.errors += 1;
                    continue;
                }
            };
            // DirEntry::metadata does not traverse symlinks.
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            self.outcome.scanned += 1;
            let is_dir = ft.is_dir();
            self.consider(&path, &name, is_dir, ft.is_file(), md.len(), md.modified().ok(), on_hit);
            if is_dir
                && !self.stopped
                && !self.options.skip_dirs.iter().any(|d| d == &name)
                && self.options.max_depth.map_or(true, |m| depth + 1 < m)
            {
                self.walk_dir(&path, depth + 1, on_hit);
            }
        }
    }

    fn consider(
        &mut self,
        path: &Path,
        name: &str,
        is_dir: bool,
        is_file: bool,
        size: u64,
        modified: Option<SystemTime>,
        on_hit: &mut dyn FnMut(SearchHit) -> bool,
    ) {
        if !self.query.matches_filters(name, is_dir, size, modified) {
            return;
        }
        let p = self.prepared;
        if !p.needs_content() && p.name_terms.is_empty() {
            return self.emit(path, MatchKind::FilterOnly, None, None, on_hit);
        }
        let name_lower = name.to_lowercase();
        if !p.name_terms.iter().all(|n| n.in_name(&name_lower)) {
            return;
        }
        let name_hits: Vec<bool> = p.terms.iter().map(|n| n.in_name(&name_lower)).collect();
        let all_in_name = name_hits.iter().all(|&h| h);
        let any_in_name = name_hits.iter().any(|&h| h) || !p.name_terms.is_empty();

        // Only regular files are ever opened: opening a FIFO blocks until a
        // writer appears, and devices/sockets are not searchable text.
        let want_content = self.options.search_content
            && is_file
            && p.needs_content()
            && (!all_in_name
                || !p.content_terms.is_empty()
                || self.options.check_content_even_if_name_matches);

        if !want_content {
            if all_in_name && p.content_terms.is_empty() {
                let kind = if p.terms.is_empty() && p.name_terms.is_empty() {
                    MatchKind::FilterOnly
                } else {
                    MatchKind::Name
                };
                self.emit(path, kind, None, None, on_hit);
            }
            return;
        }

        // Content phase.
        if is_known_binary_ext(&extension_of(name)) {
            self.outcome.skipped_binary += 1;
            if all_in_name && p.content_terms.is_empty() {
                self.emit(path, MatchKind::Name, None, None, on_hit);
            }
            return;
        }
        if size > self.options.max_content_bytes {
            self.outcome.skipped_too_large += 1;
            if all_in_name && p.content_terms.is_empty() {
                self.emit(path, MatchKind::Name, None, None, on_hit);
            }
            return;
        }
        let Some(raw) = read_capped(path, self.options.max_content_bytes) else {
            self.outcome.errors += 1;
            return;
        };
        // UTF-16 text (common from Windows editors) is full of NUL bytes and
        // would be misclassified as binary; decode BOM-marked UTF-16 first.
        let bytes = decode_utf16_bom(&raw).unwrap_or(raw);
        if memchr::memchr(0, &bytes[..bytes.len().min(8192)]).is_some() {
            self.outcome.skipped_binary += 1;
            if all_in_name && p.content_terms.is_empty() {
                self.emit(path, MatchKind::Name, None, None, on_hit);
            }
            return;
        }
        self.outcome.content_searched += 1;
        let lower_ascii: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();

        // Every free term not already in the name must be in the content;
        // every content: term must be in the content.
        let mut first_pos: Option<usize> = None;
        let mut all_in_content = true;
        for (needle, &in_name) in p.terms.iter().zip(&name_hits) {
            match needle.in_content(&bytes, &lower_ascii) {
                Some(pos) => {
                    if first_pos.is_none() {
                        first_pos = Some(pos);
                    }
                }
                None => {
                    all_in_content = false;
                    if !in_name {
                        return; // term matches nowhere
                    }
                }
            }
        }
        for needle in &p.content_terms {
            match needle.in_content(&bytes, &lower_ascii) {
                Some(pos) => {
                    if first_pos.is_none() {
                        first_pos = Some(pos);
                    }
                }
                None => return,
            }
        }
        let kind = if all_in_name && all_in_content && first_pos.is_some() {
            MatchKind::Both
        } else if any_in_name && first_pos.is_some() {
            MatchKind::Both
        } else if first_pos.is_some() {
            MatchKind::Content
        } else {
            MatchKind::Name
        };
        let (line, snippet) = match first_pos {
            Some(pos) => snippet_at(&bytes, pos),
            None => (None, None),
        };
        self.emit(path, kind, line, snippet, on_hit);
    }

    fn emit(
        &mut self,
        path: &Path,
        kind: MatchKind,
        line: Option<usize>,
        snippet: Option<String>,
        on_hit: &mut dyn FnMut(SearchHit) -> bool,
    ) {
        self.found += 1;
        let keep_going = on_hit(SearchHit {
            path: path.to_path_buf(),
            kind,
            line,
            snippet,
        });
        if !keep_going {
            self.stopped = true;
        } else if self.options.max_results > 0 && self.found >= self.options.max_results {
            self.outcome.truncated = true;
            self.stopped = true;
        }
    }
}

/// Read at most `cap` bytes; `None` on error. Caller has already checked
/// the metadata size against the cap, this guards against growth races.
///
/// Only regular files are opened, checked *before* opening: opening a
/// FIFO blocks until a writer appears, so a post-open check is too
/// late. The open itself uses O_NONBLOCK|O_NOFOLLOW so even a path
/// swapped for a FIFO/symlink after the check cannot block or redirect
/// the read; the handle is then re-checked as a regular file.
fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let md = fs::symlink_metadata(path).ok()?;
    if !md.is_file() || md.file_type().is_symlink() {
        return None;
    }
    let mut f = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)
                .ok()?
        }
        #[cfg(not(unix))]
        {
            fs::File::open(path).ok()?
        }
    };
    if !f.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return None;
    }
    let mut buf = Vec::with_capacity(cap.min(64 * 1024) as usize);
    f.by_ref().take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// If `bytes` start with a UTF-16 BOM, decode to UTF-8 bytes.
fn decode_utf16_bom(bytes: &[u8]) -> Option<Vec<u8>> {
    let (le, rest) = match bytes {
        [0xFF, 0xFE, rest @ ..] => (true, rest),
        [0xFE, 0xFF, rest @ ..] => (false, rest),
        _ => return None,
    };
    let units: Vec<u16> = rest
        .chunks_exact(2)
        .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
        .collect();
    Some(String::from_utf16_lossy(&units).into_bytes())
}

/// (1-based line number, trimmed line text truncated to ~160 chars).
fn snippet_at(bytes: &[u8], pos: usize) -> (Option<usize>, Option<String>) {
    let pos = pos.min(bytes.len());
    let line_no = 1 + memchr::memchr_iter(b'\n', &bytes[..pos]).count();
    let start = memchr::memrchr(b'\n', &bytes[..pos]).map_or(0, |i| i + 1);
    let end = memchr::memchr(b'\n', &bytes[pos..]).map_or(bytes.len(), |i| pos + i);
    let line = String::from_utf8_lossy(&bytes[start..end]);
    let line = line.trim();
    let snippet = if line.chars().count() > 160 {
        // Centre the window on the match so the snippet actually shows it
        // (a match 500 chars into a long line was previously invisible).
        let match_char = String::from_utf8_lossy(&bytes[start..pos]).trim_start().chars().count();
        let skip = match_char.saturating_sub(60);
        let window: String = line.chars().skip(skip).take(157).collect();
        let prefix = if skip > 0 { "…" } else { "" };
        let suffix = if skip + 157 < line.chars().count() { "…" } else { "" };
        format!("{prefix}{window}{suffix}")
    } else {
        line.to_string()
    };
    (Some(line_no), Some(snippet))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use std::sync::atomic::AtomicUsize;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "astro-content-search-{}-{}-{}",
                std::process::id(),
                tag,
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn write(&self, rel: &str, contents: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, contents).unwrap();
            p
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run(root: &Path, q: &str) -> SearchOutcome {
        search(
            root,
            &ParsedQuery::parse(q),
            &SearchOptions::default(),
            &AtomicBool::new(false),
        )
    }
    fn names(out: &SearchOutcome) -> Vec<String> {
        out.hits
            .iter()
            .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    // --- parsing -----------------------------------------------------------

    #[test]
    fn parse_filters_and_text() {
        let q = ParsedQuery::parse("budget ext:pdf size:>10mb modified:>2026-01-01 type:document");
        assert_eq!(q.terms, ["budget"]);
        assert_eq!(q.extensions, ["pdf"]);
        assert_eq!(q.sizes, [SizeFilter { cmp: Cmp::Gt, bytes: 10 * 1024 * 1024 }]);
        assert_eq!(q.types, [FileKind::Document]);
        assert_eq!(q.dates.len(), 1);
        assert!(q.invalid_filters.is_empty());
    }

    #[test]
    fn parse_variants() {
        let q = ParsedQuery::parse("\"annual report\" ext:.md,txt size:<1.5kb date:2026-01-01");
        assert_eq!(q.terms, ["annual report"]);
        assert_eq!(q.extensions, ["md", "txt"]);
        assert_eq!(q.sizes[0], SizeFilter { cmp: Cmp::Lt, bytes: 1536 });

        let q = ParsedQuery::parse("size:1mb..20mb type:img,video name:IMG content:invoice");
        assert_eq!(q.sizes.len(), 2);
        assert_eq!(q.types, [FileKind::Image, FileKind::Video]);
        assert_eq!(q.name_terms, ["IMG"]);
        assert_eq!(q.content_terms, ["invoice"]);

        // Unknown keys are free text; bad known values are recorded, ignored.
        let q = ParsedQuery::parse("note:hello size:>banana ext:");
        assert_eq!(q.terms, ["note:hello"]);
        assert_eq!(q.invalid_filters.len(), 2);
        assert!(q.sizes.is_empty());
    }

    #[test]
    fn size_and_date_matching() {
        let q = ParsedQuery::parse("size:>=1kb size:<2kb");
        assert!(q.matches_filters("a.txt", false, 1500, None));
        assert!(!q.matches_filters("a.txt", false, 500, None));
        assert!(!q.matches_filters("dir", true, 1500, None)); // dirs: no size

        let at = |y: i64, m: u32, d: u32| {
            UNIX_EPOCH + Duration::from_secs((days_from_civil(y, m, d) * 86_400) as u64 + 3600)
        };
        let q = ParsedQuery::parse("date:>2026-01-01");
        assert!(!q.matches_filters("a", false, 0, Some(at(2026, 1, 1))));
        assert!(q.matches_filters("a", false, 0, Some(at(2026, 1, 2))));
        let q = ParsedQuery::parse("modified:<=2026-01-01");
        assert!(q.matches_filters("a", false, 0, Some(at(2026, 1, 1))));
        assert!(!q.matches_filters("a", false, 0, Some(at(2026, 1, 2))));
        let q = ParsedQuery::parse("date:2026-01");
        assert!(q.matches_filters("a", false, 0, Some(at(2026, 1, 31))));
        assert!(!q.matches_filters("a", false, 0, Some(at(2026, 2, 1))));
        let q = ParsedQuery::parse("after:2026-01-01 before:2026-02-01");
        assert!(q.matches_filters("a", false, 0, Some(at(2026, 1, 15))));
        assert!(!q.matches_filters("a", false, 0, Some(at(2026, 2, 1))));
        // Invalid dates rejected, not silently matching everything.
        assert_eq!(ParsedQuery::parse("date:2026-13-40").invalid_filters.len(), 1);
        assert_eq!(ParsedQuery::parse("date:2026-02-30").invalid_filters.len(), 1);
    }

    #[test]
    fn type_and_ext_matching() {
        let q = ParsedQuery::parse("type:image");
        assert!(q.matches_filters("a.JPG", false, 0, None));
        assert!(!q.matches_filters("a.txt", false, 0, None));
        assert!(!q.matches_filters("pics", true, 0, None));
        let q = ParsedQuery::parse("type:document");
        assert!(q.matches_filters("a.pdf", false, 0, None)); // pdf ⊂ document
        let q = ParsedQuery::parse("type:folder");
        assert!(q.matches_filters("pics", true, 0, None));
        let q = ParsedQuery::parse("ext:pdf");
        assert!(!q.matches_filters("x.pdf", true, 0, None)); // dir named *.pdf
    }

    // --- searching ---------------------------------------------------------

    #[test]
    fn name_and_content_search() {
        let t = TempDir::new("basic");
        t.write("budget-2026.txt", b"nothing here");
        t.write("notes/readme.md", b"the BUDGET is approved\nsecond line");
        t.write("notes/other.md", b"unrelated");
        t.write("photo.jpg", b"budget in binary-ish jpg");

        let out = run(&t.0, "budget");
        assert_eq!(names(&out), ["budget-2026.txt", "readme.md"]);
        assert_eq!(out.hits[0].kind, MatchKind::Name);
        assert_eq!(out.hits[1].kind, MatchKind::Content);
        assert_eq!(out.hits[1].line, Some(1));
        assert_eq!(out.hits[1].snippet.as_deref(), Some("the BUDGET is approved"));
        assert_eq!(out.skipped_binary, 1); // photo.jpg never opened
    }

    #[test]
    fn multi_term_split_between_name_and_content() {
        let t = TempDir::new("both");
        t.write("invoice-march.txt", b"total due: 42");
        t.write("invoice-april.txt", b"nothing");
        let out = run(&t.0, "invoice total");
        assert_eq!(names(&out), ["invoice-march.txt"]);
        assert_eq!(out.hits[0].kind, MatchKind::Both);
        // Quoted phrase must match as a phrase.
        assert_eq!(names(&run(&t.0, "\"total due\"")), ["invoice-march.txt"]);
        assert!(run(&t.0, "\"due total\"").hits.is_empty());
    }

    #[test]
    fn filters_combine_with_text() {
        let t = TempDir::new("filters");
        t.write("a.pdf", b"%PDF budget");
        t.write("budget.txt", b"budget");
        t.write("big-budget.txt", &vec![b'x'; 3000]);
        // ext filter only (pdf content not searched, name has no match).
        assert_eq!(names(&run(&t.0, "ext:pdf")), ["a.pdf"]);
        assert_eq!(run(&t.0, "ext:pdf").hits[0].kind, MatchKind::FilterOnly);
        // text + size: big file excluded by size, pdf by ext.
        assert_eq!(names(&run(&t.0, "budget ext:txt size:<1kb")), ["budget.txt"]);
        assert_eq!(names(&run(&t.0, "type:text size:>2kb")), ["big-budget.txt"]);
    }

    #[test]
    fn binary_and_oversize_content_skipped() {
        let t = TempDir::new("skip");
        t.write("blob.dat", b"needle\0more needle");
        t.write("big.txt", b"needle in a big file");
        t.write("small.txt", b"needle");
        let opts = SearchOptions { max_content_bytes: 10, ..Default::default() };
        let out = search(&t.0, &ParsedQuery::parse("needle"), &opts, &AtomicBool::new(false));
        assert_eq!(names(&out), ["small.txt"]);
        assert_eq!(out.skipped_binary, 1); // .dat known-binary
        assert_eq!(out.skipped_too_large, 1);
        // Unknown extension with NUL bytes is sniffed as binary.
        t.write("mystery.xyz", b"needle\0");
        let out = run(&t.0, "needle");
        assert!(!names(&out).contains(&"mystery.xyz".to_string()));
    }

    #[test]
    fn cancellation_hidden_and_skip_dirs() {
        let t = TempDir::new("cancel");
        t.write(".hidden.txt", b"needle");
        t.write(".git/config", b"needle");
        t.write("visible.txt", b"needle");
        // .git skipped by default, hidden included by default.
        assert_eq!(names(&run(&t.0, "needle")), [".hidden.txt", "visible.txt"]);
        let opts = SearchOptions { include_hidden: false, ..Default::default() };
        let out = search(&t.0, &ParsedQuery::parse("needle"), &opts, &AtomicBool::new(false));
        assert_eq!(names(&out), ["visible.txt"]);
        // Pre-cancelled: no hits, flagged cancelled.
        let out = search(
            &t.0,
            &ParsedQuery::parse("needle"),
            &SearchOptions::default(),
            &AtomicBool::new(true),
        );
        assert!(out.hits.is_empty() && out.cancelled);
    }

    #[test]
    fn max_results_and_streaming() {
        let t = TempDir::new("limit");
        for i in 0..5 {
            t.write(&format!("f{i}.txt"), b"needle");
        }
        let opts = SearchOptions { max_results: 2, ..Default::default() };
        let out = search(&t.0, &ParsedQuery::parse("needle"), &opts, &AtomicBool::new(false));
        assert_eq!(out.hits.len(), 2);
        assert!(out.truncated);
        // The outcome carries the real cap for the UI message.
        assert_eq!(out.result_limit, 2);
        assert_eq!(
            out.truncation_message().as_deref(),
            Some("Search stopped at 2 results. Narrow the query.")
        );
        assert_eq!(run(&t.0, "needle").truncation_message(), None);
        // Streaming callback can stop early.
        let mut seen = 0;
        let mut outcome = SearchOutcome::default();
        search_each(
            &t.0,
            &ParsedQuery::parse("needle"),
            &SearchOptions::default(),
            &AtomicBool::new(false),
            &mut outcome,
            &mut |_| {
                seen += 1;
                seen < 3
            },
        );
        assert_eq!(seen, 3);
        assert_eq!(outcome.content_searched, 3);
    }

    #[test]
    fn name_and_content_prefixes() {
        let t = TempDir::new("prefix");
        t.write("report.txt", b"quarterly numbers");
        t.write("numbers.txt", b"report inside");
        assert_eq!(names(&run(&t.0, "name:report")), ["report.txt"]);
        assert_eq!(names(&run(&t.0, "content:report")), ["numbers.txt"]);
        assert_eq!(names(&run(&t.0, "name:report content:quarterly")), ["report.txt"]);
    }

    #[test]
    fn empty_query_and_file_root() {
        let t = TempDir::new("empty");
        let f = t.write("one.txt", b"needle");
        assert!(run(&t.0, "   ").hits.is_empty());
        assert_eq!(names(&run(&f, "needle")), ["one.txt"]);
        assert!(run(&t.0.join("nope"), "needle").hits.is_empty());
    }

    #[test]
    fn fifo_content_is_never_opened() {
        let td = TempDir::new("fifo");
        let fifo = td.0.join("pipe.txt");
        let ok = std::process::Command::new("mkfifo").arg(&fifo).status().map(|s| s.success()).unwrap_or(false);
        if !ok { return; }
        let root = td.0.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = search(&root, &ParsedQuery::parse("content:needle"), &SearchOptions::default(), &AtomicBool::new(false));
            let _ = tx.send(out.hits.len());
        });
        let hits = rx.recv_timeout(Duration::from_secs(5)).expect("search hung opening a FIFO");
        assert_eq!(hits, 0);
    }
    #[test]
    fn snippet_centers_on_match_in_long_line() {
        let mut line = vec![b'x'; 500];
        line.extend_from_slice(b" needle here ");
        line.extend_from_slice(&[b'y'; 500]);
        let pos = 501;
        let (_, snippet) = snippet_at(&line, pos);
        assert!(snippet.unwrap().contains("needle"), "snippet must contain the match");
    }
    #[test]
    fn reversed_ranges_are_invalid_filters() {
        let q = ParsedQuery::parse("size:20mb..1mb");
        assert!(!q.invalid_filters.is_empty(), "{q:?}");
        assert!(q.sizes.is_empty());
        let q = ParsedQuery::parse("date:2026-02-01..2026-01-01");
        assert!(!q.invalid_filters.is_empty(), "{q:?}");
        assert!(q.dates.is_empty());
    }
    #[test]
    fn ext_filter_matches_compound_extension() {
        let q = ParsedQuery::parse("ext:tar.gz");
        assert!(q.matches_filters("backup.tar.gz", false, 10, None));
        assert!(!q.matches_filters("backup.gz", false, 10, None));
        assert!(!q.matches_filters("backup.tar.gzx", false, 10, None));
    }
    #[test]
    fn max_depth_zero_means_no_entries() {
        let td = TempDir::new("depth0");
        td.write("a.txt", b"needle");
        let opts = SearchOptions { max_depth: Some(0), ..SearchOptions::default() };
        let out = search(&td.0, &ParsedQuery::parse("needle"), &opts, &AtomicBool::new(false));
        assert!(out.hits.is_empty(), "{:?}", out.hits);
        let opts = SearchOptions { max_depth: Some(1), ..SearchOptions::default() };
        let out = search(&td.0, &ParsedQuery::parse("needle"), &opts, &AtomicBool::new(false));
        assert_eq!(out.hits.len(), 1);
    }
    #[test]
    fn utf16le_text_content_is_searched() {
        let td = TempDir::new("utf16");
        let text = "hello needle world\nsecond line\n";
        let mut bytes = vec![0xFF, 0xFE];
        for u in text.encode_utf16() { bytes.extend_from_slice(&u.to_le_bytes()); }
        td.write("notes.txt", &bytes);
        let out = run(&td.0, "content:needle");
        assert_eq!(names(&out), ["notes.txt"], "{out:?}");
        assert_eq!(out.hits[0].line, Some(1));
    }

    #[test]
    fn read_capped_refuses_fifo_and_symlink_before_open() {
        let td = TempDir::new("read-capped");
        let real = td.write("real.txt", b"needle");
        assert_eq!(read_capped(&real, 1024).unwrap(), b"needle");
        #[cfg(unix)]
        {
            let link = td.0.join("link.txt");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(read_capped(&link, 1024).is_none(), "symlinks are not followed");
            let fifo = td.0.join("pipe.txt");
            if std::process::Command::new("mkfifo").arg(&fifo).status().map(|s| s.success()).unwrap_or(false) {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(read_capped(&fifo, 1024));
                });
                let got = rx.recv_timeout(Duration::from_secs(5))
                    .expect("read_capped hung opening a FIFO");
                assert!(got.is_none());
            }
        }
    }
}
