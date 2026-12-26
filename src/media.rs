//! Media helpers for Astro Files v2.1: batch image resize/convert,
//! PDF first-page previews, and a folder-size cache helper.
//!
//! Wiring (main.rs, done by the integrator — this module is self-contained):
//! ```ignore
//! mod media;
//! // Batch resize/convert — call on a background thread; `progress(done, total)`
//! // fires after each file. Results are per-input, in input order.
//! let opts = media::BatchOpts { max_dim: Some(1920), format: Some(media::ImgFormat::Jpeg), quality: 85 };
//! let results = media::batch_convert(&paths, &opts, &|done, total| { /* update UI */ });
//! // PDF preview thumbnail (cached PNG on disk):
//! if media::pdf_preview_available() {
//!     let png = media::pdf_first_page_png(&pdf_path, 512); // Result<PathBuf, String>
//! }
//! // Folder-size column: show cached value if fresh, else compute in background
//! // and insert `(size, SystemTime::now())` into the cache map when done.
//! match media::dir_size_cached(&dir, &mut cache, Duration::from_secs(60)) {
//!     Some(bytes) => { /* display */ }
//!     None => { /* spawn thread: let n = media::compute_dir_size(&dir); */ }
//! }
//! ```
//!
//! Dependencies: only `image` (png/jpeg/gif/bmp/webp) from Cargo.toml, plus
//! the external `pdftoppm` (poppler-utils) or `mutool` binaries for PDFs.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use image::codecs::bmp::BmpEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::DynamicImage;

// ---------------------------------------------------------------------------
// 1. Batch image resize / convert
// ---------------------------------------------------------------------------

/// Output image format for [`batch_convert`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImgFormat {
    Png,
    Jpeg,
    Webp,
    Bmp,
}

impl ImgFormat {
    /// File extension (no dot) used for outputs in this format.
    /// JPEG uses the conventional `jpg`.
    pub fn ext(self) -> &'static str {
        match self {
            ImgFormat::Png => "png",
            ImgFormat::Jpeg => "jpg",
            ImgFormat::Webp => "webp",
            ImgFormat::Bmp => "bmp",
        }
    }

    /// Human-readable label for UI menus.
    pub fn label(self) -> &'static str {
        match self {
            ImgFormat::Png => "PNG",
            ImgFormat::Jpeg => "JPEG",
            ImgFormat::Webp => "WebP",
            ImgFormat::Bmp => "BMP",
        }
    }

    /// Format implied by a path's extension, if it is one we can write.
    /// (`gif` and unknown extensions return `None` — those inputs are
    /// decoded fine but written as PNG unless a format is requested.)
    pub fn from_path(path: &Path) -> Option<ImgFormat> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "png" => Some(ImgFormat::Png),
            "jpg" | "jpeg" => Some(ImgFormat::Jpeg),
            "webp" => Some(ImgFormat::Webp),
            "bmp" => Some(ImgFormat::Bmp),
            _ => None,
        }
    }
}

/// Options for [`batch_convert`].
#[derive(Clone, Copy, Debug)]
pub struct BatchOpts {
    /// If set, shrink images whose width or height exceeds this many pixels
    /// so the larger side equals it (aspect ratio kept, never upscaled).
    /// `Some(0)` is invalid and makes every file fail with an error.
    pub max_dim: Option<u32>,
    /// Output format. `None` keeps each file's own format (PNG for inputs
    /// whose format we cannot write, e.g. GIF).
    pub format: Option<ImgFormat>,
    /// JPEG quality, 1–100 (clamped). Ignored for other formats;
    /// WebP output is lossless (the `image` crate has no lossy encoder).
    pub quality: u8,
}

impl Default for BatchOpts {
    fn default() -> Self {
        BatchOpts { max_dim: None, format: None, quality: 85 }
    }
}

