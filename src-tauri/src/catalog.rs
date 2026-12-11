//! The "Find Image" table: a user-editable list of downloadable boot images,
//! kept in ~/.etchy/etchy.json, plus the downloader that fetches an image into
//! ~/.etchy/images and verifies its SHA-256.

use crate::config;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const IMAGE_EXTS: &[&str] = &[".iso", ".img", ".dd", ".vhd", ".vhdx", ".zip", ".gz", ".xz"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ImageEntry {
    #[serde(default)]
    pub id: String,
    /// "Site:Image", e.g. "Github:Talos1.14.8".
    pub name: String,
    /// Page describing the image; opened in the browser.
    pub info_url: String,
    /// Direct download link for the image file. Empty for a link-only row.
    #[serde(default)]
    pub image_url: String,
    /// SHA-256 hex digest, a link to a checksum file, or empty.
    #[serde(default)]
    pub checksum: String,
}

#[derive(Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default)]
    pub table_images_active: Vec<ImageEntry>,
    /// Removed rows are parked here, never discarded, so they can be restored.
    #[serde(default)]
    pub table_images_deleted: Vec<ImageEntry>,
    /// Keys this version does not know about are preserved on save.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

fn one() -> u32 {
    1
}

fn seed() -> Vec<ImageEntry> {
    let talos = |name: &str, info: &str| ImageEntry {
        id: new_id(),
        name: name.into(),
        info_url: info.into(),
        image_url: "https://github.com/siderolabs/talos/releases/download/v1.14.8/metal-amd64.iso".into(),
        checksum: "https://github.com/siderolabs/talos/releases/download/v1.14.8/sha256sum.txt".into(),
    };
    vec![
        // A starting point for new users: a link-only row with nothing to download.
        ImageEntry {
            id: new_id(),
            name: "DistroWatch:all".into(),
            info_url: "https://www.distrowatch.com/".into(),
            image_url: String::new(),
            checksum: String::new(),
        },
        talos("Github:Talos1.14.8", "https://github.com/siderolabs/talos/releases#release-v1.14.8"),
        talos("DistroWatch:Talos", "https://www.distrowatch.com/table.php?distribution=talos"),
    ]
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Notes for people and AI assistants on how Etchy's files are laid out.
pub const AGENT_NOTES: &str = include_str!("agent_notes.md");

/// Keep a current copy of the notes next to the files they describe.
pub fn write_agent_notes() {
    if let Ok(dir) = config::dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("AGENTS.md"), AGENT_NOTES);
    }
}

pub fn settings_path() -> Result<PathBuf> {
    Ok(config::dir()?.join(config::SETTINGS_FILE))
}

pub fn images_dir() -> Result<PathBuf> {
    Ok(config::dir()?.join("images"))
}

pub fn load() -> Result<Settings> {
    let path = settings_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut s: Settings =
                serde_json::from_str(&text).with_context(|| format!("{} is not valid JSON for Etchy; fix or remove it", path.display()))?;
            // Rows added by hand (or by an assistant) may lack ids; give them one.
            let mut changed = false;
            for e in s.table_images_active.iter_mut().chain(s.table_images_deleted.iter_mut()) {
                if e.id.trim().is_empty() {
                    e.id = new_id();
                    changed = true;
                }
            }
            if changed {
                save(&s)?;
            }
            Ok(s)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let s = Settings { version: 1, table_images_active: seed(), table_images_deleted: vec![], other: Default::default() };
            save(&s)?;
            Ok(s)
        }
        Err(e) => Err(anyhow!("Cannot read {}: {e}", path.display())),
    }
}

pub fn save(s: &Settings) -> Result<()> {
    let path = settings_path()?;
    std::fs::create_dir_all(config::dir()?)?;
    // Write beside the file, then rename, so a crash cannot leave it half-written.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(s)?)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(())
}

// ---- validation -----------------------------------------------------------

fn http_url(s: &str) -> Option<url::Url> {
    url::Url::parse(s.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

/// The file name the publisher uses: the last URL path segment. This is the
/// name looked up in checksum listings; it is not the name saved locally.
pub fn remote_name(image_url: &str) -> Result<String> {
    let u = http_url(image_url).ok_or_else(|| anyhow!("The image link must be an http(s) URL"))?;
    let name = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("").to_string();
    let safe = !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c));
    if !safe {
        bail!("The image link must end in a plain file name such as ubuntu.iso");
    }
    let lower = name.to_lowercase();
    if !IMAGE_EXTS.iter().any(|e| lower.ends_with(e)) {
        bail!("The image link must point at an iso, img, dd, vhd, vhdx, zip, gz or img.xz file");
    }
    Ok(name)
}

