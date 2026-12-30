use super::*;
use serde_json::{Value, json};
#[cfg(not(feature = "sandbox"))]
use std::ffi::{CStr, CString, c_char};

pub(super) const MISSING: SyncError = SyncError::Message("找不到 Finder 项目");
pub(super) const EXPIRED: SyncError = SyncError::Message("Finder 索引已重建");
const STALE: SyncError = SyncError::Message("Finder 文件版本已改变");
const EXISTS: SyncError = SyncError::Message("Finder 文件名已被占用");
pub(in crate::sync) const EXCLUDED: SyncError =
    SyncError::Message("操作涉及被排除的文件，请先调整 .ignore 规则");
const AUTH: SyncError = SyncError::Message("请在 Arc 中检查凭据");

#[derive(Deserialize, Default)]
#[serde(default)]
pub(in crate::sync) struct Request {
    pub domain: Option<Uuid>,
    pub op: String,
    pub id: String,
    pub parent: String,
    pub name: String,
    pub folder: bool,
    pub version: Option<String>,
    pub anchor: Option<String>,
    pub path: Option<PathBuf>,
    pub recursive: bool,
}

#[cfg(not(feature = "sandbox"))]
fn dispatch(r: Request) -> Result<Value> {
    use crate::workspace::Entry;
    let path = crate::apple::workspace().map_err(|_| LOCAL)?;
    let entries: Vec<Entry> = transfer::load(&path)?.ok_or(MISSING)?;
    let mut b = entries
        .into_iter()
        .filter_map(|e| e.binding)
        .find(|b| Some(b.drive_id) == r.domain)
        .ok_or(MISSING)?;
    b.check_root()?;
    if b.detach || b.paused {
        return Err(DRIVE_BUSY);
    }
    // Atomic catalog replacement makes these calls safe during an upload.
    // Avoid reading every per-file journal for an item or a sync anchor.
    if matches!(r.op.as_str(), "item" | "anchor" | "changes") {
        let catalog: Catalog =
            transfer::load(&b.metadata_dir(false)?.join("finder.json"))?.ok_or(DRIVE_BUSY)?;
        return catalog.read_request(&r);
    }
    let profiles: Vec<Storage> = transfer::load(&path.with_extension("s3.json"))?.ok_or(AUTH)?;
    let storage = profiles
        .into_iter()
        .find(|s| s.id() == Some(b.storage_id))
        .ok_or(AUTH)?;
    let _lock = b.load_snapshot().map_err(|_| DRIVE_BUSY)?;
    if b.initializing || b.repo.is_none() {
        return Err(DRIVE_BUSY);
    }
    b.provider_request(&storage, &r)
}

impl Catalog {
    fn read_request(&self, r: &Request) -> Result<Value> {
        match r.op.as_str() {
            "anchor" => Ok(json!({"anchor": self.anchor()})),
            "item" => Ok(json!({"item": self.lookup(&r.id)?.1})),
            "changes" => self.enumerate(&r.id, Some(r.anchor.as_deref().ok_or(EXPIRED)?)),
            _ => Err(UNSAFE),
        }
    }
}

