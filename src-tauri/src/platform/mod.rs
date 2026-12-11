//! Host-specific disk operations. The UI and the build engine only talk to the
//! `Platform` trait; adding Windows or Linux means adding one more backend here.

use crate::model::{Caps, Drive, FsType, Scheme};
use anyhow::Result;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

pub struct PartSpec {
    pub name: String,
    pub fs: FsType,
    /// None = take whatever space is left.
    pub bytes: Option<u64>,
}

pub struct MountedIso {
    pub mount: PathBuf,
    pub handle: String,
}

pub trait Platform: Send + Sync {
    fn caps(&self) -> Caps;
    /// External drives that are safe to offer as targets.
    fn list_drives(&self) -> Result<Vec<Drive>>;
    /// Re-read one drive; fails if it is not an eligible target.
    fn drive_info(&self, id: &str) -> Result<Drive>;
    fn unmount_disk(&self, id: &str) -> Result<()>;
    fn mount_disk(&self, id: &str) -> Result<()>;
    /// Wipe the drive and create `parts` in order. Returns one slice id per part.
    fn partition_disk(&self, id: &str, scheme: Scheme, parts: &[PartSpec], leave_free: bool) -> Result<Vec<String>>;
    /// Whole-drive read/write handle, asking for elevation if needed.
    fn open_raw(&self, id: &str) -> Result<File>;
    /// After the partition table changed on disk: the slice id at each byte offset.
    fn slices_at(&self, id: &str, offsets: &[u64]) -> Result<Vec<String>>;
    fn slice_offset(&self, slice: &str) -> Result<u64>;
    fn format_slice(&self, slice: &str, fs: FsType, name: &str) -> Result<()>;
    /// Mount the slice if necessary and return where it is mounted.
    fn mount_point(&self, slice: &str) -> Result<PathBuf>;
    /// Remove host-specific clutter left behind by copying (optional).
    fn tidy_volume(&self, _mount: &Path) {}
    /// Best-effort: mark everything under `mount` read-only.
    fn make_tree_readonly(&self, mount: &Path) -> Result<()>;
    fn mount_iso(&self, iso: &Path) -> Result<MountedIso>;
    fn unmount_iso(&self, iso: &MountedIso);
    fn reveal(&self, paths: &[String]);
    /// Open a web page in the user's browser.
    fn open_url(&self, _url: &str) {}
    fn eject(&self, id: &str) -> Result<()>;
}

pub fn current() -> Arc<dyn Platform> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOs)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(unsupported::Unsupported)
    }
}

/// Locate a helper program; GUI apps often start with a minimal PATH.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}
