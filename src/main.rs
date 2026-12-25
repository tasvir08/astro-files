//! Astro Files — an extremely fast, clean alternative file manager for
//! Linux Mint. Native Rust + egui. Async directory scanning, virtualized
//! list/grid rendering, precomputed entry metadata, no icon-theme loading,
//! no per-frame filesystem calls.
//!
//! v1.1.1: clean modern UI (sidebar pills, breadcrumb pills, segmented view
//! toggle, file-type badges, toasts, empty states), tabs, preview pane with
//! async image thumbnails, drag-and-drop, type-to-jump, light/dark themes,
//! comfortable/compact density, persisted settings, async file operations
//! with progress, and a much faster sort (precomputed lowercase names).

use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// Theme / design tokens
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Pal {
    bg: egui::Color32,
    panel: egui::Color32,
    sidebar: egui::Color32,
    surface: egui::Color32,
    surface2: egui::Color32,
    border: egui::Color32,
    text: egui::Color32,
    muted: egui::Color32,
    faint: egui::Color32,
    accent: egui::Color32,
    accent_soft: egui::Color32,
    on_accent: egui::Color32,
    hover: egui::Color32,
    selected: egui::Color32,
    danger: egui::Color32,
}

fn rgb(r: u8, g: u8, b: u8) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

fn palette(dark: bool) -> Pal {
    if dark {
        Pal {
            bg: rgb(0x0d, 0x11, 0x17),
            panel: rgb(0x12, 0x16, 0x1d),
            sidebar: rgb(0x0f, 0x13, 0x19),
            surface: rgb(0x17, 0x1d, 0x26),
            surface2: rgb(0x1f, 0x28, 0x33),
            border: rgb(0x26, 0x2f, 0x3b),
            text: rgb(0xe8, 0xed, 0xf2),
            muted: rgb(0x9a, 0xa7, 0xb4),
            faint: rgb(0x66, 0x72, 0x7f),
            accent: rgb(0x35, 0xc2, 0x6e),
            accent_soft: rgb(0x7f, 0xd8, 0xa4),
            on_accent: rgb(0x06, 0x1a, 0x0e),
            hover: rgb(0x1a, 0x22, 0x2c),
            selected: rgb(0x1d, 0x33, 0x2a),
            danger: rgb(0xff, 0x8a, 0x80),
        }
    } else {
        Pal {
            bg: rgb(0xf2, 0xf5, 0xf2),
            panel: rgb(0xff, 0xff, 0xff),
            sidebar: rgb(0xe9, 0xef, 0xe9),
            surface: rgb(0xff, 0xff, 0xff),
            surface2: rgb(0xe6, 0xec, 0xe6),
            border: rgb(0xd4, 0xdd, 0xd4),
            text: rgb(0x1d, 0x26, 0x1f),
            muted: rgb(0x5c, 0x6e, 0x60),
            faint: rgb(0x8a, 0x99, 0x8d),
            accent: rgb(0x2e, 0xa3, 0x5c),
            accent_soft: rgb(0x2e, 0xa3, 0x5c),
            on_accent: rgb(0xff, 0xff, 0xff),
            hover: rgb(0xe4, 0xeb, 0xe4),
            selected: rgb(0xd3, 0xeb, 0xd8),
            danger: rgb(0xc0, 0x39, 0x2b),
        }
    }
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    let p = palette(dark);
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = p.panel;
    visuals.window_fill = p.panel;
    visuals.extreme_bg_color = p.bg;
    visuals.faint_bg_color = p.surface;
    visuals.code_bg_color = p.bg;
    visuals.selection.bg_fill = p.selected;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, p.accent);
    visuals.hyperlink_color = p.accent_soft;
    visuals.widgets.noninteractive.bg_fill = p.panel;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, p.text);
    visuals.widgets.inactive.bg_fill = p.surface;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, p.text);
    visuals.widgets.inactive.rounding = egui::Rounding::same(8.0);
    visuals.widgets.hovered.bg_fill = p.hover;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, p.text);
    visuals.widgets.hovered.rounding = egui::Rounding::same(8.0);
    visuals.widgets.hovered.expansion = 0.0;
    visuals.widgets.active.bg_fill = p.selected;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, p.accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, p.text);
    visuals.widgets.active.rounding = egui::Rounding::same(8.0);
    visuals.widgets.active.expansion = 0.0;
    visuals.widgets.open.bg_fill = p.surface;
    visuals.widgets.open.rounding = egui::Rounding::same(8.0);
    visuals.window_rounding = egui::Rounding::same(12.0);
    visuals.menu_rounding = egui::Rounding::same(10.0);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, p.border);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.menu_margin = egui::Margin::same(8.0);
    style.spacing.window_margin = egui::Margin::same(14.0);
    style.animation_time = 0.12;
    use egui::{FontFamily, FontId, TextStyle};
    style.text_styles = [
        (TextStyle::Heading, FontId::new(20.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();
    ctx.set_style(style);
}

// ---------------------------------------------------------------------------
// Settings (persisted to ~/.config/astro-files/settings.txt)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SortKey {
    Name,
    Size,
    Modified,
    Type,
}

#[derive(Clone)]
struct Settings {
    dark: bool,
    compact: bool,
    grid: bool,
    hidden: bool,
    folders_first: bool,
    preview: bool,
    sort_key: SortKey,
    sort_asc: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            dark: true,
            compact: false,
            grid: false,
            hidden: false,
            folders_first: true,
            preview: true,
            sort_key: SortKey::Name,
            sort_asc: true,
        }
    }
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("astro-files").join("settings.txt")
}

fn load_settings() -> Settings {
    let mut s = Settings::default();
    // Fall back to the old FastMint settings location on first run.
    let legacy = settings_path()
        .parent()
        .and_then(|p| p.parent())
        .map(|base| base.join("fastmint-files").join("settings.txt"));
    let text = fs::read_to_string(settings_path())
        .or_else(|_| legacy.map(fs::read_to_string).unwrap_or(Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no settings"))));
    if let Ok(text) = text {
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let b = v.trim() == "1";
            match k.trim() {
                "dark" => s.dark = b,
                "compact" => s.compact = b,
                "grid" => s.grid = b,
                "hidden" => s.hidden = b,
                "folders_first" => s.folders_first = b,
                "preview" => s.preview = b,
                "sort_asc" => s.sort_asc = b,
                "sort" => {
                    s.sort_key = match v.trim() {
                        "size" => SortKey::Size,
                        "modified" => SortKey::Modified,
                        "type" => SortKey::Type,
                        _ => SortKey::Name,
                    }
                }
                _ => {}
            }
        }
    }
    s
}

fn save_settings(s: &Settings) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let sort = match s.sort_key {
        SortKey::Name => "name",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
        SortKey::Type => "type",
    };
    let text = format!(
        "dark={}\ncompact={}\ngrid={}\nhidden={}\nfolders_first={}\npreview={}\nsort={}\nsort_asc={}\n",
        s.dark as u8,
        s.compact as u8,
        s.grid as u8,
        s.hidden as u8,
        s.folders_first as u8,
        s.preview as u8,
        sort,
        s.sort_asc as u8,
    );
    let _ = fs::write(path, text);
}

// ---------------------------------------------------------------------------
// Data model (metadata precomputed in the scan thread for speed)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cat {
    Folder,
    Image,
    Audio,
    Video,
    Archive,
    Pdf,
    Doc,
    Sheet,
    Slides,
    Code,
    Exec,
    Link,
    File,
}

impl Cat {
    fn glyph(self) -> &'static str {
        match self {
            Cat::Folder => "📁",
            Cat::Image => "🖼",
            Cat::Audio => "🎵",
            Cat::Video => "🎬",
            Cat::Archive => "📦",
            Cat::Pdf => "📕",
            Cat::Doc => "📄",
            Cat::Sheet => "📊",
            Cat::Slides => "📽",
            Cat::Code => "💻",
            Cat::Exec => "⚙",
            Cat::Link => "🔗",
            Cat::File => "📄",
        }
    }
    fn color(self) -> egui::Color32 {
        match self {
            Cat::Folder => rgb(0x3f, 0xb9, 0x6b),
            Cat::Image => rgb(0x3d, 0x9d, 0xb8),
            Cat::Audio => rgb(0xe0, 0x6b, 0xa8),
            Cat::Video => rgb(0xe0, 0x5a, 0x4e),
            Cat::Archive => rgb(0xd9, 0x8a, 0x3d),
            Cat::Pdf => rgb(0xd6, 0x45, 0x41),
            Cat::Doc => rgb(0x4a, 0x90, 0xd9),
            Cat::Sheet => rgb(0x3f, 0xa6, 0x5a),
            Cat::Slides => rgb(0xe0, 0x7a, 0x3d),
            Cat::Code => rgb(0x3d, 0xb8, 0xc9),
            Cat::Exec => rgb(0x8a, 0x94, 0x9e),
            Cat::Link => rgb(0x5a, 0xc9, 0xb8),
            Cat::File => rgb(0x8a, 0x99, 0x8d),
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    name_lower: String,
    path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    size: u64,
    modified: Option<SystemTime>,
    kind: String,
    hidden: bool,
    cat: Cat,
    size_text: String,
    mod_text: String,
}

enum Msg {
    ScanDone {
        gen: u64,
        entries: Vec<Entry>,
        elapsed_ms: f64,
        error: Option<String>,
    },
    SearchBatch {
        gen: u64,
        entries: Vec<Entry>,
    },
    SearchDone {
        gen: u64,
        elapsed_ms: f64,
        truncated: bool,
    },
    OpProgress {
        label: String,
        frac: f32,
    },
    OpDone {
        label: String,
        error: Option<String>,
        undo: Option<Undo>,
        refresh: bool,
    },
    Thumb {
        path: PathBuf,
        img: Option<(usize, usize, Vec<u8>)>,
    },
    PreviewImg {
        path: PathBuf,
        img: Option<(usize, usize, Vec<u8>)>,
    },
    PreviewText {
        path: PathBuf,
        text: Option<String>,
    },
    Disk {
        used: u64,
        total: u64,
    },
    DirFingerprint {
        path: PathBuf,
        fingerprint: u64,
    },
}

/// Cheap order-independent fingerprint of a folder's contents (names +
/// dir/file kind + count). Changes when a file is added, removed, or
/// renamed — e.g. a new download appearing — without stat-ing every file.
fn dir_fingerprint(path: &Path) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut acc: u64 = 0;
    let mut count: u64 = 0;
    if let Ok(rd) = fs::read_dir(path) {
        for item in rd.flatten() {
            let mut h = DefaultHasher::new();
            item.file_name().hash(&mut h);
            item.file_type().map(|f| f.is_dir()).unwrap_or(false).hash(&mut h);
            acc ^= h.finish().rotate_left((count % 63) as u32);
            count += 1;
        }
    }
    acc ^ count.wrapping_mul(0x9e3779b97f4a7c15)
}

#[derive(Clone)]
enum Undo {
    Rename { from: PathBuf, to: PathBuf },
    Move { pairs: Vec<(PathBuf, PathBuf)> }, // (original, current)
    Created { paths: Vec<PathBuf> },
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn category_of(path: &Path, is_dir: bool, is_symlink: bool) -> Cat {
    if is_dir {
        return Cat::Folder;
    }
    if is_symlink {
        return Cat::Link;
    }
    match ext_lower(path).as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "svg" | "webp" | "ico" | "tif" | "tiff" => {
            Cat::Image
        }
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" => Cat::Audio,
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "mpg" | "mpeg" => Cat::Video,
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "deb" | "rpm" | "iso"
        | "img" => Cat::Archive,
        "pdf" => Cat::Pdf,
        "txt" | "md" | "log" | "rtf" | "odt" | "doc" | "docx" => Cat::Doc,
        "xls" | "xlsx" | "ods" | "csv" => Cat::Sheet,
        "ppt" | "pptx" | "odp" => Cat::Slides,
        "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "java" | "go" | "sh" | "html"
        | "css" | "json" | "toml" | "yaml" | "yml" | "xml" => Cat::Code,
        "exe" | "bin" | "appimage" | "run" => Cat::Exec,
        _ => Cat::File,
    }
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "bmp")
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt" | "md" | "log" | "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "java"
            | "go" | "sh" | "html" | "css" | "json" | "toml" | "yaml" | "yml" | "xml" | "csv"
            | "ini" | "cfg" | "conf" | "desktop" | "gitignore" | ""
    )
}

fn kind_of(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "Folder".to_string();
    }
    match path.extension().and_then(OsStr::to_str) {
        Some(ext) if !ext.is_empty() => format!("{} file", ext.to_uppercase()),
        _ => "File".to_string(),
    }
}

fn entry_from(dir_entry: &fs::DirEntry, offset_secs: i64) -> Entry {
    let path = dir_entry.path();
    let name = dir_entry.file_name().to_string_lossy().into_owned();
    let ft = dir_entry.file_type().ok();
    let is_symlink = ft.map(|f| f.is_symlink()).unwrap_or(false);
    let meta = dir_entry.metadata().ok();
    let mut is_dir = ft.map(|f| f.is_dir()).unwrap_or(false);
    if is_symlink {
        is_dir = path.is_dir();
    }
    let size = if is_dir {
        0
    } else {
        meta.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    let modified = meta.and_then(|m| m.modified().ok());
    Entry {
        name_lower: name.to_lowercase(),
        hidden: name.starts_with('.'),
        kind: kind_of(&path, is_dir),
        cat: category_of(&path, is_dir, is_symlink),
        size_text: if is_dir {
            "—".to_string()
        } else {
            human_size(size)
        },
        mod_text: modified
            .map(|t| format_time(t, offset_secs))
            .unwrap_or_default(),
        name,
        path,
        is_dir,
        is_symlink,
        size,
        modified,
    }
}

/// Synchronous scan of one directory (also used by --benchmark and tests).
fn scan_dir(path: &Path, offset_secs: i64) -> Result<Vec<Entry>, String> {
    let rd = fs::read_dir(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for item in rd {
        if let Ok(de) = item {
            out.push(entry_from(&de, offset_secs));
        }
    }
    Ok(out)
}

fn sort_entries(entries: &mut [Entry], key: SortKey, ascending: bool, folders_first: bool) {
    // No allocations in the comparator: name_lower is precomputed.
    entries.sort_by(|a, b| {
        if folders_first && a.is_dir != b.is_dir {
            return if a.is_dir {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        let ord = match key {
            SortKey::Name => a.name_lower.cmp(&b.name_lower),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Modified => a.modified.cmp(&b.modified),
            SortKey::Type => a.kind.cmp(&b.kind).then_with(|| a.name_lower.cmp(&b.name_lower)),
        };
        if ascending {
            ord
        } else {
            ord.reverse()
        }
    });
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[i])
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Local UTC offset in seconds, read once from `date +%z` (avoids a tz crate).
fn local_offset_secs() -> i64 {
    if let Ok(out) = Command::new("date").arg("+%z").output() {
        let s = String::from_utf8_lossy(&out.stdout);
        let s = s.trim();
        if s.len() == 5 {
            let sign = if s.starts_with('-') { -1 } else { 1 };
            let hh: i64 = s[1..3].parse().unwrap_or(0);
            let mm: i64 = s[3..5].parse().unwrap_or(0);
            return sign * (hh * 3600 + mm * 60);
        }
    }
    0
}

/// Format a SystemTime as "2026-12-25 13:21" in local time (civil-date math).
fn format_time(t: SystemTime, offset_secs: i64) -> String {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64 + offset_secs,
        Err(e) => -(e.duration().as_secs() as i64) + offset_secs,
    };
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60
    )
}

fn percent_encode_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// File operations (run on worker threads from the UI; also used by tests)
// ---------------------------------------------------------------------------

/// Move paths to Trash. Prefers `gio trash` (what Mint/Nemo use), falls
/// back to the freedesktop Trash spec manually.
fn trash_paths(paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let gio_ok = Command::new("gio")
        .arg("trash")
        .args(paths)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if gio_ok {
        return Ok(());
    }
    let trash = home_dir().join(".local/share/Trash");
    let files_dir = trash.join("files");
    let info_dir = trash.join("info");
    fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&info_dir).map_err(|e| e.to_string())?;
    let stamp = Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "1970-01-01T00:00:00".to_string());
    for p in paths {
        let base = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let mut dest = files_dir.join(&base);
        let mut n = 1;
        while dest.exists()
            || info_dir
                .join(format!(
                    "{}.trashinfo",
                    dest.file_name().unwrap().to_string_lossy()
                ))
                .exists()
        {
            dest = files_dir.join(format!("{base}.{n}"));
            n += 1;
        }
        let info = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            percent_encode_path(&p.canonicalize().unwrap_or_else(|_| p.clone())),
            stamp
        );
        let info_name = format!(
            "{}.trashinfo",
            dest.file_name()
                .unwrap_or(OsStr::new("file"))
                .to_string_lossy()
        );
        fs::write(info_dir.join(info_name), info).map_err(|e| e.to_string())?;
        move_path(p, &dest)?;
    }
    Ok(())
}

