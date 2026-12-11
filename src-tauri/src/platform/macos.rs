//! macOS backend: diskutil / hdiutil for partitioning, formatting and mounting,
//! authopen for elevated raw access to the drive.

use super::{MountedIso, PartSpec, Platform};
use crate::model::{Caps, Drive, FsInfo, FsType, Scheme, MIB};
use anyhow::{anyhow, bail, Context, Result};
use plist::{Dictionary, Value};
use std::fs::{File, OpenOptions};
use std::io::Cursor;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub struct MacOs;

/// Set ETCHY_ALLOW_DISK_IMAGES=1 to also list attached writable disk images,
/// which lets the whole flow be exercised without a physical drive.
fn allow_images() -> bool {
    std::env::var("ETCHY_ALLOW_DISK_IMAGES").map(|v| v == "1").unwrap_or(false)
}

fn run(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Could not run {cmd}"))?;
    if !out.status.success() {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        bail!("{} {} failed: {}", cmd, args.first().unwrap_or(&""), msg);
    }
    Ok(out.stdout)
}

fn plist_of(cmd: &str, args: &[&str]) -> Result<Dictionary> {
    let out = run(cmd, args)?;
    Value::from_reader(Cursor::new(out))?
        .into_dictionary()
        .ok_or_else(|| anyhow!("Unexpected output from {cmd}"))
}

fn info(id: &str) -> Result<Dictionary> {
    plist_of("diskutil", &["info", "-plist", id])
}

fn s(d: &Dictionary, k: &str) -> String {
    d.get(k).and_then(Value::as_string).unwrap_or("").to_string()
}
fn u(d: &Dictionary, k: &str) -> u64 {
    d.get(k).and_then(Value::as_unsigned_integer).unwrap_or(0)
}
fn b(d: &Dictionary, k: &str) -> bool {
    d.get(k).and_then(Value::as_boolean).unwrap_or(false)
}
fn dicts<'a>(d: &'a Dictionary, k: &str) -> Vec<&'a Dictionary> {
    d.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_dictionary).collect())
        .unwrap_or_default()
}

fn valid_id(id: &str) -> Result<()> {
    let ok = id.starts_with("disk") && id.len() > 4 && id[4..].chars().all(|c| c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        bail!("Invalid drive identifier: {id}")
    }
}

/// Every volume name that lives on `id`, including APFS volumes in containers on it.
fn labels(all: &Dictionary, id: &str) -> Vec<String> {
    let prefix = format!("{id}s");
    let mut out = Vec::new();
    for e in dicts(all, "AllDisksAndPartitions") {
        if s(e, "DeviceIdentifier") == id {
            out.push(s(e, "VolumeName"));
            out.extend(dicts(e, "Partitions").iter().map(|p| s(p, "VolumeName")));
        }
        if dicts(e, "APFSPhysicalStores").iter().any(|p| s(p, "DeviceIdentifier").starts_with(&prefix)) {
            out.extend(dicts(e, "APFSVolumes").iter().map(|p| s(p, "VolumeName")));
        }
    }
    out.retain(|n| !n.is_empty() && n != "EFI");
    out
}

fn drive_from(id: &str, all: Option<&Dictionary>) -> Result<Drive> {
    valid_id(id)?;
    let d = info(id)?;
    let bus = s(&d, "BusProtocol");
    let image = bus == "Disk Image";
    if !b(&d, "WholeDisk") || b(&d, "Internal") {
        bail!("{id} is not an external drive");
    }
    if !b(&d, "WritableMedia") {
        bail!("{id} is read-only");
    }
    if image && !allow_images() {
        bail!("{id} is a disk image, not a physical drive");
    }
    if !image && s(&d, "VirtualOrPhysical") == "Virtual" {
        bail!("{id} is a virtual disk");
    }
    let mut name = s(&d, "MediaName");
    if name.is_empty() {
        name = s(&d, "IORegistryEntryName");
    }
    Ok(Drive {
        id: id.to_string(),
        device: format!("/dev/{id}"),
        name,
        labels: all.map(|a| labels(a, id)).unwrap_or_default(),
        size_bytes: u(&d, "TotalSize").max(u(&d, "Size")),
        block_size: u(&d, "DeviceBlockSize"),
        bus,
    })
}

