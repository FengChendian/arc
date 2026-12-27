use super::*;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(super) struct Item {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub folder: bool,
    pub version: String,
    pub size: u64,
    pub changed: u64,
}

#[derive(Serialize, Deserialize)]
pub(in crate::sync) struct Catalog {
    epoch: Uuid,
    generation: u64,
    pub(super) items: BTreeMap<String, Item>,
    removed: Vec<(u64, String, String)>,
    // Map a confirmed destination to its source identity across a rename.
    pub(super) moves: BTreeMap<String, (String, String)>,
}

impl Catalog {
    pub fn load(b: &Binding) -> Result<Self> {
        Ok(
            transfer::load(&b.metadata_dir(false)?.join("finder.json"))?.unwrap_or_else(|| Self {
                epoch: Uuid::new_v4(),
                generation: 0,
                items: Default::default(),
                removed: vec![],
                moves: Default::default(),
            }),
        )
    }
    pub fn save(&self, b: &Binding) -> Result<()> {
        transfer::checkpoint(&b.metadata_dir(false)?.join("finder.json"), self)
    }
    pub(super) fn lookup(&self, id: &str) -> Result<(&str, &Item)> {
        self.items
            .iter()
            .find(|(_, item)| item.id == id)
            .map(|(k, v)| (k.as_str(), v))
            .ok_or(request::MISSING)
    }
    pub fn anchor(&self) -> String {
        format!("{}:{}", self.epoch, self.generation)
    }
    pub fn enumerate(&self, parent: &str, anchor: Option<&str>) -> Result<serde_json::Value> {
        let since = if let Some(anchor) = anchor {
            let (epoch, generation) = anchor.split_once(':').ok_or(request::EXPIRED)?;
            let generation = generation.parse::<u64>().map_err(|_| request::EXPIRED)?;
            if epoch != self.epoch.to_string() || generation > self.generation {
                return Err(request::EXPIRED);
            }
            generation
        } else {
            0
        };
        if !matches!(parent, "root" | "working") && !self.lookup(parent)?.1.folder {
            return Err(request::MISSING);
        }
        let matches = |p: &str| parent == "working" || parent == p;
        let items: Vec<_> = self
            .items
            .values()
            .filter(|i| i.changed > since && matches(&i.parent))
            .collect();
        let visible: BTreeSet<_> = self
            .items
            .values()
            .filter(|i| matches(&i.parent))
            .map(|i| &i.id)
            .collect();
        let deleted: BTreeSet<_> = self
            .removed
            .iter()
            .filter(|(g, p, _)| anchor.is_some() && *g > since && matches(p))
            .map(|(_, _, id)| id)
            .filter(|id| !visible.contains(*id))
            .collect();
        Ok(serde_json::json!({"anchor":self.anchor(), "items":items, "deleted":deleted}))
    }
}

impl Binding {
    pub(in crate::sync) fn update_catalog(&self) -> Result<Catalog> {
        let mut catalog = Catalog::load(self)?;
        let rules = local::Rules::parse(&self.excludes)?;
        let mut live = BTreeMap::new();
        for (key, t) in &self.tracks {
            if rules.excludes(key) {
                continue;
            }
            let Some(head) = &t.base else { continue };
            if head.step.content.deleted() {
                continue;
            }
            for (i, _) in key.match_indices('/') {
                live.entry(key[..=i].to_owned()).or_insert(None);
            }
            live.insert(key.clone(), Some(&head.step));
        }
        // A stale recursive Finder operation must not capture new children
        // that arrived on another device after the user saw this folder.
        use sha2::{Digest, Sha256};
        let mut children: BTreeMap<String, Sha256> = BTreeMap::new();
        let mut versions = BTreeMap::new();
        for (key, step) in live.iter().rev() {
            let mut version = step.map(|s| s.rev.to_string()).unwrap_or_default();
            if key.ends_with('/') {
                let mut hash = children.remove(key).unwrap_or_default();
                hash.update(version.as_bytes());
                version = hex::encode(hash.finalize());
            }
            if let Some((dir, name)) = key.trim_end_matches('/').rsplit_once('/') {
                let hash = children.entry(format!("{dir}/")).or_default();
                hash.update(name.as_bytes());
                hash.update([0]);
                hash.update(version.as_bytes());
            }
            versions.insert(key, version);
        }
        let next = catalog.generation.checked_add(1).ok_or(UNSAFE)?;
        let mut items: BTreeMap<String, Item> = BTreeMap::new();
        for (key, step) in &live {
            let path = key.trim_end_matches('/');
            let (parent, name) = match path.rsplit_once('/') {
                Some((dir, name)) => (
                    items.get(&format!("{dir}/")).ok_or(UNSAFE)?.id.clone(),
                    name,
                ),
                None => ("root".to_owned(), path),
            };
            let prev = catalog.items.get(key);
            let moved = catalog
                .moves
                .get(key)
                .filter(|(source, _)| !live.contains_key(source));
            let id = moved
                .map(|(_, id)| id.clone())
                .or_else(|| prev.map(|i| i.id.clone()))
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let mut item = Item {
                version: versions.remove(key).ok_or(UNSAFE)?,
                id,
                parent,
                name: name.to_owned(),
                folder: key.ends_with('/'),
                size: step.map_or(0, |s| s.content.size()),
                changed: prev.map_or(next, |i| i.changed),
            };
            if prev != Some(&item) {
                item.changed = next;
            }
            items.insert(key.clone(), item);
        }
        if items != catalog.items {
            for (key, old) in &catalog.items {
                if items.get(key).is_none_or(|i| i.id != old.id) {
                    catalog
                        .removed
                        .push((next, old.parent.clone(), old.id.clone()));
                }
            }
            catalog
                .moves
                .retain(|dest, (src, _)| items.contains_key(src) && items.contains_key(dest));
            catalog.items = items;
            catalog.generation = next;
            // Bound tombstones. Expire old anchors instead of missing deletes.
            if catalog.removed.len() > 8192 {
                catalog.epoch = Uuid::new_v4();
                catalog.removed.clear();
            }
            catalog.save(self)?;
        } else if catalog.generation == 0 {
            catalog.save(self)?;
        }
        // A successful commit no longer needs the private copy. Never discard
        // an upload while a conflict or an ambiguous write is outstanding.
        // Walk only the private staging directory, never the Finder domain.
        let staged: BTreeSet<_> = fs::read_dir(&self.local)
            .map_err(|_| LOCAL)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|m| m.is_file()))
            .map(|e| e.path())
            .collect();
        if staged.is_empty() {
            return Ok(catalog);
        }
        for t in self.tracks.values() {
            if !t.key.ends_with('/')
                && t.pending.is_empty()
                && t.flight.is_none()
                && t.conflict.is_none()
                && t.applying.is_none()
            {
                let path = self.staged(&t.key);
                if staged.contains(&path) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(catalog)
    }
}
