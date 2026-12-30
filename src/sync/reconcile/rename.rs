use super::*;

#[derive(Default)]
pub(super) struct Renames {
    pub peers: BTreeMap<String, String>,
    pub paired: BTreeSet<String>,
    pub folder_entries: BTreeSet<String>,
    #[cfg(windows)]
    pub folders: Vec<(String, String, u64)>,
}

// Every common relative suffix is a possible moved subtree. Try outer
// directories first, but only after checking the whole mapping below.
// A matching basename by itself is never evidence of a directory move.
fn folder_pairs<'a>(src: &'a str, dest: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    src.rmatch_indices('/')
        .zip(dest.rmatch_indices('/'))
        .take_while(move |((i, _), (j, _))| src[i + 1..] == dest[j + 1..])
        .map(move |((i, _), (j, _))| (&src[..=i], &dest[..=j]))
        .filter(|(old, new)| !old.starts_with(new) && !new.starts_with(old))
}

fn present(tree: &local::Tree, key: &str) -> bool {
    tree.files.contains(key) || tree.dirs.contains(key)
}

// Rules normally run in their own pass. Carry a rule along with its
// directory only if we have both the identical rule and its tombstone.
pub(super) fn unchanged_rules(b: &Binding, works: &[Work]) -> bool {
    let mut removed = BTreeSet::new();
    let mut moved = BTreeSet::new();
    for w in works {
        if w.plan == Plan::Idle && b.tracks[&w.key].applying.is_none() {
            continue;
        }
        if w.plan != Plan::Pull {
            return false;
        }
        let Some(head) = &w.log.graph.head else {
            return false;
        };
        if head.step.content.deleted() {
            removed.insert(w.key.as_str());
        } else if let Some(src) = &w.incoming
            && local::rule_file(src)
            && b.tracks[src]
                .base
                .as_ref()
                .is_some_and(|h| h.step.content == head.step.content)
        {
            moved.insert(src.as_str());
        } else {
            return false;
        }
    }
    !moved.is_empty() && removed == moved
}

impl Binding {
    // Rule files normally reconcile shallowest first. A move can put the
    // two halves of the same rule at different depths. Group them only
    // after checking the destination's journal against our accepted source.
    pub(super) async fn rule_depths(
        &self,
        op: &Session,
        keys: &[String],
        objects: &Objects,
        logs: &Objects,
    ) -> Result<BTreeMap<String, usize>> {
        let mut depth: BTreeMap<_, _> = keys
            .iter()
            .map(|k| (k.clone(), k.matches('/').count()))
            .collect();
        let removed: BTreeSet<_> = keys
            .iter()
            .filter(|k| !objects.contains_key(*k) && self.versions.contains_key(*k))
            .collect();
        if removed.is_empty() {
            return Ok(depth);
        }
        for key in keys
            .iter()
            .filter(|k| objects.contains_key(*k) && !self.versions.contains_key(*k))
        {
            self.control.check()?;
            let journal = history::journal_key(&self.prefix, key);
            let Some(stat) = logs.get(&journal) else {
                continue;
            };
            let mut t = self
                .tracks
                .get(key)
                .cloned()
                .unwrap_or_else(|| Track::new(key));
            let graph =
                history::read_log(op, &self.prefix, self.repo.ok_or(BAD)?, &mut t, Some(stat))
                    .await?
                    .graph;
            if let Some(src) = graph.origin(&self.tracks)
                && removed.contains(&src)
                && let (Some(from), Some(to)) = (&self.tracks[&src].base, &graph.head)
                && from.step.content == to.step.content
            {
                let group = depth[key].min(depth[&src]);
                depth.insert(src, group);
                depth.insert(key.clone(), group);
            }
        }
        Ok(depth)
    }