fn personality(fs: FsType) -> Result<&'static str> {
    Ok(match fs {
        FsType::Fat32 => "MS-DOS FAT32",
        FsType::Exfat => "ExFAT",
        FsType::Hfsplus => "JHFS+",
        FsType::Apfs => "APFS",
        other => bail!("{other:?} cannot be formatted on macOS"),
    })
}

/// The device that actually carries the filesystem: the slice itself, or for
/// APFS the first volume of the container stored on that slice.
fn volume_for(slice: &str) -> Result<String> {
    if s(&info(slice)?, "Content") != "Apple_APFS" {
        return Ok(slice.to_string());
    }
    let all = plist_of("diskutil", &["list", "-plist"])?;
    for e in dicts(&all, "AllDisksAndPartitions") {
        if dicts(e, "APFSPhysicalStores").iter().any(|p| s(p, "DeviceIdentifier") == slice) {
            if let Some(v) = dicts(e, "APFSVolumes").first() {
                return Ok(s(v, "DeviceIdentifier"));
            }
        }
    }
    bail!("No APFS volume found on {slice}")
}

/// Ask authopen for a privileged file descriptor to `path`. macOS shows its
/// own authorization prompt; the descriptor comes back over a socket.
fn authopen(path: &str) -> Result<File> {
    let mut fds = [0i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) } != 0 {
        bail!("socketpair failed: {}", std::io::Error::last_os_error());
    }
    let mut cmd = Command::new("/usr/libexec/authopen");
    cmd.args(["-stdoutpipe", "-o", &libc::O_RDWR.to_string(), path])
        .stdin(Stdio::null())
        .stdout(unsafe { Stdio::from_raw_fd(fds[1]) });
    let spawned = cmd.spawn();
    drop(cmd); // closes our copy of the child's end
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            unsafe { libc::close(fds[0]) };
            bail!("Could not start authopen: {e}");
        }
    };

    let mut data = [0u8; 64];
    let mut control = [0u8; 128];
    let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;
    let n = unsafe { libc::recvmsg(fds[0], &mut msg, 0) };
    let mut got = None;
    if n >= 0 {
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    got = Some(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<i32>()));
                    break;
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
    }
    unsafe { libc::close(fds[0]) };
    let _ = child.wait();
    match got {
        Some(fd) if fd >= 0 => Ok(unsafe { File::from_raw_fd(fd) }),
        _ => bail!("Administrator authorization was not granted, so the drive could not be opened for writing"),
    }
}

impl Platform for MacOs {
    fn caps(&self) -> Caps {
        let fs = |id, label: &str, available, note: Option<&str>, max_name, uppercase, min_mib: u64| FsInfo {
            id,
            label: label.to_string(),
            available,
            note: note.map(str::to_string),
            max_name,
            uppercase,
            min_bytes: min_mib * MIB,
        };
        let no = Some("cannot be created on a macOS host");
        Caps {
            os: "macos".into(),
            filesystems: vec![
                fs(FsType::Exfat, "exFAT", true, Some("readable everywhere, large files"), 11, false, 16),
                fs(FsType::Fat32, "FAT32", true, Some("most compatible, 4 GB file limit"), 11, true, 40),
                fs(FsType::Hfsplus, "Mac OS Extended (HFS+)", true, Some("macOS only"), 27, false, 16),
                fs(FsType::Apfs, "APFS", true, Some("macOS only, GPT only"), 27, false, 64),
                fs(FsType::Ntfs, "NTFS", false, no, 32, false, 16),
                fs(FsType::Ext4, "ext4", false, no, 16, false, 16),
            ],
            // diskutil adds a 200 MiB EFI partition and its own alignment on GPT.
            gpt_overhead_bytes: 216 * MIB,
            mbr_overhead_bytes: 2 * MIB,
            raw_overhead_bytes: 8 * MIB,
        }
    }

