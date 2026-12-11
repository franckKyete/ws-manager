//! Hash-pinned grants in `plugin-grants.json` (0600, atomic writes, `flock`).

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use ws_plugin_api::{Manifest, Permission};

use crate::fsutil::{create_private_dirs, lock_exclusive, write_private_atomic};

#[derive(Debug, Error)]
pub enum GrantError {
    #[error("grant store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("grant store is corrupt, refusing to run plugins: {0}")]
    Corrupt(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub version: String,
    pub entry_sha256: String,
    pub manifest_hash: String,
    /// Everything the manifest asked for when the user last consented.
    pub requested: Vec<Permission>,
    /// The subset of `requested` that was required at that time.
    #[serde(default)]
    pub required: Vec<Permission>,
    pub granted: Vec<Permission>,
    pub granted_at: u64,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantState {
    Unconsented,
    Granted,
    /// The plugin now asks for something the user never granted; disabled until re-consent.
    Stale {
        added: Vec<Permission>,
    },
    /// Fully revoked, or a permission that was required at consent time was revoked.
    Revoked,
}

/// A silent carry-over of a grant to a new binary or manifest (audit-log it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgrade {
    pub from_version: String,
    pub to_version: String,
    pub from_sha256: String,
    pub to_sha256: String,
}

pub fn manifest_hash(m: &Manifest) -> String {
    let json = serde_json::to_vec(m).expect("a manifest always serializes");
    hex::encode(Sha256::digest(json))
}

fn requested(m: &Manifest) -> Vec<Permission> {
    m.all_permissions().cloned().collect()
}

impl Grant {
    pub fn allows(&self, p: &Permission) -> bool {
        !self.revoked && self.granted.contains(p)
    }
}

/// Pure state evaluation; see [`GrantStore::reconcile`] for the silent-upgrade side effect.
pub fn evaluate(m: &Manifest, grant: Option<&Grant>) -> GrantState {
    let Some(g) = grant else {
        return GrantState::Unconsented;
    };
    if g.revoked {
        return GrantState::Revoked;
    }
    if g.manifest_hash != manifest_hash(m) {
        let added: Vec<_> = requested(m)
            .into_iter()
            .filter(|p| !g.requested.contains(p))
            .collect();
        if !added.is_empty() {
            return GrantState::Stale { added };
        }
    }
    let missing: Vec<_> = m
        .permissions
        .required
        .iter()
        .filter(|p| !g.granted.contains(p))
        .cloned()
        .collect();
    if missing.is_empty() {
        GrantState::Granted
    } else if missing.iter().any(|p| g.required.contains(p)) {
        GrantState::Revoked
    } else {
        // Previously optional and not granted, now required: needs a fresh consent.
        GrantState::Stale { added: missing }
    }
}

pub struct GrantStore {
    path: PathBuf,
}

impl GrantStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Missing file means no grants; a corrupt file is an error (fail closed).
    pub fn load(&self) -> Result<BTreeMap<String, Grant>, GrantError> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Run `f` under the lock; the file is rewritten only if `f` reports a change.
    fn update<T>(
        &self,
        f: impl FnOnce(&mut BTreeMap<String, Grant>) -> Result<(T, bool), GrantError>,
    ) -> Result<T, GrantError> {
        if let Some(dir) = self.path.parent() {
            create_private_dirs(dir)?;
        }
        let _lock = lock_exclusive(&self.path.with_extension("lock"))?;
        let mut grants = self.load()?;
        let (out, dirty) = f(&mut grants)?;
        if dirty {
            write_private_atomic(&self.path, &serde_json::to_vec_pretty(&grants)?)?;
        }
        Ok(out)
    }

    /// Record the user's consent. `chosen` must contain every required permission and
    /// only permissions the manifest requested.
    ///
    /// This does not itself enforce the extra confirmation for Highest-risk permissions;
    /// that is the job of `consent::run_consent`, which every caller must go through.
    pub fn grant(
        &self,
        m: &Manifest,
        chosen: &[Permission],
        now: u64,
    ) -> Result<Grant, GrantError> {
        let asked = requested(m);
        if let Some(p) = chosen.iter().find(|p| !asked.contains(p)) {
            return Err(GrantError::Invalid(format!(
                "'{p}' was not requested by the plugin"
            )));
        }
        if let Some(p) = m.permissions.required.iter().find(|p| !chosen.contains(p)) {
            return Err(GrantError::Invalid(format!(
                "required permission '{p}' must be granted"
            )));
        }
        let grant = Grant {
            version: m.version.clone(),
            entry_sha256: m.entry_sha256.clone(),
            manifest_hash: manifest_hash(m),
            requested: asked,
            required: m.permissions.required.clone(),
            granted: chosen.to_vec(),
            granted_at: now,
            revoked: false,
        };
        self.update(|g| Ok((g.insert(m.id.clone(), grant.clone()), true)))?;
        Ok(grant)
    }

