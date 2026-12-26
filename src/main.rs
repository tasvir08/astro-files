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

mod archive;
mod clipboard_x11;
mod content_search;
mod media2;
mod verify;
mod engine;
mod extras;
mod media;
mod search_index;
mod tools;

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

// Fixed chrome heights. These MUST stay exact: egui TopBottomPanel stores
// its height from the previous frame's content rect, so any content that
// allocates the panel's full height plus a little extra (the old toolbar
// row + progress bar) grows the panel every frame until it eats the
// sidebar and file list. That was the 2.1.0 copy-paste layout collapse.
const TAB_BAR_H: f32 = 40.0;
const TOOLBAR_H: f32 = 50.0;
const TOOLBAR_ROW_H: f32 = 36.0;
const STATUS_BAR_H: f32 = 28.0;
const SIDEBAR_W: f32 = 220.0;

/// Top/bottom chrome panel with a pinned height. exact_height also clamps
/// any corrupted persisted panel state back to size on the next launch.
fn fixed_height_panel(top: bool, id: &'static str, height: f32) -> egui::TopBottomPanel {
    let panel = if top {
        egui::TopBottomPanel::top(id)
    } else {
        egui::TopBottomPanel::bottom(id)
    };
    panel.resizable(false).exact_height(height)
}


/// Equal tab width (Nemo/Explorer style): tabs share the bar evenly,
/// shrink when many, never stretch past 208px for a short label.
/// Three-zone toolbar: nav+address left, search centred in the whole
/// toolbar (~340px), actions right. Returns (search_w, address_w).
/// Nav zone is 156px incl. spacing; address never below 160px, so on
/// narrow windows search is as centred as space allows, never shifting.
fn toolbar_layout(toolbar_w: f32) -> (f32, f32) {
    let search_w = if toolbar_w >= 1100.0 {
        340.0
    } else if toolbar_w >= 900.0 {
        (toolbar_w * 0.30).clamp(220.0, 340.0)
    } else {
        168.0
    };
    let address_w = ((toolbar_w - search_w) / 2.0 - 118.0).max(160.0);
    (search_w, address_w)
}

fn tab_width(available: f32, count: usize) -> f32 {
    if count == 0 { return 208.0; }
    // Reserve 38px for the + button and 2px gaps between tabs.
    let usable = available - 38.0 - (count as f32) * 2.0;
    (usable / count as f32).clamp(72.0, 208.0)
}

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
        // 3.0: darker neutral GREY shading, cool simple space.
        // No blue, no purple: silver-white accent on near-black greys.
        Pal {
            // 3.0.2 layered dark grey: each layer visibly separate,
            // not flat near-black. Still no blue, no purple.
            bg: rgb(0x14, 0x14, 0x14),
            panel: rgb(0x22, 0x22, 0x22),
            sidebar: rgb(0x1b, 0x1b, 0x1b),
            surface: rgb(0x2a, 0x2a, 0x2a),
            surface2: rgb(0x37, 0x37, 0x37),
            border: rgb(0x66, 0x66, 0x66),
            text: rgb(0xf5, 0xf5, 0xf5),
            muted: rgb(0xd0, 0xd0, 0xd0),
            faint: rgb(0xb8, 0xb8, 0xb8),
            accent: rgb(0xe9, 0xe9, 0xe9),
            accent_soft: rgb(0xf5, 0xf5, 0xf5),
            on_accent: rgb(0x14, 0x14, 0x14),
            hover: rgb(0x33, 0x33, 0x33),
            selected: rgb(0x48, 0x48, 0x48),
            danger: rgb(0xe8, 0x96, 0x8c),
        }
    } else {
        // 3.0 light: own clean grey shading, charcoal accent, no blue.
        Pal {
            // 3.0.2 light: much darker words, layers clearly separate
            // (sidebar darkest, main mid, boxes white), no blue/purple.
            bg: rgb(0xf0, 0xf0, 0xf0),
            panel: rgb(0xe3, 0xe3, 0xe3),
            sidebar: rgb(0xd7, 0xd7, 0xd7),
            surface: rgb(0xff, 0xff, 0xff),
            surface2: rgb(0xc9, 0xc9, 0xc9),
            border: rgb(0x87, 0x87, 0x87),
            text: rgb(0x0a, 0x0a, 0x0a),
            muted: rgb(0x2b, 0x2b, 0x2b),
            faint: rgb(0x3d, 0x3d, 0x3d),
            accent: rgb(0x1c, 0x1c, 0x1c),
            accent_soft: rgb(0x1c, 0x1c, 0x1c),
            on_accent: rgb(0xff, 0xff, 0xff),
            hover: rgb(0xc8, 0xc8, 0xc8),
            selected: rgb(0xb4, 0xb4, 0xb4),
            danger: rgb(0xa8, 0x2a, 0x1e),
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
    visuals.text_cursor.stroke.color = p.accent;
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
    visuals.menu_rounding = egui::Rounding::same(8.0);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, p.border);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(11.0, 7.0);
    style.spacing.menu_margin = egui::Margin::same(8.0);
    style.spacing.window_margin = egui::Margin::same(14.0);
    style.animation_time = 0.15;
    use egui::{FontFamily, FontId, TextStyle};
    style.text_styles = [
        (TextStyle::Heading, FontId::new(18.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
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
    group: u8, // 0 none, 1 type, 2 date
    verify_copy: bool, // hash-verify after copy (background, off default: slow)
    view_forced: bool, // --grid/--compact on the command line (not persisted)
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
            group: 0,
            verify_copy: false,
            view_forced: false,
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
                "group" => s.group = v.trim().parse().unwrap_or(0),
                "verify_copy" => s.verify_copy = b,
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
        "dark={}\ncompact={}\ngrid={}\nhidden={}\nfolders_first={}\npreview={}\nsort={}\nsort_asc={}\ngroup={}\nverify_copy={}\n",
        s.dark as u8,
        s.compact as u8,
        s.grid as u8,
        s.hidden as u8,
        s.folders_first as u8,
        s.preview as u8,
        sort,
        s.sort_asc as u8,
        s.group,
        s.verify_copy as u8,
    );
    let _ = fs::write(path, text);
}

/// Per-folder view: grid/list, compact, and sort remembered per path
/// (like Nemo/Explorer). Folders without an entry use the global default
/// from settings.txt. Persisted to folder-views.txt, most recent last,
/// capped so the file cannot grow without bound.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FolderView {
    grid: bool,
    compact: bool,
    sort_key: SortKey,
    sort_asc: bool,
}
impl FolderView {
    fn of(s: &Settings) -> Self {
        FolderView { grid: s.grid, compact: s.compact, sort_key: s.sort_key, sort_asc: s.sort_asc }
    }
    fn apply(&self, s: &mut Settings) {
        s.grid = self.grid;
        s.compact = self.compact;
        s.sort_key = self.sort_key;
        s.sort_asc = self.sort_asc;
    }
    fn sort_str(&self) -> &'static str {
        match self.sort_key {
            SortKey::Name => "name",
            SortKey::Size => "size",
            SortKey::Modified => "modified",
            SortKey::Type => "type",
        }
    }
}
const FOLDER_VIEWS_CAP: usize = 500;
fn folder_views_path() -> PathBuf {
    settings_path().parent().map(|p| p.join("folder-views.txt"))
        .unwrap_or_else(|| PathBuf::from("folder-views.txt"))
}
/// Lines: grid<TAB>compact<TAB>sort<TAB>asc<TAB>path (path last; it may
/// contain spaces but not tabs/newlines — such folders just don't persist).
fn parse_folder_views(text: &str) -> Vec<(PathBuf, FolderView)> {
    let mut out: Vec<(PathBuf, FolderView)> = Vec::new();
    for line in text.lines() {
        let mut it = line.splitn(5, '\t');
        let (Some(g), Some(c), Some(sort), Some(asc), Some(path)) =
            (it.next(), it.next(), it.next(), it.next(), it.next()) else { continue };
        if path.is_empty() { continue; }
        let view = FolderView {
            grid: g == "1",
            compact: c == "1",
            sort_key: match sort {
                "size" => SortKey::Size,
                "modified" => SortKey::Modified,
                "type" => SortKey::Type,
                _ => SortKey::Name,
            },
            sort_asc: asc == "1",
        };
        upsert_folder_view(&mut out, PathBuf::from(path), view);
    }
    out
}
fn serialize_folder_views(views: &[(PathBuf, FolderView)]) -> String {
    views.iter().map(|(p, v)| format!("{}\t{}\t{}\t{}\t{}\n",
        v.grid as u8, v.compact as u8, v.sort_str(), v.sort_asc as u8, p.display())).collect()
}
fn upsert_folder_view(views: &mut Vec<(PathBuf, FolderView)>, path: PathBuf, view: FolderView) {
    views.retain(|(p, _)| p != &path);
    views.push((path, view));
    if views.len() > FOLDER_VIEWS_CAP {
        views.drain(..views.len() - FOLDER_VIEWS_CAP);
    }
}
fn load_folder_views() -> Vec<(PathBuf, FolderView)> {
    fs::read_to_string(folder_views_path()).map(|t| parse_folder_views(&t)).unwrap_or_default()
}
fn save_folder_views(views: &[(PathBuf, FolderView)]) {
    let path = folder_views_path();
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    let _ = fs::write(path, serialize_folder_views(views));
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
    Package,
    Disk,
    Font,
    Text,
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
            Cat::Package => "⬢",
            Cat::Disk => "◉",
            Cat::Font => "A",
            Cat::Text => "≡",
            Cat::Link => "🔗",
            Cat::File => "📄",
        }
    }
    fn color(self) -> egui::Color32 {
        match self {
            Cat::Folder => rgb(0xc2, 0x9a, 0x5e),
            Cat::Image => rgb(0x6f, 0x96, 0xa3),
            Cat::Audio => rgb(0xc0, 0x7a, 0x9a),
            Cat::Video => rgb(0xc9, 0x6a, 0x5e),
            Cat::Archive => rgb(0xc0, 0x8a, 0x52),
            Cat::Pdf => rgb(0xc6, 0x5a, 0x54),
            Cat::Doc => rgb(0x7a, 0x8a, 0x9c),
            Cat::Sheet => rgb(0x6a, 0x9a, 0x72),
            Cat::Slides => rgb(0xc9, 0x7e, 0x52),
            Cat::Code => rgb(0x6f, 0xa3, 0xa8),
            Cat::Exec => rgb(0x8a, 0x8a, 0x92),
            Cat::Package => rgb(0xb0, 0x6a, 0x5e),
            Cat::Disk => rgb(0x7a, 0x8a, 0x94),
            Cat::Font => rgb(0xa8, 0x8a, 0x6a),
            Cat::Text => rgb(0x9a, 0x9a, 0xa2),
            Cat::Link => rgb(0x7a, 0xa8, 0x9c),
            Cat::File => rgb(0x8f, 0x8f, 0x96),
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
    parent_text: String,
}

enum Msg {
    ScanDone {
        gen: u64,
        entries: Vec<Entry>,
        error: Option<String>,
    },
    SearchBatch {
        gen: u64,
        entries: Vec<Entry>,
    },
    SearchDone {
        gen: u64,
        truncated: bool,
        /// Result cap that produced `truncated` (content search stops
        /// at 10,000, plain name search at 100,000) for the message.
        limit: usize,
    },
    OpProgress {
        label: String,
        frac: f32,
        snap: Option<engine::ProgressSnap>,
    },
    OpDone {
        label: String,
        error: Option<String>,
        undo: Option<Undo>,
        refresh: bool,
        /// Source paths of a cut-paste that fully succeeded: the cut
        /// clipboard is stale now and must be cleared.
        clear_cut: Option<Vec<PathBuf>>,
    },
    /// Undo/redo finished. `inverse` is pushed to the opposite stack only
    /// when the operation actually changed something; `restore` puts the
    /// original entry back when nothing was done.
    UndoDone {
        label: String,
        error: Option<String>,
        redo: bool,
        inverse: Option<Undo>,
        restore: Option<Undo>,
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
    IndexReady,
    GitReady { cwd: PathBuf, info: Option<extras::GitInfo> },
    FolderSizes { cwd: PathBuf, sizes: HashMap<PathBuf, u64> },
    DiskUsage { rows: Vec<(PathBuf, u64, bool)> },
    ArchiveListed { gen: u64, entries: Result<Vec<archive::ArchiveEntry>, String> },
    BenchmarkDone { text: String },
    Toast { label: String, error: bool },
    NavigateTo(PathBuf),
    Pane2Scan { cwd: PathBuf, entries: Vec<Entry> },
    Duplicates { groups: Vec<tools::DupGroup> },
    Checksum { path: PathBuf, result: Result<(String, String), String> },
    DevicesReady { devices: Vec<extras::Device>, mounts: Vec<(String, PathBuf)> },
    DeviceMounted { device: PathBuf, result: Result<PathBuf, String> },
    DeviceUnmounted { device: PathBuf, label: String, result: Result<(), String> },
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
    Trash { originals: Vec<PathBuf> },
    BulkRename { pairs: Vec<(PathBuf, PathBuf)> },
}

fn undo_label(u: &Undo) -> String {
    match u {
        Undo::Rename { from, to } => format!("Rename {} \u{2192} {}", file_name_of(from), file_name_of(to)),
        Undo::Move { pairs } => format!("Move {} item(s)", pairs.len()),
        Undo::Created { paths } => format!("Create {} item(s)", paths.len()),
        Undo::Trash { originals } => format!("Move {} item(s) to Trash", originals.len()),
        Undo::BulkRename { pairs } => format!("Bulk rename {} item(s)", pairs.len()),
    }
}
fn file_name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// GVfs FUSE mounts dir for this user (/run/user/$UID/gvfs).
fn gvfs_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{uid}/gvfs"))
}

/// Normalise a Connect-to-Server address; None = unsupported scheme.
fn server_uri(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() { return None; }
    if let Some((scheme, rest)) = t.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if ["smb", "sftp", "ftp", "dav", "davs", "ssh", "nfs"].contains(&scheme.as_str())
            && !rest.trim().is_empty() {
            return Some(format!("{scheme}://{}", rest.trim()));
        }
        return None;
    }
    Some(format!("smb://{t}"))
}

// -- single instance -----------------------------------------------------
fn open_request_path() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cache"));
    cache.join("astro-files").join("open-request")
}
fn instance_lock_path() -> PathBuf {
    // XDG_RUNTIME_DIR is per-user, mode 0700, cleared on logout: the
    // right home for a lock. /tmp is only a fallback (and then the
    // O_NOFOLLOW open below stops symlink games there).
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() && !dir.as_os_str().is_empty() {
            return dir.join("astro-files.lock");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/astro-files-{uid}.lock"))
}
enum LockOutcome {
    /// We hold the lock; keep the file alive for the process lifetime.
    Acquired(fs::File),
    /// Another live instance holds it.
    Held,
    /// The lock could not even be attempted (permissions, symlink,
    /// missing dir). NOT the same as Held: there may be no instance
    /// to hand off to, so the caller must still open a window.
    Failed,
}
/// Try an exclusive non-blocking flock, refusing to follow symlinks.
fn try_lock(path: &Path) -> LockOutcome {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = match fs::OpenOptions::new()
        .create(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return LockOutcome::Failed,
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        LockOutcome::Acquired(file)
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
        LockOutcome::Held
    } else {
        LockOutcome::Failed
    }
}
enum Instance { Primary(Option<fs::File>), Secondary }
/// Second launch hands its path to the running instance and exits.
fn single_instance(start: &Path) -> Instance {
    if std::env::var_os("ASTRO_ALLOW_MULTI").is_some() {
        return Instance::Primary(None);
    }
    match try_lock(&instance_lock_path()) {
        LockOutcome::Acquired(file) => {
            let _ = fs::remove_file(open_request_path()); // stale request
            Instance::Primary(Some(file))
        }
        LockOutcome::Held => {
            let req = open_request_path();
            if let Some(parent) = req.parent() { let _ = fs::create_dir_all(parent); }
            let _ = fs::write(&req, start.display().to_string());
            Instance::Secondary
        }
        // Locking itself failed: run standalone rather than handing
        // off to an instance that may not exist and exiting silently.
        LockOutcome::Failed => Instance::Primary(None),
    }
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
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "svg" | "webp" | "ico" | "tif" | "tiff" | "heic" | "avif" | "raw" | "psd" | "xcf" => {
            Cat::Image
        }
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "wma" | "mid" | "midi" => Cat::Audio,
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "mpg" | "mpeg" | "m4v" | "3gp" => Cat::Video,
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "tgz" | "lz4" | "cab" => Cat::Archive,
        "deb" | "rpm" | "apk" | "msi" | "flatpak" | "snap" => Cat::Package,
        "iso" | "img" | "dmg" | "vmdk" | "qcow2" => Cat::Disk,
        "ttf" | "otf" | "woff" | "woff2" | "fon" => Cat::Font,
        "pdf" => Cat::Pdf,
        "txt" | "md" | "log" | "ini" | "cfg" | "conf" => Cat::Text,
        "rtf" | "odt" | "doc" | "docx" | "epub" | "tex" => Cat::Doc,
        "xls" | "xlsx" | "ods" | "csv" | "tsv" | "xlsm" => Cat::Sheet,
        "ppt" | "pptx" | "odp" | "key" => Cat::Slides,
        "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "java" | "go" | "sh" | "html"
        | "css" | "json" | "toml" | "yaml" | "yml" | "xml" | "jsx" | "tsx" | "rb" | "php" | "swift" | "kt" | "lua" | "sql" | "lock" => Cat::Code,
        "exe" | "bin" | "appimage" | "run" | "dll" | "so" | "dylib" | "com" | "bat" | "ps1" => Cat::Exec,
        _ => Cat::File,
    }
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "svgz" | "ico" | "tif" | "tiff" | "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv" | "mpg" | "mpeg" | "3gp" | "flv" | "ts" | "m2ts" | "ogv" | "mp3" | "flac" | "ogg" | "m4a")
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt" | "md" | "log" | "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "java"
            | "go" | "sh" | "html" | "css" | "json" | "toml" | "yaml" | "yml" | "xml" | "jsx" | "tsx" | "rb" | "php" | "swift" | "kt" | "lua" | "sql" | "lock" | "csv"
            | "ini" | "cfg" | "conf" | "desktop" | "gitignore" | "svg" | ""
    )
}

fn kind_of(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "Folder".to_string();
    }
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
    let lower = name.to_lowercase();
    for (suffix, label) in [
        (".tar.gz", "Archive"), (".tar.xz", "Archive"), (".tar.bz2", "Archive"),
        (".pdf", "PDF document"), (".deb", "Package"), (".zip", "Archive"),
        (".7z", "Archive"), (".rar", "Archive"), (".iso", "Disk image"),
        (".png", "Image"), (".jpg", "Image"), (".jpeg", "Image"), (".webp", "Image"),
        (".gif", "Image"), (".svg", "Image"), (".mp3", "Audio"), (".flac", "Audio"),
        (".wav", "Audio"), (".mp4", "Video"), (".mkv", "Video"), (".webm", "Video"),
        (".txt", "Text"), (".md", "Text"), (".rs", "Code"), (".py", "Code"),
        (".js", "Code"), (".ts", "Code"), (".html", "Web page"), (".css", "Code"),
        (".doc", "Document"), (".docx", "Document"), (".xls", "Spreadsheet"),
        (".xlsx", "Spreadsheet"), (".ppt", "Presentation"), (".pptx", "Presentation"),
        (".apk", "Android app"), (".appimage", "App"), (".sh", "Script"),
    ] {
        if lower.ends_with(suffix) { return label.to_string(); }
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
        parent_text: path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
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

/// Natural name order: file2 < file10 (digit runs compare by value).
/// Allocation-free; equal values fall back to plain order (file02/file2).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut ai, mut bi) = (a.char_indices().peekable(), b.char_indices().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some((_, ca)), Some((_, cb))) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    fn run<'a>(it: &mut std::iter::Peekable<std::str::CharIndices<'a>>, s: &'a str) -> &'a str {
                        let start = it.peek().map(|(i, _)| *i).unwrap_or(s.len());
                        let mut end = start;
                        while let Some((i, c)) = it.peek().copied() {
                            if !c.is_ascii_digit() { break; }
                            end = i + c.len_utf8();
                            it.next();
                        }
                        &s[start..end]
                    }
                    let (ra, rb) = (run(&mut ai, a), run(&mut bi, b));
                    let (ta, tb) = (ra.trim_start_matches('0'), rb.trim_start_matches('0'));
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Ordering::Equal { return ord; }
                } else {
                    if ca != cb { return ca.cmp(&cb); }
                    ai.next(); bi.next();
                }
            }
        }
    }
}

fn sort_entries(entries: &mut [Entry], key: SortKey, ascending: bool, folders_first: bool) {
    // No allocations in the comparator: name_lower is precomputed.
    entries.sort_unstable_by(|a, b| {
        if folders_first && a.is_dir != b.is_dir {
            return if a.is_dir {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        let ord = match key {
            SortKey::Name => natural_cmp(&a.name_lower, &b.name_lower),
            SortKey::Size => a.size.cmp(&b.size).then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
            SortKey::Modified => a.modified.cmp(&b.modified).then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
            SortKey::Type => a.kind.cmp(&b.kind).then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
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
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16) {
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

/// Outcome of a trash operation: which originals actually landed in
/// the Trash (undo covers exactly those) plus any error text.
struct TrashOutcome {
    trashed: Vec<PathBuf>,
    error: Option<String>,
}

/// Move paths to Trash. Prefers `gio trash` (what Mint/Nemo use), falls
/// back to the freedesktop Trash spec manually. `gio` can partially
/// succeed (some items trashed, then an error): the fallback must only
/// retry paths that still exist, never re-trash the ones already gone.
fn trash_paths_report(paths: &[PathBuf]) -> TrashOutcome {
    let mut errors: Vec<String> = Vec::new();
    let mut existing: Vec<PathBuf> = Vec::new();
    for p in paths {
        if p.symlink_metadata().is_ok() {
            existing.push(p.clone());
        } else {
            errors.push(format!("{}: no longer exists", p.display()));
        }
    }
    if existing.is_empty() {
        return TrashOutcome {
            trashed: Vec::new(),
            error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
        };
    }
    let gio_ok = Command::new("gio")
        .arg("trash")
        .args(&existing)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|st| st.success())
        .unwrap_or(false);
    if gio_ok {
        return TrashOutcome {
            trashed: existing,
            error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
        };
    }
    // gio failed or partially succeeded: whatever is gone was trashed
    // by gio; only the still-existing remainder goes to the fallback.
    let (mut trashed, remaining): (Vec<PathBuf>, Vec<PathBuf>) = existing
        .into_iter()
        .partition(|p| p.symlink_metadata().is_err());
    if remaining.is_empty() {
        // Everything actually landed despite gio's exit code.
        return TrashOutcome {
            trashed,
            error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
        };
    }
    let trash = extras::trash_dir();
    let files_dir = trash.join("files");
    let info_dir = trash.join("info");
    if let Err(e) = fs::create_dir_all(&files_dir).and_then(|()| fs::create_dir_all(&info_dir)) {
        errors.push(e.to_string());
        return TrashOutcome { trashed, error: Some(errors.join("; ")) };
    }
    let stamp = Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "1970-01-01T00:00:00".to_string());
    for p in &remaining {
        match manual_trash_one(p, &files_dir, &info_dir, &stamp) {
            Ok(()) => trashed.push(p.clone()),
            Err(e) => errors.push(e),
        }
    }
    TrashOutcome {
        trashed,
        error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
    }
}

/// Freedesktop-spec trash for one path. The .trashinfo is written
/// first (so a crash never leaves an orphan file), but removed again
/// if the move fails (so a failed item leaves no orphan info either).
/// Path= is the absolute lexical path: a symlink stays a symlink.
fn manual_trash_one(p: &Path, files_dir: &Path, info_dir: &Path, stamp: &str) -> Result<(), String> {
    let base = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let mut dest = files_dir.join(&base);
    let mut n = 1;
    while dest.symlink_metadata().is_ok()
        || info_dir
            .join(format!(
                "{}.trashinfo",
                dest.file_name().unwrap().to_string_lossy()
            ))
            .symlink_metadata()
            .is_ok()
    {
        dest = files_dir.join(format!("{base}.{n}"));
        n += 1;
    }
    let info = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(&absolute_lexical(p)),
        stamp
    );
    let info_path = info_dir.join(format!(
        "{}.trashinfo",
        dest.file_name()
            .unwrap_or(OsStr::new("file"))
            .to_string_lossy()
    ));
    fs::write(&info_path, info).map_err(|e| e.to_string())?;
    if let Err(e) = move_path(p, &dest) {
        let _ = fs::remove_file(&info_path);
        return Err(e);
    }
    Ok(())
}

fn trash_paths(paths: &[PathBuf]) -> Result<(), String> {
    match trash_paths_report(paths).error {
        None => Ok(()),
        Some(e) => Err(e),
    }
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
/// No-overwrite throughout: files are created with create_new, symlinks
/// are recreated as symlinks, special files (fifo/device/socket) are
/// refused rather than opened. Each file is fsynced before returning so
/// a move fallback can delete the source safely.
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
        match fs::create_dir(dst) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Accept only a real directory, never a symlink to one.
                let m = fs::symlink_metadata(dst).map_err(|e| e.to_string())?;
                if !m.is_dir() || m.file_type().is_symlink() {
                    return Err(format!("{} already exists; refusing to overwrite", dst.display()));
                }
            }
            Err(e) => return Err(e.to_string()),
        }
        for item in fs::read_dir(src).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            copy_recursive_progress(&item.path(), &dst.join(item.file_name()), done, total, progress)?;
        }
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(meta.permissions().mode() & 0o777));
        engine::fsync_dir(dst);
    } else if meta.is_file() {
        let mut input = fs::File::open(src).map_err(|e| e.to_string())?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
            .map_err(|e| format!("{}: {e}", dst.display()))?;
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
        // Source changed during copy: refuse, so a move keeps the source.
        let now = input.metadata().map_err(|e| e.to_string())?;
        if now.len() != meta.len() || now.modified().ok() != meta.modified().ok() {
            return Err(format!("{} changed during copy; copy discarded", src.display()));
        }
        let _ = output.set_permissions(fs::Permissions::from_mode(meta.permissions().mode() & 0o777));
        output.sync_all().map_err(|e| e.to_string())?;
    } else {
        return Err(format!("{}: special file, refusing to copy", src.display()));
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let mut done = 0u64;
    copy_recursive_progress(src, dst, &mut done, 0, &|_| {})
}

/// Move one item, never overwriting. Same-filesystem rename first; the
/// copy+delete fallback runs ONLY on EXDEV (cross-filesystem) — any other
/// rename failure is reported, not papered over by merging into the
/// destination and deleting the source.
fn move_path(src: &Path, dst: &Path) -> Result<(), String> {
    if dst.symlink_metadata().is_ok() {
        return Err(format!("{} already exists; refusing to overwrite", dst.display()));
    }
    match fs::rename(src, dst) {
        Ok(()) => {
            if let Some(p) = src.parent() { engine::fsync_dir(p); }
            if let Some(p) = dst.parent() { engine::fsync_dir(p); }
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_recursive(src, dst)
                .map_err(|e| format!("{e} (incomplete copy kept at {})", dst.display()))?;
            if let Some(p) = dst.parent() { engine::fsync_dir(p); }
            remove_path(src)?;
            if let Some(p) = src.parent() { engine::fsync_dir(p); }
            Ok(())
        }
        Err(e) => Err(format!("{}: could not move ({e})", src.display())),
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
    // symlink_metadata, not exists(): a broken symlink still occupies
    // the name and must not be handed out as a free destination.
    let first = dir.join(name);
    if first.symlink_metadata().is_err() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let cand = dir.join(format!("{stem} (copy){ext}"));
    if cand.symlink_metadata().is_err() {
        return cand;
    }
    for n in 2..10_000 {
        let cand = dir.join(format!("{stem} (copy {n}){ext}"));
        if cand.symlink_metadata().is_err() {
            return cand;
        }
    }
    dir.join(format!("{stem} (copy {}){ext}", std::process::id()))
}

/// Create a new empty file, refusing if anything (including a broken
/// symlink) already occupies the name. Never truncates, never writes
/// through a symlink.
fn create_new_file(path: &Path) -> Result<(), String> {
    if path.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", path.display()));
    }
    fs::OpenOptions::new().write(true).create_new(true).open(path)
        .map(|_| ()).map_err(|e| e.to_string())
}

/// Move an existing destination aside before a replace-paste. On failure
/// the destination is left exactly as it was — never deleted as a
/// fallback — and the caller skips that item.
fn prepare_replace(dest_dir: &Path, dst: &Path, name: &str) -> Result<PathBuf, String> {
    let backup = unique_dest(dest_dir, &format!(".{name}.astro-backup"));
    fs::rename(dst, &backup)
        .map(|()| backup)
        .map_err(|e| format!("{name}: could not set existing item aside ({e}); item skipped, nothing changed"))
}

/// Settle replace backups, one item at a time from that item's own
/// result: success deletes the backup; failure/cancel restores it.
/// A partial new item at `dst` is renamed aside (kept, as
/// `.{name}.astro-incomplete`), never deleted, before restoring.
/// If restoring is impossible the backup is kept and its path reported.
fn settle_backups(backups: Vec<(PathBuf, PathBuf, bool)>) -> Vec<String> {
    let mut errors = Vec::new();
    for (backup, dst, ok) in backups {
        if ok {
            if let Err(e) = remove_path(&backup) {
                errors.push(format!("old copy kept at {} (could not delete: {e})", backup.display()));
            }
            continue;
        }
        if dst.symlink_metadata().is_ok() {
            let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "item".into());
            let aside = unique_dest(dst.parent().unwrap_or(Path::new("/")), &format!(".{name}.astro-incomplete"));
            if let Err(e) = fs::rename(&dst, &aside) {
                errors.push(format!(
                    "could not restore {} ({e}); original kept at {}, incomplete copy at {}",
                    dst.display(), backup.display(), dst.display()));
                continue;
            }
            errors.push(format!("incomplete copy kept at {}", aside.display()));
        }
        if let Err(e) = fs::rename(&backup, &dst) {
            errors.push(format!("could not restore {} ({e}); original kept at {}", dst.display(), backup.display()));
        }
    }
    errors
}

/// Execute an undo/redo entry with a strict no-overwrite rule: every
/// target is validated with symlink_metadata (broken symlinks count as
/// occupying the name) before anything moves. Returns the result and
/// the inverse entry for whatever actually changed — `None` when
/// nothing changed, so the caller can restore the original entry
/// instead of pushing an inverse for work that never happened.
fn execute_undo(undo: &Undo) -> (Result<(), String>, Option<Undo>) {
    match undo {
        Undo::Rename { from, to } => {
            if to.symlink_metadata().is_err() {
                return (Err(format!("{} no longer exists", to.display())), None);
            }
            if from.symlink_metadata().is_ok() {
                return (Err(format!("{} already exists; refusing to overwrite", from.display())), None);
            }
            match fs::rename(to, from) {
                Ok(()) => (Ok(()), Some(Undo::Rename { from: to.clone(), to: from.clone() })),
                Err(e) => (Err(e.to_string()), None),
            }
        }
        Undo::Move { pairs } => {
            // Validate all first: no partial undo because item 3 collides.
            for (orig, cur) in pairs {
                if cur.symlink_metadata().is_err() {
                    return (Err(format!("{} no longer exists", cur.display())), None);
                }
                if orig.symlink_metadata().is_ok() {
                    return (Err(format!("{} already exists; refusing to overwrite", orig.display())), None);
                }
            }
            let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
            let mut result = Ok(());
            for (orig, cur) in pairs.iter().rev() {
                match move_path(cur, orig) {
                    Ok(()) => done.push((orig.clone(), cur.clone())),
                    Err(e) => { result = Err(e); break; }
                }
            }
            let inverse = if done.is_empty() { None } else {
                Some(Undo::Move { pairs: done.iter().map(|(a, b)| (b.clone(), a.clone())).collect() })
            };
            (result, inverse)
        }
        Undo::Created { paths } => {
            for p in paths {
                if p.symlink_metadata().is_err() {
                    return (Err(format!("{} no longer exists", p.display())), None);
                }
            }
            let mut done = Vec::new();
            let mut result = Ok(());
            for p in paths {
                match trash_paths(std::slice::from_ref(p)) {
                    Ok(()) => done.push(p.clone()),
                    Err(e) => { result = Err(e); break; }
                }
            }
            let inverse = if done.is_empty() { None } else { Some(Undo::Trash { originals: done }) };
            (result, inverse)
        }
        Undo::Trash { originals } => {
            let (restored, errors) = extras::restore_by_originals_report(originals);
            let inverse = if restored.is_empty() { None } else { Some(Undo::Created { paths: restored }) };
            if errors.is_empty() { (Ok(()), inverse) } else { (Err(errors.join("; ")), inverse) }
        }
        Undo::BulkRename { pairs } => {
            let currents: HashSet<&Path> = pairs.iter().map(|(_, b)| b.as_path()).collect();
            for (orig, cur) in pairs {
                if cur.symlink_metadata().is_err() {
                    return (Err(format!("{} no longer exists", cur.display())), None);
                }
                if orig.symlink_metadata().is_ok() && !currents.contains(orig.as_path()) {
                    return (Err(format!("{} already exists; refusing to overwrite", orig.display())), None);
                }
            }
            let plan: Vec<(PathBuf, PathBuf, Option<String>)> =
                pairs.iter().map(|(a, b)| (b.clone(), a.clone(), None)).collect();
            match extras::bulk_rename_execute(&plan) {
                Ok(_) => (Ok(()), Some(Undo::BulkRename {
                    pairs: pairs.iter().map(|(a, b)| (b.clone(), a.clone())).collect(),
                })),
                // bulk_rename_execute rolls back, so nothing changed.
                Err(e) => (Err(e), None),
            }
        }
    }
}

/// Apps that declare they can open this file's type (from .desktop
/// MimeType lists). Returns (display name, Exec line).
fn open_with_apps(path: &Path) -> Vec<(String, String)> {
    let mime = Command::new("xdg-mime")
        .args(["query", "filetype"])
        .arg(path)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let mut apps: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in [
        home_dir().join(".local/share/applications"),
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
    ] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x != "desktop").unwrap_or(true) { continue; }
            let Ok(text) = fs::read_to_string(&p) else { continue };
            let mut name = String::new();
            let mut exec = String::new();
            let mut mimes = String::new();
            let mut nodisplay = false;
            let mut in_entry = false;
            for line in text.lines() {
                if line.starts_with('[') { in_entry = line == "[Desktop Entry]"; continue; }
                if !in_entry { continue; }
                if let Some(v) = line.strip_prefix("Name=") { if name.is_empty() { name = v.to_string(); } }
                else if let Some(v) = line.strip_prefix("Exec=") { exec = v.to_string(); }
                else if let Some(v) = line.strip_prefix("MimeType=") { mimes = v.to_string(); }
                else if line == "NoDisplay=true" { nodisplay = true; }
            }
            if nodisplay || name.is_empty() || exec.is_empty() { continue; }
            if !mime.is_empty() && !mimes.split(';').any(|m| m == mime) { continue; }
            if seen.insert(name.clone()) {
                apps.push((name, exec));
            }
        }
    }
    apps.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    apps.truncate(24);
    apps
}

