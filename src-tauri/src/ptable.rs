//! Minimal GPT / MBR editing, used when partitions are appended after a
//! raw-written boot image and when marking GPT partitions read-only.
//! Everything is done in whole 512-byte sectors so it works on raw devices.

use crate::image::TableKind;
use crate::model::FsType;
use anyhow::{bail, ensure, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use uuid::Uuid;

pub const SEC: u64 = 512;
/// Partitions start on 1 MiB boundaries.
const ALIGN: u64 = 2048;
const GPT_READ_ONLY: u64 = 1 << 60;

pub struct NewPart {
    pub bytes: u64,
    pub fs: FsType,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub offset: u64,
    pub bytes: u64,
}

fn read_at<D: Read + Seek>(dev: &mut D, off: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    dev.seek(SeekFrom::Start(off))?;
    dev.read_exact(&mut buf)?;
    Ok(buf)
}

fn write_at<D: Write + Seek>(dev: &mut D, off: u64, data: &[u8]) -> Result<()> {
    dev.seek(SeekFrom::Start(off))?;
    dev.write_all(data)?;
    Ok(())
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}
fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}
fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

fn gpt_type(fs: FsType) -> &'static str {
    match fs {
        FsType::Hfsplus => "48465300-0000-11AA-AA11-00306543ECAC",
        FsType::Apfs => "7C3457EF-0000-11AA-AA11-00306543ECAC",
        FsType::Ext4 => "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
        _ => "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
    }
}

fn mbr_type(fs: FsType) -> Result<u8> {
    Ok(match fs {
        FsType::Fat32 => 0x0C,
        FsType::Exfat | FsType::Ntfs => 0x07,
        FsType::Ext4 => 0x83,
        FsType::Hfsplus => 0xAF,
        FsType::Apfs => bail!("APFS partitions need a GPT drive, but this boot image uses an MBR partition table"),
        FsType::Image => bail!("internal: image placeholder has no partition type"),
    })
}

pub fn detect<D: Read + Seek>(dev: &mut D) -> Result<TableKind> {
    Ok(crate::image::table_kind(&read_at(dev, 0, 1024)?))
}

// ---- GPT ------------------------------------------------------------------

struct Gpt {
    hdr: Vec<u8>,
    hsize: usize,
    arr: Vec<u8>,
    arr_bytes: usize,
    entries_lba: u64,
    num: usize,
    esz: usize,
}

impl Gpt {
    fn read<D: Read + Seek>(dev: &mut D) -> Result<Gpt> {
        let hdr = read_at(dev, SEC, 512)?;
        ensure!(&hdr[..8] == b"EFI PART", "No GPT header found on the drive");
        let hsize = le32(&hdr[12..]) as usize;
        ensure!((92..=512).contains(&hsize), "GPT header has an invalid size");
        let mut tmp = hdr.clone();
        tmp[16..20].fill(0);
        ensure!(crc32fast::hash(&tmp[..hsize]) == le32(&hdr[16..]), "GPT header checksum mismatch");
        let entries_lba = le64(&hdr[72..]);
        let num = le32(&hdr[80..]) as usize;
        let esz = le32(&hdr[84..]) as usize;
        ensure!(esz >= 128 && esz % 8 == 0 && num > 0 && num <= 4096, "GPT entry table has an unexpected shape");
        let arr_bytes = num * esz;
        let arr = read_at(dev, entries_lba * SEC, align_up(arr_bytes as u64, SEC) as usize)?;
        ensure!(
            crc32fast::hash(&arr[..arr_bytes]) == le32(&hdr[88..]),
            "GPT partition entries checksum mismatch"
        );
        Ok(Gpt { hdr, hsize, arr, arr_bytes, entries_lba, num, esz })
    }

    fn arr_secs(&self) -> u64 {
        self.arr.len() as u64 / SEC
    }
    fn entry(&self, i: usize) -> &[u8] {
        &self.arr[i * self.esz..(i + 1) * self.esz]
    }
    fn entry_mut(&mut self, i: usize) -> &mut [u8] {
        let e = self.esz;
        &mut self.arr[i * e..(i + 1) * e]
    }
    fn used(&self, i: usize) -> bool {
        self.entry(i)[..16].iter().any(|&b| b != 0)
    }

