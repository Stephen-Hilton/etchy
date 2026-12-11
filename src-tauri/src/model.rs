//! Data shared between the UI, the config files and the build engine.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MIB: u64 = 1024 * 1024;
pub const GB: f64 = 1_000_000_000.0;
/// Largest file a FAT32 volume can hold.
pub const FAT32_MAX_FILE: u64 = 4 * 1024 * 1024 * 1024 - 1;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    Gpt,
    Mbr,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum FsType {
    Fat32,
    Exfat,
    Ntfs,
    Ext4,
    Hfsplus,
    Apfs,
    /// Placeholder for a bootable partition whose layout comes from the image.
    Image,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ContentKind {
    File,
    Dir,
    Zip,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentItem {
    pub path: String,
    pub kind: ContentKind,
    /// Zip files only: unpack onto the partition (true) or copy the .zip as is.
    #[serde(default = "yes")]
    pub extract: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Partition {
    pub name: String,
    pub size_gb: f64,
    pub fs: FsType,
    #[serde(default)]
    pub bootable: bool,
    #[serde(default)]
    pub immutable: bool,
    #[serde(default)]
    pub content: Vec<ContentItem>,
}

impl Partition {
    /// Size in bytes, rounded down to a whole MiB.
    pub fn size_bytes(&self) -> u64 {
        let b = (self.size_gb.max(0.0) * GB).round() as u64;
        b / MIB * MIB
    }
}

/// What gets written to ~/.etchy. There is deliberately no password field.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default)]
    pub name: String,
    pub scheme: Scheme,
    pub partitions: Vec<Partition>,
}

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize)]
pub struct Drive {
    pub id: String,
    pub device: String,
    pub name: String,
    pub labels: Vec<String>,
    pub size_bytes: u64,
    pub block_size: u64,
    pub bus: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct FsInfo {
    pub id: FsType,
    pub label: String,
    pub available: bool,
    pub note: Option<String>,
    pub max_name: usize,
    pub uppercase: bool,
    pub min_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Caps {
    pub os: String,
    pub filesystems: Vec<FsInfo>,
    /// Space the host's partitioner reserves for itself, per scheme.
    pub gpt_overhead_bytes: u64,
    pub mbr_overhead_bytes: u64,
    /// Slack kept when partitions are appended after a raw-written image.
    pub raw_overhead_bytes: u64,
}

impl Caps {
    pub fn fs(&self, id: FsType) -> Option<&FsInfo> {
        self.filesystems.iter().find(|f| f.id == id)
    }
}

#[derive(Deserialize)]
pub struct BuildRequest {
    pub device: String,
    pub expected_size: u64,
    /// Must repeat the device id; set by the final confirmation dialog.
    pub confirm: String,
    pub config: Config,
    /// Zip passwords keyed by content path. Held in memory only.
    #[serde(default)]
    pub passwords: HashMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Event {
    Step { index: u32, total: u32, label: String },
    Progress { label: String, done: u64, total: u64 },
    Log { message: String },
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Report {
    pub mounts: Vec<String>,
    pub warnings: Vec<String>,
}
