//! TextBundle (folder) and TextPack (zip) support: open, save, export.
//! Spec: <https://textbundle.org> — `info.json` + `text.md` + `assets/`.
//! Packs are never extracted to disk: the text is read once and assets are
//! read lazily, entry by entry, when the preview needs them.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, LinkType, Parser, Tag};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

/// Cap for assets that get *decoded for preview* (same as remote images) —
/// decoding huge images would stall the GTK main thread.
pub const ASSET_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Sanity cap when copying an asset out of a pack into memory (export,
/// open/save attachment). Guards against decompression bombs: a hostile zip
/// can declare a small size but inflate to gigabytes, so the cap is enforced
/// on the actual decompressed stream, not the header. Streaming from real
/// files (`AssetSource::File`) needs no cap — disk sizes can't lie.
pub const COPY_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Cap for the markdown text entry of a pack.
const TEXT_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Content for a pack entry: bytes already in memory, or a file on disk that
/// is streamed when the pack is written (never held in RAM).
#[derive(Clone)]
pub enum AssetSource {
    Bytes(Vec<u8>),
    File(PathBuf),
}

impl AssetSource {
    fn write_into(&self, writer: &mut impl Write) -> io::Result<()> {
        match self {
            AssetSource::Bytes(bytes) => writer.write_all(bytes),
            AssetSource::File(path) => io::copy(&mut File::open(path)?, writer).map(|_| ()),
        }
    }
}

/// Read a file fully, or None when it is missing or larger than `max`.
pub fn read_file_capped(path: &Path, max: u64) -> Option<Vec<u8>> {
    if fs::metadata(path).ok()?.len() > max {
        return None;
    }
    fs::read(path).ok()
}

const INFO_JSON: &str = r#"{
  "version": 2,
  "type": "net.daringfireball.markdown",
  "transient": false,
  "creatorIdentifier": "no.oyzmo.Bindle"
}
"#;

/// Location of the markdown inside a pack: some packs nest everything in a
/// `Name.textbundle/` wrapper folder (`prefix`), others sit at the root.
#[derive(Clone)]
pub struct PackInfo {
    pub prefix: String,
    pub text_name: String,
    /// Every entry name in the zip, prefix included, as of opening or the
    /// last save — what a newly staged asset must not collide with. Kept
    /// here so staging never has to re-read the pack on the main loop.
    /// Shared, since the info is cloned for every asset read and a pack
    /// can hold many entries.
    pub entries: std::sync::Arc<Vec<String>>,
}

pub fn is_bundle(path: &Path) -> bool {
    path.is_dir() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("textbundle"))
}

pub fn is_pack(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("textpack"))
}

/// Where a TextPack the save dialog named should actually go. A dialog that
/// takes the file for a zip turns `notes.textpack` into `notes.textpack.zip`,
/// which then opens in the archive manager and not as a pack here, and any
/// other name (`notes`, `Minutes 2026.12.19`) would be written as a zip that
/// opens as nothing at all: the result always ends in `.textpack`. The dialog
/// asked about overwriting only the name it returned, so a changed name that
/// is already taken gets a free `name (2).textpack` instead.
///
/// `fixed` is for a path the document portal granted (Flatpak, a folder the
/// sandbox can't see): only that one file may be written, so it is kept as
/// is, and `looks_like_pack` is what still opens it as a pack.
pub fn pack_dest(path: &Path, fixed: bool, exists: impl Fn(&Path) -> bool) -> PathBuf {
    if is_pack(path) || fixed {
        return path.to_path_buf();
    }
    let ext_is = |p: &Path, ext: &str| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext));
    let stripped = path.with_extension("");
    let base = if ext_is(path, "zip") && is_pack(&stripped) {
        stripped.with_extension("")
    } else {
        path.to_path_buf()
    };
    // `base` is the name without the pack extension; keep its own dots.
    let with = |suffix: &str| {
        let mut name = base.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    // The case the user typed, when the extension was theirs.
    let ext = if base != path {
        stripped.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        "textpack".to_string()
    };
    let first = with(&format!(".{ext}"));
    if !exists(&first) {
        return first;
    }
    (2..)
        .map(|n| with(&format!(" ({n}).{ext}")))
        .find(|p| !exists(p))
        .expect("an unbounded range always finds a free name")
}

/// Whether the document portal handed out this path: a Flatpak save into a
/// folder the sandbox can't see comes back as `$XDG_RUNTIME_DIR/doc/<id>/name`.
pub fn is_portal_path(path: &Path) -> bool {
    path.starts_with(gtk4::glib::user_runtime_dir().join("doc"))
}

/// A zip that is not named `.textpack`, worth trying as a pack before
/// reading it as text — a portal save could not give it the extension.
pub fn looks_like_zip(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"PK\x03\x04"
}

/// Open a zip without the `.textpack` name as a pack, but only if it is one:
/// besides the text file it must carry the spec's `info.json` beside it,
/// which every pack Bindle writes does. A plain archive that merely holds a
/// `text.txt` (a backup, a project zip) must not open as a pack, or Save and
/// Clean Up would rewrite the user's archive.
pub fn open_unnamed_pack(path: &Path) -> io::Result<(String, PackInfo, Option<String>)> {
    let opened = open_pack(path)?;
    let info_json = format!("{}info.json", opened.1.prefix);
    if !opened.1.entries.contains(&info_json) {
        return Err(io::Error::other("a zip archive, not a TextPack"));
    }
    Ok(opened)
}