    pub(super) fn rename_plan(
        &self,
        tree: &local::Tree,
        objects: &Objects,
        works: &[Work],
        retire: &BTreeSet<String>,
        collision: Option<(String, SyncError)>,
        current: &mut Option<String>,
    ) -> Result<Renames> {
        let mut result = Renames::default();
        let mut hidden = retire.clone();
        let mut cloud = collision.as_ref().map(|_| objects.clone());
        let mut folders = BTreeSet::new();
        let mut incoming = BTreeMap::new();
        let plans: BTreeMap<_, _> = works.iter().map(|w| (w.key.as_str(), w)).collect();
        for w in works {
            let dest = &w.key;
            let t = &self.tracks[dest];
            let first = t.pending.first().or_else(|| t.tip());
            if let Some(src) = first.and_then(|s| s.renamed_from.as_ref())
                && present(tree, dest)
                && !present(tree, &src.key)
                && self.tracks.get(&src.key).is_some_and(|old| {
                    old.base.as_ref().is_some_and(|h| {
                        h.step.rev == src.rev && h.etag.as_ref() == Some(&src.etag)
                    }) && old.tip().is_some_and(|s| s.content.deleted())
                        && !old.excluded
                })
                && (w.plan == Plan::Push
                    || w.plan == Plan::Idle
                        && t.base
                            .as_ref()
                            .is_some_and(|h| h.matches(objects.get(dest))))
            {
                if plans
                    .get(src.key.as_str())
                    .is_some_and(|old| old.plan == Plan::Push)
                    && t.tip()
                        .is_some_and(|s| s.renamed_from.as_ref() == Some(src))
                {
                    result.paired.insert(src.key.clone());
                }
                if let Some(cloud) = &mut cloud
                    && src.key.to_lowercase() == dest.to_lowercase()
                {
                    cloud.remove(&src.key);
                }
            }
            let Some(src) = &w.incoming else { continue };
            if w.plan != Plan::Pull
                || present(tree, dest)
                || !objects.contains_key(dest)
                || !t.pending.is_empty()
                || !present(tree, src)
                || !self.tracks[src].pending.is_empty()
                || !plans.get(src.as_str()).is_some_and(|old| {
                    old.plan == Plan::Pull
                        && old
                            .log
                            .graph
                            .head
                            .as_ref()
                            .is_some_and(|h| h.step.content.deleted())
                })
            {
                continue;
            }
            for (old, new) in folder_pairs(src, dest) {
                if !tree.dirs.contains(new) {
                    folders.insert((old.to_owned(), new.to_owned()));
                }
            }
            incoming.insert(dest.clone(), src.clone());
        }
        let mut moved_roots = BTreeSet::<String>::new();
        for (old, new) in folders {
            // An exclusion inherited from outside the moved subtree may
            // expire under its new parent. Rules within it travel unchanged.
            #[cfg(windows)]
            if old.to_lowercase() != new.to_lowercase()
                && tree
                    .unmanaged
                    .range((old.clone(), String::new())..)
                    .take_while(|(dir, _)| dir.starts_with(&old))
                    .any(|(_, rule)| !rule.starts_with(&old))
            {
                continue;
            }
            // Require a matching commit for every visible child before
            // moving a subtree or exempting any parent from alias checks.
            if old
                .match_indices('/')
                .any(|(i, _)| moved_roots.contains(&old[..=i]))
                || (local::fold(&old) == local::fold(&new)
                    && old.to_lowercase() != new.to_lowercase())
                || objects
                    .range(old.clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&old))
                || !tree
                    .files
                    .range(old.clone()..)
                    .take_while(|k| k.starts_with(&old))
                    .chain(
                        tree.empty
                            .range(old.clone()..)
                            .take_while(|k| k.starts_with(&old)),
                    )
                    .all(|k| {
                        let target = format!("{new}{}", &k[old.len()..]);
                        incoming.get(&target) == Some(k)
                    })
            {
                continue;
            }
            #[cfg(windows)]
            {
                let id = drive::directory_id(&self.local.join(&old))?;
                result.folders.push((old.clone(), new.clone(), id));
            }
            moved_roots.insert(old.clone());
            hidden.extend(
                tree.dirs
                    .range(old.clone()..)
                    .take_while(|k| k.starts_with(&old))
                    .cloned(),
            );
            for (dest, src) in incoming
                .range(new.clone()..)
                .take_while(|(k, _)| k.starts_with(&new))
            {
                if src.strip_prefix(&old) != dest.strip_prefix(&new) {
                    continue;
                }
                hidden.insert(src.clone());
                result.folder_entries.extend([src.clone(), dest.clone()]);
                result.paired.insert(src.clone());
            }
        }
        // Files can move independently, including into existing directories.
        // The handle is already at the new path only for a moved subtree.
        for (dest, src) in incoming {
            if dest.ends_with('/') {
                continue;
            }
            // If the subtree had to be split, moving its rule alone
            // could make private files at the old path eligible for upload.
            #[cfg(windows)]
            if local::rule_file(&src)
                && !result.folder_entries.contains(&dest)
                && let Some((parent, _)) = src.rsplit_once('/')
                && Path::new(&src).parent() != Path::new(&dest).parent()
                && tree
                    .unmanaged
                    .iter()
                    .any(|(_, rule)| rule.trim_end_matches('/') == parent)
            {
                *current = Some(src);
                return Err(
                    "移动 .ignore 会使原目录中的本地文件失去排除保护，请检查排除规则后重试".into(),
                );
            }
            if Path::new(&dest).parent() == Path::new(&src).parent()
                && src.to_lowercase() == dest.to_lowercase()
            {
                hidden.insert(src.clone());
            }
            result.paired.insert(src.clone());
            result.peers.insert(dest, src);
        }
        if let Some(cloud) = cloud
            && let Some((k, e)) = path_collision(tree, &cloud, &hidden)
        {
            *current = Some(k);
            return Err(e);
        }
        Ok(result)
    }
}

#[cfg(windows)]
impl Binding {
    // The directory handle changes every child's path at once. Checkpoint
    // both sides before that operation so an interrupted apply resumes as
    // a pull, never as a second local rename of the same placeholders.
    pub(super) fn apply_folders(
        &mut self,
        plan: &Renames,
        works: &[Work],
        dir: &Path,
    ) -> Result<()> {
        if plan.folders.is_empty() {
            return Ok(());
        }
        for work in works
            .iter()
            .filter(|w| plan.folder_entries.contains(&w.key))
        {
            self.control.check()?;
            let t = self.tracks.get_mut(&work.key).ok_or(BAD)?;
            let head = work.log.graph.head.as_ref().ok_or(BAD)?;
            if work.plan != Plan::Pull || !t.pending.is_empty() {
                return Err(DRIVE_BUSY);
            }
            if t.applying.as_ref() != Some(head) {
                t.applying = Some(head.clone());
                t.save(dir)?;
            }
        }
        for (src, dest, id) in &plan.folders {
            self.control.check()?;
            drive::move_folder(self, src, dest, *id)?;
        }
        Ok(())
    }
}
