//! Read-only ZIP / tar / tar.gz browsing + safe extraction.
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub inner: String, // posix-style inner path, no leading /
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<i64>, // unix secs
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArchiveKind { Zip, Tar, TarGz, Ext }

pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    if name.ends_with(".zip") { Some(ArchiveKind::Zip) }
    else if name.ends_with(".tar.gz") || name.ends_with(".tgz") { Some(ArchiveKind::TarGz) }
    else if name.ends_with(".tar") { Some(ArchiveKind::Tar) }
    else if name.ends_with(".7z") || name.ends_with(".rar") || name.ends_with(".iso") { Some(ArchiveKind::Ext) }
    else { None }
}
pub fn is_archive(path: &Path) -> bool { archive_kind(path).is_some() }

fn clean_inner(name: &str) -> Option<String> {
    let n = name.replace('\\', "/");
    // Reject traversal in listings too (never present unsafe entries as openable).
    // "." and empty components are folded away so listing, children() and
    // extraction all agree on one canonical inner path.
    let mut parts: Vec<&str> = Vec::new();
    for c in n.split('/') {
        match c {
            "" | "." => {}
            ".." => return None,
            _ => parts.push(c),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

pub fn list_archive(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    match archive_kind(path).ok_or("not a supported archive")? {
        ArchiveKind::Zip => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
            let mut out = Vec::with_capacity(ar.len());
            for i in 0..ar.len() {
                let e = ar.by_index(i).map_err(|e| e.to_string())?;
                let raw = e.name().map_err(|e| e.to_string())?.to_string();
                let is_dir = e.is_dir() || raw.ends_with('/');
                if let Some(inner) = clean_inner(&raw) {
                    out.push(ArchiveEntry { inner, is_dir, size: e.size(), modified: None });
                }
            }
            Ok(out)
        }
        ArchiveKind::Ext => {
            // 7z/RAR/ISO via 7z/bsdtar CLI (media2), graceful install hint.
            let entries = crate::media2::list_ext_archive(path)?;
            Ok(entries.into_iter().filter_map(|e| clean_inner(&e.name).map(|inner| ArchiveEntry { inner, is_dir: e.is_dir, size: e.size, modified: e.modified })).collect())
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let reader: Box<dyn Read> = if archive_kind(path) == Some(ArchiveKind::TarGz) {
                Box::new(flate2::read::GzDecoder::new(f))
            } else { Box::new(f) };
            let mut ar = tar::Archive::new(reader);
            let mut out = Vec::new();
            for entry in ar.entries().map_err(|e| e.to_string())? {
                let e = entry.map_err(|e| e.to_string())?;
                let raw = e.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
                let is_dir = e.header().entry_type().is_dir() || raw.ends_with('/');
                if let Some(inner) = clean_inner(&raw) {
                    out.push(ArchiveEntry { inner, is_dir, size: e.size(), modified: e.header().mtime().ok().map(|v| v as i64) });
                }
            }
            Ok(out)
        }
    }
}

/// Direct children of `inner_dir` ("" = archive root), synthesizing folders.
pub fn children(entries: &[ArchiveEntry], inner_dir: &str) -> Vec<ArchiveEntry> {
    let prefix = if inner_dir.is_empty() { String::new() } else { format!("{inner_dir}/") };
    let mut out: Vec<ArchiveEntry> = Vec::new();
    let mut seen_dirs = std::collections::HashSet::new();
    for e in entries {
        let Some(rest) = e.inner.strip_prefix(&prefix) else { continue };
        if rest.is_empty() { continue; }
        match rest.split_once('/') {
            Some((dir, _)) => {
                if seen_dirs.insert(dir.to_string()) {
                    out.push(ArchiveEntry { inner: format!("{prefix}{dir}"), is_dir: true, size: 0, modified: None });
                }
            }
            None => {
                // Dedupe files as well as folders: archives with duplicate
                // entries must not show the same row twice.
                if seen_dirs.insert(rest.to_string()) { out.push(e.clone()); }
            }
        }
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.inner.to_lowercase().cmp(&b.inner.to_lowercase())));
    out
}

fn safe_join(dest: &Path, inner: &str) -> Option<PathBuf> {
    let mut out = dest.to_path_buf();
    for comp in Path::new(inner).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            _ => return None, // .., /, prefix
        }
    }
    if out.starts_with(dest) { Some(out) } else { None }
}

const MAX_TOTAL_EXTRACT: u64 = 20 * 1024 * 1024 * 1024; // zip-bomb guard
const MAX_RATIO: u64 = 200;
/// Cap for opening a single entry into the temp cache.
const MAX_ENTRY_TEMP: u64 = 4 * 1024 * 1024 * 1024;