/// Resize and/or convert a batch of images, writing each output next to its
/// original. Never overwrites anything.
///
/// Naming:
/// - resize requested (with or without a format change): `<stem>_resized.<ext>`
/// - only a format change: `<stem>.<ext>`
/// - neither (plain re-encode copy): `<stem>_resized.<ext>`
/// - if that name is taken, `-1`, `-2`, … is appended before the extension
///   (`photo_resized-1.png`). The name is reserved with `create_new`, so
///   concurrent batches cannot clobber each other either.
///
/// `progress(done, total)` is called after each file finishes (success or
/// failure), so the last call is always `(total, total)` for a non-empty
/// batch. Returns one `Result` per input, in input order; a failure on one
/// file (unreadable, undecodable, encoder error — e.g. WebP) does not stop
/// the rest, and no partial output file is left behind for it.
///
/// Animated images (GIF/WebP) are decoded as their first frame. EXIF and
/// other metadata are not carried over. This blocks on disk + CPU work —
/// call it from a background thread.
pub fn batch_convert(
    paths: &[PathBuf],
    opts: &BatchOpts,
    progress: &dyn Fn(usize, usize),
) -> Vec<Result<PathBuf, String>> {
    let total = paths.len();
    let mut results = Vec::with_capacity(total);
    for (i, path) in paths.iter().enumerate() {
        results.push(convert_one(path, opts));
        progress(i + 1, total);
    }
    results
}

/// EXIF orientation (1-8) from a JPEG's APP1 segment, if present.
/// Phone photos are usually stored sideways with orientation 6/8; anything
/// that displays or re-encodes them must apply this or they come out rotated.
pub fn exif_orientation(path: &Path) -> Option<u8> {
    let mut f = File::open(path).ok()?;
    let mut head = vec![0u8; 256 * 1024];
    let n = f.read(&mut head).ok()?;
    head.truncate(n);
    parse_exif_orientation(&head)
}

fn parse_exif_orientation(jpeg: &[u8]) -> Option<u8> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None; // not a JPEG
    }
    let mut i = 2usize;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        let marker = jpeg[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None; // start of scan / end: no EXIF found
        }
        let seg_len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if seg_len < 2 || i + 2 + seg_len > jpeg.len() {
            return None;
        }
        let seg = &jpeg[i + 4..i + 2 + seg_len];
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return parse_tiff_orientation(&seg[6..]);
        }
        i += 2 + seg_len;
    }
    None
}

fn parse_tiff_orientation(tiff: &[u8]) -> Option<u8> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = tiff.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = tiff.get(o..o + 4)?;
        Some(if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    for k in 0..count.min(256) {
        let e = ifd + 2 + k * 12;
        if u16_at(e)? == 0x0112 {
            // Orientation: SHORT, count 1, value in the first two bytes.
            let v = u16_at(e + 8)?;
            return if (1..=8).contains(&v) { Some(v as u8) } else { None };
        }
    }
    None
}

/// Decode an image and apply its EXIF orientation, so phone photos come out
/// the right way up. Main's thumbnail/preview loader can use this too.
pub fn load_image_oriented(path: &Path) -> Result<DynamicImage, String> {
    let mut img = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    if let Some(o) = exif_orientation(path).and_then(image::metadata::Orientation::from_exif) {
        img.apply_orientation(o);
    }
    Ok(img)
}

fn convert_one(path: &Path, opts: &BatchOpts) -> Result<PathBuf, String> {
    let ctx = |e: String| format!("{}: {e}", path.display());

    if opts.max_dim == Some(0) {
        return Err(ctx("max_dim must be at least 1".to_string()));
    }

    // Guess the real format from the file contents, not the extension,
    // so misnamed files still decode. EXIF orientation is applied so
    // phone photos are not re-encoded sideways.
    let img = load_image_oriented(path).map_err(ctx)?;

    let img = match opts.max_dim {
        Some(max) if img.width() > max || img.height() > max => {
            img.resize(max, max, FilterType::Triangle)
        }
        _ => img,
    };

    let original_format = ImgFormat::from_path(path);
    let target = opts.format.or(original_format).unwrap_or(ImgFormat::Png);
    let only_format_change =
        opts.max_dim.is_none() && opts.format.is_some() && opts.format != original_format;

    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "image".to_string());
    let base = if only_format_change { stem } else { format!("{stem}_resized") };
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    let (out_path, file) = reserve_unique(&dir, &base, target.ext()).map_err(|e| ctx(e))?;
    let mut writer = BufWriter::new(file);
    let encode_result = encode_image(&img, target, opts.quality, &mut writer)
        .and_then(|()| writer.flush().map_err(|e| e.to_string()));
    drop(writer);
    match encode_result {
        Ok(()) => Ok(out_path),
        Err(e) => {
            let _ = fs::remove_file(&out_path); // never leave a partial file
            Err(ctx(e))
        }
    }
}