impl Binding {
    // Each operation runs under the same per-domain lock as the desktop job.
    pub(in crate::sync) fn provider_request(
        &mut self,
        storage: &Storage,
        r: &Request,
    ) -> Result<Value> {
        let mut c = if self
            .metadata_dir(false)?
            .join("finder.json")
            .try_exists()
            .map_err(|_| LOCAL)?
        {
            Catalog::load(self)?
        } else {
            self.update_catalog()?
        };
        match r.op.as_str() {
            "anchor" | "item" | "changes" => return c.read_request(r),
            "list" => {
                // The desktop signal already committed metadata. Refresh on
                // navigation as well, so Finder works when Arc has exited.
                if let Ok(s) = storage.authorized() {
                    match self.refresh(&s) {
                        Ok(updated) => c = updated,
                        Err(SyncError::Network) => {}
                        Err(_) => {
                            self.notify_desktop()?;
                        }
                    }
                }
                return c.enumerate(&r.id, None);
            }
            "fetch" => {
                let (key, item) = c.lookup(&r.id)?;
                if r.version.as_ref().is_some_and(|v| v != &item.version)
                    || self
                        .tracks
                        .get(key)
                        .and_then(|t| t.base.as_ref())
                        .is_none_or(|h| h.step.rev.to_string() != item.version)
                {
                    return Err(STALE);
                }
                let dest = r.path.as_deref().ok_or(UNSAFE)?;
                self.fetch_version(&storage.authorized().map_err(|_| AUTH)?, key, dest)?;
                return Ok(json!({"item":item}));
            }
            "create" | "modify" | "delete" => {}
            _ => return Err(UNSAFE),
        }
        let storage = storage.authorized().map_err(|_| AUTH)?;
        self.notify_desktop()?;
        // Capture a Finder edit against the version it actually opened. Pulling
        // first would silently rebase an offline change onto another device.
        let editing = r.op == "modify"
            && !r.folder
            && r.path.is_some()
            && c.lookup(&r.id).is_ok_and(|(key, item)| {
                item.parent == r.parent
                    && item.name == r.name
                    && Some(&item.version) == r.version.as_ref()
                    && self.tracks.get(key).is_some_and(|t| {
                        t.pending.is_empty()
                            && t.flight.is_none()
                            && t.blocked.is_none()
                            && t.applying.is_none()
                            && t.base
                                .as_ref()
                                .is_some_and(|h| h.step.rev.to_string() == item.version)
                    })
            });
        if !editing {
            c = self.refresh(&storage)?;
        }
        let source = if r.op == "create" {
            None
        } else {
            match c.lookup(&r.id) {
                Err(MISSING) if r.op == "delete" => return Ok(json!({})),
                Err(e) => return Err(e),
                Ok((key, item)) => {
                    if Some(&item.version) != r.version.as_ref() {
                        return Err(STALE);
                    }
                    Some(key.to_owned())
                }
            }
        };
        if r.op == "delete" {
            let key = source.ok_or(MISSING)?;
            let rules = self.finder_rules(None)?;
            let keys = self.checked_subtree(&storage, &key, None, &rules)?;
            if key.ends_with('/') && !r.recursive && keys.iter().any(|k| k != &key) {
                return Err(DRIVE_BUSY);
            }
            for k in keys {
                self.observe_provider(&k, Content::Deleted)?;
            }
            let next = self.refresh(&storage)?;
            if next.items.contains_key(&key) {
                return Err(DRIVE_BUSY);
            }
            return Ok(json!({}));
        }
        let parent = if r.parent == "root" {
            ""
        } else {
            let (key, item) = c.lookup(&r.parent)?;
            if !item.folder {
                return Err(UNSAFE);
            }
            key
        };
        if !valid_component(&r.name) || r.name == ".DS_Store" || r.name.starts_with("._") {
            return Err(UNSAFE);
        }
        let dest = format!("{parent}{}{}", r.name, if r.folder { "/" } else { "" });
        let rules = self.finder_rules(None)?;
        if rules.excludes(&dest) {
            return Err(EXCLUDED);
        }
        if snapshot::reserved(&dest)
            || (r.folder && local::is_ignore(&r.name))
            || self.prefix.len() + dest.len() > 1024
        {
            return Err(UNSAFE);
        }
        if let Some(key) = &source
            && key.ends_with('/') != r.folder
        {
            return Err(UNSAFE);
        }
        let same = source.as_ref() == Some(&dest);
        if !same
            && c.items.keys().any(|k| {
                fold(k.trim_end_matches('/')) == fold(dest.trim_end_matches('/'))
                    && !(source.as_ref() == Some(k) && k.to_lowercase() == dest.to_lowercase())
            })
        {
            return Err(EXISTS);
        }
        if same && r.path.is_none() {
            return Ok(json!({"item": c.items[&dest]}));
        }
        if let Some(src) = source.as_ref().filter(|_| !same) {
            if r.folder && dest.starts_with(src) {
                return Err(UNSAFE);
            }
            let keys = self.checked_subtree(&storage, src, Some(&dest), &rules)?;
            for key in &keys {
                let new = format!("{dest}{}", &key[src.len()..]);
                if rules.excludes(&new) {
                    return Err(EXCLUDED);
                }
                if self.prefix.len() + new.len() > 1024 {
                    return Err(UNSAFE);
                }
            }
            // Copy every destination before queuing any source deletion.
            // The shared transfer planner publishes writes before tombstones.
            let dir = self.history_dir()?;
            for key in &keys {
                let new = format!("{dest}{}", &key[src.len()..]);
                let rule = if local::rule_file(key)
                    && local::rule_file(&new)
                    && (r.folder || r.path.is_none())
                {
                    Some(self.tracks[key].rule_text.clone().ok_or(history::BAD)?)
                } else {
                    None
                };
                let content =
                    if r.folder || rule.is_some() || !local::rule_file(&new) && r.path.is_none() {
                        None
                    } else {
                        let tmp = tempfile::tempdir().map_err(|_| LOCAL)?;
                        let download = tmp.path().join(Uuid::new_v4().to_string());
                        let path = match r.path.as_deref().filter(|_| !r.folder) {
                            Some(path) => path,
                            None => {
                                self.fetch_version(&storage, key, &download)?;
                                &download
                            }
                        };
                        Some(self.stage_file(&new, path, Some(key))?)
                    };

                let head = self.tracks[key].base.clone().ok_or(STALE)?;
                let t = self
                    .tracks
                    .entry(new.clone())
                    .or_insert_with(|| Track::new(&new));
                t.observe_rename(key, &head, self.drive_id)?;
                if rule.is_some() {
                    t.rule_text = rule;
                }
                if let Some(content) = content {
                    t.observe(content, self.drive_id);
                }
                t.check()?;
                t.save(&dir)?;
            }
            for (key, item) in &c.items {
                if key == src || (r.folder && key.starts_with(src)) {
                    let new = format!("{dest}{}", &key[src.len()..]);
                    c.moves.insert(new, (key.clone(), item.id.clone()));
                }
            }
            c.save(self)?;
            for key in keys {
                self.observe_provider(&key, Content::Deleted)?;
            }
        } else {
            let content = if r.folder {
                Content::Dir
            } else {
                self.stage_file(&dest, r.path.as_deref().ok_or(UNSAFE)?, None)?
            };
            self.observe_provider(&dest, content)?;
        }
        let next = self.refresh(&storage)?;
        Ok(json!({"item":next.items.get(&dest).ok_or(DRIVE_BUSY)?}))
    }