/// Create the parent folders of `out` (which must be under `dest`), refusing
/// to pass through a symlinked folder inside the destination — a planted or
/// previously-extracted link must not redirect writes outside `dest`.
/// (`dest` itself may be a symlink; that is the user's chosen folder.)
fn ensure_safe_parent(dest: &Path, out: &Path) -> Result<(), String> {
    let rel = out.strip_prefix(dest).map_err(|_| "entry escapes destination".to_string())?;
    let mut cur = dest.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(format!("refusing to extract through a link inside the destination: {}", cur.display()));
            }
            Ok(md) if !md.is_dir() => {
                return Err(format!("{} exists and is not a folder", cur.display()));
            }
            Ok(_) => {}
            Err(_) => fs::create_dir(&cur).map_err(|e| e.to_string())?,
        }
    }
    Ok(())
}

/// Open `out` for extraction without following a pre-existing symlink there:
/// a link at the exact output path is removed and replaced by a real file.
fn create_extract_file(dest: &Path, out: &Path) -> Result<fs::File, String> {
    ensure_safe_parent(dest, out)?;
    if let Ok(md) = fs::symlink_metadata(out) {
        if md.file_type().is_symlink() {
            fs::remove_file(out).map_err(|e| e.to_string())?;
        } else if md.is_dir() {
            return Err(format!("{} is a folder", out.display()));
        }
    }
    fs::File::create(out).map_err(|e| e.to_string())
}

/// Copy at most `cap` bytes; error (having written at most cap+1) if the
/// source yields more than the cap — header sizes can lie, this cannot.
fn copy_capped(r: &mut dyn Read, w: &mut dyn Write, cap: u64) -> Result<u64, String> {
    let n = std::io::copy(&mut r.take(cap.saturating_add(1)), w).map_err(|e| e.to_string())?;
    if n > cap { return Err("archive entry is larger than the safety limit — stopped".into()); }
    Ok(n)
}