fn launch_exec(exec: &str, path: &Path) {
    // Minimal Exec handling: strip field codes, append the file.
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in exec.chars() {
        match ch {
            '"' => quoted = !quoted,
            ' ' if !quoted => { if !cur.is_empty() { parts.push(std::mem::take(&mut cur)); } }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() { parts.push(cur); }
    let mut args: Vec<String> = Vec::new();
    let mut placed = false;
    for part in parts.into_iter().skip(1) {
        if part == "%f" || part == "%F" || part == "%u" || part == "%U" {
            args.push(path.display().to_string());
            placed = true;
        } else if !part.starts_with('%') {
            args.push(part);
        }
    }
    if !placed { args.push(path.display().to_string()); }
    let prog = exec.split_whitespace().next().unwrap_or("xdg-open");
    let _ = Command::new(prog)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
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
fn publish_files_to_system_clipboard(paths: &[PathBuf], cut: bool) -> bool {
    let mut gnome = String::from(if cut { "cut\n" } else { "copy\n" });
    let mut uri_list = String::new();
    let mut text = String::new();
    for p in paths {
        gnome.push_str("file://");
        gnome.push_str(&percent_encode_path(p));
        gnome.push('\n');
        uri_list.push_str("file://");
        uri_list.push_str(&percent_encode_path(p));
        uri_list.push_str("\r\n");
        text.push_str(&p.display().to_string());
        text.push('\n');
    }
    // Native X11 owner serving gnome + uri-list + text from one owner.
    // The text target is essential: egui-winit only delivers Ctrl+V
    // (Event::Paste) when the clipboard holds non-empty text.
    if clipboard_x11::publish(clipboard_x11::Payloads { gnome: gnome.clone(), uri_list, text }) {
        return true;
    }
    // Fallback (Wayland / no X11): wl-copy / xclip, gnome format only.
    // Caller then also copy_text()s so Ctrl+V still reaches the app.
    let attempts: [(&str, &[&str]); 2] = [
        ("wl-copy", &["--type", "x-special/gnome-copied-files"]),
        ("xclip", &["-selection", "clipboard", "-t", "x-special/gnome-copied-files"]),
    ];
    for (prog, args) in attempts {
        if let Ok(mut child) = Command::new(prog).args(args)
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(gnome.as_bytes());
            }
            std::thread::sleep(Duration::from_millis(30));
            if child.try_wait().ok().flatten().is_none() {
                return false; // gnome only, no text target
            }
        }
    }
    false
}

/// Read files published by another file manager (Nemo etc.), if any.
/// Returns (paths, is_cut). Best-effort, with a hard timeout.
fn read_files_from_system_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    // Native X11 read first (no xclip needed on Mint).
    for target in ["x-special/gnome-copied-files", "text/uri-list"] {
        if let Some(text) = clipboard_x11::read(target) {
            if let Some(v) = parse_copied_files(&text) {
                return Some(v);
            }
        }
    }
    let attempts: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--type", "x-special/gnome-copied-files"]),
        ("xclip", &["-selection", "clipboard", "-t", "x-special/gnome-copied-files", "-o"]),
    ];
    for (prog, args) in attempts {
        let out = Command::new("timeout").arg("1").arg(prog).args(args)
            .stderr(Stdio::null()).output();
        if let Ok(out) = out {
            if out.status.success() {
                if let Some(v) = parse_copied_files(&String::from_utf8_lossy(&out.stdout)) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Parse gnome-copied-files ("copy\nfile://…") or text/uri-list.
fn parse_copied_files(text: &str) -> Option<(Vec<PathBuf>, bool)> {
    let mut lines = text.lines();
    let first = lines.next()?;
    let (cut, first_is_uri) = match first.trim() {
        "cut" => (true, false),
        "copy" => (false, false),
        l if l.starts_with("file://") => (false, true),
        _ => return None,
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    if first_is_uri {
        paths.push(PathBuf::from(percent_decode(first.trim().strip_prefix("file://")?)));
    }
    paths.extend(lines
        .filter_map(|l| l.trim().strip_prefix("file://"))
        .map(|l| PathBuf::from(percent_decode(l.trim()))));
    paths.retain(|p| p.exists());
    if paths.is_empty() { None } else { Some((paths, cut)) }
}

/// Decode + downscale an image for thumbnail/preview. Runs on worker
/// threads only. Skips absurdly large sources.
fn decode_thumbnail(path: &Path, max_px: u32) -> Option<(usize, usize, Vec<u8>)> {
    if ext_lower(path) == "pdf" {
        let png = media::pdf_first_page_png(path, 900).ok()?;
        return decode_thumbnail(&png, max_px);
    }
    if media2::is_svg_path(path) {
        return media2::svg_thumbnail(path, max_px).ok();
    }
    if media2::is_video_path(path) {
        return media2::video_thumbnail(path, max_px).ok();
    }
    if media2::is_audio_path(path) {
        if let Ok(img) = media2::audio_cover_thumbnail(path, max_px) {
            return Some(img);
        }
    }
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

/// Plain-English version of an io error (no raw "(os error 13)").
fn friendly_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        PermissionDenied => "permission denied".to_string(),
        NotFound => "file not found".to_string(),
        AlreadyExists => "already exists".to_string(),
        StorageFull => "disk is full".to_string(),
        ReadOnlyFilesystem => "read-only filesystem".to_string(),
        _ => {
            let msg = e.to_string();
            msg.split(" (os error").next().unwrap_or(&msg).to_string()
        }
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

/// "1 item" / "2 items" — never "1 items".
fn item_count_label(n: usize) -> String {
    if n == 1 { "1 item".to_string() } else { format!("{n} items") }
}

/// 10000 -> "10,000" for user-facing limits.
fn format_count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

/// Push with a hard cap, dropping the oldest entry. Returns the depth
/// AFTER the cap is applied (what a toast's Undo button must match).
fn capped_push<T>(stack: &mut Vec<T>, item: T, cap: usize) -> usize {
    stack.push(item);
    while stack.len() > cap && !stack.is_empty() {
        stack.remove(0);
    }
    stack.len()
}

/// Validate a rename/new name WITHOUT trimming: leading/trailing spaces
/// are part of the name the user typed. Only a truly empty (or
/// whitespace-only) name, a path separator, NUL, "." or ".." is invalid.
fn validate_new_name(name: &str) -> Result<&str, &'static str> {
    if name.trim().is_empty() {
        Err("Name cannot be empty")
    } else if name.contains('/') || name.contains('\0') {
        Err("Name cannot contain /")
    } else if name == "." || name == ".." {
        Err("Name cannot be . or ..")
    } else {
        Ok(name)
    }
}

/// Redact the password in any `scheme://user:pass@host` URI inside `s`
/// (toasts and error text must never echo credentials).
fn redact_uri_password(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("://") {
        let auth_start = pos + 3;
        let tail = &rest[auth_start..];
        let auth_end = tail.find(|c| c == '/' || c == '?' || c == '#' || c == ' ' || c == '\t')
            .unwrap_or(tail.len());
        let authority = &tail[..auth_end];
        match (authority.find(':'), authority.rfind('@')) {
            (Some(colon), Some(at)) if colon < at => {
                out.push_str(&rest[..auth_start + colon + 1]);
                out.push_str("\u{2022}\u{2022}\u{2022}");
                rest = &tail[at..];
            }
            _ => {
                out.push_str(&rest[..auth_start]);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Absolute path WITHOUT resolving symlinks (canonicalize would turn a
/// trashed symlink's Path= into its target, so restore would recreate
/// the wrong thing). Relative paths are anchored at the cwd; "." and
/// ".." are folded lexically, the final component is kept as-is.
fn absolute_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            c => out.push(c.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from("/") } else { out }
}

/// `.../Trash/files/<name>` -> `.../Trash/info/<name>.trashinfo`.
fn trash_info_for(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.file_name()? != "files" { return None; }
    let trash = parent.parent()?;
    if trash.file_name()? != "Trash" { return None; }
    let name = path.file_name()?.to_string_lossy();
    Some(trash.join("info").join(format!("{name}.trashinfo")))
}

/// Which crumbs to show so the LAST crumb is never clipped: drop middle
/// crumbs behind one "…" first; ellipsize the last crumb only when it
/// alone is wider than the bar. `widths` are full button widths,
/// `sep` the separator+spacing width between crumbs.
#[derive(Debug, PartialEq)]
struct CrumbPlan {
    /// Indices into the crumb list to render, in order.
    indices: Vec<usize>,
    /// Render a "…" between indices[0] and indices[1].
    ellipsis: bool,
    /// Max button width for the last crumb (ellipsize it to fit).
    last_max_w: Option<f32>,
}
fn plan_breadcrumbs(widths: &[f32], avail: f32, sep: f32, ellipsis_w: f32) -> CrumbPlan {
    let n = widths.len();
    if n == 0 {
        return CrumbPlan { indices: Vec::new(), ellipsis: false, last_max_w: None };
    }
    let total: f32 = widths.iter().sum::<f32>() + sep * (n - 1) as f32;
    if total <= avail {
        return CrumbPlan { indices: (0..n).collect(), ellipsis: false, last_max_w: None };
    }
    let last = n - 1;
    if widths[last] > avail {
        // Last alone too wide: it is the only crumb, ellipsized.
        return CrumbPlan { indices: vec![last], ellipsis: false, last_max_w: Some(avail.max(0.0)) };
    }
    if n == 1 {
        return CrumbPlan { indices: vec![0], ellipsis: false, last_max_w: None };
    }
    // Keep first + "…" + as many trailing crumbs as fit.
    let mut suffix: Vec<usize> = vec![last];
    let mut used = widths[0] + sep + ellipsis_w + sep + widths[last];
    if used <= avail {
        let mut i = last;
        while i > 1 {
            let cand = i - 1;
            if used + sep + widths[cand] > avail { break; }
            used += sep + widths[cand];
            suffix.insert(0, cand);
            i = cand;
        }
        let mut indices = vec![0];
        indices.extend(suffix);
        return CrumbPlan { indices, ellipsis: true, last_max_w: None };
    }
    // First crumb does not fit alongside: "…" + last, or last alone.
    if ellipsis_w + sep + widths[last] <= avail {
        CrumbPlan { indices: vec![last], ellipsis: true, last_max_w: None }
    } else {
        CrumbPlan { indices: vec![last], ellipsis: false, last_max_w: None }
    }
}

/// Ellipsize `label` until `measure` says it fits `max_w`.
fn ellipsize_to_width(label: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(label) <= max_w { return label.to_string(); }
    let mut chars: Vec<char> = label.chars().collect();
    while chars.len() > 1 {
        chars.pop();
        let cand: String = chars.iter().collect::<String>() + "…";
        if measure(&cand) <= max_w { return cand; }
    }
    "…".to_string()
}

/// Shared list-view column offsets (relative to the row/header left
/// edge) so header labels sit exactly over row values.
#[derive(Debug, PartialEq)]
struct ListColumns {
    name_x: f32,
    size_right: f32,
    modified_x: f32,
    type_x: f32,
}
fn list_columns(name_w: f32, size_w: f32, mod_w: f32, badge_size: f32) -> ListColumns {
    ListColumns {
        name_x: 8.0 + badge_size + 10.0,
        size_right: name_w + size_w - 10.0,
        modified_x: name_w + size_w + 12.0,
        type_x: name_w + size_w + mod_w + 12.0,
    }
}

/// Row hover fill: deliberately fainter than the selection fill in both
/// themes (hover is a hint, selection is the state).
fn row_hover_color(pal: &Pal, t: f32) -> egui::Color32 {
    lerp_color(pal.bg, pal.hover, t.clamp(0.0, 1.0) * 0.55)
}

/// Preview CONTENT box inner width: the frame has 10px margins on both
/// sides, so the content must be 20px narrower than the pane.
fn preview_content_width(avail: f32) -> f32 {
    (avail - 20.0).max(0.0)
}

/// Paths a drop should actually move/copy. A same-folder MOVE is a
/// no-op, but a same-folder Ctrl-drag COPY is real (paste makes a
/// "name (copy)"), so only filter same-dir paths for moves.
fn drop_paths_filter(paths: Vec<PathBuf>, dest_dir: &Path, copy: bool) -> Vec<PathBuf> {
    paths.into_iter()
        .filter(|p| copy || p.parent() != Some(dest_dir))
        .filter(|p| !dest_dir.starts_with(p))
        .collect()
}

/// `name:foo` with no other filters is a plain name search: strip the
/// prefix and route it like typing `foo` (home index / recursive name
/// search) instead of searching for the literal text "name:foo".
/// Returns None when the query belongs to the content/filter engine.
fn stripped_name_query(parsed: &content_search::ParsedQuery) -> Option<String> {
    if parsed.name_terms.is_empty() || parsed.has_filters() || !parsed.content_terms.is_empty() {
        return None;
    }
    let terms: Vec<&str> = parsed.terms.iter().chain(parsed.name_terms.iter())
        .map(|s| s.as_str()).collect();
    if terms.len() == 1 {
        Some(terms[0].to_lowercase())
    } else {
        None // several AND-ed terms: content engine handles them
    }
}


/// Own painted symbol per file type — clear at small size, no emoji,
/// no copied logos. Traditional shapes, calm colours.
fn draw_cat_symbol(p: &egui::Painter, r: egui::Rect, cat: Cat, c: egui::Color32, dark: bool) {
    let st = egui::Stroke::new((r.width() * 0.09).max(1.2), c);
    let ctr = r.center();
    match cat {
        Cat::Image => { // mountain + sun
            p.circle_filled(egui::pos2(r.left()+r.width()*0.72, r.top()+r.height()*0.28), r.width()*0.11, c);
            p.add(egui::Shape::convex_polygon(vec![egui::pos2(r.left(),r.bottom()),egui::pos2(r.left()+r.width()*0.38,r.top()+r.height()*0.35),egui::pos2(r.left()+r.width()*0.62,r.bottom())], c, egui::Stroke::NONE));
            p.add(egui::Shape::convex_polygon(vec![egui::pos2(r.left()+r.width()*0.45,r.bottom()),egui::pos2(r.left()+r.width()*0.78,r.top()+r.height()*0.5),egui::pos2(r.right(),r.bottom())], c, egui::Stroke::NONE));
        }
        Cat::Audio => { // note
            p.line_segment([egui::pos2(ctr.x+r.width()*0.18,r.top()),egui::pos2(ctr.x+r.width()*0.18,r.bottom()-r.height()*0.18)], st);
            p.line_segment([egui::pos2(ctr.x+r.width()*0.18,r.top()),egui::pos2(r.right(),r.top()+r.height()*0.18)], st);
            p.circle_filled(egui::pos2(ctr.x, r.bottom()-r.height()*0.16), r.width()*0.18, c);
        }
        Cat::Video | Cat::Slides => { // play triangle
            p.add(egui::Shape::convex_polygon(vec![egui::pos2(r.left()+r.width()*0.25,r.top()),egui::pos2(r.left()+r.width()*0.25,r.bottom()),egui::pos2(r.right(),ctr.y)], c, egui::Stroke::NONE));
        }
        Cat::Archive => { // zipper teeth
            for i in 0..4 { let y=r.top()+r.height()*(0.12+0.22*i as f32);
                p.rect_filled(egui::Rect::from_center_size(egui::pos2(ctr.x,y),egui::vec2(r.width()*0.34,r.height()*0.13)),1.5,c); }
        }
        Cat::Pdf => { p.text(ctr, egui::Align2::CENTER_CENTER, "PDF", egui::FontId::proportional(r.height()*0.42), c); }
        Cat::Doc | Cat::Text => { for i in 0..3 { let y=r.top()+r.height()*(0.22+0.28*i as f32);
            p.line_segment([egui::pos2(r.left(),y),egui::pos2(if i==2{r.left()+r.width()*0.65}else{r.right()},y)], st); } }
        Cat::Sheet => { p.rect_stroke(r,2.0,st);
            p.line_segment([egui::pos2(ctr.x,r.top()),egui::pos2(ctr.x,r.bottom())],st);
            p.line_segment([egui::pos2(r.left(),ctr.y),egui::pos2(r.right(),ctr.y)],st); }
        Cat::Code => { p.text(ctr, egui::Align2::CENTER_CENTER, "</>", egui::FontId::monospace(r.height()*0.5), c); }
        Cat::Exec => { // gear-ish: ring + spokes
            p.circle_stroke(ctr, r.width()*0.3, st); p.circle_filled(ctr, r.width()*0.1, c);
            for a in 0..6 { let t=a as f32*std::f32::consts::PI/3.0;
                p.line_segment([egui::pos2(ctr.x+t.cos()*r.width()*0.34,ctr.y+t.sin()*r.height()*0.34),
                                egui::pos2(ctr.x+t.cos()*r.width()*0.48,ctr.y+t.sin()*r.height()*0.48)],st); } }
        Cat::Package => { p.rect_stroke(r,2.0,st);
            p.line_segment([egui::pos2(r.left(),r.top()+r.height()*0.32),egui::pos2(r.right(),r.top()+r.height()*0.32)],st);
            p.line_segment([egui::pos2(ctr.x,r.top()),egui::pos2(ctr.x,r.top()+r.height()*0.32)],st); }
        Cat::Disk => { p.circle_stroke(ctr,r.width()*0.46,st); p.circle_stroke(ctr,r.width()*0.16,st); }
        Cat::Font => { p.text(ctr, egui::Align2::CENTER_CENTER, "A", egui::FontId::proportional(r.height()*0.85), c); }
        Cat::Link => { p.circle_stroke(egui::pos2(r.left()+r.width()*0.32,ctr.y),r.width()*0.26,st);
            p.circle_stroke(egui::pos2(r.right()-r.width()*0.32,ctr.y),r.width()*0.26,st); }
        _ => { p.text(ctr, egui::Align2::CENTER_CENTER, "?", egui::FontId::proportional(r.height()*0.7), c); }
    }
    let _ = dark;
}

/// Draw a clean file-type icon: NO square tile/border around it
/// (3.0.2, Tasvir: only the icon, bigger). Folders get a drawn
/// folder shape; files a page shape filling the rect.
fn draw_badge(painter: &egui::Painter, rect: egui::Rect, cat: Cat, dark: bool) {
    let color = cat.color();
    let w = rect.width(); let h = rect.height();
    if cat == Cat::Folder {
        let body = egui::Rect::from_min_size(
            egui::pos2(rect.left() + w * 0.04, rect.top() + h * 0.30),
            egui::vec2(w * 0.92, h * 0.58),
        );
        let tab = egui::Rect::from_min_size(
            egui::pos2(rect.left() + w * 0.04, rect.top() + h * 0.16),
            egui::vec2(w * 0.44, h * 0.22),
        );
        painter.rect_filled(tab, 3.0, color);
        painter.rect_filled(body, 4.0, color);
        let front = egui::Rect::from_min_size(
            egui::pos2(body.left(), body.top() + h * 0.14),
            egui::vec2(body.width(), body.height() - h * 0.14),
        );
        painter.rect_filled(front, 4.0, egui::Color32::from_rgba_unmultiplied(
            color.r().saturating_add(30), color.g().saturating_add(30),
            color.b().saturating_add(30), 255));
    } else {
        // Page fills the icon rect — no outer tile, no border box.
        let page = egui::Rect::from_center_size(rect.center(), egui::vec2(w * 0.74, h * 0.96));
        let page_fill = if dark { rgb(0x2e, 0x2e, 0x33) } else { rgb(0xff, 0xff, 0xff) };
        painter.rect_filled(page, 3.0, page_fill);
        painter.rect_stroke(page, 3.0, egui::Stroke::new(1.2_f32,
            egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 200)));
        let fold = w * 0.20;
        painter.add(egui::Shape::convex_polygon(vec![
            egui::pos2(page.right() - fold, page.top()),
            egui::pos2(page.right(), page.top() + fold),
            egui::pos2(page.right() - fold, page.top() + fold),
        ], egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 140),
            egui::Stroke::NONE));
        let band = egui::Rect::from_min_size(
            egui::pos2(page.left(), page.bottom() - h * 0.20),
            egui::vec2(page.width(), h * 0.20));
        painter.rect_filled(band, egui::Rounding { nw: 0.0, ne: 0.0, sw: 3.0, se: 3.0 }, color);
        draw_cat_symbol(painter, egui::Rect::from_center_size(
            egui::pos2(page.center().x, page.top() + page.height() * 0.36),
            egui::vec2(w * 0.48, h * 0.44)), cat, color, dark);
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
    BulkRename { paths: Vec<PathBuf>, pattern: String },
    DiskUsage { rows: Option<Vec<(PathBuf, u64, bool)>> },
    Benchmark { text: Option<String> },
    Duplicates { root: PathBuf, groups: Option<Vec<tools::DupGroup>>, checked: HashSet<PathBuf> },
    Checksum { path: PathBuf, result: Option<Result<(String, String), String>>, compare: String },
    BatchImage { paths: Vec<PathBuf>, fmt: usize, max_dim: String },
    Split { path: PathBuf, size_mb: String },
    SecureDelete { paths: Vec<PathBuf> },
    UndoHistory,
    OpenWith { path: PathBuf, apps: Vec<(String, String)> },
    ConnectServer { text: String },
    Compress {
        paths: Vec<PathBuf>,
        dest_dir: PathBuf,
        name: String,
        format: u8,
        level: u8,
        password: String,
        confirm: String,
        show_password: bool,
        split: bool,
        split_mb: String,
    },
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
    undoable: bool,
    undo_depth: usize,
}
impl Toast {
    fn life_secs(&self) -> f32 {
        if self.kind == ToastKind::Error { 10.0 }
        else if self.undoable { 8.0 }
        else { 3.6 }
    }
}

enum ThumbState {
    Pending,
    Ready(egui::TextureHandle),
    Failed,
}

struct PreviewState {
    path: PathBuf,
    key: (u64, Option<SystemTime>),
    text: Option<String>,
    tex: Option<egui::TextureHandle>,
    requested: bool,
    /// Folder item count, computed once when the preview is built —
    /// never a read_dir per frame. None = not a folder / unreadable.
    folder_count: Option<usize>,
}

#[derive(Clone)]
struct DragPayload {
    paths: Vec<PathBuf>,
}

#[derive(Clone)]
struct PaneState {
    cwd: PathBuf,
    entries: Vec<Entry>,
    selected: HashSet<PathBuf>,
    anchor: Option<usize>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    loading: bool,
}
impl PaneState {
    fn new(cwd: PathBuf) -> Self {
        PaneState { cwd, entries: Vec::new(), selected: HashSet::new(), anchor: None, back: Vec::new(), forward: Vec::new(), loading: false }
    }
}

/// Rubber-band (drag-on-empty-space) selection geometry, captured from
/// the scroll area each frame so the next frame's pointer handling can
/// map screen points to display positions without per-item widgets.
#[derive(Clone)]
struct RubberGeom {
    viewport: egui::Rect,
    offset_y: f32,
    grid: bool,
    row_h: f32,   // list row height, or grid cell height
    cell_w: f32,  // grid only
    cols: usize,  // grid only (1 for list)
    total_rows: usize,
    /// List with grouping: row index -> display position (None = header).
    row_map: Option<Vec<Option<usize>>>,
}
struct RubberDrag {
    start: egui::Pos2,
    base: HashSet<PathBuf>,
    additive: bool,
    moved: bool,
}

/// Display positions whose item rect intersects the band (screen coords).
fn rubber_positions(geom: &RubberGeom, band: egui::Rect, display_len: usize) -> Vec<usize> {
    let x0 = band.left() - geom.viewport.left();
    let x1 = band.right() - geom.viewport.left();
    let y0 = band.top() - geom.viewport.top() + geom.offset_y;
    let y1 = band.bottom() - geom.viewport.top() + geom.offset_y;
    if geom.row_h <= 0.0 || y1 < 0.0 { return Vec::new(); }
    let row_first = (y0.max(0.0) / geom.row_h).floor() as usize;
    // Band edge exactly on a row boundary does not select the next row.
    let row_last = (((y1 - 0.01).max(0.0) / geom.row_h).floor() as usize).min(geom.total_rows.saturating_sub(1));
    let mut out = Vec::new();
    if row_first > row_last || geom.total_rows == 0 { return out; }
    if !geom.grid {
        if x1 < 0.0 || x0 > geom.viewport.width() { return out; }
        for row in row_first..=row_last {
            let pos = match &geom.row_map {
                Some(map) => map.get(row).copied().flatten(),
                None => Some(row),
            };
            if let Some(pos) = pos {
                if pos < display_len { out.push(pos); }
            }
        }
    } else {
        if geom.cell_w <= 0.0 || geom.cols == 0 { return out; }
        let col_first = (x0.max(0.0) / geom.cell_w).floor() as usize;
        let col_last = (((x1 - 0.01).max(0.0) / geom.cell_w).floor() as usize).min(geom.cols - 1);
        if col_first > col_last { return out; }
        for row in row_first..=row_last {
            for col in col_first..=col_last {
                // Skip cells the band only touches in the 6px gap.
                let cell_x = col as f32 * geom.cell_w;
                let cell_y = row as f32 * geom.row_h;
                if x1 < cell_x || x0 > cell_x + geom.cell_w - 6.0
                    || y1 < cell_y || y0 > cell_y + geom.row_h - 6.0 { continue; }
                let pos = row * geom.cols + col;
                if pos < display_len { out.push(pos); }
            }
        }
    }
    out
}

/// True when a press at `pos` lands on an item (so it belongs to
/// click/drag-and-drop, not rubber-band). Empty space below the last
/// row, grid gaps, and group headers return false.
fn rubber_origin_on_item(geom: &RubberGeom, pos: egui::Pos2, display_len: usize) -> bool {
    if !geom.viewport.contains(pos) { return true; }
    // Scrollbar strip on the right edge.
    if pos.x > geom.viewport.right() - 14.0 { return true; }
    let x = pos.x - geom.viewport.left();
    let y = pos.y - geom.viewport.top() + geom.offset_y;
    if y < 0.0 || geom.row_h <= 0.0 { return false; }
    let row = (y / geom.row_h).floor() as usize;
    if row >= geom.total_rows { return false; }
    if !geom.grid {
        return match &geom.row_map {
            Some(map) => map.get(row).copied().flatten().is_some(),
            None => row < display_len,
        };
    }
    if geom.cell_w <= 0.0 || geom.cols == 0 { return false; }
    let col = (x / geom.cell_w).floor() as usize;
    if col >= geom.cols { return false; }
    let in_gap = x % geom.cell_w > geom.cell_w - 6.0 || y % geom.row_h > geom.row_h - 6.0;
    !in_gap && row * geom.cols + col < display_len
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
    scroll_target: Option<usize>,
    type_buffer: String,
    type_buffer_at: Instant,
    thumbs: HashMap<PathBuf, ThumbState>,
    thumb_queue: VecDeque<PathBuf>,
    thumb_active: usize,
    preview: Option<PreviewState>,
    preview_anim: f32,
    /// Esc closed the drawer for this selection (session-only; the
    /// persisted preview setting stays on). Selecting something else
    /// or toggling preview reopens it.
    preview_dismissed: Option<PathBuf>,
    watch_fingerprint: Option<u64>,
    watch_last_check: Instant,
    watch_pending: bool,
    was_focused: bool,
    screenshot: Option<PathBuf>,
    screenshot_frames: u32,
    screenshot_done: bool,
    redo_stack: Vec<Undo>,
    op_ctl: Option<engine::OpControl>,
    op_detail: String,
    op_snap: Option<engine::ProgressSnap>,
    op_title: String,
    op_started: Option<Instant>,
    index: search_index::SharedIndex,
    search_global: bool,
    filter_changed_at: Option<Instant>,
    last_filter: String,
    git: Option<extras::GitInfo>,
    folder_sizes: HashMap<PathBuf, u64>,
    tags: HashMap<PathBuf, u8>,
    bookmarks: Vec<(String, PathBuf)>,
    mounts_list: Vec<(String, PathBuf)>,
    devices_list: Vec<extras::Device>,
    device_busy: Option<PathBuf>,
    mounts_refreshed: Instant,
    dual: bool,
    pane2: PaneState,
    active_pane: u8,
    palette: Option<(String, usize)>,
    open_req_last_check: Instant,
    pinned: HashSet<PathBuf>,
    closed_tabs: Vec<PathBuf>,
    archive_cache: Option<(PathBuf, Vec<archive::ArchiveEntry>)>,
    recent: Vec<PathBuf>,
    favorites: Vec<PathBuf>,
    folder_size_requested: HashSet<PathBuf>,
    default_fm_cache: Option<String>,
    grid_cols: usize,
    session_restored: bool,
    default_view: FolderView,
    folder_views: Vec<(PathBuf, FolderView)>,
    rubber: Option<RubberDrag>,
    rubber_geom: Option<RubberGeom>,
    rubber_band: Option<egui::Rect>,
    rubber_just_finished: bool,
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
            ("Trash".to_string(), "🗑", extras::trash_dir().join("files")),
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
        let default_view = FolderView::of(&settings);
        let view_forced = settings.view_forced;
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
            scroll_target: None,
            type_buffer: String::new(),
            type_buffer_at: Instant::now(),
            thumbs: HashMap::new(),
            thumb_queue: VecDeque::new(),
            thumb_active: 0,
            preview: None,
            preview_anim: 0.0,
            preview_dismissed: None,
            watch_fingerprint: None,
            watch_last_check: Instant::now(),
            watch_pending: false,
            was_focused: true,
            screenshot,
            screenshot_frames: 0,
            screenshot_done: false,
            redo_stack: Vec::new(),
            op_ctl: None,
            op_detail: String::new(),
            op_snap: None,
            op_title: String::new(),
            op_started: None,
            index: search_index::shared(),
            search_global: false,
            filter_changed_at: None,
            last_filter: String::new(),
            git: None,
            folder_sizes: HashMap::new(),
            tags: extras::load_tags(),
            bookmarks: extras::gtk_bookmarks(),
            mounts_list: extras::mounts(),
            // lsblk is a few ms; load once so an unmounted pendrive
            // is in the sidebar from the first frame.
            devices_list: extras::devices(),
            device_busy: None,
            mounts_refreshed: Instant::now(),
            dual: false,
            pane2: PaneState::new(home.clone()),
            active_pane: 0,
            palette: None,
            open_req_last_check: Instant::now(),
            pinned: HashSet::new(),
            closed_tabs: Vec::new(),
            archive_cache: None,
            recent: tools::load_recent(),
            favorites: tools::load_favorites(),
            folder_size_requested: HashSet::new(),
            default_fm_cache: None,
            grid_cols: 1,
            session_restored: false,
            default_view,
            folder_views: load_folder_views(),
            rubber: None,
            rubber_geom: None,
            rubber_band: None,
            rubber_just_finished: false,
        };
        // Instant search index: cache load + background rebuild, never blocks UI.
        {
            let tx = app.tx.clone();
            let shared = app.index.clone();
            search_index::start_indexer(shared, move |_count, _ms| {
                let _ = tx.send(Msg::IndexReady);
            });
        }
        if !view_forced {
            app.apply_folder_view();
        }
        app.refresh_git();
        app.start_scan();
        app
    }

    /// Apply the remembered view for the current folder (or the global
    /// default when this folder has none).
    fn apply_folder_view(&mut self) {
        if parse_archive_loc(&self.cwd).is_some() {
            self.default_view.apply(&mut self.settings);
            return;
        }
        match self.folder_views.iter().find(|(p, _)| p == &self.cwd) {
            Some((_, v)) => { let v = *v; v.apply(&mut self.settings); }
            None => self.default_view.apply(&mut self.settings),
        }
    }

    /// Remember the current grid/compact/sort for this folder only.
    fn record_folder_view(&mut self) {
        if parse_archive_loc(&self.cwd).is_some() { return; }
        let view = FolderView::of(&self.settings);
        upsert_folder_view(&mut self.folder_views, self.cwd.clone(), view);
        save_folder_views(&self.folder_views);
    }

    /// Persist global settings. The view fields written are the global
    /// default, not the current folder's remembered view.
    fn save_settings_now(&self) {
        let mut s = self.settings.clone();
        self.default_view.apply(&mut s);
        save_settings(&s);
    }

    fn pal(&self) -> Pal {
        palette(self.settings.dark)
    }

    fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast_undoable(text, kind, false);
    }
    /// `undoable` means the Undo entry is ALREADY on the stack: the
    /// toast records the depth after the 20-entry cap, so its Undo
    /// button still matches when the cap dropped the oldest entry.
    fn toast_undoable(&mut self, text: impl Into<String>, kind: ToastKind, undoable: bool) {
        let undo_depth = if undoable { self.undo_stack.len() } else { 0 };
        self.toasts.push(Toast {
            text: text.into(),
            kind,
            born: Instant::now(),
            undoable,
            undo_depth,
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn push_undo(&mut self, undo: Undo) {
        capped_push(&mut self.undo_stack, undo, 20);
    }

    fn next_gen(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn start_scan(&mut self) {
        self.watch_last_check = Instant::now();
        self.search_global = false;
        if let Some((archive_path, inner)) = parse_archive_loc(&self.cwd) {
            // Archive browsing: use cached index or list on a worker.
            if let Some((cached_path, entries)) = &self.archive_cache {
                if *cached_path == archive_path {
                    let kids = archive::children(entries, &inner);
                    self.entries = kids.iter().map(|k| {
                        let name = k.inner.rsplit('/').next().unwrap_or(&k.inner).to_string();
                        let modified = k.modified.and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs.clamp(0, 253_402_300_799) as u64)));
                        make_entry(archive_loc(&archive_path, &k.inner), name, k.is_dir, k.size, modified, self.offset_secs)
                    }).collect();
                    self.loading = false;
                    self.loading_since = None;
                    self.resort_and_refilter();
                    return;
                }
            }
            let gen = self.next_gen();
            self.loading = true;
            self.loading_since = Some(Instant::now());
            self.searching = false;
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let entries = archive::list_archive(&archive_path);
                let _ = tx.send(Msg::ArchiveListed { gen, entries });
            });
            return;
        }
        let gen = self.next_gen();
        self.loading = true;
        self.loading_since = Some(Instant::now());
        self.searching = false;
        let path = self.cwd.clone();
        let tx = self.tx.clone();
        let offset = self.offset_secs;
        std::thread::spawn(move || {
            let (entries, error) = match scan_dir(&path, offset) {
                Ok(e) => (e, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let _ = tx.send(Msg::ScanDone {
                gen,
                entries,
                error,
            });
        });
    }

    fn start_search(&mut self) {
        let mut query = self.filter_text.trim().to_lowercase();
        if query.is_empty() {
            return;
        }
        // Content/filter search (ext:pdf size:>10mb date:>2026-01-01
        // content:word type:image) runs recursively under current folder.
        {
            let parsed = content_search::ParsedQuery::parse(&self.filter_text);
            if !parsed.invalid_filters.is_empty() {
                self.status = format!("Ignored invalid filter: {}", parsed.invalid_filters.join(", "));
            }
            // name:foo alone is a plain name search with the prefix
            // stripped; name: combined with filters/content (or
            // several AND-ed terms) goes to the content engine.
            let stripped = stripped_name_query(&parsed);
            if let Some(q) = &stripped {
                query = q.clone();
            }
            if parsed.has_filters()
                || !parsed.content_terms.is_empty()
                || (!parsed.name_terms.is_empty() && stripped.is_none())
            {
                let gen = self.next_gen();
                self.loading = true;
                self.loading_since = Some(Instant::now());
                self.searching = true;
                self.search_global = false;
                self.entries.clear();
                self.display.clear();
                self.clear_selection();
                self.status = format!("Searching contents/filters under {} …", self.cwd.display());
                let root = self.cwd.clone();
                let tx = self.tx.clone();
                let gen_counter = self.gen.clone();
                let offset = self.offset_secs;
                std::thread::spawn(move || {
                    // Esc / new search bumps gen: watcher flips cancel so
                    // the walk stops even when nothing matches.
                    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    {
                        let gen_counter = gen_counter.clone();
                        let cancel = cancel.clone();
                        std::thread::spawn(move || {
                            while gen_counter.load(Ordering::SeqCst) == gen
                                && !cancel.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            cancel.store(true, Ordering::SeqCst);
                        });
                    }
                    let mut outcome = content_search::SearchOutcome::default();
                    let mut batch: Vec<Entry> = Vec::new();
                    let mut total = 0usize;
                    content_search::search_each(&root, &parsed, &content_search::SearchOptions::default(), &cancel, &mut outcome, &mut |hit| {
                        if gen_counter.load(Ordering::SeqCst) != gen { return false; }
                        if let Some(e) = entry_for_path(&hit.path, offset) { batch.push(e); total += 1; }
                        if batch.len() >= 128 {
                            if tx.send(Msg::SearchBatch { gen, entries: std::mem::take(&mut batch) }).is_err() { return false; }
                        }
                        total < 100_000
                    });
                    if !batch.is_empty() { let _ = tx.send(Msg::SearchBatch { gen, entries: batch }); }
                    // Content search caps at 10,000 (SearchOptions
                    // default), not the name search's 100,000.
                    let _ = tx.send(Msg::SearchDone { gen, truncated: outcome.truncated, limit: 10_000 });
                });
                return;
            }
        }
        // Instant global search from the home index when available.
        let idx_opt = self.index.read().ok().and_then(|g| g.clone());
        if let Some(idx) = idx_opt {
            if !idx.is_empty() {
                let hits = search_index::query(&idx, &query, 200);
                let offset = self.offset_secs;
                self.entries = hits.iter().filter_map(|&i| entry_for_path(Path::new(&idx.paths[i]), offset)).collect();
                self.display = (0..self.entries.len()).collect();
                self.searching = true;
                self.search_global = true;
                self.loading = false;
                self.loading_since = None;
                self.status = if self.entries.len() >= 200 {
                    format!("First 200 results in Home for \u{201c}{query}\u{201d} — keep typing to narrow")
                } else {
                    format!("{} results in Home for \u{201c}{query}\u{201d}", self.entries.len())
                };
                self.clear_selection();
                return;
            }
        }
        self.search_global = false;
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
                truncated,
                limit: 100_000,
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
                    error,
                } if gen == cur => {
                    self.entries = entries;
                    self.loading = false;
                    self.loading_since = None;
                    if let Some(e) = error {
                        self.toast(e, ToastKind::Error);
                    }
                    // Preserve selection across refreshes; drop vanished paths.
                    let existing: HashSet<PathBuf> =
                        self.entries.iter().map(|e| e.path.clone()).collect();
                    self.selected.retain(|p| existing.contains(p));
                    // Always-visible folder sizes: patch from cache now,
                    // compute missing ones in background (never blocks UI).
                    let mut missing: Vec<PathBuf> = Vec::new();
                    for e in &mut self.entries {
                        if e.is_dir {
                            if let Some(sz) = self.folder_sizes.get(&e.path) {
                                e.size = *sz;
                                e.size_text = human_size(*sz);
                            } else if self.folder_size_requested.insert(e.path.clone()) {
                                missing.push(e.path.clone());
                            }
                        }
                    }
                    if !missing.is_empty() && !self.searching {
                        let tx = self.tx.clone();
                        let cwd = self.cwd.clone();
                        std::thread::spawn(move || {
                            let mut sizes = HashMap::new();
                            for p in missing {
                                sizes.insert(p.clone(), media::compute_dir_size(&p));
                            }
                            let _ = tx.send(Msg::FolderSizes { cwd, sizes });
                        });
                    }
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
                    truncated,
                    limit,
                } if gen == cur => {
                    self.loading = false;
                    self.loading_since = None;
                    self.status = if truncated {
                        format!(
                            "Search stopped at {} results. Narrow the query.",
                            format_count(limit)
                        )
                    } else if self.entries.len() == 1 {
                        "Search finished: 1 result.".to_string()
                    } else {
                        format!("Search finished: {} results.", self.entries.len())
                    };
                    self.resort_and_refilter();
                }
                Msg::OpProgress { label, frac, snap } => {
                    self.op_label = Some(label);
                    self.op_frac = Some(frac);
                    if snap.is_some() { self.op_snap = snap; }
                }
                Msg::OpDone {
                    label,
                    error,
                    undo,
                    refresh,
                    clear_cut,
                } => {
                    self.op_label = None;
                    self.op_frac = None;
                    self.op_ctl = None;
                    self.op_detail.clear();
                    self.op_snap = None;
                    self.op_title.clear();
                    self.op_started = None;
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
                    // Push first (cap applied), then toast, so the
                    // toast's undo depth is the post-cap depth. A
                    // partial failure still gets its Undo button for
                    // the subset that succeeded.
                    let undoable = undo.is_some();
                    if let Some(u) = undo {
                        self.redo_stack.clear();
                        self.push_undo(u);
                    }
                    match error {
                        None => self.toast_undoable(label, ToastKind::Ok, undoable),
                        Some(e) => self.toast_undoable(
                            format!("{label}: {e}"),
                            ToastKind::Error,
                            undoable,
                        ),
                    }
                    if let Some(moved) = clear_cut {
                        // Successful cut-paste: the cut clipboard now
                        // points at paths that no longer exist there.
                        // Clear it, unless the user already copied/cut
                        // something else in this app meanwhile.
                        match &self.clipboard {
                            Some((paths, true)) if *paths == moved => {
                                self.clipboard = None;
                                ctx.copy_text(String::new());
                            }
                            None => ctx.copy_text(String::new()),
                            _ => {}
                        }
                    }
                    if refresh {
                        self.start_scan();
                        if self.dual { self.scan_pane2(); }
                    }
                }
                Msg::UndoDone { label, error, redo, inverse, restore } => {
                    match error {
                        None => self.toast(label, ToastKind::Ok),
                        Some(e) => self.toast(format!("{label}: {e}"), ToastKind::Error),
                    }
                    // Inverse only after success (or partial success, for
                    // the part that changed); otherwise the original
                    // entry goes back so it can be retried.
                    if let Some(inv) = inverse {
                        let stack = if redo { &mut self.undo_stack } else { &mut self.redo_stack };
                        capped_push(stack, inv, 20);
                    } else if let Some(orig) = restore {
                        let stack = if redo { &mut self.redo_stack } else { &mut self.undo_stack };
                        capped_push(stack, orig, 20);
                    }
                    self.start_scan();
                    if self.dual { self.scan_pane2(); }
                }
                Msg::Toast { label, error } => {
                    self.toast(label, if error { ToastKind::Error } else { ToastKind::Ok });
                }
                Msg::NavigateTo(path) => {
                    if path.is_dir() { self.navigate(path, true); }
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
                Msg::IndexReady => {
                    // No status text: index count/timing is dev
                    // detail, not something to announce.
                }
                Msg::GitReady { cwd, info } => {
                    if cwd == real_dir_of(&self.cwd) { self.git = info; }
                }
                Msg::FolderSizes { cwd, sizes } => {
                    self.folder_sizes.extend(sizes);
                    if cwd == self.cwd {
                        for e in &mut self.entries {
                            if let Some(sz) = self.folder_sizes.get(&e.path) {
                                e.size = *sz;
                                e.size_text = human_size(*sz);
                            }
                        }
                        self.resort_and_refilter();
                    }
                }
                Msg::DiskUsage { rows } => {
                    self.dialog = Dialog::DiskUsage { rows: Some(rows) };
                }
                Msg::ArchiveListed { gen, entries } if gen == cur => {
                    match entries {
                        Ok(list) => {
                            if let Some((archive_path, _)) = parse_archive_loc(&self.cwd) {
                                self.archive_cache = Some((archive_path, list));
                                self.loading = false;
                                self.start_scan();
                            }
                        }
                        Err(e) => {
                            self.loading = false;
                            self.loading_since = None;
                            self.toast(format!("Cannot open archive: {e}"), ToastKind::Error);
                        }
                    }
                }
                Msg::Duplicates { groups } => {
                    self.op_label = None;
                    if let Dialog::Duplicates { groups: slot, checked, .. } = &mut self.dialog {
                        // Pre-check every copy except the first in each group.
                        for g in &groups {
                            for p in g.paths.iter().skip(1) { checked.insert(p.clone()); }
                        }
                        *slot = Some(groups);
                    }
                }
                Msg::Checksum { path, result } => {
                    if let Dialog::Checksum { path: p, result: slot, .. } = &mut self.dialog {
                        if *p == path { *slot = Some(result); }
                    }
                }
                Msg::BenchmarkDone { text } => {
                    self.dialog = Dialog::Benchmark { text: Some(text) };
                }
                Msg::DevicesReady { devices, mounts } => {
                    self.devices_list = devices;
                    self.mounts_list = mounts;
                }
                Msg::DeviceMounted { device, result } => {
                    if self.device_busy.as_deref() == Some(device.as_path()) {
                        self.device_busy = None;
                    }
                    self.mounts_refreshed = Instant::now()
                        .checked_sub(Duration::from_secs(60))
                        .unwrap_or_else(Instant::now);
                    match result {
                        Ok(mp) if mp.is_dir() => self.navigate(mp, true),
                        Ok(mp) => self.toast(
                            format!("Mounted, but {} is not readable", mp.display()),
                            ToastKind::Error,
                        ),
                        Err(e) => self.toast(e, ToastKind::Error),
                    }
                }
                Msg::DeviceUnmounted { device, label, result } => {
                    if self.device_busy.as_deref() == Some(device.as_path()) {
                        self.device_busy = None;
                    }
                    self.mounts_refreshed = Instant::now()
                        .checked_sub(Duration::from_secs(60))
                        .unwrap_or_else(Instant::now);
                    match result {
                        Ok(()) => {
                            self.toast(format!("{label} ejected — safe to remove"), ToastKind::Ok);
                            // If we were browsing inside it, go Home.
                            let inside = self.devices_list.iter().any(|d| {
                                d.device == device
                                    && d.mountpoint.as_ref().is_some_and(|mp| self.cwd.starts_with(mp))
                            });
                            if inside {
                                self.navigate(home_dir(), true);
                            }
                        }
                        Err(e) => self.toast(e, ToastKind::Error),
                    }
                }
                Msg::Pane2Scan { cwd, entries } => {
                    if cwd == self.pane2.cwd {
                        self.pane2.entries = entries;
                        self.pane2.loading = false;
                        let existing: HashSet<PathBuf> = self.pane2.entries.iter().map(|e| e.path.clone()).collect();
                        self.pane2.selected.retain(|p| existing.contains(p));
                    }
                }
                _ => {}
            }
        }
        // Expire toasts.
        self.toasts
            .retain(|t| t.born.elapsed().as_secs_f32() < t.life_secs());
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
            self.watch_last_check = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);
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
        // Devices/mounts refresh off the UI thread every 3s so a
        // pendrive appears/disappears without reopening the app.
        if self.mounts_refreshed.elapsed() > Duration::from_secs(3) {
            self.mounts_refreshed = Instant::now();
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let devices = extras::devices();
                let mut m = extras::mounts();
                for g in verify::gvfs_mounts() {
                    if !m.iter().any(|(_, p)| p == &g.1) { m.push(g); }
                }
                let _ = tx.send(Msg::DevicesReady { devices, mounts: m });
            });
            self.bookmarks = extras::gtk_bookmarks();
        }
        if self.watch_pending
            || self.in_archive()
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
        if self.search_global {
            self.display = (0..self.entries.len()).collect();
            return;
        }
        if self.settings.group != 0 && !self.searching {
            let group = self.settings.group;
            self.entries.sort_by(|a, b| {
                let ga = if group == 1 { extras::group_label(a.cat, a.is_dir) } else { extras::date_group(a.modified) };
                let gb = if group == 1 { extras::group_label(b.cat, b.is_dir) } else { extras::date_group(b.modified) };
                // Folders/Today first via fixed ordering weight
                let w = |g: &str| match g { "Folders" => 0, "Today" => 0, "Yesterday" => 1, "This week" => 2, "This month" => 3, "Older" => 9, _ => 5 };
                w(ga).cmp(&w(gb)).then(ga.cmp(gb)).then_with(|| natural_cmp(&a.name_lower, &b.name_lower))
            });
            self.refilter();
            return;
        }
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
        self.preview_dismissed = None;
        self.rubber = None;
        self.rubber_band = None;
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
        if parse_archive_loc(&path).is_some() {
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
            self.apply_folder_view();
            self.start_scan();
            return;
        }
        // Opening an archive file browses inside it.
        if path.is_file() && archive::is_archive(&path) {
            let loc = archive_loc(&path, "");
            self.navigate(loc, record_history);
            return;
        }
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
        self.apply_folder_view();
        self.refresh_git();
        self.start_scan();
        self.save_session_now();
        if parse_archive_loc(&self.cwd).is_none() {
            tools::push_recent(&self.cwd);
            self.recent = tools::load_recent();
        }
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
        self.apply_folder_view();
        self.refresh_git();
        self.start_scan();
        self.save_session_now();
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
        if let Some((archive_path, inner)) = parse_archive_loc(&self.cwd) {
            if inner.is_empty() {
                let parent = archive_path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("/"));
                self.navigate(parent, true);
            } else {
                let parent_inner = inner.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
                self.navigate(archive_loc(&archive_path, &parent_inner), true);
            }
            return;
        }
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
        self.sync_tab();
        let removed = self.tabs.remove(idx);
        self.closed_tabs.push(removed.cwd);
        if self.closed_tabs.len() > 20 { self.closed_tabs.remove(0); }
        if idx == self.active_tab {
            self.active_tab = self.active_tab.min(self.tabs.len() - 1);
            let tab = self.tabs[self.active_tab].clone();
            self.back = tab.back;
            self.forward = tab.forward;
            self.navigate_no_history(tab.cwd); // saves the session
        } else {
            if idx < self.active_tab {
                self.active_tab -= 1;
            }
            // Closing an inactive tab navigates nowhere, so nothing
            // else would persist the shorter tab list.
            self.save_session_now();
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
            if let Some((archive_path, inner)) = parse_archive_loc(&e.path) {
                if e.is_dir {
                    self.navigate(e.path, true);
                } else {
                    let tx = self.tx.clone();
                    let name = e.name.clone();
                    std::thread::spawn(move || {
                        let msg = match archive::extract_entry_to_temp(&archive_path, &inner) {
                            Ok(tmp) => { open_with_default(&tmp); format!("Opening {name} (extracted to cache) …") }
                            Err(err) => format!("Cannot open {name}: {err}"),
                        };
                        let _ = tx.send(Msg::OpDone { label: msg, error: None, undo: None, refresh: false, clear_cut: None });
                    });
                }
            } else if e.is_dir {
                self.navigate(e.path, true);
            } else if archive::is_archive(&e.path) {
                self.navigate(archive_loc(&e.path, ""), true);
            } else {
                open_with_default(&e.path);
                tools::push_recent(&e.path);
                self.recent = tools::load_recent();
                self.toast(format!("Opening {} …", e.name), ToastKind::Info);
            }
        }
    }

    fn do_copy_cut(&mut self, cut: bool, ctx: &egui::Context) {
        if self.in_archive() && self.active_pane == 0 {
            self.toast("Archive is read-only — use Extract", ToastKind::Info);
            return;
        }
        let paths = self.active_selected_paths();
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
        let served_text = publish_files_to_system_clipboard(&paths, cut);
        if !served_text {
            // Ensure the clipboard holds text so egui-winit delivers
            // Ctrl+V as Event::Paste (it swallows the key otherwise).
            let text = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
            ctx.copy_text(text);
        }
        self.clipboard = Some((paths, cut));
    }

    /// Paste into dest_dir. mode: 0=ask on conflict, 1=replace, 2=skip,
    /// 3=keep both (auto-rename). Copy/move runs on the parallel engine
    /// with speed/ETA progress and pause/cancel.
    fn do_paste(&mut self, dest_dir: PathBuf, mode: u8) {
        self.do_paste_explicit(dest_dir, mode, None, true);
    }

    /// explicit: dropped/conflict-retry paths must paste exactly those
    /// files — never whatever the system clipboard happens to hold.
    /// `from_clipboard`: a successful cut clears the cut clipboard;
    /// a drag-drop move or pane transfer must not touch it.
    fn do_paste_explicit(&mut self, dest_dir: PathBuf, mode: u8, explicit: Option<(Vec<PathBuf>, bool)>, from_clipboard: bool) {
        if self.op_ctl.is_some() {
            self.toast("Wait for the current copy to finish", ToastKind::Info);
            return;
        }
        if parse_archive_loc(&dest_dir).is_some() {
            self.toast("Archives are read-only — extract first", ToastKind::Info);
            return;
        }
        self.pending_dest = Some(dest_dir.clone());
        let verify_copy = self.settings.verify_copy;
        let internal = self.clipboard.clone();
        let tx = self.tx.clone();
        let ctl = engine::OpControl::new();
        self.op_ctl = Some(ctl.clone());
        self.op_label = Some("Pasting…".to_string());
        self.op_frac = Some(0.0);
        self.op_snap = None;
        self.op_title = "Copying / moving…".to_string();
        self.op_started = Some(Instant::now());
        std::thread::spawn(move || {
            let (paths, cut) = match explicit {
                Some(v) => v,
                None => match read_files_from_system_clipboard() {
                Some(sys) => sys,
                None => match internal {
                    Some(v) => v,
                    None => {
                        let _ = tx.send(Msg::OpDone { label: "Nothing to paste".to_string(), error: None, undo: None, refresh: false, clear_cut: None });
                        return;
                    }
                },
                },
            };
            // Archive-internal paths cannot be pasted directly.
            let paths: Vec<PathBuf> = paths.into_iter().filter(|p| parse_archive_loc(p).is_none()).collect();
            if paths.is_empty() {
                let _ = tx.send(Msg::OpDone { label: "Nothing to paste (archive entries are read-only)".to_string(), error: None, undo: None, refresh: false, clear_cut: None });
                return;
            }
            if mode == 0 {
                let conflicts: Vec<String> = paths.iter()
                    .filter(|p| p.parent() != Some(dest_dir.as_path()) && p.file_name().map(|n| dest_dir.join(n).symlink_metadata().is_ok()).unwrap_or(false))
                    .map(|p| p.file_name().unwrap_or(OsStr::new("?")).to_string_lossy().into_owned())
                    .collect();
                if !conflicts.is_empty() {
                    let _ = tx.send(Msg::OpDone {
                        label: format!("__overwrite__{}", conflicts.join("\n")),
                        error: Some(format!("{}|{}", if cut { "cut" } else { "copy" }, paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"))),
                        undo: None, refresh: false, clear_cut: None,
                    });
                    return;
                }
            }
            let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            let mut backups: Vec<(PathBuf, PathBuf, usize)> = Vec::new(); // (backup, dst, pair index)
            let mut skipped = 0usize;
            for src in &paths {
                let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string());
                let same_dir = src.parent() == Some(dest_dir.as_path());
                if cut && same_dir { continue; }
                if src.is_dir() && dest_dir.starts_with(src) {
                    errors.push(format!("{name}: cannot paste a folder into itself"));
                    continue;
                }
                let mut dst = dest_dir.join(&name);
                if dst.symlink_metadata().is_ok() {
                    if same_dir && !cut {
                        dst = unique_dest(&dest_dir, &name);
                    } else {
                        match mode {
                            2 => { skipped += 1; continue; }
                            3 => { dst = unique_dest(&dest_dir, &name); }
                            1 => {
                                // Replace safely: rename old aside first.
                                // If that fails, skip the item and leave
                                // the existing file exactly as it was.
                                match prepare_replace(&dest_dir, &dst, &name) {
                                    Ok(b) => backups.push((b, dst.clone(), pairs.len())),
                                    Err(e) => { errors.push(e); continue; }
                                }
                            }
                            // mode 0 = ask first; a conflict appearing
                            // after the check is never silently replaced.
                            _ => {
                                errors.push(format!("{name}: already exists; skipped"));
                                skipped += 1;
                                continue;
                            }
                        }
                    }
                }
                pairs.push((src.clone(), dst));
            }
            if pairs.is_empty() {
                // No item will run, so every backup goes straight back.
                errors.extend(settle_backups(
                    backups.into_iter().map(|(b, d, _)| (b, d, false)).collect()));
                let _ = tx.send(Msg::OpDone {
                    label: if skipped > 0 { format!("Skipped {skipped} existing item(s)") } else { "Nothing to paste".to_string() },
                    error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
                    undo: None, refresh: true, clear_cut: None,
                });
                return;
            }
            let tx2 = tx.clone();
            let verb = if cut { "Moving" } else { "Copying" };
            let progress = move |snap: engine::ProgressSnap| {
                let speed = if snap.speed_bps > 0.0 { format!(" · {}/s", human_size(snap.speed_bps as u64)) } else { String::new() };
                let eta = format!(" · {}", fmt_eta(snap.eta_secs));
                let frac = snap.frac();
                let _ = tx2.send(Msg::OpProgress {
                    label: format!("{verb} {}/{} files · {} / {}{speed}{eta}", snap.done_files, snap.total_files, human_size(snap.done_bytes), human_size(snap.total_bytes)),
                    frac,
                    snap: Some(snap),
                });
            };
            let report = if cut {
                engine::move_pairs_report(&pairs, &ctl, &progress)
            } else {
                engine::copy_pairs_report(&pairs, &ctl, &progress)
            };
            let pair_ok = report.pair_ok;
            let mut errs = report.errors;
            let cancelled = errs.iter().any(|e| e == "cancelled");
            errs.retain(|e| e != "cancelled");
            // No hash-verify here by default: it re-read every byte and
            // kept the progress box stuck at 100% long after copying.
            // The engine already size-verifies each file before rename.
            // Optional verify (Settings) runs in background AFTER OpDone.
            errors.extend(errs);
            // Settle each replace backup from its own item's result: one
            // item failing (or a cancel) must not delete another item's
            // backup, nor the backup of an item that only partly landed.
            errors.extend(settle_backups(backups.into_iter()
                .map(|(b, d, i)| (b, d, pair_ok.get(i).copied().unwrap_or(false)))
                .collect()));
            let ok_pairs: Vec<(PathBuf, PathBuf)> = pairs.iter().enumerate()
                .filter(|(i, _)| pair_ok.get(*i).copied().unwrap_or(false))
                .map(|(_, p)| p.clone()).collect();
            let done = ok_pairs.len();
            let _ = tx.send(Msg::OpDone {
                label: if cancelled {
                    format!("{verb} cancelled")
                } else if skipped > 0 {
                    format!("{} {done} item(s) into {} (skipped {skipped})", if cut { "Moved" } else { "Pasted" }, dest_dir.display())
                } else {
                    format!("{} {done} item(s) into {}", if cut { "Moved" } else { "Pasted" }, dest_dir.display())
                },
                error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
                // Undo covers only items that actually landed.
                undo: if ok_pairs.is_empty() {
                    None
                } else if cut {
                    Some(Undo::Move { pairs: ok_pairs.clone() })
                } else {
                    // Copy is undoable: undo moves the copies to Trash.
                    Some(Undo::Created { paths: ok_pairs.iter().map(|(_, d)| d.clone()).collect() })
                },
                refresh: true,
                // Fully successful cut-paste: clipboard sources are
                // gone from their old place; clear the stale cut.
                // Partial failure keeps it so the rest can be retried.
                clear_cut: if from_clipboard && cut && !cancelled && errors.is_empty() && done > 0 {
                    Some(paths.clone())
                } else {
                    None
                },
            });
            // Progress box is gone now. Optional hash verify runs
            // detached and only toasts if something mismatches.
            if verify_copy && !cut && !cancelled && errors.is_empty() {
                let txv = tx.clone();
                let vpairs = pairs.clone();
                std::thread::spawn(move || {
                    let mismatches = verify::verify_pairs(&vpairs);
                    if mismatches.is_empty() {
                        let _ = txv.send(Msg::Toast { label: "Copy verified OK".to_string(), error: false });
                    } else {
                        let reasons: Vec<String> = mismatches.iter().take(3).map(|m| m.reason()).collect();
                        let _ = txv.send(Msg::Toast { label: format!("Verify failed: {}", reasons.join("; ")), error: true });
                    }
                });
            }
        });
    }

    /// Move/copy explicit paths into dest_dir (drag-and-drop).
    fn do_drop(&mut self, paths: Vec<PathBuf>, dest_dir: PathBuf, copy: bool) {
        // Same-folder move is a no-op; same-folder Ctrl-drag copy is
        // allowed and pastes as "name (copy)".
        let paths = drop_paths_filter(paths, &dest_dir, copy);
        if paths.is_empty() {
            return;
        }
        // Do not touch the clipboard: a drop is not a copy/cut.
        self.do_paste_explicit(dest_dir, 0, Some((paths, !copy)), false);
    }

    fn do_trash_selected(&mut self) {
        let paths = self.active_selected_paths();
        if paths.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        self.op_label = Some("Moving to Trash…".to_string());
        std::thread::spawn(move || {
            let outcome = trash_paths_report(&paths);
            let n = outcome.trashed.len();
            let _ = tx.send(Msg::OpDone {
                label: format!("Moved {} to Trash", item_count_label(n)),
                error: outcome.error,
                // Undo covers exactly the subset that landed.
                undo: if outcome.trashed.is_empty() {
                    None
                } else {
                    Some(Undo::Trash { originals: outcome.trashed })
                },
                refresh: true, clear_cut: None,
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
                match remove_path(p) {
                    Ok(()) => {
                        // Deleting from Trash must not orphan the
                        // matching .trashinfo in ../info.
                        if let Some(info) = trash_info_for(p) {
                            let _ = fs::remove_file(info);
                        }
                    }
                    Err(e) => {
                        // Empty Trash queues files/ and info/ entries;
                        // an info file already removed above is done,
                        // not an error.
                        let already_gone = p.symlink_metadata().is_err()
                            && p.extension().map(|x| x == "trashinfo").unwrap_or(false);
                        if !already_gone {
                            errors.push(e);
                        }
                    }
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
                refresh: true, clear_cut: None,
            });
        });
        self.clear_selection();
    }

    fn do_undo(&mut self) { self.do_undo_redo(false); }
    fn do_redo(&mut self) { self.do_undo_redo(true); }
    fn do_undo_redo(&mut self, redo: bool) {
        let undo = if redo { self.redo_stack.pop() } else { self.undo_stack.pop() };
        let Some(undo) = undo else {
            self.toast(if redo { "Nothing to redo" } else { "Nothing to undo" }, ToastKind::Info);
            return;
        };
        // The inverse is computed from what actually changed and pushed
        // only on success (Msg::UndoDone); nothing is pushed up front.
        let tx = self.tx.clone();
        let verb = if redo { "Redid" } else { "Undid" };
        let label = format!("{verb}: {}", undo_label(&undo));
        std::thread::spawn(move || {
            let (result, inverse) = execute_undo(&undo);
            let restore = if inverse.is_none() && result.is_err() { Some(undo) } else { None };
            let _ = tx.send(Msg::UndoDone {
                label, error: result.err(), redo, inverse, restore,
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
            if let Some(sz) = self.folder_sizes.get(&e.path) {
                lines.push(("Folder size".into(), format!("{} ({} bytes)", human_size(*sz), sz)));
            } else if e.size > 0 {
                lines.push(("Folder size".into(), human_size(e.size)));
            }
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

    fn poll_open_request(&mut self, ctx: &egui::Context) {
        if self.open_req_last_check.elapsed() < Duration::from_millis(400) {
            ctx.request_repaint_after(Duration::from_millis(450));
            return;
        }
        self.open_req_last_check = Instant::now();
        ctx.request_repaint_after(Duration::from_millis(450));
        let req = open_request_path();
        if let Ok(text) = fs::read_to_string(&req) {
            let _ = fs::remove_file(&req);
            let path = PathBuf::from(text.trim());
            if path.is_dir() {
                self.new_tab(path);
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if path.exists() {
                if let Some(parent) = path.parent() {
                    self.new_tab(parent.to_path_buf());
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
        }
    }

    /// Drawer should be open right now (setting on, something
    /// selected, not Esc-dismissed for this selection).
    fn preview_visible(&self) -> bool {
        if !self.settings.preview || self.selected.is_empty() {
            return false;
        }
        match (&self.preview_dismissed, self.selected_entry()) {
            (Some(dismissed), Some(e)) => *dismissed != e.path,
            (Some(_), None) => false, // dismissed multi-selection
            _ => true,
        }
    }

    fn toggle_preview(&mut self) {
        if self.preview_dismissed.is_some() && self.settings.preview {
            // First toggle after Esc reopens the drawer instead of
            // turning the persisted setting off.
            self.preview_dismissed = None;
        } else {
            self.settings.preview = !self.settings.preview;
            self.preview_dismissed = None;
            self.save_settings_now();
        }
        self.update_preview();
    }

    fn update_preview(&mut self) {
        if !self.settings.preview {
            self.preview = None;
            return;
        }
        let Some(e) = self.selected_entry() else {
            self.preview = None;
            return;
        };
        if self.preview_dismissed.as_ref() == Some(&e.path) {
            return; // Esc-dismissed for this selection; stay closed
        }
        if self.preview_dismissed.is_some() {
            self.preview_dismissed = None; // selection moved on
        }
        if self
            .preview
            .as_ref()
            .map(|p| p.path == e.path && p.key == (e.size, e.modified))
            .unwrap_or(false)
        {
            return;
        }
        let mut pv = PreviewState {
            path: e.path.clone(),
            key: (e.size, e.modified),
            text: None,
            tex: None,
            requested: true,
            folder_count: if e.is_dir {
                fs::read_dir(&e.path).ok().map(|rd| rd.count())
            } else {
                None
            },
        };
        let ext = ext_lower(&e.path);
        if !e.is_dir && media2::is_audio_path(&e.path) {
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let text = media2::audio_info(&path).ok().map(|i| {
                    let mut t = i.display_title().unwrap_or_default();
                    if !t.is_empty() { t.push('\n'); }
                    t.push_str(&i.summary_line());
                    t
                });
                let _ = tx.send(Msg::PreviewText { path, text });
            });
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let img = media2::audio_cover_thumbnail(&path, 640).ok();
                let _ = tx.send(Msg::PreviewImg { path, img });
            });
        } else if !e.is_dir && is_image_ext(&ext) {
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let img = decode_thumbnail(&path, 640);
                let _ = tx.send(Msg::PreviewImg { path, img });
            });
        } else if !e.is_dir && ext == "pdf" {
            // PDF first-page preview via pdftoppm/mutool (cached PNG),
            // graceful fallback to badge if neither tool is installed.
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let img = media::pdf_first_page_png(&path, 900)
                    .ok()
                    .and_then(|png| decode_thumbnail(&png, 640));
                let _ = tx.send(Msg::PreviewImg { path, img });
            });
                } else if !e.is_dir && is_text_ext(&ext) {
            let tx = self.tx.clone();
            let path = e.path.clone();
            std::thread::spawn(move || {
                let text = fs::File::open(&path).ok().and_then(|mut f| {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while buf.len() < 16 * 1024 {
                        match f.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            Err(_) => return None,
                        }
                    }
                    buf.truncate(16 * 1024);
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
// v2 helpers: archive locations, entry factory, benchmark
// ---------------------------------------------------------------------------

const ARCHIVE_MARKER: &str = ".astro-archive";
fn archive_loc(archive: &Path, inner: &str) -> PathBuf {
    let mut p = archive.to_path_buf();
    p.push(ARCHIVE_MARKER);
    if !inner.is_empty() { p.push(inner); }
    p
}
fn parse_archive_loc(path: &Path) -> Option<(PathBuf, String)> {
    let s = path.to_string_lossy();
    let marker = format!("/{ARCHIVE_MARKER}");
    let pos = s.find(&marker)?;
    let archive = PathBuf::from(&s[..pos]);
    if !archive::is_archive(&archive) { return None; }
    let rest = &s[pos + marker.len()..];
    let inner = rest.trim_start_matches('/').to_string();
    Some((archive, inner))
}
fn real_dir_of(path: &Path) -> PathBuf {
    if let Some((archive, _)) = parse_archive_loc(path) {
        archive.parent().map(|p| p.to_path_buf()).unwrap_or(archive)
    } else { path.to_path_buf() }
}

fn make_entry(path: PathBuf, name: String, is_dir: bool, size: u64, modified: Option<SystemTime>, offset_secs: i64) -> Entry {
    Entry {
        name_lower: name.to_lowercase(),
        hidden: name.starts_with('.'),
        kind: kind_of(&path, is_dir),
        cat: category_of(&path, is_dir, false),
        size_text: if is_dir { "—".to_string() } else { human_size(size) },
        mod_text: modified.map(|t| format_time(t, offset_secs)).unwrap_or_default(),
        parent_text: path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        name, path, is_dir, is_symlink: false, size, modified,
    }
}
fn entry_for_path(path: &Path, offset_secs: i64) -> Option<Entry> {
    let meta = fs::symlink_metadata(path).ok()?;
    let is_dir = path.is_dir();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
    let mut e = make_entry(path.to_path_buf(), name, is_dir, if is_dir { 0 } else { meta.len() }, meta.modified().ok(), offset_secs);
    e.is_symlink = meta.file_type().is_symlink();
    if e.is_symlink && !is_dir { e.cat = Cat::Link; }
    Some(e)
}

/// Built-in speed test: scan 20k, copy 10k small files, index build+query.
/// Runs on a worker thread (or CLI). Cleans up its temp tree.
fn run_benchmark() -> String {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("astro-files").join(format!("bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("src");
    let _ = fs::create_dir_all(&src);
    for i in 0..20_100 {
        let _ = fs::write(src.join(format!("file-{i:05}.txt")), b"astro benchmark payload 0123456789");
    }
    let t0 = Instant::now();
    let mut scanned = scan_dir(&src, 0).unwrap_or_default();
    let scan_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let entries = scanned.len();
    let ts = Instant::now();
    sort_entries(&mut scanned, SortKey::Name, true, true);
    let sort_ms = ts.elapsed().as_secs_f64() * 1000.0;
    // copy 10k of them
    let copy_src = base.join("copy-src");
    let _ = fs::create_dir_all(&copy_src);
    for i in 0..10_000 {
        let _ = fs::hard_link(src.join(format!("file-{i:05}.txt")), copy_src.join(format!("file-{i:05}.txt")));
    }
    let ctl = engine::OpControl::new();
    let t1 = Instant::now();
    let errs = engine::copy_pairs(&[(copy_src, base.join("copy-dst"))], &ctl, &|_| {});
    let copy_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let t2 = Instant::now();
    let idx = search_index::build_index(&src);
    let index_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let t3 = Instant::now();
    let hits = search_index::query(&idx, "file-123", 200);
    let query_ms = t3.elapsed().as_secs_f64() * 1000.0;
    let _ = fs::remove_dir_all(&base);
    format!(
        "Astro Files speed test\n\nScan+sort 20,100 files: {:.1} ms (scan {scan_ms:.1} + sort {sort_ms:.1}, {entries} items)\nCopy 10,000 small files: {copy_ms:.1} ms{}\nSearch index build (20,100): {index_ms:.1} ms\nSearch query: {query_ms:.2} ms ({} results)",
        scan_ms + sort_ms,
        if errs.is_empty() { String::new() } else { format!(" ({} errors)", errs.len()) },
        hits.len()
    )
}

impl App {
    fn save_session_now(&self) {
        if self.screenshot.is_some() { return; }
        let mut tabs: Vec<PathBuf> = self.tabs.iter().map(|t| real_dir_of(&t.cwd)).collect();
        if let Some(t) = tabs.get_mut(self.active_tab) { *t = real_dir_of(&self.cwd); }
        extras::save_session(&tabs, &self.pinned, self.active_tab, self.dual, &self.pane2.cwd);
    }
    fn restore_session(&mut self) {
        if self.screenshot.is_some() { return; }
        if let Some((tabs, pinned, active, dual, pane2)) = extras::load_session() {
            if tabs.is_empty() { return; }
            self.tabs = tabs.iter().map(|p| Tab { cwd: p.clone(), back: Vec::new(), forward: Vec::new() }).collect();
            self.pinned = pinned;
            self.active_tab = active.min(self.tabs.len() - 1);
            self.dual = dual;
            if let Some(p) = pane2 { self.pane2.cwd = p; }
            let cwd = self.tabs[self.active_tab].cwd.clone();
            self.session_restored = true;
            if self.dual { self.scan_pane2(); }
            self.navigate_no_history(cwd);
        }
    }
    fn refresh_git(&mut self) {
        let cwd = real_dir_of(&self.cwd);
        self.git = None;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let info = extras::find_git_root(&cwd).map(|root| extras::git_status(&root));
            let _ = tx.send(Msg::GitReady { cwd, info });
        });
    }
    fn scan_pane2(&mut self) {
        self.pane2.loading = true;
        let cwd = self.pane2.cwd.clone();
        let tx = self.tx.clone();
        let offset = self.offset_secs;
        let hidden = self.settings.hidden;
        std::thread::spawn(move || {
            let mut entries = scan_dir(&cwd, offset).unwrap_or_default();
            if !hidden { entries.retain(|e| !e.hidden); }
            sort_entries(&mut entries, SortKey::Name, true, true);
            let _ = tx.send(Msg::Pane2Scan { cwd, entries });
        });
    }
    fn navigate_pane2(&mut self, path: PathBuf) {
        if !path.is_dir() { return; }
        if path != self.pane2.cwd {
            self.pane2.back.push(self.pane2.cwd.clone());
            self.pane2.forward.clear();
        }
        self.pane2.cwd = path;
        self.pane2.selected.clear();
        self.pane2.anchor = None;
        self.scan_pane2();
        self.save_session_now();
    }
    fn toggle_dual(&mut self) {
        self.dual = !self.dual;
        if self.dual {
            if self.pane2.entries.is_empty() { self.pane2.cwd = real_dir_of(&self.cwd); }
            self.scan_pane2();
        } else {
            self.active_pane = 0;
        }
        self.save_session_now();
    }
    fn active_cwd(&self) -> PathBuf {
        if self.dual && self.active_pane == 1 { self.pane2.cwd.clone() } else { real_dir_of(&self.cwd) }
    }
    fn active_selected_paths(&self) -> Vec<PathBuf> {
        if self.dual && self.active_pane == 1 {
            self.pane2.entries.iter().filter(|e| self.pane2.selected.contains(&e.path)).map(|e| e.path.clone()).collect()
        } else { self.selected_paths() }
    }
    fn in_archive(&self) -> bool { parse_archive_loc(&self.cwd).is_some() }
    /// True (with a toast) when the ACTIVE pane is inside an archive:
    /// paste/new/rename/delete must not silently act on the archive's
    /// parent folder (active_cwd) or on fake archive-internal paths.
    fn archive_readonly_guard(&mut self) -> bool {
        if self.in_archive() && !(self.dual && self.active_pane == 1) {
            self.toast("Archive is read-only — use Extract", ToastKind::Info);
            true
        } else {
            false
        }
    }
    fn active_is_trash(&self) -> bool {
        let trash = extras::trash_dir().join("files");
        if self.dual && self.active_pane == 1 {
            self.pane2.cwd == trash
        } else {
            self.cwd == trash
        }
    }
}

// ---------------------------------------------------------------------------
// Actions / keyboard / selection
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Act {
    Navigate(PathBuf),
    NavigateTrash,
    EmptyTrash,
    NewTabPath(PathBuf),
    UndoToast(usize),
    OpenWith(PathBuf),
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
    Redo,
    Drop { paths: Vec<PathBuf>, dest: PathBuf, copy: bool },
    OpenContaining(PathBuf),
    ExtractHere(PathBuf),
    CompressZip,
    BulkRename,
    FolderSize(PathBuf),
    DiskUsage,
    Tag(PathBuf, u8),
    RestoreTrash(PathBuf),
    CopyToOtherPane,
    MoveToOtherPane,
    ToggleDual,
    TogglePreview,
    CompressFormat(u8),
    CompressDialog,
    Network,
    ConnectServer,
    Palette,
    Benchmark,
    ToggleDefaultFm,
    FindDuplicates,
    BatchImage,
    Checksum(PathBuf),
    SplitFile(PathBuf),
    JoinParts(PathBuf),
    SecureDelete,
    ToggleFavorite(PathBuf),
    OpenVsCode(PathBuf),
    UndoHistory,
    MountDevice(PathBuf),
    UnmountDevice(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileShortcut { Copy, Cut, Paste, SelectAll }

/// Decide file shortcuts. egui/winit may deliver Ctrl+C/X/V as
/// Event::Copy/Cut/Paste instead of (or as well as) a key press, so both
/// forms count. A focused *button/row* must not block shortcuts; only a
/// real text field (search/address/dialog/palette) keeps them for text.
fn file_shortcut(
    ctrl: bool,
    shift: bool,
    key: Option<egui::Key>,
    copy_event: bool,
    cut_event: bool,
    paste_event: bool,
    text_focused: bool,
) -> Option<FileShortcut> {
    if text_focused {
        return None;
    }
    if copy_event || (ctrl && !shift && key == Some(egui::Key::C)) {
        Some(FileShortcut::Copy)
    } else if cut_event || (ctrl && !shift && key == Some(egui::Key::X)) {
        Some(FileShortcut::Cut)
    } else if paste_event || (ctrl && !shift && key == Some(egui::Key::V)) {
        Some(FileShortcut::Paste)
    } else if ctrl && !shift && key == Some(egui::Key::A) {
        Some(FileShortcut::SelectAll)
    } else {
        None
    }
}

fn fmt_eta(secs: Option<f64>) -> String {
    match secs {
        Some(e) if e.is_finite() && e >= 0.0 => {
            let e = e.ceil() as u64;
            if e < 60 { format!("{e}s left") }
            else if e < 3600 { format!("{}m {:02}s left", e / 60, e % 60) }
            else { format!("{}h {:02}m left", e / 3600, (e % 3600) / 60) }
        }
        _ => "Calculating…".to_string(),
    }
}


/// Strip a known archive extension (for the Compress… name field).
fn strip_archive_ext(name: &str) -> &str {
    let lower = name.to_lowercase();
    for ext in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz",
                ".tzst", ".tbz2", ".zip", ".7z", ".tar", ".rar"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return &name[..name.len() - ext.len()];
        }
    }
    name
}

fn compress_base_name(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        let name = file_name_of(&paths[0]);
        let stem = strip_archive_ext(&name);
        // file.txt -> file ; folder -> folder ; .hidden -> .hidden
        let stem = if paths[0].is_dir() { stem } else {
            match stem.rfind('.') {
                Some(i) if i > 0 => &stem[..i],
                _ => stem,
            }
        };
        if stem.is_empty() { "archive".to_string() } else { stem.to_string() }
    } else {
        "archive".to_string()
    }
}

/// First free `base<ext>` / `base (2)<ext>` … in dir (split parts
/// `name<ext>.001` also count as taken). Never overwrites.
fn unique_archive_dest(dir: &Path, base: &str, format: archive::CompressFormat, split: bool) -> PathBuf {
    let ext = format.extension();
    for n in 1..10_000 {
        let cand = if n == 1 {
            dir.join(format!("{base}{ext}"))
        } else {
            dir.join(format!("{base} ({n}){ext}"))
        };
        let taken = cand.symlink_metadata().is_ok()
            || (split && PathBuf::from(format!("{}.001", cand.display())).symlink_metadata().is_ok());
        if !taken {
            return cand;
        }
    }
    dir.join(format!("{base}{ext}"))
}

fn fmt_elapsed(secs: u64) -> String {
    if secs < 60 { format!("{secs}s elapsed") }
    else if secs < 3600 { format!("{}m {:02}s elapsed", secs / 60, secs % 60) }
    else { format!("{}h {:02}m elapsed", secs / 3600, (secs % 3600) / 60) }
}

/// Progress callback for archive workers: converts ArchiveProgress into
/// the shared op popup snapshot (percent / speed / ETA), throttled.
fn archive_progress_cb(
    tx: Sender<Msg>,
    label: String,
) -> impl FnMut(&archive::ArchiveProgress) {
    let start = Instant::now();
    let mut last_send = Instant::now() - Duration::from_millis(250);
    // Same stable estimator as copy/move (3.0.5).
    let mut est = engine::RateEstimator::new();
    move |p: &archive::ArchiveProgress| {
        let now = Instant::now();
        let done = p.total_bytes > 0 && p.done_bytes >= p.total_bytes;
        if !done && now.duration_since(last_send) < Duration::from_millis(250) {
            return;
        }
        last_send = now;
        let frac = if p.total_bytes > 0 {
            (p.done_bytes as f64 / p.total_bytes as f64).min(1.0) as f32
        } else if p.total_files > 0 {
            (p.done_files as f64 / p.total_files as f64).min(1.0) as f32
        } else {
            0.0
        };
        let (speed, eta) = est.update(
            start.elapsed().as_secs_f64(),
            p.done_bytes, p.done_files, p.total_bytes, p.total_files, false,
        );
        let _ = tx.send(Msg::OpProgress {
            label: label.clone(),
            frac,
            snap: Some(engine::ProgressSnap {
                done_bytes: p.done_bytes,
                total_bytes: p.total_bytes,
                done_files: p.done_files,
                total_files: p.total_files,
                speed_bps: speed,
                eta_secs: eta,
                current: p.current.clone(),
            }),
        });
    }
}

impl App {
    /// Start compressing `paths` into dest_dir/base_name with real
    /// format/level/password/split, wired to the shared progress popup
    /// (op_ctl pause/cancel + op_snap percent/speed/ETA).
    fn start_compress(
        &mut self,
        paths: Vec<PathBuf>,
        dest_dir: PathBuf,
        base_name: &str,
        opts: archive::CompressOptions,
    ) {
        if self.op_ctl.is_some() {
            self.toast("Wait for the current operation to finish", ToastKind::Info);
            return;
        }
        if paths.is_empty() {
            self.toast("Select something to compress first", ToastKind::Info);
            return;
        }
        if parse_archive_loc(&dest_dir).is_some() {
            self.toast("Archives are read-only — extract first", ToastKind::Info);
            return;
        }
        let base = strip_archive_ext(base_name.trim()).trim().to_string();
        if base.is_empty() || base.contains('/') {
            self.toast("Give the archive a valid name", ToastKind::Error);
            return;
        }
        if let Some(hint) = opts.format.missing_tool_hint(&opts) {
            self.toast(hint, ToastKind::Error);
            return;
        }
        let dest = unique_archive_dest(&dest_dir, &base, opts.format, opts.split_mb.is_some());
        let ctl = engine::OpControl::new();
        self.op_ctl = Some(ctl.clone());
        self.op_title = format!("Compressing to {}…", file_name_of(&dest));
        self.op_label = Some(self.op_title.clone());
        self.op_frac = Some(0.0);
        self.op_snap = None;
        self.op_started = Some(Instant::now());
        let tx = self.tx.clone();
        let label = self.op_title.clone();
        std::thread::spawn(move || {
            let mut cb = archive_progress_cb(tx.clone(), label);
            let r = archive::create_archive(&paths, &dest, &opts, &ctl, &mut cb);
            let (label, error, undo) = match r {
                Ok(created) => (
                    format!("Created {}", created.iter().map(|p| file_name_of(p)).collect::<Vec<_>>().join(", ")),
                    None,
                    Some(Undo::Created { paths: created }),
                ),
                Err(e) if e == archive::CANCELLED => ("Compression cancelled".to_string(), None, None),
                Err(e) => ("Compress failed".to_string(), Some(e), None),
            };
            let _ = tx.send(Msg::OpDone { label, error, undo, refresh: true, clear_cut: None });
        });
    }

    /// Extract with staging safety + shared progress popup.
    fn start_extract(&mut self, archive_path: PathBuf) {
        if self.op_ctl.is_some() {
            self.toast("Wait for the current operation to finish", ToastKind::Info);
            return;
        }
        let dest_parent = real_dir_of(&self.cwd);
        let name = file_name_of(&archive_path);
        let stem = strip_archive_ext(&name).to_string();
        let stem = if stem.is_empty() { "extracted".to_string() } else { stem };
        let dest = unique_dest(&dest_parent, &stem);
        let ctl = engine::OpControl::new();
        self.op_ctl = Some(ctl.clone());
        self.op_title = format!("Extracting {name}…");
        self.op_label = Some(self.op_title.clone());
        self.op_frac = Some(0.0);
        self.op_snap = None;
        self.op_started = Some(Instant::now());
        let tx = self.tx.clone();
        let label = self.op_title.clone();
        std::thread::spawn(move || {
            let mut cb = archive_progress_cb(tx.clone(), label);
            let r = archive::extract_archive_progress(&archive_path, &dest, &ctl, &mut cb);
            let (label, error, undo) = match r {
                Ok(n) => (
                    format!("Extracted {n} file(s) to {}", file_name_of(&dest)),
                    None,
                    Some(Undo::Created { paths: vec![dest.clone()] }),
                ),
                Err(e) if e == archive::CANCELLED => ("Extraction cancelled".to_string(), None, None),
                Err(e) => ("Extract failed".to_string(), Some(e), None),
            };
            let _ = tx.send(Msg::OpDone { label, error, undo, refresh: true, clear_cut: None });
        });
    }

    fn apply_act(&mut self, act: Act, ctx: &egui::Context) {
        match act {
            Act::Navigate(p) => self.navigate(p, true),
            Act::NavigateTrash => {
                let trash = extras::trash_dir().join("files");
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
            Act::NewTabPath(p) => self.new_tab(p),
            Act::OpenWith(p) => {
                let apps = open_with_apps(&p);
                self.dialog = Dialog::OpenWith { path: p, apps };
            }
            Act::Back => self.go_back(),
            Act::Forward => self.go_forward(),
            Act::Up => self.go_up(),
            Act::Refresh => {
                self.status.clear();
                self.start_scan();
            }
            Act::Copy => self.do_copy_cut(false, ctx),
            Act::Cut => self.do_copy_cut(true, ctx),
            Act::Paste => {
                if !self.archive_readonly_guard() {
                    let dest = self.active_cwd();
                    self.do_paste(dest, 0);
                }
            }
            Act::Rename => {
                if self.archive_readonly_guard() { return; }
                if self.active_selected_paths().len() >= 2 {
                    let paths = self.active_selected_paths();
                    self.dialog = Dialog::BulkRename { paths, pattern: "{name}-{n:03}".to_string() };
                } else if let Some(p) = self.active_selected_paths().into_iter().next() {
                    let text = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.dialog = Dialog::Rename { path: p, text };
                }
            }
            Act::Trash => {
                if self.archive_readonly_guard() {
                    // blocked with toast
                } else if self.active_is_trash() {
                    // Delete inside Trash = permanent delete, through
                    // the existing confirmation dialog.
                    let paths = self.active_selected_paths();
                    if !paths.is_empty() {
                        self.dialog = Dialog::ConfirmPermanent { paths };
                    }
                } else {
                    self.do_trash_selected();
                }
            }
            Act::EmptyTrash => {
                let files_dir = extras::trash_dir().join("files");
                let info_dir = extras::trash_dir().join("info");
                let mut paths: Vec<PathBuf> = Vec::new();
                for dir in [&files_dir, &info_dir] {
                    if let Ok(rd) = fs::read_dir(dir) {
                        paths.extend(rd.flatten().map(|e| e.path()));
                    }
                }
                if paths.is_empty() {
                    self.toast("Trash is already empty", ToastKind::Info);
                } else {
                    self.dialog = Dialog::ConfirmPermanent { paths };
                }
            }
            Act::Permanent => {
                if self.archive_readonly_guard() { return; }
                let paths = self.active_selected_paths();
                if !paths.is_empty() {
                    self.dialog = Dialog::ConfirmPermanent { paths };
                }
            }
            Act::NewFolder => {
                if self.archive_readonly_guard() { return; }
                self.dialog = Dialog::NewFolder {
                    text: "New Folder".to_string(),
                }
            }
            Act::NewFile => {
                if self.archive_readonly_guard() { return; }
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
                if open_terminal_here(&self.active_cwd()) {
                    self.toast(
                        format!("Terminal opened in {}", self.active_cwd().display()),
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
                self.record_folder_view();
                self.resort_and_refilter();
            }
            Act::Undo => self.do_undo(),
            Act::UndoToast(depth) => {
                self.toasts.retain(|t| t.undo_depth != depth);
                if self.undo_stack.len() == depth {
                    self.do_undo();
                } else {
                    self.toast("That undo is no longer available", ToastKind::Info);
                }
            }
            Act::Redo => self.do_redo(),
            Act::OpenContaining(p) => {
                if let Some(parent) = p.parent().map(|x| x.to_path_buf()) {
                    self.filter_text.clear();
                    self.searching = false;
                    self.search_global = false;
                    self.navigate(parent, true);
                    self.selected.insert(p);
                }
            }
            Act::ExtractHere(p) => self.start_extract(p),
            Act::CompressZip => {
                let paths = self.active_selected_paths();
                let base = compress_base_name(&paths);
                let dest_dir = self.active_cwd();
                self.start_compress(paths, dest_dir, &base,
                    archive::CompressOptions::new(archive::CompressFormat::Zip));
            }
            Act::BulkRename => {
                if self.archive_readonly_guard() { return; }
                let paths = self.active_selected_paths();
                if paths.len() >= 2 {
                    self.dialog = Dialog::BulkRename { paths, pattern: "{name}-{n:03}".to_string() };
                } else {
                    self.toast("Select 2 or more items for bulk rename", ToastKind::Info);
                }
            }
            Act::FolderSize(p) => {
                let tx = self.tx.clone();
                let cwd = self.cwd.clone();
                self.toast("Calculating folder size…", ToastKind::Info);
                std::thread::spawn(move || {
                    let (size, _files) = engine::folder_size(&p);
                    let mut sizes = HashMap::new();
                    sizes.insert(p, size);
                    let _ = tx.send(Msg::FolderSizes { cwd, sizes });
                });
            }
            Act::DiskUsage => {
                self.dialog = Dialog::DiskUsage { rows: None };
                let tx = self.tx.clone();
                let root = self.active_cwd();
                std::thread::spawn(move || {
                    let rows = engine::disk_usage_children(&root);
                    let _ = tx.send(Msg::DiskUsage { rows });
                });
            }
            Act::Tag(p, color) => {
                if color == 0 { self.tags.remove(&p); } else { self.tags.insert(p, color); }
                extras::save_tags(&self.tags);
            }
            Act::RestoreTrash(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let item = extras::trash_items().into_iter().find(|i| i.name == name);
                    let (label, error) = match item {
                        Some(it) => match extras::restore_trash(&it) {
                            Ok(dest) => (format!("Restored to {}", dest.display()), None),
                            Err(e) => ("Restore failed".into(), Some(e)),
                        },
                        None => ("Restore failed".into(), Some("trash info not found".into())),
                    };
                    let _ = tx.send(Msg::OpDone { label, error, undo: None, refresh: true, clear_cut: None });
                });
            }
            Act::CopyToOtherPane | Act::MoveToOtherPane => {
                if self.dual {
                    let paths = self.active_selected_paths();
                    let dest = if self.active_pane == 0 { self.pane2.cwd.clone() } else { real_dir_of(&self.cwd) };
                    if !paths.is_empty() {
                        // Explicit paths: the system clipboard must never
                        // substitute different files here.
                        let cut = matches!(act, Act::MoveToOtherPane);
                        self.do_paste_explicit(dest, 0, Some((paths, cut)), false);
                    }
                }
            }
            Act::ToggleDual => self.toggle_dual(),
            Act::TogglePreview => self.toggle_preview(),
            Act::CompressFormat(fmt) => {
                // Quick compress in the chosen real format, defaults.
                let Some(format) = archive::CompressFormat::from_index(fmt) else { return };
                let paths = self.active_selected_paths();
                let base = compress_base_name(&paths);
                let dest_dir = self.active_cwd();
                self.start_compress(paths, dest_dir, &base,
                    archive::CompressOptions::new(format));
            }
            Act::CompressDialog => {
                let paths = self.active_selected_paths();
                if paths.is_empty() {
                    self.toast("Select something to compress first", ToastKind::Info);
                } else if parse_archive_loc(&self.active_cwd()).is_some() {
                    self.toast("Archives are read-only — extract first", ToastKind::Info);
                } else {
                    self.dialog = Dialog::Compress {
                        name: compress_base_name(&paths),
                        dest_dir: self.active_cwd(),
                        paths,
                        format: archive::CompressFormat::Zip.index(),
                        level: 6,
                        password: String::new(),
                        confirm: String::new(),
                        show_password: false,
                        split: false,
                        split_mb: "100".to_string(),
                    };
                }
            }
            Act::Network => {
                let gvfs = gvfs_dir();
                if gvfs.is_dir() && fs::read_dir(&gvfs).map(|mut d| d.next().is_some()).unwrap_or(false) {
                    self.navigate(gvfs, true);
                } else {
                    self.toast("No network mounts yet \u{2014} connect to a server first", ToastKind::Info);
                    self.dialog = Dialog::ConnectServer { text: "smb://".to_string() };
                }
            }
            Act::ConnectServer => {
                self.dialog = Dialog::ConnectServer { text: "smb://".to_string() };
            }
            Act::MountDevice(device) => {
                if self.device_busy.is_some() {
                    self.toast("Wait for the device to finish", ToastKind::Info);
                } else if let Some(mp) = self.devices_list.iter()
                    .find(|d| d.device == device)
                    .and_then(|d| d.mountpoint.clone())
                {
                    self.navigate(mp, true);
                } else {
                    self.device_busy = Some(device.clone());
                    self.toast("Mounting device…", ToastKind::Info);
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let result = extras::mount_device(&device);
                        let _ = tx.send(Msg::DeviceMounted { device, result });
                    });
                }
            }
            Act::UnmountDevice(device) => {
                if self.device_busy.is_some() {
                    self.toast("Wait for the device to finish", ToastKind::Info);
                } else {
                    let label = self.devices_list.iter()
                        .find(|d| d.device == device)
                        .map(|d| d.label.clone())
                        .unwrap_or_else(|| "Device".to_string());
                    self.device_busy = Some(device.clone());
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let result = extras::unmount_device(&device);
                        let _ = tx.send(Msg::DeviceUnmounted { device, label, result });
                    });
                }
            }
            Act::Palette => { self.palette = Some((String::new(), 0)); }
            Act::Benchmark => {
                self.dialog = Dialog::Benchmark { text: None };
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let text = run_benchmark();
                    let _ = tx.send(Msg::BenchmarkDone { text });
                });
            }
            Act::ToggleDefaultFm => {
                let is_default = extras::default_fm().as_deref() == Some("astro-files.desktop");
                match extras::set_default_fm(!is_default) {
                    Ok(msg) => self.toast(msg, ToastKind::Ok),
                    Err(e) => self.toast(e, ToastKind::Error),
                }
                self.default_fm_cache = extras::default_fm();
            }
            Act::FindDuplicates => {
                let root = self.active_cwd();
                self.dialog = Dialog::Duplicates { root: root.clone(), groups: None, checked: HashSet::new() };
                let tx = self.tx.clone();
                self.op_label = Some("Finding duplicates\u{2026}".into());
                std::thread::spawn(move || {
                    let groups = tools::find_duplicates(&root, &|_| {});
                    let _ = tx.send(Msg::Duplicates { groups });
                });
            }
            Act::BatchImage => {
                let paths: Vec<PathBuf> = self.active_selected_paths().into_iter()
                    .filter(|p| media::ImgFormat::from_path(p).is_some()).collect();
                if paths.is_empty() {
                    self.toast("Select image files first", ToastKind::Info);
                } else {
                    self.dialog = Dialog::BatchImage { paths, fmt: 0, max_dim: "1920".to_string() };
                }
            }
            Act::Checksum(p) => {
                self.dialog = Dialog::Checksum { path: p.clone(), result: None, compare: String::new() };
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = tools::sha256_file(&p).and_then(|sha| tools::md5_file(&p).map(|md5| (sha, md5)));
                    let _ = tx.send(Msg::Checksum { path: p, result });
                });
            }
            Act::SplitFile(p) => {
                self.dialog = Dialog::Split { path: p, size_mb: "100".to_string() };
            }
            Act::JoinParts(p) => {
                let tx = self.tx.clone();
                self.op_label = Some("Joining parts\u{2026}".into());
                std::thread::spawn(move || {
                    let r = tools::join_parts(&p);
                    let _ = tx.send(Msg::OpDone {
                        label: match &r { Ok(out) => format!("Joined into {}", out.display()), Err(_) => "Join failed".into() },
                        error: r.err(), undo: None, refresh: true, clear_cut: None,
                    });
                });
            }
            Act::SecureDelete => {
                if self.archive_readonly_guard() { return; }
                let paths = self.active_selected_paths();
                if !paths.is_empty() {
                    self.dialog = Dialog::SecureDelete { paths };
                }
            }
            Act::ToggleFavorite(p) => {
                if let Some(pos) = self.favorites.iter().position(|f| f == &p) {
                    self.favorites.remove(pos);
                    self.toast("Removed from Favorites", ToastKind::Info);
                } else {
                    self.favorites.push(p);
                    self.toast("Added to Favorites", ToastKind::Ok);
                }
                tools::save_favorites(&self.favorites);
            }
            Act::OpenVsCode(p) => {
                let spawned = Command::new("code").arg(&p).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
                    .or_else(|_| Command::new("codium").arg(&p).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn());
                match spawned {
                    Ok(_) => self.toast("Opening in VS Code\u{2026}", ToastKind::Info),
                    Err(_) => self.toast("VS Code not found (install 'code' command)", ToastKind::Error),
                }
            }
            Act::UndoHistory => { self.dialog = Dialog::UndoHistory; }
            Act::Drop { paths, dest, copy } => self.do_drop(paths, dest, copy),
        }
    }

    fn move_selection_to(&mut self, pos: usize) {
        if self.display.is_empty() { return; }
        let pos = pos.min(self.display.len() - 1);
        self.anchor = Some(pos);
        self.selected.clear();
        self.selected.insert(self.entries[self.display[pos]].path.clone());
        self.scroll_target = Some(pos);
        self.refresh_sel_stats();
        self.update_preview();
    }
    fn move_selection(&mut self, delta: isize) {
        if self.display.is_empty() {
            return;
        }
        let next = match self.anchor {
            Some(cur) => (cur as isize + delta).clamp(0, self.display.len() as isize - 1) as usize,
            // First arrow press selects first (down/right) or last (up/left).
            None if delta.abs() < 1000 && delta < 0 => self.display.len() - 1,
            None if delta.abs() < 1000 => 0,
            None => (delta).clamp(0, self.display.len() as isize - 1) as usize,
        };
        self.anchor = Some(next);
        self.selected.clear();
        self.selected
            .insert(self.entries[self.display[next]].path.clone());
        self.scroll_target = Some(next);
        self.refresh_sel_stats();
        self.update_preview();
    }


    /// Copy/move progress popup: a foreground overlay card (like Nemo /
    /// rustyfiles). It lives in an egui::Area anchored to the window, so
    /// it can NEVER resize panels or shift layout (2.1.1 lesson).
    fn progress_popup(&mut self, ctx: &egui::Context, pal: &Pal) {
        let Some(ctl) = self.op_ctl.clone() else { return };
        let paused = ctl.paused.load(std::sync::atomic::Ordering::Relaxed);
        let snap = self.op_snap.clone();
        let frac = self.op_frac.unwrap_or(0.0).clamp(0.0, 1.0);
        // Unknown total (tar-family extraction): indeterminate bar.
        let unknown_total = snap.as_ref().map(|s| s.total_bytes == 0 && s.total_files == 0).unwrap_or(false);
        let elapsed = self.op_started.map(|t| t.elapsed().as_secs());
        let title = if paused {
            "Paused".to_string()
        } else if frac >= 1.0 {
            "Finishing…".to_string()
        } else if !self.op_title.is_empty() {
            self.op_title.clone()
        } else {
            "Copying / moving…".to_string()
        };
        egui::Area::new(egui::Id::new("op_progress_popup"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -44.0 + 14.0 * (1.0 - ctx.animate_bool_with_time_and_easing(egui::Id::new("op_popup_in"), true, 0.22, egui::emath::easing::cubic_out))))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(pal.surface)
                    .stroke(egui::Stroke::new(1.0_f32, pal.border))
                    .rounding(egui::Rounding::same(14.0))
                    .inner_margin(egui::Margin::symmetric(16.0, 14.0))
                    .shadow(egui::epaint::Shadow { offset: egui::vec2(0.0, 6.0), blur: 18.0, spread: 0.0, color: egui::Color32::from_black_alpha(110) })
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(title).size(15.0).strong().color(pal.text));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                let pct = if unknown_total { "…".to_string() }
                                    else { format!("{:.0}%", frac * 100.0) };
                                ui.label(egui::RichText::new(pct).size(15.0).strong().color(pal.accent));
                            });
                        });
                        ui.add_space(8.0);
                        // Paint-only bar inside the overlay card.
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(360.0, 10.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 5.0, pal.surface2);
                        if unknown_total && !paused {
                            // Sliding segment: working, total not known yet.
                            let t = (ctx.input(|i| i.time) as f32 * 0.35).fract();
                            let seg_w = rect.width() * 0.3;
                            let x = rect.left() + t * (rect.width() + seg_w) - seg_w;
                            let seg = egui::Rect::from_min_max(
                                egui::pos2(x.max(rect.left()), rect.top()),
                                egui::pos2((x + seg_w).min(rect.right()), rect.bottom()),
                            );
                            if seg.width() > 0.0 {
                                ui.painter().rect_filled(seg, 5.0, pal.accent);
                            }
                        } else {
                            let mut fill = rect;
                            fill.set_width(rect.width() * frac);
                            if frac > 0.0 {
                                ui.painter().rect_filled(fill, 5.0, pal.accent);
                            }
                        }
                        ui.add_space(8.0);
                        if let Some(s) = &snap {
                            let speed = if s.speed_bps > 0.0 { format!("{}/s", human_size(s.speed_bps as u64)) } else { "—/s".to_string() };
                            let files_part = if s.total_files > 0 {
                                format!("{} of {} files", s.done_files, s.total_files)
                            } else {
                                format!("{} files", s.done_files)
                            };
                            let bytes_part = if s.total_bytes > 0 {
                                format!("{} / {}", human_size(s.done_bytes), human_size(s.total_bytes))
                            } else {
                                human_size(s.done_bytes)
                            };
                            ui.label(egui::RichText::new(format!(
                                "{files_part}  ·  {bytes_part}"
                            )).size(13.0).color(pal.text));
                            let elapsed_part = elapsed.map(|e| format!("  ·  {}", fmt_elapsed(e))).unwrap_or_default();
                            ui.label(egui::RichText::new(format!(
                                "Speed {speed}  ·  {}{elapsed_part}",
                                fmt_eta(s.eta_secs)
                            )).size(13.0).color(pal.muted));
                            if !s.current.is_empty() {
                                ui.label(egui::RichText::new(truncate_to(&s.current, 52)).size(12.0).color(pal.faint));
                            }
                        } else if let Some(label) = &self.op_label {
                            ui.label(egui::RichText::new(truncate_to(label, 52)).size(13.0).color(pal.muted));
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button(if paused { "▶ Resume" } else { "⏸ Pause" }).clicked() {
                                ctl.paused.store(!paused, std::sync::atomic::Ordering::Relaxed);
                            }
                            if ui.button("✕ Cancel").clicked() {
                                ctl.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                                ctl.paused.store(false, std::sync::atomic::Ordering::Relaxed);
                            }
                        });
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(80));
    }


    fn handle_keys(&mut self, ctx: &egui::Context, acts: &std::cell::RefCell<Vec<Act>>) {
        // Only real text entry blocks file shortcuts. Previously ANY
        // focused widget (a clicked row/button/search box left focused)
        // set typing=true forever, so Ctrl+C/V/X/A silently did nothing.
        let focused_id = ctx.memory(|m| m.focused());
        let text_focused = self.palette.is_some()
            || !matches!(self.dialog, Dialog::None)
            || focused_id == Some(egui::Id::new("filter_edit"))
            || focused_id == Some(egui::Id::new("path_edit"));
        let typing = text_focused;
        let (ctrl, shift, alt) =
            ctx.input(|i| (i.modifiers.ctrl, i.modifiers.shift, i.modifiers.alt));
        let pressed = |k: egui::Key| ctx.input(|i| i.key_pressed(k));
        let push = |a: Act| acts.borrow_mut().push(a);

        // Modal gate: while a dialog or the palette is open, global
        // shortcuts must not act on the window behind it. Esc closes.
        if !matches!(self.dialog, Dialog::None) || self.palette.is_some() {
            if pressed(egui::Key::Escape) {
                self.dialog = Dialog::None;
                self.palette = None;
            }
            return;
        }

        if ctrl && pressed(egui::Key::L) {
            self.path_editing = true;
            self.path_text = self.cwd.display().to_string();
            self.focus_path = true;
            return;
        }
        if ctrl && shift && pressed(egui::Key::H) {
            push(Act::UndoHistory);
            return;
        }
        if ctrl && pressed(egui::Key::Backtick) {
            push(Act::Terminal);
            return;
        }
        if ctrl && shift && pressed(egui::Key::O) {
            let p = self.selected_entry().map(|e| e.path).unwrap_or_else(|| self.active_cwd());
            push(Act::OpenVsCode(p));
            return;
        }
        if ctrl && pressed(egui::Key::F) {
            self.focus_filter = true;
            return;
        }
        if ctrl && shift && pressed(egui::Key::T) {
            if let Some(p) = self.closed_tabs.pop() {
                self.new_tab(p);
            }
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
            self.palette = Some((String::new(), 0));
            return;
        }
        if ctrl && shift && pressed(egui::Key::V) {
            self.toggle_preview();
            return;
        }
        if pressed(egui::Key::F3) || (ctrl && shift && pressed(egui::Key::D)) {
            self.toggle_dual();
            return;
        }
        if self.dual && (pressed(egui::Key::F6) || (!typing && pressed(egui::Key::Tab))) {
            self.active_pane = 1 - self.active_pane;
            return;
        }
        if ctrl && shift && pressed(egui::Key::C) {
            push(Act::CopyToOtherPane);
            return;
        }
        if ctrl && shift && pressed(egui::Key::M) {
            push(Act::MoveToOtherPane);
            return;
        }
        // File shortcuts first-class: handle egui Copy/Cut/Paste events
        // as well as Ctrl+key, whenever no text field owns the keyboard.
        {
            let (copy_ev, cut_ev, paste_ev, key) = ctx.input(|i| {
                let mut c = false; let mut x = false; let mut v = false; let mut k = None;
                for e in &i.events {
                    match e {
                        egui::Event::Copy => c = true,
                        egui::Event::Cut => x = true,
                        egui::Event::Paste(_) => v = true,
                        egui::Event::Key { key, pressed: true, .. } => k = Some(*key),
                        _ => {}
                    }
                }
                (c, x, v, k)
            });
            if let Some(sc) = file_shortcut(ctrl, shift, key, copy_ev, cut_ev, paste_ev, text_focused) {
                match sc {
                    FileShortcut::Copy => push(Act::Copy),
                    FileShortcut::Cut => push(Act::Cut),
                    FileShortcut::Paste => push(Act::Paste),
                    FileShortcut::SelectAll => push(Act::SelectAll),
                }
                return;
            }
        }
        if ctrl && (pressed(egui::Key::Y) || (shift && pressed(egui::Key::Z))) {
            push(Act::Redo);
            return;
        }
        if pressed(egui::Key::Escape) {
            if self.palette.is_some() {
                self.palette = None;
            } else if self.preview_visible() && self.filter_text.is_empty() {
                // Esc closes the drawer for this selection only; the
                // persisted preview setting is NOT turned off.
                self.preview_dismissed = self
                    .selected_entry()
                    .map(|e| e.path)
                    .or_else(|| self.selected.iter().next().cloned());
            } else if self.path_editing {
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
        if pressed(egui::Key::Space) {
            push(Act::TogglePreview);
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
            self.save_settings_now();
            self.refilter();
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
            self.move_selection(if self.settings.grid { self.grid_cols as isize } else { 1 });
        } else if pressed(egui::Key::ArrowUp) {
            self.move_selection(if self.settings.grid { -(self.grid_cols as isize) } else { -1 });
        } else if self.settings.grid && pressed(egui::Key::ArrowRight) {
            self.move_selection(1);
        } else if self.settings.grid && pressed(egui::Key::ArrowLeft) {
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
            if t == " " {
                // Space toggles Preview drawer, not type-to-jump.
            } else if t == "?" {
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
        // 3.0 short normal menu (<=11): tools live in palette/settings.
        let push = |a: Act| acts.borrow_mut().push(a);
        let item = |ui: &mut egui::Ui, label: &str| ui.button(label).clicked();
        if item(ui, "Open") { push(Act::Open(entry_idx)); ui.close_menu(); }
        if entry.is_dir {
            if item(ui, "Open in new tab") { push(Act::OpenNewTab(entry_idx)); ui.close_menu(); }
        } else if item(ui, "Open with\u{2026}") { push(Act::OpenWith(entry.path.clone())); ui.close_menu(); }
        if item(ui, "Preview") { push(Act::TogglePreview); ui.close_menu(); }
        ui.separator();
        if item(ui, "Copy") { push(Act::Copy); ui.close_menu(); }
        if item(ui, "Cut") { push(Act::Cut); ui.close_menu(); }
        if item(ui, "Paste") { push(Act::Paste); ui.close_menu(); }
        ui.separator();
        if item(ui, "Rename") { push(Act::Rename); ui.close_menu(); }
        if archive::is_archive(&entry.path) {
            if item(ui, "Extract here") { push(Act::ExtractHere(entry.path.clone())); ui.close_menu(); }
        } else {
            ui.menu_button("Compress", |ui| {
                for format in archive::CompressFormat::ALL {
                    if ui.button(format.label()).clicked() {
                        push(Act::CompressFormat(format.index()));
                        ui.close_menu();
                    }
                }
                ui.separator();
                if ui.button("Compress\u{2026}").clicked() {
                    push(Act::CompressDialog);
                    ui.close_menu();
                }
            });
        }
        ui.separator();
        let in_trash = entry.path.starts_with(extras::trash_dir());
        if in_trash {
            if item(ui, "Restore from Trash") { push(Act::RestoreTrash(entry.path.clone())); ui.close_menu(); }
            if item(ui, "Delete permanently") { push(Act::Permanent); ui.close_menu(); }
            if item(ui, "Empty Trash") { push(Act::EmptyTrash); ui.close_menu(); }
        } else if item(ui, "Move to Trash") { push(Act::Trash); ui.close_menu(); }
        if item(ui, "Properties") { push(Act::Properties(entry_idx)); ui.close_menu(); }
    }

    fn background_context_menu(ui: &mut egui::Ui, acts: &std::cell::RefCell<Vec<Act>>, cwd: &Path) {
        // 3.0 short normal background menu.
        let push = |a: Act| acts.borrow_mut().push(a);
        if cwd.starts_with(extras::trash_dir()) {
            if ui.button("Empty Trash").clicked() {
                push(Act::EmptyTrash);
                ui.close_menu();
            }
            ui.separator();
        }
        if ui.button("New folder").clicked() { push(Act::NewFolder); ui.close_menu(); }
        if ui.button("New file").clicked() { push(Act::NewFile); ui.close_menu(); }
        ui.separator();
        if ui.button("Paste").clicked() { push(Act::Paste); ui.close_menu(); }
        if ui.button("Refresh").clicked() { push(Act::Refresh); ui.close_menu(); }
        if ui.button("Select all").clicked() { push(Act::SelectAll); ui.close_menu(); }
    }

    fn click_select(&mut self, display_pos: usize, entry: &Entry, ctx: &egui::Context) {
        self.active_pane = 0;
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

/// Grid cell geometry. Compact must shrink EVERYTHING together
/// (cell, badge/thumbnail, name, size) and keep all of it inside
/// the cell — previously compact only shrank the cell, so the
/// 56px badge stayed, names overflowed sideways and the size
/// text was painted on/outside the cell's bottom edge.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GridMetrics {
    cell_w: f32, cell_h: f32, badge: f32, thumb_h: f32,
    icon_cy: f32, name_y: f32, size_y: f32,
    name_chars: usize, name_font: f32, size_font: f32, radius: f32,
}
fn grid_metrics(compact: bool) -> GridMetrics {
    if compact {
        GridMetrics { cell_w: 96.0, cell_h: 104.0, badge: 40.0, thumb_h: 44.0,
            icon_cy: 27.0, name_y: 58.0, size_y: 89.0,
            name_chars: 13, name_font: 11.5, size_font: 10.5, radius: 10.0 }
    } else {
        GridMetrics { cell_w: 136.0, cell_h: 142.0, badge: 56.0, thumb_h: 62.0,
            icon_cy: 39.0, name_y: 81.0, size_y: 119.0,
            name_chars: 18, name_font: 12.5, size_font: 11.0, radius: 12.0 }
    }
}

/// Split a grid name into at most two lines, breaking at a natural
/// separator (space, underscore, dash, dot) near the line limit,
/// like Explorer/Nemo. Second line is ellipsised if still too long.
fn wrap_grid_name(name: &str, chars: usize) -> (String, Option<String>) {
    let count = name.chars().count();
    if count <= chars { return (name.to_string(), None); }
    let head: String = name.chars().take(chars).collect();
    let break_at = head.rfind([' ', '_', '-', '.'])
        .filter(|&i| i * 5 >= chars * 3);
    let (first, rest) = match break_at {
        Some(i) => {
            let (a, b) = name.split_at(i);
            (a.to_string(), b.trim_start_matches([' ', '_', '-']).to_string())
        }
        None => {
            let a: String = name.chars().take(chars).collect();
            let b: String = name.chars().skip(chars).collect();
            (a, b)
        }
    };
    (first, Some(truncate_to(&rest, chars)))
}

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
        9 => { // refresh: arc + arrowhead, drawn like the rest
            let r = 7.0;
            let mut prev = egui::pos2(c.x + r * (-0.4f32).cos(), c.y + r * (-0.4f32).sin());
            for i in 1..=14 {
                let a = -0.4 + (i as f32 / 14.0) * 5.2;
                let q = egui::pos2(c.x + r * a.cos(), c.y + r * a.sin());
                pt.line_segment([prev, q], st);
                prev = q;
            }
            let tip = egui::pos2(c.x + r * (-0.4f32).cos(), c.y + r * (-0.4f32).sin());
            pt.line_segment([tip, egui::pos2(tip.x - 5.0, tip.y - 1.0)], st);
            pt.line_segment([tip, egui::pos2(tip.x - 1.0, tip.y + 5.0)], st);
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
            // Dark title bar to match (was white on Cinnamon/Muffin):
            // winit maps this to _GTK_THEME_VARIANT=dark on X11.
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(
                if self.settings.dark { egui::SystemTheme::Dark } else { egui::SystemTheme::Light },
            ));
        }
        self.poll_messages(ctx);
        self.poll_open_request(ctx);
        self.maybe_watch(ctx);
        // Files dragged in from Nemo/desktop/another app: copy here.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect()
        });
        if !dropped.is_empty() {
            let dest = self.cwd.clone();
            self.do_drop(dropped, dest, true);
        }
        // As-you-type instant search (debounced 120 ms).
        if let Some(at) = self.filter_changed_at {
            if at.elapsed() > Duration::from_millis(120) {
                self.filter_changed_at = None;
                if self.filter_text.trim().chars().count() >= 2 {
                    self.start_search();
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        if self.loading {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Demo progress card for screenshot proof (ASTRO_DEMO_PROGRESS=1).
        if self.screenshot.is_some() && std::env::var_os("ASTRO_DEMO_PROGRESS").is_some() && self.op_ctl.is_none() {
            self.op_ctl = Some(engine::OpControl::new());
            self.op_title = "Compressing to photos.zip…".to_string();
            self.op_started = Some(Instant::now() - Duration::from_secs(83));
            self.op_label = Some("Copying 1,240/2,000 files".to_string());
            self.op_frac = Some(0.62);
            self.op_snap = Some(engine::ProgressSnap {
                done_bytes: 3_221_225_472, total_bytes: 5_368_709_120,
                done_files: 1240, total_files: 2000,
                speed_bps: 184_549_376.0, eta_secs: Some(12.0),
                current: "holiday-video.mp4".to_string(),
            });
        }
        // Demo Compress dialog for screenshot proof.
        if self.screenshot.is_some() && std::env::var_os("ASTRO_DEMO_COMPRESS").is_some()
            && matches!(self.dialog, Dialog::None) {
            self.dialog = Dialog::Compress {
                paths: vec![home_dir().join("Pictures"), home_dir().join("report.pdf")],
                dest_dir: home_dir().join("Downloads"),
                name: "photos".to_string(),
                format: archive::CompressFormat::SevenZip.index(),
                level: 6,
                password: String::new(),
                confirm: String::new(),
                show_password: false,
                split: false,
                split_mb: "100".to_string(),
            };
        }
        if self.screenshot.is_some() && std::env::var_os("ASTRO_DEMO_CONNECT").is_some()
            && matches!(self.dialog, Dialog::None) {
            self.dialog = Dialog::ConnectServer { text: "smb://".to_string() };
        }
        // Demo tabs only (screenshot proof, no dialog).
        if self.screenshot.is_some() && std::env::var_os("ASTRO_DEMO_TABS").is_some() && self.tabs.len() < 3 {
            let home = home_dir();
            self.tabs = vec![
                Tab { cwd: home.clone(), back: Vec::new(), forward: Vec::new() },
                Tab { cwd: home.join("Downloads"), back: Vec::new(), forward: Vec::new() },
                Tab { cwd: home.join("Documents"), back: Vec::new(), forward: Vec::new() },
            ];
            self.active_tab = 1;
            let dl = home.join("Downloads");
            self.navigate_no_history(dl);
        }
        // Demo conflict dialog + tabs for screenshot proof.
        if self.screenshot.is_some() && std::env::var_os("ASTRO_DEMO_CONFLICT").is_some()
            && matches!(self.dialog, Dialog::None) {
            if self.tabs.len() < 3 {
                let home = home_dir();
                self.tabs = vec![
                    Tab { cwd: home.clone(), back: Vec::new(), forward: Vec::new() },
                    Tab { cwd: home.join("Downloads"), back: Vec::new(), forward: Vec::new() },
                    Tab { cwd: home.join("Documents"), back: Vec::new(), forward: Vec::new() },
                ];
                self.active_tab = 1;
            }
            self.dialog = Dialog::ConfirmOverwrite {
                conflicts: vec!["holiday-video.mp4".to_string(), "report.pdf".to_string(), "photos-backup.zip".to_string()],
                pending: PendingPaste { paths: Vec::new(), cut: false, dest_dir: home_dir().join("Downloads") },
            };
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
        self.progress_popup(ctx, &pal);

        // ---- Tab bar ------------------------------------------------------
        // Nemo/Explorer-style tabs: 40px bar, 34px tabs attached to the
        // bottom edge (rounded top, square bottom), equal widths, every
        // tab a visible container. Active tab uses the toolbar colour so
        // it merges with the toolbar below; inactive tabs are darker.
        fixed_height_panel(true, "tabs2", TAB_BAR_H)
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin { left: 8.0, right: 8.0, top: 6.0, bottom: 0.0 }),
            )
            .show(ctx, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 34.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let tab_labels: Vec<String> = self.tabs.iter().map(|t| {
                        if t.cwd == home_dir() { "Home".to_string() }
                        else { t.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".to_string()) }
                    }).collect();
                    let tab_w = tab_width(ui.available_width(), tab_labels.len());
                    let mut switch_to: Option<usize> = None;
                    let mut close_idx: Option<usize> = None;
                    let mut pin_idx: Option<usize> = None;
                    let mut close_others_idx: Option<usize> = None;
                    for (i, label) in tab_labels.iter().enumerate() {
                        let active = i == self.active_tab;
                        let pinned = self.tabs.get(i).map(|t| self.pinned.contains(&t.cwd)).unwrap_or(false);
                        let show_close = self.tabs.len() > 1 && !pinned;
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(tab_w, 34.0), egui::Sense::click());
                        let hovered = resp.hovered();
                        let fill = if active { pal.panel } else if hovered { pal.hover } else { pal.surface };
                        let rounding = egui::Rounding { nw: 9.0, ne: 9.0, sw: 0.0, se: 0.0 };
                        ui.painter().rect_filled(rect, rounding, fill);
                        ui.painter().rect_stroke(rect, rounding, egui::Stroke::new(1.0_f32, pal.border));
                        if active {
                            // Merge with toolbar: erase bottom border, accent on top.
                            let cover = egui::Rect::from_min_max(egui::pos2(rect.left() + 1.0, rect.bottom() - 1.5), egui::pos2(rect.right() - 1.0, rect.bottom()));
                            ui.painter().rect_filled(cover, 0.0, pal.panel);
                            let u = egui::Rect::from_min_max(egui::pos2(rect.left() + 12.0, rect.top()), egui::pos2(rect.right() - 12.0, rect.top() + 2.0));
                            ui.painter().rect_filled(u, 1.0, pal.accent);
                        }
                        // Folder mark: small amber folder, vertically centred.
                        let fc = egui::pos2(rect.left() + 15.0, rect.center().y);
                        let fr = egui::Rect::from_center_size(egui::pos2(fc.x, fc.y + 1.0), egui::vec2(14.0, 10.0));
                        ui.painter().rect_filled(fr, 2.0, rgb(0xc2, 0x9a, 0x5e));
                        let tab_r = egui::Rect::from_min_size(egui::pos2(fr.left(), fr.top() - 3.0), egui::vec2(7.0, 4.0));
                        ui.painter().rect_filled(tab_r, 1.5, rgb(0xc2, 0x9a, 0x5e));
                        let text_max = ((tab_w - 58.0) / 7.0).max(4.0) as usize;
                        let text = if pinned { format!("📌 {}", truncate_to(label, text_max.saturating_sub(2))) } else { truncate_to(label, text_max) };
                        ui.painter().text(
                            egui::pos2(rect.left() + 28.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            text,
                            egui::FontId::proportional(13.0),
                            if active { pal.text } else { pal.muted },
                        );
                        if show_close && (active || hovered) {
                            let cc = egui::pos2(rect.right() - 14.0, rect.center().y);
                            let close_rect = egui::Rect::from_center_size(cc, egui::vec2(20.0, 20.0));
                            if resp.hover_pos().map(|pos| close_rect.contains(pos)).unwrap_or(false) {
                                ui.painter().circle_filled(cc, 9.0, pal.hover);
                            }
                            let col = if active || hovered { pal.muted } else { pal.faint };
                            let st = egui::Stroke::new(1.5_f32, col);
                            ui.painter().line_segment([egui::pos2(cc.x - 3.5, cc.y - 3.5), egui::pos2(cc.x + 3.5, cc.y + 3.5)], st);
                            ui.painter().line_segment([egui::pos2(cc.x + 3.5, cc.y - 3.5), egui::pos2(cc.x - 3.5, cc.y + 3.5)], st);
                            if resp.clicked() && resp.interact_pointer_pos().map(|pos| close_rect.contains(pos)).unwrap_or(false) {
                                close_idx = Some(i);
                            } else if resp.clicked() {
                                switch_to = Some(i);
                            }
                        } else if resp.clicked() {
                            switch_to = Some(i);
                        }
                        if resp.middle_clicked() && self.tabs.len() > 1 && !pinned { close_idx = Some(i); }
                        resp.context_menu(|ui| {
                            if ui.button(if pinned { "Unpin tab" } else { "Pin tab" }).clicked() {
                                pin_idx = Some(i);
                                ui.close_menu();
                            }
                            if self.tabs.len() > 1 && ui.button("Close tab").clicked() {
                                close_idx = Some(i);
                                ui.close_menu();
                            }
                            if self.tabs.len() > 1 && ui.button("Close other tabs").clicked() {
                                close_others_idx = Some(i);
                                ui.close_menu();
                            }
                        });
                        let _ = resp.on_hover_text(self.tabs.get(i).map(|t| t.cwd.display().to_string()).unwrap_or_default());
                    }
                    // New-tab + : 32px square centred in the 34px tab row.
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(32.0, 34.0), egui::Sense::click());
                    if resp.hovered() { ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 3.0)), egui::Rounding::same(8.0), pal.hover); }
                    let c = rect.center();
                    let st = egui::Stroke::new(1.8_f32, pal.muted);
                    ui.painter().line_segment([egui::pos2(c.x - 5.0, c.y), egui::pos2(c.x + 5.0, c.y)], st);
                    ui.painter().line_segment([egui::pos2(c.x, c.y - 5.0), egui::pos2(c.x, c.y + 5.0)], st);
                    if resp.on_hover_text("New tab").clicked() {
                        let cwd = self.cwd.clone();
                        self.new_tab(cwd);
                    }
                    if let Some(i) = pin_idx {
                        if let Some(t) = self.tabs.get(i) {
                            let cwd = t.cwd.clone();
                            if !self.pinned.remove(&cwd) { self.pinned.insert(cwd); }
                            self.save_session_now();
                        }
                    }
                    if let Some(i) = close_others_idx {
                        let keep = self.tabs[i].clone();
                        self.tabs = vec![keep.clone()];
                        self.active_tab = 0;
                        self.back = keep.back.clone();
                        self.forward = keep.forward.clone();
                        self.navigate_no_history(keep.cwd.clone());
                        self.save_session_now();
                    } else if let Some(i) = close_idx { self.close_tab(i); }
                    else if let Some(i) = switch_to { self.switch_tab(i); }
                    });
            });

        // ---- Toolbar ------------------------------------------------------
        fixed_height_panel(true, "toolbar2", TOOLBAR_H)
            .frame(
                egui::Frame::none()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                // Fixed-height row. Never horizontal_centered here: it
                // allocates the panel's full available height.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), TOOLBAR_ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let (search_w, crumb_w) = toolbar_layout(ui.available_width());
                    if chevron_button(ui, &pal, 0, "Back", !self.back.is_empty())
                        .clicked()
                    {
                        acts.borrow_mut().push(Act::Back);
                    }
                    if chevron_button(ui, &pal, 1,
                        "Forward",
                        !self.forward.is_empty(),
                    )
                    .clicked()
                    {
                        acts.borrow_mut().push(Act::Forward);
                    }
                    if chevron_button(ui, &pal, 2,
                        "Up one folder",
                        self.cwd.parent().is_some(),
                    )
                    .clicked()
                    {
                        acts.borrow_mut().push(Act::Up);
                    }
                    if toolbar_icon(ui, &pal, 9, "Refresh", true, false).clicked() {
                        acts.borrow_mut().push(Act::Refresh);
                    }
                    ui.add_space(6.0);

                    // Address bar: ONE fixed 34px rect; breadcrumb and text
                    // edit swap inside it, pencil inside the right edge.
                    // No layout shift, text vertically centred.
                    // crumb_w from toolbar_layout: search stays centred.
                    {
                        let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(crumb_w, 34.0), egui::Sense::hover());
                        ui.painter().rect_filled(bar_rect, egui::Rounding::same(13.0), pal.surface);
                        ui.painter().rect_stroke(bar_rect, egui::Rounding::same(13.0), egui::Stroke::new(1.0_f32, pal.border));
                        let inner = bar_rect.shrink2(egui::vec2(6.0, 2.0));
                        let pencil_rect = egui::Rect::from_min_size(
                            egui::pos2(bar_rect.right() - 33.0, bar_rect.top() + 1.0),
                            egui::vec2(32.0, 32.0),
                        );
                        let content_rect = egui::Rect::from_min_max(inner.min, egui::pos2(pencil_rect.left() - 2.0, inner.bottom()));
                        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content_rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
                        if self.path_editing {
                            let resp = child.add_sized(
                                content_rect.size(),
                                egui::TextEdit::singleline(&mut self.path_text)
                                    .id(egui::Id::new("path_edit"))
                                    .frame(false)
                                    .hint_text("Type a path")
                                    .vertical_align(egui::Align::Center),
                            );
                            if self.focus_path {
                                resp.request_focus();
                                self.focus_path = false;
                            }
                            if resp.lost_focus() && child.input(|i| i.key_pressed(egui::Key::Enter)) {
                                let p = expand_tilde(self.path_text.trim());
                                self.path_editing = false;
                                acts.borrow_mut().push(Act::Navigate(p));
                            }
                        } else {
                            // Breadcrumbs (archive-aware)
                            let mut crumbs: Vec<(String, PathBuf)> = Vec::new();
                            if let Some((archive_path, inner_path)) = parse_archive_loc(&self.cwd) {
                                if let Some(parent) = archive_path.parent() {
                                    crumbs.push((parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into()), parent.to_path_buf()));
                                }
                                crumbs.push((format!("📦 {}", archive_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()), archive_loc(&archive_path, "")));
                                if !inner_path.is_empty() {
                                    let mut acc = String::new();
                                    for comp in inner_path.split('/') {
                                        if !acc.is_empty() { acc.push('/'); }
                                        acc.push_str(comp);
                                        crumbs.push((comp.to_string(), archive_loc(&archive_path, &acc)));
                                    }
                                }
                            } else {
                                let home = home_dir();
                                if self.cwd == home || self.cwd.starts_with(&home) {
                                    crumbs.push(("Home".to_string(), home.clone()));
                                    let mut acc = home.clone();
                                    if let Ok(rel) = self.cwd.strip_prefix(&home) {
                                        for comp in rel.components() {
                                            acc.push(comp.as_os_str());
                                            crumbs.push((comp.as_os_str().to_string_lossy().into_owned(), acc.clone()));
                                        }
                                    }
                                } else {
                                    let mut acc = PathBuf::new();
                                    for comp in self.cwd.components() {
                                        acc.push(comp.as_os_str());
                                        let label = comp.as_os_str().to_string_lossy().into_owned();
                                        crumbs.push((label, acc.clone()));
                                    }
                                }
                            }
                            // Width-aware collapse: middle crumbs drop
                            // behind one "…" so the current folder (last
                            // crumb) is never clipped off the right edge.
                            // The last crumb is ellipsized only when it
                            // alone is wider than the whole bar.
                            let measure = |ui: &egui::Ui, text: &str| {
                                ui.fonts(|f| {
                                    f.layout_no_wrap(
                                        text.to_string(),
                                        egui::FontId::proportional(13.0),
                                        egui::Color32::WHITE,
                                    )
                                    .size()
                                    .x
                                    // Labels render strong; plain measure
                                    // underestimates, so pad by 6%.
                                    * 1.06
                                })
                            };
                            // Button width = text + 11px padding each
                            // side (+2 safety for the strong weight).
                            let widths: Vec<f32> = crumbs
                                .iter()
                                .map(|(label, _)| measure(&child, label) + 24.0)
                                .collect();
                            let sep_w = measure(&child, "›") + 4.0;
                            let ellipsis_w = measure(&child, "…") + 4.0;
                            let plan = plan_breadcrumbs(
                                &widths,
                                content_rect.width(),
                                sep_w,
                                ellipsis_w,
                            );
                            let last_idx = crumbs.len().saturating_sub(1);
                            child.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let mut first_shown = true;
                                for &i in &plan.indices {
                                    if !first_shown {
                                        ui.label(egui::RichText::new("›").color(pal.faint));
                                    } else if plan.ellipsis && i == last_idx && plan.indices.len() == 1 {
                                        ui.label(egui::RichText::new("…").color(pal.faint));
                                        ui.label(egui::RichText::new("›").color(pal.faint));
                                    }
                                    first_shown = false;
                                    let (label, path) = &crumbs[i];
                                    let is_last = i == last_idx;
                                    let shown = if is_last {
                                        match plan.last_max_w {
                                            Some(max_w) => ellipsize_to_width(
                                                label,
                                                (max_w - 24.0).max(8.0),
                                                |t| measure(ui, t),
                                            ),
                                            None => label.clone(),
                                        }
                                    } else {
                                        label.clone()
                                    };
                                    let btn = egui::Button::new(
                                        egui::RichText::new(&shown).size(13.0)
                                            .color(if is_last { pal.text } else { pal.muted }).strong(),
                                    )
                                    .fill(if is_last { pal.selected } else { egui::Color32::TRANSPARENT })
                                    .stroke(egui::Stroke::NONE)
                                    .rounding(egui::Rounding::same(7.0))
                                    .min_size(egui::vec2(0.0, 28.0));
                                    let resp = ui.add(btn);
                                    if is_last && shown != *label {
                                        resp.clone().on_hover_text(label.clone());
                                    }
                                    if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                                        acts.borrow_mut().push(Act::Drop {
                                            paths: payload.paths.clone(),
                                            dest: real_dir_of(path),
                                            copy: ui.input(|inp| inp.modifiers.ctrl),
                                        });
                                    }
                                    if resp.clicked() && !is_last {
                                        acts.borrow_mut().push(Act::Navigate(path.clone()));
                                    }
                                    // "…" stands for the dropped middle
                                    // crumbs, right after the first crumb.
                                    if plan.ellipsis && i == 0 && plan.indices.len() > 1 {
                                        ui.label(egui::RichText::new("›").color(pal.faint));
                                        ui.label(egui::RichText::new("…").color(pal.faint));
                                    }
                                }
                            });
                        }
                        // Pencil inside right edge of the same rect.
                        let mut pencil_ui = ui.new_child(egui::UiBuilder::new().max_rect(pencil_rect).layout(egui::Layout::centered_and_justified(egui::Direction::LeftToRight)));
                        if toolbar_icon(&mut pencil_ui, &pal, 8, "Edit path", true, self.path_editing).clicked() {
                            self.path_editing = !self.path_editing;
                            if self.path_editing {
                                self.path_text = real_dir_of(&self.cwd).display().to_string();
                                self.focus_path = true;
                            }
                        }
                    }

                    // Search / filter (one clean field)
                    let fres = ui.add_sized(
                        [search_w, 34.0],
                        egui::TextEdit::singleline(&mut self.filter_text)
                            .id(egui::Id::new("filter_edit"))
                            .hint_text(egui::RichText::new("Search").color(pal.faint))
                            .vertical_align(egui::Align::Center),
                    );
                    let fres = fres.on_hover_text("Searches your home folder. Filters: ext:pdf, type:image, size:>10mb, date:>2026-01-01, content:word");
                    if self.focus_filter {
                        fres.request_focus();
                        self.focus_filter = false;
                    }
                    if fres.changed() {
                        if self.filter_text.trim().chars().count() >= 2 {
                            self.filter_changed_at = Some(Instant::now());
                        } else if self.searching {
                            self.next_gen();
                            self.searching = false;
                            self.search_global = false;
                            self.start_scan();
                        } else {
                            self.refilter();
                        }
                    }
                    if fres.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.start_search();
                    }
                    // Clear button slot is always reserved (32px) so
                    // starting a search never shifts the toolbar.
                    let clear_clicked = if self.searching || !self.filter_text.is_empty() {
                        ui.add_sized([28.0, 34.0], egui::Button::new("×"))
                            .on_hover_text("Clear search")
                            .clicked()
                    } else {
                        ui.add_space(28.0);
                        false
                    };
                    if clear_clicked {
                        self.next_gen();
                        self.loading = false;
                        self.loading_since = None;
                        self.filter_text.clear();
                        self.start_scan();
                    }

                    // Right zone: push actions to the toolbar edge.
                    let right_w = 275.0;
                    let spare = ui.available_width() - right_w;
                    if spare > 0.0 { ui.add_space(spare); }
                    // Small icon actions (tooltips on hover)
                    if toolbar_icon(ui, &pal, 0, "New folder", true, false).clicked() {
                        acts.borrow_mut().push(Act::NewFolder);
                    }
                    if toolbar_icon(ui, &pal, 1, "New file", true, false).clicked() {
                        acts.borrow_mut().push(Act::NewFile);
                    }
                    let can_paste = self.clipboard.is_some();
                    if toolbar_icon(ui, &pal, 2, "Paste", can_paste, false).clicked() {
                        acts.borrow_mut().push(Act::Paste);
                    }
                    if toolbar_icon(ui, &pal, 3, "Open terminal here", true, false).clicked() {
                        acts.borrow_mut().push(Act::Terminal);
                    }
                    ui.separator();
                    if toolbar_icon(ui, &pal, 6, "List view", true, !self.settings.grid).clicked()
                        && self.settings.grid
                    {
                        self.settings.grid = false;
                        self.record_folder_view();
                    }
                    if toolbar_icon(ui, &pal, 7, "Grid view", true, self.settings.grid).clicked()
                        && !self.settings.grid
                    {
                        self.settings.grid = true;
                        self.record_folder_view();
                    }
                    ui.spacing_mut().button_padding = egui::vec2(8.0, 8.5);
                    let compact_before = self.settings.compact;
                    ui.menu_button(egui::RichText::new("⚙").size(15.0), |ui| {
                        ui.set_min_width(252.0);
                        let max_h = (ui.ctx().screen_rect().height() - 130.0).clamp(280.0, 640.0);
                        egui::ScrollArea::vertical().max_height(max_h).show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                        let mut changed = false;
                        // Clean sectioned settings: full-width toggle rows.
                        let section = |ui: &mut egui::Ui, title: &str| {
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new(title).size(11.0).strong().color(pal.faint));
                        };
                        // Painted rows: fixed check column, labels always
                        // aligned, no full-width blue blocks.
                        let toggle = |ui: &mut egui::Ui, on: bool, label: &str| -> bool {
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(252.0, 30.0), egui::Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(rect, 7.0, pal.hover);
                            }
                            if on {
                                ui.painter().text(
                                    egui::pos2(rect.left() + 12.0, rect.center().y),
                                    egui::Align2::LEFT_CENTER, "✓",
                                    egui::FontId::proportional(13.0), pal.accent_soft);
                            }
                            ui.painter().text(
                                egui::pos2(rect.left() + 34.0, rect.center().y),
                                egui::Align2::LEFT_CENTER, label,
                                egui::FontId::proportional(13.5),
                                if on { pal.text } else { pal.muted });
                            resp.clicked()
                        };
                        section(ui, "APPEARANCE");
                        if toggle(ui, self.settings.dark, "Dark theme") { self.settings.dark = true; changed = true; }
                        if toggle(ui, !self.settings.dark, "Light theme") { self.settings.dark = false; changed = true; }
                        if toggle(ui, self.settings.compact, "Compact") { self.settings.compact = !self.settings.compact; changed = true; }
                        section(ui, "VIEW");
                        if toggle(ui, self.settings.hidden, "Hidden files") { self.settings.hidden = !self.settings.hidden; changed = true; self.refilter(); }
                        if toggle(ui, self.settings.folders_first, "Folders first") { self.settings.folders_first = !self.settings.folders_first; changed = true; self.resort_and_refilter(); }
                        if toggle(ui, self.settings.preview, "Preview pane") { self.settings.preview = !self.settings.preview; self.preview_dismissed = None; changed = true; self.update_preview(); }
                        if toggle(ui, self.dual, "Dual pane") { self.toggle_dual(); }
                        section(ui, "GROUP BY");
                        for (v, label) in [(0u8, "No grouping"), (1, "Type"), (2, "Date")] {
                            if toggle(ui, self.settings.group == v, label) {
                                self.settings.group = v;
                                changed = true;
                                self.resort_and_refilter();
                                ui.close_menu();
                            }
                        }
                        section(ui, "TOOLS");
                        if toggle(ui, self.settings.verify_copy, "Verify copies in background") { self.settings.verify_copy = !self.settings.verify_copy; changed = true; }
                        // Cached: default_fm() spawns xdg-mime, never per frame.
                        if self.default_fm_cache.is_none() {
                            self.default_fm_cache = extras::default_fm();
                        }
                        let is_default_fm = self.default_fm_cache.as_deref() == Some("astro-files.desktop");
                        for (label, act, on) in [
                            (if is_default_fm { "Default file manager" } else { "Make default file manager" }, Act::ToggleDefaultFm, is_default_fm),
                            ("Disk usage here", Act::DiskUsage, false),
                            ("Bulk rename selected", Act::BulkRename, false),
                            ("Command palette", Act::Palette, false),
                            ("Speed test", Act::Benchmark, false),
                            ("Keyboard shortcuts", Act::Help, false),
                        ] {
                            if toggle(ui, on, label) {
                                acts.borrow_mut().push(act);
                                ui.close_menu();
                            }
                        }
                        if changed {
                            self.save_settings_now();
                        }
                        });
                    })
                    .response
                    .on_hover_text("Settings");
                    if self.settings.compact != compact_before {
                        self.record_folder_view();
                    }
                });

                // Thin indeterminate progress bar while loading / operating.
                let show_bar = self.op_label.is_some()
                    || (self.loading
                        && self
                            .loading_since
                            .map(|t| t.elapsed() > Duration::from_millis(150))
                            .unwrap_or(false));
                if show_bar {
                    // Paint-only bar on the panel's bottom edge. It must
                    // never allocate layout space: allocating below a
                    // full-height row grew the toolbar panel every frame
                    // during copy/paste until the whole layout collapsed.
                    let frac = self.op_frac.unwrap_or_else(|| {
                        let t = ctx.input(|i| i.time) as f32;
                        (t * 0.7).fract()
                    });
                    let full = ui.max_rect();
                    let rect = egui::Rect::from_min_max(
                        egui::pos2(full.left() - 12.0, full.bottom() + 5.0),
                        egui::pos2(full.right() + 12.0, full.bottom() + 8.0),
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
        fixed_height_panel(false, "status2", STATUS_BAR_H)
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.label(
                        egui::RichText::new(item_count_label(self.display.len()))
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
                    if self.op_label.is_none() && !self.status.is_empty() {
                        ui.label(
                            egui::RichText::new(truncate_to(&self.status, 90))
                                .size(12.5)
                                .color(pal.muted),
                        );
                    }
                    if let Some(git) = &self.git {
                        if !git.branch.is_empty() {
                            ui.label(egui::RichText::new(format!("⎇ {}", git.branch)).size(12.0).color(pal.accent_soft));
                        }
                    }
                });
            });

        // ---- Sidebar ------------------------------------------------------
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(SIDEBAR_W)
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
                            egui::Color32::from_rgba_unmultiplied(235, 235, 240, a as u8),
                        );
                    }
                }
                // Sections scroll; disk meter stays pinned below.
                let scroll_h = (ui.available_height() - 96.0).max(140.0);
                egui::ScrollArea::vertical()
                    .id_salt("sidebar_scroll")
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("PLACES")
                        .size(10.5)
                        .color(pal.faint)
                        .strong(),
                );
                ui.add_space(4.0);
                let places = self.places.clone();
                // A folder appears ONCE in the sidebar: bookmarks,
                // favorites and recent skip anything already shown
                // (Documents used to appear three times).
                let mut shown: Vec<PathBuf> = places.iter().map(|(_, _, p)| p.clone()).collect();
                for (label, glyph, path) in places {
                    self.sidebar_row(ui, &pal, glyph, &label, path, &acts);
                }
                // Network + Connect to Server (3.0, always visible)
                for (glyph, label, act) in [("\u{1f310}", "Network", Act::Network),
                                            ("+", "Connect to Server", Act::ConnectServer)] {
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 36.0), egui::Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 9.0, pal.hover);
                    }
                    let chip = egui::Rect::from_min_size(
                        egui::pos2(rect.left() + 8.0, rect.center().y - 15.0),
                        egui::vec2(30.0, 30.0));
                    ui.painter().rect_filled(chip, 9.0, pal.surface);
                    ui.painter().text(chip.center(), egui::Align2::CENTER_CENTER, glyph,
                        egui::FontId::proportional(15.0), pal.muted);
                    ui.painter().text(
                        egui::pos2(rect.left() + 48.0, rect.center().y),
                        egui::Align2::LEFT_CENTER, label,
                        egui::FontId::proportional(14.5), pal.muted);
                    if resp.clicked() { acts.borrow_mut().push(act); }
                }
                {
                    let devices = self.devices_list.clone();
                    let extra = extras::extra_mounts(&devices, self.mounts_list.clone());
                    if !devices.is_empty() || !extra.is_empty() {
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new("DEVICES").size(10.5).color(pal.faint).strong());
                        ui.add_space(4.0);
                        for dev in devices {
                            self.device_row(ui, &pal, &dev, &acts);
                        }
                        for (label, path) in extra {
                            self.sidebar_row(ui, &pal, "💾", &label, path, &acts);
                        }
                    }
                }
                let bookmarks: Vec<(String, PathBuf)> = self.bookmarks.iter()
                    .filter(|(_, p)| !shown.contains(p)).take(4).cloned().collect();
                if !bookmarks.is_empty() {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("BOOKMARKS").size(10.5).color(pal.faint).strong());
                    ui.add_space(4.0);
                    for (label, path) in bookmarks {
                        shown.push(path.clone());
                        self.sidebar_row(ui, &pal, "🔖", &label, path, &acts);
                    }
                }
                let favs: Vec<PathBuf> = self.favorites.iter()
                    .filter(|p| !shown.contains(p)).take(6).cloned().collect();
                if !favs.is_empty() {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("FAVORITES").size(10.5).color(pal.faint).strong());
                    ui.add_space(4.0);
                    for path in favs {
                        shown.push(path.clone());
                        let label = file_name_of(&path);
                        self.sidebar_row(ui, &pal, "\u{2605}", &label, path, &acts);
                    }
                }
                let recents: Vec<PathBuf> = self.recent.iter()
                    .filter(|p| p.is_dir() && !shown.contains(p)).take(5).cloned().collect();
                if !recents.is_empty() {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("RECENT").size(10.5).color(pal.faint).strong());
                    ui.add_space(4.0);
                    for path in recents {
                        let label = file_name_of(&path);
                        self.sidebar_row(ui, &pal, "\u{25f7}", &label, path, &acts);
                    }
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

                    });
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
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

        // ---- Preview pane: auto-slide on selection, hide on empty ----
        let preview_target = if self.preview_visible() { 1.0 } else { 0.0 };
        if (self.preview_anim - preview_target).abs() > 0.001 {
            let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.05);
            let step = dt / 0.18;
            self.preview_anim = if preview_target > self.preview_anim {
                (self.preview_anim + step).min(1.0)
            } else { (self.preview_anim - step).max(0.0) };
            ctx.request_repaint();
        }
        if self.preview_anim > 0.001 {
            let pw = 296.0 * self.preview_anim;
            egui::SidePanel::right("preview")
                .resizable(false)
                .exact_width(pw)
                .min_width(pw)
                .max_width(pw)
                .frame(
                    egui::Frame::none()
                        .fill(pal.sidebar)
                        .inner_margin(egui::Margin::symmetric(14.0, 12.0)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("preview_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.preview_pane(ui, &pal, &acts);
                        });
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
                if self.dual {
                    let total_w = ui.available_width();
                    let half = (total_w - 8.0) / 2.0;
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.allocate_ui_with_layout(egui::vec2(half, ui.available_height()), egui::Layout::top_down(egui::Align::Min), |ui| {
                            if self.active_pane == 0 {
                                let r = ui.available_rect_before_wrap();
                                ui.painter().rect_stroke(r, 10.0, egui::Stroke::new(1.0_f32, pal.accent));
                            }
                            self.main_pane(ui, &pal, &acts);
                        });
                        ui.allocate_ui_with_layout(egui::vec2(half, ui.available_height()), egui::Layout::top_down(egui::Align::Min), |ui| {
                            self.pane2_ui(ui, &pal, &acts);
                        });
                    });
                } else {
                    self.main_pane(ui, &pal, &acts);
                }
            });

        self.palette_ui(ctx, &pal, &acts);

        // ---- Toasts -------------------------------------------------------
        if !self.toasts.is_empty() {
            egui::Area::new(egui::Id::new("toasts"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, if self.op_ctl.is_some() { -190.0 } else { -48.0 }))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    ui.vertical(|ui| {
                        for toast in &self.toasts {
                            let age = toast.born.elapsed().as_secs_f32();
                            let life = toast.life_secs();
                            let alpha = if age < 0.18 {
                                age / 0.18
                            } else if age > life - 0.5 {
                                ((life - age) / 0.5).clamp(0.0, 1.0)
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
                                            egui::RichText::new(truncate_to(&toast.text, 64))
                                                .size(13.0)
                                                .color(lerp_color(
                                                    egui::Color32::TRANSPARENT,
                                                    pal.text,
                                                    alpha,
                                                )),
                                        );
                                        if toast.undoable && alpha > 0.5
                                            && ui.button(egui::RichText::new("Undo").color(pal.accent_soft).strong()).clicked()
                                        {
                                            acts.borrow_mut().push(Act::UndoToast(toast.undo_depth));
                                        }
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
                                        "📄 {} item(s)",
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
    fn pane2_ui(&mut self, ui: &mut egui::Ui, pal: &Pal, acts: &std::cell::RefCell<Vec<Act>>) {
        let active = self.active_pane == 1;
        let rect = ui.available_rect_before_wrap();
        if active {
            ui.painter().rect_stroke(rect, 10.0, egui::Stroke::new(1.0_f32, pal.accent));
        }
        // Header: path + small actions
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if chevron_button(ui, pal, 0, "Back", !self.pane2.back.is_empty()).clicked() {
                if let Some(prev) = self.pane2.back.pop() {
                    self.pane2.forward.push(self.pane2.cwd.clone());
                    self.pane2.cwd = prev;
                    self.pane2.selected.clear();
                    self.scan_pane2();
                }
            }
            if chevron_button(ui, pal, 2, "Up", self.pane2.cwd.parent().is_some()).clicked() {
                if let Some(parent) = self.pane2.cwd.parent().map(|p| p.to_path_buf()) {
                    self.navigate_pane2(parent);
                }
            }
            let label = truncate_to(&self.pane2.cwd.display().to_string(), 44);
            let resp = ui.add(egui::Label::new(egui::RichText::new(label).size(12.5).color(if active { pal.text } else { pal.muted }).strong()).sense(egui::Sense::click()));
            if resp.clicked() { self.active_pane = 1; }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, pal, "⇥", "Move selected here", true).clicked() {
                    self.active_pane = 0;
                    acts.borrow_mut().push(Act::MoveToOtherPane);
                }
                if icon_button(ui, pal, "⧉", "Copy selected here", true).clicked() {
                    self.active_pane = 0;
                    acts.borrow_mut().push(Act::CopyToOtherPane);
                }
            });
        });
        ui.separator();
        if self.pane2.loading && self.pane2.entries.is_empty() {
            ui.label(egui::RichText::new("Loading…").color(pal.muted));
            return;
        }
        let row_h = if self.settings.compact { 32.0 } else { 40.0 };
        let total = self.pane2.entries.len();
        let entries = self.pane2.entries.clone();
        let mut clicked: Option<(usize, bool)> = None; // (index, double)
        egui::ScrollArea::vertical().id_salt("pane2").auto_shrink([false, false])
            .show_rows(ui, row_h, total, |ui, range| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for i in range {
                    let e = &entries[i];
                    let (r, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h - 2.0), egui::Sense::click_and_drag());
                    let is_sel = self.pane2.selected.contains(&e.path);
                    if is_sel {
                        ui.painter().rect_filled(r, 9.0, pal.selected);
                        ui.painter().rect_stroke(r, 9.0, egui::Stroke::new(1.0_f32, pal.accent));
                    } else if resp.hovered() {
                        ui.painter().rect_filled(r, 9.0, row_hover_color(pal, 1.0));
                    }
                    let bs = if self.settings.compact { 20.0 } else { 28.0 };
                    let badge = egui::Rect::from_min_size(egui::pos2(r.left() + 8.0, r.center().y - bs / 2.0), egui::vec2(bs, bs));
                    draw_badge(ui.painter(), badge, e.cat, self.settings.dark);
                    ui.painter().text(egui::pos2(r.left() + 16.0 + bs, r.center().y), egui::Align2::LEFT_CENTER,
                        truncate_to(&e.name, 42), egui::FontId::proportional(if self.settings.compact { 13.0 } else { 13.5 }), pal.text);
                    ui.painter().text(egui::pos2(r.right() - 10.0, r.center().y), egui::Align2::RIGHT_CENTER,
                        &e.size_text, egui::FontId::proportional(12.0), pal.muted);
                    let drag_paths = if is_sel {
                        entries.iter().filter(|x| self.pane2.selected.contains(&x.path)).map(|x| x.path.clone()).collect()
                    } else { vec![e.path.clone()] };
                    resp.dnd_set_drag_payload(DragPayload { paths: drag_paths });
                    if resp.double_clicked() { clicked = Some((i, true)); }
                    else if resp.clicked() { clicked = Some((i, false)); }
                }
            });
        if let Some((i, double)) = clicked {
            self.active_pane = 1;
            let e = self.pane2.entries[i].clone();
            let ctrl = ui.input(|inp| inp.modifiers.ctrl);
            if double {
                if e.is_dir { self.navigate_pane2(e.path); }
                else if archive::is_archive(&e.path) { self.active_pane = 0; self.navigate(archive_loc(&e.path, ""), true); }
                else { open_with_default(&e.path); }
            } else {
                if !ctrl { self.pane2.selected.clear(); }
                if !self.pane2.selected.remove(&e.path) { self.pane2.selected.insert(e.path); }
                self.pane2.anchor = Some(i);
            }
        }
    }

    fn palette_ui(&mut self, ctx: &egui::Context, pal: &Pal, acts: &std::cell::RefCell<Vec<Act>>) {
        let Some((mut query, mut sel)) = self.palette.clone() else { return };
        let commands: Vec<(&str, &str)> = vec![
            ("New folder", "new-folder"), ("New file", "new-file"),
            ("Copy", "copy"), ("Cut", "cut"), ("Paste", "paste"),
            ("Rename / bulk rename", "rename"), ("Bulk rename selected", "bulk"),
            ("Move to Trash", "trash"), ("Undo", "undo"), ("Redo", "redo"),
            ("Toggle dual pane", "dual"), ("Copy to other pane", "copy-other"),
            ("Move to other pane", "move-other"), ("Preview", "preview"), ("Network", "network"), ("Connect to Server\u{2026}", "connect"),
            ("Disk usage here", "disk"), ("Compress to .zip", "zip"),
            ("Open terminal here", "terminal"), ("Refresh", "refresh"),
            ("Select all", "select-all"), ("Toggle hidden files", "hidden"),
            ("Toggle preview pane", "preview"), ("List view", "list"), ("Grid view", "grid"),
            ("Group by type", "group-type"), ("Group by date", "group-date"), ("No grouping", "group-none"),
            ("Make Astro default file manager / restore", "default-fm"),
            ("Speed test", "benchmark"), ("Keyboard shortcuts", "help"),
            ("Go home", "home"), ("Go Downloads", "downloads"), ("Go Documents", "documents"),
            ("Find duplicates here", "dupes"), ("Resize / convert selected images", "batch-img"),
            ("Undo history", "history"), ("Open in VS Code", "vscode"),
            ("Secure delete selected", "secure-del"),
        ];
        let q = query.to_lowercase();
        let filtered: Vec<(&str, &str)> = commands.iter().cloned()
            .filter(|(label, _)| q.is_empty() || label.to_lowercase().contains(&q)).collect();
        sel = sel.min(filtered.len().saturating_sub(1));
        let mut run: Option<&str> = None;
        let mut close = false;
        egui::Window::new("Command palette")
            .title_bar(false).collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 90.0))
            .frame(egui::Frame::none().fill(pal.panel).stroke(egui::Stroke::new(1.0_f32, pal.border))
                .rounding(egui::Rounding::same(12.0)).inner_margin(egui::Margin::same(10.0)))
            .show(ctx, |ui| {
                ui.set_width(460.0);
                let resp = ui.add_sized([460.0, 36.0], egui::TextEdit::singleline(&mut query)
                    .hint_text("Type a command").vertical_align(egui::Align::Center));
                resp.request_focus();
                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) { sel = (sel + 1).min(filtered.len().saturating_sub(1)); }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) { sel = sel.saturating_sub(1); }
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if let Some((_, id)) = filtered.get(sel) { run = Some(id); }
                }
                ui.add_space(6.0);
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for (i, (label, id)) in filtered.iter().enumerate() {
                        let (r, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
                        if i == sel { ui.painter().rect_filled(r, 8.0, pal.selected); }
                        else if resp.hovered() { ui.painter().rect_filled(r, 8.0, pal.hover); }
                        ui.painter().text(egui::pos2(r.left() + 10.0, r.center().y), egui::Align2::LEFT_CENTER,
                            *label, egui::FontId::proportional(13.5), pal.text);
                        if resp.clicked() { run = Some(id); }
                    }
                    if filtered.is_empty() {
                        ui.label(egui::RichText::new("No matching command").color(pal.muted));
                    }
                });
            });
        if let Some(id) = run {
            close = true;
            match id {
                "new-folder" => acts.borrow_mut().push(Act::NewFolder),
                "new-file" => acts.borrow_mut().push(Act::NewFile),
                "copy" => acts.borrow_mut().push(Act::Copy),
                "cut" => acts.borrow_mut().push(Act::Cut),
                "paste" => acts.borrow_mut().push(Act::Paste),
                "rename" => acts.borrow_mut().push(Act::Rename),
                "bulk" => acts.borrow_mut().push(Act::BulkRename),
                "trash" => acts.borrow_mut().push(Act::Trash),
                "undo" => acts.borrow_mut().push(Act::Undo),
                "redo" => acts.borrow_mut().push(Act::Redo),
                "dual" => acts.borrow_mut().push(Act::ToggleDual),
                "copy-other" => acts.borrow_mut().push(Act::CopyToOtherPane),
                "move-other" => acts.borrow_mut().push(Act::MoveToOtherPane),
                "network" => acts.borrow_mut().push(Act::Network),
                "connect" => acts.borrow_mut().push(Act::ConnectServer),
                "disk" => acts.borrow_mut().push(Act::DiskUsage),
                "zip" => acts.borrow_mut().push(Act::CompressZip),
                "terminal" => acts.borrow_mut().push(Act::Terminal),
                "refresh" => acts.borrow_mut().push(Act::Refresh),
                "select-all" => acts.borrow_mut().push(Act::SelectAll),
                "hidden" => { self.settings.hidden = !self.settings.hidden; self.save_settings_now(); self.refilter(); }
                "preview" => self.toggle_preview(),
                "list" => { self.settings.grid = false; self.record_folder_view(); }
                "grid" => { self.settings.grid = true; self.record_folder_view(); }
                "group-type" => { self.settings.group = 1; self.save_settings_now(); self.resort_and_refilter(); }
                "group-date" => { self.settings.group = 2; self.save_settings_now(); self.resort_and_refilter(); }
                "group-none" => { self.settings.group = 0; self.save_settings_now(); self.resort_and_refilter(); }
                "default-fm" => acts.borrow_mut().push(Act::ToggleDefaultFm),
                "benchmark" => acts.borrow_mut().push(Act::Benchmark),
                "help" => acts.borrow_mut().push(Act::Help),
                "home" => acts.borrow_mut().push(Act::Navigate(home_dir())),
                "downloads" => acts.borrow_mut().push(Act::Navigate(home_dir().join("Downloads"))),
                "documents" => acts.borrow_mut().push(Act::Navigate(home_dir().join("Documents"))),
                "dupes" => acts.borrow_mut().push(Act::FindDuplicates),
                "batch-img" => acts.borrow_mut().push(Act::BatchImage),
                "history" => acts.borrow_mut().push(Act::UndoHistory),
                "vscode" => { let p = self.selected_entry().map(|e| e.path).unwrap_or_else(|| self.active_cwd()); acts.borrow_mut().push(Act::OpenVsCode(p)); }
                "secure-del" => acts.borrow_mut().push(Act::SecureDelete),
                _ => {}
            }
        }
        self.palette = if close { None } else { Some((query, sel)) };
    }

    fn sidebar_row(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        glyph: &str,
        label: &str,
        path: PathBuf,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        // Highlight the place you are inside, not only exact matches
        // (Home excluded: it is an ancestor of everything).
        let is_current = self.cwd == path
            || (path != home_dir() && path != Path::new("/") && self.cwd.starts_with(&path));
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 36.0),
            egui::Sense::click(),
        );
        let resp = resp.on_hover_text(path.display().to_string());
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
        // v2.1: icon chip + label, rustyfiles-style sidebar row.
        let chip = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 8.0, rect.center().y - 15.0),
            egui::vec2(30.0, 30.0),
        );
        ui.painter().rect_filled(chip, 9.0, if is_current { pal.surface2 } else { pal.surface });
        ui.painter().text(chip.center(), egui::Align2::CENTER_CENTER, glyph,
            egui::FontId::proportional(15.0), if is_current { pal.accent_soft } else { pal.muted });
        ui.painter().text(
            egui::pos2(rect.left() + 48.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            truncate_to(label, 24),
            egui::FontId::proportional(14.5),
            if is_current { pal.text } else { pal.muted },
        );
        if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
            acts.borrow_mut().push(Act::Drop {
                paths: payload.paths.clone(),
                dest: path.clone(),
                copy: ui.input(|i| i.modifiers.ctrl),
            });
        }
        resp.context_menu(|ui| {
            if ui.button("Open").clicked() {
                acts.borrow_mut().push(Act::Navigate(path.clone()));
                ui.close_menu();
            }
            if ui.button("Open in new tab").clicked() {
                acts.borrow_mut().push(Act::NewTabPath(path.clone()));
                ui.close_menu();
            }
        });
        if resp.clicked() {
            acts.borrow_mut().push(Act::Navigate(path));
        }
    }

    /// One removable device. Mounted: click opens, ⏏ ejects.
    /// Unmounted (pendrive Mint has not mounted): click mounts via
    /// udisks then opens — the 3.0.5 fix, it used to be invisible.
    fn device_row(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        dev: &extras::Device,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        let mounted = dev.mountpoint.is_some();
        let busy = self.device_busy.as_deref() == Some(dev.device.as_path());
        let is_current = dev.mountpoint.as_ref().is_some_and(|mp| self.cwd.starts_with(mp));
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 36.0),
            egui::Sense::click(),
        );
        let tip = match &dev.mountpoint {
            Some(mp) => mp.display().to_string(),
            None => format!("{} — click to mount", dev.device.display()),
        };
        let resp = resp.on_hover_text(tip);
        if is_current {
            ui.painter().rect_filled(rect, 9.0, pal.selected);
            let bar = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 3.0, rect.top() + 8.0),
                egui::vec2(3.0, rect.height() - 16.0),
            );
            ui.painter().rect_filled(bar, 1.5, pal.accent);
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, 9.0, pal.hover);
        }
        let chip = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 8.0, rect.center().y - 15.0),
            egui::vec2(30.0, 30.0),
        );
        ui.painter().rect_filled(chip, 9.0, if is_current { pal.surface2 } else { pal.surface });
        ui.painter().text(chip.center(), egui::Align2::CENTER_CENTER, "💾",
            egui::FontId::proportional(15.0),
            if is_current { pal.accent_soft } else { pal.muted });
        let label = if busy {
            format!("{} …", dev.label)
        } else {
            dev.label.clone()
        };
        ui.painter().text(
            egui::pos2(rect.left() + 48.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            truncate_to(&label, if mounted { 20 } else { 24 }),
            egui::FontId::proportional(14.5),
            if is_current { pal.text } else { pal.muted },
        );
        // Eject button for mounted devices only.
        let mut eject_clicked = false;
        if mounted && !busy {
            let er = egui::Rect::from_center_size(
                egui::pos2(rect.right() - 16.0, rect.center().y),
                egui::vec2(26.0, 26.0),
            );
            let eresp = ui.interact(er, ui.id().with(("eject", &dev.device)), egui::Sense::click());
            if eresp.hovered() {
                ui.painter().rect_filled(er, 7.0, pal.surface2);
            }
            ui.painter().text(er.center(), egui::Align2::CENTER_CENTER, "⏏",
                egui::FontId::proportional(13.0), pal.muted);
            eject_clicked = eresp.clicked();
            if eject_clicked {
                acts.borrow_mut().push(Act::UnmountDevice(dev.device.clone()));
            }
        }
        resp.context_menu(|ui| {
            if mounted {
                if ui.button("Open").clicked() {
                    acts.borrow_mut().push(Act::MountDevice(dev.device.clone()));
                    ui.close_menu();
                }
                if ui.button("Eject").clicked() {
                    acts.borrow_mut().push(Act::UnmountDevice(dev.device.clone()));
                    ui.close_menu();
                }
            } else if ui.button("Mount and open").clicked() {
                acts.borrow_mut().push(Act::MountDevice(dev.device.clone()));
                ui.close_menu();
            }
        });
        if resp.clicked() && !eject_clicked {
            acts.borrow_mut().push(Act::MountDevice(dev.device.clone()));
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
                if icon_button(ui, pal, "×", "Hide preview", true).clicked() {
                    self.settings.preview = false;
                    self.save_settings_now();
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
            let scale = if size.x > 0.0 && size.y > 0.0 { (avail / size.x).min(260.0 / size.y).min(1.0) } else { 1.0 };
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
                egui::RichText::new(&e.name)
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
        // Properties box: FULL width to the end (3.0.2) — no blank
        // side space. Long values (location path) wrap, never clip.
        let box_w = ui.available_width();
        egui::Frame::none()
            .fill(pal.surface)
            .stroke(egui::Stroke::new(1.0_f32, pal.border))
            .rounding(egui::Rounding::same(10.0))
            .inner_margin(egui::Margin::same(12.0))
            .show(ui, |ui| {
                ui.set_min_width(box_w - 24.0);
                ui.set_max_width(box_w - 24.0);
                let row = |ui: &mut egui::Ui, k: &str, v: String| {
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(72.0, 18.0),
                            egui::Layout::left_to_right(egui::Align::TOP),
                            |ui| {
                                ui.label(egui::RichText::new(k).size(12.0).color(pal.faint));
                            },
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(v).size(12.5).color(pal.text),
                            )
                            .wrap(),
                        );
                    });
                    ui.add_space(5.0);
                };
                if e.is_dir {
                    // Cached in PreviewState at selection time.
                    let count = self.preview.as_ref()
                        .filter(|p| p.path == e.path)
                        .and_then(|p| p.folder_count);
                    row(ui, "Items", match count {
                        Some(n) => format!("{n}"),
                        None => "—".to_string(),
                    });
                } else {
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
                    e.path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
                );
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
                    // Frame margins are 10px each side: content is
                    // 20px narrower, or the box overflows the pane.
                    let w = preview_content_width(ui.available_width());
                    ui.set_min_width(w);
                    ui.set_max_width(w);
                    egui::ScrollArea::vertical()
                        .id_salt("preview_text")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(truncate_to(&text, 4000))
                                        .monospace()
                                        .size(11.5)
                                        .color(pal.muted),
                                )
                                .wrap(),
                            );
                        });
                });
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let bw = (ui.available_width() - 8.0) / 2.0;
            if ui.add_sized([bw, 32.0], egui::Button::new("Open")).clicked() {
                if let Some(&ei) = self
                    .display
                    .iter()
                    .find(|&&i| self.entries[i].path == e.path)
                {
                    acts.borrow_mut().push(Act::Open(ei));
                }
            }
            if ui.add_sized([bw, 32.0], egui::Button::new("Properties")).clicked() {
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
                    "Try a shorter search.",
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
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center).with_main_align(egui::Align::Center), |ui| {
                if !self.filter_text.is_empty() && ui.button(if self.searching { "Clear search" } else { "Clear filter" }).clicked() {
                    self.filter_text.clear();
                    if self.searching {
                        self.next_gen();
                        self.loading = false;
                        self.start_scan();
                    } else {
                        self.refilter();
                    }
                }
                if !self.settings.hidden && !self.searching
                    && self.entries.iter().any(|e| e.hidden)
                    && ui.button("Show hidden files").clicked() {
                    self.settings.hidden = true;
                    self.save_settings_now();
                    self.refilter();
                }
                if !self.searching && self.filter_text.is_empty() {
                    if ui.button("New folder").clicked() {
                        acts.borrow_mut().push(Act::NewFolder);
                    }
                    if ui.button("New file").clicked() {
                        acts.borrow_mut().push(Act::NewFile);
                    }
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

    /// Rubber-band selection state machine, run at the top of main_pane
    /// using last frame's captured geometry. A drag that starts on empty
    /// space selects every item the band touches; Ctrl/Shift adds to the
    /// existing selection. Drags starting on an item are left to
    /// click/drag-and-drop.
    fn rubber_update(&mut self, ctx: &egui::Context) {
        self.rubber_band = None;
        if !matches!(self.dialog, Dialog::None) || self.palette.is_some() || self.display.is_empty() {
            self.rubber = None;
            return;
        }
        let (pressed, down, released, pos, additive) = ctx.input(|i| (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.pointer.interact_pos(),
            i.modifiers.ctrl || i.modifiers.shift,
        ));
        if pressed {
            // A finished drag's click-suppression only applies to the
            // release that ended it, not to a later fresh click.
            self.rubber_just_finished = false;
        }
        if pressed && self.rubber.is_none() {
            if let (Some(geom), Some(pos)) = (&self.rubber_geom, pos) {
                if geom.viewport.contains(pos) && !rubber_origin_on_item(geom, pos, self.display.len()) {
                    self.rubber = Some(RubberDrag {
                        start: pos,
                        base: self.selected.clone(),
                        additive,
                        moved: false,
                    });
                }
            }
        }
        // Take the drag out while mutating selection, then put it back.
        if let Some(mut drag) = self.rubber.take() {
            if down {
                if let Some(pos) = pos {
                    if drag.start.distance(pos) > 4.0 { drag.moved = true; }
                    if drag.moved {
                        let band = egui::Rect::from_two_pos(drag.start, pos);
                        self.rubber_band = Some(band);
                        if let Some(geom) = self.rubber_geom.clone() {
                            let positions = rubber_positions(&geom, band, self.display.len());
                            let mut sel: HashSet<PathBuf> = if drag.additive {
                                drag.base.clone()
                            } else {
                                HashSet::new()
                            };
                            for p in &positions {
                                sel.insert(self.entries[self.display[*p]].path.clone());
                            }
                            self.selected = sel;
                            self.anchor = positions.first().copied();
                            self.refresh_sel_stats();
                        }
                    }
                }
            }
            if released {
                if drag.moved {
                    self.rubber_just_finished = true;
                    self.update_preview();
                }
                self.rubber_band = None;
            } else {
                self.rubber = Some(drag);
            }
        }
    }

    fn main_pane(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Pal,
        acts: &std::cell::RefCell<Vec<Act>>,
    ) {
        let ctx = ui.ctx().clone();
        self.rubber_update(&ctx);
        let loading_long = self.loading
            && self
                .loading_since
                .map(|t| t.elapsed() > Duration::from_millis(150))
                .unwrap_or(false);
        if self.display.is_empty() {
            self.rubber_geom = None;
            if loading_long {
                self.skeleton_rows(ui, pal);
            } else if !self.loading {
                self.empty_state(ui, pal, acts);
            }
            // Background right-click + drop-into-current-folder.
            let rect = ui.available_rect_before_wrap();
            let resp = ui.interact(rect, ui.id().with("bg_empty"), egui::Sense::click());
            let cwd_bg = self.cwd.clone();
            resp.context_menu(|ui| Self::background_context_menu(ui, acts, &cwd_bg));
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
        let cut_paths: HashSet<PathBuf> = match &self.clipboard {
            Some((paths, true)) => paths.iter().cloned().collect(),
            _ => HashSet::new(),
        };
        // Full pane rect: rubber-band may start in the empty space below
        // a short list/grid, which is outside the scroll viewport.
        let pane_rect = ui.available_rect_before_wrap();
        let compact = self.settings.compact;
        if !self.settings.grid {
            // ---- List view ------------------------------------------------
            let size_w = 96.0f32;
            let mod_w = 146.0f32;
            let type_w = 112.0f32;
            let name_w = (avail_w - size_w - mod_w - type_w - 28.0).max(140.0);
            // One set of column offsets for header AND rows.
            let badge_size = if compact { 20.0 } else { 28.0 };
            let cols = list_columns(name_w, size_w, mod_w, badge_size);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                // text_dx: label anchor offset inside the header rect,
                // taken from the same ListColumns the rows use.
                let header = |ui: &mut egui::Ui,
                              app: &App,
                              key: SortKey,
                              label: &str,
                              w: f32,
                              text_dx: f32,
                              align_right: bool| {
                    let text = label.to_string();
                    let color = if app.settings.sort_key == key {
                        pal.text
                    } else {
                        pal.faint
                    };
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(w, 30.0), egui::Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, egui::Rounding::same(6.0), row_hover_color(pal, 1.0));
                    }
                    let sorted = app.settings.sort_key == key;
                    // Measured label width, so the sort arrow gets a
                    // real gap instead of a per-character estimate.
                    let text_w = ui.fonts(|f| {
                        f.layout_no_wrap(text.clone(), egui::FontId::proportional(12.0), color)
                            .size()
                            .x
                    });
                    // Right-aligned: label+arrow group ends at the
                    // column's right edge, arrow after the label.
                    let label_right = rect.left() + text_dx;
                    let pos = if align_right {
                        let right = if sorted { label_right - 14.0 } else { label_right };
                        egui::pos2(right, rect.center().y)
                    } else {
                        egui::pos2(rect.left() + text_dx, rect.center().y)
                    };
                    ui.painter().text(
                        pos,
                        if align_right {
                            egui::Align2::RIGHT_CENTER
                        } else {
                            egui::Align2::LEFT_CENTER
                        },
                        &text,
                        egui::FontId::proportional(12.0),
                        color,
                    );
                    if sorted {
                        // Arrow centre 10px past the label end:
                        // 6px clear gap + 4px half-arrow.
                        let tx = if align_right {
                            label_right - 4.0
                        } else {
                            rect.left() + text_dx + text_w + 10.0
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
                if header(ui, self, SortKey::Name, "Name", name_w, cols.name_x, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Name));
                }
                if header(ui, self, SortKey::Size, "Size", size_w, cols.size_right - name_w, true) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Size));
                }
                if header(ui, self, SortKey::Modified, "Modified", mod_w, cols.modified_x - name_w - size_w, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Modified));
                }
                if header(ui, self, SortKey::Type, "Type", type_w, cols.type_x - name_w - size_w - mod_w, false) {
                    acts.borrow_mut().push(Act::Sort(SortKey::Type));
                }
            });
            ui.separator();

            let row_h = if compact { 32.0 } else { 40.0 };
            let total = self.display.len();
            let pane_h = ui.available_height();
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("list")
                .auto_shrink([false, false]);
            if let Some(pos) = self.scroll_target.take() {
                scroll = scroll.vertical_scroll_offset(
                    (pos as f32 * row_h - 120.0).max(0.0),
                );
            }
            // Group headers (type/date) as extra rows when grouping is on.
            #[derive(Clone)]
            enum RowKind { Header(String), Item(usize) }
            // Ungrouped (the common case) builds no rows vec per frame.
            let rows: Option<Vec<RowKind>> = if self.settings.group != 0 && !self.searching {
                let mut v = Vec::new();
                let mut last = String::new();
                for (pos, &ei) in self.display.iter().enumerate() {
                    let e = &self.entries[ei];
                    let g = if self.settings.group == 1 { extras::group_label(e.cat, e.is_dir) } else { extras::date_group(e.modified) }.to_string();
                    if g != last { v.push(RowKind::Header(g.clone())); last = g; }
                    v.push(RowKind::Item(pos));
                }
                Some(v)
            } else {
                None
            };
            let total_rows = rows.as_ref().map(|r| r.len()).unwrap_or(total);
            scroll = scroll.max_height((total_rows as f32 * row_h + 8.0).min(pane_h));
            let scroll_out = scroll.show_rows(ui, row_h, total_rows, |ui, range| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for row_idx in range {
                    let display_pos = match rows.as_ref().map(|r| &r[row_idx]) {
                        Some(RowKind::Header(label)) => {
                            let (r, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h - 2.0), egui::Sense::hover());
                            ui.painter().text(egui::pos2(r.left() + 8.0, r.bottom() - 12.0), egui::Align2::LEFT_CENTER,
                                label.clone(), egui::FontId::proportional(11.0), pal.faint);
                            continue;
                        }
                        Some(RowKind::Item(pos)) => *pos,
                        None => row_idx,
                    };
                    let ei = self.display[display_pos];
                    let e = self.entries[ei].clone();
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), row_h - 2.0),
                        egui::Sense::click_and_drag(),
                    );
                    let is_sel = self.selected.contains(&e.path);
                    let drop_hover = e.is_dir
                        && resp.dnd_hover_payload::<DragPayload>().is_some();
                    // Smooth hover fade, animated per row: a shared
                    // id made every row fight over one value.
                    let hover_t = ctx.animate_bool_with_time_and_easing(
                        egui::Id::new(("row_hover", &e.path)),
                        resp.hovered() || drop_hover,
                        0.12,
                        egui::emath::easing::cubic_out,
                    );
                    if is_sel {
                        ui.painter().rect_filled(rect, 8.0, pal.selected);
                        let edge = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
                        ui.painter().rect_filled(edge, 1.5, pal.accent);
                        ui.painter().rect_stroke(
                            rect,
                            8.0,
                            egui::Stroke::new(1.0_f32, pal.accent),
                        );
                    } else if drop_hover {
                        ui.painter().rect_filled(rect, 8.0, pal.selected);
                        ui.painter().rect_stroke(
                            rect,
                            8.0,
                            egui::Stroke::new(1.5_f32, pal.accent),
                        );
                    } else if hover_t > 0.01 {
                        // Fainter than selection, always.
                        ui.painter().rect_filled(rect, 8.0, row_hover_color(pal, hover_t));
                    }
                    let dimmed = cut_paths.contains(&e.path);
                    let name_color = if dimmed || e.hidden {
                        pal.faint
                    } else {
                        pal.text
                    };
                    let meta_color = if dimmed { pal.faint } else { pal.muted };
                    let badge = egui::Rect::from_min_size(
                        egui::pos2(
                            rect.left() + 8.0,
                            rect.center().y - badge_size / 2.0,
                        ),
                        egui::vec2(badge_size, badge_size),
                    );
                    // Image thumbnail in list badge when available.
                    let thumb_tex = if matches!(e.cat, Cat::Image | Cat::Video | Cat::Audio | Cat::Pdf) {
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
                    let name_x = rect.left() + cols.name_x;
                    let max_name_chars =
                        (((name_w - badge_size - 26.0) / if compact { 7.0 } else { 7.8 }) as usize).max(4);
                    let name_y = if self.searching && !compact { rect.center().y - 8.0 } else { rect.center().y };
                    painter.text(
                        egui::pos2(name_x, name_y),
                        egui::Align2::LEFT_CENTER,
                        truncate_to(&e.name, max_name_chars),
                        egui::FontId::proportional(if compact { 13.0 } else { 15.0 }),
                        name_color,
                    );
                    if self.searching && !compact {
                        painter.text(
                            egui::pos2(name_x, rect.center().y + 11.0),
                            egui::Align2::LEFT_CENTER,
                            truncate_to(&e.parent_text, max_name_chars),
                            egui::FontId::proportional(11.0),
                            pal.faint,
                        );
                    }
                    if let Some(&code) = self.tags.get(&e.path) {
                        if let Some((_, _, (r, g, b))) = extras::TAG_COLORS.iter().find(|(c, _, _)| *c == code) {
                            painter.circle_filled(egui::pos2(badge.right() - 2.0, badge.top() + 2.0), 5.0, rgb(*r, *g, *b));
                            painter.circle_stroke(egui::pos2(badge.right() - 2.0, badge.top() + 2.0), 5.0, egui::Stroke::new(1.5_f32, pal.bg));
                        }
                    }
                    if let Some(git) = &self.git {
                        if let Some(&st) = git.status.get(&e.path) {
                            let color = match st { '?' => pal.faint, 'A' => pal.accent, 'D' => pal.danger, _ => rgb(0xd9, 0xb8, 0x3d) };
                            let c = egui::pos2(rect.left() + name_w - 12.0, rect.center().y);
                            painter.circle_filled(c, 7.0, egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40));
                            painter.text(c, egui::Align2::CENTER_CENTER, st.to_string(), egui::FontId::proportional(10.0), color);
                        }
                    }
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
                        egui::pos2(rect.left() + cols.size_right, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        &e.size_text,
                        egui::FontId::proportional(if compact { 12.0 } else { 13.0 }),
                        meta_color,
                    );
                    painter.text(
                        egui::pos2(rect.left() + cols.modified_x, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        &e.mod_text,
                        egui::FontId::proportional(if compact { 12.0 } else { 13.0 }),
                        meta_color,
                    );
                    painter.text(
                        egui::pos2(rect.left() + cols.type_x, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        truncate_to(&e.kind, 15),
                        egui::FontId::proportional(if compact { 12.0 } else { 13.0 }),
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
            let mut viewport = scroll_out.inner_rect;
            viewport.set_bottom(viewport.bottom().max(pane_rect.bottom()));
            self.rubber_geom = Some(RubberGeom {
                viewport,
                offset_y: scroll_out.state.offset.y,
                grid: false,
                row_h,
                cell_w: 0.0,
                cols: 1,
                total_rows,
                row_map: rows.as_ref().map(|rs| rs.iter().map(|r| match r {
                    RowKind::Header(_) => None,
                    RowKind::Item(pos) => Some(*pos),
                }).collect()),
            });
        } else {
            // ---- Grid view --------------------------------------------------
            let gm = grid_metrics(compact);
            let (cell_w, cell_h) = (gm.cell_w, gm.cell_h);
            let cols = ((avail_w / cell_w) as usize).max(1);
            self.grid_cols = cols;
            let total_rows = self.display.len().div_ceil(cols);
            let pane_h = ui.available_height();
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("grid")
                .max_height((total_rows as f32 * cell_h + 8.0).min(pane_h))
                .auto_shrink([false, false]);
            if let Some(pos) = self.scroll_target.take() {
                scroll = scroll.vertical_scroll_offset(
                    ((pos / cols) as f32 * cell_h - 120.0).max(0.0),
                );
            }
            let scroll_out = scroll.show_rows(ui, cell_h, total_rows, |ui, range| {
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
                            // Borderless cells like Explorer/Nemo:
                            // fill only on hover, ring only when selected.
                            if is_sel || drop_hover {
                                ui.painter().rect_filled(rect, gm.radius, pal.selected);
                                ui.painter().rect_stroke(
                                    rect, gm.radius,
                                    egui::Stroke::new(1.5_f32, pal.accent),
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, gm.radius, row_hover_color(pal, 1.0));
                            }
                            let dimmed = cut_paths.contains(&e.path);
                            // Thumbnail or badge.
                            let thumb_tex = if matches!(e.cat, Cat::Image | Cat::Video | Cat::Audio | Cat::Pdf) {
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
                                let max = egui::vec2(rect.width() - 16.0, gm.thumb_h);
                                let scale = (max.x / size.x).min(max.y / size.y);
                                let disp = size * scale;
                                let img_rect = egui::Rect::from_center_size(
                                    egui::pos2(rect.center().x, rect.top() + gm.icon_cy),
                                    disp,
                                );
                                egui::Image::new(&tex)
                                    .fit_to_exact_size(disp)
                                    .rounding(egui::Rounding::same(8.0))
                                    .paint_at(ui, img_rect);
                            } else {
                                let badge = egui::Rect::from_center_size(
                                    egui::pos2(rect.center().x, rect.top() + gm.icon_cy),
                                    egui::vec2(gm.badge, gm.badge),
                                );
                                draw_badge(ui.painter(), badge, e.cat, self.settings.dark);
                            }
                            if dimmed {
                                let icon_rect = egui::Rect::from_center_size(
                                    egui::pos2(rect.center().x, rect.top() + gm.icon_cy),
                                    egui::vec2(gm.badge + 8.0, gm.badge + 8.0),
                                );
                                ui.painter().rect_filled(
                                    icon_rect,
                                    8.0,
                                    egui::Color32::from_rgba_unmultiplied(
                                        pal.bg.r(), pal.bg.g(), pal.bg.b(), 120),
                                );
                            }
                            let painter = ui.painter();
                            let (line1, line2) = wrap_grid_name(&e.name, gm.name_chars);
                            // Cut items dim in grid too, like list.
                            let name_col = if dimmed || e.hidden { pal.faint } else { pal.text };
                            match &line2 {
                                None => {
                                    painter.text(
                                        egui::pos2(rect.center().x, rect.top() + gm.name_y + gm.name_font * 0.62),
                                        egui::Align2::CENTER_CENTER, line1,
                                        egui::FontId::proportional(gm.name_font), name_col,
                                    );
                                }
                                Some(l2) => {
                                    painter.text(
                                        egui::pos2(rect.center().x, rect.top() + gm.name_y),
                                        egui::Align2::CENTER_CENTER, line1,
                                        egui::FontId::proportional(gm.name_font), name_col,
                                    );
                                    painter.text(
                                        egui::pos2(rect.center().x, rect.top() + gm.name_y + gm.name_font * 1.24),
                                        egui::Align2::CENTER_CENTER, l2.clone(),
                                        egui::FontId::proportional(gm.name_font), name_col,
                                    );
                                }
                            }
                            // While searching, show where the result
                            // lives instead of its size.
                            let sub_text: String = if self.searching {
                                e.path.parent()
                                    .and_then(|p| p.file_name())
                                    .map(|n| truncate_to(&n.to_string_lossy(), 18))
                                    .unwrap_or_default()
                            } else if e.is_dir {
                                "Folder".to_string()
                            } else {
                                e.size_text.clone()
                            };
                            painter.text(
                                egui::pos2(rect.center().x, rect.top() + gm.size_y),
                                egui::Align2::CENTER_CENTER,
                                &sub_text,
                                egui::FontId::proportional(gm.size_font),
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
            let mut viewport = scroll_out.inner_rect;
            viewport.set_bottom(viewport.bottom().max(pane_rect.bottom()));
            self.rubber_geom = Some(RubberGeom {
                viewport,
                offset_y: scroll_out.state.offset.y,
                grid: true,
                row_h: cell_h,
                cell_w,
                cols,
                total_rows,
                row_map: None,
            });
        }
        // Empty space below rows: right-click menu, drop target,
        // click clears selection — like Explorer/Nemo.
        let remain = ui.available_height();
        if remain > 24.0 {
            let (rect, resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), remain),
                egui::Sense::click(),
            );
            let _ = rect;
            let cwd_bg = self.cwd.clone();
            resp.context_menu(|ui| Self::background_context_menu(ui, acts, &cwd_bg));
            if resp.clicked() && !self.rubber_just_finished {
                self.clear_selection();
            }
            self.rubber_just_finished = false;
            if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                acts.borrow_mut().push(Act::Drop {
                    paths: payload.paths.clone(),
                    dest: self.cwd.clone(),
                    copy: ui.input(|i| i.modifiers.ctrl),
                });
            }
        }
        if let Some(band) = self.rubber_band {
            let fill = egui::Color32::from_rgba_unmultiplied(
                pal.accent.r(), pal.accent.g(), pal.accent.b(), 36);
            ui.painter().rect_filled(band, 2.0, fill);
            ui.painter().rect_stroke(band, 2.0, egui::Stroke::new(1.0_f32, pal.accent));
        }
    }
}