    fn notify_desktop(&self) -> Result<()> {
        transfer::checkpoint(&self.metadata_dir(false)?.join("provider-event"), &true)
    }

    fn checked_subtree(
        &self,
        storage: &Storage,
        key: &str,
        dest: Option<&str>,
        rules: &local::Rules,
    ) -> Result<Vec<String>> {
        let folder = key.ends_with('/');
        let mut keys = Vec::new();
        for (k, t) in self
            .tracks
            .range(key.to_owned()..)
            .take_while(|(k, _)| k.as_str() == key || (folder && k.starts_with(key)))
        {
            if !t.pending.is_empty()
                || t.flight.is_some()
                || t.blocked.is_some()
                || t.applying.is_some()
            {
                return Err(DRIVE_BUSY);
            }
            if t.base.as_ref().is_some_and(|h| !h.step.content.deleted()) {
                if rules.excludes(k) {
                    return Err(EXCLUDED);
                }
                keys.push(k.clone());
            }
        }
        if keys.is_empty() {
            return Err(STALE);
        }
        if folder {
            // A fresh peer may have no track at all for an excluded object.
            // Removing the directory's .ignore would expose those objects.
            // Check both prefixes before staging even the first destination.
            run(storage, async |op| {
                let mut remaining: BTreeSet<_> = keys.iter().map(String::as_str).collect();
                for dir in std::iter::once(key).chain(dest) {
                    let prefix = format!("{}{dir}", self.prefix);
                    let mut listing = op
                        .lister_with(&prefix)
                        .recursive(true)
                        .await
                        .map_err(remote)?;
                    while let Some(entry) = listing.next().await {
                        self.control.check()?;
                        let entry = entry.map_err(remote)?;
                        let path = entry.path().strip_prefix(&self.prefix).ok_or(UNSAFE)?;
                        if !path.starts_with(dir) {
                            return Err(SyncError::InvalidListing);
                        }
                        if rules.excludes(path) {
                            return Err(EXCLUDED);
                        }
                        if dir != key || !remaining.remove(path) {
                            return Err(STALE);
                        }
                    }
                }
                if !remaining.is_empty() {
                    return Err(STALE);
                }
                Ok(())
            })?;
        }
        Ok(keys)
    }