fn encode_image(
    img: &DynamicImage,
    format: ImgFormat,
    quality: u8,
    writer: &mut BufWriter<File>,
) -> Result<(), String> {
    match format {
        ImgFormat::Jpeg => {
            // JPEG has no alpha: flatten to rgb8 first (transparent pixels
            // become black, matching image::DynamicImage::to_rgb8).
            let rgb = img.to_rgb8();
            let mut encoder = JpegEncoder::new_with_quality(&mut *writer, quality.clamp(1, 100));
            encoder.encode_image(&rgb).map_err(|e| e.to_string())
        }
        ImgFormat::Png => img
            .write_with_encoder(PngEncoder::new(&mut *writer))
            .map_err(|e| e.to_string()),
        ImgFormat::Bmp => img
            .write_with_encoder(BmpEncoder::new(&mut *writer))
            .map_err(|e| e.to_string()),
        ImgFormat::Webp => {
            // Lossless only in the `image` crate; needs rgb8/rgba8 input.
            // Any encoder failure is reported per-file by the caller.
            let rgba = img.to_rgba8();
            rgba.write_with_encoder(WebPEncoder::new_lossless(&mut *writer))
                .map_err(|e| e.to_string())
        }
    }
}

/// Atomically reserve `<dir>/<base>.<ext>`, or `<base>-1.<ext>`, `-2`, …
/// whichever is free, returning the path and its open (empty) file.
/// This is what guarantees outputs never overwrite an existing file.
fn reserve_unique(dir: &Path, base: &str, ext: &str) -> Result<(PathBuf, File), String> {
    for n in 0..10_000u32 {
        let name = if n == 0 {
            format!("{base}.{ext}")
        } else {
            format!("{base}-{n}.{ext}")
        };
        let candidate = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", candidate.display())),
        }
    }
    Err(format!("too many existing copies of {base}.{ext}"))
}

// ---------------------------------------------------------------------------
// 2. PDF first-page preview
// ---------------------------------------------------------------------------

/// True if a PDF renderer (`pdftoppm` from poppler-utils, or `mutool`)
/// is on `PATH`. Cheap PATH scan; safe to call when building a context
/// menu, but cache the answer rather than calling it per frame.
pub fn pdf_preview_available() -> bool {
    which("pdftoppm").is_some() || which("mutool").is_some()
}

/// Render the first page of `pdf` to a PNG and return its path.
///
/// The PNG is cached under `~/.cache/astro-files/pdf/` (honouring
/// `XDG_CACHE_HOME`), keyed by a hash of the PDF's path plus its mtime,
/// size and the requested `max_dim`, so repeat previews are instant and
/// an edited PDF re-renders. A cache hit is returned even if the renderer
/// has since been uninstalled.
///
/// Rendering tries, in order:
///   `pdftoppm -png -f 1 -l 1 -scale-to <cap> -singlefile <pdf> <prefix>`
///   `mutool draw -o <out.png> -r 110 <pdf> 1`
/// The render itself is capped (`-scale-to`, at most
/// [`MAX_PDF_PREVIEW_DIM`] px per side; `max_dim == 0` means that cap),
/// so a page with a huge MediaBox cannot produce an enormous PNG that
/// only gets downscaled after decoding. A rendered page larger than
/// `max_dim` (mutool path) is downscaled, and an absurdly large render
/// is refused rather than handed to a decoder. The cache dir is private
/// (0700) and cached PNGs are 0600. If neither tool exists the error is
/// exactly
/// `"Install poppler-utils for PDF previews"` so the UI can show it as-is.
///
/// Blocks while the external tool runs (30 s timeout, then it is killed) —
/// call from a background thread.
/// Hard cap on rendered preview size per side, whatever `max_dim` asks.
pub const MAX_PDF_PREVIEW_DIM: u32 = 4096;

