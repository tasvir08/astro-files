//! Astro Files v2.3 (workstream B): SVG / video thumbnails, audio
//! metadata + cover art, and 7z / RAR / ISO archive listing + extraction.
//!
//! Everything here shells out to external tools at runtime and degrades
//! gracefully when they are missing — the same approach `media.rs` uses
//! for PDF previews (`pdftoppm`/`mutool`). No new crate dependencies:
//! only `image` (already in Cargo.toml) to decode the PNGs tools produce.
//!
//! Tools used, in preference order per feature:
//! - SVG:   `rsvg-convert` (librsvg2-bin) → `inkscape` → `magick`/`convert`
//!          (ImageMagick)
//! - Video: `ffmpegthumbnailer` → `ffmpeg`
//! - Audio: `ffprobe` (metadata), `ffmpeg` (embedded cover art)
//! - 7z/RAR/ISO: `7z`/`7zz`/`7za` (p7zip-full) → `bsdtar`
//!          (libarchive-tools; reads 7z, RAR/RAR5 and ISO9660 too)
//!
//! Wiring (main.rs, done by the integrator — this module is self-contained):
//! ```ignore
//! mod media2;
//! // In the thumbnail worker, before/alongside decode_thumbnail():
//! let img = if media2::is_svg_path(&path) {
//!     media2::svg_thumbnail(&path, 160).ok()
//! } else if media2::is_video_path(&path) {
//!     media2::video_thumbnail(&path, 160).ok()
//! } else if media2::is_audio_path(&path) {
//!     media2::audio_cover_thumbnail(&path, 160).ok() // None if no cover
//! } else { None };
//! // Preview pane for audio:
//! if let Ok(info) = media2::audio_info(&path) {
//!     let line = info.summary_line(); // "3:24 · MP3 · 320 kbps · 44.1 kHz stereo"
//! }
//! // Archive browsing for .7z/.rar/.iso (same shape as archive::ArchiveEntry,
//! // field `name` here == `inner` there):
//! if media2::is_ext_archive(&path) {
//!     let entries = media2::list_ext_archive(&path)?;
//!     let n = media2::extract_ext_archive(&path, &dest_dir)?;
//! }
//! ```
//!
//! All functions block while an external tool runs (with a timeout, after
//! which the tool is killed) — call them from a background thread, exactly
//! like the existing thumbnail/PDF workers. The `*_available()` probes are
//! cheap PATH scans; cache their answers instead of calling per frame.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use image::imageops::FilterType;

// ---------------------------------------------------------------------------
// Shared helpers (mirrors of media.rs's private ones — kept local so this
// module needs no changes to media.rs)
// ---------------------------------------------------------------------------

/// Find an executable on `PATH` (no external `which` crate needed).
fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Run a tool with stdin closed and a timeout; on success return its stdout
/// (lossy UTF-8, empty if `capture_stdout` is false). On failure the error
/// carries the tool's trimmed, truncated stderr when available. Both pipes
/// are drained on side threads so a chatty tool cannot deadlock.
fn run_tool(cmd: &mut Command, timeout: Duration, capture_stdout: bool) -> Result<String, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(if capture_stdout { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    // Drain both pipes fully (a chatty tool must not deadlock or eat RAM):
    // stdout is kept up to a cap and truncation is flagged — for archive
    // listings a silently truncated listing could hide unsafe entries, so
    // the caller gets an error instead. Stderr keeps only its tail.
    const STDOUT_CAP: usize = 64 * 1024 * 1024;
    let stdout_thread = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 16384];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() + n <= STDOUT_CAP {
                            buf.extend_from_slice(&chunk[..n]);
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            (buf, truncated)
        })
    });
    let stderr_thread = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut keep: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        keep.extend_from_slice(&chunk[..n]);
                        if keep.len() > 8192 {
                            keep.drain(..keep.len() - 8192);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&keep).into_owned()
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(t) = stdout_thread {
                        let _ = t.join();
                    }
                    if let Some(t) = stderr_thread {
                        let _ = t.join();
                    }
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    let (stdout_bytes, stdout_truncated) = stdout_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = stderr_thread.and_then(|t| t.join().ok()).unwrap_or_default();
    if status.success() && stdout_truncated {
        Err("tool output was too large — stopped for safety".to_string())
    } else if status.success() {
        Ok(stdout)
    } else {
        let detail = stderr.trim();
        // Keep the last lines: tools like ffmpeg put the real error last,
        // after a banner. 300 chars is plenty for a status-bar message.
        let detail: String = {
            let chars: Vec<char> = detail.chars().collect();
            let start = chars.len().saturating_sub(300);
            chars[start..].iter().collect()
        };
        if detail.is_empty() {
            Err(format!("exited with {status}"))
        } else {
            Err(detail.trim().to_string())
        }
    }
}

fn non_empty_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