// ---------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------

/// Focus a dialog text field once (not every frame, so Tab works)
/// and select [start, end) chars — rename selects the stem.
fn dialog_focus_select(ctx: &egui::Context, resp: &egui::Response, id: egui::Id, start: usize, end: usize) {
    if ctx.memory(|m| m.focused()).is_none() {
        resp.request_focus();
    }
    if resp.gained_focus() {
        let mut state = egui::widgets::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(start),
            egui::text::CCursor::new(end),
        )));
        state.store(ctx, id);
    }
}
fn stem_len(name: &str) -> usize {
    let stem = name.rsplit_once('.')
        .filter(|(a, _)| !a.is_empty())
        .map(|(a, _)| a)
        .unwrap_or(name);
    stem.chars().count()
}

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
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let edit_id = egui::Id::new("rename_edit");
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text).id(edit_id)
                                .vertical_align(egui::Align::Center),
                        );
                        dialog_focus_select(ctx, &resp, edit_id, 0, stem_len(&text));
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                                // No trim: spaces are part of the name.
                                // Invalid names get feedback and the
                                // dialog stays open to fix them.
                                match validate_new_name(&text) {
                                    Err(e) => self.toast(e, ToastKind::Error),
                                    Ok(new_name) => {
                                        if parse_archive_loc(&path).is_some() {
                                            self.toast("Archive is read-only — use Extract", ToastKind::Info);
                                            close = true;
                                        } else if let Some(parent) = path.parent() {
                                            let dst = parent.join(new_name);
                                            if dst == path {
                                                close = true;
                                            } else if dst.symlink_metadata().is_ok() {
                                                self.toast(
                                                    format!("Cannot rename: {new_name} already exists"),
                                                    ToastKind::Error,
                                                );
                                            } else {
                                                match fs::rename(&path, &dst) {
                                                    Ok(()) => {
                                                        self.toast(
                                                            format!("Renamed to {new_name}"),
                                                            ToastKind::Ok,
                                                        );
                                                        self.redo_stack.clear();
                                                        self.push_undo(Undo::Rename {
                                                            from: path.clone(),
                                                            to: dst.clone(),
                                                        });
                                                        if let Some(c) = self.tags.remove(&path) {
                                                            self.tags.insert(dst.clone(), c);
                                                            extras::save_tags(&self.tags);
                                                        }
                                                        self.selected.clear();
                                                        self.selected.insert(dst);
                                                        self.refresh_sel_stats();
                                                        close = true;
                                                        self.start_scan();
                                                        if self.dual { self.scan_pane2(); }
                                                    }
                                                    Err(e) => self.toast(
                                                        format!("Rename failed: {}", friendly_error(&e)),
                                                        ToastKind::Error,
                                                    ),
                                                }
                                            }
                                        }
                                    }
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
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let edit_id = egui::Id::new("newfolder_edit");
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text).id(edit_id)
                                .vertical_align(egui::Align::Center),
                        );
                        dialog_focus_select(ctx, &resp, edit_id, 0, text.chars().count());
                        ui.add_space(8.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                                match validate_new_name(&text) {
                                    Err(e) => self.toast(e, ToastKind::Error),
                                    Ok(name) => {
                                        if self.archive_readonly_guard() {
                                            close = true;
                                        } else {
                                            let target = self.active_cwd().join(name);
                                            match fs::create_dir(&target) {
                                                Ok(()) => {
                                                    self.toast(
                                                        format!("Created folder {name}"),
                                                        ToastKind::Ok,
                                                    );
                                                    self.redo_stack.clear();
                                                    self.push_undo(Undo::Created {
                                                        paths: vec![target],
                                                    });
                                                    close = true;
                                                    self.start_scan();
                                                    if self.dual { self.scan_pane2(); }
                                                }
                                                Err(e) => self.toast(
                                                    format!("Create failed: {}", friendly_error(&e)),
                                                    ToastKind::Error,
                                                ),
                                            }
                                        }
                                    }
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
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        let edit_id = egui::Id::new("newfile_edit");
                        let resp = ui.add_sized(
                            [340.0, 34.0],
                            egui::TextEdit::singleline(&mut text).id(edit_id)
                                .vertical_align(egui::Align::Center),
                        );
                        dialog_focus_select(ctx, &resp, edit_id, 0, stem_len(&text));
                        ui.add_space(8.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                                match validate_new_name(&text) {
                                    Err(e) => self.toast(e, ToastKind::Error),
                                    Ok(name) => {
                                        if self.archive_readonly_guard() {
                                            close = true;
                                        } else {
                                            let target = self.active_cwd().join(name);
                                            if target.symlink_metadata().is_ok() {
                                                self.toast(
                                                    format!("Cannot create: {name} already exists"),
                                                    ToastKind::Error,
                                                );
                                            } else {
                                                match create_new_file(&target) {
                                                    Ok(()) => {
                                                        self.toast(
                                                            format!("Created file {name}"),
                                                            ToastKind::Ok,
                                                        );
                                                        self.redo_stack.clear();
                                                        self.push_undo(Undo::Created {
                                                            paths: vec![target],
                                                        });
                                                        close = true;
                                                        self.start_scan();
                                                        if self.dual { self.scan_pane2(); }
                                                    }
                                                    Err(e) => self.toast(
                                                        format!("Create failed: {e}"),
                                                        ToastKind::Error,
                                                    ),
                                                }
                                            }
                                        }
                                    }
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
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 85.0))
                    .default_size([420.0, 175.0]).max_size([420.0, 175.0])
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(380.0); ui.set_max_width(380.0); ui.set_max_height(120.0);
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
                // Clean dark dialog, movable by its title bar. No anchor:
                // anchor() pinned it to centre and it could not be moved.
                // default_pos only sets the first position; egui remembers
                // where the user drags it (stable id).
                let mut open = true;
                let mut action: Option<u8> = None; // 1 replace 2 skip 3 keep both 0 cancel
                let screen = ctx.screen_rect();
                let default_pos = egui::pos2(
                    (screen.center().x - 230.0).max(screen.left() + 8.0),
                    (screen.center().y - 150.0).max(screen.top() + 8.0),
                );
                let title = if conflicts.len() == 1 { "File already exists" } else { "Files already exist" };
                egui::Window::new(title)
                    .id(egui::Id::new("confirm_overwrite_dialog"))
                    .collapsible(false)
                    .resizable(false)
                    .movable(true)
                    .default_pos(default_pos)
                    .open(&mut open)
                    .frame(
                        egui::Frame::none()
                            .fill(pal.panel)
                            .stroke(egui::Stroke::new(1.0_f32, pal.border))
                            .rounding(egui::Rounding::same(12.0))
                            .inner_margin(egui::Margin::same(16.0))
                            .shadow(egui::epaint::Shadow { offset: egui::vec2(0.0, 8.0), blur: 24.0, spread: 0.0, color: egui::Color32::from_black_alpha(130) }),
                    )
                    .show(ctx, |ui| {
                        ui.set_width(428.0);
                        ui.label(egui::RichText::new(format!(
                            "{} item(s) already exist in {}",
                            conflicts.len(),
                            truncate_to(&pending.dest_dir.display().to_string(), 52)
                        )).size(13.5).color(pal.text));
                        ui.add_space(8.0);
                        egui::Frame::none()
                            .fill(pal.surface)
                            .stroke(egui::Stroke::new(1.0_f32, pal.border))
                            .rounding(egui::Rounding::same(8.0))
                            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                            .show(ui, |ui| {
                                ui.set_width(404.0);
                                for c in conflicts.iter().take(6) {
                                    ui.label(egui::RichText::new(truncate_to(c, 58)).size(13.0).color(pal.muted));
                                }
                                if conflicts.len() > 6 {
                                    ui.label(egui::RichText::new(format!("… and {} more", conflicts.len() - 6)).size(12.5).color(pal.faint));
                                }
                            });
                        ui.add_space(12.0);
                        // One row, equal buttons, clear verbs. Keep both is
                        // the safe default (Enter); Esc cancels.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let btn = |ui: &mut egui::Ui, label: &str, primary: bool| {
                                let text = egui::RichText::new(label).size(13.0)
                                    .color(if primary { pal.on_accent } else { pal.text });
                                let b = egui::Button::new(text)
                                    .rounding(egui::Rounding::same(8.0))
                                    .min_size(egui::vec2(101.0, 36.0));
                                let b = if primary { b.fill(pal.accent).stroke(egui::Stroke::NONE) }
                                        else { b.fill(pal.surface2).stroke(egui::Stroke::new(1.0_f32, pal.border)) };
                                ui.add(b)
                            };
                            if btn(ui, "Replace", false).on_hover_text("Overwrite the existing files").clicked() { action = Some(1); }
                            if btn(ui, "Keep both", true).on_hover_text("Keep existing and paste with a new name").clicked() { action = Some(3); }
                            if btn(ui, "Skip", false).on_hover_text("Skip existing, paste the rest").clicked() { action = Some(2); }
                            if btn(ui, "Cancel", false).on_hover_text("Cancel paste").clicked() { action = Some(0); }
                        });
                    });
                if action.is_none() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) { action = Some(3); }
                if action.is_none() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) { action = Some(0); }
                match action {
                    Some(0) => self.toast("Paste cancelled", ToastKind::Info),
                    Some(mode) => {
                        self.clipboard = Some((pending.paths.clone(), pending.cut));
                        self.do_paste_explicit(pending.dest_dir.clone(), mode, Some((pending.paths.clone(), pending.cut)), true);
                    }
                    None if open => {
                        self.dialog = Dialog::ConfirmOverwrite { conflicts, pending };
                    }
                    None => self.toast("Paste cancelled", ToastKind::Info),
                }
            }
            Dialog::Properties { entry, lines } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Properties")
                    .collapsible(false)
                    .resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(500.0);
                        ui.set_max_width(560.0);
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(52.0, 52.0),
                                egui::Sense::hover(),
                            );
                            draw_badge(ui.painter(), rect, entry.cat, self.settings.dark);
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(&entry.name)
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
                        for (k, v) in &lines {
                            ui.horizontal_top(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(96.0, 18.0),
                                    egui::Layout::left_to_right(egui::Align::TOP),
                                    |ui| {
                                        ui.label(egui::RichText::new(k).size(12.5).color(pal.faint));
                                    },
                                );
                                ui.add(egui::Label::new(egui::RichText::new(v).size(12.5)).wrap());
                            });
                            ui.add_space(5.0);
                        }
                        ui.add_space(10.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_sized([96.0, 34.0], egui::Button::new("Close")).clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::Properties { entry, lines };
                }
            }
            Dialog::BulkRename { paths, mut pattern } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Bulk rename")
                    .collapsible(false).resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(560.0);
                        ui.label(egui::RichText::new("Pattern: {n}  {n:03}  {name}  {ext}  {parent}").size(12.0).color(pal.muted));
                        ui.add_space(6.0);
                        let edit_id = egui::Id::new("bulk_edit");
                        let resp = ui.add_sized([560.0, 34.0], egui::TextEdit::singleline(&mut pattern).id(edit_id).vertical_align(egui::Align::Center));
                        dialog_focus_select(ctx, &resp, edit_id, 0, pattern.chars().count());
                        ui.add_space(8.0);
                        let plan = extras::bulk_rename_plan(&paths, &pattern);
                        let has_errors = plan.iter().any(|(_, _, e)| e.is_some());
                        egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                            for (src, dst, err) in &plan {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(truncate_to(&src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 34)).size(12.5).color(pal.muted));
                                    ui.label(egui::RichText::new("→").color(pal.faint));
                                    ui.label(egui::RichText::new(truncate_to(&dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 34)).size(12.5)
                                        .color(if err.is_some() { pal.danger } else { pal.text }));
                                    if let Some(e) = err {
                                        ui.label(egui::RichText::new(e).size(11.5).color(pal.danger));
                                    }
                                });
                            }
                        });
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            let btn = egui::Button::new(egui::RichText::new(format!("Rename {} items", paths.len())).color(pal.on_accent)).fill(pal.accent);
                            if ui.add_enabled(!has_errors, btn).clicked() {
                                match extras::bulk_rename_execute(&plan) {
                                    Ok(done) => {
                                        for (a, b) in &done {
                                            if let Some(c) = self.tags.remove(a) { self.tags.insert(b.clone(), c); }
                                        }
                                        extras::save_tags(&self.tags);
                                        self.redo_stack.clear();
                                                    self.push_undo(Undo::BulkRename { pairs: done });
                                        self.toast(format!("Renamed {} items", paths.len()), ToastKind::Ok);
                                    }
                                    Err(e) => self.toast(format!("Bulk rename failed: {e}"), ToastKind::Error),
                                }
                                close = true;
                                self.start_scan();
                                if self.dual { self.scan_pane2(); }
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                            if has_errors {
                                ui.label(egui::RichText::new("Fix collisions to continue").size(12.0).color(pal.danger));
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::BulkRename { paths, pattern };
                }
            }
            Dialog::DiskUsage { rows } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Disk usage")
                    .collapsible(false).resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(520.0);
                        ui.label(egui::RichText::new(truncate_to(&self.active_cwd().display().to_string(), 64)).size(12.5).color(pal.muted));
                        ui.add_space(8.0);
                        match &rows {
                            None => { ui.horizontal(|ui| { ui.spinner(); ui.label("Calculating folder sizes…"); }); }
                            Some(rows) => {
                                let max = rows.first().map(|r| r.1).unwrap_or(1).max(1);
                                let total: u64 = rows.iter().map(|r| r.1).sum();
                                ui.label(egui::RichText::new(format!("Total {} in {} items", human_size(total), rows.len())).size(12.5).color(pal.muted));
                                ui.add_space(6.0);
                                egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                                    for (path, size, is_dir) in rows {
                                        ui.horizontal(|ui| {
                                            ui.label(egui::RichText::new(if *is_dir { "📁" } else { "📄" }).size(13.0));
                                            ui.label(egui::RichText::new(truncate_to(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 36)).size(13.0));
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                ui.label(egui::RichText::new(human_size(*size)).size(12.5).color(pal.muted));
                                            });
                                        });
                                        let (r, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 5.0), egui::Sense::hover());
                                        ui.painter().rect_filled(r, 2.5, pal.surface2);
                                        let mut fill = r;
                                        fill.set_width(r.width() * (*size as f32 / max as f32));
                                        ui.painter().rect_filled(fill, 2.5, pal.accent);
                                        ui.add_space(4.0);
                                    }
                                });
                            }
                        }
                        ui.add_space(8.0);
                        if ui.button("Close").clicked() { close = true; }
                    });
                if open && !close {
                    self.dialog = Dialog::DiskUsage { rows };
                }
            }
            Dialog::Benchmark { text } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Speed test")
                    .collapsible(false).resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(500.0);
                        ui.set_max_width(560.0);
                        match &text {
                            None => { ui.horizontal(|ui| { ui.spinner(); ui.label("Running scan / copy / search benchmarks…"); }); }
                            Some(t) => { ui.label(egui::RichText::new(t).size(13.5)); }
                        }
                        ui.add_space(10.0);
                        if ui.button("Close").clicked() { close = true; }
                    });
                if open && !close {
                    self.dialog = Dialog::Benchmark { text };
                }
            }
            Dialog::Duplicates { root, groups, mut checked } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Duplicate files")
                    .collapsible(false).resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(640.0);
                        ui.label(egui::RichText::new(truncate_to(&root.display().to_string(), 72)).size(12.5).color(pal.muted));
                        ui.add_space(6.0);
                        match &groups {
                            None => { ui.horizontal(|ui| { ui.spinner(); ui.label("Scanning and hashing files…"); }); }
                            Some(groups) if groups.is_empty() => {
                                ui.label("No duplicate files found. 🎉");
                            }
                            Some(groups) => {
                                let wasted = tools::wasted_bytes(groups);
                                let checked_bytes: u64 = groups.iter().flat_map(|g| g.paths.iter().filter(|p| checked.contains(*p)).map(move |_| g.size)).sum();
                                ui.label(egui::RichText::new(format!("{} duplicate group(s) · {} wasted · {} checked for Trash",
                                    groups.len(), human_size(wasted), human_size(checked_bytes))).size(13.0).color(pal.muted));
                                ui.add_space(6.0);
                                egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                                    for g in groups {
                                        ui.label(egui::RichText::new(format!("{} each · {} copies", human_size(g.size), g.paths.len())).size(12.5).color(pal.accent_soft).strong());
                                        for p in &g.paths {
                                            let mut on = checked.contains(p);
                                            if ui.checkbox(&mut on, truncate_to(&p.display().to_string(), 84)).changed() {
                                                if on { checked.insert(p.clone()); } else { checked.remove(p); }
                                            }
                                        }
                                        ui.add_space(6.0);
                                    }
                                });
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if ui.add_enabled(!checked.is_empty(), egui::Button::new(format!("Move {} checked to Trash", checked.len()))).clicked() {
                                        let checked2 = checked.clone();
                                        let groups2 = groups.clone();
                                        let tx = self.tx.clone();
                                        std::thread::spawn(move || {
                                            let (paths, rerrors) = tools::reverify_before_trash(&groups2, &checked2);
                                            let mut outcome = trash_paths_report(&paths);
                                            if !rerrors.is_empty() {
                                                let extra = format!("{} changed file(s) kept", rerrors.len());
                                                outcome.error = Some(match outcome.error { Some(e) => format!("{e}; {extra}"), None => extra });
                                            }
                                            let n = outcome.trashed.len();
                                            let _ = tx.send(Msg::OpDone {
                                                label: format!("Moved {n} duplicate(s) to Trash"),
                                                error: outcome.error,
                                                undo: if outcome.trashed.is_empty() {
                                                    None
                                                } else {
                                                    Some(Undo::Trash { originals: outcome.trashed })
                                                },
                                                refresh: true, clear_cut: None,
                                            });
                                        });
                                        close = true;
                                    }
                                    if ui.button("Close").clicked() { close = true; }
                                });
                            }
                        }
                    });
                if open && !close {
                    self.dialog = Dialog::Duplicates { root, groups, checked };
                }
            }
            Dialog::Checksum { path, result, mut compare } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Checksum")
                    .collapsible(false).resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(600.0);
                        ui.label(egui::RichText::new(file_name_of(&path)).size(15.0).strong());
                        ui.add_space(6.0);
                        match &result {
                            None => { ui.horizontal(|ui| { ui.spinner(); ui.label("Hashing file…"); }); }
                            Some(Err(e)) => { ui.label(egui::RichText::new(e).color(pal.danger)); }
                            Some(Ok((sha, md5))) => {
                                for (label, hash) in [("SHA256", sha), ("MD5", md5)] {
                                    ui.label(egui::RichText::new(label).size(11.5).color(pal.faint).strong());
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new(hash).monospace().size(12.0));
                                        if ui.small_button("Copy").clicked() {
                                            ui.ctx().copy_text(hash.clone());
                                        }
                                    });
                                    ui.add_space(4.0);
                                }
                                ui.add_space(4.0);
                                ui.label(egui::RichText::new("Compare with a hash:").size(12.5).color(pal.muted));
                                ui.add(egui::TextEdit::singleline(&mut compare).hint_text("Paste SHA256 or MD5 here").desired_width(560.0));
                                let cmp = compare.trim().to_lowercase();
                                if !cmp.is_empty() {
                                    let matched = cmp == sha.to_lowercase() || cmp == md5.to_lowercase();
                                    ui.label(egui::RichText::new(if matched { "✓ Match — file is intact" } else { "✗ No match" })
                                        .size(14.0).color(if matched { pal.accent } else { pal.danger }).strong());
                                }
                            }
                        }
                        ui.add_space(10.0);
                        if ui.button("Close").clicked() { close = true; }
                    });
                if open && !close {
                    self.dialog = Dialog::Checksum { path, result, compare };
                }
            }
            Dialog::BatchImage { paths, mut fmt, mut max_dim } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Resize / convert images")
                    .collapsible(false).resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(440.0);
                        ui.label(format!("{} image(s) selected. Originals are kept; new files are saved beside them.", paths.len()));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label("Format:");
                            for (i, label) in ["Keep format", "PNG", "JPEG", "WebP", "BMP"].iter().enumerate() {
                                if ui.selectable_label(fmt == i, *label).clicked() { fmt = i; }
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Max width/height (px, blank = keep):");
                            ui.add(egui::TextEdit::singleline(&mut max_dim).desired_width(90.0));
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui.button("Convert").clicked() {
                                let format = match fmt {
                                    1 => Some(media::ImgFormat::Png),
                                    2 => Some(media::ImgFormat::Jpeg),
                                    3 => Some(media::ImgFormat::Webp),
                                    4 => Some(media::ImgFormat::Bmp),
                                    _ => None,
                                };
                                let opts = media::BatchOpts {
                                    max_dim: max_dim.trim().parse::<u32>().ok().filter(|v| *v > 0),
                                    format,
                                    quality: 88,
                                };
                                let tx = self.tx.clone();
                                self.op_label = Some("Converting images…".into());
                                let paths = paths.clone();
                                std::thread::spawn(move || {
                                    let results = media::batch_convert(&paths, &opts, &|_, _| {});
                                    let ok: Vec<PathBuf> = results.iter().filter_map(|r| r.clone().ok()).collect();
                                    let failed = results.len() - ok.len();
                                    let _ = tx.send(Msg::OpDone {
                                        label: format!("Converted {} image(s){}", ok.len(), if failed > 0 { format!(", {failed} failed") } else { String::new() }),
                                        error: if ok.is_empty() { Some("no images converted".into()) } else { None },
                                        undo: if ok.is_empty() { None } else { Some(Undo::Created { paths: ok }) },
                                        refresh: true, clear_cut: None,
                                    });
                                });
                                close = true;
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::BatchImage { paths, fmt, max_dim };
                }
            }
            Dialog::Split { path, mut size_mb } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Split file into parts")
                    .collapsible(false).resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(500.0);
                        ui.set_max_width(560.0);
                        ui.label(format!("Split {} into .part001, .part002, … plus a manifest with SHA256 for safe joining.", file_name_of(&path)));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label("Part size (MB):");
                            ui.add(egui::TextEdit::singleline(&mut size_mb).desired_width(90.0));
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui.button("Split").clicked() {
                                let mb: u64 = size_mb.trim().parse().unwrap_or(100).max(1);
                                let tx = self.tx.clone();
                                self.op_label = Some("Splitting file…".into());
                                let path = path.clone();
                                std::thread::spawn(move || {
                                    let r = tools::split_file(&path, mb * 1024 * 1024);
                                    let _ = tx.send(Msg::OpDone {
                                        label: match &r { Ok(parts) => format!("Split into {} part(s)", parts.len()), Err(_) => "Split failed".into() },
                                        error: r.err(), undo: None, refresh: true, clear_cut: None,
                                    });
                                });
                                close = true;
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::Split { path, size_mb };
                }
            }
            Dialog::SecureDelete { paths } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Secure delete")
                    .collapsible(false).resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(460.0);
                        ui.label(egui::RichText::new(format!("Overwrite and permanently delete {} item(s)?", paths.len())).size(15.0).strong());
                        ui.add_space(6.0);
                        ui.label("Files are overwritten with zeros and random bytes, then deleted. This cannot be undone. Note: on SSDs, wear-leveling means old data blocks may still exist inside the drive — for full certainty use drive encryption.");
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new(egui::RichText::new("Secure delete").color(pal.danger))).clicked() {
                                let tx = self.tx.clone();
                                self.op_label = Some("Securely deleting…".into());
                                let paths = paths.clone();
                                std::thread::spawn(move || {
                                    let mut errors = Vec::new();
                                    for p in &paths {
                                        match tools::secure_delete(p) {
                                            Ok(()) => {
                                                if let Some(info) = trash_info_for(p) {
                                                    let _ = fs::remove_file(info);
                                                }
                                            }
                                            Err(e) => errors.push(e),
                                        }
                                    }
                                    let _ = tx.send(Msg::OpDone {
                                        label: format!("Securely deleted {} item(s)", paths.len() - errors.len()),
                                        error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
                                        undo: None, refresh: true, clear_cut: None,
                                    });
                                });
                                close = true;
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::SecureDelete { paths };
                }
            }
            Dialog::OpenWith { path, apps } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Open with")
                    .collapsible(false)
                    .resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(190.0, 160.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(340.0);
                        ui.label(egui::RichText::new(truncate_to(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 44)).color(pal.muted).size(12.5));
                        ui.add_space(6.0);
                        if apps.is_empty() {
                            ui.label(egui::RichText::new("No app found for this file type.").color(pal.muted));
                        }
                        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                            for (name, exec) in &apps {
                                if ui.add_sized([340.0, 34.0], egui::Button::new(name)).clicked() {
                                    launch_exec(exec, &path);
                                    close = true;
                                }
                            }
                        });
                        ui.add_space(8.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_sized([96.0, 34.0], egui::Button::new("Cancel")).clicked() {
                                close = true;
                            }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::OpenWith { path, apps };
                }
            }
            Dialog::UndoHistory => {
                let mut open = true;
                let mut close = false;
                let mut do_undo = false;
                let mut do_redo = false;
                egui::Window::new("Undo history")
                    .collapsible(false).resizable(true)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(460.0);
                        if self.undo_stack.is_empty() && self.redo_stack.is_empty() {
                            ui.label("Nothing yet. Rename, move, trash or create something and it will appear here.");
                        }
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            for (i, u) in self.undo_stack.iter().enumerate() {
                                let latest = i + 1 == self.undo_stack.len();
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(if latest { "●" } else { "○" }).color(pal.accent));
                                    ui.label(egui::RichText::new(undo_label(u)).size(13.5).color(if latest { pal.text } else { pal.muted }));
                                });
                            }
                            for u in self.redo_stack.iter().rev() {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("↷").color(pal.faint));
                                    ui.label(egui::RichText::new(format!("{} (undone)", undo_label(u))).size(13.5).color(pal.faint));
                                });
                            }
                        });
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.add_enabled(!self.undo_stack.is_empty(), egui::Button::new("Undo")).clicked() { do_undo = true; }
                            if ui.add_enabled(!self.redo_stack.is_empty(), egui::Button::new("Redo")).clicked() { do_redo = true; }
                            if ui.button("Close").clicked() { close = true; }
                        });
                    });
                if do_undo { self.do_undo(); }
                if do_redo { self.do_redo(); }
                if open && !close {
                    self.dialog = Dialog::UndoHistory;
                }
            }
            Dialog::Compress { paths, dest_dir, mut name, mut format, mut level,
                               mut password, mut confirm, mut show_password,
                               mut split, mut split_mb } => {
                let mut open = true;
                let mut close = false;
                let fmt = archive::CompressFormat::from_index(format)
                    .unwrap_or(archive::CompressFormat::Zip);
                egui::Window::new("Compress")
                    .collapsible(false).resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(240.0, 260.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_min_width(460.0);
                        ui.label(egui::RichText::new(format!(
                            "{} item(s) into {}", paths.len(), dest_dir.display()
                        )).size(12.5).color(pal.muted));
                        ui.add_space(8.0);
                        // Name + live extension
                        ui.horizontal(|ui| {
                            ui.label("Name:");
                            let edit_id = egui::Id::new("compress_name_edit");
                            let resp = ui.add_sized([320.0, 32.0],
                                egui::TextEdit::singleline(&mut name).id(edit_id)
                                    .vertical_align(egui::Align::Center));
                            dialog_focus_select(ctx, &resp, edit_id, 0, name.chars().count());
                            ui.label(egui::RichText::new(fmt.extension()).color(pal.muted));
                        });
                        ui.add_space(6.0);
                        // Format dropdown (real formats only)
                        ui.horizontal(|ui| {
                            ui.label("Format:");
                            egui::ComboBox::from_id_salt("compress_format")
                                .selected_text(fmt.label())
                                .width(140.0)
                                .show_ui(ui, |ui| {
                                    for f in archive::CompressFormat::ALL {
                                        if ui.selectable_label(format == f.index(), f.label()).clicked() {
                                            format = f.index();
                                        }
                                    }
                                    if archive::rar_tool_installed() {
                                        // RAR compression is proprietary:
                                        // extract-only, shown disabled.
                                        ui.add_enabled(false, egui::Button::new(
                                            "RAR — extract only (proprietary)"));
                                    }
                                });
                        });
                        ui.add_space(6.0);
                        // Level
                        let level_label = match level {
                            0 => if matches!(fmt, archive::CompressFormat::Zip | archive::CompressFormat::SevenZip) {
                                "0 — Store (no compression, fastest)"
                            } else { "0 — Fastest" },
                            1 => "1 — Fast",
                            6 => "6 — Normal",
                            9 => "9 — Maximum (slow)",
                            _ => "",
                        };
                        ui.horizontal(|ui| {
                            ui.label("Level:");
                            let mut lvl = level as i32;
                            ui.spacing_mut().slider_width = 190.0;
                            let slider = egui::Slider::new(&mut lvl, 0..=9)
                                .show_value(false);
                            if ui.add_enabled(fmt != archive::CompressFormat::Tar, slider).changed() {
                                level = lvl.clamp(0, 9) as u8;
                            }
                            ui.label(if fmt == archive::CompressFormat::Tar {
                                "TAR does not compress".to_string()
                            } else if level_label.is_empty() {
                                format!("{level}")
                            } else {
                                level_label.to_string()
                            });
                        });
                        ui.add_space(6.0);
                        // Password
                        let pw_supported = fmt.supports_password();
                        ui.horizontal(|ui| {
                            ui.label("Password:");
                            ui.add_enabled(pw_supported, egui::TextEdit::singleline(&mut password)
                                .password(!show_password)
                                .hint_text(if pw_supported { "optional" } else { "not supported for this format" })
                                .desired_width(220.0));
                            ui.add_enabled(pw_supported,
                                egui::Checkbox::new(&mut show_password, "Show"));
                        });
                        if pw_supported && !password.is_empty() {
                            ui.horizontal(|ui| {
                                ui.label("Confirm:  ");
                                ui.add(egui::TextEdit::singleline(&mut confirm)
                                    .password(!show_password)
                                    .hint_text("repeat password")
                                    .desired_width(220.0));
                            });
                        }
                        ui.add_space(6.0);
                        // Split
                        let split_supported = fmt.supports_split();
                        ui.horizontal(|ui| {
                            ui.add_enabled(split_supported,
                                egui::Checkbox::new(&mut split, "Split into parts of"));
                            ui.add_enabled(split_supported && split,
                                egui::TextEdit::singleline(&mut split_mb).desired_width(70.0));
                            ui.label(if split_supported { "MB" } else { "MB (not supported for this format)" });
                        });
                        ui.add_space(8.0);
                        // Warnings / validation
                        ui.label(egui::RichText::new(fmt.warning()).size(12.5).color(pal.muted));
                        let opts_preview = archive::CompressOptions {
                            format: fmt,
                            level,
                            password: if pw_supported && !password.is_empty() {
                                Some(password.clone())
                            } else { None },
                            split_mb: if split_supported && split {
                                split_mb.trim().parse::<u64>().ok().filter(|v| *v > 0)
                            } else { None },
                        };
                        let mut error: Option<String> = None;
                        let clean_name = strip_archive_ext(name.trim()).trim().to_string();
                        if clean_name.is_empty() || clean_name.contains('/') {
                            error = Some("Give the archive a valid name (no /).".into());
                        } else if pw_supported && !password.is_empty() && password != confirm {
                            error = Some("Passwords do not match.".into());
                        } else if split_supported && split && opts_preview.split_mb.is_none() {
                            error = Some("Split size must be a whole number of MB, at least 1.".into());
                        } else if let Some(hint) = fmt.missing_tool_hint(&opts_preview) {
                            error = Some(hint);
                        }
                        if pw_supported && !password.is_empty() {
                            ui.label(egui::RichText::new(
                                "Note: 7-Zip receives the password as a command argument, so other users on this computer could see it in the process list while compressing. Forgotten passwords cannot be recovered."
                            ).size(12.5).color(pal.muted));
                        }
                        if error.is_none() {
                            let dest = unique_archive_dest(&dest_dir, &clean_name, fmt, split && split_supported);
                            let wanted = dest_dir.join(format!("{clean_name}{}", fmt.extension()));
                            if dest != wanted {
                                ui.label(egui::RichText::new(format!(
                                    "{} already exists — will create {} instead (nothing is overwritten).",
                                    file_name_of(&wanted), file_name_of(&dest)
                                )).size(12.5).color(pal.muted));
                            }
                        }
                        if let Some(e) = &error {
                            ui.label(egui::RichText::new(e).size(13.0).color(pal.danger));
                        }
                        ui.add_space(12.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let create = ui.add_enabled(error.is_none(),
                                egui::Button::new(egui::RichText::new("Create").color(pal.on_accent))
                                    .fill(pal.accent));
                            if create.clicked() {
                                let opts = opts_preview.clone();
                                let paths = paths.clone();
                                let dest_dir = dest_dir.clone();
                                close = true;
                                // start_compress needs &mut self; dialog
                                // state is already taken out, so this is safe.
                                self.start_compress(paths, dest_dir, &clean_name, opts);
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::Compress {
                        paths, dest_dir, name, format, level, password, confirm,
                        show_password, split, split_mb,
                    };
                }
            }
            Dialog::ConnectServer { mut text } => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Connect to Server")
                    .collapsible(false).resizable(false).movable(true).auto_sized().max_height(175.0).min_height(175.0)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 85.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.set_width(380.0);
                        ui.label(egui::RichText::new("Server address").color(pal.muted).size(12.5));
                        let edit_id = egui::Id::new("connect_edit");
                        let resp = ui.add_sized([380.0, 34.0],
                            egui::TextEdit::singleline(&mut text).id(edit_id)
                                .hint_text("smb://server/share")
                                .vertical_align(egui::Align::Center));
                        dialog_focus_select(ctx, &resp, edit_id, text.chars().count(), text.chars().count());
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("smb://  sftp://  ftp://  dav://")
                            .color(pal.faint).size(12.0));
                        ui.add_space(8.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let go = ui.add(egui::Button::new(
                                egui::RichText::new("Connect").color(pal.on_accent)).fill(pal.accent)).clicked()
                                || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                            if go {
                                match server_uri(&text) {
                                    Some(uri) => {
                                        let tx = self.tx.clone();
                                        self.toast(format!("Connecting to {}\u{2026}", redact_uri_password(&uri)), ToastKind::Info);
                                        std::thread::spawn(move || {
                                            // gio mount may prompt via GVfs agent;
                                            // never block the UI thread on it.
                                            let out = Command::new("gio").arg("mount").arg(&uri)
                                                .stdin(Stdio::null()).output();
                                            match out {
                                                Ok(o) if o.status.success() => {
                                                    let _ = tx.send(Msg::Toast {
                                                        label: format!("Connected to {}", redact_uri_password(&uri)), error: false });
                                                    let _ = tx.send(Msg::NavigateTo(gvfs_dir()));
                                                }
                                                Ok(o) => {
                                                    let err = String::from_utf8_lossy(&o.stderr);
                                                    // gio's stderr can echo the URI,
                                                    // password included: redact it.
                                                    let msg = redact_uri_password(err.lines().next().unwrap_or("mount failed"));
                                                    let _ = tx.send(Msg::Toast {
                                                        label: format!("Could not connect: {msg}"), error: true });
                                                }
                                                Err(e) => {
                                                    let _ = tx.send(Msg::Toast {
                                                        label: format!("gio not available: {e}"), error: true });
                                                }
                                            }
                                        });
                                        close = true;
                                    }
                                    None => self.toast(
                                        "Use smb://, sftp://, ftp:// or dav:// plus a server",
                                        ToastKind::Error),
                                }
                            }
                            if ui.button("Cancel").clicked() { close = true; }
                        });
                    });
                if open && !close {
                    self.dialog = Dialog::ConnectServer { text };
                }
            }
            Dialog::Help => {
                let mut open = true;
                let mut close = false;
                egui::Window::new("Keyboard shortcuts")
                    .collapsible(false)
                    .resizable(false)
                    .movable(true)
                    .default_pos(ctx.screen_rect().center() - egui::vec2(210.0, 150.0))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        let rows = [
                            ("Ctrl+L", "Edit path (breadcrumbs ↔ path bar)"),
                            ("Ctrl+F", "Instant search (home index) · Enter = search now"),
                            ("Ctrl+T / Ctrl+W", "New tab / close tab"),
                            ("Ctrl+Tab", "Next tab"),
                            ("Ctrl+Shift+T", "Reopen closed tab"),
                            ("Ctrl+P", "Command palette"),
                            ("Ctrl+Shift+V", "Toggle preview pane"),
                            ("Space", "Toggle Preview drawer"),
                            ("F3 / Ctrl+Shift+D", "Dual pane on/off"),
                            ("F6 / Tab", "Switch active pane"),
                            ("Ctrl+Shift+C / M", "Copy / move to other pane"),
                            ("Ctrl+Y", "Redo"),
                            ("Ctrl+H", "Show / hide hidden files"),
                            ("Ctrl+Shift+H", "Undo history panel"),
                            ("Ctrl+`", "Open terminal here"),
                            ("Ctrl+Shift+O", "Open in VS Code"),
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
OPTIONS:\n    -h, --help            Show this help\n    -V, --version         Show version\n    --benchmark [DIR]     Speed test: scan 20k + copy 10k small + search index/query (plus scan DIR if given), exit\n    --grid                Start in grid view\n    --light               Start with the light theme\n    --compact             Start with compact rows\n    --no-preview          Start with the preview pane hidden\n    --screenshot <FILE>   Render once, save a PPM screenshot to FILE, exit\n\n\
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
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let mut start = home_dir();
    let mut explicit_path = false;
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
            "--grid" => { settings.grid = true; settings.view_forced = true; }
            "--light" => settings.dark = false,
            "--dark" => settings.dark = true,
            "--compact" => { settings.compact = true; settings.view_forced = true; }
            "--no-preview" => settings.preview = false,
            "--screenshot" => {
                if let Some(p) = args.get(i + 1) {
                    screenshot = Some(expand_tilde(p));
                    i += 1;
                }
            }
            "--benchmark" => {
                let has_dir = args.get(i + 1).map(|s| !s.starts_with('-')).unwrap_or(false);
                if !has_dir {
                    println!("{}", run_benchmark());
                    return Ok(());
                }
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
                        println!("{}", run_benchmark());
                    }
                    Err(e) => {
                        eprintln!("benchmark failed: {e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            other => {
                explicit_path = true;
                // Desktop entry passes %U: accept file:// URIs.
                let decoded;
                let other = if let Some(rest) = other.strip_prefix("file://") {
                    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
                    decoded = percent_decode(rest);
                    decoded.as_str()
                } else { other };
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

    // Single instance (screenshot mode bypasses: proof runs are separate).
    let _instance_lock = if screenshot.is_none() {
        match single_instance(&start) {
            Instance::Primary(lock) => lock,
            Instance::Secondary => return Ok(()),
        }
    } else {
        None
    };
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
            // theme_applied_dark stays None so first update() sends
            // SetTheme (dark title bar) to the window manager.
            if !explicit_path {
                app.restore_session();
            }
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

    #[test]
    fn grid_compact_shrinks_everything_inside_cell() {
        for compact in [false, true] {
            let m = grid_metrics(compact);
            let inner_h = m.cell_h - 6.0;
            let inner_w = m.cell_w - 6.0;
            assert!(m.icon_cy - m.badge / 2.0 >= 2.0, "{m:?}");
            assert!(m.icon_cy + m.badge / 2.0 < m.name_y - 4.0, "{m:?}");
            assert!(m.thumb_h <= m.badge + 6.0, "{m:?}");
            assert!(m.size_y + m.size_font / 2.0 <= inner_h - 2.0, "{m:?}");
            assert!(m.name_y + m.name_font / 2.0 < m.size_y - 2.0, "{m:?}");
            assert!((m.name_chars as f32) * m.name_font * 0.52 <= inner_w - 4.0, "{m:?}");
        }
        let (c, n) = (grid_metrics(true), grid_metrics(false));
        assert!(c.cell_w < n.cell_w && c.cell_h < n.cell_h);
        assert!(c.badge < n.badge && c.name_font < n.name_font && c.size_font < n.size_font);
    }

    #[test]
    fn grid_name_wraps_two_lines() {
        assert_eq!(wrap_grid_name("Form.pdf", 13), ("Form.pdf".into(), None));
        let (a, b) = wrap_grid_name("CT216_Communication_Systems.pdf", 13);
        assert_eq!(a, "CT216_Communi");
        assert!(b.unwrap().chars().count() <= 13);
        let (a, b) = wrap_grid_name("abcdefghijklmnopqrstuvwxyz", 13);
        assert_eq!(a.chars().count(), 13);
        assert_eq!(b.unwrap(), "nopqrstuvwxyz");
    }

    #[test]
    fn kind_names_are_plain() {
        assert_eq!(kind_of(Path::new("/x/a.pdf"), false), "PDF document");
        assert_eq!(kind_of(Path::new("/x/a.tar.gz"), false), "Archive");
        assert_eq!(kind_of(Path::new("/x/a.deb"), false), "Package");
        assert_eq!(kind_of(Path::new("/x/dir"), true), "Folder");
    }

    #[test]
    fn stem_selection_len() {
        assert_eq!(stem_len("report.pdf"), 6);
        assert_eq!(stem_len("archive.tar.gz"), 11);
        assert_eq!(stem_len(".hidden"), 7);
        assert_eq!(stem_len("noext"), 5);
    }
    #[test]
    fn tab_width_equal_and_capped() {
        assert_eq!(tab_width(1240.0, 1), 208.0);
        assert_eq!(tab_width(1240.0, 3), 208.0);
        let w = tab_width(700.0, 5);
        assert!((72.0..=208.0).contains(&w));
        assert_eq!(tab_width(400.0, 10), 72.0);
    }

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
            parent_text: "/tmp".to_string(),
            path,
            is_dir,
            is_symlink: false,
            size,
            modified: None,
        }
    }

    /// Regression (2.1.0 copy-paste collapse): while a paste runs, the
    /// toolbar must not grow frame by frame, and corrupted persisted
    /// panel state must be clamped back. Simulates 90 progress frames.
    #[test]
    fn toolbar_panel_never_grows_during_paste_progress() {
        let ctx = egui::Context::default();
        // Phase 1: reproduce the 2.1.0 bug with the old structure
        // (full-height row + allocated progress bar below it).
        let mut buggy_central_h = 0.0f32;
        for frame in 0..60 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1240.0, 800.0),
                )),
                time: Some(frame as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::TopBottomPanel::top("toolbar2")
                    .frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(12.0, 8.0)))
                    .show(ctx, |ui| {
                        ui.horizontal_centered(|ui| {
                            ui.label("Home > Downloads");
                        });
                        ui.add_space(4.0);
                        let _ = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 3.0),
                            egui::Sense::hover(),
                        );
                    });
                egui::CentralPanel::default().show(ctx, |ui| {
                    buggy_central_h = ui.available_height();
                });
            });
        }
        assert!(
            buggy_central_h < 400.0,
            "old structure should reproduce the collapse, central {buggy_central_h}"
        );
        // Phase 2: fixed structure must recover even from that
        // corrupted persisted panel state, and never grow again.
        for frame in 0..90 {
            let mut central_h = 0.0f32;
            let mut sidebar_w = 0.0f32;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1240.0, 800.0),
                )),
                time: Some(frame as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                fixed_height_panel(true, "tabs2", TAB_BAR_H).show(ctx, |ui| {
                    ui.label("Downloads");
                });
                fixed_height_panel(true, "toolbar2", TOOLBAR_H)
                    .frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(12.0, 8.0)))
                    .show(ctx, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), TOOLBAR_ROW_H),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label("Home > Downloads");
                            },
                        );
                        // Paint-only progress bar, as in the real toolbar.
                        let full = ui.max_rect();
                        let rect = egui::Rect::from_min_max(
                            egui::pos2(full.left() - 12.0, full.bottom() + 5.0),
                            egui::pos2(full.right() + 12.0, full.bottom() + 8.0),
                        );
                        ui.painter().rect_filled(rect, 1.5, egui::Color32::GREEN);
                    });
                fixed_height_panel(false, "status2", STATUS_BAR_H).show(ctx, |ui| {
                    ui.label("10 items");
                });
                let resp = egui::SidePanel::left("sidebar")
                    .resizable(false)
                    .exact_width(SIDEBAR_W)
                    .show(ctx, |ui| {
                        ui.label("PLACES");
                    });
                sidebar_w = resp.response.rect.width();
                egui::CentralPanel::default().show(ctx, |ui| {
                    central_h = ui.available_height();
                    ui.label("files");
                });
            });
            assert_eq!(sidebar_w, SIDEBAR_W, "frame {frame}: sidebar collapsed");
            assert!(
                central_h > 600.0,
                "frame {frame}: central pane eaten, height {central_h}"
            );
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
    fn natural_sort_file2_before_file10() {
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("file2", "file10"), Less);
        assert_eq!(natural_cmp("file10", "file2"), Greater);
        assert_eq!(natural_cmp("a01b2", "a1b10"), Less);
        assert_eq!(natural_cmp("same", "same"), Equal);
        let mut v = vec![entry("file10.txt", false, 1), entry("file2.txt", false, 1),
                         entry("file1.txt", false, 1)];
        sort_entries(&mut v, SortKey::Name, true, false);
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
                   ["file1.txt", "file2.txt", "file10.txt"]);
    }

    #[test]
    fn toolbar_search_centred() {
        for w in [1100.0f32, 1216.0, 1600.0] {
            let (search_w, address_w) = toolbar_layout(w);
            assert_eq!(search_w, 340.0);
            // nav 156 + address + spacing 4 + half search == toolbar centre
            let centre = 114.0 + address_w + 4.0 + search_w / 2.0;
            assert!((centre - w / 2.0).abs() <= 1.0, "w={w} centre={centre}");
        }
        let (sw, aw) = toolbar_layout(760.0);
        assert!(sw >= 168.0 && aw >= 160.0);
    }

    #[test]
    fn palette_is_grey_with_wcag_text() {
        fn lum(c: egui::Color32) -> f64 {
            let f = |v: u8| { let v = v as f64 / 255.0;
                if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) } };
            0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
        }
        fn contrast(a: egui::Color32, b: egui::Color32) -> f64 {
            let (x, y) = (lum(a), lum(b));
            (x.max(y) + 0.05) / (x.min(y) + 0.05)
        }
        for dark in [true, false] {
            let p = palette(dark);
            for c in [p.bg, p.panel, p.sidebar, p.surface, p.surface2, p.border,
                      p.text, p.muted, p.faint, p.accent, p.hover, p.selected] {
                let (mx, mn) = (c.r().max(c.g()).max(c.b()), c.r().min(c.g()).min(c.b()));
                assert!(mx - mn <= 8, "not grey: {c:?} dark={dark}");
            }
            for bg in [p.bg, p.panel, p.sidebar, p.surface, p.selected] {
                assert!(contrast(p.text, bg) >= 4.5, "text contrast dark={dark}");
                assert!(contrast(p.muted, bg) >= 4.5, "muted contrast dark={dark} bg={bg:?}");
            }
            assert!(contrast(p.on_accent, p.accent) >= 4.5);
        }
        assert!(palette(true).bg.r() <= 0x18, "dark layered grey, not flat black");
        // Layer separation both themes (3.0.2 colour plan).
        for dark in [true, false] {
            let p = palette(dark);
            let layers = [p.sidebar.r(), p.bg.r(), p.panel.r(), p.surface.r()];
            for w in layers.windows(2) {
                assert!((w[0] as i32 - w[1] as i32).abs() >= 4, "layers too close dark={dark} {layers:?}");
            }
            assert!(contrast(p.faint, p.surface) >= 4.5, "faint contrast dark={dark}");
            assert!(contrast(p.faint, p.sidebar) >= 4.5, "faint/sidebar dark={dark}");
        }
    }

    #[test]
    fn server_uri_schemes() {
        assert_eq!(server_uri("smb://nas/share").as_deref(), Some("smb://nas/share"));
        assert_eq!(server_uri("sftp://host").as_deref(), Some("sftp://host"));
        assert_eq!(server_uri("dav://host/dav").as_deref(), Some("dav://host/dav"));
        assert_eq!(server_uri("nas/share").as_deref(), Some("smb://nas/share"));
        assert_eq!(server_uri("http://x"), None);
        assert_eq!(server_uri("smb://"), None);
        assert_eq!(server_uri("  "), None);
    }

    #[test]
    fn single_instance_lock_excludes_second() {
        let path = std::env::temp_dir().join(format!("astro-lock-test-{}.lock", std::process::id()));
        let _ = fs::remove_file(&path);
        let first = match try_lock(&path) {
            LockOutcome::Acquired(f) => f,
            _ => panic!("first lock must be acquired"),
        };
        assert!(matches!(try_lock(&path), LockOutcome::Held),
            "second lock is Held, distinct from a locking failure");
        drop(first);
        assert!(matches!(try_lock(&path), LockOutcome::Acquired(_)),
            "lock frees on drop");
        let _ = fs::remove_file(&path);
        // A symlink at the lock path is refused (O_NOFOLLOW), and the
        // link target is never created/touched.
        let dir = tmpdir("locklink");
        let target = dir.join("target");
        let link = dir.join("link.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(try_lock(&link), LockOutcome::Failed));
        assert!(target.symlink_metadata().is_err(), "symlink target untouched");
        // Missing parent dir is a failure, not "held by someone else".
        assert!(matches!(try_lock(&dir.join("nope/x.lock")), LockOutcome::Failed));
        let _ = fs::remove_dir_all(&dir);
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
        for (f,c) in [("a.zip",Cat::Archive),("a.deb",Cat::Package),("a.iso",Cat::Disk),("a.ttf",Cat::Font),("a.txt",Cat::Text),("a.docx",Cat::Doc),("a.xlsx",Cat::Sheet),("a.pptx",Cat::Slides),("a.rs",Cat::Code),("a.exe",Cat::Exec),("a.mp3",Cat::Audio),("a.mp4",Cat::Video),("a.unknownext",Cat::File)] {
            assert_eq!(category_of(Path::new(f), false, false), c, "{f}");
        }
        assert!(is_image_ext("jpg"));
        assert!(is_image_ext("svg"));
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
    fn file_shortcuts_work_unless_text_field_focused() {
        use egui::Key;
        // Ctrl+key form
        assert_eq!(file_shortcut(true,false,Some(Key::C),false,false,false,false), Some(FileShortcut::Copy));
        assert_eq!(file_shortcut(true,false,Some(Key::X),false,false,false,false), Some(FileShortcut::Cut));
        assert_eq!(file_shortcut(true,false,Some(Key::V),false,false,false,false), Some(FileShortcut::Paste));
        assert_eq!(file_shortcut(true,false,Some(Key::A),false,false,false,false), Some(FileShortcut::SelectAll));
        // egui Copy/Cut/Paste event form (no key press delivered)
        assert_eq!(file_shortcut(true,false,None,true,false,false,false), Some(FileShortcut::Copy));
        assert_eq!(file_shortcut(true,false,None,false,true,false,false), Some(FileShortcut::Cut));
        assert_eq!(file_shortcut(true,false,None,false,false,true,false), Some(FileShortcut::Paste));
        // Text field owns keyboard: shortcuts stay text editing
        assert_eq!(file_shortcut(true,false,Some(Key::V),false,false,true,true), None);
        assert_eq!(file_shortcut(true,false,Some(Key::A),false,false,false,true), None);
        // Shift variants are other commands (copy-to-pane / preview)
        assert_eq!(file_shortcut(true,true,Some(Key::C),false,false,false,false), None);
        assert_eq!(file_shortcut(true,true,Some(Key::V),false,false,false,false), None);
        // No ctrl, no shortcut
        assert_eq!(file_shortcut(false,false,Some(Key::C),false,false,false,false), None);
        assert_eq!(fmt_eta(Some(12.0)), "12s left");
        assert_eq!(fmt_eta(Some(125.0)), "2m 05s left");
        assert_eq!(fmt_eta(None), "Calculating…");
    }

    #[test]
    fn parse_copied_files_gnome_and_uri_list() {
        let dir = std::env::temp_dir();
        let uri = format!("file://{}", dir.display());
        assert_eq!(
            parse_copied_files(&format!("copy\n{uri}\n")),
            Some((vec![dir.clone()], false))
        );
        assert_eq!(
            parse_copied_files(&format!("cut\n{uri}\n")),
            Some((vec![dir.clone()], true))
        );
        assert_eq!(
            parse_copied_files(&format!("{uri}\r\n")),
            Some((vec![dir], false))
        );
        assert_eq!(parse_copied_files("hello"), None);
        assert_eq!(parse_copied_files("copy\nfile:///nonexistent-astro-xyz\n"), None);
    }

    /// Real X11 round-trip: publish must serve TEXT (else egui-winit
    /// swallows Ctrl+V) and the gnome target (Nemo). Needs DISPLAY;
    /// run under xvfb-run. Skips silently without one.
    #[test]
    fn x11_clipboard_serves_text_and_gnome() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let dir = std::env::temp_dir();
        assert!(publish_files_to_system_clipboard(&[dir.clone()], false));
        let text = clipboard_x11::read("UTF8_STRING").expect("text target served");
        assert!(text.contains(&dir.display().to_string()), "text={text:?}");
        let gnome = clipboard_x11::read("x-special/gnome-copied-files").expect("gnome target");
        assert!(gnome.starts_with("copy\nfile://"), "gnome={gnome:?}");
        assert_eq!(read_files_from_system_clipboard(), Some((vec![dir], false)));
    }

    #[test]
    fn settings_roundtrip_parse() {
        // Parse logic exercised via a temp config dir override is not
        // available; just verify defaults are sane.
        let s = Settings::default();
        assert!(s.dark && s.preview && s.folders_first);
        // 2.4.2: hash-verify must stay OFF by default (blocked popup).
        assert!(!s.verify_copy);
    }
    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("astro-main-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unique_dest_and_create_new_see_broken_symlinks() {
        let base = tmpdir("unique");
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("a.txt")).unwrap();
        assert_eq!(unique_dest(&base, "a.txt"), base.join("a (copy).txt"));
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("a (copy).txt")).unwrap();
        assert_eq!(unique_dest(&base, "a.txt"), base.join("a (copy 2).txt"));
        assert!(create_new_file(&base.join("a.txt")).is_err(), "broken symlink blocks create");
        assert_eq!(fs::read_link(base.join("a.txt")).unwrap(), base.join("nowhere"));
        create_new_file(&base.join("new.txt")).unwrap();
        fs::write(base.join("new.txt"), b"keep").unwrap();
        assert!(create_new_file(&base.join("new.txt")).is_err());
        assert_eq!(fs::read(base.join("new.txt")).unwrap(), b"keep", "never truncated");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn move_path_refuses_existing_and_non_exdev_failure() {
        let base = tmpdir("movepath");
        let src = base.join("src.txt"); fs::write(&src, b"new").unwrap();
        let dst = base.join("dst.txt"); fs::write(&dst, b"old").unwrap();
        assert!(move_path(&src, &dst).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("broken.txt")).unwrap();
        assert!(move_path(&src, &base.join("broken.txt")).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        // Non-EXDEV rename failure (parent is a file): no copy fallback,
        // source untouched, nothing created.
        let blocker = base.join("blocker"); fs::write(&blocker, b"x").unwrap();
        assert!(move_path(&src, &blocker.join("child.txt")).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        // Special file copy fallback refuses instead of opening the fifo.
        let fifo = base.join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        assert!(copy_recursive(&fifo, &base.join("pipe-copy")).is_err());
        assert!(!base.join("pipe-copy").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn settle_backups_per_item_restore_and_keep_partial() {
        let base = tmpdir("settle");
        // Item 1 succeeded: backup deleted, new dst kept.
        let b1 = base.join(".a.txt.astro-backup"); fs::write(&b1, b"old-a").unwrap();
        let d1 = base.join("a.txt"); fs::write(&d1, b"new-a").unwrap();
        // Item 2 failed with a partial new dst: original restored,
        // partial kept aside, not deleted.
        let b2 = base.join(".b.txt.astro-backup"); fs::write(&b2, b"old-b").unwrap();
        let d2 = base.join("b.txt"); fs::write(&d2, b"partial-b").unwrap();
        // Item 3 cancelled before landing: backup restored to empty dst.
        let b3 = base.join(".c.txt.astro-backup"); fs::write(&b3, b"old-c").unwrap();
        let d3 = base.join("c.txt");
        let errors = settle_backups(vec![(b1.clone(), d1.clone(), true), (b2, d2.clone(), false), (b3, d3.clone(), false)]);
        assert_eq!(fs::read(&d1).unwrap(), b"new-a");
        assert!(!b1.exists());
        assert_eq!(fs::read(&d2).unwrap(), b"old-b", "failed item's original restored");
        assert_eq!(fs::read(base.join(".b.txt.astro-incomplete")).unwrap(), b"partial-b");
        assert_eq!(fs::read(&d3).unwrap(), b"old-c");
        assert!(errors.iter().any(|e| e.contains("incomplete")), "{errors:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prepare_replace_failure_leaves_dst_untouched() {
        let base = tmpdir("prepare");
        let dst = base.join("a.txt"); fs::write(&dst, b"original").unwrap();
        // dest_dir does not exist -> backup rename must fail cleanly.
        let missing = base.join("no-such-dir");
        assert!(prepare_replace(&missing, &dst, "a.txt").is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"original", "never deleted as fallback");
        let backup = prepare_replace(&base, &dst, "a.txt").unwrap();
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        assert!(!dst.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_rename_and_move_refuse_overwrite() {
        let base = tmpdir("undo");
        let from = base.join("from.txt");
        let to = base.join("to.txt"); fs::write(&to, b"renamed").unwrap();
        // Broken symlink at the undo target blocks it; inverse is None.
        std::os::unix::fs::symlink(base.join("nowhere"), &from).unwrap();
        let (res, inverse) = execute_undo(&Undo::Rename { from: from.clone(), to: to.clone() });
        assert!(res.is_err() && inverse.is_none());
        assert_eq!(fs::read(&to).unwrap(), b"renamed");
        assert_eq!(fs::read_link(&from).unwrap(), base.join("nowhere"));
        fs::remove_file(&from).unwrap();
        let (res, inverse) = execute_undo(&Undo::Rename { from: from.clone(), to: to.clone() });
        assert!(res.is_ok() && inverse.is_some());
        assert_eq!(fs::read(&from).unwrap(), b"renamed");
        // Move undo validates ALL pairs before moving any.
        let cur1 = base.join("cur1.txt"); fs::write(&cur1, b"1").unwrap();
        let cur2 = base.join("cur2.txt"); fs::write(&cur2, b"2").unwrap();
        let orig1 = base.join("orig1.txt");
        let orig2 = base.join("orig2.txt"); fs::write(&orig2, b"occupied").unwrap();
        let (res, inverse) = execute_undo(&Undo::Move {
            pairs: vec![(orig1.clone(), cur1.clone()), (orig2.clone(), cur2.clone())],
        });
        assert!(res.is_err() && inverse.is_none());
        assert!(cur1.exists() && cur2.exists(), "nothing moved when validation fails");
        assert!(!orig1.exists());
        assert_eq!(fs::read(&orig2).unwrap(), b"occupied");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn folder_views_roundtrip_upsert_and_cap() {
        let v1 = FolderView { grid: true, compact: true, sort_key: SortKey::Size, sort_asc: false };
        let v2 = FolderView { grid: false, compact: false, sort_key: SortKey::Name, sort_asc: true };
        let views = vec![(PathBuf::from("/home/u/Pictures"), v1), (PathBuf::from("/home/u/My Docs"), v2)];
        let text = serialize_folder_views(&views);
        assert_eq!(parse_folder_views(&text), views);
        // Garbage lines skipped, later entry for same path wins.
        let text = format!("garbage\n{text}0\t1\tmodified\t1\t/home/u/Pictures\n");
        let parsed = parse_folder_views(&text);
        assert_eq!(parsed.len(), 2);
        let pic = parsed.iter().find(|(p, _)| p == Path::new("/home/u/Pictures")).unwrap();
        assert_eq!(pic.1.sort_key, SortKey::Modified);
        assert!(!pic.1.grid && pic.1.compact);
        // Cap keeps the most recent entries.
        let mut many = Vec::new();
        for i in 0..(FOLDER_VIEWS_CAP + 5) {
            upsert_folder_view(&mut many, PathBuf::from(format!("/f{i}")), v2);
        }
        assert_eq!(many.len(), FOLDER_VIEWS_CAP);
        assert_eq!(many[0].0, PathBuf::from("/f5"));
    }

    #[test]
    fn rubber_band_list_and_grid_geometry() {
        let list = RubberGeom {
            viewport: egui::Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(800.0, 400.0)),
            offset_y: 40.0, grid: false, row_h: 40.0, cell_w: 0.0, cols: 1,
            total_rows: 10, row_map: None,
        };
        // Band covering screen y 100..180 = content y 40..120 = rows 1..2
        // (edge on the row-3 boundary does not select row 3).
        let band = egui::Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(300.0, 180.0));
        assert_eq!(rubber_positions(&list, band, 10), vec![1, 2]);
        assert!(rubber_origin_on_item(&list, egui::pos2(100.0, 120.0), 10));
        // Below the last row (content y > 400) is empty space.
        assert!(!rubber_origin_on_item(&list, egui::pos2(100.0, 100.0 + 400.0 - 40.0 + 5.0), 10));
        // Grouped list: header row 0 maps to nothing.
        let grouped = RubberGeom { offset_y: 0.0, row_map: Some(vec![None, Some(0), Some(1)]), total_rows: 3, ..list.clone() };
        // Band over header row + first item row (screen y 100..180).
        let band = egui::Rect::from_min_max(egui::pos2(0.0, 100.0), egui::pos2(300.0, 180.0));
        assert_eq!(rubber_positions(&grouped, band, 2), vec![0]);
        assert!(!rubber_origin_on_item(&grouped, egui::pos2(100.0, 120.0), 2), "header is empty space");

        let grid = RubberGeom {
            viewport: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 400.0)),
            offset_y: 0.0, grid: true, row_h: 100.0, cell_w: 100.0, cols: 4,
            total_rows: 3, row_map: None,
        };
        // Band over cols 1..2, rows 0..1 of 10 items.
        let band = egui::Rect::from_min_max(egui::pos2(110.0, 10.0), egui::pos2(290.0, 190.0));
        assert_eq!(rubber_positions(&grid, band, 10), vec![1, 2, 5, 6]);
        assert!(rubber_origin_on_item(&grid, egui::pos2(150.0, 50.0), 10));
        assert!(!rubber_origin_on_item(&grid, egui::pos2(97.0, 50.0), 10), "gap starts rubber-band");
        assert!(!rubber_origin_on_item(&grid, egui::pos2(350.0, 250.0), 10), "past last item");
    }

    #[test]
    fn item_label_and_count_format() {
        assert_eq!(item_count_label(0), "0 items");
        assert_eq!(item_count_label(1), "1 item");
        assert_eq!(item_count_label(2), "2 items");
        assert_eq!(format_count(10_000), "10,000");
        assert_eq!(format_count(100_000), "100,000");
        assert_eq!(format_count(999), "999");
    }

    #[test]
    fn capped_push_depth_is_post_cap() {
        let mut stack: Vec<i32> = (0..20).collect();
        // Toast depth after pushing onto a full stack stays 20, not 21.
        assert_eq!(capped_push(&mut stack, 99, 20), 20);
        assert_eq!(stack.len(), 20);
        assert_eq!(stack[0], 1, "oldest dropped");
        assert_eq!(*stack.last().unwrap(), 99);
        let mut small = vec![1];
        assert_eq!(capped_push(&mut small, 2, 20), 2);
    }

    #[test]
    fn validate_name_preserves_spaces() {
        assert_eq!(validate_new_name("  report .pdf "), Ok("  report .pdf "));
        assert_eq!(validate_new_name("a b"), Ok("a b"));
        assert!(validate_new_name("").is_err());
        assert!(validate_new_name("   ").is_err(), "whitespace-only is empty");
        assert!(validate_new_name("a/b").is_err());
        assert!(validate_new_name(".").is_err());
        assert!(validate_new_name("..").is_err());
        assert_eq!(validate_new_name(" .. "), Ok(" .. "), "spaced dots are a real name");
    }

    #[test]
    fn redact_uri_passwords() {
        assert_eq!(redact_uri_password("smb://user:secret@nas/share"),
            "smb://user:\u{2022}\u{2022}\u{2022}@nas/share");
        assert_eq!(redact_uri_password("sftp://nas/share"), "sftp://nas/share");
        assert_eq!(redact_uri_password("smb://user@nas/share"), "smb://user@nas/share");
        assert_eq!(redact_uri_password("failed: ftp://u:p@h:21/x done"),
            "failed: ftp://u:\u{2022}\u{2022}\u{2022}@h:21/x done");
        assert_eq!(redact_uri_password("no uri here"), "no uri here");
    }

    #[test]
    fn absolute_lexical_keeps_symlink_final() {
        assert_eq!(absolute_lexical(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(absolute_lexical(Path::new("/a/./link")), PathBuf::from("/a/link"));
        // A symlink component is never resolved to its target.
        let dir = tmpdir("lexical");
        let target = dir.join("target.txt");
        fs::write(&target, b"x").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(absolute_lexical(&link), link);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trash_info_path_mapping() {
        assert_eq!(
            trash_info_for(Path::new("/home/u/.local/share/Trash/files/a.txt")),
            Some(PathBuf::from("/home/u/.local/share/Trash/info/a.txt.trashinfo")));
        assert_eq!(trash_info_for(Path::new("/home/u/Documents/a.txt")), None);
        assert_eq!(trash_info_for(Path::new("/x/files/a.txt")), None);
    }

    #[test]
    fn manual_trash_symlink_and_failure_cleanup() {
        let dir = tmpdir("manualtrash");
        let files = dir.join("Trash/files");
        let info = dir.join("Trash/info");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        // Symlink: Path= must name the link, not its target.
        let target = dir.join("target.txt");
        fs::write(&target, b"data").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        manual_trash_one(&link, &files, &info, "2026-12-26T00:00:00").unwrap();
        assert!(link.symlink_metadata().is_err(), "link moved");
        assert!(target.exists(), "target untouched");
        assert!(files.join("link.txt").symlink_metadata().unwrap().file_type().is_symlink());
        let info_text = fs::read_to_string(info.join("link.txt.trashinfo")).unwrap();
        assert!(info_text.contains(&format!("Path={}", percent_encode_path(&link))),
            "Path= is the link itself: {info_text}");
        // Move failure (source vanished) leaves no orphan .trashinfo.
        let ghost = dir.join("ghost.txt");
        assert!(manual_trash_one(&ghost, &files, &info, "2026-12-26T00:00:00").is_err());
        assert!(info.join("ghost.txt.trashinfo").symlink_metadata().is_err(),
            "trashinfo removed on move failure");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn breadcrumb_plan_never_clips_last() {
        // Everything fits.
        let plan = plan_breadcrumbs(&[50.0, 50.0, 50.0], 200.0, 10.0, 12.0);
        assert_eq!(plan.indices, vec![0, 1, 2]);
        assert!(!plan.ellipsis && plan.last_max_w.is_none());
        // Middle crumbs drop behind …; last stays whole.
        let plan = plan_breadcrumbs(&[50.0, 80.0, 80.0, 80.0, 60.0], 200.0, 10.0, 12.0);
        assert_eq!(plan.indices, vec![0, 4]);
        assert!(plan.ellipsis && plan.last_max_w.is_none());
        // Trailing crumbs kept when they fit.
        let plan = plan_breadcrumbs(&[40.0, 90.0, 40.0, 40.0], 190.0, 10.0, 12.0);
        assert_eq!(plan.indices, vec![0, 2, 3]);
        assert!(plan.ellipsis);
        // First crumb too wide to keep: … + last.
        let plan = plan_breadcrumbs(&[150.0, 60.0], 100.0, 10.0, 12.0);
        assert_eq!(plan.indices, vec![1]);
        assert!(plan.ellipsis && plan.last_max_w.is_none());
        // Last alone too wide: only then is it ellipsized.
        let plan = plan_breadcrumbs(&[50.0, 300.0], 120.0, 10.0, 12.0);
        assert_eq!(plan.indices, vec![1]);
        assert_eq!(plan.last_max_w, Some(120.0));
        assert_eq!(ellipsize_to_width("abcdefghij", 35.0, |t| t.chars().count() as f32 * 10.0),
            "ab…");
        assert_eq!(ellipsize_to_width("ab", 35.0, |t| t.chars().count() as f32 * 10.0), "ab");
    }

    #[test]
    fn list_columns_shared_offsets() {
        let cols = list_columns(400.0, 96.0, 146.0, 28.0);
        assert_eq!(cols.name_x, 46.0); // 8 + badge 28 + 10, header and row
        assert_eq!(cols.size_right, 486.0);
        assert_eq!(cols.modified_x, 508.0);
        assert_eq!(cols.type_x, 654.0);
        let compact = list_columns(400.0, 96.0, 146.0, 20.0);
        assert_eq!(compact.name_x, 38.0);
    }

    #[test]
    fn row_hover_fainter_than_selection() {
        for dark in [true, false] {
            let pal = palette(dark);
            let hover = row_hover_color(&pal, 1.0);
            let dist = |c: egui::Color32| (c.r() as i32 - pal.bg.r() as i32).abs();
            assert!(dist(hover) < dist(pal.selected),
                "hover must be fainter than selection dark={dark}");
            assert!(dist(hover) > 0, "hover still visible dark={dark}");
        }
        assert_eq!(preview_content_width(268.0), 248.0);
        assert_eq!(preview_content_width(10.0), 0.0);
    }

    #[test]
    fn drop_filter_same_folder_copy_allowed() {
        let dest = PathBuf::from("/home/u/docs");
        let same = dest.join("a.txt");
        let other = PathBuf::from("/home/u/other/b.txt");
        // Ctrl-drag copy within the same folder keeps the path.
        assert_eq!(drop_paths_filter(vec![same.clone()], &dest, true), vec![same.clone()]);
        // Same-folder move is a no-op.
        assert!(drop_paths_filter(vec![same], &dest, false).is_empty());
        assert_eq!(drop_paths_filter(vec![other.clone()], &dest, false), vec![other]);
        // Never drop a folder into itself, copy or move.
        let folder = PathBuf::from("/home/u");
        assert!(drop_paths_filter(vec![folder], &dest, true).is_empty());
    }

    #[test]
    fn name_prefix_search_routing() {
        let q = content_search::ParsedQuery::parse("name:Report");
        assert_eq!(stripped_name_query(&q).as_deref(), Some("report"));
        let q = content_search::ParsedQuery::parse("name:report ext:pdf");
        assert_eq!(stripped_name_query(&q), None, "filters go to content engine");
        let q = content_search::ParsedQuery::parse("name:report content:invoice");
        assert_eq!(stripped_name_query(&q), None);
        let q = content_search::ParsedQuery::parse("report");
        assert_eq!(stripped_name_query(&q), None, "plain query unchanged");
        let q = content_search::ParsedQuery::parse("name:a name:b");
        assert_eq!(stripped_name_query(&q), None, "AND-ed terms go to content engine");
    }

}