/// The name an entry is saved under in the images folder:
/// `<image part of the row name>.<publisher's file name>`, for example
/// `Talos1.14.8.metal-amd64.iso`. Publishers reuse generic names such as
/// `metal-amd64.iso` across versions, so the row name keeps them apart.
pub fn local_name(e: &ImageEntry) -> Result<String> {
    let remote = remote_name(&e.image_url)?;
    let image = e.name.split_once(':').map(|(_, i)| i).unwrap_or(&e.name);
    let label: String = image
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-+".contains(c) { c } else { '-' })
        .collect();
    let label = label.trim_matches(|c| c == '.' || c == '-');
    Ok(if label.is_empty() { remote } else { format!("{label}.{remote}") })
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Checks that need no network. Returns human-readable problems.
pub fn check_format(e: &ImageEntry, existing: &[ImageEntry]) -> Vec<String> {
    let mut errs = Vec::new();
    let name = e.name.trim();
    match name.split_once(':') {
        Some((site, image)) if !site.trim().is_empty() && !image.trim().is_empty() => {}
        _ => errs.push("Name must look like Site:Image, for example Github:Talos1.14.8".to_string()),
    }
    if name.chars().count() > 80 {
        errs.push("Name is too long (80 characters at most)".into());
    }
    if existing.iter().any(|x| x.id != e.id && x.name.eq_ignore_ascii_case(name)) {
        errs.push(format!("There is already a row named {name}"));
    }
    if http_url(&e.info_url).is_none() {
        errs.push("The information link must be an http(s) URL".into());
    }
    let has_image = !e.image_url.trim().is_empty();
    if has_image {
        match local_name(e) {
            Err(err) => errs.push(err.to_string()),
            // Two rows may share a file only when they download the same thing.
            Ok(file) => {
                let clash = existing.iter().find(|x| {
                    x.id != e.id
                        && x.image_url.trim() != e.image_url.trim()
                        && local_name(x).map(|f| f.eq_ignore_ascii_case(&file)).unwrap_or(false)
                });
                if let Some(x) = clash {
                    errs.push(format!(
                        "This image would be saved as {file}, the same file as row {}. Change the part of the name after the colon, for example by adding the version",
                        x.name
                    ));
                }
            }
        }
    }
    let c = e.checksum.trim();
    if !c.is_empty() && !has_image {
        errs.push("A checksum needs an image link to go with it".into());
    }
    if !c.is_empty() && !is_sha256(c) && !http_url(c).map(|u| u.scheme() == "https").unwrap_or(false) {
        errs.push("Checksum must be a 64-character SHA-256 value or an https link to a checksum file".into());
    }
    errs
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent("etchy/0.1")
        .build()
}

fn net_err(e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::Status(code, _) => anyhow!("the server answered HTTP {code}"),
        ureq::Error::Transport(t) => anyhow!("{t}"),
    }
}

/// Is the URL reachable? Returns the advertised size when the server gives one.
fn probe(agent: &ureq::Agent, url: &str) -> Result<Option<u64>> {
    let size = |r: &ureq::Response| r.header("Content-Length").and_then(|v| v.parse().ok());
    match agent.head(url).call() {
        Ok(r) => Ok(size(&r)),
        // Some servers refuse HEAD; ask for the first byte instead.
        Err(ureq::Error::Status(_, _)) => {
            let r = agent.get(url).set("Range", "bytes=0-0").call().map_err(net_err)?;
            let total = r.header("Content-Range").and_then(|v| v.rsplit('/').next()).and_then(|v| v.parse().ok());
            Ok(total)
        }
        Err(e) => Err(net_err(e)),
    }
}