/// A unique temp PNG path inside its own private (0700) directory,
/// removed on drop. A shared predictable /tmp folder would let another
/// local user pre-plant a symlink and redirect a renderer's output.
struct TempPng(PathBuf);
impl TempPng {
    fn new(tag: &str) -> Result<TempPng, String> {
        use std::os::unix::fs::DirBuilderExt;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "astro-files-media2-{}-{}-{nanos}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(TempPng(dir.join(format!("{tag}.png")))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
            }
        }
        Err("could not create a private temp folder".to_string())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempPng {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        if let Some(dir) = self.0.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Canonical path for passing to external tools, so a relative name or one
/// starting with `-` can never be misread as a flag. Also validates that
/// the input exists and is a regular file.
fn checked_input(path: &Path) -> Result<PathBuf, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a file", path.display()));
    }
    Ok(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn checked_max(max: u32) -> Result<u32, String> {
    if max == 0 {
        Err("max thumbnail size must be at least 1".to_string())
    } else {
        Ok(max.min(4096))
    }
}

/// Decode a tool-produced PNG and fit it inside `max`×`max` (aspect kept,
/// never upscaled beyond what the tool rendered). Returns
/// `(width, height, rgba)` — the same shape `decode_thumbnail` in main.rs
/// returns, ready for `egui::ColorImage::from_rgba_unmultiplied`.
fn decode_png_fit(png: &Path, max: u32) -> Result<(usize, usize, Vec<u8>), String> {
    // The PNG lives in a private (0700) temp dir; make the file itself
    // 0600 too, whatever mode the rendering tool created it with.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(png, fs::Permissions::from_mode(0o600));
    }
    // Reject absurd dimensions from the header *before* decoding allocates
    // the pixel buffer.
    let (w, h) = image::image_dimensions(png).map_err(|e| e.to_string())?;
    if w as u64 * h as u64 > 60_000_000 {
        return Err("rendered thumbnail is unreasonably large".to_string());
    }
    let img = image::ImageReader::open(png)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let img = if img.width() > max || img.height() > max {
        img.resize(max, max, FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((w as usize, h as usize, rgba.into_raw()))
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 1. SVG thumbnails
// ---------------------------------------------------------------------------

/// True for `.svg` / `.svgz` paths (by extension).
pub fn is_svg_path(path: &Path) -> bool {
    matches!(ext_lower(path).as_str(), "svg" | "svgz")
}

/// True if an SVG renderer (`rsvg-convert`, `inkscape`, or ImageMagick
/// `magick`/`convert`) is on `PATH`.
pub fn svg_thumbnail_available() -> bool {
    which("rsvg-convert").is_some()
        || which("inkscape").is_some()
        || which("magick").is_some()
        || which("convert").is_some()
}

/// Render an SVG to an RGBA thumbnail fitting inside `max`×`max`.
///
/// Tries, in order:
///   `rsvg-convert -w <max> -h <max> --keep-aspect-ratio -o <out.png> <in>`
///   `inkscape <in> --export-type=png --export-filename=<out.png> -w <max>`
///     (falling back to the pre-1.0 `--export-png=<out.png>` spelling)
///   `magick|convert -background none -density 192 <in> -resize <max>x<max> <out.png>`
///
/// Note the vector renderers scale small icons *up* to `max` (crisp, since
/// it is vector) — good for grid icons. If no renderer exists the error is
/// exactly `"Install librsvg2-bin for SVG thumbnails"` so the UI can show
/// it as-is. Inputs over 32 MiB are refused.
pub fn svg_thumbnail(path: &Path, max: u32) -> Result<(usize, usize, Vec<u8>), String> {
    let max = checked_max(max)?;
    let input = checked_input(path)?;
    if fs::metadata(&input).map(|m| m.len()).unwrap_or(0) > 32 * 1024 * 1024 {
        return Err(format!("{}: SVG too large for a thumbnail", path.display()));
    }

    let rsvg = which("rsvg-convert");
    let inkscape = which("inkscape");
    let magick = which("magick").or_else(|| which("convert"));
    if rsvg.is_none() && inkscape.is_none() && magick.is_none() {
        return Err("Install librsvg2-bin for SVG thumbnails".to_string());
    }

    let out = TempPng::new("svg")?;
    let mut errors: Vec<String> = Vec::new();
    let timeout = Duration::from_secs(20);

    if let Some(tool) = &rsvg {
        let mut cmd = Command::new(tool);
        cmd.args(["-w", &max.to_string(), "-h", &max.to_string(), "--keep-aspect-ratio", "-o"])
            .arg(out.path())
            .arg(&input);
        match run_tool(&mut cmd, timeout, false) {
            Ok(_) if non_empty_file(out.path()) => return decode_png_fit(out.path(), max),
            Ok(_) => errors.push("rsvg-convert produced no output".to_string()),
            Err(e) => errors.push(format!("rsvg-convert: {e}")),
        }
    }
    if let Some(tool) = &inkscape {
        // Width-only + decode_png_fit handles tall SVGs without distortion
        // (Inkscape stretches if both -w and -h are given).
        for new_style in [true, false] {
            let mut cmd = Command::new(tool);
            cmd.arg(&input);
            if new_style {
                cmd.arg("--export-type=png")
                    .arg(format!("--export-filename={}", out.path().display()));
            } else {
                cmd.arg(format!("--export-png={}", out.path().display()));
            }
            cmd.args(["-w", &max.to_string()]);
            match run_tool(&mut cmd, timeout, false) {
                Ok(_) if non_empty_file(out.path()) => return decode_png_fit(out.path(), max),
                Ok(_) => errors.push("inkscape produced no output".to_string()),
                Err(e) => errors.push(format!("inkscape: {e}")),
            }
            let _ = fs::remove_file(out.path());
        }
    }
    if let Some(tool) = &magick {
        let mut cmd = Command::new(tool);
        cmd.args(["-background", "none", "-density", "192"])
            .arg(&input)
            .args(["-resize", &format!("{max}x{max}")])
            .arg(out.path());
        match run_tool(&mut cmd, timeout, false) {
            Ok(_) if non_empty_file(out.path()) => return decode_png_fit(out.path(), max),
            Ok(_) => errors.push("ImageMagick produced no output".to_string()),
            Err(e) => errors.push(format!("ImageMagick: {e}")),
        }
    }
    Err(format!("{}: {}", path.display(), errors.join("; ")))
}

// ---------------------------------------------------------------------------
// 2. Video thumbnails
// ---------------------------------------------------------------------------

/// Video extensions [`video_thumbnail`] is meant for (by extension; the
/// tools themselves sniff the real container).
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts",
    "3gp", "ogv",
];

/// True for common video extensions.
pub fn is_video_path(path: &Path) -> bool {
    VIDEO_EXTS.contains(&ext_lower(path).as_str())
}

/// True if `ffmpegthumbnailer` or `ffmpeg` is on `PATH`.
pub fn video_thumbnail_available() -> bool {
    which("ffmpegthumbnailer").is_some() || which("ffmpeg").is_some()
}

/// Extract a video frame as an RGBA thumbnail fitting inside `max`×`max`
/// (aspect kept, never upscaled; rotation metadata honoured by ffmpeg).
///
/// Tries, in order:
///   `ffmpegthumbnailer -i <in> -o <out.png> -s <max> -t 10%`
///   `ffmpeg -ss 1 -i <in> -frames:v 1 -an -vf scale=…fit… <out.png>`
///     (retrying at `-ss 0` for clips shorter than a second)
///
/// If neither tool exists the error is exactly
/// `"Install ffmpegthumbnailer or ffmpeg for video thumbnails"`.
pub fn video_thumbnail(path: &Path, max: u32) -> Result<(usize, usize, Vec<u8>), String> {
    let max = checked_max(max)?;
    let input = checked_input(path)?;

    let thumbnailer = which("ffmpegthumbnailer");
    let ffmpeg = which("ffmpeg");
    if thumbnailer.is_none() && ffmpeg.is_none() {
        return Err("Install ffmpegthumbnailer or ffmpeg for video thumbnails".to_string());
    }

    let out = TempPng::new("video")?;
    let mut errors: Vec<String> = Vec::new();
    let timeout = Duration::from_secs(30);

    if let Some(tool) = &thumbnailer {
        let mut cmd = Command::new(tool);
        cmd.arg("-i").arg(&input)
            .arg("-o").arg(out.path())
            .args(["-s", &max.to_string(), "-t", "10%"]);
        match run_tool(&mut cmd, timeout, false) {
            Ok(_) if non_empty_file(out.path()) => return decode_png_fit(out.path(), max),
            Ok(_) => errors.push("ffmpegthumbnailer produced no output".to_string()),
            Err(e) => errors.push(format!("ffmpegthumbnailer: {e}")),
        }
        let _ = fs::remove_file(out.path());
    }
    if let Some(tool) = &ffmpeg {
        // Fit inside max×max without upscaling; quoted min() so the filter
        // parser does not split on the commas. force_original_aspect_ratio
        // keeps the aspect; -2 keeps dimensions even for the encoder.
        let scale = format!(
            "scale=w='min({max},iw)':h='min({max},ih)':force_original_aspect_ratio=decrease"
        );
        for seek in ["1", "0"] {
            let mut cmd = Command::new(tool);
            cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
                .args(["-ss", seek])
                .arg("-i").arg(&input)
                .args(["-frames:v", "1", "-an", "-vf", &scale])
                .arg(out.path());
            match run_tool(&mut cmd, timeout, false) {
                Ok(_) if non_empty_file(out.path()) => return decode_png_fit(out.path(), max),
                Ok(_) => errors.push(format!("ffmpeg at {seek}s produced no frame")),
                Err(e) => errors.push(format!("ffmpeg: {e}")),
            }
            let _ = fs::remove_file(out.path());
        }
    }
    Err(format!("{}: {}", path.display(), errors.join("; ")))
}

// ---------------------------------------------------------------------------
// 3. Audio metadata + cover art (ffprobe / ffmpeg)
// ---------------------------------------------------------------------------

/// Audio extensions [`audio_info`] / [`audio_cover_thumbnail`] are for.
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "wma", "aiff", "aif", "ape",
    "mka",
];

/// True for common audio extensions.
pub fn is_audio_path(path: &Path) -> bool {
    AUDIO_EXTS.contains(&ext_lower(path).as_str())
}

/// True if `ffprobe` is on `PATH` (audio metadata).
pub fn audio_info_available() -> bool {
    which("ffprobe").is_some()
}

/// Metadata for one audio file, from `ffprobe`. Every field is optional —
/// tags in particular are often missing — so the UI should render what is
/// present (see [`AudioInfo::summary_line`] for a ready-made line).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioInfo {
    /// Container format name as ffprobe reports it (e.g. `"mp3"`,
    /// `"mov,mp4,m4a,3gp,3g2,mj2"`).
    pub format_name: Option<String>,
    /// Duration in seconds.
    pub duration_secs: Option<f64>,
    /// Overall bitrate in bits/sec (container value preferred over stream).
    pub bitrate_bps: Option<u64>,
    /// First audio stream's codec (e.g. `"mp3"`, `"flac"`, `"aac"`).
    pub codec: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub genre: Option<String>,
    pub track: Option<String>,
}

