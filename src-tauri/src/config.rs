//! Saved configurations live as JSON files in ~/.etchy.

use crate::model::Config;
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::path::PathBuf;

pub fn dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| anyhow!("Cannot find your home folder"))?;
    Ok(PathBuf::from(home).join(".etchy"))
}

pub fn tmp_dir() -> PathBuf {
    dir().map(|d| d.join("tmp")).unwrap_or_else(|_| std::env::temp_dir().join("etchy"))
}

/// App-wide settings (the Find Image table) share ~/.etchy with saved layouts.
pub const SETTINGS_FILE: &str = "etchy.json";

fn slug(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "config".into()
    } else if s.eq_ignore_ascii_case("etchy") {
        // Reserved for the settings file.
        "etchy-layout".into()
    } else {
        s
    }
}

#[derive(Serialize)]
pub struct Saved {
    pub file: String,
    pub name: String,
    pub partitions: usize,
    pub modified: u64,
}

pub fn save(cfg: &Config) -> Result<String> {
    let d = dir()?;
    std::fs::create_dir_all(&d)?;
    let path = d.join(format!("{}.json", slug(&cfg.name)));
    std::fs::write(&path, serde_json::to_string_pretty(cfg)?).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(path.to_string_lossy().into_owned())
}

pub fn list() -> Result<Vec<Saved>> {
    let d = dir()?;
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&d) else { return Ok(out) };
    for e in rd.flatten() {
        let path = e.path();
        if e.file_name() == SETTINGS_FILE {
            continue;
        }
        if path.extension().map(|x| x != "json").unwrap_or(true) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(cfg) = serde_json::from_str::<Config>(&text) else { continue };
        let modified = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|x| x.as_secs())
            .unwrap_or(0);
        let file = e.file_name().to_string_lossy().into_owned();
        let name = if cfg.name.is_empty() { file.trim_end_matches(".json").to_string() } else { cfg.name };
        out.push(Saved { file, name, partitions: cfg.partitions.len(), modified });
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(out)
}

pub fn load(file: &str) -> Result<Config> {
    if file.contains('/') || file.contains('\\') || file.contains("..") {
        bail!("Invalid config file name");
    }
    let path = dir()?.join(file);
    let text = std::fs::read_to_string(&path).with_context(|| format!("Cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not a valid Etchy config", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_is_a_safe_file_name() {
        assert_eq!(slug("  Lab USB / v2 "), "Lab-USB---v2");
        assert_eq!(slug("../.."), "config");
        assert_eq!(slug("Etchy"), "etchy-layout");
        assert!(load("../secrets.json").is_err());
    }

    #[test]
    fn config_round_trips_without_any_password_field() {
        let json = r#"{"name":"t","scheme":"gpt","partitions":[{"name":"A","size_gb":1.5,"fs":"exfat",
            "content":[{"path":"/x.zip","kind":"zip","extract":true,"password":"hunter2"}]}]}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        let out = serde_json::to_string(&cfg).unwrap();
        assert!(!out.contains("hunter2") && !out.contains("password"));
        assert_eq!(cfg.partitions[0].size_bytes(), 1_500_000_000 / crate::model::MIB * crate::model::MIB);
    }
}