    /// Remove individual permissions and return those that were actually granted.
    /// Revoking a required one leaves the plugin `Revoked`.
    pub fn revoke(&self, id: &str, perms: &[Permission]) -> Result<Vec<Permission>, GrantError> {
        self.update(|g| {
            let grant = g
                .get_mut(id)
                .ok_or_else(|| GrantError::Invalid(format!("no grant for '{id}'")))?;
            let removed: Vec<_> = grant
                .granted
                .iter()
                .filter(|p| perms.contains(p))
                .cloned()
                .collect();
            grant.granted.retain(|p| !perms.contains(p));
            let dirty = !removed.is_empty();
            Ok((removed, dirty))
        })
    }

    pub fn revoke_all(&self, id: &str) -> Result<(), GrantError> {
        self.update(|g| {
            let grant = g
                .get_mut(id)
                .ok_or_else(|| GrantError::Invalid(format!("no grant for '{id}'")))?;
            grant.granted.clear();
            grant.revoked = true;
            Ok(((), true))
        })
    }

    pub fn forget(&self, id: &str) -> Result<bool, GrantError> {
        self.update(|g| {
            let found = g.remove(id).is_some();
            Ok((found, found))
        })
    }

    /// Evaluate the grant for `m`. When a changed binary or manifest asks for nothing
    /// new, silently carry the grant over (narrowing it, never widening) and return the
    /// [`Upgrade`] so the caller can audit-log it. Nothing is written otherwise.
    pub fn reconcile(&self, m: &Manifest) -> Result<(GrantState, Option<Upgrade>), GrantError> {
        self.update(|g| {
            let state = evaluate(m, g.get(&m.id));
            let mut upgrade = None;
            if state == GrantState::Granted {
                let grant = g.get_mut(&m.id).expect("granted implies a record");
                let hash = manifest_hash(m);
                if grant.manifest_hash != hash {
                    let asked = requested(m);
                    upgrade = Some(Upgrade {
                        from_version: grant.version.clone(),
                        to_version: m.version.clone(),
                        from_sha256: grant.entry_sha256.clone(),
                        to_sha256: m.entry_sha256.clone(),
                    });
                    grant.granted.retain(|p| asked.contains(p));
                    grant.requested = asked;
                    grant.required = m.permissions.required.clone();
                    grant.version = m.version.clone();
                    grant.entry_sha256 = m.entry_sha256.clone();
                    grant.manifest_hash = hash;
                }
            }
            let dirty = upgrade.is_some();
            Ok(((state, upgrade), dirty))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn manifest(perms: Value, sha: &str) -> Manifest {
        Manifest::from_json(
            &json!({
                "id": "probe", "name": "Probe", "version": "1", "protocol": 1,
                "entry": "/usr/bin/true", "entry_sha256": sha, "permissions": perms
            })
            .to_string(),
        )
        .unwrap()
    }

    fn perm(s: &str) -> Permission {
        s.parse().unwrap()
    }

    fn store() -> (tempfile::TempDir, GrantStore) {
        let tmp = tempfile::tempdir().unwrap();
        let s = GrantStore::new(tmp.path().join("plugin-grants.json"));
        (tmp, s)
    }

    fn base() -> Value {
        json!({"required": ["ws.workspaces.read"], "optional": ["net:port:443"]})
    }

    #[test]
    fn unconsented_until_granted_and_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, s) = store();
        let m = manifest(base(), &"a".repeat(64));
        assert_eq!(
            evaluate(&m, s.load().unwrap().get("probe")),
            GrantState::Unconsented
        );
        s.grant(&m, &[perm("ws.workspaces.read")], 1).unwrap();
        assert_eq!(s.reconcile(&m).unwrap(), (GrantState::Granted, None));
        assert_eq!(
            fs::metadata(&s.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn grant_requires_required_and_rejects_unrequested() {
        let (_t, s) = store();
        let m = manifest(base(), &"a".repeat(64));
        assert!(s.grant(&m, &[perm("net:port:443")], 1).is_err());
        assert!(s
            .grant(&m, &[perm("ws.workspaces.read"), perm("ws.exec.run")], 1)
            .is_err());
    }

    #[test]
    fn same_or_narrower_update_carries_over_silently() {
        let (_t, s) = store();
        s.grant(
            &manifest(base(), &"a".repeat(64)),
            &[perm("ws.workspaces.read"), perm("net:port:443")],
            1,
        )
        .unwrap();
        let narrower = manifest(json!({"required": ["ws.workspaces.read"]}), &"b".repeat(64));
        let (state, upgrade) = s.reconcile(&narrower).unwrap();
        assert_eq!(state, GrantState::Granted);
        let up = upgrade.unwrap();
        assert_eq!(
            (up.from_sha256, up.to_sha256),
            ("a".repeat(64), "b".repeat(64))
        );
        let g = &s.load().unwrap()["probe"];
        assert_eq!(g.entry_sha256, "b".repeat(64));
        assert_eq!(g.granted, [perm("ws.workspaces.read")]); // narrowed, never widened
        assert_eq!(s.reconcile(&narrower).unwrap(), (GrantState::Granted, None));
    }

    #[test]
    fn asking_for_more_is_stale_until_reconsent() {
        let (_t, s) = store();
        s.grant(
            &manifest(base(), &"a".repeat(64)),
            &[perm("ws.workspaces.read")],
            1,
        )
        .unwrap();
        let wider = manifest(
            json!({"required": ["ws.workspaces.read", "ws.exec.run"]}),
            &"b".repeat(64),
        );
        assert_eq!(
            s.reconcile(&wider).unwrap().0,
            GrantState::Stale {
                added: vec![perm("ws.exec.run")]
            }
        );
        assert_eq!(s.load().unwrap()["probe"].entry_sha256, "a".repeat(64)); // untouched
    }

    #[test]
    fn revoking_required_or_everything_disables() {
        let (_t, s) = store();
        let m = manifest(base(), &"a".repeat(64));
        s.grant(&m, &[perm("ws.workspaces.read"), perm("net:port:443")], 1)
            .unwrap();
        s.revoke("probe", &[perm("net:port:443")]).unwrap();
        assert_eq!(s.reconcile(&m).unwrap().0, GrantState::Granted); // optional only
        s.revoke("probe", &[perm("ws.workspaces.read")]).unwrap();
        assert_eq!(s.reconcile(&m).unwrap().0, GrantState::Revoked);
        s.grant(&m, &[perm("ws.workspaces.read")], 2).unwrap();
        s.revoke_all("probe").unwrap();
        assert_eq!(s.reconcile(&m).unwrap().0, GrantState::Revoked);
        assert!(s.forget("probe").unwrap());
        assert!(s.revoke("probe", &[]).is_err());
    }

    #[test]
    fn corrupt_store_fails_closed_and_concurrent_writers_do_not_corrupt() {
        let (_t, s) = store();
        fs::write(&s.path, "{nope").unwrap();
        assert!(matches!(s.load(), Err(GrantError::Corrupt(_))));
        fs::remove_file(&s.path).unwrap();
        let path = s.path.clone();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let s = GrantStore::new(path);
                    let mut v = base();
                    v["required"] = json!(["ws.workspaces.read"]);
                    let mut m = manifest(v, &"a".repeat(64));
                    m.id = format!("p{i}");
                    s.grant(&m, &[perm("ws.workspaces.read")], i).unwrap();
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(s.load().unwrap().len(), 8);
    }

    #[test]
    fn declined_optional_that_becomes_required_needs_reconsent_not_revoked() {
        let (_t, s) = store();
        s.grant(
            &manifest(base(), &"a".repeat(64)),
            &[perm("ws.workspaces.read")],
            1,
        )
        .unwrap();
        let flipped = manifest(
            json!({"required": ["ws.workspaces.read", "net:port:443"]}),
            &"b".repeat(64),
        );
        assert_eq!(
            s.reconcile(&flipped).unwrap().0,
            GrantState::Stale {
                added: vec![perm("net:port:443")]
            }
        );
    }

    #[test]
    fn evaluation_alone_never_writes_and_revoke_all_is_sticky() {
        let (_t, s) = store();
        let m = manifest(base(), &"a".repeat(64));
        assert_eq!(s.reconcile(&m).unwrap().0, GrantState::Unconsented);
        assert!(!s.path.exists(), "no grant, no file");
        s.grant(&m, &[perm("ws.workspaces.read")], 1).unwrap();
        let before = fs::read(&s.path).unwrap();
        s.reconcile(&m).unwrap();
        assert_eq!(fs::read(&s.path).unwrap(), before);
        s.revoke_all("probe").unwrap();
        let changed = manifest(json!({"required": ["ws.workspaces.read"]}), &"c".repeat(64));
        assert_eq!(s.reconcile(&changed).unwrap().0, GrantState::Revoked);
    }

    #[test]
    fn creates_missing_parent_dir_and_revoke_reports_what_was_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let s = GrantStore::new(tmp.path().join("fresh/ws/plugin-grants.json"));
        let m = manifest(base(), &"a".repeat(64));
        s.grant(&m, &[perm("ws.workspaces.read"), perm("net:port:443")], 1)
            .unwrap();
        let removed = s
            .revoke("probe", &[perm("net:port:443"), perm("ws.exec.run")])
            .unwrap();
        assert_eq!(removed, [perm("net:port:443")]);
        assert!(s
            .revoke("probe", &[perm("net:port:443")])
            .unwrap()
            .is_empty());
    }
}