impl AudioInfo {
    /// One-line preview summary, e.g.
    /// `"3:24 · MP3 · 320 kbps · 44.1 kHz stereo"`. Parts with no data are
    /// omitted; returns an empty string if nothing is known.
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(d) = self.duration_secs {
            parts.push(format_duration(d));
        }
        if let Some(codec) = &self.codec {
            parts.push(codec.to_ascii_uppercase());
        }
        if let Some(bps) = self.bitrate_bps {
            if bps >= 1000 {
                parts.push(format!("{} kbps", (bps + 500) / 1000));
            }
        }
        // Sample rate + channel layout form one part: "44.1 kHz stereo".
        let mut rate_part: Option<String> = None;
        if let Some(hz) = self.sample_rate_hz {
            if hz >= 1000 {
                let khz = hz as f64 / 1000.0;
                rate_part = Some(if khz.fract().abs() < 0.05 {
                    format!("{} kHz", khz.round() as u32)
                } else {
                    format!("{khz:.1} kHz")
                });
            }
        }
        if let Some(ch) = self.channels {
            let layout = match ch {
                1 => "mono".to_string(),
                2 => "stereo".to_string(),
                n => format!("{n} channels"),
            };
            rate_part = Some(match rate_part {
                Some(r) => format!("{r} {layout}"),
                None => layout,
            });
        }
        if let Some(r) = rate_part {
            parts.push(r);
        }
        parts.join(" · ")
    }

    /// `"Artist – Title"` (or whichever of the two exists), for preview
    /// headings. `None` if the file has neither tag.
    pub fn display_title(&self) -> Option<String> {
        match (&self.artist, &self.title) {
            (Some(a), Some(t)) => Some(format!("{a} – {t}")),
            (None, Some(t)) => Some(t.clone()),
            (Some(a), None) => Some(a.clone()),
            (None, None) => None,
        }
    }
}

/// Format seconds as `m:ss`, or `h:mm:ss` past an hour. Negative/NaN → `0:00`.
pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Read audio metadata with `ffprobe`. If `ffprobe` is missing the error
/// is exactly `"Install ffmpeg for audio info"`.
pub fn audio_info(path: &Path) -> Result<AudioInfo, String> {
    let input = checked_input(path)?;
    let Some(ffprobe) = which("ffprobe") else {
        return Err("Install ffmpeg for audio info".to_string());
    };
    let mut cmd = Command::new(&ffprobe);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(["-select_streams", "a:0"])
        .args([
            "-show_entries",
            "stream=codec_name,sample_rate,channels,bit_rate:\
             format=format_name,duration,bit_rate:\
             format_tags=title,artist,album,album_artist,date,genre,track",
        ])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(&input);
    let stdout = run_tool(&mut cmd, Duration::from_secs(15), true)
        .map_err(|e| format!("{}: ffprobe: {e}", path.display()))?;
    Ok(parse_ffprobe_kv(&stdout))
}

/// Parse `ffprobe -of default=noprint_wrappers=1` output (`key=value`
/// lines, tags prefixed `TAG:`). Pure function — unit-tested with sample
/// output, no ffprobe needed. Unknown keys and `N/A` values are ignored;
/// tag keys are matched case-insensitively.
pub fn parse_ffprobe_kv(text: &str) -> AudioInfo {
    let mut info = AudioInfo::default();
    let mut stream_bitrate: Option<u64> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        if value.is_empty() || value == "N/A" {
            continue;
        }
        let key = key.trim();
        if let Some(tag) = key.strip_prefix("TAG:").or_else(|| key.strip_prefix("tag:")) {
            let slot = match tag.to_ascii_lowercase().as_str() {
                "title" => &mut info.title,
                "artist" => &mut info.artist,
                "album" => &mut info.album,
                "album_artist" => &mut info.album_artist,
                "date" => &mut info.date,
                "genre" => &mut info.genre,
                "track" => &mut info.track,
                _ => continue,
            };
            *slot = Some(value.to_string());
            continue;
        }
        match key {
            "codec_name" => info.codec = Some(value.to_string()),
            "sample_rate" => info.sample_rate_hz = value.parse().ok(),
            "channels" => info.channels = value.parse().ok(),
            // Stream bit_rate comes before format bit_rate in ffprobe
            // output; the container value wins when present.
            "bit_rate" => {
                if stream_bitrate.is_none() && info.bitrate_bps.is_none() {
                    stream_bitrate = value.parse().ok();
                } else if let Ok(bps) = value.parse::<u64>() {
                    info.bitrate_bps = Some(bps);
                }
            }
            "format_name" => info.format_name = Some(value.to_string()),
            "duration" => info.duration_secs = value.parse().ok(),
            _ => {}
        }
    }
    if info.bitrate_bps.is_none() {
        info.bitrate_bps = stream_bitrate;
    }
    info
}