/// Effective `-scale-to` value: the requested size, capped; 0 = the cap.
fn pdf_scale_to(max_dim: u32) -> u32 {
    if max_dim == 0 {
        MAX_PDF_PREVIEW_DIM
    } else {
        max_dim.min(MAX_PDF_PREVIEW_DIM)
    }
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot make {} private: {e}", dir.display()))
}
#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

#[cfg(unix)]
fn make_private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn make_private_file(_path: &Path) {}

pub fn pdf_first_page_png(pdf: &Path, max_dim: u32) -> Result<PathBuf, String> {
    let meta = fs::metadata(pdf)
        .map_err(|e| format!("{}: {e}", pdf.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a file", pdf.display()));
    }

    let cache_dir = pdf_cache_dir();
    if let Some(app_cache) = cache_dir.parent() {
        ensure_private_dir(app_cache)?;
    }
    ensure_private_dir(&cache_dir)?;

    let cache_path = cache_dir.join(pdf_cache_name(pdf, &meta, max_dim));
    if let Ok(m) = fs::metadata(&cache_path) {
        if m.is_file() && m.len() > 0 {
            make_private_file(&cache_path); // tighten pre-fix cache files
            return Ok(cache_path);
        }
    }

    let pdftoppm = which("pdftoppm");
    let mutool = which("mutool");
    if pdftoppm.is_none() && mutool.is_none() {
        return Err("Install poppler-utils for PDF previews".to_string());
    }

    // Render into a unique temp file inside the cache dir, then rename into
    // place, so a failed/killed render never poisons the cache.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_png = cache_dir.join(format!("{uniq}.png"));
    let tmp_prefix = cache_dir.join(&uniq); // pdftoppm appends ".png" itself

    let mut errors: Vec<String> = Vec::new();
    let mut rendered = false;

    if let Some(tool) = &pdftoppm {
        let mut cmd = Command::new(tool);
        cmd.args(["-png", "-f", "1", "-l", "1", "-scale-to", &pdf_scale_to(max_dim).to_string(), "-singlefile"])
            .arg(pdf)
            .arg(&tmp_prefix);
        match run_tool(&mut cmd) {
            Ok(()) if non_empty_file(&tmp_png) => rendered = true,
            Ok(()) => errors.push("pdftoppm produced no output".to_string()),
            Err(e) => errors.push(format!("pdftoppm: {e}")),
        }
    }
    if !rendered {
        if let Some(tool) = &mutool {
            let mut cmd = Command::new(tool);
            cmd.arg("draw").arg("-o").arg(&tmp_png).args(["-r", "110"]).arg(pdf).arg("1");
            match run_tool(&mut cmd) {
                Ok(()) if non_empty_file(&tmp_png) => rendered = true,
                Ok(()) => errors.push("mutool produced no output".to_string()),
                Err(e) => errors.push(format!("mutool: {e}")),
            }
        }
    }
    if !rendered {
        let _ = fs::remove_file(&tmp_png);
        return Err(format!("{}: {}", pdf.display(), errors.join("; ")));
    }

    make_private_file(&tmp_png);
    // Refuse an absurd render (huge MediaBox via the uncapped mutool
    // path) instead of caching it for a decoder to choke on. Checked
    // from the PNG header, before any decode.
    match image::image_dimensions(&tmp_png) {
        Ok((w, h)) if w <= 8192 && h <= 8192 && w as u64 * h as u64 <= 64_000_000 => {}
        Ok((w, h)) => {
            let _ = fs::remove_file(&tmp_png);
            return Err(format!("{}: rendered page is unreasonably large ({w}x{h})", pdf.display()));
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_png);
            return Err(format!("{}: {e}", pdf.display()));
        }
    }

    // Downscale to max_dim if needed (mutool renders at fixed DPI); if
    // that fails, fall back to the capped render rather than no preview.
    let effective = pdf_scale_to(max_dim);
    let final_tmp = match downscale_png(&tmp_png, effective) {
        Ok(Some(scaled)) => scaled,
        _ => tmp_png.clone(),
    };

    match fs::rename(&final_tmp, &cache_path) {
        Ok(()) => {
            if final_tmp != tmp_png {
                let _ = fs::remove_file(&tmp_png);
            }
            Ok(cache_path)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_png);
            if final_tmp != tmp_png {
                let _ = fs::remove_file(&final_tmp);
            }
            // Another thread may have won the race and filled the cache.
            if non_empty_file(&cache_path) {
                Ok(cache_path)
            } else {
                Err(format!("cannot store preview in {}: {e}", cache_path.display()))
            }
        }
    }
}