/// Find the SHA-256 for `file` in a checksum listing (GNU or BSD layout).
pub fn parse_checksums(text: &str, file: &str) -> Option<String> {
    let mut all = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        // BSD: SHA256 (name) = hex
        if let Some(rest) = line.strip_prefix("SHA256 (") {
            if let Some((name, hex)) = rest.split_once(") = ") {
                if is_sha256(hex.trim()) {
                    all.push(hex.trim().to_lowercase());
                    if name.rsplit('/').next() == Some(file) {
                        return Some(hex.trim().to_lowercase());
                    }
                }
            }
            continue;
        }
        // GNU: hex  name   or   hex *name
        let mut parts = line.split_whitespace();
        if let (Some(hex), Some(name)) = (parts.next(), parts.next()) {
            if is_sha256(hex) {
                all.push(hex.to_lowercase());
                if name.trim_start_matches('*').rsplit('/').next() == Some(file) {
                    return Some(hex.to_lowercase());
                }
            }
        } else if is_sha256(line) {
            all.push(line.to_lowercase());
        }
    }
    // A file holding a single digest is taken to be for this image.
    (all.len() == 1).then(|| all.remove(0))
}

fn expected_hash(agent: &ureq::Agent, e: &ImageEntry) -> Result<Option<String>> {
    let c = e.checksum.trim();
    if c.is_empty() {
        return Ok(None);
    }
    if is_sha256(c) {
        return Ok(Some(c.to_lowercase()));
    }
    let file = remote_name(&e.image_url)?;
    let mut text = String::new();
    agent
        .get(c)
        .call()
        .map_err(|err| anyhow!("The checksum file could not be fetched: {}", net_err(err)))?
        .into_reader()
        .take(4 * 1024 * 1024)
        .read_to_string(&mut text)
        .context("The checksum link did not return text")?;
    parse_checksums(&text, &file)
        .map(Some)
        .ok_or_else(|| anyhow!("The checksum file has no SHA-256 entry for {file}"))
}

#[derive(Serialize, Default)]
pub struct Check {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub size: Option<u64>,
}

/// Full validation of a proposed row: format first, then the links themselves.
pub fn check(e: &ImageEntry) -> Result<Check> {
    let settings = load()?;
    let mut out = Check { errors: check_format(e, &settings.table_images_active), ..Default::default() };
    if !out.errors.is_empty() {
        return Ok(out);
    }
    let agent = agent();
    if let Err(err) = probe(&agent, e.info_url.trim()) {
        out.warnings.push(format!("The information link could not be reached ({err})."));
    }
    if e.image_url.trim().is_empty() {
        out.warnings.push("No image link: this row will be a bookmark only, with nothing to download.".into());
        return Ok(out);
    }
    match probe(&agent, e.image_url.trim()) {
        Ok(size) => out.size = size,
        Err(err) => out.errors.push(format!("The image link could not be reached: {err}")),
    }
    if e.checksum.trim().is_empty() {
        out.warnings.push("No checksum given: downloads of this image cannot be verified.".into());
    } else if let Err(err) = expected_hash(&agent, e) {
        out.errors.push(err.to_string());
    }
    if e.image_url.trim().starts_with("http://") {
        out.warnings.push("The image link is plain http, so the download itself is not protected in transit.".into());
    }
    Ok(out)
}

// ---- table edits ----------------------------------------------------------

pub fn add(mut e: ImageEntry) -> Result<()> {
    let mut s = load()?;
    e.id = new_id();
    e.name = e.name.trim().to_string();
    e.info_url = e.info_url.trim().to_string();
    e.image_url = e.image_url.trim().to_string();
    e.checksum = e.checksum.trim().to_string();
    let errs = check_format(&e, &s.table_images_active);
    if !errs.is_empty() {
        bail!(errs.join("; "));
    }
    s.table_images_active.push(e);
    save(&s)
}

fn move_row(from: &mut Vec<ImageEntry>, to: &mut Vec<ImageEntry>, id: &str) -> Result<()> {
    let i = from.iter().position(|x| x.id == id).ok_or_else(|| anyhow!("That row no longer exists"))?;
    to.push(from.remove(i));
    Ok(())
}

pub fn remove(id: &str) -> Result<()> {
    let mut s = load()?;
    move_row(&mut s.table_images_active, &mut s.table_images_deleted, id)?;
    save(&s)
}

pub fn restore(id: &str) -> Result<()> {
    let mut s = load()?;
    move_row(&mut s.table_images_deleted, &mut s.table_images_active, id)?;
    save(&s)
}