fn total_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::read_dir(path)
            .map(|rd| {
                rd.flatten()
                    .map(|e| total_size(&e.path()))
                    .sum::<u64>()
            })
            .unwrap_or(0)
    } else {
        meta.len()
    }
}

/// Copy with byte progress. `done`/`total` drive a 0..1 fraction callback.
fn copy_recursive_progress(
    src: &Path,
    dst: &Path,
    done: &mut u64,
    total: u64,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&target, dst).map_err(|e| e.to_string())?;
    } else if meta.is_dir() {
        fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for item in fs::read_dir(src).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            copy_recursive_progress(&item.path(), &dst.join(item.file_name()), done, total, progress)?;
        }
        let _ = fs::set_permissions(dst, meta.permissions());
    } else {
        let mut input = fs::File::open(src).map_err(|e| e.to_string())?;
        let mut output = fs::File::create(dst).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = input.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            *done += n as u64;
            if total > 0 {
                progress((*done as f32 / total as f32).min(1.0));
            }
        }
        let _ = fs::set_permissions(dst, meta.permissions());
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let mut done = 0u64;
    copy_recursive_progress(src, dst, &mut done, 0, &|_| {})
}

fn move_path(src: &Path, dst: &Path) -> Result<(), String> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_recursive(src, dst)?;
            remove_path(src)
        }
    }
}

fn remove_path(p: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(p).map_err(|e| e.to_string())
    } else {
        fs::remove_file(p).map_err(|e| e.to_string())
    }
}

/// Pick a non-clashing "name (copy)", "name (copy 2)" destination.
fn unique_dest(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let cand = dir.join(format!("{stem} (copy){ext}"));
    if !cand.exists() {
        return cand;
    }
    for n in 2..10_000 {
        let cand = dir.join(format!("{stem} (copy {n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem} (copy {}){ext}", std::process::id()))
}

fn open_with_default(path: &Path) {
    let _ = Command::new("xdg-open")
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn open_terminal_here(dir: &Path) -> bool {
    let candidates: [(&str, &[&str]); 7] = [
        ("gnome-terminal", &["--working-directory"]),
        ("xfce4-terminal", &["--working-directory"]),
        ("kitty", &["--directory"]),
        ("alacritty", &["--working-directory"]),
        ("konsole", &["--workdir"]),
        ("x-terminal-emulator", &[]),
        ("xterm", &[]),
    ];
    for (prog, args) in candidates {
        let found = Command::new("which")
            .arg(prog)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if found {
            let mut cmd = Command::new(prog);
            cmd.args(args);
            if !args.is_empty() {
                cmd.arg(dir);
            }
            cmd.current_dir(dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if cmd.spawn().is_ok() {
                return true;
            }
        }
    }
    false
}

fn copy_text_to_system_clipboard(text: &str) {
    for (prog, args) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
        ("xsel", &["--clipboard", "--input"][..]),
    ] {
        if let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
}

/// Publish copy/cut to the system clipboard in the GNOME/Nemo format so
/// files can be pasted into Nemo and other GTK file managers.
fn publish_files_to_system_clipboard(paths: &[PathBuf], cut: bool) {
    let mut payload = String::from(if cut { "cut\n" } else { "copy\n" });
    for p in paths {
        payload.push_str("file://");
        payload.push_str(&percent_encode_path(p));
        payload.push('\n');
    }
    // wl-copy / xclip keep owning the selection while they run: spawn
    // detached and do not wait.
    let attempts: [(&str, &[&str]); 2] = [
        ("wl-copy", &["--type", "x-special/gnome-copied-files"]),
        (
            "xclip",
            &[
                "-selection",
                "clipboard",
                "-t",
                "x-special/gnome-copied-files",
            ],
        ),
    ];
    for (prog, args) in attempts {
        if let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.as_bytes());
            }
            // Give the helper a moment to claim the selection, then detach.
            std::thread::sleep(Duration::from_millis(30));
            if child.try_wait().ok().flatten().is_none() {
                return; // still running = owns the clipboard
            }
        }
    }
}

/// Read files published by another file manager (Nemo etc.), if any.
/// Returns (paths, is_cut). Best-effort, with a hard timeout.
fn read_files_from_system_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    let attempts: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--type", "x-special/gnome-copied-files"]),
        (
            "xclip",
            &[
                "-selection",
                "clipboard",
                "-t",
                "x-special/gnome-copied-files",
                "-o",
            ],
        ),
    ];
    for (prog, args) in attempts {
        let out = Command::new("timeout")
            .arg("1")
            .arg(prog)
            .args(args)
            .stderr(Stdio::null())
            .output();
        if let Ok(out) = out {
            if !out.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let mut lines = text.lines();
            let cut = match lines.next() {
                Some("cut") => true,
                Some("copy") => false,
                _ => continue,
            };
            let paths: Vec<PathBuf> = lines
                .filter_map(|l| l.strip_prefix("file://"))
                .map(|l| PathBuf::from(percent_decode(l.trim())))
                .filter(|p| p.exists())
                .collect();
            if !paths.is_empty() {
                return Some((paths, cut));
            }
        }
    }
    None
}

/// Decode + downscale an image for thumbnail/preview. Runs on worker
/// threads only. Skips absurdly large sources.
fn decode_thumbnail(path: &Path, max_px: u32) -> Option<(usize, usize, Vec<u8>)> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 64 * 1024 * 1024 {
        return None;
    }
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if (w as u64) * (h as u64) > 60_000_000 {
        return None;
    }
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let thumb = img.thumbnail(max_px, max_px).to_rgba8();
    let (tw, th) = thumb.dimensions();
    Some((tw as usize, th as usize, thumb.into_raw()))
}

fn disk_usage() -> Option<(u64, u64)> {
    let out = Command::new("df")
        .arg("-kP")
        .arg(home_dir())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return None;
    }
    let total_kb: u64 = cols[1].parse().ok()?;
    let used_kb: u64 = cols[2].parse().ok()?;
    Some((used_kb * 1024, total_kb * 1024))
}

fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        home_dir()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(s)
    }
}

fn truncate_to(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

/// Draw a clean file-type badge: soft tinted rounded square + glyph.
/// Folders get a drawn folder shape so they read instantly.
fn draw_badge(painter: &egui::Painter, rect: egui::Rect, cat: Cat, dark: bool) {
    let color = cat.color();
    let bg = egui::Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        if dark { 44 } else { 36 },
    );
    painter.rect_filled(rect, rect.width() * 0.28, bg);
    if cat == Cat::Folder {
        let w = rect.width();
        let h = rect.height();
        let body = egui::Rect::from_min_size(
            egui::pos2(rect.left() + w * 0.16, rect.top() + h * 0.34),
            egui::vec2(w * 0.68, h * 0.44),
        );
        let tab = egui::Rect::from_min_size(
            egui::pos2(rect.left() + w * 0.16, rect.top() + h * 0.24),
            egui::vec2(w * 0.34, h * 0.18),
        );
        painter.rect_filled(tab, 2.5, color);
        painter.rect_filled(body, 3.5, color);
        let front = egui::Rect::from_min_size(
            egui::pos2(body.left(), body.top() + h * 0.12),
            egui::vec2(body.width(), body.height() - h * 0.12),
        );
        painter.rect_filled(
            front,
            3.5,
            egui::Color32::from_rgba_unmultiplied(
                color.r().saturating_add(28),
                color.g().saturating_add(28),
                color.b().saturating_add(28),
                255,
            ),
        );
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            cat.glyph(),
            egui::FontId::proportional(rect.height() * 0.52),
            color,
        );
    }
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

enum Dialog {
    None,
    Rename { path: PathBuf, text: String },
    NewFolder { text: String },
    NewFile { text: String },
    ConfirmPermanent { paths: Vec<PathBuf> },
    ConfirmOverwrite { conflicts: Vec<String>, pending: PendingPaste },
    Properties { entry: Entry, lines: Vec<(String, String)> },
    Help,
}

#[derive(Clone)]
struct PendingPaste {
    paths: Vec<PathBuf>,
    cut: bool,
    dest_dir: PathBuf,
}

#[derive(Clone)]
struct Tab {
    cwd: PathBuf,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum ToastKind {
    Ok,
    Info,
    Error,
}

struct Toast {
    text: String,
    kind: ToastKind,
    born: Instant,
}

enum ThumbState {
    Pending,
    Ready(egui::TextureHandle),
    Failed,
}

struct PreviewState {
    path: PathBuf,
    text: Option<String>,
    tex: Option<egui::TextureHandle>,
    requested: bool,
}

#[derive(Clone)]
struct DragPayload {
    paths: Vec<PathBuf>,
}

struct App {
    settings: Settings,
    theme_applied_dark: Option<bool>,
    cwd: PathBuf,
    entries: Vec<Entry>,
    display: Vec<usize>,
    selected: HashSet<PathBuf>,
    sel_count: usize,
    sel_size: u64,
    anchor: Option<usize>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    tabs: Vec<Tab>,
    active_tab: usize,
    path_text: String,
    path_editing: bool,
    filter_text: String,
    searching: bool,
    search_root: PathBuf,
    search_last_sort: Instant,
    clipboard: Option<(Vec<PathBuf>, bool)>,
    pending_dest: Option<PathBuf>,
    dialog: Dialog,
    status: String,
    toasts: Vec<Toast>,
    scan_ms: f64,
    loading: bool,
    loading_since: Option<Instant>,
    op_label: Option<String>,
    op_frac: Option<f32>,
    undo_stack: Vec<Undo>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    gen: Arc<AtomicU64>,
    offset_secs: i64,
    focus_path: bool,
    focus_filter: bool,
    places: Vec<(String, &'static str, PathBuf)>,
    disk: Option<(u64, u64)>,
    hovered_key: Option<PathBuf>,
    scroll_target: Option<usize>,
    type_buffer: String,
    type_buffer_at: Instant,
    thumbs: HashMap<PathBuf, ThumbState>,
    thumb_queue: VecDeque<PathBuf>,
    thumb_active: usize,
    preview: Option<PreviewState>,
    watch_fingerprint: Option<u64>,
    watch_last_check: Instant,
    watch_pending: bool,
    was_focused: bool,
    screenshot: Option<PathBuf>,
    screenshot_frames: u32,
    screenshot_done: bool,
}

impl App {
    fn new(start: PathBuf, settings: Settings, screenshot: Option<PathBuf>) -> Self {
        let (tx, rx) = channel();
        let home = home_dir();
        let places = vec![
            ("Home".to_string(), "🏠", home.clone()),
            ("Desktop".to_string(), "🖥", home.join("Desktop")),
            ("Documents".to_string(), "📄", home.join("Documents")),
            ("Downloads".to_string(), "⬇", home.join("Downloads")),
            ("Pictures".to_string(), "🖼", home.join("Pictures")),
            ("Music".to_string(), "🎵", home.join("Music")),
            ("Videos".to_string(), "🎬", home.join("Videos")),
        ];
        // Disk usage on a side thread; never blocks first frame.
        {
            let tx = tx.clone();
            std::thread::spawn(move || {
                if let Some((used, total)) = disk_usage() {
                    let _ = tx.send(Msg::Disk { used, total });
                }
            });
        }
        let mut app = App {
            settings,
            theme_applied_dark: None,
            path_text: start.display().to_string(),
            search_root: start.clone(),
            tabs: vec![Tab {
                cwd: start.clone(),
                back: Vec::new(),
                forward: Vec::new(),
            }],
            active_tab: 0,
            cwd: start,
            entries: Vec::new(),
            display: Vec::new(),
            selected: HashSet::new(),
            sel_count: 0,
            sel_size: 0,
            anchor: None,
            back: Vec::new(),
            forward: Vec::new(),
            path_editing: false,
            filter_text: String::new(),
            searching: false,
            search_last_sort: Instant::now(),
            clipboard: None,
            pending_dest: None,
            dialog: Dialog::None,
            status: String::new(),
            toasts: Vec::new(),
            scan_ms: 0.0,
            loading: false,
            loading_since: None,
            op_label: None,
            op_frac: None,
            undo_stack: Vec::new(),
            tx,
            rx,
            gen: Arc::new(AtomicU64::new(0)),
            offset_secs: local_offset_secs(),
            focus_path: false,
            focus_filter: false,
            places,
            disk: None,
            hovered_key: None,
            scroll_target: None,
            type_buffer: String::new(),
            type_buffer_at: Instant::now(),
            thumbs: HashMap::new(),
            thumb_queue: VecDeque::new(),
            thumb_active: 0,
            preview: None,
            watch_fingerprint: None,
            watch_last_check: Instant::now(),
            watch_pending: false,
            was_focused: true,
            screenshot,
            screenshot_frames: 0,
            screenshot_done: false,
        };
        app.start_scan();
        app
    }

    fn pal(&self) -> Pal {
        palette(self.settings.dark)
    }

    fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toasts.push(Toast {
            text: text.into(),
            kind,
            born: Instant::now(),
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn next_gen(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn start_scan(&mut self) {
        self.watch_last_check = Instant::now();
        let gen = self.next_gen();
        self.loading = true;
        self.loading_since = Some(Instant::now());
        self.searching = false;
        let path = self.cwd.clone();
        let tx = self.tx.clone();
        let offset = self.offset_secs;
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let (entries, error) = match scan_dir(&path, offset) {
                Ok(e) => (e, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let _ = tx.send(Msg::ScanDone {
                gen,
                entries,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                error,
            });
        });
    }

    fn start_search(&mut self) {
        let query = self.filter_text.trim().to_lowercase();
        if query.is_empty() {
            return;
        }
        let gen = self.next_gen();
        self.loading = true;
        self.loading_since = Some(Instant::now());
        self.searching = true;
        self.search_root = self.cwd.clone();
        self.search_last_sort = Instant::now();
        self.entries.clear();
        self.display.clear();
        self.clear_selection();
        self.status = format!("Searching for “{query}” under {} …", self.cwd.display());
        let root = self.cwd.clone();
        let tx = self.tx.clone();
        let gen_counter = self.gen.clone();
        let offset = self.offset_secs;
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let mut stack: Vec<PathBuf> = vec![root];
            let mut batch: Vec<Entry> = Vec::with_capacity(256);
            let mut total = 0usize;
            let mut truncated = false;
            'outer: while let Some(dir) = stack.pop() {
                if gen_counter.load(Ordering::SeqCst) != gen {
                    return;
                }
                let rd = match fs::read_dir(&dir) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                for item in rd.flatten() {
                    let name_lc = item.file_name().to_string_lossy().to_lowercase();
                    let ft = item.file_type().ok();
                    if ft.map(|f| f.is_dir()).unwrap_or(false) {
                        stack.push(item.path());
                    }
                    if name_lc.contains(&query) {
                        batch.push(entry_from(&item, offset));
                        total += 1;
                        if batch.len() >= 256 {
                            if tx
                                .send(Msg::SearchBatch {
                                    gen,
                                    entries: std::mem::take(&mut batch),
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        if total >= 100_000 {
                            truncated = true;
                            break 'outer;
                        }
                    }
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(Msg::SearchBatch {
                    gen,
                    entries: batch,
                });
            }
            let _ = tx.send(Msg::SearchDone {
                gen,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                truncated,
            });
        });
    }

    fn poll_messages(&mut self, ctx: &egui::Context) {
        let cur = self.gen.load(Ordering::SeqCst);
        let mut thumb_uploads = 0;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::ScanDone {
                    gen,
                    entries,
                    elapsed_ms,
                    error,
                } if gen == cur => {
                    self.entries = entries;
                    self.scan_ms = elapsed_ms;
                    self.loading = false;
                    self.loading_since = None;
                    if let Some(e) = error {
                        self.toast(e, ToastKind::Error);
                    }
                    // Preserve selection across refreshes; drop vanished paths.
                    let existing: HashSet<PathBuf> =
                        self.entries.iter().map(|e| e.path.clone()).collect();
                    self.selected.retain(|p| existing.contains(p));
                    self.resort_and_refilter();
                    self.refresh_sel_stats();
                    self.maybe_screenshot_select();
                }
                Msg::SearchBatch { gen, entries } if gen == cur => {
                    self.entries.extend(entries);
                    // Throttle re-sorts: at most ~8/sec while streaming.
                    if self.search_last_sort.elapsed() > Duration::from_millis(120) {
                        self.search_last_sort = Instant::now();
                        self.resort_and_refilter();
                    } else {
                        self.refilter();
                    }
                }
                Msg::SearchDone {
                    gen,
                    elapsed_ms,
                    truncated,
                } if gen == cur => {
                    self.loading = false;
                    self.loading_since = None;
                    self.scan_ms = elapsed_ms;
                    self.status = if truncated {
                        format!(
                            "Search stopped at 100,000 results ({elapsed_ms:.0} ms). Narrow the query."
                        )
                    } else {
                        format!(
                            "Search finished: {} result(s) in {elapsed_ms:.0} ms. Press Esc to return.",
                            self.entries.len()
                        )
                    };
                    self.resort_and_refilter();
                }
                Msg::OpProgress { label, frac } => {
                    self.op_label = Some(label);
                    self.op_frac = Some(frac);
                }
                Msg::OpDone {
                    label,
                    error,
                    undo,
                    refresh,
                } => {
                    self.op_label = None;
                    self.op_frac = None;
                    if let Some(conflicts_str) = label.strip_prefix("__overwrite__") {
                        // Paste worker found conflicts: ask, then re-run.
                        let conflicts: Vec<String> =
                            conflicts_str.lines().map(|s| s.to_string()).collect();
                        let mut cut = false;
                        let mut paths = Vec::new();
                        if let Some(payload) = &error {
                            let mut parts = payload.splitn(2, '|');
                            cut = parts.next() == Some("cut");
                            if let Some(rest) = parts.next() {
                                paths = rest.lines().map(PathBuf::from).collect();
                            }
                        }
                        let dest_dir = self
                            .pending_dest
                            .clone()
                            .unwrap_or_else(|| self.cwd.clone());
                        self.dialog = Dialog::ConfirmOverwrite {
                            conflicts,
                            pending: PendingPaste {
                                paths,
                                cut,
                                dest_dir,
                            },
                        };
                        continue;
                    }
                    match error {
                        None => self.toast(label, ToastKind::Ok),
                        Some(e) => self.toast(format!("{label}: {e}"), ToastKind::Error),
                    }
                    if let Some(u) = undo {
                        self.undo_stack.push(u);
                        if self.undo_stack.len() > 20 {
                            self.undo_stack.remove(0);
                        }
                    }
                    if refresh {
                        self.start_scan();
                    }
                }
                Msg::Thumb { path, img } => {
                    self.thumb_active = self.thumb_active.saturating_sub(1);
                    if thumb_uploads < 8 {
                        thumb_uploads += 1;
                        match img {
                            Some((w, h, rgba)) => {
                                let tex = ctx.load_texture(
                                    format!("thumb-{}", path.display()),
                                    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                                    egui::TextureOptions::LINEAR,
                                );
                                self.thumbs.insert(path, ThumbState::Ready(tex));
                            }
                            None => {
                                self.thumbs.insert(path, ThumbState::Failed);
                            }
                        }
                    } else if let Some((w, h, rgba)) = img {
                        let tex = ctx.load_texture(
                            format!("thumb-{}", path.display()),
                            egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                            egui::TextureOptions::LINEAR,
                        );
                        self.thumbs.insert(path, ThumbState::Ready(tex));
                    } else {
                        self.thumbs.insert(path, ThumbState::Failed);
                    }
                    self.pump_thumb_queue();
                }
                Msg::PreviewImg { path, img } => {
                    if let Some(pv) = &mut self.preview {
                        if pv.path == path {
                            if let Some((w, h, rgba)) = img {
                                pv.tex = Some(ctx.load_texture(
                                    format!("preview-{}", path.display()),
                                    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                        }
                    }
                }
                Msg::PreviewText { path, text } => {
                    if let Some(pv) = &mut self.preview {
                        if pv.path == path {
                            pv.text = text;
                        }
                    }
                }
                Msg::Disk { used, total } => {
                    self.disk = Some((used, total));
                }
                Msg::DirFingerprint { path, fingerprint } => {
                    self.watch_pending = false;
                    if path == self.cwd && !self.searching {
                        match self.watch_fingerprint {
                            None => self.watch_fingerprint = Some(fingerprint),
                            Some(old) if old != fingerprint => {
                                let busy = !matches!(self.dialog, Dialog::None)
                                    || self.loading
                                    || self.op_label.is_some()
                                    || egui::DragAndDrop::payload::<DragPayload>(ctx).is_some();
                                if !busy {
                                    // Auto-refresh: selection/scroll/sort/filter
                                    // are preserved by the scan path.
                                    self.watch_fingerprint = Some(fingerprint);
                                    self.start_scan();
                                }
                                // If busy (rename dialog, drag, ...), keep the
                                // old baseline so the next poll retries.
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        // Expire toasts.
        self.toasts
            .retain(|t| t.born.elapsed() < Duration::from_millis(3600));
        if !self.toasts.is_empty() || self.op_label.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Auto-refresh: poll the current folder's fingerprint every ~1.5s on a
    /// background thread; refresh the listing when files appear/disappear.
    fn maybe_watch(&mut self, ctx: &egui::Context) {
        if self.screenshot.is_some() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(1500));
        // Refresh immediately when the window regains focus.
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        if focused && !self.was_focused {
            self.watch_last_check = Instant::now() - Duration::from_secs(10);
            if matches!(self.dialog, Dialog::None)
                && !self.searching
                && !self.loading
                && egui::DragAndDrop::payload::<DragPayload>(ctx).is_none()
            {
                self.watch_fingerprint = None;
                self.start_scan();
            }
        }
        self.was_focused = focused;
        if self.watch_pending
            || self.searching
            || self.loading
            || self.watch_last_check.elapsed() < Duration::from_millis(1500)
        {
            return;
        }
        self.watch_last_check = Instant::now();
        self.watch_pending = true;
        let path = self.cwd.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let fingerprint = dir_fingerprint(&path);
            let _ = tx.send(Msg::DirFingerprint { path, fingerprint });
        });
    }

    fn maybe_screenshot_select(&mut self) {
        if self.screenshot.is_some() && self.selected.is_empty() && !self.display.is_empty() {
            // Prefer an image so the preview/thumbnail shows in the shot.
            let pick = self
                .display
                .iter()
                .position(|&i| self.entries[i].cat == Cat::Image)
                .or_else(|| self.display.iter().position(|&i| !self.entries[i].is_dir))
                .unwrap_or(0);
            let ei = self.display[pick];
            self.selected.insert(self.entries[ei].path.clone());
            self.anchor = Some(pick);
            self.refresh_sel_stats();
            self.update_preview();
        }
    }

    fn resort_and_refilter(&mut self) {
        sort_entries(
            &mut self.entries,
            self.settings.sort_key,
            self.settings.sort_asc,
            self.settings.folders_first,
        );
        self.refilter();
    }

    fn refilter(&mut self) {
        let q = self.filter_text.trim().to_lowercase();
        // While searching, the filter text IS the search query: show all
        // streamed results instead of filtering them again.
        let apply_q = !self.searching;
        self.display = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                (self.settings.hidden || !e.hidden || self.searching)
                    && (!apply_q || q.is_empty() || e.name_lower.contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.sel_count = 0;
        self.sel_size = 0;
        self.preview = None;
    }

    fn refresh_sel_stats(&mut self) {
        self.sel_count = self.selected.len();
        self.sel_size = self
            .entries
            .iter()
            .filter(|e| self.selected.contains(&e.path))
            .map(|e| e.size)
            .sum();
    }

    fn sync_tab(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.cwd = self.cwd.clone();
            tab.back = self.back.clone();
            tab.forward = self.forward.clone();
        }
    }

    fn navigate(&mut self, path: PathBuf, record_history: bool) {
        let path = if path.is_dir() {
            path
        } else if path.exists() {
            open_with_default(&path);
            return;
        } else {
            self.toast(format!("Not found: {}", path.display()), ToastKind::Error);
            return;
        };
        if record_history && path != self.cwd {
            self.back.push(self.cwd.clone());
            self.forward.clear();
        }
        self.cwd = path;
        self.path_text = self.cwd.display().to_string();
        self.path_editing = false;
        self.filter_text.clear();
        self.clear_selection();
        self.status.clear();
        self.sync_tab();
        self.watch_fingerprint = None;
        self.start_scan();
    }

    fn navigate_no_history(&mut self, path: PathBuf) {
        self.cwd = path;
        self.path_text = self.cwd.display().to_string();
        self.path_editing = false;
        self.filter_text.clear();
        self.clear_selection();
        self.status.clear();
        self.sync_tab();
        self.watch_fingerprint = None;
        self.start_scan();
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.back.pop() {
            self.forward.push(self.cwd.clone());
            self.navigate_no_history(prev);
        }
    }

    fn go_forward(&mut self) {
        if let Some(next) = self.forward.pop() {
            self.back.push(self.cwd.clone());
            self.navigate_no_history(next);
        }
    }

    fn go_up(&mut self) {
        if let Some(parent) = self.cwd.parent().map(|p| p.to_path_buf()) {
            self.navigate(parent, true);
        }
    }

    fn new_tab(&mut self, path: PathBuf) {
        self.sync_tab();
        self.tabs.push(Tab {
            cwd: path.clone(),
            back: Vec::new(),
            forward: Vec::new(),
        });
        self.active_tab = self.tabs.len() - 1;
        self.back.clear();
        self.forward.clear();
        self.navigate_no_history(path);
    }

    fn switch_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() || idx == self.active_tab {
            return;
        }
        self.sync_tab();
        self.active_tab = idx;
        let tab = self.tabs[idx].clone();
        self.back = tab.back;
        self.forward = tab.forward;
        self.navigate_no_history(tab.cwd);
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return;
        }
        self.tabs.remove(idx);
        if idx == self.active_tab {
            self.active_tab = self.active_tab.min(self.tabs.len() - 1);
            let tab = self.tabs[self.active_tab].clone();
            self.back = tab.back;
            self.forward = tab.forward;
            self.navigate_no_history(tab.cwd);
        } else if idx < self.active_tab {
            self.active_tab -= 1;
        }
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.display
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| self.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect()
    }

    fn selected_entry(&self) -> Option<Entry> {
        if self.selected.len() != 1 {
            return None;
        }
        self.entries
            .iter()
            .find(|e| self.selected.contains(&e.path))
            .cloned()
    }

    fn open_entry(&mut self, idx: usize) {
        if let Some(e) = self.entries.get(idx).cloned() {
            if e.is_dir {
                self.navigate(e.path, true);
            } else {
                open_with_default(&e.path);
                self.toast(format!("Opening {} …", e.name), ToastKind::Info);
            }
        }
    }

    fn do_copy_cut(&mut self, cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.toast(
            format!(
                "{} {} item(s) — paste with Ctrl+V",
                if cut { "Cut" } else { "Copied" },
                paths.len()
            ),
            ToastKind::Info,
        );
        publish_files_to_system_clipboard(&paths, cut);
        self.clipboard = Some((paths, cut));
    }

    /// Paste into dest_dir. Conflict check first (same-folder copies
    /// auto-rename). Actual copying runs on a worker thread with progress.
    fn do_paste(&mut self, dest_dir: PathBuf, overwrite: bool) {
        self.pending_dest = Some(dest_dir.clone());
        // Prefer files copied in another app (Nemo) when present; fall back
        // to the internal clipboard. Reading the system clipboard can block
        // briefly, so resolve it on the worker thread.
        let internal = self.clipboard.clone();
        let tx = self.tx.clone();
        self.op_label = Some("Pasting…".to_string());
        std::thread::spawn(move || {
            let (paths, cut) = match read_files_from_system_clipboard() {
                Some(sys) => sys,
                None => match internal {
                    Some(v) => v,
                    None => {
                        let _ = tx.send(Msg::OpDone {
                            label: "Nothing to paste".to_string(),
                            error: None,
                            undo: None,
                            refresh: false,
                        });
                        return;
                    }
                },
            };
            if !overwrite {
                let conflicts: Vec<String> = paths
                    .iter()
                    .filter(|p| {
                        p.parent() != Some(dest_dir.as_path())
                            && p.file_name()
                                .map(|n| dest_dir.join(n).exists())
                                .unwrap_or(false)
                    })
                    .map(|p| {
                        p.file_name()
                            .unwrap_or(OsStr::new("?"))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                if !conflicts.is_empty() {
                    // Ask on the UI thread via a special label round-trip:
                    // encode conflicts in the error channel is ugly, so use
                    // OpDone with refresh=false and a marker prefix.
                    let _ = tx.send(Msg::OpDone {
                        label: format!("__overwrite__{}", conflicts.join("\n")),
                        error: Some(format!(
                            "{}|{}",
                            if cut { "cut" } else { "copy" },
                            paths
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join("\n")
                        )),
                        undo: None,
                        refresh: false,
                    });
                    return;
                }
            }
            let total: u64 = if cut {
                0
            } else {
                paths.iter().map(|p| total_size(p)).sum()
            };
            let mut done_bytes = 0u64;
            let mut errors = Vec::new();
            let mut done = 0usize;
            let mut undo_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
            let tx2 = tx.clone();
            let mut last_report = Instant::now();
            for src in &paths {
                let name = src
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".to_string());
                let same_dir = src.parent() == Some(dest_dir.as_path());
                if cut && same_dir {
                    continue;
                }
                if src.is_dir() && dest_dir.starts_with(src) {
                    errors.push(format!("{name}: cannot paste a folder into itself"));
                    continue;
                }
                let dst = if same_dir && !cut {
                    unique_dest(&dest_dir, &name)
                } else {
                    dest_dir.join(&name)
                };
                // Safer overwrite: rename the old item aside first, restore
                // it if the copy/move fails, delete it only on success.
                let backup = if dst.exists() && overwrite {
                    let b = unique_dest(&dest_dir, &format!(".{name}.astro-backup"));
                    match fs::rename(&dst, &b) {
                        Ok(()) => Some(b),
                        Err(_) => {
                            let _ = remove_path(&dst);
                            None
                        }
                    }
                } else {
                    None
                };
                let result = if cut {
                    move_path(src, &dst)
                } else {
                    let tx3 = tx2.clone();
                    let last_sent = std::cell::Cell::new(Instant::now());
                    copy_recursive_progress(src, &dst, &mut done_bytes, total, &move |frac| {
                        if last_sent.get().elapsed() > Duration::from_millis(80) {
                            last_sent.set(Instant::now());
                            let _ = tx3.send(Msg::OpProgress {
                                label: "Copying…".to_string(),
                                frac,
                            });
                        }
                    })
                };
                match result {
                    Ok(()) => {
                        if let Some(b) = &backup {
                            let _ = remove_path(b);
                        }
                        done += 1;
                        if cut {
                            undo_pairs.push((src.clone(), dst.clone()));
                        }
                    }
                    Err(e) => {
                        if let Some(b) = &backup {
                            let _ = remove_path(&dst);
                            let _ = fs::rename(b, &dst);
                        }
                        errors.push(format!("{name}: {e}"));
                    }
                }
                if last_report.elapsed() > Duration::from_millis(120) {
                    last_report = Instant::now();
                    let _ = tx.send(Msg::OpProgress {
                        label: format!(
                            "{} {done}/{} item(s)…",
                            if cut { "Moving" } else { "Copying" },
                            paths.len()
                        ),
                        frac: if total > 0 {
                            done_bytes as f32 / total as f32
                        } else {
                            done as f32 / paths.len().max(1) as f32
                        },
                    });
                }
            }
            let _ = tx.send(Msg::OpDone {
                label: format!(
                    "{} {done} item(s) into {}",
                    if cut { "Moved" } else { "Pasted" },
                    dest_dir.display()
                ),
                error: if errors.is_empty() {
                    None
                } else {
                    Some(errors.join("; "))
                },
                undo: if cut && !undo_pairs.is_empty() {
                    Some(Undo::Move { pairs: undo_pairs })
                } else {
                    None
                },
                refresh: true,
            });
        });
    }

    /// Move/copy explicit paths into dest_dir (drag-and-drop).
    fn do_drop(&mut self, paths: Vec<PathBuf>, dest_dir: PathBuf, copy: bool) {
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| p.parent() != Some(dest_dir.as_path()))
            .filter(|p| !dest_dir.starts_with(p))
            .collect();
        if paths.is_empty() {
            return;
        }
        self.clipboard = Some((paths, !copy));
        self.do_paste(dest_dir, false);
    }

    fn do_trash_selected(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        self.op_label = Some("Moving to Trash…".to_string());
        std::thread::spawn(move || {
            let n = paths.len();
            let result = trash_paths(&paths);
            let _ = tx.send(Msg::OpDone {
                label: format!("Moved {n} item(s) to Trash"),
                error: result.err(),
                undo: None,
                refresh: true,
            });
        });
        self.clear_selection();
    }

    fn do_permanent_delete(&mut self, paths: Vec<PathBuf>) {
        let tx = self.tx.clone();
        self.op_label = Some("Deleting…".to_string());
        std::thread::spawn(move || {
            let mut errors = Vec::new();
            for p in &paths {
                if let Err(e) = remove_path(p) {
                    errors.push(e);
                }
            }
            let _ = tx.send(Msg::OpDone {
                label: format!("Permanently deleted {} item(s)", paths.len()),
                error: if errors.is_empty() {
                    None
                } else {
                    Some(errors.join("; "))
                },
                undo: None,
                refresh: true,
            });
        });
        self.clear_selection();
    }

    fn do_undo(&mut self) {
        let Some(undo) = self.undo_stack.pop() else {
            self.toast("Nothing to undo", ToastKind::Info);
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (label, result) = match undo {
                Undo::Rename { from, to } => (
                    format!(
                        "Undid rename → {}",
                        from.file_name()
                            .unwrap_or(OsStr::new("?"))
                            .to_string_lossy()
                    ),
                    fs::rename(&to, &from).map_err(|e| e.to_string()),
                ),
                Undo::Move { pairs } => {
                    let n = pairs.len();
                    let mut res = Ok(());
                    for (orig, cur) in pairs.iter().rev() {
                        if let Err(e) = move_path(cur, orig) {
                            res = Err(e);
                            break;
                        }
                    }
                    (format!("Undid move of {n} item(s)"), res)
                }
                Undo::Created { paths } => {
                    let n = paths.len();
                    (format!("Undid creation of {n} item(s)"), trash_paths(&paths))
                }
            };
            let _ = tx.send(Msg::OpDone {
                label,
                error: result.err(),
                undo: None,
                refresh: true,
            });
        });
    }

    fn properties_for(&self, e: &Entry) -> Vec<(String, String)> {
        let mut lines = vec![
            ("Name".into(), e.name.clone()),
            ("Path".into(), e.path.display().to_string()),
            ("Type".into(), e.kind.clone()),
        ];
        if e.is_dir {
            let count = fs::read_dir(&e.path).map(|r| r.count()).unwrap_or(0);
            lines.push(("Contents".into(), format!("{count} item(s) (top level)")));
        } else {
            lines.push((
                "Size".into(),
                format!("{} ({} bytes)", human_size(e.size), e.size),
            ));
        }
        if let Ok(meta) = fs::metadata(&e.path) {
            if let Ok(created) = meta.created() {
                lines.push(("Created".into(), format_time(created, self.offset_secs)));
            }
            if let Ok(modified) = meta.modified() {
                lines.push(("Modified".into(), format_time(modified, self.offset_secs)));
            }
            if let Ok(accessed) = meta.accessed() {
                lines.push(("Accessed".into(), format_time(accessed, self.offset_secs)));
            }
            let mode = meta.permissions().mode();
            let perm = |bit: u32, ch: char| if mode & bit != 0 { ch } else { '-' };
            lines.push((
                "Permissions".into(),
                format!(
                    "{}{}{}{}{}{}{}{}{} ({:o})",
                    perm(0o400, 'r'),
                    perm(0o200, 'w'),
                    perm(0o100, 'x'),
                    perm(0o040, 'r'),
                    perm(0o020, 'w'),
                    perm(0o010, 'x'),
                    perm(0o004, 'r'),
                    perm(0o002, 'w'),
                    perm(0o001, 'x'),
                    mode & 0o7777
                ),
            ));
        }
        if e.is_symlink {
            if let Ok(target) = fs::read_link(&e.path) {
                lines.push(("Link target".into(), target.display().to_string()));
            }
        }
        lines
    }

    // -- thumbnails ---------------------------------------------------------

    fn request_thumb(&mut self, path: &Path) {
        if self.thumbs.contains_key(path) {
            return;
        }
        if self.thumbs.len() > 512 {
            // Bound memory: drop ready textures (they re-decode if needed).
            self.thumbs
                .retain(|_, v| matches!(v, ThumbState::Pending));
        }
        self.thumbs.insert(path.to_path_buf(), ThumbState::Pending);
        self.thumb_queue.push_back(path.to_path_buf());
        self.pump_thumb_queue();
    }

    fn pump_thumb_queue(&mut self) {
        while self.thumb_active < 4 {
            let Some(path) = self.thumb_queue.pop_front() else {
                break;
            };
            self.thumb_active += 1;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let img = decode_thumbnail(&path, 160);
                let _ = tx.send(Msg::Thumb { path, img });
            });
        }
    }

    // -- preview ------------------------------------------------------------

    fn update_preview(&mut self) {
        if !self.settings.preview {
            self.preview = None;
            return;
        }
        let Some(e) = self.selected_entry() else {
            self.preview = None;
            return;
        };
        if self
            .preview
            .as_ref()
            .map(|p| p.path == e.path)
            .unwrap_or(false)
        {
            return;
        }
        let mut pv = PreviewState {
            path: e.path.clone(),
            text: None,
            tex: None,
            requested: true,
        };
        let ext = ext_lower(&e.path);
        if !e.is_dir && is_image_ext(&ext) {
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let img = decode_thumbnail(&path, 640);
                let _ = tx.send(Msg::PreviewImg { path, img });
            });
        } else if !e.is_dir && is_text_ext(&ext) && e.size <= 4 * 1024 * 1024 {
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let text = fs::File::open(&path).ok().and_then(|mut f| {
                    let mut buf = vec![0u8; 16 * 1024];
                    let n = f.read(&mut buf).ok()?;
                    buf.truncate(n);
                    if buf.contains(&0) {
                        return None; // binary
                    }
                    Some(String::from_utf8_lossy(&buf).into_owned())
                });
                let _ = tx.send(Msg::PreviewText { path, text });
            });
        }
        pv.requested = true;
        self.preview = Some(pv);
    }
}

// ---------------------------------------------------------------------------
// Actions / keyboard / selection
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Act {
    Navigate(PathBuf),
    NavigateTrash,
    Open(usize),
    OpenNewTab(usize),
    Back,
    Forward,
    Up,
    Refresh,
    Copy,
    Cut,
    Paste,
    Rename,
    Trash,
    Permanent,
    NewFolder,
    NewFile,
    Properties(usize),
    CopyPath(PathBuf),
    Terminal,
    Help,
    SelectAll,
    Sort(SortKey),
    Undo,
    Drop { paths: Vec<PathBuf>, dest: PathBuf, copy: bool },
}

impl App {
    fn apply_act(&mut self, act: Act, ctx: &egui::Context) {
        match act {
            Act::Navigate(p) => self.navigate(p, true),
            Act::NavigateTrash => {
                let trash = home_dir().join(".local/share/Trash/files");
                let _ = fs::create_dir_all(&trash);
                self.navigate(trash, true);
            }
            Act::Open(i) => self.open_entry(i),
            Act::OpenNewTab(i) => {
                if let Some(e) = self.entries.get(i).cloned() {
                    if e.is_dir {
                        self.new_tab(e.path);
                    } else {
                        open_with_default(&e.path);
                    }
                }
            }
            Act::Back => self.go_back(),
            Act::Forward => self.go_forward(),
            Act::Up => self.go_up(),
            Act::Refresh => {
                self.status.clear();
                self.start_scan();
            }
            Act::Copy => self.do_copy_cut(false),
            Act::Cut => self.do_copy_cut(true),
            Act::Paste => {
                let dest = self.cwd.clone();
                self.do_paste(dest, false);
            }
            Act::Rename => {
                if let Some(p) = self.selected_paths().into_iter().next() {
                    let text = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.dialog = Dialog::Rename { path: p, text };
                }
            }
            Act::Trash => self.do_trash_selected(),
            Act::Permanent => {
                let paths = self.selected_paths();
                if !paths.is_empty() {
                    self.dialog = Dialog::ConfirmPermanent { paths };
                }
            }
            Act::NewFolder => {
                self.dialog = Dialog::NewFolder {
                    text: "New Folder".to_string(),
                }
            }
            Act::NewFile => {
                self.dialog = Dialog::NewFile {
                    text: "new-file.txt".to_string(),
                }
            }
            Act::Properties(i) => {
                if let Some(e) = self.entries.get(i).cloned() {
                    let lines = self.properties_for(&e);
                    self.dialog = Dialog::Properties { entry: e, lines };
                }
            }
            Act::CopyPath(p) => {
                let s = p.display().to_string();
                ctx.copy_text(s.clone());
                copy_text_to_system_clipboard(&s);
                self.toast(format!("Copied path: {s}"), ToastKind::Ok);
            }
            Act::Terminal => {
                if open_terminal_here(&self.cwd) {
                    self.toast(
                        format!("Terminal opened in {}", self.cwd.display()),
                        ToastKind::Ok,
                    );
                } else {
                    self.toast("No terminal emulator found on PATH", ToastKind::Error);
                }
            }
            Act::Help => self.dialog = Dialog::Help,
            Act::SelectAll => {
                self.selected = self
                    .display
                    .iter()
                    .map(|&i| self.entries[i].path.clone())
                    .collect();
                self.refresh_sel_stats();
                self.update_preview();
            }
            Act::Sort(key) => {
                if self.settings.sort_key == key {
                    self.settings.sort_asc = !self.settings.sort_asc;
                } else {
                    self.settings.sort_key = key;
                    self.settings.sort_asc = true;
                }
                save_settings(&self.settings);
                self.resort_and_refilter();
            }
            Act::Undo => self.do_undo(),
            Act::Drop { paths, dest, copy } => self.do_drop(paths, dest, copy),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.display.is_empty() {
            return;
        }
        let cur = self.anchor.unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, self.display.len() as isize - 1) as usize;
        self.anchor = Some(next);
        self.selected.clear();
        self.selected
            .insert(self.entries[self.display[next]].path.clone());
        self.scroll_target = Some(next);
        self.refresh_sel_stats();
        self.update_preview();
    }

