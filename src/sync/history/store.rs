use super::*;
use sha2::{Digest, Sha256};
pub(super) fn name(key: &str) -> String {
    format!("{}.json", hex::encode(Sha256::digest(key.as_bytes())))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(in crate::sync) struct Track {
    pub key: String,
    pub base: Option<Head>,
    pub pending: Vec<Step>,
    pub conflict: Option<Conflict>,
    pub applying: Option<Head>,
    pub flight: Option<Flight>,
    pub blocked: Option<Intent>,
    pub excluded: bool,
    // File Provider can evict the visible .ignore at any time.
    #[cfg(target_os = "macos")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_text: Option<String>,
    pub seen: String,
    pub seen_tag: Option<String>,
    pub seen_rev: Option<Uuid>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::sync) struct Flight {
    pub op: Uuid,
    pub sent: bool,
}
impl Track {
    pub fn new(key: &str) -> Self {
        Self {
            key: key.into(),
            ..Self::default()
        }
    }
    pub fn tip(&self) -> Option<&Step> {
        self.pending
            .last()
            .or_else(|| self.base.as_ref().map(|h| &h.step))
    }
    pub fn observe(&mut self, content: Content, device: Uuid) -> bool {
        if self.tip().is_some_and(|s| s.content == content)
            || (self.tip().is_none() && content.deleted())
        {
            return false;
        }
        let parents = self.tip().map(|s| s.rev).into_iter().collect();
        self.pending.push(Step::new(content, parents, device));
        self.conflict = None;
        true
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(name(&self.key));
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file() || local::is_link(&m)) {
            return Err(UNSAFE);
        }
        transfer::checkpoint(&path, self)
    }
    pub fn accept(&mut self, h: Head) {
        self.base = Some(h);
        self.pending.clear();
        self.flight = None;
        self.applying = None;
        self.blocked = None;
        self.conflict = None;
        self.excluded = false;
    }
    pub fn check(&self) -> Result<()> {
        if snapshot::reserved(&self.key)
            || !self
                .key
                .trim_end_matches('/')
                .split('/')
                .all(valid_component)
            || self.key.ends_with("//")
        {
            return Err(UNSAFE);
        }
        let mut prev = self.base.as_ref().map(|b| b.step.rev);
        for s in &self.pending {
            if !s.content.valid(&self.key) || s.parents.as_slice() != prev.as_slice() {
                return Err(BAD);
            }
            prev = Some(s.rev);
        }
        Ok(())
    }
}
impl Binding {
    pub(in crate::sync) fn history_dir(&self) -> Result<PathBuf> {
        let mut dir = self.metadata_dir(false)?;
        for item in ["history".to_owned(), self.drive_id.to_string()] {
            dir.push(item);
            if let Err(e) = fs::create_dir(&dir)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(LOCAL);
            }
            let m = fs::symlink_metadata(&dir).map_err(|_| LOCAL)?;
            if !m.is_dir() || local::is_link(&m) {
                return Err(UNSAFE);
            }
        }
        Ok(dir)
    }
    pub(in crate::sync) fn restore_tracks(&mut self) -> Result<()> {
        let dir = self.history_dir()?;
        let mut tracks = BTreeMap::new();
        for item in fs::read_dir(dir).map_err(|_| LOCAL)? {
            let path = item.map_err(|_| LOCAL)?.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let t: Track = transfer::load(&path)?.ok_or(BAD)?;
            t.check()?;
            if path.file_name() != Some(std::ffi::OsStr::new(&name(&t.key)))
                || tracks.insert(t.key.clone(), t).is_some()
            {
                return Err(BAD);
            }
        }
        if self.versions.keys().any(|k| !tracks.contains_key(k)) {
            return Err(BAD);
        }
        self.versions = tracks
            .iter()
            .filter_map(|(k, t)| Some((k.clone(), t.base.as_ref()?.live()?)))
            .collect();
        self.tracks = tracks;
        Ok(())
    }
}