    fn seal(hdr: &mut [u8], hsize: usize) {
        hdr[16..20].fill(0);
        let crc = crc32fast::hash(&hdr[..hsize]);
        hdr[16..20].copy_from_slice(&crc.to_le_bytes());
    }

    /// Write primary and backup copies, with the backup at the end of the disk.
    fn write<D: Write + Seek>(&mut self, dev: &mut D, disk_secs: u64) -> Result<()> {
        let arr_secs = self.arr_secs();
        let arr_crc = crc32fast::hash(&self.arr[..self.arr_bytes]);
        let backup_lba = disk_secs - 1;
        let backup_arr = backup_lba - arr_secs;

        let mut p = self.hdr.clone();
        p[24..32].copy_from_slice(&1u64.to_le_bytes());
        p[32..40].copy_from_slice(&backup_lba.to_le_bytes());
        p[48..56].copy_from_slice(&(backup_arr - 1).to_le_bytes());
        p[72..80].copy_from_slice(&self.entries_lba.to_le_bytes());
        p[88..92].copy_from_slice(&arr_crc.to_le_bytes());
        let mut b = p.clone();
        Self::seal(&mut p, self.hsize);
        b[24..32].copy_from_slice(&backup_lba.to_le_bytes());
        b[32..40].copy_from_slice(&1u64.to_le_bytes());
        b[72..80].copy_from_slice(&backup_arr.to_le_bytes());
        Self::seal(&mut b, self.hsize);

        write_at(dev, self.entries_lba * SEC, &self.arr)?;
        write_at(dev, SEC, &p)?;
        write_at(dev, backup_arr * SEC, &self.arr)?;
        write_at(dev, backup_lba * SEC, &b)?;
        self.hdr = p;
        Ok(())
    }
}

fn append_gpt<D: Read + Write + Seek>(dev: &mut D, disk_bytes: u64, image_bytes: u64, parts: &[NewPart]) -> Result<Vec<Placed>> {
    let disk_secs = disk_bytes / SEC;
    let mut g = Gpt::read(dev)?;
    let last_usable = disk_secs - g.arr_secs() - 2;
    let mut next = image_bytes.div_ceil(SEC);
    for i in 0..g.num {
        if g.used(i) {
            let end = le64(&g.entry(i)[40..]);
            if end < disk_secs {
                next = next.max(end + 1);
            }
        }
    }
    let mut placed = Vec::new();
    for p in parts {
        let start = align_up(next, ALIGN);
        let secs = p.bytes / SEC;
        ensure!(secs > 0, "Partition {} has no size", p.name);
        let end = start + secs - 1;
        ensure!(end <= last_usable, "Partition {} does not fit after the boot image", p.name);
        let Some(slot) = (0..g.num).find(|&i| !g.used(i)) else {
            bail!("The boot image's GPT has no free entries left for extra partitions");
        };
        let e = g.entry_mut(slot);
        e.fill(0);
        e[..16].copy_from_slice(&Uuid::parse_str(gpt_type(p.fs))?.to_bytes_le());
        e[16..32].copy_from_slice(&Uuid::new_v4().to_bytes_le());
        e[32..40].copy_from_slice(&start.to_le_bytes());
        e[40..48].copy_from_slice(&end.to_le_bytes());
        for (i, u) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + i * 2..58 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        placed.push(Placed { offset: start * SEC, bytes: secs * SEC });
        next = end + 1;
    }
    g.write(dev, disk_secs)?;

    // Stretch the protective MBR entry over the whole drive.
    let mut s0 = read_at(dev, 0, 512)?;
    for i in 0..4 {
        let e = &mut s0[446 + 16 * i..462 + 16 * i];
        if e[4] == 0xEE && le32(&e[8..]) == 1 {
            let size = (disk_secs - 1).min(u32::MAX as u64) as u32;
            e[12..16].copy_from_slice(&size.to_le_bytes());
        }
    }
    write_at(dev, 0, &s0)?;
    Ok(placed)
}