/// The text file's possible names, in order of preference.
const TEXT_NAMES: [&str; 3] = ["text.md", "text.markdown", "text.txt"];

fn is_text_name(name: &str) -> bool {
    TEXT_NAMES.contains(&name)
}

/// Read the markdown of a .textbundle directory: (text, text file name,
/// legacy encoding). Read like a plain file (`doc::read_text`): a bundle
/// made on Windows has CRLF lines or a Windows-1252 text file just as often.
///
/// With more than one candidate the order of `TEXT_NAMES` decides, not the
/// directory listing's, and only a regular file counts.
pub fn open_bundle(dir: &Path) -> io::Result<(String, String, Option<String>)> {
    // Listed first so a missing bundle stays `NotFound` (ui.rs reads that
    // as an unmounted share).
    let names: Vec<String> =
        fs::read_dir(dir)?.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    for name in TEXT_NAMES {
        let path = dir.join(name);
        if names.iter().any(|n| n == name) && path.is_file() {
            let (text, legacy) = crate::doc::read_text(&path)?;
            return Ok((text, name.to_string(), legacy));
        }
    }
    Err(io::Error::other("no text.md in the bundle"))
}

/// Read the markdown of a .textpack zip: (text, entry location, legacy
/// encoding). Decoded like a plain file (`doc::decode_text`): a pack made
/// on Windows has CRLF lines or Windows-1252 text as often as a bundle.
pub fn open_pack(path: &Path) -> io::Result<(String, PackInfo, Option<String>)> {
    let mut zip = ZipArchive::new(File::open(path)?).map_err(io::Error::other)?;
    let names: Vec<String> = zip.file_names().map(String::from).collect();
    let mut best: Option<PackInfo> = None;
    for full in &names {
        let (prefix, base) = match full.rsplit_once('/') {
            Some((p, b)) => (format!("{p}/"), b),
            None => (String::new(), full.as_str()),
        };
        // The text file may sit at the root or inside one wrapper folder;
        // prefer the shallower match.
        if is_text_name(base)
            && full.matches('/').count() <= 1
            && best.as_ref().is_none_or(|b| prefix.len() < b.prefix.len())
        {
            best = Some(PackInfo { prefix, text_name: base.to_string(), entries: Default::default() });
        }
    }
    let mut info = best.ok_or_else(|| io::Error::other("no text.md in the textpack"))?;
    info.entries = std::sync::Arc::new(names);
    let mut entry = zip
        .by_name(&format!("{}{}", info.prefix, info.text_name))
        .map_err(io::Error::other)?;
    if entry.size() > TEXT_MAX_BYTES {
        return Err(io::Error::other("the pack's text entry is unreasonably large"));
    }
    let mut bytes = Vec::new();
    (&mut entry).take(TEXT_MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > TEXT_MAX_BYTES {
        return Err(io::Error::other("the pack's text entry is unreasonably large"));
    }
    let (text, legacy) = crate::doc::decode_text(bytes, crate::doc::DocKind::of(Path::new(&info.text_name)))?;
    Ok((text, info, legacy))
}

/// Read one asset (e.g. "assets/pic.png") from a pack. `max` caps the size —
/// `ASSET_MAX_BYTES` when the bytes will be decoded, `COPY_MAX_BYTES` for
/// plain copying — and is enforced on the decompressed stream, since a
/// hostile zip header can understate the size.
pub fn read_asset(path: &Path, info: &PackInfo, rel: &str, max: u64) -> Option<Vec<u8>> {
    let mut zip = ZipArchive::new(File::open(path).ok()?).ok()?;
    let mut entry = zip.by_name(&format!("{}{}", info.prefix, rel)).ok()?;
    if entry.size() > max {
        return None;
    }
    let mut buf = Vec::with_capacity((entry.size() as usize).min(1 << 20));
    // Saturating: `u64::MAX` means uncapped, and `max + 1` would wrap to 0
    // in release builds and read the entry as empty.
    (&mut entry).take(max.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    Some(buf)
}

/// Rewrite a pack with new text and any staged assets. Atomic: unchanged
/// entries are raw-copied into a temp file that then replaces the original,
/// via `doc::replace_via_temp` so a symlinked pack stays a symlink and a
/// private one stays private. Where that is refused, `replace_or_in_place`
/// builds the new pack in memory before writing it in place: it is built
/// *from* the old one, so truncating first would destroy the source
/// mid-copy. Returns the entry names now in it.
pub fn save_pack(
    path: &Path,
    info: &PackInfo,
    text: &str,
    staged: &HashMap<String, AssetSource>,
) -> io::Result<Vec<String>> {
    let mut old = ZipArchive::new(File::open(path)?).map_err(io::Error::other)?;
    let mut names: Vec<String> = Vec::new();
    crate::doc::replace_or_in_place(path, |file| {
        names.clear();
        let mut writer = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        let text_full = format!("{}{}", info.prefix, info.text_name);
        let replaced: Vec<String> = std::iter::once(text_full.clone())
            .chain(staged.keys().map(|k| format!("{}{}", info.prefix, k)))
            .collect();
        for i in 0..old.len() {
            let entry = old.by_index_raw(i).map_err(io::Error::other)?;
            if replaced.iter().any(|r| r == entry.name()) {
                continue;
            }
            names.push(entry.name().to_string());
            writer.raw_copy_file(entry).map_err(io::Error::other)?;
        }
        names.extend(replaced);
        writer.start_file(text_full, opts).map_err(io::Error::other)?;
        writer.write_all(text.as_bytes())?;
        for (rel, source) in staged {
            writer
                .start_file(format!("{}{}", info.prefix, rel), opts)
                .map_err(io::Error::other)?;
            source.write_into(&mut writer)?;
        }
        writer.finish().map_err(io::Error::other)?;
        Ok(())
    })?;
    Ok(names)
}

/// Rewrite the pack at `path` without the entries `rels` (relative to the
/// pack's prefix, e.g. `assets/x.png`); everything else, the text included,
/// is raw-copied as it is on disk. Returns the entry names now in it.
pub fn remove_from_pack(path: &Path, info: &PackInfo, rels: &[String]) -> io::Result<Vec<String>> {
    let mut old = ZipArchive::new(File::open(path)?).map_err(io::Error::other)?;
    let drop: Vec<String> = rels.iter().map(|r| format!("{}{r}", info.prefix)).collect();
    let mut names: Vec<String> = Vec::new();
    crate::doc::replace_or_in_place(path, |file| {
        names.clear();
        let mut writer = ZipWriter::new(file);
        for i in 0..old.len() {
            let entry = old.by_index_raw(i).map_err(io::Error::other)?;
            if drop.iter().any(|d| d == entry.name()) {
                continue;
            }
            names.push(entry.name().to_string());
            writer.raw_copy_file(entry).map_err(io::Error::other)?;
        }
        writer.finish().map_err(io::Error::other)?;
        Ok(())
    })?;
    Ok(names)
}

/// Write a fresh .textpack containing `text` and `assets` (file name,
/// content). Returns how the pack is laid out, so a window that switches to
/// editing it needs no read back.
pub fn export_pack(dest: &Path, text: &str, assets: &[(String, AssetSource)]) -> io::Result<PackInfo> {
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Document".into());
    let prefix = format!("{stem}.textbundle/");
    // Through `replace_via_temp` like pack saves: overwriting an existing
    // pack keeps a symlink a symlink and a private file private.
    crate::doc::replace_or_in_place(dest, |file| {
        let mut writer = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        writer.start_file(format!("{prefix}info.json"), opts).map_err(io::Error::other)?;
        writer.write_all(INFO_JSON.as_bytes())?;
        writer.start_file(format!("{prefix}text.md"), opts).map_err(io::Error::other)?;
        writer.write_all(text.as_bytes())?;
        for (name, source) in assets {
            writer
                .start_file(format!("{prefix}assets/{name}"), opts)
                .map_err(io::Error::other)?;
            source.write_into(&mut writer)?;
        }
        writer.finish().map_err(io::Error::other)?;
        Ok(())
    })?;
    let mut entries = vec![format!("{prefix}info.json"), format!("{prefix}text.md")];
    entries.extend(assets.iter().map(|(name, _)| format!("{prefix}assets/{name}")));
    Ok(PackInfo { prefix, text_name: "text.md".to_string(), entries: std::sync::Arc::new(entries) })
}

/// Write a pack attachment to a read-only temp file for viewing (`scope`
/// keeps different packs' attachments apart). Read-only is the enforcement
/// behind "attachments open as read-only copies": most applications will
/// then require Save As instead of silently editing a file that would be
/// thrown away.
///
/// The copies live in the user's own runtime directory, not the shared
/// `/tmp`: there another local user could plant a symlink under the
/// predictable name and have the write land wherever it points. That
/// directory is RAM shared with the session's sockets, so a large attachment
/// goes to the (equally private) cache directory instead, and every copy is
/// removed again: this instance's on quit (`remove_own_attachments`),
/// leftovers of instances that died at the next start (`sweep_attachments`).
pub fn extract_readonly_temp(scope: &str, rel: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let root = if bytes.len() > TMPFS_ATTACHMENT_MAX {
        gtk4::glib::user_cache_dir().join("bindle")
    } else {
        gtk4::glib::user_runtime_dir()
    };
    extract_readonly_into(&instance_dir(&root)?, scope, rel, bytes)
}

/// Attachments larger than this are extracted to the cache directory rather
/// than the tmpfs runtime directory.
const TMPFS_ATTACHMENT_MAX: usize = 32 << 20;

/// This process's attachment directory under `root`, and the lock that tells
/// other instances it is alive (a held lock, not a PID: a Flatpak instance's
/// PIDs live in their own namespace).
static INSTANCES: std::sync::Mutex<Vec<(PathBuf, File)>> = std::sync::Mutex::new(Vec::new());

fn attachments_in(root: &Path) -> PathBuf {
    root.join("bindle-attachments")
}

fn instance_dir(root: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let mut instances = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
    let parent = attachments_in(root);
    if let Some((dir, _)) = instances.iter().find(|(dir, _)| dir.parent() == Some(parent.as_path())) {
        return Ok(dir.clone());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = parent.join(format!("{}-{stamp}", std::process::id()));
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let lock = File::create(dir.join(".lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    instances.push((dir.clone(), lock));
    Ok(dir)
}

/// Remove attachment copies left by instances that are no longer running
/// (and the pre-1.36 per-pack folders), in both places they can be.
pub fn sweep_attachments() {
    for root in [gtk4::glib::user_runtime_dir(), gtk4::glib::user_cache_dir().join("bindle")] {
        sweep_attachments_in(&root);
    }
}

fn sweep_attachments_in(root: &Path) {
    let Ok(entries) = fs::read_dir(attachments_in(root)) else { return };
    for entry in entries.flatten() {
        let dir = entry.path();
        let alive = File::open(dir.join(".lock")).is_ok_and(|lock| lock.try_lock().is_err());
        if !alive {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Remove this instance's attachment copies (on quit).
pub fn remove_own_attachments() {
    let mut instances = INSTANCES.lock().unwrap_or_else(|e| e.into_inner());
    for (dir, _lock) in instances.drain(..) {
        let _ = fs::remove_dir_all(&dir);
    }
}

fn extract_readonly_into(root: &Path, scope: &str, rel: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let name = Path::new(rel)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "attachment".to_string());
    let dir = root.join(scope);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let path = dir.join(name);
    // A previous extraction: replace it rather than write through it.
    match fs::remove_file(&path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    // create_new never follows a link; the read-only mode applies to later
    // opens, so this handle can still write.
    let mut out = fs::OpenOptions::new().write(true).create_new(true).mode(0o400).open(&path)?;
    if let Err(err) = out.write_all(bytes) {
        drop(out);
        let _ = fs::remove_file(&path);
        return Err(err);
    }
    Ok(path)
}

/// `base` with `-n` before its extension: `photo.png` → `photo-2.png`.
pub fn numbered_name(base: &str, n: u32) -> String {
    match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{n}.{ext}"),
        _ => format!("{base}-{n}"),
    }
}

/// The first of `name`, `name-2`, `name-3`… that `taken` does not claim.
pub fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut candidate = name.to_string();
    let mut n = 2;
    while taken(&candidate) {
        candidate = numbered_name(name, n);
        n += 1;
    }
    candidate
}

/// Whether two paths name the same file (device and inode), however they
/// are spelled. Copying a file onto itself truncates it to nothing.
pub fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// Copy `src` into the directory `assets` and return the file name it has
/// there. Never overwrites: a different file already holding the name keeps
/// it — other references may point at it — and the copy gets the next free
/// `-2`, `-3`… name. A file that already *is* in `assets` is used where it
/// is rather than copied onto itself, which would empty it.
pub fn copy_into_assets(src: &Path, assets: &Path) -> io::Result<String> {
    let base = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    fs::create_dir_all(assets)?;
    let mut name = base.clone();
    let mut n = 2;
    loop {
        let target = assets.join(&name);
        if same_file(src, &target) {
            return Ok(name);
        }
        if fs::symlink_metadata(&target).is_err() {
            break;
        }
        name = numbered_name(&base, n);
        n += 1;
    }
    let target = assets.join(&name);
    // create_new: even a file that appeared since the check is never clobbered.
    let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&target)?;
    if let Err(err) = File::open(src).and_then(|mut input| io::copy(&mut input, &mut out)) {
        drop(out);
        let _ = fs::remove_file(&target);
        return Err(err);
    }
    Ok(name)
}

/// Name for an image pasted at `stamp` (e.g. `20261125-080905`) into the
/// document `doc`. A plain markdown file's `assets/` folder is shared with
/// every other document in its folder, so the image carries the document's
/// name to show whose it is: `temp.md` → `temp-<stamp>.png`. Without a
/// document (unsaved) it is `pasted-<stamp>.png`. The name is kept to
/// letters, digits, `-`, `_` and `.` so the link needs no escaping.
pub fn pasted_image_name(doc: Option<&Path>, stamp: &str) -> String {
    let stem: String = doc
        .and_then(|d| d.file_stem())
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' })
        .collect();
    // Collapse runs of '-' and trim them (and dots) off the ends.
    let mut clean = String::new();
    for c in stem.chars() {
        if !(c == '-' && clean.ends_with('-')) {
            clean.push(c);
        }
    }
    let clean: String = clean.trim_matches(|c| c == '-' || c == '.').chars().take(40).collect();
    let clean = clean.trim_end_matches(|c| c == '-' || c == '.');
    let prefix = if clean.is_empty() { "pasted" } else { clean };
    format!("{prefix}-{stamp}.png")
}

/// Write `bytes` as a new file named `name` (renumbered past existing ones)
/// inside the `assets` directory, creating it if needed; returns the stored
/// name. Nothing already there is ever overwritten.
pub fn write_into_assets(name: &str, bytes: &[u8], assets: &Path) -> io::Result<String> {
    fs::create_dir_all(assets)?;
    let stored = unique_name(name, |candidate| fs::symlink_metadata(assets.join(candidate)).is_ok());
    let target = assets.join(&stored);
    let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&target)?;
    if let Err(err) = out.write_all(bytes) {
        drop(out);
        let _ = fs::remove_file(&target);
        return Err(err);
    }
    Ok(stored)
}

/// Distinct local file destinations referenced by `markdown` — images and
/// link targets — in order. Web URLs, anchors and the like are skipped;
/// whether a destination actually resolves to a file is the caller's problem.
pub fn local_asset_dests(markdown: &str) -> Vec<String> {
    let options = crate::export::parser_options();
    let mut out: Vec<String> = Vec::new();
    for event in Parser::new_ext(markdown, options) {
        let dest = match event {
            Event::Start(Tag::Image { dest_url, .. }) => dest_url.to_string(),
            Event::Start(Tag::Link { dest_url, .. }) => dest_url.to_string(),
            _ => continue,
        };
        let skip = dest.is_empty()
            || dest.contains("://")
            || dest.starts_with('#')
            || dest.starts_with("data:")
            || dest.starts_with("mailto:")
            || dest.starts_with("tel:");
        if !skip && !out.contains(&dest) {
            out.push(dest);
        }
    }
    out
}

/// Decode percent-escapes (%20, %28, UTF-8 sequences) in a markdown
/// destination; returns the input unchanged when the result is not UTF-8.
pub fn decode_dest(dest: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = dest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| dest.to_string())
}

/// Byte length of the link destination `s` starts with, as markdown reads
/// it: `<…>` through the closing bracket, or a bare run ending at whitespace
/// or an unbalanced `)`, backslash escapes included. Only ASCII bytes end
/// it, so the length always falls on a char boundary.
fn dest_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    if b.first() == Some(&b'<') {
        i = 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'>' => return Some(i + 1),
                b'<' | b'\n' => return None,
                _ => i += 1,
            }
        }
        return None;
    }
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' if depth == 0 => break,
            b')' => {
                depth -= 1;
                i += 1;
            }
            c if c.is_ascii_whitespace() || c.is_ascii_control() => break,
            _ => i += 1,
        }
    }
    (i > 0).then_some(i)
}

