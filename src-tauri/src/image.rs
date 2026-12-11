//! Boot image handling: open any supported container as a raw byte stream and
//! work out how the image has to be put on the drive.

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const PASSWORD_REQUIRED: &str = "PASSWORD_REQUIRED";
pub const PASSWORD_WRONG: &str = "PASSWORD_WRONG";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    /// Disk image / hybrid ISO: written from sector 0 of the drive.
    Raw,
    /// Plain (non-hybrid) ISO such as Windows: files copied to a FAT32 partition.
    Extract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Gpt,
    Mbr,
    None,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImageInfo {
    pub mode: BootMode,
    pub size_bytes: u64,
    pub label: Option<String>,
    pub table: TableKind,
    /// How many more partitions the image's own table can take (raw mode).
    pub free_slots: u32,
    pub has_apm: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Container {
    Plain,
    Gz,
    Xz,
    Zip,
    Vhd,
    Vhdx,
}

fn container_for(path: &Path) -> Result<Container> {
    let n = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let c = if n.ends_with(".iso") || n.ends_with(".img") || n.ends_with(".dd") {
        Container::Plain
    } else if n.ends_with(".gz") {
        Container::Gz
    } else if n.ends_with(".xz") {
        Container::Xz
    } else if n.ends_with(".zip") {
        Container::Zip
    } else if n.ends_with(".vhd") {
        Container::Vhd
    } else if n.ends_with(".vhdx") {
        Container::Vhdx
    } else {
        bail!("Unsupported boot image type. Use one of: iso, img, dd, vhd, vhdx, zip, gz, img.xz");
    };
    Ok(c)
}

pub fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn is_image_name(n: &str) -> bool {
    [".iso", ".img", ".dd"].iter().any(|e| n.ends_with(e))
}

/// Map zip-library errors about encryption onto the markers the UI understands.
pub fn zip_err(e: zip::result::ZipError) -> anyhow::Error {
    let s = e.to_string().to_lowercase();
    if s.contains("password") {
        anyhow!(PASSWORD_WRONG)
    } else {
        anyhow!(e)
    }
}

/// Run `f` over the image's raw bytes. The second argument is the raw size when
/// the container states it up front.
pub fn with_stream<T>(
    path: &Path,
    password: Option<&str>,
    tmp: &Path,
    f: impl FnOnce(&mut dyn Read, Option<u64>) -> Result<T>,
) -> Result<T> {
    let open = || File::open(path).with_context(|| format!("Cannot open {}", path.display()));
    match container_for(path)? {
        Container::Plain => {
            let file = open()?;
            let len = file.metadata()?.len();
            f(&mut BufReader::with_capacity(1 << 20, file), Some(len))
        }
        Container::Gz => {
            let mut r = flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, open()?));
            f(&mut r, None)
        }
        Container::Xz => {
            let mut r = xz2::read::XzDecoder::new_multi_decoder(BufReader::with_capacity(1 << 20, open()?));
            f(&mut r, None)
        }
        Container::Zip => {
            let mut ar = zip::ZipArchive::new(BufReader::new(open()?)).context("Not a valid zip file")?;
            let mut found = Vec::new();
            for i in 0..ar.len() {
                let e = ar.by_index_raw(i)?;
                let n = e.name().to_lowercase();
                if !e.is_dir() && !n.starts_with("__macosx/") && is_image_name(&n) {
                    found.push((i, e.encrypted()));
                }
            }
            if found.len() != 1 {
                bail!(
                    "A bootable zip must contain exactly one .iso, .img or .dd file (found {})",
                    found.len()
                );
            }
            let (i, encrypted) = found[0];
            let mut e = if encrypted {
                let pw = password.filter(|p| !p.is_empty()).ok_or_else(|| anyhow!(PASSWORD_REQUIRED))?;
                ar.by_index_decrypt(i, pw.as_bytes()).map_err(zip_err)?
            } else {
                ar.by_index(i)?
            };
            let size = e.size();
            f(&mut e, Some(size))
        }
        Container::Vhd => {
            let (mut r, size) = open_vhd(open()?)?;
            f(&mut *r, Some(size))
        }
        Container::Vhdx => {
            let raw = vhdx_to_raw(path, tmp)?;
            let file = File::open(&raw)?;
            let len = file.metadata()?.len();
            f(&mut BufReader::with_capacity(1 << 20, file), Some(len))
        }
    }
}

// ---- VHD ------------------------------------------------------------------

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

struct VhdDynamic {
    f: File,
    bat: Vec<u32>,
    block: u64,
    bitmap: u64,
    size: u64,
    pos: u64,
}