    fn list_drives(&self) -> Result<Vec<Drive>> {
        let all = plist_of("diskutil", &["list", "-plist"])?;
        let mut ids: Vec<String> = Vec::new();
        let ext = plist_of("diskutil", &["list", "-plist", "external", "physical"])?;
        let whole = |d: &Dictionary| -> Vec<String> {
            d.get("WholeDisks")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_string().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        ids.extend(whole(&ext));
        if allow_images() {
            for id in whole(&all) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        // Ineligible disks (internal, read-only, synthesized) are skipped silently.
        Ok(ids.iter().filter_map(|id| drive_from(id, Some(&all)).ok()).collect())
    }

    fn drive_info(&self, id: &str) -> Result<Drive> {
        drive_from(id, None)
    }

    fn unmount_disk(&self, id: &str) -> Result<()> {
        valid_id(id)?;
        run("diskutil", &["unmountDisk", "force", id]).map(|_| ())
    }

    fn mount_disk(&self, id: &str) -> Result<()> {
        valid_id(id)?;
        run("diskutil", &["mountDisk", id]).map(|_| ())
    }

    fn partition_disk(&self, id: &str, scheme: Scheme, parts: &[PartSpec], leave_free: bool) -> Result<Vec<String>> {
        valid_id(id)?;
        let mut args: Vec<String> = vec![
            "partitionDisk".into(),
            id.into(),
            match scheme {
                Scheme::Gpt => "GPT".into(),
                Scheme::Mbr => "MBR".into(),
            },
        ];
        for p in parts {
            args.push(personality(p.fs)?.into());
            args.push(p.name.clone());
            args.push(p.bytes.map(|b| format!("{b}B")).unwrap_or_else(|| "R".into()));
        }
        if leave_free {
            args.extend(["Free Space".to_string(), "free".to_string(), "R".to_string()]);
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run("diskutil", &refs)?;

        let list = plist_of("diskutil", &["list", "-plist", id])?;
        let slices: Vec<String> = dicts(&list, "AllDisksAndPartitions")
            .first()
            .map(|d| dicts(d, "Partitions"))
            .unwrap_or_default()
            .iter()
            .filter(|p| s(p, "Content") != "EFI")
            .map(|p| s(p, "DeviceIdentifier"))
            .collect();
        if slices.len() != parts.len() {
            bail!(
                "Expected {} partitions after partitioning but macOS reports {}",
                parts.len(),
                slices.len()
            );
        }
        Ok(slices)
    }

    fn open_raw(&self, id: &str) -> Result<File> {
        valid_id(id)?;
        let path = format!("/dev/r{id}");
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => authopen(&path),
            Err(e) => Err(anyhow!("Could not open {path}: {e}")),
        }
    }

    fn slices_at(&self, id: &str, offsets: &[u64]) -> Result<Vec<String>> {
        valid_id(id)?;
        // The kernel re-reads the table after the raw handle is closed; give it time.
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(500));
            let Ok(list) = plist_of("diskutil", &["list", "-plist", id]) else { continue };
            let parts: Vec<(String, u64)> = dicts(&list, "AllDisksAndPartitions")
                .first()
                .map(|d| dicts(d, "Partitions"))
                .unwrap_or_default()
                .iter()
                .map(|p| s(p, "DeviceIdentifier"))
                .filter_map(|sl| self.slice_offset(&sl).ok().map(|o| (sl, o)))
                .collect();
            let found: Vec<String> = offsets
                .iter()
                .filter_map(|o| parts.iter().find(|(_, po)| po == o).map(|(sl, _)| sl.clone()))
                .collect();
            if found.len() == offsets.len() {
                return Ok(found);
            }
        }
        bail!(
            "macOS does not show the extra partitions next to this boot image. \
             The image was written, but its partition layout is one macOS cannot extend."
        )
    }