/// Set the GPT read-only attribute on the partitions starting at `offsets`.
/// Returns how many entries were updated.
pub fn set_gpt_readonly<D: Read + Write + Seek>(dev: &mut D, disk_bytes: u64, offsets: &[u64]) -> Result<usize> {
    let mut g = Gpt::read(dev)?;
    let mut hit = 0;
    for i in 0..g.num {
        if g.used(i) && offsets.contains(&(le64(&g.entry(i)[32..]) * SEC)) {
            let attrs = le64(&g.entry(i)[48..]) | GPT_READ_ONLY;
            g.entry_mut(i)[48..56].copy_from_slice(&attrs.to_le_bytes());
            hit += 1;
        }
    }
    if hit > 0 {
        g.write(dev, disk_bytes / SEC)?;
    }
    Ok(hit)
}

// ---- MBR ------------------------------------------------------------------

fn append_mbr<D: Read + Write + Seek>(dev: &mut D, disk_bytes: u64, image_bytes: u64, parts: &[NewPart]) -> Result<Vec<Placed>> {
    let disk_secs = disk_bytes / SEC;
    let mut s0 = read_at(dev, 0, 512)?;
    let mut next = image_bytes.div_ceil(SEC);
    for i in 0..4 {
        let e = &s0[446 + 16 * i..462 + 16 * i];
        let end = le32(&e[8..]) as u64 + le32(&e[12..]) as u64;
        if end <= disk_secs {
            next = next.max(end);
        }
    }
    let mut placed = Vec::new();
    for p in parts {
        let ptype = mbr_type(p.fs)?;
        let Some(slot) = (0..4).find(|i| s0[446 + 16 * i..462 + 16 * i].iter().all(|&b| b == 0)) else {
            bail!("The boot image's MBR partition table is full; it cannot take partition {}", p.name);
        };
        let start = align_up(next, ALIGN);
        let secs = p.bytes / SEC;
        ensure!(secs > 0, "Partition {} has no size", p.name);
        ensure!(start + secs <= disk_secs, "Partition {} does not fit after the boot image", p.name);
        ensure!(start + secs <= u32::MAX as u64, "Partition {} lies beyond the 2 TiB limit of MBR", p.name);
        let e = &mut s0[446 + 16 * slot..462 + 16 * slot];
        e[0] = 0;
        e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        e[4] = ptype;
        e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        e[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(secs as u32).to_le_bytes());
        placed.push(Placed { offset: start * SEC, bytes: secs * SEC });
        next = start + secs;
    }
    write_at(dev, 0, &s0)?;
    Ok(placed)
}

/// Add partitions after a boot image already written at the start of `dev`.
pub fn append<D: Read + Write + Seek>(dev: &mut D, disk_bytes: u64, image_bytes: u64, parts: &[NewPart]) -> Result<(TableKind, Vec<Placed>)> {
    let kind = detect(dev)?;
    let placed = match kind {
        TableKind::Gpt => append_gpt(dev, disk_bytes, image_bytes, parts)?,
        TableKind::Mbr => append_mbr(dev, disk_bytes, image_bytes, parts)?,
        TableKind::None => bail!("The boot image has no partition table, so extra partitions cannot be added next to it"),
    };
    Ok((kind, placed))
}

/// Hybrid ISOs often carry an Apple Partition Map as well. macOS prefers it over
/// the GPT/MBR and would then not see appended partitions, so blank the map's
/// signatures. Only very old Macs rely on it to boot. Returns true if one was found.
pub fn neutralise_apm<D: Read + Write + Seek>(dev: &mut D) -> Result<bool> {
    // Never touch sectors that belong to a valid GPT.
    let protected = match Gpt::read(dev) {
        Ok(g) => vec![(SEC, SEC * 2), (g.entries_lba * SEC, (g.entries_lba + g.arr_secs()) * SEC)],
        Err(_) => vec![],
    };
    let mut found = false;
    for bs in [512u64, 2048] {
        for i in 1..64u64 {
            let off = i * bs;
            if protected.iter().any(|&(a, b)| off >= a && off < b) {
                break;
            }
            let mut sec = read_at(dev, off, 512)?;
            if &sec[..2] != b"PM" {
                break;
            }
            sec[0] = 0;
            sec[1] = 0;
            write_at(dev, off, &sec)?;
            found = true;
        }
    }
    Ok(found)
}