impl Read for VhdDynamic {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let blk = (self.pos / self.block) as usize;
        let off = self.pos % self.block;
        let n = (buf.len() as u64).min(self.block - off).min(self.size - self.pos) as usize;
        match self.bat.get(blk).copied().unwrap_or(u32::MAX) {
            u32::MAX => buf[..n].fill(0),
            sector => {
                self.f.seek(SeekFrom::Start(sector as u64 * 512 + self.bitmap + off))?;
                self.f.read_exact(&mut buf[..n])?;
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

fn open_vhd(mut f: File) -> Result<(Box<dyn Read>, u64)> {
    let len = f.metadata()?.len();
    if len < 512 {
        bail!("VHD file is too small");
    }
    let mut footer = [0u8; 512];
    f.seek(SeekFrom::Start(len - 512))?;
    f.read_exact(&mut footer)?;
    if &footer[..8] != b"conectix" {
        bail!("Not a valid VHD file (footer missing)");
    }
    let size = be64(&footer[48..]);
    match be32(&footer[60..]) {
        2 => {
            f.seek(SeekFrom::Start(0))?;
            Ok((Box::new(BufReader::with_capacity(1 << 20, f).take(size)), size))
        }
        3 => {
            let dyn_off = be64(&footer[16..]);
            let mut h = [0u8; 1024];
            f.seek(SeekFrom::Start(dyn_off))?;
            f.read_exact(&mut h)?;
            if &h[..8] != b"cxsparse" {
                bail!("Corrupt dynamic VHD header");
            }
            let table = be64(&h[16..]);
            let entries = be32(&h[28..]) as usize;
            let block = be32(&h[32..]) as u64;
            if block == 0 || block % 512 != 0 || entries > 4_000_000 {
                bail!("Corrupt dynamic VHD header");
            }
            let mut raw = vec![0u8; entries * 4];
            f.seek(SeekFrom::Start(table))?;
            f.read_exact(&mut raw)?;
            let bat = raw.chunks(4).map(be32).collect();
            let bitmap = (block / 512).div_ceil(8).div_ceil(512) * 512;
            Ok((Box::new(VhdDynamic { f, bat, block, bitmap, size, pos: 0 }), size))
        }
        4 => bail!("Differencing VHDs are not supported; merge it into its parent first"),
        t => bail!("Unknown VHD disk type {t}"),
    }
}

/// VHDX has no native reader here; convert through qemu-img into a cached raw file.
fn vhdx_to_raw(path: &Path, tmp: &Path) -> Result<PathBuf> {
    let meta = std::fs::metadata(path)?;
    let stamp = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let key = crc32fast::hash(format!("{}|{}|{}", path.display(), meta.len(), stamp).as_bytes());
    let out = tmp.join(format!("vhdx-{key:08x}.raw"));
    if out.exists() {
        return Ok(out);
    }
    let tool = crate::platform::find_tool("qemu-img").ok_or_else(|| {
        anyhow!("VHDX images need qemu-img to convert them. Install it (macOS: brew install qemu) and try again.")
    })?;
    std::fs::create_dir_all(tmp)?;
    let part = out.with_extension("part");
    let res = Command::new(tool)
        .args(["convert", "-O", "raw"])
        .arg(path)
        .arg(&part)
        .output()
        .context("Could not run qemu-img")?;
    if !res.status.success() {
        let _ = std::fs::remove_file(&part);
        bail!("qemu-img failed: {}", String::from_utf8_lossy(&res.stderr).trim());
    }
    std::fs::rename(&part, &out)?;
    Ok(out)
}

// ---- classification -------------------------------------------------------

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

/// True when sector 0 is a filesystem boot sector rather than an MBR.
fn looks_like_vbr(s0: &[u8]) -> bool {
    &s0[3..11] == b"NTFS    " || &s0[3..11] == b"EXFAT   " || &s0[54..57] == b"FAT" || &s0[82..87] == b"FAT32"
}

pub fn table_kind(head: &[u8]) -> TableKind {
    if head.len() < 1024 || head[510] != 0x55 || head[511] != 0xAA {
        return TableKind::None;
    }
    let entries: Vec<&[u8]> = (0..4).map(|i| &head[446 + 16 * i..462 + 16 * i]).collect();
    let sane = entries.iter().all(|e| e[0] == 0 || e[0] == 0x80);
    let any = entries.iter().any(|e| le32(&e[12..]) != 0);
    if !sane || !any || looks_like_vbr(head) {
        return TableKind::None;
    }
    let protective = entries.iter().any(|e| e[4] == 0xEE);
    if protective && &head[512..520] == b"EFI PART" {
        TableKind::Gpt
    } else {
        TableKind::Mbr
    }
}

fn has_apm(head: &[u8]) -> bool {
    [512usize, 2048].iter().any(|&o| head.len() > o + 2 && &head[o..o + 2] == b"PM")
}

fn free_slots(head: &[u8], table: TableKind) -> u32 {
    match table {
        TableKind::None => 0,
        TableKind::Mbr => (0..4)
            .filter(|i| head[446 + 16 * i..462 + 16 * i].iter().all(|&b| b == 0))
            .count() as u32,
        TableKind::Gpt => {
            let num = le32(&head[512 + 80..]) as usize;
            let esz = le32(&head[512 + 84..]) as usize;
            let lba = u64::from_le_bytes(head[512 + 72..512 + 80].try_into().unwrap()) as usize;
            let start = lba * 512;
            if esz < 128 || num > 1024 || start + num * esz > head.len() {
                // Entry array lies outside what we sampled; the build re-checks on disk.
                return 128;
            }
            (0..num)
                .filter(|i| head[start + i * esz..start + i * esz + 16].iter().all(|&b| b == 0))
                .count() as u32
        }
    }
}

pub fn classify(head: &[u8], size_bytes: u64) -> Result<ImageInfo> {
    if head.len() < 1024 {
        bail!("File is too small to be a boot image");
    }
    let iso = head.len() >= 0x8006 && &head[0x8001..0x8006] == b"CD001";
    let label = if iso && head.len() >= 0x8048 {
        let s = String::from_utf8_lossy(&head[0x8028..0x8048])
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    };
    let table = table_kind(head);
    let boot_sector = head[510] == 0x55 && head[511] == 0xAA;
    let mode = if table != TableKind::None {
        BootMode::Raw
    } else if iso {
        BootMode::Extract
    } else if boot_sector {
        // A bare filesystem image (no partition table): still written raw.
        BootMode::Raw
    } else {
        bail!("This file does not look like a bootable disk image or ISO");
    };
    Ok(ImageInfo {
        mode,
        size_bytes,
        label,
        table,
        free_slots: free_slots(head, table),
        has_apm: has_apm(head),
    })
}

pub fn inspect(path: &Path, password: Option<&str>, tmp: &Path) -> Result<ImageInfo> {
    with_stream(path, password, tmp, |r, known| {
        let mut head = vec![0u8; 128 * 1024];
        let n = read_full(r, &mut head).map_err(read_err)?;
        head.truncate(n);
        let size = match known {
            Some(s) => s,
            None => n as u64 + io::copy(r, &mut io::sink()).map_err(read_err)?,
        };
        classify(&head, size)
    })
}

/// Decompression errors on an encrypted zip usually mean a bad password.
pub fn read_err(e: io::Error) -> anyhow::Error {
    let s = e.to_string().to_lowercase();
    if s.contains("password") || s.contains("checksum") || s.contains("crc") {
        anyhow!(PASSWORD_WRONG)
    } else {
        anyhow!("Could not read the image: {e}")
    }
}

/// Produce a plain .iso on disk for images that have to be mounted.
pub fn materialize(path: &Path, password: Option<&str>, tmp: &Path) -> Result<(PathBuf, bool)> {
    if container_for(path)? == Container::Plain {
        return Ok((path.to_path_buf(), false));
    }
    std::fs::create_dir_all(tmp)?;
    let out = tmp.join(format!("boot-{}.iso", std::process::id()));
    with_stream(path, password, tmp, |r, _| {
        let mut f = File::create(&out)?;
        io::copy(r, &mut f).map_err(read_err)?;
        Ok(())
    })?;
    Ok((out, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank() -> Vec<u8> {
        vec![0u8; 0x9000]
    }

    fn with_mbr(mut h: Vec<u8>, ptype: u8) -> Vec<u8> {
        h[510] = 0x55;
        h[511] = 0xAA;
        h[446] = 0x80;
        h[446 + 4] = ptype;
        h[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        h[446 + 12..446 + 16].copy_from_slice(&1000u32.to_le_bytes());
        h
    }

    #[test]
    fn plain_iso_is_extracted() {
        let mut h = blank();
        h[0x8001..0x8006].copy_from_slice(b"CD001");
        h[0x8028..0x802B].copy_from_slice(b"WIN");
        let i = classify(&h, 1).unwrap();
        assert_eq!(i.mode, BootMode::Extract);
        assert_eq!(i.label.as_deref(), Some("WIN"));
    }

    #[test]
    fn hybrid_iso_is_raw() {
        let mut h = with_mbr(blank(), 0x17);
        h[0x8001..0x8006].copy_from_slice(b"CD001");
        let i = classify(&h, 1).unwrap();
        assert_eq!((i.mode, i.table, i.free_slots), (BootMode::Raw, TableKind::Mbr, 3));
    }

    #[test]
    fn gpt_needs_protective_mbr() {
        let mut h = with_mbr(blank(), 0xEE);
        h[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(table_kind(&h), TableKind::Gpt);
        let mut h = with_mbr(blank(), 0x0C);
        h[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(table_kind(&h), TableKind::Mbr);
    }

    #[test]
    fn filesystem_image_has_no_table() {
        let mut h = with_mbr(blank(), 0x0C);
        h[82..87].copy_from_slice(b"FAT32");
        let i = classify(&h, 1).unwrap();
        assert_eq!((i.mode, i.table), (BootMode::Raw, TableKind::None));
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(classify(&blank(), 1).is_err());
    }
}
