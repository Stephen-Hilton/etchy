//! Measuring and copying partition content (files, folders, zip archives).

use crate::image::{read_err, zip_err, PASSWORD_REQUIRED};
use crate::model::{ContentItem, ContentKind, Event, FAT32_MAX_FILE};
use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

#[derive(Default, Clone, Copy, Debug)]
pub struct Measure {
    pub bytes: u64,
    pub files: u64,
    pub max_file: u64,
    pub encrypted: bool,
}

impl Measure {
    fn add_file(&mut self, len: u64) {
        self.bytes += len;
        self.files += 1;
        self.max_file = self.max_file.max(len);
    }
}

pub fn kind_of(path: &Path) -> ContentKind {
    if path.is_dir() {
        ContentKind::Dir
    } else if path.extension().map(|e| e.eq_ignore_ascii_case("zip")).unwrap_or(false) {
        ContentKind::Zip
    } else {
        ContentKind::File
    }
}

fn skip_name(name: &str) -> bool {
    name == ".DS_Store" || name == ".Spotlight-V100" || name == ".fseventsd" || name == ".Trashes"
}

pub fn measure_dir(dir: &Path) -> Result<Measure> {
    let mut m = Measure::default();
    for e in WalkDir::new(dir).into_iter().filter_entry(|e| !skip_name(&e.file_name().to_string_lossy())) {
        let e = e.with_context(|| format!("Cannot read {}", dir.display()))?;
        if e.file_type().is_file() {
            m.add_file(e.metadata()?.len());
        }
    }
    Ok(m)
}

fn open_zip(path: &Path) -> Result<zip::ZipArchive<BufReader<File>>> {
    let f = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    zip::ZipArchive::new(BufReader::new(f)).with_context(|| format!("{} is not a valid zip file", path.display()))
}

/// Size up one content item. With `check_password`, an encrypted zip is also
/// test-decrypted so a bad password is caught before the drive is touched.
pub fn measure(item: &ContentItem, password: Option<&str>, check_password: bool) -> Result<Measure> {
    let path = Path::new(&item.path);
    if !path.exists() {
        bail!("Content not found: {}", item.path);
    }
    match item.kind {
        ContentKind::Dir => measure_dir(path),
        ContentKind::Zip if item.extract => {
            let mut ar = open_zip(path)?;
            let mut m = Measure::default();
            let mut first_encrypted = None;
            for i in 0..ar.len() {
                let e = ar.by_index_raw(i)?;
                if e.is_dir() {
                    continue;
                }
                m.add_file(e.size());
                if e.encrypted() {
                    m.encrypted = true;
                    first_encrypted.get_or_insert(i);
                }
            }
            if let (true, Some(i)) = (check_password, first_encrypted) {
                let pw = password.ok_or_else(|| anyhow!("{PASSWORD_REQUIRED}: {}", item.path))?;
                let mut e = ar.by_index_decrypt(i, pw.as_bytes()).map_err(zip_err)?;
                let mut probe = vec![0u8; 64 * 1024];
                crate::image::read_full(&mut e, &mut probe).map_err(read_err)?;
            }
            Ok(m)
        }
        _ => {
            let mut m = Measure::default();
            m.add_file(std::fs::metadata(path)?.len());
            Ok(m)
        }
    }
}

pub struct Copier<'a> {
    pub emit: &'a dyn Fn(Event),
    pub label: String,
    pub total: u64,
    pub done: u64,
    /// Target is FAT32: files over 4 GB cannot be stored as they are.
    pub fat32: bool,
    pub wimlib: Option<PathBuf>,
    pub warnings: Vec<String>,
    last: Instant,
    buf: Vec<u8>,
}

impl<'a> Copier<'a> {
    pub fn new(emit: &'a dyn Fn(Event), label: String, total: u64, fat32: bool) -> Self {
        Copier {
            emit,
            label,
            total,
            done: 0,
            fat32,
            wimlib: None,
            warnings: Vec::new(),
            last: Instant::now() - Duration::from_secs(1),
            buf: vec![0u8; 1 << 20],
        }
    }

    fn tick(&mut self, force: bool) {
        if force || self.last.elapsed() >= Duration::from_millis(120) {
            self.last = Instant::now();
            (self.emit)(Event::Progress { label: self.label.clone(), done: self.done, total: self.total });
        }
    }