/// Sectors taken off the drive by [`hide_iso_descriptors`], to be put back
/// with [`restore`].
pub type Held = Vec<(u64, Vec<u8>)>;

/// Blank the ISO 9660 volume descriptors of a hybrid ISO, returning them.
///
/// While they are on the drive macOS takes the whole drive for a CD file
/// system and refuses to format any partition added after the image
/// ("MediaKit reports no such partition"). They sit at 32 KiB, past the
/// partition table, and are written back once formatting is over.
pub fn hide_iso_descriptors<D: Read + Write + Seek>(dev: &mut D) -> Result<Held> {
    let mut held = Vec::new();
    for i in 16..64u64 {
        let off = i * 2048;
        let sec = read_at(dev, off, 2048)?;
        if &sec[1..6] != b"CD001" {
            break;
        }
        write_at(dev, off, &[0u8; 2048])?;
        held.push((off, sec));
    }
    Ok(held)
}

pub fn restore<D: Write + Seek>(dev: &mut D, held: &Held) -> Result<()> {
    for (off, data) in held {
        write_at(dev, *off, data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn iso_descriptors_are_hidden_and_put_back() {
        let mut img = vec![7u8; 64 * 2048];
        for (i, kind) in [1u8, 0, 255].into_iter().enumerate() {
            let at = (16 + i) * 2048;
            img[at] = kind;
            img[at + 1..at + 6].copy_from_slice(b"CD001");
        }
        let orig = img.clone();
        let mut dev = Cursor::new(img);
        let held = hide_iso_descriptors(&mut dev).unwrap();
        assert_eq!(held.len(), 3);
        let now = dev.get_ref();
        assert!(now[16 * 2048..19 * 2048].iter().all(|&b| b == 0));
        assert_eq!(now[..16 * 2048], orig[..16 * 2048]);
        assert_eq!(now[19 * 2048..], orig[19 * 2048..]);
        restore(&mut dev, &held).unwrap();
        assert_eq!(dev.get_ref(), &orig);
        // A plain disk image has nothing to hide and is left alone.
        let mut plain = Cursor::new(vec![7u8; 64 * 2048]);
        assert!(hide_iso_descriptors(&mut plain).unwrap().is_empty());
        assert!(plain.get_ref().iter().all(|&b| b == 7));
    }

    const DISK: u64 = 64 * 1024 * 1024;
    const IMAGE: u64 = 8 * 1024 * 1024;

    /// A disk whose GPT was laid out for an image only IMAGE bytes long.
    fn gpt_disk() -> Cursor<Vec<u8>> {
        let mut d = vec![0u8; DISK as usize];
        d[510] = 0x55;
        d[511] = 0xAA;
        d[446 + 4] = 0xEE;
        d[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        d[446 + 12..446 + 16].copy_from_slice(&((IMAGE / SEC - 1) as u32).to_le_bytes());
        let mut arr = vec![0u8; 128 * 128];
        arr[..16].copy_from_slice(&Uuid::parse_str(gpt_type(FsType::Fat32)).unwrap().to_bytes_le());
        arr[16..32].copy_from_slice(&[7u8; 16]);
        arr[32..40].copy_from_slice(&64u64.to_le_bytes());
        arr[40..48].copy_from_slice(&8191u64.to_le_bytes());
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&1u64.to_le_bytes());
        h[32..40].copy_from_slice(&(IMAGE / SEC - 1).to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(IMAGE / SEC - 34).to_le_bytes());
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32fast::hash(&arr).to_le_bytes());
        Gpt::seal(&mut h, 92);
        d[512..1024].copy_from_slice(&h);
        d[1024..1024 + arr.len()].copy_from_slice(&arr);
        Cursor::new(d)
    }

    fn parts() -> Vec<NewPart> {
        vec![
            NewPart { bytes: 16 * 1024 * 1024, fs: FsType::Exfat, name: "TOOLS".into() },
            NewPart { bytes: 8 * 1024 * 1024, fs: FsType::Hfsplus, name: "Mac".into() },
        ]
    }

    #[test]
    fn gpt_append_relocates_backup_and_stays_valid() {
        let mut d = gpt_disk();
        let (kind, placed) = append(&mut d, DISK, IMAGE, &parts()).unwrap();
        assert_eq!(kind, TableKind::Gpt);
        assert_eq!(placed[0], Placed { offset: IMAGE, bytes: 16 * 1024 * 1024 });
        assert_eq!(placed[1].offset, IMAGE + 16 * 1024 * 1024);
        // Re-reading validates both checksums.
        let g = Gpt::read(&mut d).unwrap();
        let secs = DISK / SEC;
        assert_eq!(le64(&g.hdr[32..]), secs - 1);
        assert_eq!((0..g.num).filter(|&i| g.used(i)).count(), 3);
        // Backup header sits in the last sector and points back at the primary.
        let b = read_at(&mut d, DISK - 512, 512).unwrap();
        assert_eq!(&b[..8], b"EFI PART");
        assert_eq!(le64(&b[32..]), 1);
        // Protective MBR now spans the drive.
        let s0 = read_at(&mut d, 0, 512).unwrap();
        assert_eq!(le32(&s0[446 + 12..]) as u64, secs - 1);
    }

    #[test]
    fn gpt_readonly_bit_is_set_only_on_requested_partition() {
        let mut d = gpt_disk();
        let (_, placed) = append(&mut d, DISK, IMAGE, &parts()).unwrap();
        assert_eq!(set_gpt_readonly(&mut d, DISK, &[placed[1].offset]).unwrap(), 1);
        let g = Gpt::read(&mut d).unwrap();
        let ro: Vec<bool> = (0..3).map(|i| le64(&g.entry(i)[48..]) & GPT_READ_ONLY != 0).collect();
        assert_eq!(ro, vec![false, false, true]);
    }

    #[test]
    fn gpt_rejects_oversized_partition() {
        let mut d = gpt_disk();
        let big = vec![NewPart { bytes: DISK, fs: FsType::Fat32, name: "BIG".into() }];
        assert!(append(&mut d, DISK, IMAGE, &big).is_err());
    }

    fn mbr_disk(used: usize) -> Cursor<Vec<u8>> {
        let mut d = vec![0u8; DISK as usize];
        d[510] = 0x55;
        d[511] = 0xAA;
        for i in 0..used {
            let e = &mut d[446 + 16 * i..462 + 16 * i];
            e[4] = 0x83;
            e[8..12].copy_from_slice(&((1 + i as u32) * 2048).to_le_bytes());
            e[12..16].copy_from_slice(&2048u32.to_le_bytes());
        }
        Cursor::new(d)
    }

    #[test]
    fn mbr_append_uses_free_slots_after_image() {
        let mut d = mbr_disk(2);
        let (kind, placed) = append(&mut d, DISK, IMAGE, &parts()).unwrap();
        assert_eq!(kind, TableKind::Mbr);
        assert_eq!(placed[0].offset, IMAGE);
        let s0 = read_at(&mut d, 0, 512).unwrap();
        assert_eq!(s0[446 + 32 + 4], 0x07);
        assert_eq!(s0[446 + 48 + 4], 0xAF);
        assert_eq!(le32(&s0[446 + 32 + 8..]) as u64 * SEC, IMAGE);
    }

    #[test]
    fn mbr_full_table_is_an_error() {
        let mut d = mbr_disk(3);
        assert!(append(&mut d, DISK, IMAGE, &parts()).is_err());
    }

    #[test]
    fn apm_signatures_are_blanked() {
        let mut d = mbr_disk(1);
        d.get_mut()[512..514].copy_from_slice(b"PM");
        d.get_mut()[1024..1026].copy_from_slice(b"PM");
        assert!(neutralise_apm(&mut d).unwrap());
        assert_eq!(&d.get_ref()[512..514], &[0, 0]);
        assert_eq!(&d.get_ref()[1024..1026], &[0, 0]);
        assert!(!neutralise_apm(&mut d).unwrap());
    }
}