    fn slice_offset(&self, slice: &str) -> Result<u64> {
        let d = info(slice)?;
        d.get("PartitionMapPartitionOffset")
            .and_then(Value::as_unsigned_integer)
            .ok_or_else(|| anyhow!("No partition offset reported for {slice}"))
    }

    fn format_slice(&self, slice: &str, fs: FsType, name: &str) -> Result<()> {
        run("diskutil", &["eraseVolume", personality(fs)?, name, slice]).map(|_| ())
    }

    fn mount_point(&self, slice: &str) -> Result<PathBuf> {
        let vol = volume_for(slice)?;
        for attempt in 0..6 {
            let mp = s(&info(&vol)?, "MountPoint");
            if !mp.is_empty() {
                return Ok(PathBuf::from(mp));
            }
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500));
            }
            let _ = run("diskutil", &["mount", &vol]);
        }
        bail!("Could not mount {vol}")
    }

    fn tidy_volume(&self, mount: &Path) {
        // Drops the ._ AppleDouble files macOS adds on non-Mac filesystems.
        let _ = Command::new("/usr/sbin/dot_clean").arg("-m").arg(mount).stdin(Stdio::null()).output();
    }

    fn make_tree_readonly(&self, mount: &Path) -> Result<()> {
        // UF_IMMUTABLE is the Finder "Locked" flag; on FAT/exFAT it maps to the
        // read-only attribute. Children are locked before their folder, and the
        // ._ sidecar macOS may create while flagging is removed on the way.
        // The volume root and system dot-folders are left alone.
        use std::os::unix::ffi::OsStrExt;
        let mut failed = 0u32;
        for top in std::fs::read_dir(mount)? {
            let top = top?;
            if top.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            for e in walkdir::WalkDir::new(top.path()).contents_first(true).into_iter().flatten() {
                let path = e.path();
                let name = e.file_name().to_string_lossy();
                if name.starts_with("._") || e.file_type().is_symlink() {
                    continue;
                }
                let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { continue };
                if unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE as _) } != 0 {
                    failed += 1;
                }
                let _ = std::fs::remove_file(path.with_file_name(format!("._{name}")));
            }
        }
        if failed > 0 {
            bail!("{failed} item(s) could not be locked");
        }
        Ok(())
    }

    fn mount_iso(&self, iso: &Path) -> Result<MountedIso> {
        let p = iso.to_string_lossy();
        let d = plist_of("hdiutil", &["attach", "-readonly", "-nobrowse", "-noverify", "-plist", &p])
            .context("macOS could not mount the ISO")?;
        let ents = dicts(&d, "system-entities");
        let handle = ents.first().map(|e| s(e, "dev-entry")).unwrap_or_default();
        let mount = ents.iter().map(|e| s(e, "mount-point")).find(|m| !m.is_empty());
        match mount {
            Some(m) => Ok(MountedIso { mount: PathBuf::from(m), handle }),
            None => {
                if !handle.is_empty() {
                    let _ = run("hdiutil", &["detach", &handle, "-force"]);
                }
                bail!("The ISO contains no filesystem macOS can read")
            }
        }
    }

    fn unmount_iso(&self, iso: &MountedIso) {
        if !iso.handle.is_empty() {
            let _ = run("hdiutil", &["detach", &iso.handle, "-force"]);
        }
    }

    fn reveal(&self, paths: &[String]) {
        if std::env::var_os("ETCHY_NO_REVEAL").is_some() {
            return;
        }
        for p in paths {
            let _ = Command::new("/usr/bin/open").arg(p).spawn();
        }
    }

    fn open_url(&self, url: &str) {
        let _ = Command::new("/usr/bin/open").arg(url).spawn();
    }

    fn eject(&self, id: &str) -> Result<()> {
        valid_id(id)?;
        run("diskutil", &["eject", id]).map(|_| ())
    }
}
