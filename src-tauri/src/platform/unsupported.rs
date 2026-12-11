//! Placeholder backend so the app builds on hosts without a disk backend yet.

use super::{MountedIso, PartSpec, Platform};
use crate::model::{Caps, Drive, FsType, Scheme};
use anyhow::{bail, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

pub struct Unsupported;

const MSG: &str = "Etchy does not have a disk backend for this operating system yet";

impl Platform for Unsupported {
    fn caps(&self) -> Caps {
        Caps {
            os: std::env::consts::OS.to_string(),
            filesystems: vec![],
            gpt_overhead_bytes: 0,
            mbr_overhead_bytes: 0,
            raw_overhead_bytes: 0,
        }
    }
    fn list_drives(&self) -> Result<Vec<Drive>> {
        bail!(MSG)
    }
    fn drive_info(&self, _: &str) -> Result<Drive> {
        bail!(MSG)
    }
    fn unmount_disk(&self, _: &str) -> Result<()> {
        bail!(MSG)
    }
    fn mount_disk(&self, _: &str) -> Result<()> {
        bail!(MSG)
    }
    fn partition_disk(&self, _: &str, _: Scheme, _: &[PartSpec], _: bool) -> Result<Vec<String>> {
        bail!(MSG)
    }
    fn open_raw(&self, _: &str) -> Result<File> {
        bail!(MSG)
    }
    fn slices_at(&self, _: &str, _: &[u64]) -> Result<Vec<String>> {
        bail!(MSG)
    }
    fn slice_offset(&self, _: &str) -> Result<u64> {
        bail!(MSG)
    }
    fn format_slice(&self, _: &str, _: FsType, _: &str) -> Result<()> {
        bail!(MSG)
    }
    fn mount_point(&self, _: &str) -> Result<PathBuf> {
        bail!(MSG)
    }
    fn make_tree_readonly(&self, _: &Path) -> Result<()> {
        bail!(MSG)
    }
    fn mount_iso(&self, _: &Path) -> Result<MountedIso> {
        bail!(MSG)
    }
    fn unmount_iso(&self, _: &MountedIso) {}
    fn reveal(&self, _: &[String]) {}
    fn eject(&self, _: &str) -> Result<()> {
        bail!(MSG)
    }
}