fn pdf_cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("astro-files").join("pdf");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("astro-files").join("pdf");
        }
    }
    std::env::temp_dir().join("astro-files").join("pdf")
}

/// Cache file name: FNV-1a hash of the (canonicalised) path, plus mtime,
/// size and max_dim — so editing the PDF or asking for a different size
/// yields a different cache entry.
fn pdf_cache_name(pdf: &Path, meta: &fs::Metadata, max_dim: u32) -> String {
    let canonical = fs::canonicalize(pdf).unwrap_or_else(|_| pdf.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
    for byte in canonical.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{hash:016x}-{mtime_ns}-{}-{max_dim}.png", meta.len())
}

fn non_empty_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

/// If the PNG at `path` exceeds `max_dim`, write a downscaled copy next to
/// it and return that path; `Ok(None)` if it already fits.
fn downscale_png(path: &Path, max_dim: u32) -> Result<Option<PathBuf>, String> {
    let (w, h) = image::image_dimensions(path).map_err(|e| e.to_string())?;
    if w as u64 * h as u64 > 64_000_000 {
        return Err("rendered page is unreasonably large".to_string());
    }
    if w <= max_dim && h <= max_dim {
        return Ok(None);
    }
    let img = image::open(path).map_err(|e| e.to_string())?;
    let scaled = img.resize(max_dim, max_dim, FilterType::Triangle);
    let out = path.with_extension("scaled.png");
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new().write(true).create(true).truncate(true).mode(0o600)
                .open(&out).map_err(|e| e.to_string())?
        }
        #[cfg(not(unix))]
        {
            File::create(&out).map_err(|e| e.to_string())?
        }
    };
    let mut writer = BufWriter::new(file);
    scaled
        .write_with_encoder(PngEncoder::new(&mut writer))
        .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok(Some(out))
}

/// Run a renderer with a 30 s timeout. On failure the error carries the
/// tool's (trimmed, truncated) stderr when available.
fn run_tool(cmd: &mut Command) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    // Drain stderr on a side thread so a chatty tool cannot deadlock
    // against a full pipe while we poll for exit.
    let stderr_thread = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            // Drain fully (so the tool cannot block on a full pipe) but
            // only keep the last 8 KiB — a spewing tool must not eat RAM.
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

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(t) = stderr_thread {
                        let _ = t.join();
                    }
                    return Err("timed out after 30s".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    let stderr = stderr_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        let detail = stderr.trim();
        let detail: String = detail.chars().take(300).collect();
        if detail.is_empty() {
            Err(format!("exited with {status}"))
        } else {
            Err(detail)
        }
    }
}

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

// ---------------------------------------------------------------------------
// 3. Folder-size cache
// ---------------------------------------------------------------------------

