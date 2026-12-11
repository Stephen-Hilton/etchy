//! The build: validate everything first, then wipe, partition, fill and protect.

use crate::content::{self, Copier};
use crate::image::{self, BootMode, ImageInfo, TableKind};
use crate::model::*;
use crate::platform::{find_tool, MountedIso, PartSpec, Platform};
use crate::ptable::{self, NewPart};
use anyhow::{bail, ensure, Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct Boot {
    pub index: usize,
    pub path: PathBuf,
    pub info: ImageInfo,
}

fn check_name(p: &Partition, fs: &FsInfo) -> Result<()> {
    let n = p.name.trim();
    ensure!(!n.is_empty(), "Every partition needs a name");
    ensure!(n == p.name, "Partition name \"{}\" has leading or trailing spaces", p.name);
    ensure!(
        n.chars().count() <= fs.max_name,
        "Partition name \"{}\" is too long for {} (max {} characters)",
        n,
        fs.label,
        fs.max_name
    );
    let ok = if fs.uppercase {
        n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || " _-".contains(c))
    } else {
        n.chars().all(|c| !c.is_control() && !"/\\:*?\"<>|".contains(c))
    };
    ensure!(ok, "Partition name \"{}\" contains characters {} does not allow", n, fs.label);
    Ok(())
}

/// Everything that can be checked without touching the drive or the content.
pub fn validate(cfg: &Config, drive: &Drive, caps: &Caps, boot: Option<&Boot>) -> Result<()> {
    let parts = &cfg.partitions;
    ensure!(!parts.is_empty(), "Add at least one partition");
    ensure!(parts.iter().filter(|p| p.bootable).count() <= 1, "Only one partition can be bootable");
    let raw = boot.map(|b| b.info.mode == BootMode::Raw).unwrap_or(false);
    let raw_index = boot.filter(|_| raw).map(|b| b.index);

    let mut total = 0u64;
    let mut names: Vec<String> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if raw_index == Some(i) {
            continue;
        }
        ensure!(p.fs != FsType::Image, "Choose a file system for partition \"{}\"", p.name);
        let fs = caps.fs(p.fs).filter(|f| f.available);
        let Some(fs) = fs else { bail!("{:?} is not available on this computer", p.fs) };
        check_name(p, fs)?;
        let lower = p.name.to_lowercase();
        ensure!(!names.contains(&lower), "Two partitions are both named \"{}\"", p.name);
        names.push(lower);
        ensure!(
            p.size_bytes() >= fs.min_bytes,
            "Partition \"{}\" is too small for {} (minimum {} MB)",
            p.name,
            fs.label,
            fs.min_bytes / MIB
        );
        total += p.size_bytes();
    }

    if let Some(b) = boot {
        ensure!(parts[b.index].content.len() == 1, "A bootable partition takes exactly one image file");
    }

    if let Some(b) = boot.filter(|_| raw) {
        ensure!(b.index == 0, "A raw boot image must be the first partition");
        ensure!(drive.block_size == 512, "Raw boot images need a drive with 512-byte sectors");
        let extra = parts.len() - 1;
        if extra > 0 {
            ensure!(
                b.info.table != TableKind::None,
                "This boot image has no partition table of its own, so no other partitions can be added next to it"
            );
            ensure!(
                b.info.free_slots as usize >= extra,
                "This boot image's partition table has room for only {} more partition(s)",
                b.info.free_slots
            );
            if b.info.table == TableKind::Mbr {
                ensure!(
                    parts.iter().all(|p| p.fs != FsType::Apfs),
                    "APFS needs GPT, but this boot image uses an MBR partition table"
                );
            }
        }
        let need = b.info.size_bytes + total + if extra > 0 { caps.raw_overhead_bytes } else { 0 };
        ensure!(need <= drive.size_bytes, "The boot image and partitions do not fit on this drive");
    } else {
        if let Some(b) = boot {
            ensure!(parts[b.index].fs == FsType::Fat32, "A bootable partition made from an ISO must be FAT32");
        }
        let overhead = match cfg.scheme {
            Scheme::Gpt => caps.gpt_overhead_bytes,
            Scheme::Mbr => caps.mbr_overhead_bytes,
        };
        if cfg.scheme == Scheme::Mbr {
            ensure!(parts.len() <= 4, "An MBR drive holds at most 4 partitions");
            ensure!(parts.iter().all(|p| p.fs != FsType::Apfs), "APFS needs the GPT scheme");
            ensure!(drive.size_bytes <= 2 * 1024 * 1024 * MIB, "MBR cannot address drives over 2 TiB; use GPT");
        }
        ensure!(
            total + overhead <= drive.size_bytes,
            "The partitions add up to more than this drive can hold"
        );
    }
    Ok(())
}

