//! Where plugin state lives on disk.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct PluginDirs {
    /// `~/.config/ws`
    pub config: PathBuf,
    /// `~/.local/share/ws`
    pub data: PathBuf,
}

impl PluginDirs {
    pub fn new(config: impl Into<PathBuf>, data: impl Into<PathBuf>) -> Self {
        Self {
            config: config.into(),
            data: data.into(),
        }
    }

    pub fn from_user_dirs() -> Option<Self> {
        Some(Self::new(
            dirs::config_dir()?.join("ws"),
            dirs::data_dir()?.join("ws"),
        ))
    }

    /// `<config>/plugins`: manifests, mode 0700.
    pub fn manifests(&self) -> PathBuf {
        self.config.join("plugins")
    }

    pub fn grants_file(&self) -> PathBuf {
        self.config.join("plugin-grants.json")
    }

    pub fn audit_file(&self) -> PathBuf {
        self.manifests().join("audit.jsonl")
    }

    /// The plugin's always-granted private data directory.
    pub fn plugin_data(&self, id: &str) -> PathBuf {
        self.data.join("plugins").join(id)
    }

    pub fn manifest_file(&self, id: &str) -> PathBuf {
        self.manifests().join(format!("{id}.json"))
    }
}

impl AsRef<Path> for PluginDirs {
    fn as_ref(&self) -> &Path {
        &self.config
    }
}