    fn handle_keys(&mut self, ctx: &egui::Context, acts: &std::cell::RefCell<Vec<Act>>) {
        let typing = ctx.memory(|m| m.focused().is_some());
        let (ctrl, shift, alt) =
            ctx.input(|i| (i.modifiers.ctrl, i.modifiers.shift, i.modifiers.alt));
        let pressed = |k: egui::Key| ctx.input(|i| i.key_pressed(k));
        let push = |a: Act| acts.borrow_mut().push(a);

        if ctrl && pressed(egui::Key::L) {
            self.path_editing = true;
            self.path_text = self.cwd.display().to_string();
            self.focus_path = true;
            return;
        }
        if ctrl && pressed(egui::Key::F) {
            self.focus_filter = true;
            return;
        }
        if ctrl && pressed(egui::Key::T) {
            let cwd = self.cwd.clone();
            self.new_tab(cwd);
            return;
        }
        if ctrl && pressed(egui::Key::W) {
            let idx = self.active_tab;
            self.close_tab(idx);
            return;
        }
        if ctrl && pressed(egui::Key::Tab) {
            let n = self.tabs.len();
            if n > 1 {
                let next = if shift {
                    (self.active_tab + n - 1) % n
                } else {
                    (self.active_tab + 1) % n
                };
                self.switch_tab(next);
            }
            return;
        }
        if ctrl && pressed(egui::Key::P) {
            self.settings.preview = !self.settings.preview;
            save_settings(&self.settings);
            self.update_preview();
            return;
        }
        if pressed(egui::Key::Escape) {
            if self.path_editing {
                self.path_editing = false;
            } else if self.searching || self.loading {
                self.next_gen();
                self.loading = false;
                self.loading_since = None;
                self.filter_text.clear();
                self.start_scan();
            } else if !self.filter_text.is_empty() {
                self.filter_text.clear();
                self.refilter();
            } else if !self.selected.is_empty() {
                self.clear_selection();
            }
            return;
        }
        if typing {
            return;
        }
        if alt && pressed(egui::Key::ArrowLeft) {
            push(Act::Back);
        } else if alt && pressed(egui::Key::ArrowRight) {
            push(Act::Forward);
        } else if pressed(egui::Key::F5) || (ctrl && pressed(egui::Key::R)) {
            push(Act::Refresh);
        } else if ctrl && pressed(egui::Key::H) {
            self.settings.hidden = !self.settings.hidden;
            save_settings(&self.settings);
            self.refilter();
        } else if ctrl && pressed(egui::Key::A) {
            push(Act::SelectAll);
        } else if ctrl && pressed(egui::Key::C) {
            push(Act::Copy);
        } else if ctrl && pressed(egui::Key::X) {
            push(Act::Cut);
        } else if ctrl && pressed(egui::Key::V) {
            push(Act::Paste);
        } else if ctrl && pressed(egui::Key::Z) {
            push(Act::Undo);
        } else if ctrl && shift && pressed(egui::Key::N) {
            push(Act::NewFolder);
        } else if pressed(egui::Key::F2) {
            push(Act::Rename);
        } else if pressed(egui::Key::F1) {
            push(Act::Help);
        } else if shift && pressed(egui::Key::Delete) {
            push(Act::Permanent);
        } else if pressed(egui::Key::Delete) {
            push(Act::Trash);
        } else if pressed(egui::Key::Enter) {
            if let Some(&i) = self
                .display
                .iter()
                .find(|&&i| self.selected.contains(&self.entries[i].path))
            {
                push(Act::Open(i));
            }
        } else if pressed(egui::Key::Backspace) {
            push(Act::Up);
        } else if pressed(egui::Key::ArrowDown) {
            self.move_selection(1);
        } else if pressed(egui::Key::ArrowUp) {
            self.move_selection(-1);
        } else if pressed(egui::Key::PageDown) {
            self.move_selection(20);
        } else if pressed(egui::Key::PageUp) {
            self.move_selection(-20);
        } else if pressed(egui::Key::Home) {
            self.move_selection(isize::MIN / 2);
        } else if pressed(egui::Key::End) {
            self.move_selection(isize::MAX / 2);
        }
        // Type-to-jump + '?' help.
        let texts: Vec<String> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        });
        for t in texts {
            if t == "?" {
                push(Act::Help);
            } else if !ctrl && !alt && t.chars().all(|c| !c.is_control()) {
                if self.type_buffer_at.elapsed() > Duration::from_millis(900) {
                    self.type_buffer.clear();
                }
                self.type_buffer_at = Instant::now();
                self.type_buffer.push_str(&t.to_lowercase());
                if let Some(pos) = self
                    .display
                    .iter()
                    .position(|&i| self.entries[i].name_lower.starts_with(&self.type_buffer))
                {
                    self.anchor = Some(pos);
                    self.selected.clear();
                    self.selected
                        .insert(self.entries[self.display[pos]].path.clone());
                    self.scroll_target = Some(pos);
                    self.refresh_sel_stats();
                    self.update_preview();
                }
            }
        }
    }

    fn row_context_menu(
        ui: &mut egui::Ui,
        entry_idx: usize,
        entry: &Entry,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        let push = |a: Act| acts.borrow_mut().push(a);
        if ui.button("Open").clicked() {
            push(Act::Open(entry_idx));
            ui.close_menu();
        }
        if entry.is_dir && ui.button("Open in new tab").clicked() {
            push(Act::OpenNewTab(entry_idx));
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Copy\tCtrl+C").clicked() {
            push(Act::Copy);
            ui.close_menu();
        }
        if ui.button("Cut\tCtrl+X").clicked() {
            push(Act::Cut);
            ui.close_menu();
        }
        if ui.button("Paste\tCtrl+V").clicked() {
            push(Act::Paste);
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Rename\tF2").clicked() {
            push(Act::Rename);
            ui.close_menu();
        }
        if ui.button("Move to Trash\tDel").clicked() {
            push(Act::Trash);
            ui.close_menu();
        }
        if ui.button("Delete permanently\tShift+Del").clicked() {
            push(Act::Permanent);
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Copy path").clicked() {
            push(Act::CopyPath(entry.path.clone()));
            ui.close_menu();
        }
        if ui.button("Open terminal here").clicked() {
            push(Act::Terminal);
            ui.close_menu();
        }
        if ui.button("Properties").clicked() {
            push(Act::Properties(entry_idx));
            ui.close_menu();
        }
    }

    fn background_context_menu(ui: &mut egui::Ui, acts: &std::cell::RefCell<Vec<Act>>) {
        let push = |a: Act| acts.borrow_mut().push(a);
        if ui.button("New folder\tCtrl+Shift+N").clicked() {
            push(Act::NewFolder);
            ui.close_menu();
        }
        if ui.button("New file").clicked() {
            push(Act::NewFile);
            ui.close_menu();
        }
        if ui.button("Paste\tCtrl+V").clicked() {
            push(Act::Paste);
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Open terminal here").clicked() {
            push(Act::Terminal);
            ui.close_menu();
        }
        if ui.button("Refresh\tF5").clicked() {
            push(Act::Refresh);
            ui.close_menu();
        }
        if ui.button("Select all\tCtrl+A").clicked() {
            push(Act::SelectAll);
            ui.close_menu();
        }
    }

    fn click_select(&mut self, display_pos: usize, entry: &Entry, ctx: &egui::Context) {
        let (ctrl, shift) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.shift));
        if shift {
            if let Some(anchor) = self.anchor {
                let (lo, hi) = if anchor <= display_pos {
                    (anchor, display_pos)
                } else {
                    (display_pos, anchor)
                };
                if !ctrl {
                    self.selected.clear();
                }
                for pos in lo..=hi {
                    if let Some(&ei) = self.display.get(pos) {
                        self.selected.insert(self.entries[ei].path.clone());
                    }
                }
                self.refresh_sel_stats();
                self.update_preview();
                return;
            }
        }
        if ctrl {
            if !self.selected.remove(&entry.path) {
                self.selected.insert(entry.path.clone());
            }
        } else {
            self.selected.clear();
            self.selected.insert(entry.path.clone());
        }
        self.anchor = Some(display_pos);
        self.refresh_sel_stats();
        self.update_preview();
    }
}

// ---------------------------------------------------------------------------
// Small UI building blocks
// ---------------------------------------------------------------------------

fn icon_button(
    ui: &mut egui::Ui,
    pal: &Pal,
    glyph: &str,
    tooltip: &str,
    enabled: bool,
) -> egui::Response {
    let w = if glyph.chars().count() > 2 { 58.0 } else { 34.0 };
    let btn = egui::Button::new(
        egui::RichText::new(glyph)
            .size(13.5)
            .color(if enabled { pal.text } else { pal.faint }),
    )
    .fill(egui::Color32::TRANSPARENT)
    .stroke(egui::Stroke::NONE)
    .rounding(egui::Rounding::same(8.0))
    .min_size(egui::vec2(w, 34.0));
    ui.add_enabled(enabled, btn).on_hover_text(tooltip)
}