    fn pump(&mut self, src: &mut dyn Read, dst: &Path) -> Result<()> {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = File::create(dst).with_context(|| format!("Cannot create {}", dst.display()))?;
        loop {
            let n = src.read(&mut self.buf).map_err(read_err)?;
            if n == 0 {
                break;
            }
            out.write_all(&self.buf[..n]).with_context(|| format!("Writing {} failed", dst.display()))?;
            self.done += n as u64;
            self.tick(false);
        }
        Ok(())
    }

    pub fn copy_file(&mut self, src: &Path, dst: &Path) -> Result<()> {
        let len = std::fs::metadata(src)?.len();
        if self.fat32 && len > FAT32_MAX_FILE {
            return self.split_wim(src, dst, len);
        }
        let mut f = File::open(src).with_context(|| format!("Cannot open {}", src.display()))?;
        self.pump(&mut f, dst)
    }

    /// Windows install images over 4 GB are split into .swm parts, which
    /// Windows Setup reads natively.
    fn split_wim(&mut self, src: &Path, dst: &Path, len: u64) -> Result<()> {
        let is_wim = src.extension().map(|e| e.eq_ignore_ascii_case("wim")).unwrap_or(false);
        let (true, Some(tool)) = (is_wim, self.wimlib.clone()) else {
            bail!("{} is larger than 4 GB and cannot be stored on FAT32", src.display());
        };
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let out = Command::new(tool)
            .arg("split")
            .arg(src)
            .arg(dst.with_extension("swm"))
            .arg("3800")
            .output()
            .context("Could not run wimlib-imagex")?;
        if !out.status.success() {
            bail!("Splitting {} failed: {}", src.display(), String::from_utf8_lossy(&out.stderr).trim());
        }
        self.done += len;
        self.tick(true);
        Ok(())
    }

    /// Copy the contents of `src` into `dst`.
    pub fn copy_tree(&mut self, src: &Path, dst: &Path) -> Result<()> {
        let walker = WalkDir::new(src).min_depth(1).into_iter();
        for e in walker.filter_entry(|e| !skip_name(&e.file_name().to_string_lossy())) {
            let e = e?;
            let target = dst.join(e.path().strip_prefix(src)?);
            let ft = e.file_type();
            if ft.is_dir() {
                std::fs::create_dir_all(&target)?;
            } else if ft.is_file() {
                self.copy_file(e.path(), &target)?;
            } else {
                self.warnings.push(format!("Skipped {} (links and special files are not copied)", e.path().display()));
            }
        }
        Ok(())
    }

    fn extract_zip(&mut self, zip_path: &Path, password: Option<&str>, dst: &Path) -> Result<()> {
        let mut ar = open_zip(zip_path)?;
        for i in 0..ar.len() {
            let encrypted = ar.by_index_raw(i)?.encrypted();
            let mut e = if encrypted {
                let pw = password.ok_or_else(|| anyhow!("{PASSWORD_REQUIRED}: {}", zip_path.display()))?;
                ar.by_index_decrypt(i, pw.as_bytes()).map_err(zip_err)?
            } else {
                ar.by_index(i)?
            };
            // enclosed_name rejects absolute paths and `..` escapes.
            let Some(rel) = e.enclosed_name() else {
                self.warnings.push(format!("Skipped unsafe path in {}: {}", zip_path.display(), e.name()));
                continue;
            };
            if rel.starts_with("__MACOSX") || rel.file_name().map(|n| skip_name(&n.to_string_lossy())).unwrap_or(false) {
                continue;
            }
            let target = dst.join(&rel);
            if e.is_dir() {
                std::fs::create_dir_all(&target)?;
            } else {
                if self.fat32 && e.size() > FAT32_MAX_FILE {
                    bail!("{} in {} is larger than 4 GB and cannot be stored on FAT32", rel.display(), zip_path.display());
                }
                self.pump(&mut e, &target)?;
            }
        }
        Ok(())
    }

    /// Place one content item at the root of the partition mounted at `root`.
    pub fn copy_item(&mut self, item: &ContentItem, password: Option<&str>, root: &Path) -> Result<()> {
        let src = Path::new(&item.path);
        let name = src.file_name().ok_or_else(|| anyhow!("Bad content path: {}", item.path))?;
        match item.kind {
            ContentKind::Dir => {
                let target = root.join(name);
                std::fs::create_dir_all(&target)?;
                self.copy_tree(src, &target)?;
            }
            ContentKind::Zip if item.extract => self.extract_zip(src, password, root)?,
            _ => self.copy_file(src, &root.join(name))?,
        }
        self.tick(true);
        Ok(())
    }
}
