//! The remotes the user approved for a plugin's `git.push` and `git.pull`. A repository's
//! own config cannot say where to connect with the user's credentials: a plugin may be able
//! to write it.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::fsutil::{create_private_dirs, lock_exclusive, write_private_atomic};
use crate::paths::PluginDirs;

/// Plugin, then project root, then repository name, to URL.
type Remotes = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;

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

    pub fn approved(&self, plugin: &str, root: &Path, repo: &str) -> io::Result<Option<String>> {
        Ok(self
            .load()?
            .remove(plugin)
            .and_then(|mut projects| projects.remove(&root.display().to_string()))
            .and_then(|mut repos| repos.remove(repo)))
    }

    /// `(project, repository, url)` of everything approved for `plugin`.
    pub fn list(&self, plugin: &str) -> io::Result<Vec<(String, String, String)>> {
        let projects = self.load()?.remove(plugin).unwrap_or_default();
        Ok(projects
            .into_iter()
            .flat_map(|(root, repos)| {
                repos
                    .into_iter()
                    .map(move |(repo, url)| (root.clone(), repo, url))
            })
            .collect())
    }

    /// Call only with a URL the user has just seen and accepted.
    pub fn approve(&self, plugin: &str, root: &Path, repo: &str, url: &str) -> io::Result<()> {
        self.update(|all| {
            all.entry(plugin.to_string())
                .or_default()
                .entry(root.display().to_string())
                .or_default()
                .insert(repo.to_string(), url.to_string());
        })
    }

    pub fn forget(&self, plugin: &str) -> io::Result<()> {
        self.update(|all| {
            all.remove(plugin);
        })
    }

    fn update(&self, change: impl FnOnce(&mut Remotes)) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            create_private_dirs(dir)?;
        }
        let _lock = lock_exclusive(&self.path.with_extension("lock"))?;
        let mut all = self.load()?;
        change(&mut all);
        let text = serde_json::to_vec_pretty(&all).map_err(io::Error::other)?;
        write_private_atomic(&self.path, &text)
    }
}