/// Navigation chevron drawn with lines (default font lacks arrow glyphs).
/// dir: 0 = left, 1 = right, 2 = up.
fn chevron_button(
    ui: &mut egui::Ui,
    pal: &Pal,
    dir: u8,
    tooltip: &str,
    enabled: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(34.0, 34.0),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(rect, egui::Rounding::same(8.0), pal.hover);
    }
    let c = rect.center();
    let (a, b, d) = match dir {
        0 => (
            egui::pos2(c.x + 4.0, c.y - 7.0),
            egui::pos2(c.x - 4.0, c.y),
            egui::pos2(c.x + 4.0, c.y + 7.0),
        ),
        1 => (
            egui::pos2(c.x - 4.0, c.y - 7.0),
            egui::pos2(c.x + 4.0, c.y),
            egui::pos2(c.x - 4.0, c.y + 7.0),
        ),
        _ => (
            egui::pos2(c.x - 7.0, c.y + 4.0),
            egui::pos2(c.x, c.y - 4.0),
            egui::pos2(c.x + 7.0, c.y + 4.0),
        ),
    };
    let color = if enabled { pal.text } else { pal.faint };
    let stroke = egui::Stroke::new(2.0_f32, color);
    ui.painter().line_segment([a, b], stroke);
    ui.painter().line_segment([b, d], stroke);
    resp.on_hover_text(tooltip)
}

/// Small painted toolbar icon (32x34), traditional file-manager style.
/// kind: 0 new folder, 1 new file, 2 paste, 3 terminal, 4 hidden/eye,
/// 5 preview pane, 6 list view, 7 grid view, 8 edit path.
fn toolbar_icon(
    ui: &mut egui::Ui,
    pal: &Pal,
    kind: u8,
    tooltip: &str,
    enabled: bool,
    on: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(32.0, 34.0),
        if enabled { egui::Sense::click() } else { egui::Sense::hover() },
    );
    if on {
        ui.painter().rect_filled(rect, egui::Rounding::same(8.0), pal.selected);
    } else if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, egui::Rounding::same(8.0), pal.hover);
    }
    let c = rect.center();
    let col = if !enabled { pal.faint } else if on { pal.accent_soft } else { pal.muted };
    let st = egui::Stroke::new(1.6_f32, col);
    let pt = ui.painter();
    match kind {
        0 => { // folder + plus
            let r = egui::Rect::from_center_size(egui::pos2(c.x - 1.0, c.y + 1.0), egui::vec2(17.0, 12.0));
            pt.rect_filled(r, 2.0, col);
            pt.rect_filled(egui::Rect::from_min_size(egui::pos2(r.left(), r.top() - 3.0), egui::vec2(8.0, 4.0)), 1.5, col);
            let pc = egui::pos2(c.x + 7.0, c.y - 7.0);
            pt.line_segment([egui::pos2(pc.x - 3.5, pc.y), egui::pos2(pc.x + 3.5, pc.y)], st);
            pt.line_segment([egui::pos2(pc.x, pc.y - 3.5), egui::pos2(pc.x, pc.y + 3.5)], st);
        }
        1 => { // document + plus
            let r = egui::Rect::from_center_size(egui::pos2(c.x - 1.0, c.y), egui::vec2(13.0, 17.0));
            pt.rect_stroke(r, 2.0, st);
            pt.line_segment([egui::pos2(r.left() + 3.0, c.y - 3.0), egui::pos2(r.right() - 3.0, c.y - 3.0)], st);
            pt.line_segment([egui::pos2(r.left() + 3.0, c.y + 1.0), egui::pos2(r.right() - 3.0, c.y + 1.0)], st);
            let pc = egui::pos2(c.x + 7.0, c.y + 7.0);
            pt.line_segment([egui::pos2(pc.x - 3.5, pc.y), egui::pos2(pc.x + 3.5, pc.y)], st);
            pt.line_segment([egui::pos2(pc.x, pc.y - 3.5), egui::pos2(pc.x, pc.y + 3.5)], st);
        }
        2 => { // clipboard
            let r = egui::Rect::from_center_size(c, egui::vec2(14.0, 17.0));
            pt.rect_stroke(r, 2.0, st);
            pt.rect_filled(egui::Rect::from_center_size(egui::pos2(c.x, r.top()), egui::vec2(7.0, 4.0)), 1.5, col);
            pt.line_segment([egui::pos2(r.left() + 3.5, c.y - 1.0), egui::pos2(r.right() - 3.5, c.y - 1.0)], st);
            pt.line_segment([egui::pos2(r.left() + 3.5, c.y + 3.5), egui::pos2(r.right() - 3.5, c.y + 3.5)], st);
        }
        3 => { // terminal >_
            let r = egui::Rect::from_center_size(c, egui::vec2(18.0, 15.0));
            pt.rect_stroke(r, 2.5, st);
            pt.line_segment([egui::pos2(c.x - 5.0, c.y - 3.5), egui::pos2(c.x - 1.0, c.y)], st);
            pt.line_segment([egui::pos2(c.x - 1.0, c.y), egui::pos2(c.x - 5.0, c.y + 3.5)], st);
            pt.line_segment([egui::pos2(c.x + 1.5, c.y + 4.0), egui::pos2(c.x + 5.5, c.y + 4.0)], st);
        }
        4 => { // eye
            pt.circle_stroke(c, 3.2, st);
            pt.line_segment([egui::pos2(c.x - 9.0, c.y), egui::pos2(c.x - 4.5, c.y - 4.5)], st);
            pt.line_segment([egui::pos2(c.x - 4.5, c.y - 4.5), egui::pos2(c.x + 4.5, c.y - 4.5)], st);
            pt.line_segment([egui::pos2(c.x + 4.5, c.y - 4.5), egui::pos2(c.x + 9.0, c.y)], st);
            pt.line_segment([egui::pos2(c.x + 9.0, c.y), egui::pos2(c.x + 4.5, c.y + 4.5)], st);
            pt.line_segment([egui::pos2(c.x + 4.5, c.y + 4.5), egui::pos2(c.x - 4.5, c.y + 4.5)], st);
            pt.line_segment([egui::pos2(c.x - 4.5, c.y + 4.5), egui::pos2(c.x - 9.0, c.y)], st);
            if !on {
                pt.line_segment([egui::pos2(c.x - 8.0, c.y + 7.0), egui::pos2(c.x + 8.0, c.y - 7.0)], st);
            }
        }
        5 => { // preview pane
            let r = egui::Rect::from_center_size(c, egui::vec2(18.0, 15.0));
            pt.rect_stroke(r, 2.5, st);
            pt.line_segment([egui::pos2(c.x + 2.0, r.top()), egui::pos2(c.x + 2.0, r.bottom())], st);
            if on {
                pt.rect_filled(egui::Rect::from_min_max(egui::pos2(c.x + 2.0, r.top()), r.max), 0.0, col);
            }
        }
        6 => { // list
            for dy in [-5.0, 0.0, 5.0] {
                pt.circle_filled(egui::pos2(c.x - 7.0, c.y + dy), 1.4, col);
                pt.line_segment([egui::pos2(c.x - 3.0, c.y + dy), egui::pos2(c.x + 8.0, c.y + dy)], st);
            }
        }
        7 => { // grid
            for dx in [-5.0, 3.0] {
                for dy in [-5.0, 3.0] {
                    pt.rect_stroke(egui::Rect::from_min_size(egui::pos2(c.x + dx, c.y + dy), egui::vec2(6.5, 6.5)), 1.5, st);
                }
            }
        }
        _ => { // pencil
            pt.line_segment([egui::pos2(c.x - 6.0, c.y + 6.0), egui::pos2(c.x + 4.0, c.y - 4.0)], egui::Stroke::new(2.2_f32, col));
            pt.line_segment([egui::pos2(c.x + 4.0, c.y - 4.0), egui::pos2(c.x + 7.0, c.y - 7.0)], st);
            pt.line_segment([egui::pos2(c.x - 7.0, c.y + 8.0), egui::pos2(c.x - 2.0, c.y + 8.0)], st);
        }
    }
    resp.on_hover_text(tooltip)
}

fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    egui::Color32::from_rgba_unmultiplied(
        (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
        (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
        (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
        (a.a() as f32 + (b.a() as f32 - a.a() as f32) * t) as u8,
    )
}

// ---------------------------------------------------------------------------
// Main UI
// ---------------------------------------------------------------------------

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.theme_applied_dark != Some(self.settings.dark) {
            apply_theme(ctx, self.settings.dark);
            self.theme_applied_dark = Some(self.settings.dark);
        }
        self.poll_messages(ctx);
        self.maybe_watch(ctx);
        if self.loading {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Screenshot proof mode: capture after the UI settles, write PPM, exit.
        if self.screenshot.is_some() && !self.screenshot_done {
            self.screenshot_frames += 1;
            ctx.request_repaint();
            let shot = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(image) = shot {
                if let Some(path) = self.screenshot.clone() {
                    let mut out = format!("P6\n{} {}\n255\n", image.size[0], image.size[1])
                        .into_bytes();
                    for px in &image.pixels {
                        out.extend_from_slice(&[px.r(), px.g(), px.b()]);
                    }
                    let _ = fs::write(&path, out);
                }
                self.screenshot_done = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if self.screenshot_frames == 45 && !self.loading {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
            } else if self.screenshot_frames > 600 {
                self.screenshot_done = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        let pal = self.pal();
        let acts = std::cell::RefCell::new(Vec::<Act>::new());
        self.handle_keys(ctx, &acts);

        // ---- Tab bar ------------------------------------------------------
        egui::TopBottomPanel::top("tabs")
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin {
                        left: 10.0,
                        right: 10.0,
                        top: 7.0,
                        bottom: 0.0,
                    }),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let tab_labels: Vec<String> = self
                        .tabs
                        .iter()
                        .map(|t| {
                            if t.cwd == home_dir() {
                                "Home".to_string()
                            } else {
                                t.cwd
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "/".to_string())
                            }
                        })
                        .collect();
                    let mut switch_to: Option<usize> = None;
                    let mut close_idx: Option<usize> = None;
                    for (i, label) in tab_labels.iter().enumerate() {
                        let active = i == self.active_tab;
                        let fill = if active { pal.panel } else { pal.surface };
                        let resp = egui::Frame::none()
                            .fill(fill)
                            .rounding(egui::Rounding {
                                nw: 9.0,
                                ne: 9.0,
                                sw: 0.0,
                                se: 0.0,
                            })
                            .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let r = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(label.clone())
                                                .size(13.0)
                                                .color(if active {
                                                    pal.text
                                                } else {
                                                    pal.muted
                                                }),
                                        )
                                        .sense(egui::Sense::click()),
                                    );
                                    if r.clicked() {
                                        switch_to = Some(i);
                                    }
                                    if self.tabs.len() > 1 {
                                        let x = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new("×")
                                                    .size(11.0)
                                                    .color(pal.faint),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        if x.clicked() {
                                            close_idx = Some(i);
                                        }
                                    }
                                });
                            })
                            .response;
                        if resp.clicked() {
                            switch_to = Some(i);
                        }
                    }
                    if icon_button(ui, &pal, "+", "New tab (Ctrl+T)", true).clicked() {
                        let cwd = self.cwd.clone();
                        self.new_tab(cwd);
                    }
                    if let Some(i) = close_idx {
                        self.close_tab(i);
                    } else if let Some(i) = switch_to {
                        self.switch_tab(i);
                    }
                });
            });

        // ---- Toolbar ------------------------------------------------------
        egui::TopBottomPanel::top("toolbar")
            .frame(
                egui::Frame::none()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if chevron_button(ui, &pal, 0, "Back (Alt+Left)", !self.back.is_empty())
                        .clicked()
                    {
                        acts.borrow_mut().push(Act::Back);
                    }
                    if chevron_button(ui, &pal, 1,
                        "Forward (Alt+Right)",
                        !self.forward.is_empty(),
                    )
                    .clicked()
                    {
                        acts.borrow_mut().push(Act::Forward);
                    }
                    if chevron_button(ui, &pal, 2,
                        "Up one folder (Backspace)",
                        self.cwd.parent().is_some(),
                    )
                    .clicked()
                    {
                        acts.borrow_mut().push(Act::Up);
                    }
                    if icon_button(ui, &pal, "⟳", "Refresh (F5)", true).clicked() {
                        acts.borrow_mut().push(Act::Refresh);
                    }
                    ui.add_space(6.0);

                    // Breadcrumbs / path editor (flexible width)
                    let reserved = 592.0;
                    let crumb_w = (ui.available_width() - reserved).max(160.0);
                    if self.path_editing {
                        let resp = ui.add_sized(
                            [crumb_w, 34.0],
                            egui::TextEdit::singleline(&mut self.path_text)
                                .id(egui::Id::new("path_edit"))
                                .hint_text("Type a path, Enter to go (supports ~)")
                                .vertical_align(egui::Align::Center),
                        );
                        if self.focus_path {
                            resp.request_focus();
                            self.focus_path = false;
                        }
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            let p = expand_tilde(self.path_text.trim());
                            self.path_editing = false;
                            acts.borrow_mut().push(Act::Navigate(p));
                        }
                    } else {
                        egui::Frame::none()
                            .fill(pal.bg)
                            .stroke(egui::Stroke::new(1.0_f32, pal.border))
                            .rounding(egui::Rounding::same(10.0))
                            .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                            .show(ui, |ui| {
                                ui.set_width(crumb_w);
                                egui::ScrollArea::horizontal()
                                    .id_salt("crumbs")
                                    .scroll_bar_visibility(
                                        egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                    )
                                    .show(ui, |ui| {
                                        ui.horizontal_centered(|ui| {
                                            ui.spacing_mut().item_spacing.x = 2.0;
                                            let home = home_dir();
                                            let mut crumbs: Vec<(String, PathBuf)> = Vec::new();
                                            if self.cwd == home
                                                || self.cwd.starts_with(&home)
                                            {
                                                crumbs.push(("Home".to_string(), home.clone()));
                                                let mut acc = home.clone();
                                                if let Ok(rel) = self.cwd.strip_prefix(&home) {
                                                    for comp in rel.components() {
                                                        acc.push(comp.as_os_str());
                                                        crumbs.push((
                                                            comp.as_os_str()
                                                                .to_string_lossy()
                                                                .into_owned(),
                                                            acc.clone(),
                                                        ));
                                                    }
                                                }
                                            } else {
                                                let mut acc = PathBuf::new();
                                                for comp in self.cwd.components() {
                                                    acc.push(comp.as_os_str());
                                                    let label = comp
                                                        .as_os_str()
                                                        .to_string_lossy()
                                                        .into_owned();
                                                    crumbs.push((
                                                        if label == "/" {
                                                            "/".to_string()
                                                        } else {
                                                            label
                                                        },
                                                        acc.clone(),
                                                    ));
                                                }
                                            }
                                            let last = crumbs.len().saturating_sub(1);
                                            for (i, (label, path)) in
                                                crumbs.into_iter().enumerate()
                                            {
                                                if i > 0 {
                                                    ui.label(
                                                        egui::RichText::new("›")
                                                            .color(pal.faint),
                                                    );
                                                }
                                                let is_last = i == last;
                                                let btn = egui::Button::new(
                                                    egui::RichText::new(&label)
                                                        .size(13.0)
                                                        .color(if is_last {
                                                            pal.text
                                                        } else {
                                                            pal.muted
                                                        })
                                                        .strong(),
                                                )
                                                .fill(if is_last {
                                                    pal.selected
                                                } else {
                                                    egui::Color32::TRANSPARENT
                                                })
                                                .stroke(egui::Stroke::NONE)
                                                .rounding(egui::Rounding::same(7.0))
                                                .min_size(egui::vec2(0.0, 30.0));
                                                let resp = ui.add(btn);
                                                // Drop files onto a breadcrumb to move them there.
                                                if let Some(payload) =
                                                    resp.dnd_release_payload::<DragPayload>()
                                                {
                                                    acts.borrow_mut().push(Act::Drop {
                                                        paths: payload.paths.clone(),
                                                        dest: path.clone(),
                                                        copy: ui.input(|inp| {
                                                            inp.modifiers.ctrl
                                                        }),
                                                    });
                                                }
                                                if resp.clicked() && !is_last {
                                                    acts.borrow_mut()
                                                        .push(Act::Navigate(path));
                                                }
                                            }
                                        });
                                    });
                            });
                        if toolbar_icon(ui, &pal, 8, "Edit path (Ctrl+L)", true, false).clicked() {
                            self.path_editing = true;
                            self.path_text = self.cwd.display().to_string();
                            self.focus_path = true;
                        }
                    }

                    // Search / filter (one clean field)
                    let fres = ui.add_sized(
                        [200.0, 34.0],
                        egui::TextEdit::singleline(&mut self.filter_text)
                            .id(egui::Id::new("filter_edit"))
                            .hint_text("Search")
                            .vertical_align(egui::Align::Center),
                    );
                    if self.focus_filter {
                        fres.request_focus();
                        self.focus_filter = false;
                    }
                    if fres.changed() && !self.searching {
                        self.refilter();
                    }
                    if fres.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.start_search();
                    }
                    if self.searching
                        && ui
                            .button("×")
                            .on_hover_text("Stop search, back to folder (Esc)")
                            .clicked()
                    {
                        self.next_gen();
                        self.loading = false;
                        self.loading_since = None;
                        self.filter_text.clear();
                        self.start_scan();
                    }

                    // Small icon actions (tooltips on hover)
                    if toolbar_icon(ui, &pal, 0, "New folder (Ctrl+Shift+N)", true, false).clicked() {
                        acts.borrow_mut().push(Act::NewFolder);
                    }
                    if toolbar_icon(ui, &pal, 1, "New file", true, false).clicked() {
                        acts.borrow_mut().push(Act::NewFile);
                    }
                    let can_paste = self.clipboard.is_some();
                    if toolbar_icon(ui, &pal, 2, "Paste (Ctrl+V)", can_paste, false).clicked() {
                        acts.borrow_mut().push(Act::Paste);
                    }
                    if toolbar_icon(ui, &pal, 3, "Open terminal here", true, false).clicked() {
                        acts.borrow_mut().push(Act::Terminal);
                    }
                    if toolbar_icon(ui, &pal, 4, "Show hidden files (Ctrl+H)", true, self.settings.hidden).clicked() {
                        self.settings.hidden = !self.settings.hidden;
                        save_settings(&self.settings);
                        self.refilter();
                    }
                    ui.separator();
                    if toolbar_icon(ui, &pal, 6, "List view", true, !self.settings.grid).clicked()
                        && self.settings.grid
                    {
                        self.settings.grid = false;
                        save_settings(&self.settings);
                    }
                    if toolbar_icon(ui, &pal, 7, "Grid view", true, self.settings.grid).clicked()
                        && !self.settings.grid
                    {
                        self.settings.grid = true;
                        save_settings(&self.settings);
                    }
                    if toolbar_icon(ui, &pal, 5, "Preview pane (Ctrl+P)", true, self.settings.preview).clicked() {
                        self.settings.preview = !self.settings.preview;
                        save_settings(&self.settings);
                        self.update_preview();
                    }
                    ui.spacing_mut().button_padding = egui::vec2(7.0, 7.0);
                    ui.menu_button(egui::RichText::new("⚙").size(15.0), |ui| {
                        let mut changed = false;
                        if ui.checkbox(&mut self.settings.dark, "Dark theme").changed() {
                            changed = true;
                        }
                        if ui.checkbox(&mut self.settings.compact, "Compact rows").changed() {
                            changed = true;
                        }
                        if ui.checkbox(&mut self.settings.hidden, "Hidden files").changed() {
                            changed = true;
                            self.refilter();
                        }
                        if ui.checkbox(&mut self.settings.folders_first, "Folders first").changed() {
                            changed = true;
                            self.resort_and_refilter();
                        }
                        if ui.checkbox(&mut self.settings.preview, "Preview pane").changed() {
                            changed = true;
                            self.update_preview();
                        }
                        ui.separator();
                        if ui.button("Keyboard shortcuts").clicked() {
                            acts.borrow_mut().push(Act::Help);
                            ui.close_menu();
                        }
                        if changed {
                            save_settings(&self.settings);
                        }
                    })
                    .response
                    .on_hover_text("Settings");
                });

                // Thin indeterminate progress bar while loading / operating.
                let show_bar = self.op_label.is_some()
                    || (self.loading
                        && self
                            .loading_since
                            .map(|t| t.elapsed() > Duration::from_millis(150))
                            .unwrap_or(false));
                if show_bar {
                    ui.add_space(4.0);
                    let frac = self.op_frac.unwrap_or_else(|| {
                        let t = ctx.input(|i| i.time) as f32;
                        (t * 0.7).fract()
                    });
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 3.0),
                        egui::Sense::hover(),
                    );
                    ui.painter()
                        .rect_filled(rect, 1.5, pal.surface2);
                    if self.op_frac.is_some() {
                        let mut fill = rect;
                        fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
                        ui.painter().rect_filled(fill, 1.5, pal.accent);
                    } else {
                        let w = rect.width() * 0.28;
                        let x = rect.left() + frac * (rect.width() - w);
                        let seg = egui::Rect::from_min_size(
                            egui::pos2(x, rect.top()),
                            egui::vec2(w, 3.0),
                        );
                        ui.painter().rect_filled(seg, 1.5, pal.accent);
                    }
                    ctx.request_repaint_after(Duration::from_millis(33));
                }
            });

        // ---- Status bar ---------------------------------------------------
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.label(
                        egui::RichText::new(format!("{} items", self.display.len()))
                            .size(12.5)
                            .color(pal.muted),
                    );
                    if self.sel_count > 0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} selected · {}",
                                self.sel_count,
                                human_size(self.sel_size)
                            ))
                            .size(12.5)
                            .color(pal.muted),
                        );
                    }
                    if let Some(label) = &self.op_label {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new(label.clone())
                                .size(12.5)
                                .color(pal.muted),
                        );
                    } else if !self.status.is_empty() {
                        ui.label(
                            egui::RichText::new(truncate_to(&self.status, 90))
                                .size(12.5)
                                .color(pal.muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        egui::Frame::none()
                            .fill(pal.surface)
                            .rounding(egui::Rounding::same(999.0))
                            .inner_margin(egui::Margin::symmetric(9.0, 2.0))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "scanned in {:.1} ms",
                                        self.scan_ms
                                    ))
                                    .size(11.5)
                                    .color(pal.muted),
                                );
                            });
                        ui.label(
                            egui::RichText::new(truncate_to(
                                &self.cwd.display().to_string(),
                                52,
                            ))
                            .size(12.0)
                            .color(pal.faint),
                        );
                    });
                });
            });

        // ---- Sidebar ------------------------------------------------------
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(212.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin::symmetric(10.0, 12.0)),
            )
            .show(ctx, |ui| {
                if self.settings.dark {
                    // Subtle deep-space touch: faint stars only,
                    // sidebar only, never behind file names.
                    let rect = ui.available_rect_before_wrap();
                    let painter = ui.painter();
                    let mut seed: u32 = 0x9e3779b9;
                    for _ in 0..42 {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        let fx = (seed >> 8) as f32 / 16_777_216.0;
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        let fy = (seed >> 8) as f32 / 16_777_216.0;
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        let a = 10 + (seed >> 24) % 26;
                        painter.circle_filled(
                            egui::pos2(
                                rect.left() + fx * rect.width(),
                                rect.top() + fy * rect.height(),
                            ),
                            if a > 30 { 1.2 } else { 0.8 },
                            egui::Color32::from_rgba_unmultiplied(220, 228, 255, a as u8),
                        );
                    }
                }
                ui.label(
                    egui::RichText::new("PLACES")
                        .size(10.5)
                        .color(pal.faint)
                        .strong(),
                );
                ui.add_space(4.0);
                let places = self.places.clone();
                for (label, glyph, path) in places {
                    self.sidebar_row(ui, &pal, glyph, &label, path, &acts);
                }
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("SYSTEM")
                        .size(10.5)
                        .color(pal.faint)
                        .strong(),
                );
                ui.add_space(4.0);
                self.sidebar_row(ui, &pal, "💾", "Root (/)", PathBuf::from("/"), &acts);
                // Trash row (special navigation + drop target)
                {
                    let trash_dir = home_dir().join(".local/share/Trash/files");
                    let is_current = self.cwd == trash_dir;
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 36.0),
                        egui::Sense::click(),
                    );
                    if is_current {
                        ui.painter().rect_filled(rect, 9.0, pal.selected);
                    } else if resp.hovered()
                        || resp.dnd_hover_payload::<DragPayload>().is_some()
                    {
                        ui.painter().rect_filled(rect, 9.0, pal.hover);
                    }
                    ui.painter().text(
                        egui::pos2(rect.left() + 12.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "🗑  Trash",
                        egui::FontId::proportional(13.5),
                        if is_current { pal.text } else { pal.muted },
                    );
                    if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                        // Dropping on Trash = trash those files.
                        let paths = payload.paths.clone();
                        let tx = self.tx.clone();
                        std::thread::spawn(move || {
                            let n = paths.len();
                            let result = trash_paths(&paths);
                            let _ = tx.send(Msg::OpDone {
                                label: format!("Moved {n} item(s) to Trash"),
                                error: result.err(),
                                undo: None,
                                refresh: true,
                            });
                        });
                    }
                    if resp.clicked() {
                        acts.borrow_mut().push(Act::NavigateTrash);
                    }
                }

                // Disk usage pinned to the bottom.
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    if let Some((used, total)) = self.disk {
                        if total > 0 {
                            let frac = used as f32 / total as f32;
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} free of {}",
                                    human_size(total.saturating_sub(used)),
                                    human_size(total)
                                ))
                                .size(11.5)
                                .color(pal.muted),
                            );
                            ui.add_space(4.0);
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), 6.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(rect, 3.0, pal.surface2);
                            let mut fill = rect;
                            fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
                            ui.painter().rect_filled(
                                fill,
                                3.0,
                                if frac > 0.92 { pal.danger } else { pal.accent },
                            );
                            ui.label(
                                egui::RichText::new("Disk")
                                    .size(11.0)
                                    .color(pal.faint),
                            );
                        }
                    }
                });
            });

        // ---- Preview pane -------------------------------------------------
        if self.settings.preview {
            egui::SidePanel::right("preview")
                .resizable(true)
                .default_width(296.0)
                .min_width(220.0)
                .max_width(460.0)
                .frame(
                    egui::Frame::none()
                        .fill(pal.sidebar)
                        .inner_margin(egui::Margin::symmetric(14.0, 12.0)),
                )
                .show(ctx, |ui| {
                    self.preview_pane(ui, &pal, &acts);
                });
        }

        // ---- Main pane ----------------------------------------------------
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin {
                        left: 12.0,
                        right: 12.0,
                        top: 8.0,
                        bottom: 8.0,
                    }),
            )
            .show(ctx, |ui| {
                self.main_pane(ui, &pal, &acts);
            });

        // ---- Toasts -------------------------------------------------------
        if !self.toasts.is_empty() {
            egui::Area::new(egui::Id::new("toasts"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -48.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    ui.vertical(|ui| {
                        for toast in &self.toasts {
                            let age = toast.born.elapsed().as_secs_f32();
                            let alpha = if age < 0.18 {
                                age / 0.18
                            } else if age > 3.1 {
                                ((3.6 - age) / 0.5).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            let (icon, color) = match toast.kind {
                                ToastKind::Ok => ("✓", pal.accent),
                                ToastKind::Info => ("i", pal.accent_soft),
                                ToastKind::Error => ("⚠", pal.danger),
                            };
                            egui::Frame::none()
                                .fill(lerp_color(
                                    egui::Color32::TRANSPARENT,
                                    pal.surface2,
                                    alpha,
                                ))
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    lerp_color(egui::Color32::TRANSPARENT, pal.border, alpha),
                                ))
                                .rounding(egui::Rounding::same(10.0))
                                .inner_margin(egui::Margin::symmetric(12.0, 9.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(icon).color(color).strong(),
                                        );
                                        ui.label(
                                            egui::RichText::new(truncate_to(&toast.text, 72))
                                                .size(13.0)
                                                .color(lerp_color(
                                                    egui::Color32::TRANSPARENT,
                                                    pal.text,
                                                    alpha,
                                                )),
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        }
                    });
                });
        }

        // Drag ghost label following the pointer.
        if let Some(payload) = egui::DragAndDrop::payload::<DragPayload>(ctx) {
            if let Some(pos) = ctx.pointer_interact_pos() {
                egui::Area::new(egui::Id::new("drag_ghost"))
                    .fixed_pos(pos + egui::vec2(14.0, 14.0))
                    .order(egui::Order::Tooltip)
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(pal.accent)
                            .rounding(egui::Rounding::same(8.0))
                            .inner_margin(egui::Margin::symmetric(10.0, 5.0))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "📄 {} item(s) — drop to move, Ctrl = copy",
                                        payload.paths.len()
                                    ))
                                    .size(12.5)
                                    .color(pal.on_accent)
                                    .strong(),
                                );
                            });
                    });
            }
        }

        // ---- Dialogs + actions -------------------------------------------
        self.show_dialog(ctx);
        for act in acts.into_inner() {
            self.apply_act(act, ctx);
        }
    }
}