/// Bytes of whitespace `s` starts with, line breaks included, along with the
/// `>` markers a quote's next line begins with.
fn skip_space(s: &str) -> usize {
    let mut line_start = false;
    for (i, c) in s.char_indices() {
        match c {
            '\n' | '\r' => line_start = true,
            '>' if line_start => {}
            c if c.is_ascii_whitespace() => {}
            _ => return i,
        }
    }
    s.len()
}

/// Whether `s`, the text after a destination, closes the link: optional
/// whitespace, an optional `"…"`/`'…'`/`(…)` title, whitespace, then `)` as
/// the last character.
fn closes_link(s: &str) -> bool {
    let rest = &s[skip_space(s)..];
    let b = rest.as_bytes();
    let rest = match b.first() {
        Some(&open @ (b'"' | b'\'' | b'(')) => {
            let close = if open == b'(' { b')' } else { open };
            let mut i = 1;
            loop {
                match b.get(i) {
                    None => return false,
                    Some(b'\\') => i += 2,
                    Some(&c) if c == close => break,
                    _ => i += 1,
                }
            }
            let after = &rest[i + 1..];
            &after[skip_space(after)..]
        }
        _ => rest,
    };
    rest == ")"
}

/// Byte range of the destination inside `src`, the whole source of one
/// inline link or image: after the leftmost `](` from which a destination,
/// an optional title and the closing `)` make up exactly the rest. Link
/// text (a nested image) and titles may hold `](` too; neither parses so.
fn inline_dest_range(src: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(p) = src[from..].find("](") {
        let open = from + p + 2;
        let tail = &src[open..];
        let start = open + skip_space(tail);
        if let Some(len) = dest_len(&src[start..]) {
            if closes_link(&src[start + len..]) {
                return Some((start, start + len));
            }
        }
        from = open;
    }
    None
}