/// Look up a folder's cached size. Returns `Some(bytes)` only if an entry
/// exists and is younger than `ttl`; otherwise `None`, signalling the
/// caller to recompute (in the background) via [`compute_dir_size`] and
/// then insert `(size, SystemTime::now())` into `cache`.
///
/// A stale entry is left in the map, so the caller can still peek at the
/// old value to display while the fresh one is being computed. An entry
/// timestamped in the future (clock moved backwards) counts as fresh.
pub fn dir_size_cached(
    path: &Path,
    cache: &mut HashMap<PathBuf, (u64, SystemTime)>,
    ttl: Duration,
) -> Option<u64> {
    let &(size, stored_at) = cache.get(path)?;
    match SystemTime::now().duration_since(stored_at) {
        Ok(age) if age >= ttl => None,
        _ => Some(size),
    }
}

/// Total size in bytes of everything under `path`, recursively.
///
/// Symlinks are never followed and contribute 0 (so a link to a huge file
/// or a parent directory cannot inflate or loop the count). Unreadable
/// entries are silently skipped. A plain file returns its own length;
/// a missing path or a symlink returns 0. Hard-linked files are counted
/// once per link. Iterative (explicit stack), so deep trees cannot
/// overflow the call stack — but it still walks the whole tree, so call
/// it from a background thread for large folders.
pub fn compute_dir_size(path: &Path) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }

    let mut total: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            // DirEntry::file_type does not follow symlinks.
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                continue;
            } else if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                if let Ok(m) = entry.metadata() {
                    total = total.saturating_add(m.len());
                }
            }
            // Sockets/FIFOs/devices contribute nothing.
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicU64;

    /// Unique temp directory, removed on drop.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "astro-media-test-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_png(path: &Path, w: u32, h: u32) {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        img.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    #[test]
    fn batch_resize_png_keeps_aspect_and_never_overwrites() {
        let tmp = TempDir::new("resize");
        let src = tmp.path().join("photo.png");
        write_test_png(&src, 200, 100);

        let progress: RefCell<Vec<(usize, usize)>> = RefCell::new(Vec::new());
        let opts = BatchOpts { max_dim: Some(50), format: None, quality: 85 };
        let results = batch_convert(&[src.clone()], &opts, &|done, total| {
            progress.borrow_mut().push((done, total));
        });

        let out = results.into_iter().next().unwrap().unwrap();
        assert_eq!(out, tmp.path().join("photo_resized.png"));
        assert_eq!(image::image_dimensions(&out).unwrap(), (50, 25));
        assert_eq!(*progress.borrow(), vec![(1, 1)]);

        // Second run must not overwrite the first output.
        let results = batch_convert(&[src], &opts, &|_, _| {});
        let out2 = results.into_iter().next().unwrap().unwrap();
        assert_eq!(out2, tmp.path().join("photo_resized-1.png"));
        assert_eq!(image::image_dimensions(&out2).unwrap(), (50, 25));
    }

    #[test]
    fn batch_format_convert_png_to_jpeg_and_bmp() {
        let tmp = TempDir::new("convert");
        let src = tmp.path().join("pic.png");
        write_test_png(&src, 200, 100);

        // Format-only change: <stem>.<ext>, dimensions untouched.
        let opts = BatchOpts { max_dim: None, format: Some(ImgFormat::Jpeg), quality: 90 };
        let out = batch_convert(&[src.clone()], &opts, &|_, _| {})
            .into_iter().next().unwrap().unwrap();
        assert_eq!(out, tmp.path().join("pic.jpg"));
        assert_eq!(image::image_dimensions(&out).unwrap(), (200, 100));
        let bytes = fs::read(&out).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG magic bytes");

        let opts = BatchOpts { max_dim: Some(40), format: Some(ImgFormat::Bmp), quality: 85 };
        let out = batch_convert(&[src], &opts, &|_, _| {})
            .into_iter().next().unwrap().unwrap();
        assert_eq!(out, tmp.path().join("pic_resized.bmp"));
        assert_eq!(image::image_dimensions(&out).unwrap(), (40, 20));
    }

    #[test]
    fn batch_webp_either_works_or_fails_gracefully() {
        let tmp = TempDir::new("webp");
        let src = tmp.path().join("pic.png");
        write_test_png(&src, 60, 30);
        let opts = BatchOpts { max_dim: None, format: Some(ImgFormat::Webp), quality: 85 };
        match batch_convert(&[src], &opts, &|_, _| {}).into_iter().next().unwrap() {
            Ok(out) => {
                assert_eq!(out, tmp.path().join("pic.webp"));
                let bytes = fs::read(&out).unwrap();
                assert_eq!(&bytes[..4], b"RIFF");
                assert_eq!(&bytes[8..12], b"WEBP");
            }
            Err(e) => {
                // Graceful failure is acceptable, but no partial file may remain.
                assert!(!e.is_empty());
                assert!(!tmp.path().join("pic.webp").exists());
            }
        }
    }

    #[test]
    fn batch_bad_files_error_but_do_not_stop_the_batch() {
        let tmp = TempDir::new("bad");
        let good = tmp.path().join("good.png");
        write_test_png(&good, 20, 10);
        let not_image = tmp.path().join("notes.txt");
        fs::write(&not_image, b"hello").unwrap();
        let missing = tmp.path().join("missing.png");

        let opts = BatchOpts::default();
        let results = batch_convert(&[not_image, good, missing], &opts, &|_, _| {});
        assert_eq!(results.len(), 3);
        assert!(results[0].is_err());
        assert!(results[1].is_ok());
        assert!(results[2].is_err());

        // Empty batch: no results, no progress calls.
        let calls = RefCell::new(0);
        let results = batch_convert(&[], &opts, &|_, _| *calls.borrow_mut() += 1);
        assert!(results.is_empty());
        assert_eq!(*calls.borrow(), 0);
    }

    /// A minimal but fully valid one-page PDF (200×200 pt, red square),
    /// with a correct xref table so poppler/mutool render it happily.
    fn minimal_pdf() -> Vec<u8> {
        let content = "1 0 0 rg 20 20 160 160 re f\n";
        let objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] \
             /Contents 4 0 R /Resources << >> >>"
                .to_string(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
        }
        let xref_at = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn pdf_first_page_preview_or_graceful_error() {
        let tmp = TempDir::new("pdf");
        let pdf = tmp.path().join("doc.pdf");
        fs::write(&pdf, minimal_pdf()).unwrap();

        if pdf_preview_available() {
            // -scale-to caps the render itself at max_dim.
            let png = pdf_first_page_png(&pdf, 100).unwrap();
            assert!(png.exists());
            let bytes = fs::read(&png).unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "PNG magic bytes");
            assert_eq!(image::image_dimensions(&png).unwrap(), (100, 100));

            // Cache hit: same path back.
            assert_eq!(pdf_first_page_png(&pdf, 100).unwrap(), png);
            // Different max_dim: different cache entry, correctly sized.
            let small = pdf_first_page_png(&pdf, 50).unwrap();
            assert_ne!(small, png);
            assert_eq!(image::image_dimensions(&small).unwrap(), (50, 50));
            // max_dim 0 is capped, not unbounded; cache is private.
            let capped = pdf_first_page_png(&pdf, 0).unwrap();
            let (w, h) = image::image_dimensions(&capped).unwrap();
            assert!(w <= MAX_PDF_PREVIEW_DIM && h <= MAX_PDF_PREVIEW_DIM, "{w}x{h}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&capped).unwrap().permissions().mode() & 0o777, 0o600);
                assert_eq!(
                    fs::metadata(capped.parent().unwrap()).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        } else {
            let err = pdf_first_page_png(&pdf, 100).unwrap_err();
            assert_eq!(err, "Install poppler-utils for PDF previews");
        }

        // Missing file is an error regardless of tooling.
        assert!(pdf_first_page_png(&tmp.path().join("nope.pdf"), 100).is_err());
    }

    #[test]
    fn dir_size_recursive_no_symlink_follow() {
        let tmp = TempDir::new("dirsize");
        fs::write(tmp.path().join("a.txt"), [0u8; 10]).unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(sub.join("deep")).unwrap();
        fs::write(sub.join("b.txt"), [0u8; 20]).unwrap();
        fs::write(sub.join("deep").join("c.txt"), [0u8; 5]).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("a.txt"), tmp.path().join("link.txt"))
                .unwrap();
            std::os::unix::fs::symlink(&sub, tmp.path().join("linkdir")).unwrap();
            // A symlink loop must not hang or inflate the count.
            std::os::unix::fs::symlink(tmp.path(), sub.join("loop")).unwrap();
        }

        assert_eq!(compute_dir_size(tmp.path()), 35);
        assert_eq!(compute_dir_size(&tmp.path().join("a.txt")), 10);
        assert_eq!(compute_dir_size(&tmp.path().join("missing")), 0);
    }

    #[test]
    fn dir_size_cache_ttl() {
        let dir = PathBuf::from("/some/folder");
        let mut cache: HashMap<PathBuf, (u64, SystemTime)> = HashMap::new();

        // Missing entry -> recompute.
        assert_eq!(dir_size_cached(&dir, &mut cache, Duration::from_secs(60)), None);

        // Fresh entry -> served from cache.
        cache.insert(dir.clone(), (1234, SystemTime::now()));
        assert_eq!(dir_size_cached(&dir, &mut cache, Duration::from_secs(60)), Some(1234));

        // Stale entry -> None (but left in the map for display-while-recomputing).
        cache.insert(dir.clone(), (1234, SystemTime::now() - Duration::from_secs(3600)));
        assert_eq!(dir_size_cached(&dir, &mut cache, Duration::from_secs(60)), None);
        assert!(cache.contains_key(&dir));
        // ...and a generous TTL would still accept it.
        assert_eq!(dir_size_cached(&dir, &mut cache, Duration::from_secs(7200)), Some(1234));
    }

    #[test]
    fn exif_orientation_applied_in_batch_convert() {
        let td = TempDir::new("exif");
        // 4x2 JPEG, then splice in an EXIF APP1 segment with orientation 6
        // (rotate 90 CW): a correct convert produces a 2x4 image.
        let img = image::RgbImage::from_fn(4, 2, |_, _| image::Rgb([200, 30, 30]));
        let src = td.path().join("photo.jpg");
        img.save_with_format(&src, image::ImageFormat::Jpeg).unwrap();
        let jpeg = fs::read(&src).unwrap();
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II*\0\x08\0\0\0"); // little-endian, IFD0 at 8
        tiff.extend_from_slice(&1u16.to_le_bytes()); // one entry
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count
        tiff.extend_from_slice(&6u16.to_le_bytes()); // value = 6
        tiff.extend_from_slice(&0u16.to_le_bytes()); // padding
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        let mut app1: Vec<u8> = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let mut spliced = jpeg[..2].to_vec();
        spliced.extend_from_slice(&app1);
        spliced.extend_from_slice(&jpeg[2..]);
        fs::write(&src, &spliced).unwrap();

        let opts = BatchOpts { max_dim: None, format: Some(ImgFormat::Png), quality: 85 };
        let results = batch_convert(&[src], &opts, &|_, _| {});
        let out = results.into_iter().next().unwrap().unwrap();
        assert_eq!(image::image_dimensions(&out).unwrap(), (2, 4), "EXIF orientation 6 must rotate the output");
    }

    #[test]
    fn pdf_scale_to_is_capped() {
        assert_eq!(pdf_scale_to(100), 100);
        assert_eq!(pdf_scale_to(900), 900);
        assert_eq!(pdf_scale_to(0), MAX_PDF_PREVIEW_DIM);
        assert_eq!(pdf_scale_to(u32::MAX), MAX_PDF_PREVIEW_DIM);
    }
}