/// Keeps a mounted ISO (and any temporary copy of it) alive for the build.
struct IsoGuard<'a> {
    p: &'a dyn Platform,
    iso: MountedIso,
    temp: Option<PathBuf>,
}

impl Drop for IsoGuard<'_> {
    fn drop(&mut self) {
        self.p.unmount_iso(&self.iso);
        if let Some(t) = &self.temp {
            let _ = std::fs::remove_file(t);
        }
    }
}

fn required_space(m: &content::Measure) -> u64 {
    // Allow for filesystem metadata and cluster rounding.
    m.bytes + m.bytes / 40 + m.files * 16 * 1024 + 24 * MIB
}

pub fn run(p: &dyn Platform, req: &BuildRequest, tmp: &Path, emit: &dyn Fn(Event)) -> Result<Report> {
    let log = |m: String| emit(Event::Log { message: m });
    let cfg = &req.config;
    let id = req.device.as_str();
    ensure!(req.confirm == req.device, "The wipe was not confirmed for this drive");
    let pw = |path: &str| req.passwords.get(path).map(String::as_str).filter(|s| !s.is_empty());

    let n_fill = cfg.partitions.iter().filter(|x| !x.content.is_empty()).count() as u32;
    let steps = 3 + n_fill;
    let mut step_no = 0;
    let mut step = |label: &str| {
        step_no += 1;
        emit(Event::Step { index: step_no, total: steps, label: label.to_string() });
    };

    // ---- checks: nothing on the drive is touched until these all pass -------
    step("Checking the drive and content");
    let drive = p.drive_info(id)?;
    ensure!(
        drive.size_bytes == req.expected_size,
        "The drive at {} is not the one that was selected. Re-select the drive and try again.",
        drive.device
    );
    let caps = p.caps();

    let boot = match cfg.partitions.iter().position(|x| x.bootable) {
        Some(index) => {
            let part = &cfg.partitions[index];
            ensure!(part.content.len() == 1, "A bootable partition takes exactly one image file");
            let path = PathBuf::from(&part.content[0].path);
            ensure!(path.is_file(), "Boot image not found: {}", path.display());
            log(format!("Inspecting boot image {}", path.display()));
            let info = image::inspect(&path, pw(&part.content[0].path), tmp)?;
            Some(Boot { index, path, info })
        }
        None => None,
    };
    validate(cfg, &drive, &caps, boot.as_ref())?;
    let raw = boot.as_ref().filter(|b| b.info.mode == BootMode::Raw);
    let extract = boot.as_ref().filter(|b| b.info.mode == BootMode::Extract);
    let mut report = Report::default();

    let mut measures: Vec<content::Measure> = Vec::new();
    for part in &cfg.partitions {
        let mut m = content::Measure::default();
        if !part.bootable {
            for item in &part.content {
                let im = content::measure(item, pw(&item.path), true)?;
                ensure!(
                    !(part.fs == FsType::Fat32 && im.max_file > FAT32_MAX_FILE),
                    "{} contains a file over 4 GB, which FAT32 partition \"{}\" cannot hold. Use exFAT instead.",
                    item.path,
                    part.name
                );
                m.bytes += im.bytes;
                m.files += im.files;
            }
            ensure!(
                required_space(&m) <= part.size_bytes() || part.content.is_empty(),
                "The content for partition \"{}\" ({:.2} GB) does not fit in {:.2} GB",
                part.name,
                m.bytes as f64 / GB,
                part.size_gb
            );
        }
        measures.push(m);
    }

    let wimlib = find_tool("wimlib-imagex");
    let iso_guard = match extract {
        Some(b) => {
            let part = &cfg.partitions[b.index];
            let (iso_path, is_temp) = image::materialize(&b.path, pw(&part.content[0].path), tmp)?;
            let temp = is_temp.then(|| iso_path.clone());
            let iso = match p.mount_iso(&iso_path) {
                Ok(i) => i,
                Err(e) => {
                    if let Some(t) = &temp {
                        let _ = std::fs::remove_file(t);
                    }
                    return Err(e);
                }
            };
            let guard = IsoGuard { p, iso, temp };
            let m = content::measure_dir(&guard.iso.mount)?;
            if m.max_file > FAT32_MAX_FILE {
                ensure!(
                    wimlib.is_some(),
                    "This ISO contains a file over 4 GB (usually sources/install.wim), which FAT32 cannot hold. \
                     Install wimlib so Etchy can split it (macOS: brew install wimlib), then try again."
                );
            }
            ensure!(
                required_space(&m) <= part.size_bytes(),
                "The ISO's files ({:.2} GB) do not fit in the {:.2} GB bootable partition",
                m.bytes as f64 / GB,
                part.size_gb
            );
            let has_efi = ["efi/boot", "EFI/BOOT", "EFI/boot"].iter().any(|d| guard.iso.mount.join(d).is_dir());
            if !has_efi {
                report.warnings.push(
                    "The ISO has no EFI/BOOT folder, so UEFI firmware may not be able to boot this drive.".into(),
                );
            }
            measures[b.index] = m;
            Some(guard)
        }
        None => None,
    };

    // ---- destructive from here on ------------------------------------------
    let n = cfg.partitions.len();
    let mut slices: Vec<Option<String>> = vec![None; n];
    let mut gpt = cfg.scheme == Scheme::Gpt;
    p.unmount_disk(id)?;

    if let Some(b) = raw {
        step("Writing the boot image");
        let mut dev = p.open_raw(id)?;
        let part0 = &cfg.partitions[b.index];
        let label = format!("Writing {}", b.path.file_name().unwrap_or_default().to_string_lossy());
        let total = b.info.size_bytes;
        let written = image::with_stream(&b.path, pw(&part0.content[0].path), tmp, |r, _| {
            let mut buf = vec![0u8; 4 << 20];
            let mut written = 0u64;
            let mut last = Instant::now();
            loop {
                let got = image::read_full(r, &mut buf).map_err(image::read_err)?;
                if got == 0 {
                    break;
                }
                let padded = got.div_ceil(512) * 512;
                buf[got..padded].fill(0);
                ensure!(written + padded as u64 <= drive.size_bytes, "The boot image is larger than the drive");
                dev.write_all(&buf[..padded]).context("Writing to the drive failed")?;
                written += padded as u64;
                if last.elapsed() >= Duration::from_millis(120) {
                    last = Instant::now();
                    emit(Event::Progress { label: label.clone(), done: written, total });
                }
                if got < buf.len() {
                    break;
                }
            }
            emit(Event::Progress { label: label.clone(), done: written, total: written });
            Ok(written)
        })?;
        log(format!("Boot image written ({:.2} GB)", written as f64 / GB));

        let others: Vec<usize> = (0..n).filter(|&i| i != b.index).collect();
        if others.is_empty() {
            gpt = false;
            let _ = dev.sync_all();
            drop(dev);
        } else {
            if ptable::neutralise_apm(&mut dev)? {
                report.warnings.push(
                    "The boot image carried an Apple Partition Map, which was disabled so the extra partitions are visible. \
                     PCs are unaffected; very old Macs may not boot from this drive."
                        .into(),
                );
            }
            let new: Vec<NewPart> = others
                .iter()
                .map(|&i| {
                    let x = &cfg.partitions[i];
                    NewPart { bytes: x.size_bytes(), fs: x.fs, name: x.name.clone() }
                })
                .collect();
            let (kind, placed) = ptable::append(&mut dev, drive.size_bytes, written, &new)?;
            gpt = kind == TableKind::Gpt;
            // macOS will not format a partition on a drive that starts with a CD
            // file system, so a hybrid ISO's descriptors go on last.
            let held = ptable::hide_iso_descriptors(&mut dev)?;
            let _ = dev.sync_all();
            drop(dev);
            log("Partition table extended; waiting for the system to re-read it".into());
            let offsets: Vec<u64> = placed.iter().map(|x| x.offset).collect();
            let formatted = (|| -> Result<()> {
                let found = p.slices_at(id, &offsets)?;
                for (&i, slice) in others.iter().zip(found) {
                    let x = &cfg.partitions[i];
                    log(format!("Formatting {} as {:?}", x.name, x.fs));
                    p.format_slice(&slice, x.fs, &x.name)?;
                    slices[i] = Some(slice);
                }
                Ok(())
            })();
            if !held.is_empty() {
                // Put back even when formatting failed, so the boot image is whole.
                let put_back = (|| -> Result<()> {
                    p.unmount_disk(id)?;
                    let mut dev = p.open_raw(id)?;
                    ptable::restore(&mut dev, &held)?;
                    let _ = dev.sync_all();
                    Ok(())
                })();
                if formatted.is_ok() {
                    put_back.context("The boot image could not be completed after formatting")?;
                    // The slices come back under the same offsets, not always the same names.
                    for (&i, slice) in others.iter().zip(p.slices_at(id, &offsets)?) {
                        slices[i] = Some(slice);
                    }
                }
            }
            formatted?;
        }
    } else {
        step("Partitioning the drive");
        let total: u64 = cfg.partitions.iter().map(Partition::size_bytes).sum();
        let overhead = if gpt { caps.gpt_overhead_bytes } else { caps.mbr_overhead_bytes };
        let leave_free = drive.size_bytes.saturating_sub(overhead + total) >= 32 * MIB;
        let specs: Vec<PartSpec> = cfg
            .partitions
            .iter()
            .enumerate()
            .map(|(i, x)| PartSpec {
                name: x.name.clone(),
                fs: x.fs,
                bytes: (leave_free || i + 1 < n).then(|| x.size_bytes()),
            })
            .collect();
        let made = p.partition_disk(id, cfg.scheme, &specs, leave_free)?;
        log(format!("Created {} partition(s)", made.len()));
        slices = made.into_iter().map(Some).collect();
    }

    // ---- fill ---------------------------------------------------------------
    let mut readonly_offsets = Vec::new();
    for (i, part) in cfg.partitions.iter().enumerate() {
        let Some(slice) = &slices[i] else { continue };
        let mount = p.mount_point(slice)?;
        if !part.content.is_empty() {
            step(&format!("Copying content to {}", part.name));
            let mut c = Copier::new(emit, format!("Copying to {}", part.name), measures[i].bytes, part.fs == FsType::Fat32);
            if part.bootable {
                let guard = iso_guard.as_ref().context("internal: boot ISO is not mounted")?;
                c.wimlib = wimlib.clone();
                c.copy_tree(&guard.iso.mount, &mount)?;
            } else {
                for item in &part.content {
                    c.copy_item(item, pw(&item.path), &mount)?;
                }
            }
            report.warnings.append(&mut c.warnings);
            log(format!("{}: {:.2} GB copied", part.name, c.done as f64 / GB));
            p.tidy_volume(&mount);
        }
        if part.immutable {
            if let Err(e) = p.make_tree_readonly(&mount) {
                report.warnings.push(format!("{}: files could not all be locked ({e})", part.name));
            }
            match p.slice_offset(slice) {
                Ok(o) => readonly_offsets.push(o),
                Err(e) => report.warnings.push(format!("{}: {e}", part.name)),
            }
        }
        report.mounts.push(mount.to_string_lossy().into_owned());
    }
    drop(iso_guard);

    // ---- protect ------------------------------------------------------------
    step("Finishing up");
    if !readonly_offsets.is_empty() {
        if !gpt {
            report.warnings.push(
                "Immutable partitions have locked files, but MBR has no partition-level read-only flag.".into(),
            );
        } else if drive.block_size != 512 {
            report.warnings.push("The partition-level read-only flag was skipped (drive does not use 512-byte sectors).".into());
        } else {
            log("Setting the read-only flag in the partition table".into());
            let res = (|| -> Result<usize> {
                p.unmount_disk(id)?;
                let mut dev = p.open_raw(id)?;
                let hit = ptable::set_gpt_readonly(&mut dev, drive.size_bytes, &readonly_offsets)?;
                let _ = dev.sync_all();
                Ok(hit)
            })();
            match res {
                Ok(hit) if hit == readonly_offsets.len() => {}
                Ok(hit) => report.warnings.push(format!(
                    "The partition-level read-only flag was set on {hit} of {} immutable partitions.",
                    readonly_offsets.len()
                )),
                Err(e) => report.warnings.push(format!("The partition-level read-only flag could not be set: {e}")),
            }
            std::thread::sleep(Duration::from_millis(1500));
            if let Err(e) = p.mount_disk(id) {
                report.warnings.push(format!("The drive could not be re-mounted automatically: {e}"));
            }
        }
    }

    // Make sure every volume on the drive (including a raw boot image's own) is mounted.
    let _ = p.mount_disk(id);
    p.reveal(&report.mounts);
    log("Done".into());
    Ok(report)
}