/// Extract embedded cover art (attached picture) as an RGBA thumbnail
/// fitting inside `max`×`max`, via `ffmpeg`. Errors if the file has no
/// cover art or `ffmpeg` is missing
/// (`"Install ffmpeg for audio cover art"`).
pub fn audio_cover_thumbnail(path: &Path, max: u32) -> Result<(usize, usize, Vec<u8>), String> {
    let max = checked_max(max)?;
    let input = checked_input(path)?;
    let Some(ffmpeg) = which("ffmpeg") else {
        return Err("Install ffmpeg for audio cover art".to_string());
    };
    let out = TempPng::new("cover")?;
    let scale = format!(
        "scale=w='min({max},iw)':h='min({max},ih)':force_original_aspect_ratio=decrease"
    );
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .arg("-i").arg(&input)
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-vf", &scale])
        .arg(out.path());
    match run_tool(&mut cmd, Duration::from_secs(20), false) {
        Ok(_) if non_empty_file(out.path()) => decode_png_fit(out.path(), max),
        Ok(_) => Err(format!("{}: no embedded cover art", path.display())),
        Err(e) => Err(format!("{}: ffmpeg: {e}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// 4. 7z / RAR / ISO archives via 7z or bsdtar
// ---------------------------------------------------------------------------

/// Archive formats handled here (the ones `archive.rs` cannot read
/// natively: it covers zip/tar/tar.gz).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExtArchiveKind {
    SevenZip,
    Rar,
    Iso,
    /// First part of a split ZIP (`name.zip.001`); only the external
    /// tool can open it (the central directory is in the last part).
    SplitZip,
}

/// Kind implied by a path's extension: `.7z`, `.rar`, `.iso`, or the
/// first part of a split archive (`.7z.001`, `.rar.001`, `.zip.001`),
/// case-insensitive. `None` for anything else (later split parts such
/// as `.002` are not openable on their own).
pub fn ext_archive_kind(path: &Path) -> Option<ExtArchiveKind> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if let Some(base) = name.strip_suffix(".001") {
        return if base.ends_with(".7z") {
            Some(ExtArchiveKind::SevenZip)
        } else if base.ends_with(".rar") {
            Some(ExtArchiveKind::Rar)
        } else if base.ends_with(".zip") {
            Some(ExtArchiveKind::SplitZip)
        } else {
            None
        };
    }
    match ext_lower(path).as_str() {
        "7z" => Some(ExtArchiveKind::SevenZip),
        "rar" => Some(ExtArchiveKind::Rar),
        "iso" => Some(ExtArchiveKind::Iso),
        _ => None,
    }
}

/// True for `.7z` / `.rar` / `.iso` / split-first-part paths.
pub fn is_ext_archive(path: &Path) -> bool {
    ext_archive_kind(path).is_some()
}

/// One entry in a 7z/RAR/ISO archive. Same shape as
/// `archive::ArchiveEntry` (`name` here == `inner` there), so the
/// integrator can convert field-for-field and reuse `archive::children`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtArchiveEntry {
    /// Posix-style inner path, no leading `/`, no trailing `/`.
    pub name: String,
    pub is_dir: bool,
    /// Uncompressed size in bytes (0 for directories).
    pub size: u64,
    /// Modification time as unix seconds, when the listing carries a full
    /// date. Naive listing times are treated as UTC, so this can be off by
    /// the local UTC offset — fine for display/sorting.
    pub modified: Option<i64>,
    /// Symlink or hardlink entry. Extraction excludes these: a link entry
    /// followed by a file entry under it is the classic archive escape.
    pub is_link: bool,
}

/// True if `7z`/`7zz`/`7za` or `bsdtar` is on `PATH`.
pub fn ext_archive_available() -> bool {
    seven_zip_tool().is_some() || which("bsdtar").is_some()
}

fn seven_zip_tool() -> Option<PathBuf> {
    which("7z").or_else(|| which("7zz")).or_else(|| which("7za"))
}

const NO_ARCHIVE_TOOL: &str = "Install p7zip-full or libarchive-tools for 7z/RAR/ISO archives";

/// Entry-count cap for external listings (matches archive.rs): millions
/// of tiny entries exhaust memory/inodes before any byte cap trips.
pub(crate) const MAX_EXT_ENTRIES: usize = 100_000;

fn check_ext_entry_count(count: usize) -> Result<(), String> {
    if count > MAX_EXT_ENTRIES {
        Err(format!(
            "archive has more than {MAX_EXT_ENTRIES} entries — refused for safety"
        ))
    } else {
        Ok(())
    }
}

/// List the entries of a `.7z` / `.rar` / `.iso` archive.
///
/// Tries `7z l -slt` first, then `bsdtar -tvf` (libarchive reads all three
/// formats, including RAR5 that old p7zip cannot). Entries with unsafe
/// names (absolute paths, `..` components) are dropped from the listing,
/// matching `archive.rs`. If neither tool exists the error is exactly
/// `"Install p7zip-full or libarchive-tools for 7z/RAR/ISO archives"`.
pub fn list_ext_archive(path: &Path) -> Result<Vec<ExtArchiveEntry>, String> {
    Ok(clean_entries(list_ext_archive_raw(path)?))
}

/// Raw listing: entry names exactly as the tool reported them (only
/// `\` → `/` normalised by the parsers), *not* cleaned. Extraction
/// paths must inspect this before handing the archive to an external
/// extractor — the cleaned listing strips a leading `/` and drops
/// `..` entries, hiding exactly the names that would escape.
pub(crate) fn list_ext_archive_raw(path: &Path) -> Result<Vec<ExtArchiveEntry>, String> {
    if ext_archive_kind(path).is_none() {
        return Err(format!("{}: not a 7z/RAR/ISO/split archive", path.display()));
    }
    let input = checked_input(path)?;
    list_with_tools(&input).map_err(|e| format!("{}: {e}", path.display()))
}

/// Raw parsed listing, names exactly as the tool reported them (only
/// `\` → `/` normalised by the parsers). Callers that present entries run
/// them through [`clean_entries`]; extraction inspects the raw names so
/// unsafe ones cause a refusal instead of being silently dropped while
/// the external tool still sees the original archive.
fn list_with_tools(input: &Path) -> Result<Vec<ExtArchiveEntry>, String> {
    let seven = seven_zip_tool();
    let bsdtar = which("bsdtar");
    if seven.is_none() && bsdtar.is_none() {
        return Err(NO_ARCHIVE_TOOL.to_string());
    }
    let mut errors: Vec<String> = Vec::new();
    if let Some(tool) = &seven {
        let mut cmd = Command::new(tool);
        cmd.args(["l", "-slt"]).arg(input);
        match run_tool(&mut cmd, Duration::from_secs(60), true) {
            Ok(stdout) => {
                let entries = parse_7z_slt(&stdout);
                // An empty parse from a successful run usually means the
                // format was not really understood — let bsdtar try.
                if !entries.is_empty() || bsdtar.is_none() {
                    check_ext_entry_count(entries.len())?;
                    return Ok(entries);
                }
                errors.push("7z listed no entries".to_string());
            }
            Err(e) => errors.push(format!("7z: {e}")),
        }
    }
    if let Some(tool) = &bsdtar {
        let mut cmd = Command::new(tool);
        cmd.args(["-t", "-v", "-f"]).arg(input);
        match run_tool(&mut cmd, Duration::from_secs(60), true) {
            Ok(stdout) => {
                let entries = parse_bsdtar_tv(&stdout);
                check_ext_entry_count(entries.len())?;
                return Ok(entries);
            }
            Err(e) => errors.push(format!("bsdtar: {e}")),
        }
    }
    Err(errors.join("; "))
}

/// Extract a `.7z` / `.rar` / `.iso` archive into `dest` (created if
/// needed) and return the number of regular files under `dest` afterwards
/// — so pass a fresh/empty folder for an exact count.
///
/// Safety, mirroring `archive.rs`: the archive is listed first and
/// extraction is refused if any entry name is absolute or contains `..`,
/// or if the total uncompressed size exceeds 20 GiB (archive-bomb guard).
/// After extraction, any symlink *at a listed entry path* that points
/// outside `dest` is removed and reported as an error. Password-protected
/// archives fail with the tool's error (stdin is closed, so nothing can
/// hang waiting for a password prompt).
///
/// Tries `7z x -y -o<dest>` first, then
/// `bsdtar -x -f <archive> -C <dest> --no-same-owner --no-same-permissions`.
/// If the first tool fails part-way the second retries into the same
/// folder, overwriting identical files.
pub fn extract_ext_archive(path: &Path, dest: &Path) -> Result<usize, String> {
    if ext_archive_kind(path).is_none() {
        return Err(format!("{}: not a 7z/RAR/ISO/split archive", path.display()));
    }
    let input = checked_input(path)?;
    let raw_entries =
        list_with_tools(&input).map_err(|e| format!("{}: {e}", path.display()))?;

    // Refuse outright on unsafe raw names rather than letting the
    // external tool decide what to do with them.
    if let Some(bad) = find_unsafe_name(&raw_entries) {
        return Err(format!(
            "{}: unsafe entry name {bad:?} — extraction refused",
            path.display()
        ));
    }
    let entries = clean_entries(raw_entries);
    let mut total: u64 = 0;
    for e in &entries {
        total = total.saturating_add(e.size);
        if total > 20 * 1024 * 1024 * 1024 {
            return Err("archive too large — extraction stopped".to_string());
        }
    }

    fs::create_dir_all(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let dest_abs = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());

    // Link entries are excluded from extraction (like archive.rs skips
    // symlink entries): extracting a link and then a file "under" it would
    // write outside dest before any post-check could run.
    let links: Vec<&str> = entries.iter().filter(|e| e.is_link).map(|e| e.name.as_str()).collect();
    if links.iter().any(|n| n.contains(['*', '?', '!', '[', ']'])) {
        return Err(format!(
            "{}: contains a link entry with a name that cannot be safely excluded — extraction refused",
            path.display()
        ));
    }
    let seven = seven_zip_tool();
    let bsdtar = which("bsdtar");
    if seven.is_none() && bsdtar.is_none() {
        return Err(NO_ARCHIVE_TOOL.to_string());
    }
    let mut errors: Vec<String> = Vec::new();
    let mut extracted = false;
    if let Some(tool) = &seven {
        let mut cmd = Command::new(tool);
        cmd.args(["x", "-y", &format!("-o{}", dest_abs.display())]);
        for link in &links {
            cmd.arg(format!("-x!{link}"));
        }
        cmd.arg(&input);
        match run_tool(&mut cmd, Duration::from_secs(600), true) {
            Ok(_) => extracted = true,
            Err(e) => errors.push(format!("7z: {e}")),
        }
    }
    if !extracted {
        if let Some(tool) = &bsdtar {
            let mut cmd = Command::new(tool);
            cmd.args(["-x", "-f"]).arg(&input)
                .arg("-C").arg(&dest_abs)
                .args(["--no-same-owner", "--no-same-permissions"]);
            for link in &links {
                cmd.arg("--exclude").arg(link);
            }
            match run_tool(&mut cmd, Duration::from_secs(600), true) {
                Ok(_) => extracted = true,
                Err(e) => errors.push(format!("bsdtar: {e}")),
            }
        }
    }
    if !extracted {
        return Err(format!("{}: {}", path.display(), errors.join("; ")));
    }

    // Prune escaping symlinks at listed entry paths.
    let mut pruned = 0usize;
    for e in &entries {
        let p = dest_abs.join(&e.name);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() {
                let inside = fs::canonicalize(&p)
                    .map(|t| t.starts_with(&dest_abs))
                    .unwrap_or(false);
                if !inside {
                    let _ = fs::remove_file(&p);
                    pruned += 1;
                }
            }
        }
    }
    if pruned > 0 {
        return Err(format!(
            "{}: extracted, but removed {pruned} unsafe symlink(s) pointing outside the destination",
            path.display()
        ));
    }
    Ok(count_files(&dest_abs))
}