    fn observe_provider(&mut self, key: &str, content: Content) -> Result<()> {
        let dir = self.history_dir()?;
        let t = self
            .tracks
            .entry(key.to_owned())
            .or_insert_with(|| Track::new(key));
        if !t.pending.is_empty()
            || t.flight.is_some()
            || t.blocked.is_some()
            || t.applying.is_some()
        {
            return Err(DRIVE_BUSY);
        }
        t.observe(content, self.drive_id);
        t.check()?;
        t.save(&dir)
    }

    fn stage_file(&self, key: &str, source: &Path, moved_from: Option<&str>) -> Result<Content> {
        if !fs::symlink_metadata(source).map_err(|_| LOCAL)?.is_file() {
            return Err(UNSAFE);
        }
        let path = self.staged(key);
        let mut temp = tempfile::NamedTempFile::new_in(&self.local).map_err(|_| LOCAL)?;
        let mut file = fs::File::open(source).map_err(|_| LOCAL)?;
        let size = std::io::copy(&mut file, &mut temp).map_err(|_| LOCAL)?;
        if local::rule_file(key) {
            let text = fs::read_to_string(temp.path()).map_err(|_| UNSAFE)?;
            let mut rules = local::Rules::default();
            let dir = &key[..key.len() - ".ignore".len()];
            rules.parse(dir, &text, None)?;
            // A new rule must not freeze its own pending source deletion.
            if moved_from.is_some_and(|old| rules.excludes(old)) {
                return Err(EXCLUDED);
            }
        }
        temp.as_file().sync_all().map_err(|_| LOCAL)?;
        let sha256 = self.control.digest(temp.path())?;
        temp.persist(&path).map_err(|_| LOCAL)?;
        Ok(Content::File { size, sha256 })
    }
}

// Caller owns the returned C string and releases it exactly once via arc_free.
#[cfg(not(feature = "sandbox"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arc_request(input: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        if input.is_null() {
            return Err(UNSAFE);
        }
        let bytes = unsafe { CStr::from_ptr(input) }.to_bytes();
        dispatch(serde_json::from_slice(bytes).map_err(|_| UNSAFE)?)
    })
    .unwrap_or(Err(LOCAL));
    let value = result.unwrap_or_else(|e| {
        let code = match e {
            MISSING => "missing",
            EXPIRED => "expired",
            AUTH => "auth",
            STALE | CONFLICT | history::RETRY => "stale",
            EXISTS => "exists",
            EXCLUDED => "excluded",
            UNSAFE => "invalid",
            _ => "retry",
        };
        json!({"error":code})
    });
    CString::new(value.to_string()).unwrap().into_raw()
}
#[cfg(not(feature = "sandbox"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arc_free(out: *mut c_char) {
    if !out.is_null() {
        drop(unsafe { CString::from_raw(out) });
    }
}