/// Runs a real build against a scratch disk. Never runs by default:
///   ETCHY_ALLOW_DISK_IMAGES=1 ETCHY_TEST_DISK=diskN ETCHY_TEST_REQUEST=req.json \
///     cargo test live_build -- --ignored --nocapture
#[cfg(test)]
mod live {
    use super::*;

    #[test]
    #[ignore]
    fn live_build() {
        let disk = std::env::var("ETCHY_TEST_DISK").expect("ETCHY_TEST_DISK");
        let text = std::fs::read_to_string(std::env::var("ETCHY_TEST_REQUEST").expect("ETCHY_TEST_REQUEST")).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let p = crate::platform::current();
        let drive = p.drive_info(&disk).unwrap();
        v["device"] = disk.clone().into();
        v["confirm"] = disk.into();
        v["expected_size"] = drive.size_bytes.into();
        let req: BuildRequest = serde_json::from_value(v).unwrap();
        let emit = |e: Event| match e {
            Event::Progress { .. } => {}
            other => println!("{other:?}"),
        };
        let tmp = std::env::temp_dir().join("etchy-live-test");
        match run(p.as_ref(), &req, &tmp, &emit) {
            Ok(r) => println!("REPORT {r:#?}"),
            Err(e) => panic!("BUILD FAILED: {e:#}"),
        }
    }
}