fn count_files(dir: &Path) -> usize {
    let mut count = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(d) = stack.pop() {
        if !seen.insert(d.clone()) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&d) {
            for entry in entries.flatten() {
                if let Ok(t) = entry.file_type() {
                    if t.is_dir() {
                        stack.push(entry.path());
                    } else if t.is_file() {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

/// First raw entry name that makes extraction unsafe: absolute (`/…`),
/// drive-prefixed (`C:…`), or containing a `..` component. A trailing
/// `/` (directory marker in bsdtar listings) is fine.
fn find_unsafe_name(entries: &[ExtArchiveEntry]) -> Option<&str> {
    entries.iter().map(|e| e.name.as_str()).find(|name| {
        let bytes = name.as_bytes();
        name.starts_with('/')
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || name.trim_end_matches('/').split('/').any(|c| c == "..")
    })
}

/// A cleaned listing name is safe if it is relative, non-empty and has
/// no `..` or empty component (same rule as `archive.rs::clean_inner`).
#[allow(dead_code)] // exercised by tests; kept as the cleaned-name predicate
fn is_safe_inner_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.split('/').any(|c| c == ".." || c.is_empty())
}

/// Normalise parsed entries: backslashes → slashes, strip leading/trailing
/// slashes, drop unsafe or empty names.
fn clean_entries(entries: Vec<ExtArchiveEntry>) -> Vec<ExtArchiveEntry> {
    entries
        .into_iter()
        .filter_map(|mut e| {
            let name = e.name.replace('\\', "/");
            let name = name.trim_start_matches('/').trim_end_matches('/').to_string();
            if name.is_empty() || name.split('/').any(|c| c == "..") {
                return None;
            }
            e.name = name;
            Some(e)
        })
        .collect()
}

// --- Pure parsers (unit-tested with sample output; no tools needed) -------

/// Parse `7z l -slt <archive>` output into entries.
///
/// The output is `Key = Value` blocks separated by blank lines; the first
/// block describes the archive itself (it has `Type =` and no `Size =` /
/// `Folder =`, which is how it is skipped). An entry is a directory when
/// `Folder = +`, its `Attributes` start with `D`, or its path ends in
/// `/` or `\` (ISO listings often lack `Folder`). Windows-style `\`
/// separators are converted to `/`.
pub fn parse_7z_slt(text: &str) -> Vec<ExtArchiveEntry> {
    let mut entries = Vec::new();
    // Normalise CRLF so block splitting works on Windows-produced listings.
    let text = text.replace("\r\n", "\n");
    for block in text.split("\n\n") {
        let mut path: Option<String> = None;
        let mut size: Option<u64> = None;
        let mut folder: Option<bool> = None;
        let mut attributes = String::new();
        let mut modified: Option<i64> = None;
        let mut is_link = false;
        for line in block.lines() {
            let Some((key, value)) = line.split_once(" = ") else { continue };
            let value = value.trim();
            match key.trim() {
                "Path" => path = Some(value.to_string()),
                "Size" => size = value.parse().ok(),
                "Folder" => folder = Some(value == "+"),
                "Attributes" => attributes = value.to_string(),
                "Modified" => modified = parse_naive_datetime(value),
                "Symbolic Link" | "Hard Link" => is_link = true,
                _ => {}
            }
        }
        // Unix mode in Attributes, e.g. "A_ lrwxrwxrwx".
        if attributes.split_whitespace().any(|t| t.starts_with('l') && t.len() == 10) {
            is_link = true;
        }
        let Some(raw_path) = path else { continue };
        // Archive header block: has a Path but neither Size nor Folder.
        if size.is_none() && folder.is_none() {
            continue;
        }
        let is_dir = folder.unwrap_or(false)
            || attributes.starts_with('D')
            || raw_path.ends_with('/')
            || raw_path.ends_with('\\');
        entries.push(ExtArchiveEntry {
            name: raw_path.replace('\\', "/"),
            is_dir,
            size: if is_dir { 0 } else { size.unwrap_or(0) },
            modified,
            is_link,
        });
    }
    entries
}

/// Parse `bsdtar -tvf <archive>` output into entries.
///
/// Lines look like:
/// ```text
/// drwxr-xr-x  0 user group       0 Jan  2  2024 folder/
/// -rw-r--r--  0 user group    1234 Jan  2 03:04 folder/file name.txt
/// lrwxr-xr-x  0 user group       0 Jan  2  2024 link -> target
/// ```
/// The parser anchors on the month name: the token before it is the size,
/// and everything after `Mon DD YYYY|HH:MM` is the name (so spaces in
/// names and varying owner/group columns are handled). `modified` is only
/// set when a 4-digit year is shown (recent files show a time instead).
/// Symlink/hardlink targets (` -> ` / ` link to `) are stripped; such
/// entries are reported as non-directories with their listed size.
pub fn parse_bsdtar_tv(text: &str) -> Vec<ExtArchiveEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        if let Some(entry) = parse_bsdtar_line(line) {
            entries.push(entry);
        }
    }
    entries
}

fn parse_bsdtar_line(line: &str) -> Option<ExtArchiveEntry> {
    // Tokenise keeping byte offsets, so the name (which may contain
    // spaces) can be sliced from the original line.
    let mut tokens: Vec<(usize, &str)> = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b' ' {
            i += 1;
        }
        tokens.push((start, &line[start..i]));
    }
    // mode … size Mon DD YYYY|HH:MM name  → at least 6 tokens.
    if tokens.len() < 6 {
        return None;
    }
    let mode = tokens[0].1;
    if mode.len() < 10 || !matches!(mode.as_bytes()[0], b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's') {
        return None;
    }
    let month_idx = tokens.iter().position(|(_, t)| month_number(t).is_some())?;
    if month_idx == 0 || month_idx + 3 >= tokens.len() {
        return None;
    }
    let size: u64 = tokens[month_idx - 1].1.parse().ok()?;
    let month = month_number(tokens[month_idx].1)?;
    let day: u32 = tokens[month_idx + 1].1.parse().ok()?;
    let year_or_time = tokens[month_idx + 2].1;
    let modified = if year_or_time.len() == 4 {
        year_or_time
            .parse::<i64>()
            .ok()
            .and_then(|y| epoch_from_civil(y, month, day, 0, 0, 0))
    } else {
        None // HH:MM — year unknown, do not guess
    };
    let name_start = tokens[month_idx + 3].0;
    let mut name = line[name_start..].trim_end().to_string();
    // Strip link targets; remember it was a link (mode 'l' = symlink,
    // " link to " = hardlink).
    let mut is_link = mode.starts_with('l');
    if let Some(pos) = name.find(" -> ") {
        name.truncate(pos);
        is_link = true;
    } else if let Some(pos) = name.find(" link to ") {
        name.truncate(pos);
        is_link = true;
    }
    let is_dir = mode.starts_with('d') || name.ends_with('/');
    Some(ExtArchiveEntry {
        name: name.replace('\\', "/"),
        is_dir,
        size: if is_dir { 0 } else { size },
        modified,
        is_link,
    })
}

fn month_number(name: &str) -> Option<u32> {
    Some(match name {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

/// Parse `"2024-01-02 03:04:05"` (optional fractional seconds) as UTC.
fn parse_naive_datetime(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    if s.get(4..5)? != "-" || s.get(7..8)? != "-" || s.get(13..14)? != ":" || s.get(16..17)? != ":" {
        return None;
    }
    epoch_from_civil(
        num(0, 4)?,
        num(5, 7)? as u32,
        num(8, 10)? as u32,
        num(11, 13)? as u32,
        num(14, 16)? as u32,
        num(17, 19)? as u32,
    )
}

/// Unix seconds for a civil date/time treated as UTC
/// (Howard Hinnant's days-from-civil algorithm).
fn epoch_from_civil(y: i64, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> Option<i64> {
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if d == 0 || d > dim || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400; // [0, 399]
    let mp = ((m + 9) % 12) as i64; // Mar=0 … Feb=11
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468; // days since 1970-01-01
    Some(days * 86_400 + hh as i64 * 3600 + mm as i64 * 60 + ss as i64)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Realistic `7z l -slt` output for a .7z (header block + entries,
    // one nested file with spaces, Windows separators in one name).
    const SLT_7Z: &str = "\
7-Zip 23.01 (x64) : Copyright (c) 1999-2023 Igor Pavlov : 2023-06-20

Scanning the drive for archives:
1 file, 1234 bytes (2 KiB)

Listing archive: test.7z

--
Path = test.7z
Type = 7z
Physical Size = 1234
Headers Size = 200
Method = LZMA2:12
Solid = -
Blocks = 1

----------
Path = folder
Size = 0
Packed Size = 0
Modified = 2024-01-02 03:04:05
Attributes = D_ drwxr-xr-x
CRC =
Encrypted = -
Method =
Block =
Folder = +

Path = folder/file name.txt
Size = 1234
Packed Size = 100
Modified = 2024-01-02 03:04:05
Attributes = A_ -rw-r--r--
CRC = DEADBEEF
Encrypted = -
Method = LZMA2:12
Block = 0
Folder = -

Path = win\\style\\pic.png
Size = 555
Packed Size = 500
Modified = 2023-12-31 23:59:59
Attributes = A_ -rw-r--r--
Folder = -
";

    #[test]
    fn parse_7z_slt_entries() {
        let entries = parse_7z_slt(SLT_7Z);
        assert_eq!(entries.len(), 3, "archive header block must be skipped: {entries:?}");

        assert_eq!(entries[0].name, "folder");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].size, 0);
        // 2024-01-02 03:04:05 UTC
        assert_eq!(entries[0].modified, Some(1_704_164_645));

        assert_eq!(entries[1].name, "folder/file name.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 1234);

        // Backslash separators normalised to posix.
        assert_eq!(entries[2].name, "win/style/pic.png");
        assert_eq!(entries[2].size, 555);
    }

    #[test]
    fn parse_7z_slt_iso_style_no_folder_key() {
        // ISO listings via 7z often have no Folder key; Attributes / a
        // trailing slash mark directories.
        let text = "\
--
Path = disc.iso
Type = Iso
Physical Size = 9999

----------
Path = BOOT
Size = 0
Modified = 2022-06-15 12:00:00
Attributes = D

Path = BOOT/BOOTX64.EFI
Size = 123456
Modified = 2022-06-15 12:00:00
Attributes = A
";
        let entries = parse_7z_slt(text);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 123456);
    }

    #[test]
    fn parse_bsdtar_tv_entries() {
        let text = "\
drwxr-xr-x  0 user group       0 Jan  2  2024 folder/
-rw-r--r--  0 user group    1234 Jan  2 03:04 folder/file name.txt
lrwxr-xr-x  0 user group       0 Jan  2  2024 folder/link -> ../target.txt
-rw-------  0 user group  987654 Dec 31  2023 big file.bin
";
        let entries = parse_bsdtar_tv(text);
        assert_eq!(entries.len(), 4, "{entries:?}");

        assert_eq!(entries[0].name, "folder/");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].modified, Some(1_704_153_600)); // 2024-01-02 UTC

        assert_eq!(entries[1].name, "folder/file name.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 1234);
        assert_eq!(entries[1].modified, None, "HH:MM listings carry no year");

        assert_eq!(entries[2].name, "folder/link", "symlink target stripped");
        assert!(!entries[2].is_dir);

        assert_eq!(entries[3].name, "big file.bin");
        assert_eq!(entries[3].size, 987654);
    }

    #[test]
    fn parse_bsdtar_tv_garbage_lines_ignored() {
        assert!(parse_bsdtar_tv("").is_empty());
        assert!(parse_bsdtar_tv("not a listing\nrandom words here\n").is_empty());
        assert!(parse_7z_slt("").is_empty());
        assert!(parse_7z_slt("Path = only-header.7z\nType = 7z\n").is_empty());
    }

    #[test]
    fn clean_entries_drops_unsafe_names() {
        let mk = |name: &str| ExtArchiveEntry { is_link: false,
            name: name.to_string(),
            is_dir: false,
            size: 1,
            modified: None,
        };
        let cleaned = clean_entries(vec![
            mk("../evil.txt"),
            mk("/abs/path.txt"),
            mk("ok/file.txt"),
            mk("dir/"),
            mk(""),
        ]);
        let names: Vec<&str> = cleaned.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["abs/path.txt", "ok/file.txt", "dir"]);
        assert!(is_safe_inner_name("a/b.txt"));
        assert!(!is_safe_inner_name("../evil"));
        assert!(!is_safe_inner_name("/etc/passwd"));
        assert!(!is_safe_inner_name("a//b"));

        // Raw-name extraction guard: trailing-slash dirs are fine,
        // traversal / absolute / drive-prefixed names are refused.
        assert_eq!(find_unsafe_name(&[mk("folder/"), mk("folder/a.txt")]), None);
        assert_eq!(find_unsafe_name(&[mk("ok.txt"), mk("../evil")]), Some("../evil"));
        assert_eq!(find_unsafe_name(&[mk("/etc/passwd")]), Some("/etc/passwd"));
        assert_eq!(find_unsafe_name(&[mk("C:/evil")]), Some("C:/evil"));
        assert_eq!(find_unsafe_name(&[mk("a/../../evil")]), Some("a/../../evil"));
    }

    #[test]
    fn parse_ffprobe_output() {
        // Stream block first, then format, then tags — ffprobe's order.
        let text = "\
codec_name=mp3
sample_rate=44100
channels=2
bit_rate=128000
format_name=mp3
duration=204.123456
bit_rate=320000
TAG:title=Blue Sky
TAG:artist=Some Artist
TAG:album=Greatest Hits
TAG:date=2020
TAG:track=3/12
TAG:encoder=LAME 3.100
";
        let info = parse_ffprobe_kv(text);
        assert_eq!(info.codec.as_deref(), Some("mp3"));
        assert_eq!(info.sample_rate_hz, Some(44100));
        assert_eq!(info.channels, Some(2));
        assert_eq!(info.bitrate_bps, Some(320000), "container bitrate wins");
        assert_eq!(info.duration_secs, Some(204.123456));
        assert_eq!(info.title.as_deref(), Some("Blue Sky"));
        assert_eq!(info.artist.as_deref(), Some("Some Artist"));
        assert_eq!(info.track.as_deref(), Some("3/12"));
        assert_eq!(info.summary_line(), "3:24 · MP3 · 320 kbps · 44.1 kHz stereo");
        assert_eq!(info.display_title().as_deref(), Some("Some Artist – Blue Sky"));
    }

    #[test]
    fn parse_ffprobe_na_and_missing() {
        let info = parse_ffprobe_kv("codec_name=flac\nbit_rate=N/A\nduration=N/A\n");
        assert_eq!(info.codec.as_deref(), Some("flac"));
        assert_eq!(info.bitrate_bps, None);
        assert_eq!(info.duration_secs, None);
        assert_eq!(info.summary_line(), "FLAC");
        assert_eq!(AudioInfo::default().summary_line(), "");
        assert_eq!(AudioInfo::default().display_title(), None);
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(9.4), "0:09");
        assert_eq!(format_duration(204.0), "3:24");
        assert_eq!(format_duration(3725.0), "1:02:05");
        assert_eq!(format_duration(-5.0), "0:00");
        assert_eq!(format_duration(f64::NAN), "0:00");
    }

    #[test]
    fn extension_detection() {
        assert!(is_svg_path(Path::new("icon.SVG")));
        assert!(is_svg_path(Path::new("icon.svgz")));
        assert!(!is_svg_path(Path::new("icon.png")));
        assert!(is_video_path(Path::new("clip.MKV")));
        assert!(is_video_path(Path::new("clip.webm")));
        assert!(!is_video_path(Path::new("song.mp3")));
        assert!(is_audio_path(Path::new("song.FLAC")));
        assert!(!is_audio_path(Path::new("clip.mp4")));

        assert_eq!(ext_archive_kind(Path::new("a.7z")), Some(ExtArchiveKind::SevenZip));
        assert_eq!(ext_archive_kind(Path::new("a.RAR")), Some(ExtArchiveKind::Rar));
        assert_eq!(ext_archive_kind(Path::new("a.iso")), Some(ExtArchiveKind::Iso));
        assert_eq!(ext_archive_kind(Path::new("a.zip")), None);
        assert!(is_ext_archive(Path::new("a.7z")));
        assert!(!is_ext_archive(Path::new("a.tar.gz")));
        // Split archives: first part only.
        assert_eq!(ext_archive_kind(Path::new("a.7z.001")), Some(ExtArchiveKind::SevenZip));
        assert_eq!(ext_archive_kind(Path::new("a.zip.001")), Some(ExtArchiveKind::SplitZip));
        assert_eq!(ext_archive_kind(Path::new("a.rar.001")), Some(ExtArchiveKind::Rar));
        assert_eq!(ext_archive_kind(Path::new("a.zip.002")), None);
        assert_eq!(ext_archive_kind(Path::new("a.001")), None);
        assert!(is_ext_archive(Path::new("backup.zip.001")));
    }

    #[test]
    fn parse_link_entries_flagged() {
        let entries = parse_bsdtar_tv(
            "lrwxr-xr-x  0 user group       0 Jan  2  2024 link -> /etc/passwd\n\
             -rw-r--r--  0 user group       5 Jan  2  2024 hard link to orig\n\
             -rw-r--r--  0 user group       5 Jan  2  2024 plain.txt\n",
        );
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(entries[0].is_link && entries[0].name == "link");
        assert!(entries[1].is_link && entries[1].name == "hard");
        assert!(!entries[2].is_link);
        let slt = "Path = link\r\nSize = 0\r\nAttributes = A_ lrwxrwxrwx\r\nFolder = -\r\n\r\nPath = f.txt\r\nSize = 3\r\nFolder = -\r\n";
        let entries = parse_7z_slt(slt);
        assert_eq!(entries.len(), 2, "CRLF listing: {entries:?}");
        assert!(entries[0].is_link);
        assert!(!entries[1].is_link);
    }
    #[test]
    fn graceful_errors() {
        let missing = Path::new("/nonexistent/definitely-not-here.svg");
        assert!(svg_thumbnail(missing, 160).is_err());
        assert!(video_thumbnail(Path::new("/nonexistent/x.mp4"), 160).is_err());
        assert!(audio_info(Path::new("/nonexistent/x.mp3")).is_err());
        assert!(list_ext_archive(Path::new("/nonexistent/x.7z")).is_err());
        // Unsupported archive kind is rejected before any tool runs.
        let err = list_ext_archive(Path::new("/nonexistent/x.zip")).unwrap_err();
        assert!(err.contains("not a 7z/RAR/ISO"), "{err}");
        // max = 0 rejected.
        assert!(svg_thumbnail(missing, 0).is_err());

        // When a tool family is absent, the error is the install hint.
        let tmp = std::env::temp_dir().join(format!("astro-media2-test-{}.svg", std::process::id()));
        fs::write(&tmp, "<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'/>").unwrap();
        if !svg_thumbnail_available() {
            assert_eq!(
                svg_thumbnail(&tmp, 160).unwrap_err(),
                "Install librsvg2-bin for SVG thumbnails"
            );
        } else {
            let (w, h, rgba) = svg_thumbnail(&tmp, 64).unwrap();
            assert!(w >= 1 && h >= 1 && w <= 64 && h <= 64);
            assert_eq!(rgba.len(), w * h * 4);
        }
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn temp_png_dirs_are_private_and_unique() {
        use std::os::unix::fs::PermissionsExt;
        let a = TempPng::new("t").unwrap();
        let b = TempPng::new("t").unwrap();
        assert_ne!(a.path().parent(), b.path().parent(), "each temp render gets its own directory");
        let mode = fs::metadata(a.path().parent().unwrap()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "temp dir must be private, mode={mode:o}");
    }
    #[test]
    fn decode_png_fit_rejects_huge_dimensions_from_header() {
        // Minimal PNG: signature + IHDR claiming 100000x100000, no IDAT.
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 { crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 }; }
            }
            !crc
        }
        let dir = std::env::temp_dir().join(format!("astro-media2-huge-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("huge.png");
        let mut png: Vec<u8> = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr: Vec<u8> = b"IHDR".to_vec();
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        let idat: Vec<u8> = [b"IDAT".as_slice(), &[0x78, 0x01, 0x01, 0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01]].concat();
        png.extend_from_slice(&11u32.to_be_bytes());
        png.extend_from_slice(&idat);
        png.extend_from_slice(&crc32(&idat).to_be_bytes());
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&crc32(b"IEND").to_be_bytes());
        fs::write(&p, &png).unwrap();
        let err = decode_png_fit(&p, 160).unwrap_err();
        assert!(err.contains("large"), "must reject on dimensions before decoding: {err}");
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn epoch_from_civil_rejects_impossible_dates() {
        assert!(epoch_from_civil(2024, 2, 31, 0, 0, 0).is_none());
        assert!(epoch_from_civil(2023, 2, 29, 0, 0, 0).is_none());
        assert!(epoch_from_civil(2024, 2, 29, 0, 0, 0).is_some());
        assert!(epoch_from_civil(2024, 4, 31, 0, 0, 0).is_none());
    }

    #[test]
    fn ext_entry_count_cap_enforced() {
        assert!(check_ext_entry_count(MAX_EXT_ENTRIES).is_ok());
        assert!(check_ext_entry_count(MAX_EXT_ENTRIES + 1).is_err());
    }
}