// ---- view -----------------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
struct Receipt {
    sha256: String,
    verified: bool,
    source: String,
}

fn receipt_path(file: &str) -> Result<PathBuf> {
    Ok(images_dir()?.join(format!("{file}.etchy.json")))
}

#[derive(Serialize)]
pub struct Row {
    #[serde(flatten)]
    pub entry: ImageEntry,
    pub file: String,
    pub downloaded: bool,
    pub verified: bool,
    pub bytes: u64,
    /// Format problems, e.g. in a row that was edited by hand.
    pub problems: Vec<String>,
}

#[derive(Serialize)]
pub struct View {
    pub active: Vec<Row>,
    pub deleted: Vec<ImageEntry>,
    pub images_dir: String,
    pub settings_path: String,
}

pub fn view() -> Result<View> {
    let s = load()?;
    let dir = images_dir()?;
    let all = s.table_images_active.clone();
    let active = s
        .table_images_active
        .into_iter()
        .map(|entry| {
            let problems = check_format(&entry, &all);
            let file = local_name(&entry).unwrap_or_default();
            let meta = (!file.is_empty()).then(|| std::fs::metadata(dir.join(&file)).ok()).flatten();
            // A receipt only counts for the link it was downloaded from.
            let verified = meta.is_some()
                && receipt_path(&file)
                    .ok()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .and_then(|t| serde_json::from_str::<Receipt>(&t).ok())
                    .map(|r| r.verified && r.source == entry.image_url)
                    .unwrap_or(false);
            Row { downloaded: meta.is_some(), bytes: meta.map(|m| m.len()).unwrap_or(0), verified, file, entry, problems }
        })
        .collect();
    Ok(View {
        active,
        deleted: s.table_images_deleted,
        images_dir: dir.to_string_lossy().into_owned(),
        settings_path: settings_path()?.to_string_lossy().into_owned(),
    })
}

// ---- download -------------------------------------------------------------

/// A file already in the images folder that was downloaded from `source` and
/// verified against `want`, other than `skip` itself.
fn verified_copy(dir: &std::path::Path, source: &str, want: &str, skip: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(file) = name.strip_suffix(".etchy.json") else { continue };
        if file == skip {
            continue;
        }
        let Some(r) = std::fs::read_to_string(entry.path()).ok().and_then(|t| serde_json::from_str::<Receipt>(&t).ok()) else {
            continue;
        };
        let path = dir.join(file);
        if r.verified && r.source == source && r.sha256 == want && path.is_file() {
            return Some(path);
        }
    }
    None
}

#[derive(Serialize, Clone)]
pub struct Progress {
    pub id: String,
    pub done: u64,
    pub total: u64,
}

#[derive(Serialize)]
pub struct Downloaded {
    pub path: String,
    pub verified: bool,
    pub sha256: String,
}

