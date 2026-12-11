//! Manifest discovery and validation from `<config>/plugins/<id>.json`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use ws_plugin_api::Manifest;

use crate::fsutil::ensure_private_dir;

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Debug, Default)]
pub struct Registry {
    pub plugins: BTreeMap<String, Manifest>,
    /// Manifests that were rejected, with the reason (surfaced by `ws doctor`).
    pub problems: Vec<(PathBuf, String)>,
}

impl Registry {
    /// Discover `*.json` manifests in `dir` (created 0700 if missing).
    /// A plugin whose file stem differs from its id, or whose command collides with a
    /// `reserved` core command or an earlier plugin, is rejected. Core always wins.
    pub fn discover(dir: &Path, reserved: &[&str]) -> std::io::Result<Self> {
        ensure_private_dir(dir)?;
        let mut files: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        let mut reg = Self::default();
        let mut taken: HashSet<String> = reserved.iter().map(|s| s.to_string()).collect();
        for path in files {
            match Self::load(&path, &taken) {
                Ok(m) => {
                    taken.extend(m.commands.iter().map(|c| c.name.clone()));
                    reg.plugins.insert(m.id.clone(), m);
                }
                Err(why) => reg.problems.push((path, why)),
            }
        }
        Ok(reg)
    }

    fn load(path: &Path, taken: &HashSet<String>) -> Result<Manifest, String> {
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a regular file (symlinks are not followed)".into());
        }
        if meta.len() > MAX_MANIFEST_BYTES {
            return Err(format!("manifest larger than {MAX_MANIFEST_BYTES} bytes"));
        }
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let m = Manifest::from_json(&text).map_err(|e| e.to_string())?;
        if path.file_stem().and_then(|s| s.to_str()) != Some(m.id.as_str()) {
            return Err(format!("file name must be '{}.json'", m.id));
        }
        if let Some(c) = m.commands.iter().find(|c| taken.contains(&c.name)) {
            return Err(format!(
                "command '{}' collides with a core command or another plugin",
                c.name
            ));
        }
        Ok(m)
    }

    pub fn command_names(&self) -> impl Iterator<Item = &str> {
        self.plugins
            .values()
            .flat_map(|m| m.commands.iter().map(|c| c.name.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest(id: &str, command: &str) -> String {
        json!({
            "id": id, "name": id, "version": "1", "protocol": 1,
            "entry": "/usr/bin/true", "entry_sha256": "a".repeat(64),
            "commands": [{"name": command}]
        })
        .to_string()
    }

    #[test]
    fn discovers_valid_and_reports_invalid_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        ensure_private_dir(&dir).unwrap();
        fs::write(dir.join("alpha.json"), manifest("alpha", "alpha")).unwrap();
        fs::write(dir.join("beta.json"), manifest("beta", "alpha")).unwrap(); // collides with alpha
        fs::write(dir.join("gamma.json"), manifest("gamma", "status")).unwrap(); // collides with core
        fs::write(dir.join("wrongname.json"), manifest("delta", "delta")).unwrap();
        fs::write(dir.join("broken.json"), "{").unwrap();
        fs::write(dir.join("audit.jsonl"), "ignored").unwrap();

        let reg = Registry::discover(&dir, &["status"]).unwrap();
        assert_eq!(reg.plugins.keys().collect::<Vec<_>>(), ["alpha"]);
        assert_eq!(reg.problems.len(), 4);
        assert_eq!(reg.command_names().collect::<Vec<_>>(), ["alpha"]);
    }

    #[test]
    fn creates_the_manifest_dir_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/plugins");
        Registry::discover(&dir, &[]).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn rejects_symlinked_manifests_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins");
        ensure_private_dir(&dir).unwrap();
        let real = tmp.path().join("real.json");
        fs::write(&real, manifest("link", "link")).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link.json")).unwrap();
        let reg = Registry::discover(&dir, &[]).unwrap();
        assert!(reg.plugins.is_empty());
        assert_eq!(reg.problems.len(), 1);
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(&dir, &linked).unwrap();
        assert!(Registry::discover(&linked, &[]).is_err());
    }
}