/// Byte range of the destination inside `src`, the whole source of one
/// reference definition (`[label]: dest "title"`).
fn definition_dest_range(src: &str) -> Option<(usize, usize)> {
    let b = src.as_bytes();
    let mut i = 1;
    // A label holds no bracket that isn't escaped.
    while *b.get(i)? != b']' {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    if b.get(i + 1) != Some(&b':') {
        return None;
    }
    let start = i + 2 + skip_space(&src[i + 2..]);
    Some((start, start + dest_len(&src[start..])?))
}

/// The markdown destination that reads back as `assets/<name>`, whatever
/// characters the file name has.
fn asset_dest(name: &str) -> String {
    let mut out = String::from("assets/");
    let mut wrap = false;
    for (i, c) in name.char_indices() {
        let rest = &name[i + c.len_utf8()..];
        match c {
            // Would be taken for a percent escape.
            '%' if rest.len() >= 2 && rest.bytes().take(2).all(|b| b.is_ascii_hexdigit()) => {
                out.push_str("%25");
                continue;
            }
            c if c.is_ascii_control() => {
                out.push_str(&format!("%{:02X}", c as u32));
                continue;
            }
            ' ' | '(' | ')' => wrap = true,
            // The pipe would end a table cell, `&…;` may be an entity.
            '\\' | '<' | '>' | '|' => out.push('\\'),
            '&' if rest.contains(';') => out.push('\\'),
            _ => {}
        }
        out.push(c);
    }
    if wrap { format!("<{out}>") } else { out }
}

/// Point image and link references at `assets/<name>`: `renames` maps an
/// original destination to the asset's file name inside the pack. Only the
/// destination spans the parser identifies are rewritten — inline references
/// (titled or not) plus the `[label]: dest` definitions it resolved — so
/// lookalike text in code blocks or footnotes is never touched.
pub fn rewrite_asset_dests(markdown: &str, renames: &[(String, String)]) -> String {
    if renames.is_empty() {
        return markdown.to_string();
    }
    let renamed = |dest: &str| {
        let decoded = decode_dest(dest);
        let find = |wanted: &str| renames.iter().find(|(old, _)| old == wanted);
        find(dest).or_else(|| find(&decoded)).map(|(_, name)| asset_dest(name))
    };
    // Byte spans of destinations as written, with their replacements. They
    // are located by parsing, not by searching for the destination: the
    // parser hands it over unescaped (`a\_b.png` arrives as `a_b.png`),
    // which the source need not contain as written.
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let mut add = |range: std::ops::Range<usize>, dest: &str, locate: fn(&str) -> Option<(usize, usize)>| {
        let Some(new) = renamed(dest) else { return };
        if let Some((start, end)) = markdown.get(range.clone()).and_then(locate) {
            spans.push((range.start + start, range.start + end, new));
        }
    };
    let events = Parser::new_ext(markdown, crate::export::parser_options()).into_offset_iter();
    // The parser knows where definitions are, in quotes, lists and footnotes
    // alike; a scan for lines that look like one has to guess.
    for (_, def) in events.reference_definitions().iter() {
        add(def.span.clone(), &def.dest, definition_dest_range);
    }
    for (event, range) in events {
        // Only the inline form `[text](dest)` holds its destination here.
        // A reference link (`[text][label]`, `[label]`, `[label][]`) is
        // rewritten at its definition; its label must stay as written, or it
        // would stop matching that definition — and in the shortcut form the
        // label is the only place the name appears.
        if let Event::Start(
            Tag::Image { link_type: LinkType::Inline, dest_url, .. }
            | Tag::Link { link_type: LinkType::Inline, dest_url, .. },
        ) = event
        {
            add(range, &dest_url, inline_dest_range);
        }
    }
    spans.sort_by_key(|span| std::cmp::Reverse(span.0));
    let mut out = markdown.to_string();
    for (start, end, rep) in spans {
        out.replace_range(start..end, &rep);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file the pack collects must be one the rewritten text points
    /// at, wherever its reference is written.
    #[test]
    fn every_collected_reference_is_rewritten() {
        let cases = [
            "A[^1].\n\n[^1]: See [r].\n\n    [r]: report.pdf\n",
            "[^1]: [r]: report.pdf\n\n[r]\n",
            "- a [r]\n\n    [r]: report.pdf\n",
            "1. a\n   - b [r]\n\n     [r]: <report.pdf> 'T'\n",
            "> [r]\n>\n> [r]: report.pdf\n",
            "> [r]\n>\n> [r]:\n>   report.pdf\n>   \"T\"\n",
            "[r]\n\n[r]:\nreport.pdf\n",
            "[a\\]b]\n\n[a\\]b]: report.pdf\n",
            "[a \\]: b]\n\n[a \\]: b]: report.pdf\n",
            "> [t](\n> report.pdf\n> \"T\"\n> )\n",
            "| a |\n| - |\n| [t](report.pdf) ![i](report.pdf 'x') |\n",
            "[^1]\n\n[^1]: > - [t](report.pdf)\n",
            "[t](report%2Epdf) [u](report&#46;pdf) [v]\n\n[v]: report&#46;pdf\n",
            "[x]\n\n[x]: report.pdf\n[y]: report.pdf\n\n# [y]\r\n",
        ];
        for name in [
            "report.pdf", "my report.pdf", "a(b.pdf", "a) b.pdf", "a<b>.pdf", "a\\_b.pdf", "50%25.pdf", "a|b.pdf", "a&amp;b.pdf",
            "R&D.pdf", "møte \n.pdf",
        ] {
            for md in cases {
                let found = local_asset_dests(md);
                assert!(!found.is_empty(), "{md:?}");
                let renames: Vec<_> = found.into_iter().map(|d| (d, name.to_string())).collect();
                let out = rewrite_asset_dests(md, &renames);
                let after: Vec<_> = local_asset_dests(&out).iter().map(|d| decode_dest(d)).collect();
                assert_eq!(after, [format!("assets/{name}")], "{md:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn footnote_text_is_not_a_link_definition() {
        let renames = [("report.pdf".to_string(), "report.pdf".to_string())];
        let md = "[the report](report.pdf)[^1] [r]\n\n[^1]: report.pdf page 4\n\n  [^2]: report.pdf too\n\n[r]: report.pdf\n";
        assert_eq!(
            rewrite_asset_dests(md, &renames),
            "[the report](assets/report.pdf)[^1] [r]\n\n[^1]: report.pdf page 4\n\n  [^2]: report.pdf too\n\n[r]: assets/report.pdf\n"
        );
    }

    #[test]
    fn a_pack_always_ends_in_textpack() {
        let none = |_: &Path| false;
        let dest = |p: &str| pack_dest(Path::new(p), false, none);
        assert_eq!(dest("/d/notes.textpack"), Path::new("/d/notes.textpack"));
        assert_eq!(dest("/d/notes.textpack.zip"), Path::new("/d/notes.textpack"));
        assert_eq!(dest("/d/notes.TextPack.ZIP"), Path::new("/d/notes.TextPack"));
        assert_eq!(dest("/d/notes"), Path::new("/d/notes.textpack"));
        // A dot in the name is not an extension to keep the pack from.
        assert_eq!(dest("/d/Minutes 2026.12.19"), Path::new("/d/Minutes 2026.12.19.textpack"));
        assert_eq!(dest("/d/notes.zip"), Path::new("/d/notes.zip.textpack"));
        // Never onto a file the dialog didn't ask to overwrite.
        let taken = |p: &Path| p.ends_with("notes.textpack") || p.ends_with("notes (2).textpack");
        let busy = |p: &str| pack_dest(Path::new(p), false, taken);
        assert_eq!(busy("/d/notes.textpack.zip"), Path::new("/d/notes (3).textpack"));
        assert_eq!(busy("/d/notes"), Path::new("/d/notes (3).textpack"));
        // The dialog did ask about the name it returned.
        assert_eq!(busy("/d/notes.textpack"), Path::new("/d/notes.textpack"));
        // A portal grant covers that one file only.
        assert_eq!(
            pack_dest(Path::new("/run/user/1000/doc/ab/notes.textpack.zip"), true, none),
            Path::new("/run/user/1000/doc/ab/notes.textpack.zip")
        );
    }

    #[test]
    fn a_zip_is_sniffed_by_its_magic() {
        let dir = std::env::temp_dir().join(format!("bindle-zipsniff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("Minutes 2026.12.19");
        std::fs::write(&zip, b"PK\x03\x04rest").unwrap();
        let text = dir.join("plain");
        std::fs::write(&text, b"# PK").unwrap();
        assert!(looks_like_zip(&zip));
        assert!(!looks_like_zip(&text));
        assert!(!looks_like_zip(&dir.join("missing")));
        // Only a zip shaped like a pack opens as one.
        let write_zip = |name: &str, entries: &[&str]| {
            let path = dir.join(name);
            let mut w = ZipWriter::new(File::create(&path).unwrap());
            for e in entries {
                w.start_file(*e, SimpleFileOptions::default()).unwrap();
                w.write_all(b"# hi").unwrap();
            }
            w.finish().unwrap();
            path
        };
        let pack = write_zip("notes.v2", &["info.json", "text.md", "assets/a.png"]);
        assert_eq!(open_unnamed_pack(&pack).unwrap().0, "# hi");
        let archive = write_zip("backup.zip", &["text.txt", "other.rs"]);
        assert!(open_unnamed_pack(&archive).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pasted_images_carry_the_document_name() {
        let name = |doc: Option<&str>| pasted_image_name(doc.map(Path::new), "20261125-080905");
        assert_eq!(name(Some("/home/u/Documents/temp.md")), "temp-20261125-080905.png");
        assert_eq!(name(None), "pasted-20261125-080905.png");
        // Spaces and link-hostile characters become single dashes; æøå stay.
        assert_eq!(
            name(Some("/d/20261103 - Referat (møte).md")),
            "20261103-Referat-møte-20261125-080905.png"
        );
        // Nothing usable left ⇒ the generic prefix.
        assert_eq!(name(Some("/d/???.md")), "pasted-20261125-080905.png");
        // Long names are capped.
        let long = format!("/d/{}.md", "a".repeat(100));
        assert_eq!(name(Some(&long)), format!("{}-20261125-080905.png", "a".repeat(40)));
    }

    #[test]
    fn removing_from_a_pack_keeps_everything_else() {
        let dir = scratch("remove-from-pack");
        let pack = dir.join("doc.textpack");
        let assets = vec![
            ("a.png".to_string(), AssetSource::Bytes(b"aaa".to_vec())),
            ("b.png".to_string(), AssetSource::Bytes(b"bbb".to_vec())),
        ];
        let info = export_pack(&pack, "# Hi ![](assets/a.png)", &assets).unwrap();
        let names = remove_from_pack(&pack, &info, &["assets/b.png".to_string()]).unwrap();
        assert!(!names.iter().any(|n| n.ends_with("assets/b.png")));
        let (text, info, _) = open_pack(&pack).unwrap();
        assert_eq!(text, "# Hi ![](assets/a.png)");
        assert_eq!(read_asset(&pack, &info, "assets/a.png", 100).as_deref(), Some(&b"aaa"[..]));
        assert_eq!(read_asset(&pack, &info, "assets/b.png", 100), None);
        // Uncapped (Clean Up's trash copy) must read every byte.
        assert_eq!(read_asset(&pack, &info, "assets/a.png", u64::MAX).as_deref(), Some(&b"aaa"[..]));
        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("bindle-assets-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pdf(dest: &str) -> Vec<(String, String)> {
        vec![(dest.to_string(), "report.pdf".to_string())]
    }

    #[test]
    fn a_shortcut_reference_keeps_its_label() {
        let md = "See [report.pdf] and [this][report.pdf].\n\n[report.pdf]: report.pdf\n";
        assert_eq!(
            rewrite_asset_dests(md, &pdf("report.pdf")),
            "See [report.pdf] and [this][report.pdf].\n\n[report.pdf]: assets/report.pdf\n"
        );
    }

    #[test]
    fn inline_dests_are_rewritten_but_not_titles_or_link_text() {
        let md = "[report.pdf](report.pdf \"see report.pdf\") ![a](<my report.pdf>)\n";
        let renames = [pdf("report.pdf"), pdf("my report.pdf")].concat();
        assert_eq!(
            rewrite_asset_dests(md, &renames),
            "[report.pdf](assets/report.pdf \"see report.pdf\") ![a](assets/report.pdf)\n"
        );
    }

    #[test]
    fn escaped_and_bracketed_dests_are_found() {
        let md = "![](a\\_b.png) [t](<x](y.pdf> \"t](z\")\n\n[d]: <my report.pdf> \"T\"\n[e]: c\\_d.pdf\n";
        let renames = [
            ("a_b.png".to_string(), "a_b.png".to_string()),
            ("x](y.pdf".to_string(), "y.pdf".to_string()),
            ("my report.pdf".to_string(), "report.pdf".to_string()),
            ("c_d.pdf".to_string(), "c_d.pdf".to_string()),
        ];
        assert_eq!(
            rewrite_asset_dests(md, &renames),
            "![](assets/a_b.png) [t](assets/y.pdf \"t](z\")\n\n[d]: assets/report.pdf \"T\"\n[e]: assets/c_d.pdf\n"
        );
        // A nested image's `](` is not the outer link's.
        assert_eq!(inline_dest_range("[![i](a.png)](b.pdf)"), Some((14, 19)));
    }

    #[test]
    fn definitions_inside_code_are_left_alone() {
        let md = "```\n[x]: report.pdf\n```\n\n    [y]: report.pdf\n\n[z]: report.pdf\n";
        assert_eq!(
            rewrite_asset_dests(md, &pdf("report.pdf")),
            "```\n[x]: report.pdf\n```\n\n    [y]: report.pdf\n\n[z]: assets/report.pdf\n"
        );
    }

    #[test]
    fn extraction_replaces_a_planted_symlink_instead_of_following_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("extract");
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"keep me").unwrap();
        let scope_dir = dir.join("s");
        fs::create_dir_all(&scope_dir).unwrap();
        std::os::unix::fs::symlink(&victim, scope_dir.join("a.pdf")).unwrap();
        let path = extract_readonly_into(&dir, "s", "assets/a.pdf", b"attachment").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        assert_eq!(fs::read(&path).unwrap(), b"attachment");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o400);
        // A second extraction over the read-only copy still works.
        extract_readonly_into(&dir, "s", "assets/a.pdf", b"again").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"again");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sweep_removes_only_dead_instances_attachments() {
        let root = scratch("sweep");
        let mine = instance_dir(&root).unwrap();
        extract_readonly_into(&mine, "s", "assets/a.pdf", b"live").unwrap();
        let dead = attachments_in(&root).join("1-1");
        extract_readonly_into(&dead, "s", "assets/b.pdf", b"stale").unwrap();
        File::create(dead.join(".lock")).unwrap();
        let old_layout = attachments_in(&root).join("0123456789abcdef");
        extract_readonly_into(&old_layout, "", "c.pdf", b"old").unwrap();
        sweep_attachments_in(&root);
        assert!(mine.join("s/a.pdf").exists());
        assert!(!dead.exists());
        assert!(!old_layout.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pasted_bytes_never_overwrite_an_existing_asset() {
        let dir = scratch("paste");
        let assets = dir.join("assets");
        assert_eq!(write_into_assets("shot.png", b"one", &assets).unwrap(), "shot.png");
        let second = write_into_assets("shot.png", b"two", &assets).unwrap();
        assert_ne!(second, "shot.png");
        assert_eq!(fs::read(assets.join("shot.png")).unwrap(), b"one");
        assert_eq!(fs::read(assets.join(&second)).unwrap(), b"two");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbering_keeps_the_extension() {
        assert_eq!(numbered_name("photo.png", 2), "photo-2.png");
        assert_eq!(numbered_name("README", 3), "README-3");
        assert_eq!(numbered_name(".hidden", 2), ".hidden-2");
        assert_eq!(unique_name("a.png", |n| n == "a.png" || n == "a-2.png"), "a-3.png");
    }

    #[test]
    fn a_file_already_in_assets_is_not_copied_onto_itself() {
        let dir = scratch("self");
        let assets = dir.join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("pic.png"), b"image bytes").unwrap();
        let name = copy_into_assets(&assets.join("pic.png"), &assets).unwrap();
        assert_eq!(name, "pic.png");
        // fs::copy onto itself would have left this empty.
        assert_eq!(fs::read(assets.join("pic.png")).unwrap(), b"image bytes");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_same_named_different_file_gets_a_new_name() {
        let dir = scratch("clash");
        let assets = dir.join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("pic.png"), b"original").unwrap();
        fs::create_dir_all(dir.join("elsewhere")).unwrap();
        fs::write(dir.join("elsewhere/pic.png"), b"newcomer").unwrap();
        let name = copy_into_assets(&dir.join("elsewhere/pic.png"), &assets).unwrap();
        assert_eq!(name, "pic-2.png");
        assert_eq!(fs::read(assets.join("pic.png")).unwrap(), b"original");
        assert_eq!(fs::read(assets.join("pic-2.png")).unwrap(), b"newcomer");
        let _ = fs::remove_dir_all(&dir);
    }
}