pub fn extract_archive(path: &Path, dest: &Path) -> Result<usize, String> {
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let compressed = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut total: u64 = 0; let mut count = 0usize;
    match archive_kind(path).ok_or("not a supported archive")? {
        ArchiveKind::Ext => {
            return crate::media2::extract_ext_archive(path, dest);
        }
        ArchiveKind::Zip => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
            for i in 0..ar.len() {
                let mut e = ar.by_index(i).map_err(|e| e.to_string())?;
                let raw = e.name().map_err(|e| e.to_string())?.to_string();
                let Some(inner) = clean_inner(&raw) else { continue };
                // Skip symlinks (unix mode symlink bits).
                if let Some(mode) = e.unix_mode() { if mode & 0o170000 == 0o120000 { continue; } }
                let Some(out) = safe_join(dest, &inner) else { continue };
                if e.is_dir() || raw.ends_with('/') {
                    ensure_safe_parent(dest, &out)?;
                    if fs::symlink_metadata(&out).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                        return Err(format!("refusing to extract through a link inside the destination: {}", out.display()));
                    }
                    fs::create_dir_all(&out).map_err(|e| e.to_string())?; continue;
                }
                total = total.saturating_add(e.size());
                if total > MAX_TOTAL_EXTRACT || (compressed > 0 && total / compressed.max(1) > MAX_RATIO && total > 100 * 1024 * 1024) {
                    return Err("archive looks like a zip bomb — extraction stopped".into());
                }
                let mut w = create_extract_file(dest, &out)?;
                copy_capped(&mut e, &mut w, MAX_TOTAL_EXTRACT)?;
                count += 1;
            }
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let reader: Box<dyn Read> = if archive_kind(path) == Some(ArchiveKind::TarGz) {
                Box::new(flate2::read::GzDecoder::new(f))
            } else { Box::new(f) };
            let mut ar = tar::Archive::new(reader);
            for entry in ar.entries().map_err(|e| e.to_string())? {
                let mut e = entry.map_err(|e| e.to_string())?;
                let ty = e.header().entry_type();
                if ty.is_symlink() || ty.is_hard_link() || ty.is_character_special() || ty.is_block_special() || ty.is_fifo() { continue; }
                let raw = e.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
                let Some(inner) = clean_inner(&raw) else { continue };
                let Some(out) = safe_join(dest, &inner) else { continue };
                if ty.is_dir() {
                    ensure_safe_parent(dest, &out)?;
                    if fs::symlink_metadata(&out).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                        return Err(format!("refusing to extract through a link inside the destination: {}", out.display()));
                    }
                    fs::create_dir_all(&out).map_err(|e| e.to_string())?; continue;
                }
                if !ty.is_file() { continue; }
                total = total.saturating_add(e.size());
                if total > MAX_TOTAL_EXTRACT { return Err("archive too large — extraction stopped".into()); }
                let mut w = create_extract_file(dest, &out)?;
                copy_capped(&mut e, &mut w, MAX_TOTAL_EXTRACT)?;
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Extract one entry to a temp cache file (for opening). Returns path.
pub fn extract_entry_to_temp(path: &Path, inner: &str) -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home_dir().join(".cache"))
        .join("astro-files").join("archive-open");
    let name = Path::new(inner).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    // Unique per (archive, entry): two archives containing "report.pdf" must
    // not overwrite each other's opened copy in the shared cache.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for b in canon.as_os_str().as_encoded_bytes().iter().chain(inner.as_bytes()) {
        hash ^= u64::from(*b); hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let out = base.join(format!("{hash:016x}-{name}"));
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    // Never write through a planted symlink in the cache.
    if fs::symlink_metadata(&out).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        fs::remove_file(&out).map_err(|e| e.to_string())?;
    }
    match archive_kind(path).ok_or("not a supported archive")? {
        ArchiveKind::Ext => {
            let tmp = base.join("ext-extract");
            let _ = fs::remove_dir_all(&tmp);
            crate::media2::extract_ext_archive(path, &tmp)?;
            let src = safe_join(&tmp, inner).ok_or("unsafe entry")?;
            let mut r = fs::File::open(&src).map_err(|e| e.to_string())?;
            let mut w = fs::File::create(&out).map_err(|e| e.to_string())?;
            if let Err(e) = copy_capped(&mut r, &mut w, MAX_ENTRY_TEMP) {
                drop(w); let _ = fs::remove_file(&out); return Err(e);
            }
        }
        ArchiveKind::Zip => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let mut ar = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
            let mut found = false;
            for i in 0..ar.len() {
                let mut e = ar.by_index(i).map_err(|e| e.to_string())?;
                let raw = e.name().map_err(|e| e.to_string())?.to_string();
                if clean_inner(&raw).as_deref() == Some(inner) {
                    let mut w = fs::File::create(&out).map_err(|e| e.to_string())?;
                    if let Err(err) = copy_capped(&mut e, &mut w, MAX_ENTRY_TEMP) {
                        drop(w); let _ = fs::remove_file(&out); return Err(err);
                    }
                    found = true; break;
                }
            }
            if !found { return Err("entry not found".into()); }
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            let f = fs::File::open(path).map_err(|e| e.to_string())?;
            let reader: Box<dyn Read> = if archive_kind(path) == Some(ArchiveKind::TarGz) {
                Box::new(flate2::read::GzDecoder::new(f))
            } else { Box::new(f) };
            let mut ar = tar::Archive::new(reader);
            let mut found = false;
            for entry in ar.entries().map_err(|e| e.to_string())? {
                let mut e = entry.map_err(|e| e.to_string())?;
                let raw = e.path().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
                if clean_inner(&raw).as_deref() == Some(inner) {
                    let mut w = fs::File::create(&out).map_err(|e| e.to_string())?;
                    if let Err(err) = copy_capped(&mut e, &mut w, MAX_ENTRY_TEMP) {
                        drop(w); let _ = fs::remove_file(&out); return Err(err);
                    }
                    found = true; break;
                }
            }
            if !found { return Err("entry not found".into()); }
        }
    }
    Ok(out)
}

