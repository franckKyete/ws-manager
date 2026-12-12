//! The remotes the user approved for `git.push` and `git.pull`. A repository's own config
//! cannot say where to connect with the user's credentials: a plugin may be able to write it.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::fsutil::{create_private_dirs, lock_exclusive, write_private_atomic};
use crate::paths::PluginDirs;

/// Project root, then repository name, to URL.
type Remotes = BTreeMap<String, BTreeMap<String, String>>;

pub struct RemoteStore {
    path: PathBuf,
}

impl RemoteStore {
    /// Kept in the config directory, which no plugin grant can reach.
    pub fn new(dirs: &PluginDirs) -> Self {
        Self {
            path: dirs.config.join("plugin-remotes.json"),
        }
    }

    fn load(&self) -> io::Result<Remotes> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Remotes::new()),
            Err(e) => Err(e),
        }
    }

    pub fn approved(&self, root: &Path, repo: &str) -> io::Result<Option<String>> {
        let mut all = self.load()?;
        Ok(all
            .remove(&root.display().to_string())
            .and_then(|mut repos| repos.remove(repo)))
    }

    /// Call only with a URL the user has just seen and accepted.
    pub fn approve(&self, root: &Path, repo: &str, url: &str) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            create_private_dirs(dir)?;
        }
        let _lock = lock_exclusive(&self.path.with_extension("lock"))?;
        let mut all = self.load()?;
        all.entry(root.display().to_string())
            .or_default()
            .insert(repo.to_string(), url.to_string());
        let text = serde_json::to_vec_pretty(&all).map_err(io::Error::other)?;
        write_private_atomic(&self.path, &text)
    }
}