pub fn download(id: &str, cancel: &AtomicBool, emit: &dyn Fn(Progress)) -> Result<Downloaded> {
    let s = load()?;
    let e = s.table_images_active.iter().find(|x| x.id == id).ok_or_else(|| anyhow!("That row no longer exists"))?;
    if e.image_url.trim().is_empty() {
        bail!("This row has no image link to download");
    }
    let file = local_name(e)?;
    let dir = images_dir()?;
    std::fs::create_dir_all(&dir)?;
    let agent = agent();
    // Resolve the expected digest first, so a bad checksum link fails fast.
    let expected = expected_hash(&agent, e)?;
    let part = dir.join(format!("{file}.part"));
    let hex = |h: Sha256| -> String { h.finalize().iter().map(|b| format!("{b:02x}")).collect() };

    // Another row may already have fetched this exact link. Copy that file
    // instead of downloading again; it is hashed again below like any download.
    let local = expected.as_ref().and_then(|want| verified_copy(&dir, &e.image_url, want, &file));
    let result = (|| -> Result<String> {
        let (mut reader, total): (Box<dyn Read>, u64) = match &local {
            Some(src) => {
                let f = std::fs::File::open(src).with_context(|| format!("Cannot read {}", src.display()))?;
                let len = f.metadata()?.len();
                (Box::new(f), len)
            }
            None => {
                let resp = agent.get(&e.image_url).call().map_err(|err| anyhow!("Download failed: {}", net_err(err)))?;
                let total = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
                (Box::new(resp.into_reader()), total)
            }
        };
        let mut out = std::fs::File::create(&part).with_context(|| format!("Cannot create {}", part.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        let mut last = Instant::now();
        loop {
            if cancel.load(Ordering::SeqCst) {
                bail!("Download cancelled");
            }
            let n = reader.read(&mut buf).context("The connection dropped during the download")?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).context("Could not write the image to disk")?;
            hasher.update(&buf[..n]);
            done += n as u64;
            if last.elapsed() >= Duration::from_millis(150) {
                last = Instant::now();
                emit(Progress { id: id.to_string(), done, total });
            }
        }
        if total > 0 && done != total {
            bail!("The download ended early ({done} of {total} bytes)");
        }
        out.sync_all().ok();
        emit(Progress { id: id.to_string(), done, total: done });
        Ok(hex(hasher))
    })();
    let actual = match result {
        Ok(h) => h,
        Err(err) => {
            let _ = std::fs::remove_file(&part);
            return Err(err);
        }
    };
    if let Some(want) = &expected {
        if *want != actual {
            let _ = std::fs::remove_file(&part);
            bail!("Checksum mismatch for {file}: expected {want}, got {actual}. The file was deleted.");
        }
    }
    let dest = dir.join(&file);
    std::fs::rename(&part, &dest)?;
    let receipt = Receipt { sha256: actual.clone(), verified: expected.is_some(), source: e.image_url.clone() };
    let _ = std::fs::write(receipt_path(&file)?, serde_json::to_string_pretty(&receipt)?);
    Ok(Downloaded { path: dest.to_string_lossy().into_owned(), verified: expected.is_some(), sha256: actual })
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "78a6ded30a72cad468edbe53d624c26a9eb64ebf72012f3b8077fd6b215d08bd";
    const H2: &str = "3770c7a54890f7574a68a8b402e553806a81d6bccfb379554caad3a9a857931e";

    fn entry() -> ImageEntry {
        ImageEntry {
            id: "a".into(),
            name: "Github:Talos1.14.8".into(),
            info_url: "https://github.com/siderolabs/talos/releases".into(),
            image_url: "https://example.org/v1/metal-amd64.iso".into(),
            checksum: String::new(),
        }
    }

    #[test]
    fn checksum_listing_layouts() {
        let gnu = format!("{H2}  other.iso\n{H}  metal-amd64.iso\n");
        assert_eq!(parse_checksums(&gnu, "metal-amd64.iso").as_deref(), Some(H));
        let star = format!("{H} *./images/metal-amd64.iso\n{H2} *x.iso");
        assert_eq!(parse_checksums(&star, "metal-amd64.iso").as_deref(), Some(H));
        let bsd = format!("# Fedora\nSHA256 (metal-amd64.iso) = {H}\nSHA256 (b.iso) = {H2}\n");
        assert_eq!(parse_checksums(&bsd, "metal-amd64.iso").as_deref(), Some(H));
        assert_eq!(parse_checksums(&format!("{}\n", H.to_uppercase()), "anything.iso").as_deref(), Some(H));
        // Several digests and none for this file: refuse to guess.
        assert_eq!(parse_checksums(&gnu, "missing.iso"), None);
    }

    #[test]
    fn format_rules() {
        assert!(check_format(&entry(), &[]).is_empty());
        let bad = |f: fn(&mut ImageEntry)| {
            let mut e = entry();
            f(&mut e);
            check_format(&e, &[]).len()
        };
        assert_eq!(bad(|e| e.name = "NoColon".into()), 1);
        assert_eq!(bad(|e| e.name = ":Image".into()), 1);
        assert_eq!(bad(|e| e.info_url = "ftp://x/y".into()), 1);
        assert_eq!(bad(|e| e.image_url = "https://example.org/download".into()), 1);
        assert_eq!(bad(|e| e.image_url = "https://example.org/a/..%2Fevil.iso".into()), 1);
        assert_eq!(bad(|e| e.checksum = "abc123".into()), 1);
        assert_eq!(bad(|e| e.checksum = "http://example.org/SHA256SUMS".into()), 1);
        assert_eq!(bad(|e| e.checksum = H.into()), 0);
        // Link-only rows are fine, but a checksum without an image is not.
        assert_eq!(bad(|e| e.image_url = String::new()), 0);
        assert_eq!(bad(|e| (e.image_url = String::new(), e.checksum = H.into()).1), 1);
        assert!(seed().iter().all(|e| check_format(e, &[]).is_empty()));
        assert_eq!(seed()[0].name, "DistroWatch:all");
        // Duplicate names are rejected, but a row does not clash with itself.
        let mut other = entry();
        other.id = "b".into();
        other.name = "github:talos1.14.8".into();
        assert_eq!(check_format(&entry(), &[other]).len(), 1);
        assert!(check_format(&entry(), &[entry()]).is_empty());
    }

    #[test]
    fn versions_do_not_share_a_file() {
        let mut a = entry();
        assert_eq!(local_name(&a).unwrap(), "Talos1.14.8.metal-amd64.iso");
        // Same publisher file name, different version: different local file.
        let mut b = entry();
        b.id = "b".into();
        b.name = "Github:Talos 1.15/beta".into();
        b.image_url = "https://example.org/v2/metal-amd64.iso".into();
        assert_eq!(local_name(&b).unwrap(), "Talos-1.15-beta.metal-amd64.iso");
        assert!(check_format(&b, &[a.clone()]).is_empty());
        // The label can never climb out of the images folder.
        b.name = "Site:../../x".into();
        assert_eq!(local_name(&b).unwrap(), "x.metal-amd64.iso");
        // Different links that would land on one file are refused...
        b.name = "Mirror:talos1.14.8".into();
        assert_eq!(check_format(&b, &[a.clone()]).len(), 1);
        // ...but two rows for the very same link may share it.
        b.image_url = a.image_url.clone();
        assert!(check_format(&b, &[a.clone()]).is_empty());
        a.image_url.clear();
        assert!(local_name(&a).is_err());
    }

    #[test]
    fn verified_downloads_are_reused_only_when_they_match() {
        let dir = std::env::temp_dir().join(format!("etchy-reuse-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let put = |file: &str, verified: bool, source: &str| {
            std::fs::write(dir.join(file), b"x").unwrap();
            let r = Receipt { sha256: H.into(), verified, source: source.into() };
            std::fs::write(dir.join(format!("{file}.etchy.json")), serde_json::to_string(&r).unwrap()).unwrap();
        };
        put("a.iso", true, "https://example.org/a.iso");
        put("unverified.iso", false, "https://example.org/u.iso");
        assert_eq!(verified_copy(&dir, "https://example.org/a.iso", H, "b.iso"), Some(dir.join("a.iso")));
        assert_eq!(verified_copy(&dir, "https://example.org/a.iso", H, "a.iso"), None); // itself
        assert_eq!(verified_copy(&dir, "https://example.org/a.iso", H2, "b.iso"), None); // other digest
        assert_eq!(verified_copy(&dir, "https://example.org/other.iso", H, "b.iso"), None); // other link
        assert_eq!(verified_copy(&dir, "https://example.org/u.iso", H, "b.iso"), None); // never verified
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removed_rows_are_kept() {
        let mut active = vec![entry()];
        let mut deleted = vec![];
        move_row(&mut active, &mut deleted, "a").unwrap();
        assert!(active.is_empty());
        assert_eq!(deleted, vec![entry()]);
        move_row(&mut deleted, &mut active, "a").unwrap();
        assert_eq!(active, vec![entry()]);
        assert!(move_row(&mut active, &mut deleted, "zzz").is_err());
    }

    #[test]
    fn unknown_settings_keys_survive() {
        let s: Settings = serde_json::from_str(r#"{"table_images_active":[],"future_thing":{"a":1}}"#).unwrap();
        let out = serde_json::to_string(&s).unwrap();
        assert!(out.contains("future_thing") && out.contains("table_images_deleted"));
    }

    /// Downloads one row of the real table into ~/.etchy/images. Not run by default:
    ///   ETCHY_TEST_ROW="DistroWatch:Talos" cargo test live_download -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_download() {
        let name = std::env::var("ETCHY_TEST_ROW").expect("ETCHY_TEST_ROW");
        let id = load().unwrap().table_images_active.into_iter().find(|e| e.name == name).expect("no such row").id;
        let d = download(&id, &AtomicBool::new(false), &|_| {}).unwrap();
        println!("SAVED {} verified={} sha256={}", d.path, d.verified, d.sha256);
    }
}