/// Create a .zip from paths (stored in dest dir). Simple, deflate.
pub fn create_zip(sources: &[PathBuf], dest_zip: &Path) -> Result<(), String> {
    if sources.is_empty() { return Err("nothing to compress".into()); }
    // Validate before touching the destination: a failed zip must not
    // truncate an existing file, and the zip must not contain itself.
    let dest_abs = crate::engine::resolved(dest_zip);
    for s in sources {
        let md = fs::symlink_metadata(s).map_err(|e| format!("{}: {e}", s.display()))?;
        let s_abs = crate::engine::resolved(s);
        if dest_abs == s_abs || (md.is_dir() && dest_abs.starts_with(&s_abs)) {
            return Err("the zip file cannot be inside the folder being compressed".into());
        }
    }
    let tmp = {
        let mut t = dest_zip.as_os_str().to_os_string();
        t.push(format!(".astro-zip-{}", std::process::id()));
        PathBuf::from(t)
    };
    let _ = fs::remove_file(&tmp);
    let f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| e.to_string())?;
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    fn add(zw: &mut zip::ZipWriter<fs::File>, src: &Path, arc: &str, opts: zip::write::SimpleFileOptions) -> Result<(), String> {
        let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            zw.add_directory(format!("{arc}/"), opts).map_err(|e| e.to_string())?;
            for e in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
                add(zw, &e.path(), &format!("{arc}/{}", e.file_name().to_string_lossy()), opts)?;
            }
        } else if meta.is_file() {
            zw.start_file(arc, opts).map_err(|e| e.to_string())?;
            let mut r = fs::File::open(src).map_err(|e| e.to_string())?;
            std::io::copy(&mut r, zw).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    let result = (|| -> Result<(), String> {
        for s in sources {
            let name = s.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
            add(&mut zw, s, &name, opts)?;
        }
        zw.finish().map_err(|e| e.to_string())?;
        Ok(())
    })();
    match result {
        Ok(()) => fs::rename(&tmp, dest_zip).map_err(|e| { let _ = fs::remove_file(&tmp); e.to_string() }),
        Err(e) => { let _ = fs::remove_file(&tmp); Err(e) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("astro-arc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d); fs::create_dir_all(&d).unwrap(); d
    }
    #[test]
    fn zip_list_children_extract() {
        let base = tmp("zip");
        let src = base.join("src"); fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/b.txt"), b"world").unwrap();
        let z = base.join("test.zip");
        create_zip(&[src], &z).unwrap();
        let entries = list_archive(&z).unwrap();
        let root = children(&entries, "");
        assert_eq!(root.len(), 1); assert!(root[0].is_dir);
        let inner = children(&entries, "src");
        assert_eq!(inner.len(), 2);
        let dest = base.join("out");
        let n = extract_archive(&z, &dest).unwrap();
        assert_eq!(n, 2);
        assert_eq!(fs::read_to_string(dest.join("src/sub/b.txt")).unwrap(), "world");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn extract_safety_rejects_traversal() {
        assert!(safe_join(Path::new("/tmp/out"), "../evil").is_none());
        assert!(safe_join(Path::new("/tmp/out"), "/etc/passwd").is_none());
        assert!(safe_join(Path::new("/tmp/out"), "a/b.txt").is_some());
        assert!(clean_inner("../evil").is_none());
        assert!(clean_inner("/abs/path").as_deref() == Some("abs/path"));
    }
    #[test]
    fn targz_list_and_extract() {
        let base = tmp("tgz");
        let tgz = base.join("test.tar.gz");
        {
            let f = fs::File::create(&tgz).unwrap();
            let gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut tb = tar::Builder::new(gz);
            let data = b"tar hello";
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64); hdr.set_mode(0o644); hdr.set_cksum();
            tb.append_data(&mut hdr, "hello.txt", &data[..]).unwrap();
            tb.finish().unwrap();
        }
        let entries = list_archive(&tgz).unwrap();
        assert_eq!(entries.len(), 1);
        let dest = base.join("out");
        assert_eq!(extract_archive(&tgz, &dest).unwrap(), 1);
        assert_eq!(fs::read_to_string(dest.join("hello.txt")).unwrap(), "tar hello");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn extract_through_symlinked_dir_refused() {
        let base = tmp("symlink");
        let z = base.join("evil.zip");
        {
            let f = fs::File::create(&z).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("sub/evil.txt", opts).unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.finish().unwrap();
        }
        let dest = base.join("out"); let outside = base.join("outside");
        fs::create_dir_all(&dest).unwrap(); fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("sub")).unwrap();
        let r = extract_archive(&z, &dest);
        assert!(r.is_err(), "extracting through a symlink must be refused: {r:?}");
        assert!(!outside.join("evil.txt").exists(), "file escaped the destination");
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn create_zip_failure_preserves_existing_dest_and_rejects_dest_inside_source() {
        let base = tmp("czip");
        let dest = base.join("keep.zip"); fs::write(&dest, b"sentinel").unwrap();
        let r = create_zip(&[base.join("missing.txt")], &dest);
        assert!(r.is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"sentinel", "failed zip must not clobber existing file");
        let src = base.join("src"); fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"hi").unwrap();
        let inside = src.join("out.zip");
        assert!(create_zip(&[src.clone()], &inside).is_err(), "zip inside its own source must be refused");
        assert!(!inside.exists());
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn extract_entry_temp_distinct_per_archive() {
        let base = tmp("entrytemp");
        let mut paths = Vec::new();
        for (tag, content) in [("a", &b"first"[..]), ("b", &b"second"[..])] {
            let dir = base.join(tag); fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("same.txt"), content).unwrap();
            let z = dir.join("test.zip");
            create_zip(&[dir.join("same.txt")], &z).unwrap();
            paths.push(extract_entry_to_temp(&z, "same.txt").unwrap());
        }
        assert_ne!(paths[0], paths[1], "same-named entries from different archives must not collide");
        assert_eq!(fs::read(&paths[0]).unwrap(), b"first");
        assert_eq!(fs::read(&paths[1]).unwrap(), b"second");
        for p in &paths { let _ = fs::remove_file(p); }
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn children_dedupes_and_clean_inner_normalizes_dots() {
        assert_eq!(clean_inner("a/./b//c.txt").as_deref(), Some("a/b/c.txt"));
        let e = ArchiveEntry { inner: "a.txt".into(), is_dir: false, size: 1, modified: None };
        let kids = children(&[e.clone(), e], "");
        assert_eq!(kids.len(), 1);
    }

}