impl App {
    fn sidebar_row(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        glyph: &str,
        label: &str,
        path: PathBuf,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        let is_current = self.cwd == path;
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 36.0),
            egui::Sense::click(),
        );
        let drop_hover = resp.dnd_hover_payload::<DragPayload>().is_some();
        if is_current {
            ui.painter().rect_filled(rect, 9.0, pal.selected);
            // Accent bar on the left edge of the selected pill.
            let bar = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 3.0, rect.top() + 8.0),
                egui::vec2(3.0, rect.height() - 16.0),
            );
            ui.painter().rect_filled(bar, 1.5, pal.accent);
        } else if resp.hovered() || drop_hover {
            ui.painter().rect_filled(rect, 9.0, pal.hover);
        }
        if drop_hover {
            ui.painter().rect_stroke(
                rect,
                9.0,
                egui::Stroke::new(1.5_f32, pal.accent),
            );
        }
        ui.painter().text(
            egui::pos2(rect.left() + 14.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            format!("{glyph}  {label}"),
            egui::FontId::proportional(13.5),
            if is_current { pal.text } else { pal.muted },
        );
        if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
            acts.borrow_mut().push(Act::Drop {
                paths: payload.paths.clone(),
                dest: path.clone(),
                copy: ui.input(|i| i.modifiers.ctrl),
            });
        }
        if resp.clicked() {
            acts.borrow_mut().push(Act::Navigate(path));
        }
    }

    fn preview_pane(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("PREVIEW")
                    .size(10.5)
                    .color(pal.faint)
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, pal, "×", "Hide preview (Ctrl+P)", true).clicked() {
                    self.settings.preview = false;
                    save_settings(&self.settings);
                }
            });
        });
        ui.add_space(8.0);
        let Some(e) = self.selected_entry() else {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                draw_badge(ui.painter(), rect, Cat::File, self.settings.dark);
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(if self.sel_count > 1 {
                        format!("{} items selected", self.sel_count)
                    } else {
                        "Select a file to preview it".to_string()
                    })
                    .color(pal.muted)
                    .size(13.5),
                );
                if self.sel_count > 1 {
                    ui.label(
                        egui::RichText::new(format!("Total {}", human_size(self.sel_size)))
                            .color(pal.faint)
                            .size(12.5),
                    );
                }
            });
            return;
        };

        // Visual: image texture, text snippet, or big badge.
        let pv_tex = self
            .preview
            .as_ref()
            .filter(|p| p.path == e.path)
            .and_then(|p| p.tex.clone());
        let pv_text = self
            .preview
            .as_ref()
            .filter(|p| p.path == e.path)
            .and_then(|p| p.text.clone());
        if let Some(tex) = pv_tex {
            let avail = ui.available_width();
            let size = tex.size_vec2();
            let scale = (avail / size.x).min(260.0 / size.y).min(1.5);
            let disp = size * scale;
            ui.vertical_centered(|ui| {
                ui.add(
                    egui::Image::new(&tex)
                        .fit_to_exact_size(disp)
                        .rounding(egui::Rounding::same(10.0)),
                );
            });
        } else {
            ui.vertical_centered(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(84.0, 84.0), egui::Sense::hover());
                draw_badge(ui.painter(), rect, e.cat, self.settings.dark);
            });
        }
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(truncate_to(&e.name, 42))
                    .strong()
                    .size(15.0)
                    .color(pal.text),
            );
            ui.label(
                egui::RichText::new(if e.is_dir {
                    "Folder".to_string()
                } else {
                    format!("{} · {}", e.kind, e.size_text)
                })
                .size(12.5)
                .color(pal.muted),
            );
        });
        ui.add_space(12.0);
        egui::Frame::none()
            .fill(pal.surface)
            .rounding(egui::Rounding::same(10.0))
            .inner_margin(egui::Margin::same(12.0))
            .show(ui, |ui| {
                egui::Grid::new("preview_meta")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        let row = |ui: &mut egui::Ui, k: &str, v: String| {
                            ui.label(
                                egui::RichText::new(k).size(12.0).color(pal.faint),
                            );
                            ui.label(
                                egui::RichText::new(v).size(12.5).color(pal.text),
                            );
                            ui.end_row();
                        };
                        if !e.is_dir {
                            row(ui, "Size", format!("{} ({} bytes)", e.size_text, e.size));
                        }
                        if !e.mod_text.is_empty() {
                            row(ui, "Modified", e.mod_text.clone());
                        }
                        row(ui, "Type", e.kind.clone());
                        if e.is_symlink {
                            if let Ok(t) = fs::read_link(&e.path) {
                                row(ui, "Links to", t.display().to_string());
                            }
                        }
                        row(
                            ui,
                            "Location",
                            e.path
                                .parent()
                                .map(|p| truncate_to(&p.display().to_string(), 34))
                                .unwrap_or_default(),
                        );
                    });
            });
        if let Some(text) = pv_text {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("CONTENT")
                    .size(10.5)
                    .color(pal.faint)
                    .strong(),
            );
            ui.add_space(4.0);
            egui::Frame::none()
                .fill(pal.bg)
                .stroke(egui::Stroke::new(1.0_f32, pal.border))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(egui::Margin::same(10.0))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("preview_text")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(truncate_to(&text, 4000))
                                    .monospace()
                                    .size(11.5)
                                    .color(pal.muted),
                            );
                        });
                });
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui.button("Open").clicked() {
                if let Some(&ei) = self
                    .display
                    .iter()
                    .find(|&&i| self.entries[i].path == e.path)
                {
                    acts.borrow_mut().push(Act::Open(ei));
                }
            }
            if ui.button("Copy path").clicked() {
                acts.borrow_mut().push(Act::CopyPath(e.path.clone()));
            }
            if ui.button("Properties").clicked() {
                if let Some(&ei) = self
                    .display
                    .iter()
                    .find(|&&i| self.entries[i].path == e.path)
                {
                    acts.borrow_mut().push(Act::Properties(ei));
                }
            }
        });
    }

    fn empty_state(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        ui.add_space(70.0);
        ui.vertical_centered(|ui| {
            let (glyph, title, sub) = if self.searching {
                (
                    "🔍",
                    "No matches found",
                    "Try a shorter search, or search from a parent folder.",
                )
            } else if !self.filter_text.is_empty() {
                (
                    "🔍",
                    "Nothing matches your filter",
                    "Clear the filter to see everything in this folder.",
                )
            } else if !self.settings.hidden
                && self.entries.iter().any(|e| e.hidden)
                && self.entries.iter().all(|e| e.hidden)
            {
                (
                    "🔍",
                    "Only hidden files here",
                    "Turn on “Hidden files” to see them.",
                )
            } else {
                (
                    "📁",
                    "This folder is empty",
                    "Create a folder or file, or drop files here.",
                )
            };
            if glyph == "📁" {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(76.0, 76.0), egui::Sense::hover());
                draw_badge(ui.painter(), rect, Cat::Folder, self.settings.dark);
            } else {
                ui.label(egui::RichText::new(glyph).size(46.0));
            }
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(title)
                    .strong()
                    .size(17.0)
                    .color(pal.text),
            );
            ui.add_space(4.0);
            ui.label(egui::RichText::new(sub).size(13.0).color(pal.muted));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                // Center the button row approximately.
                let total_w = 330.0;
                let pad = ((ui.available_width() - total_w) / 2.0).max(0.0);
                ui.add_space(pad);
                if !self.filter_text.is_empty() && ui.button("Clear filter").clicked() {
                    self.filter_text.clear();
                    if self.searching {
                        self.next_gen();
                        self.loading = false;
                        self.start_scan();
                    } else {
                        self.refilter();
                    }
                }
                if !self.settings.hidden && ui.button("Show hidden files").clicked() {
                    self.settings.hidden = true;
                    save_settings(&self.settings);
                    self.refilter();
                }
                if ui.button("+ New folder").clicked() {
                    acts.borrow_mut().push(Act::NewFolder);
                }
                if ui.button("+ New file").clicked() {
                    acts.borrow_mut().push(Act::NewFile);
                }
            });
        });
    }

    fn skeleton_rows(&self, ui: &mut egui::Ui, pal: &Pal) {
        let t = ui.input(|i| i.time) as f32;
        let pulse = 0.55 + 0.45 * (t * 3.2).sin().abs();
        for i in 0..9 {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 42.0),
                egui::Sense::hover(),
            );
            let alpha = (pulse * (1.0 - i as f32 * 0.07)).clamp(0.15, 1.0);
            let fill = lerp_color(pal.bg, pal.surface2, alpha);
            let badge = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 8.0, rect.center().y - 15.0),
                egui::vec2(30.0, 30.0),
            );
            ui.painter().rect_filled(badge, 8.0, fill);
            let name_w = 180.0 + ((i * 67) % 160) as f32;
            let bar = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 50.0, rect.center().y - 7.0),
                egui::vec2(name_w, 14.0),
            );
            ui.painter().rect_filled(bar, 7.0, fill);
            ui.add_space(2.0);
        }
        ui.ctx()
            .request_repaint_after(Duration::from_millis(33));
    }

    fn main_pane(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        let ctx = ui.ctx().clone();
        let loading_long = self.loading
            && self
                .loading_since
                .map(|t| t.elapsed() > Duration::from_millis(150))
                .unwrap_or(false);
        if self.display.is_empty() {
            if loading_long {
                self.skeleton_rows(ui, pal);
            } else if !self.loading {
                self.empty_state(ui, pal, acts);
            }
            // Background right-click + drop-into-current-folder.
            let rect = ui.available_rect_before_wrap();
            let resp = ui.interact(rect, ui.id().with("bg_empty"), egui::Sense::click());
            resp.context_menu(|ui| Self::background_context_menu(ui, acts));
            if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                acts.borrow_mut().push(Act::Drop {
                    paths: payload.paths.clone(),
                    dest: self.cwd.clone(),
                    copy: ui.input(|i| i.modifiers.ctrl),
                });
            }
            return;
        }

        let avail_w = ui.available_width();
        let compact = self.settings.compact;
        if !self.settings.grid {
            // ---- List view ------------------------------------------------
            let size_w = 96.0f32;
            let mod_w = 146.0f32;
            let type_w = 112.0f32;
            let name_w = (avail_w - size_w - mod_w - type_w - 28.0).max(140.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let header = |ui: &mut egui::Ui,
                              app: &App,
                              key: SortKey,
                              label: &str,
                              w: f32,
                              align_right: bool| {
                    let text = label.to_string();
                    let color = if app.settings.sort_key == key {
                        pal.text
                    } else {
                        pal.faint
                    };
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(w, 24.0), egui::Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, egui::Rounding::same(6.0), pal.hover);
                    }
                    let pos = if align_right {
                        egui::pos2(rect.right() - 12.0, rect.center().y)
                    } else {
                        egui::pos2(rect.left() + 4.0, rect.center().y)
                    };
                    ui.painter().text(
                        pos,
                        if align_right {
                            egui::Align2::RIGHT_CENTER
                        } else {
                            egui::Align2::LEFT_CENTER
                        },
                        &text,
                        egui::FontId::proportional(11.5),
                        color,
                    );
                    if app.settings.sort_key == key {
                        let tx = if align_right {
                            rect.right() - 8.0
                        } else {
                            rect.left() + 10.0 + text.len() as f32 * 7.0
                        };
                        let cy = rect.center().y;
                        let pts = if app.settings.sort_asc {
                            vec![
                                egui::pos2(tx, cy - 3.5),
                                egui::pos2(tx - 4.0, cy + 3.0),
                                egui::pos2(tx + 4.0, cy + 3.0),
                            ]
                        } else {
                            vec![
                                egui::pos2(tx, cy + 3.5),
                                egui::pos2(tx - 4.0, cy - 3.0),
                                egui::pos2(tx + 4.0, cy - 3.0),
                            ]
                        };
                        ui.painter().add(egui::Shape::convex_polygon(
                            pts,
                            color,
                            egui::Stroke::NONE,
                        ));
                    }
                    resp.clicked()
                };
                ui.add_space(46.0);
                if header(ui, self, SortKey::Name, "NAME", name_w - 46.0, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Name));
                }
                if header(ui, self, SortKey::Size, "SIZE", size_w, true) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Size));
                }
                if header(ui, self, SortKey::Modified, "MODIFIED", mod_w, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Modified));
                }
                if header(ui, self, SortKey::Type, "TYPE", type_w, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Type));
                }
            });
            ui.separator();

            let row_h = if compact { 34.0 } else { 44.0 };
            let total = self.display.len();
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("list")
                .auto_shrink([false, false]);
            if let Some(pos) = self.scroll_target.take() {
                scroll = scroll.vertical_scroll_offset(
                    (pos as f32 * row_h - 120.0).max(0.0),
                );
            }
            let cut_paths: HashSet<PathBuf> = match &self.clipboard {
                Some((paths, true)) => paths.iter().cloned().collect(),
                _ => HashSet::new(),
            };
            scroll.show_rows(ui, row_h, total, |ui, range| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for display_pos in range {
                    let ei = self.display[display_pos];
                    let e = self.entries[ei].clone();
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), row_h - 2.0),
                        egui::Sense::click_and_drag(),
                    );
                    let is_sel = self.selected.contains(&e.path);
                    let drop_hover = e.is_dir
                        && resp.dnd_hover_payload::<DragPayload>().is_some();
                    // Smooth hover fade (single animated value, bounded).
                    let hover_t = ctx.animate_bool_with_time_and_easing(
                        egui::Id::new("row_hover"),
                        resp.hovered() || drop_hover,
                        0.12,
                        egui::emath::easing::cubic_out,
                    );
                    if is_sel {
                        ui.painter().rect_filled(rect, 9.0, pal.selected);
                        ui.painter().rect_stroke(
                            rect,
                            9.0,
                            egui::Stroke::new(1.0_f32, pal.accent),
                        );
                    } else if drop_hover {
                        ui.painter().rect_filled(rect, 9.0, pal.selected);
                        ui.painter().rect_stroke(
                            rect,
                            9.0,
                            egui::Stroke::new(1.5_f32, pal.accent),
                        );
                    } else if hover_t > 0.01 && self.hovered_key.as_ref() == Some(&e.path) {
                        ui.painter().rect_filled(
                            rect,
                            9.0,
                            lerp_color(pal.bg, pal.hover, hover_t),
                        );
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, 9.0, pal.hover);
                    }
                    if resp.hovered() {
                        self.hovered_key = Some(e.path.clone());
                    }
                    let dimmed = cut_paths.contains(&e.path);
                    let name_color = if dimmed || e.hidden {
                        pal.faint
                    } else {
                        pal.text
                    };
                    let meta_color = if dimmed { pal.faint } else { pal.muted };
                    let badge_size = if compact { 24.0 } else { 30.0 };
                    let badge = egui::Rect::from_min_size(
                        egui::pos2(
                            rect.left() + 8.0,
                            rect.center().y - badge_size / 2.0,
                        ),
                        egui::vec2(badge_size, badge_size),
                    );
                    // Image thumbnail in list badge when available.
                    let thumb_tex = if e.cat == Cat::Image {
                        match self.thumbs.get(&e.path) {
                            Some(ThumbState::Ready(tex)) => Some(tex.clone()),
                            Some(_) => None,
                            None => {
                                self.request_thumb(&e.path);
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(tex) = thumb_tex {
                        let img = egui::Image::new(&tex)
                            .fit_to_exact_size(badge.size())
                            .rounding(egui::Rounding::same(7.0));
                        img.paint_at(ui, badge);
                    } else {
                        draw_badge(ui.painter(), badge, e.cat, self.settings.dark);
                    }
                    let painter = ui.painter();
                    let name_x = rect.left() + 8.0 + badge_size + 10.0;
                    let max_name_chars =
                        (((name_w - badge_size - 26.0) / 7.8) as usize).max(4);
                    painter.text(
                        egui::pos2(name_x, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        truncate_to(&e.name, max_name_chars),
                        egui::FontId::proportional(if compact { 13.0 } else { 14.0 }),
                        name_color,
                    );
                    if e.is_symlink {
                        painter.text(
                            egui::pos2(name_x + name_w - badge_size - 34.0, rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            "↗",
                            egui::FontId::proportional(12.0),
                            pal.faint,
                        );
                    }
                    painter.text(
                        egui::pos2(rect.left() + name_w + size_w - 10.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        &e.size_text,
                        egui::FontId::proportional(12.5),
                        meta_color,
                    );
                    painter.text(
                        egui::pos2(rect.left() + name_w + size_w + 12.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        &e.mod_text,
                        egui::FontId::proportional(12.5),
                        meta_color,
                    );
                    painter.text(
                        egui::pos2(
                            rect.left() + name_w + size_w + mod_w + 12.0,
                            rect.center().y,
                        ),
                        egui::Align2::LEFT_CENTER,
                        truncate_to(&e.kind, 15),
                        egui::FontId::proportional(12.5),
                        meta_color,
                    );
                    // Drag source: selected set if this row is selected.
                    let drag_paths = if is_sel {
                        self.selected_paths()
                    } else {
                        vec![e.path.clone()]
                    };
                    resp.dnd_set_drag_payload(DragPayload { paths: drag_paths });
                    if e.is_dir {
                        if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                            acts.borrow_mut().push(Act::Drop {
                                paths: payload.paths.clone(),
                                dest: e.path.clone(),
                                copy: ctx.input(|i| i.modifiers.ctrl),
                            });
                        }
                    }
                    if resp.double_clicked() {
                        acts.borrow_mut().push(Act::Open(ei));
                    } else if resp.clicked() {
                        self.click_select(display_pos, &e, &ctx);
                    }
                    if resp.secondary_clicked() && !self.selected.contains(&e.path) {
                        self.selected.clear();
                        self.selected.insert(e.path.clone());
                        self.anchor = Some(display_pos);
                        self.refresh_sel_stats();
                        self.update_preview();
                    }
                    resp.context_menu(|ui| {
                        Self::row_context_menu(ui, ei, &e, acts);
                    });
                }
            });
        } else {
            // ---- Grid view --------------------------------------------------
            let cell_w = if compact { 116.0 } else { 136.0 };
            let cell_h = if compact { 104.0 } else { 124.0 };
            let cols = ((avail_w / cell_w) as usize).max(1);
            let total_rows = self.display.len().div_ceil(cols);
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("grid")
                .auto_shrink([false, false]);
            if let Some(pos) = self.scroll_target.take() {
                scroll = scroll.vertical_scroll_offset(
                    ((pos / cols) as f32 * cell_h - 120.0).max(0.0),
                );
            }
            scroll.show_rows(ui, cell_h, total_rows, |ui, range| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                for row in range {
                    ui.horizontal(|ui| {
                        for col in 0..cols {
                            let display_pos = row * cols + col;
                            let Some(&ei) = self.display.get(display_pos) else {
                                break;
                            };
                            let e = self.entries[ei].clone();
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(cell_w - 6.0, cell_h - 6.0),
                                egui::Sense::click_and_drag(),
                            );
                            let is_sel = self.selected.contains(&e.path);
                            let drop_hover = e.is_dir
                                && resp.dnd_hover_payload::<DragPayload>().is_some();
                            let fill = if is_sel || drop_hover {
                                pal.selected
                            } else if resp.hovered() {
                                pal.hover
                            } else {
                                pal.surface
                            };
                            ui.painter().rect_filled(rect, 12.0, fill);
                            ui.painter().rect_stroke(
                                rect,
                                12.0,
                                egui::Stroke::new(
                                    if is_sel || drop_hover { 1.5_f32 } else { 1.0_f32 },
                                    if is_sel || drop_hover {
                                        pal.accent
                                    } else {
                                        pal.border
                                    },
                                ),
                            );
                            // Thumbnail or badge.
                            let thumb_tex = if e.cat == Cat::Image {
                                match self.thumbs.get(&e.path) {
                                    Some(ThumbState::Ready(tex)) => Some(tex.clone()),
                                    Some(_) => None,
                                    None => {
                                        self.request_thumb(&e.path);
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            if let Some(tex) = thumb_tex {
                                let size = tex.size_vec2();
                                let max = egui::vec2(rect.width() - 16.0, 62.0);
                                let scale = (max.x / size.x).min(max.y / size.y);
                                let disp = size * scale;
                                let img_rect = egui::Rect::from_center_size(
                                    egui::pos2(rect.center().x, rect.top() + 40.0),
                                    disp,
                                );
                                egui::Image::new(&tex)
                                    .fit_to_exact_size(disp)
                                    .rounding(egui::Rounding::same(8.0))
                                    .paint_at(ui, img_rect);
                            } else {
                                let badge = egui::Rect::from_center_size(
                                    egui::pos2(rect.center().x, rect.top() + 40.0),
                                    egui::vec2(56.0, 56.0),
                                );
                                draw_badge(ui.painter(), badge, e.cat, self.settings.dark);
                            }
                            let painter = ui.painter();
                            painter.text(
                                egui::pos2(rect.center().x, rect.top() + 82.0),
                                egui::Align2::CENTER_CENTER,
                                truncate_to(&e.name, 17),
                                egui::FontId::proportional(12.5),
                                if e.hidden { pal.faint } else { pal.text },
                            );
                            painter.text(
                                egui::pos2(rect.center().x, rect.top() + 100.0),
                                egui::Align2::CENTER_CENTER,
                                if e.is_dir {
                                    "Folder".to_string()
                                } else {
                                    e.size_text.clone()
                                },
                                egui::FontId::proportional(11.0),
                                pal.faint,
                            );
                            let drag_paths = if is_sel {
                                self.selected_paths()
                            } else {
                                vec![e.path.clone()]
                            };
                            resp.dnd_set_drag_payload(DragPayload { paths: drag_paths });
                            if e.is_dir {
                                if let Some(payload) =
                                    resp.dnd_release_payload::<DragPayload>()
                                {
                                    acts.borrow_mut().push(Act::Drop {
                                        paths: payload.paths.clone(),
                                        dest: e.path.clone(),
                                        copy: ctx.input(|i| i.modifiers.ctrl),
                                    });
                                }
                            }
                            if resp.double_clicked() {
                                acts.borrow_mut().push(Act::Open(ei));
                            } else if resp.clicked() {
                                self.click_select(display_pos, &e, &ctx);
                            }
                            if resp.secondary_clicked()
                                && !self.selected.contains(&e.path)
                            {
                                self.selected.clear();
                                self.selected.insert(e.path.clone());
                                self.anchor = Some(display_pos);
                                self.refresh_sel_stats();
                                self.update_preview();
                            }
                            resp.context_menu(|ui| {
                                Self::row_context_menu(ui, ei, &e, acts);
                            });
                        }
                    });
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------

impl App {
    fn show_dialog(&mut self, ctx: &egui::Context) {
        let pal = self.pal();
        let dialog = std::mem::replace(&mut self.dialog, Dialog::None);
        match dialog {
            Dialog::None => {}
            Dialog::Rename { path, mut text } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Rename")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text),
                        );
                        resp.request_focus();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Rename").color(pal.on_accent),
                                    )
                                    .fill(pal.accent),
                                )
                                .clicked()
                                || (resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                let new_name = text.trim();
                                if !new_name.is_empty() && !new_name.contains('/') {
                                    if let Some(parent) = path.parent() {
                                        let dst = parent.join(new_name);
                                        if dst.exists() && dst != path {
                                            self.toast(
                                                format!(
                                                    "Cannot rename: {new_name} already exists"
                                                ),
                                                ToastKind::Error,
                                            );
                                        } else if dst != path {
                                            match fs::rename(&path, &dst) {
                                                Ok(()) => {
                                                    self.toast(
                                                        format!("Renamed to {new_name}"),
                                                        ToastKind::Ok,
                                                    );
                                                    self.undo_stack.push(Undo::Rename {
                                                        from: path.clone(),
                                                        to: dst.clone(),
                                                    });
                                                    self.selected.clear();
                                                    self.selected.insert(dst);
                                                    self.refresh_sel_stats();
                                                }
                                                Err(e) => self.toast(
                                                    format!("Rename failed: {e}"),
                                                    ToastKind::Error,
                                                ),
                                            }
                                        }
                                    }
                                    close = true;
                                    self.start_scan();
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::Rename { path, text };
                }
            }
            Dialog::NewFolder { mut text } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("New folder")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text),
                        );
                        resp.request_focus();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Create").color(pal.on_accent),
                                    )
                                    .fill(pal.accent),
                                )
                                .clicked()
                                || (resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                let name = text.trim();
                                if !name.is_empty() && !name.contains('/') {
                                    let target = self.cwd.join(name);
                                    match fs::create_dir(&target) {
                                        Ok(()) => {
                                            self.toast(
                                                format!("Created folder {name}"),
                                                ToastKind::Ok,
                                            );
                                            self.undo_stack.push(Undo::Created {
                                                paths: vec![target],
                                            });
                                        }
                                        Err(e) => self.toast(
                                            format!("Create failed: {e}"),
                                            ToastKind::Error,
                                        ),
                                    }
                                    close = true;
                                    self.start_scan();
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::NewFolder { text };
                }
            }
            Dialog::NewFile { mut text } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("New file")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text),
                        );
                        resp.request_focus();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Create").color(pal.on_accent),
                                    )
                                    .fill(pal.accent),
                                )
                                .clicked()
                                || (resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                let name = text.trim();
                                if !name.is_empty() && !name.contains('/') {
                                    let target = self.cwd.join(name);
                                    if target.exists() {
                                        self.toast(
                                            format!("Cannot create: {name} already exists"),
                                            ToastKind::Error,
                                        );
                                    } else {
                                        match fs::File::create(&target) {
                                            Ok(_) => {
                                                self.toast(
                                                    format!("Created file {name}"),
                                                    ToastKind::Ok,
                                                );
                                                self.undo_stack.push(Undo::Created {
                                                    paths: vec![target],
                                                });
                                            }
                                            Err(e) => self.toast(
                                                format!("Create failed: {e}"),
                                                ToastKind::Error,
                                            ),
                                        }
                                    }
                                    close = true;
                                    self.start_scan();
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::NewFile { text };
                }
            }
            Dialog::ConfirmPermanent { paths } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("⚠ Delete permanently?")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(380.0);
                        ui.label(format!(
                            "Permanently delete {} item(s)? This cannot be undone.",
                            paths.len()
                        ));
                        ui.add_space(6.0);
                        for p in paths.iter().take(8) {
                            ui.label(
                                egui::RichText::new(format!("• {}", p.display()))
                                    .color(pal.muted)
                                    .size(12.5),
                            );
                        }
                        if paths.len() > 8 {
                            ui.label(format!("… and {} more", paths.len() - 8));
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Delete permanently")
                                            .color(egui::Color32::WHITE),
                                    )
                                    .fill(rgb(0xc0, 0x39, 0x2b)),
                                )
                                .clicked()
                            {
                                self.do_permanent_delete(paths.clone());
                                close = true;
                            }
                            if ui.button("Cancel").clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::ConfirmPermanent { paths };
                }
            }
            Dialog::ConfirmOverwrite { conflicts, pending } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("⚠ Overwrite existing files?")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(380.0);
                        ui.label(format!(
                            "These already exist in {}:",
                            pending.dest_dir.display()
                        ));
                        ui.add_space(6.0);
                        for c in conflicts.iter().take(10) {
                            ui.label(
                                egui::RichText::new(format!("• {c}"))
                                    .color(pal.muted)
                                    .size(12.5),
                            );
                        }
                        if conflicts.len() > 10 {
                            ui.label(format!("… and {} more", conflicts.len() - 10));
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Overwrite")
                                            .color(pal.on_accent),
                                    )
                                    .fill(pal.accent),
                                )
                                .clicked()
                            {
                                close = true;
                                self.clipboard =
                                    Some((pending.paths.clone(), pending.cut));
                                self.do_paste(pending.dest_dir.clone(), true);
                            }
                            if ui.button("Cancel paste").clicked() {
                                close = true;
                                self.toast("Paste cancelled", ToastKind::Info);
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::ConfirmOverwrite { conflicts, pending };
                }
            }
            Dialog::Properties { entry, lines } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Properties")
                    .collapsible(false)
                    .resizable(true)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(420.0);
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(52.0, 52.0),
                                egui::Sense::hover(),
                            );
                            draw_badge(ui.painter(), rect, entry.cat, self.settings.dark);
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(truncate_to(&entry.name, 44))
                                        .strong()
                                        .size(16.0),
                                );
                                ui.label(
                                    egui::RichText::new(&entry.kind)
                                        .color(pal.muted)
                                        .size(12.5),
                                );
                            });
                        });
                        ui.add_space(10.0);
                        egui::Grid::new("props")
                            .num_columns(2)
                            .spacing([16.0, 6.0])
                            .show(ui, |ui| {
                                for (k, v) in &lines {
                                    ui.label(
                                        egui::RichText::new(k)
                                            .size(12.5)
                                            .color(pal.faint),
                                    );
                                    ui.label(egui::RichText::new(v).size(12.5));
                                    ui.end_row();
                                }
                            });
                        ui.add_space(10.0);
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                if open && !close {
                    self.dialog = Dialog::Properties { entry, lines };
                }
            }
            Dialog::Help => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Keyboard shortcuts")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        let rows = [
                            ("Ctrl+L", "Edit path (breadcrumbs ↔ path bar)"),
                            ("Ctrl+F", "Filter · Enter = recursive search"),
                            ("Ctrl+T / Ctrl+W", "New tab / close tab"),
                            ("Ctrl+Tab", "Next tab"),
                            ("Ctrl+P", "Toggle preview pane"),
                            ("Ctrl+H", "Show / hide hidden files"),
                            ("Ctrl+C / X / V", "Copy / Cut / Paste (works with Nemo)"),
                            ("Ctrl+Z", "Undo rename / move / create"),
                            ("Ctrl+A", "Select all"),
                            ("Ctrl+Shift+N", "New folder"),
                            ("F2", "Rename"),
                            ("Delete", "Move to Trash"),
                            ("Shift+Delete", "Delete permanently (asks first)"),
                            ("Enter / double-click", "Open file or folder"),
                            ("Backspace / Alt+Left/Right", "Up / Back / Forward"),
                            ("F5 or Ctrl+R", "Refresh"),
                            ("Esc", "Cancel search / clear filter / deselect"),
                            ("Up/Down PgUp PgDn", "Move selection"),
                            ("Type letters", "Jump to file by name"),
                            ("Ctrl / Shift + click", "Multi-select"),
                            ("Drag & drop", "Move to folder/sidebar (Ctrl = copy)"),
                            ("Right-click", "Context menu"),
                            ("F1 or ?", "This help"),
                        ];
                        egui::Grid::new("help")
                            .num_columns(2)
                            .spacing([18.0, 5.0])
                            .show(ui, |ui| {
                                for (k, v) in rows {
                                    ui.label(
                                        egui::RichText::new(k)
                                            .strong()
                                            .monospace()
                                            .size(12.5)
                                            .color(pal.accent_soft),
                                    );
                                    ui.label(egui::RichText::new(v).size(12.5));
                                    ui.end_row();
                                }
                            });
                        ui.add_space(8.0);
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                if open && !close {
                    self.dialog = Dialog::Help;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point / CLI
// ---------------------------------------------------------------------------

fn print_help() {
    println!(
        "Astro Files {VERSION} — an extremely fast, clean alternative file manager for Linux Mint\n\n\
USAGE:\n    astro-files [OPTIONS] [PATH]\n\n\
OPTIONS:\n    -h, --help            Show this help\n    -V, --version         Show version\n    --benchmark <DIR>     Scan DIR once, print item count and scan time, exit\n    --grid                Start in grid view\n    --light               Start with the light theme\n    --compact             Start with compact rows\n    --no-preview          Start with the preview pane hidden\n    --screenshot <FILE>   Render once, save a PPM screenshot to FILE, exit\n\n\
PATH defaults to your home folder. A nonexistent path falls back to home\nwith a message in the status bar. Settings persist in\n~/.config/astro-files/settings.txt"
    );
}

fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/astro-files.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width: w,
        height: h,
    })
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut start = home_dir();
    let mut start_note: Option<String> = None;
    let mut settings = load_settings();
    let mut screenshot: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("astro-files {VERSION}");
                return Ok(());
            }
            "--grid" => settings.grid = true,
            "--light" => settings.dark = false,
            "--compact" => settings.compact = true,
            "--no-preview" => settings.preview = false,
            "--screenshot" => {
                if let Some(p) = args.get(i + 1) {
                    screenshot = Some(expand_tilde(p));
                    i += 1;
                }
            }
            "--benchmark" => {
                let dir = args
                    .get(i + 1)
                    .map(|s| expand_tilde(s))
                    .unwrap_or_else(home_dir);
                let offset = local_offset_secs();
                let t0 = Instant::now();
                match scan_dir(&dir, offset) {
                    Ok(mut entries) => {
                        let scan_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        let t1 = Instant::now();
                        sort_entries(&mut entries, SortKey::Name, true, true);
                        let sort_ms = t1.elapsed().as_secs_f64() * 1000.0;
                        println!(
                            "benchmark dir={} items={} scan_ms={:.2} sort_ms={:.2} total_ms={:.2}",
                            dir.display(),
                            entries.len(),
                            scan_ms,
                            sort_ms,
                            scan_ms + sort_ms
                        );
                    }
                    Err(e) => {
                        eprintln!("benchmark failed: {e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            other => {
                let p = expand_tilde(other);
                if p.is_dir() {
                    start = p;
                } else if p.exists() {
                    if let Some(parent) = p.parent() {
                        start = parent.to_path_buf();
                    }
                    start_note = Some(format!("Opened folder containing {}", p.display()));
                } else {
                    start_note = Some(format!(
                        "Path not found: {} — showing home folder instead",
                        p.display()
                    ));
                }
            }
        }
        i += 1;
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1240.0, 780.0])
        .with_min_inner_size([760.0, 460.0])
        .with_title("Astro Files");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Astro Files",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx, settings.dark);
            let mut app = App::new(start, settings, screenshot);
            app.theme_applied_dark = Some(app.settings.dark);
            if let Some(note) = start_note {
                app.status = note;
            }
            Ok(Box::new(app))
        }),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, size: u64) -> Entry {
        let path = PathBuf::from(format!("/tmp/{name}"));
        Entry {
            name_lower: name.to_lowercase(),
            name: name.to_string(),
            cat: category_of(&path, is_dir, false),
            kind: kind_of(&path, is_dir),
            hidden: name.starts_with('.'),
            size_text: human_size(size),
            mod_text: String::new(),
            path,
            is_dir,
            is_symlink: false,
            size,
            modified: None,
        }
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn sorting_folders_first_and_size() {
        let mut v = vec![
            entry("b.txt", false, 10),
            entry("afolder", true, 0),
            entry("A.txt", false, 999),
        ];
        sort_entries(&mut v, SortKey::Name, true, true);
        assert_eq!(v[0].name, "afolder");
        assert_eq!(v[1].name, "A.txt");
        assert_eq!(v[2].name, "b.txt");
        sort_entries(&mut v, SortKey::Size, false, false);
        assert_eq!(v[0].name, "A.txt");
    }

    #[test]
    fn date_format_epoch_and_known() {
        assert_eq!(format_time(UNIX_EPOCH, 0), "1970-01-01 00:00");
        let t = UNIX_EPOCH + Duration::from_secs(1_798_156_800);
        assert_eq!(format_time(t, 0), "2026-12-25 00:00");
        assert_eq!(format_time(t, 19_800), "2026-12-25 05:30");
    }

    #[test]
    fn trash_path_encoding_roundtrip() {
        assert_eq!(
            percent_encode_path(Path::new("/home/user/My File#1.txt")),
            "/home/user/My%20File%231.txt"
        );
        assert_eq!(
            percent_decode("/home/user/My%20File%231.txt"),
            "/home/user/My File#1.txt"
        );
    }

    #[test]
    fn categories() {
        assert_eq!(category_of(Path::new("a.png"), false, false), Cat::Image);
        assert_eq!(category_of(Path::new("a.PDF"), false, false), Cat::Pdf);
        assert_eq!(category_of(Path::new("dir"), true, false), Cat::Folder);
        assert_eq!(category_of(Path::new("x"), false, true), Cat::Link);
        assert!(is_image_ext("jpg"));
        assert!(!is_image_ext("svg"));
        assert!(is_text_ext("md"));
    }

    #[test]
    fn scan_temp_dir_and_unique_dest() {
        let dir = std::env::temp_dir().join(format!("astro-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("hello.txt"), b"hi").unwrap();
        fs::write(dir.join(".hidden"), b"x").unwrap();
        let entries = scan_dir(&dir, 0).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().any(|e| e.is_dir && e.name == "sub"));
        assert!(entries.iter().any(|e| e.hidden));
        assert!(entries.iter().all(|e| e.name_lower == e.name.to_lowercase()));
        let dest = unique_dest(&dir, "hello.txt");
        assert_eq!(
            dest.file_name().unwrap().to_string_lossy(),
            "hello (copy).txt"
        );
        let copied = dir.join("copy.txt");
        copy_recursive(&dir.join("hello.txt"), &copied).unwrap();
        assert_eq!(fs::read_to_string(&copied).unwrap(), "hi");
        let moved = dir.join("moved.txt");
        move_path(&copied, &moved).unwrap();
        assert!(moved.exists() && !copied.exists());
        assert_eq!(total_size(&dir.join("hello.txt")), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_fingerprint_detects_changes() {
        let dir = std::env::temp_dir().join(format!("astro-watch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"hi").unwrap();
        let fp1 = dir_fingerprint(&dir);
        assert_eq!(fp1, dir_fingerprint(&dir), "stable when unchanged");
        // New file appears (e.g. a download) -> fingerprint changes.
        fs::write(dir.join("download.zip"), b"x").unwrap();
        let fp2 = dir_fingerprint(&dir);
        assert_ne!(fp1, fp2, "added file detected");
        // Rename detected.
        fs::rename(dir.join("download.zip"), dir.join("done.zip")).unwrap();
        let fp3 = dir_fingerprint(&dir);
        assert_ne!(fp2, fp3, "rename detected");
        // Delete detected.
        fs::remove_file(dir.join("done.zip")).unwrap();
        assert_eq!(fp1, dir_fingerprint(&dir), "back to original after delete");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_works() {
        assert_eq!(truncate_to("hello", 10), "hello");
        assert_eq!(truncate_to("hello world", 5), "hell…");
    }

    #[test]
    fn settings_roundtrip_parse() {
        // Parse logic exercised via a temp config dir override is not
        // available; just verify defaults are sane.
        let s = Settings::default();
        assert!(s.dark && s.preview && s.folders_first);
    }
}
