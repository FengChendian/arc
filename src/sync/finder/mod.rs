//! The private App Group directory contains journal state and staged writes.
//! It is never the user-visible Finder tree. Only a provider callback can
//! create a local edit. Neither an eviction nor a failed enumeration can.
pub(super) use super::conflict_name::conflict_name;
use super::*;
use history::{Content, Head, Track};

mod catalog;
pub(super) mod request;
mod rules;
use catalog::Catalog;

pub(super) fn fold(key: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfc()
        .normalize(&key.to_lowercase())
        .into_owned()
}

#[cfg(not(feature = "sandbox"))]
fn roots() -> Result<PathBuf> {
    let path = crate::apple::workspace()
        .map_err(|_| LOCAL)?
        .with_extension("domains");
    fs::create_dir_all(&path).map_err(|_| LOCAL)?;
    if path.canonicalize().map_err(|_| LOCAL)? != path {
        return Err(UNSAFE);
    }
    Ok(path)
}
pub(super) fn id_for_root(path: &Path) -> Result<Uuid> {
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or(UNSAFE)?;
    #[cfg(not(any(test, feature = "sandbox")))]
    if roots()?.join(id.to_string()) != path {
        return Err(UNSAFE);
    }
    Ok(id)
}

impl Binding {
    #[cfg(not(feature = "sandbox"))]
    pub fn prepare_finder(
        storage: &Storage,
        directory: &str,
        reserved: &[PathBuf],
        source: Origin,
    ) -> Result<Self> {
        let root = roots()?.join(Uuid::new_v4().to_string());
        fs::create_dir(&root).map_err(|_| LOCAL)?;
        // The private domain directories are children of the app container.
        // The user never chooses a filesystem path in this mode.
        let active: Vec<_> = reserved
            .iter()
            .filter(|p| p.parent() == root.parent())
            .cloned()
            .collect();
        let result = Self::prepare_from(storage, directory, &root, &active, source);
        if result.is_err() {
            let _ = fs::remove_dir(root);
        }
        result
    }
    pub(super) fn staged(&self, key: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        self.local.join(hex::encode(Sha256::digest(key.as_bytes())))
    }
    pub(super) fn check_root(&self) -> Result<()> {
        if id_for_root(&self.local)? != self.drive_id {
            return Err(UNSAFE);
        }
        Ok(())
    }
    pub fn domain_name(&self) -> String {
        format!(
            "Arc · {} · {}",
            self.prefix.trim_end_matches('/'),
            &self.drive_id.to_string()[..6]
        )
    }
    pub(super) fn signal_domain(&self) -> Result<()> {
        #[cfg(not(any(test, feature = "sandbox")))]
        crate::apple::domain(self.drive_id, &self.domain_name(), false)?;
        Ok(())
    }
    pub(super) fn remove_domain(&mut self) -> Result<()> {
        self.check_root()?;
        self.restore_tracks()?;
        for t in self.tracks.values() {
            if t.conflict.is_some()
                || t.applying.is_some()
                || t.flight.is_some()
                || t.blocked.is_some()
                || (!t.pending.is_empty() && !self.frozen_rule_rename(t)?)
            {
                return Err("同步盘仍有未提交的更改，请完成同步后再解绑".into());
            }
        }
        #[cfg(not(any(test, feature = "sandbox")))]
        crate::apple::domain(self.drive_id, &self.domain_name(), true)?;
        Ok(())
    }

    pub(super) fn capture_tree(
        &mut self,
        _: Option<local::Tree>,
        _: &mut Option<String>,
    ) -> Result<local::Tree> {
        self.check_root()?;
        if !self.prefix.strip_suffix('/').is_some_and(valid_component) {
            return Err(UNSAFE);
        }
        let mut tree = local::Tree {
            rules: self.finder_rules(None)?,
            ..Default::default()
        };
        let dir = self.history_dir()?;
        for (key, t) in &mut self.tracks {
            self.control.check()?;
            if tree.rules.excludes(key) {
                // Freeze any staged edit until a later rule includes it again.
                if !t.excluded && tree.rules.deferred.is_empty() {
                    t.excluded = true;
                    t.save(&dir)?;
                }
                continue;
            }
            match t.tip().map(|s| &s.content) {
                Some(Content::File { .. }) => {
                    tree.files.insert(key.clone());
                }
                Some(Content::Dir) => {
                    tree.dirs.insert(key.clone());
                    tree.empty.insert(key.clone());
                }
                _ => {}
            }
        }
        Ok(tree)
    }

    // The caller owns sync.lock, including while committing the item index.
    fn refresh(&mut self, storage: &Storage) -> Result<Catalog> {
        self.sync_locked(
            storage,
            None,
            &mut None,
            &|_| Err(RECYCLE),
            &mut |_, _, _| {},
        )?;
        self.update_catalog()
    }
}

// Only used on a staged upload or an explicitly requested conflict copy.
pub(super) fn capture(
    path: &Path,
    _: &mut Track,
    _: Option<Uuid>,
    control: &job::Control,
) -> Result<Content> {
    let m = fs::symlink_metadata(path).map_err(|_| LOCAL)?;
    if !m.is_file() || m.is_symlink() {
        return Err(UNSAFE);
    }
    Ok(Content::File {
        size: m.len(),
        sha256: control.digest(path)?,
    })
}

// File Provider applies the metadata changes from the catalog. It alone
// decides when the bytes have to be fetched or can be evicted.
pub(super) fn apply(
    _: &Binding,
    _: &Track,
    _: &Head,
    _: &impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    Ok(())
}
