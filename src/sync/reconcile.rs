//! Reconcile observed local edits with committed cloud tips. Absence alone
//! never authorizes removing a remote or local file.
use super::*;
use history::{BAD, Content, Intent, Log, Plan, Step, Track};
use remote::Objects;
mod rename;

// Conflict copies must avoid both occupied and excluded paths in this run.
struct SyncPaths {
    keys: BTreeSet<String>,
    rules: local::Rules,
    #[cfg(windows)]
    renames: rename::Renames,
}

pub(super) enum Pass {
    Complete,
    Rescan,
}

pub(super) struct Work {
    pub(super) key: String,
    pub(super) log: Log,
    pub(super) plan: Plan,
    choice: Option<Choice>,
    incoming: Option<String>,
}

impl Binding {
    // No cloud calls before capturing the actual work-tree base.
    #[cfg(windows)]
    pub(super) fn capture_tree(
        &mut self,
        scope: Option<local::Tree>,
        current: &mut Option<String>,
    ) -> Result<local::Tree> {
        if self.local.canonicalize().map_err(|_| LOCAL)? != self.local
            || !self.prefix.strip_suffix('/').is_some_and(valid_component)
        {
            return Err(UNSAFE);
        }
        let partial = scope.is_some();
        let mut tree = match scope {
            Some(tree) => tree,
            None => local::walk(&self.local, drive::placeholder, self.repo, &self.control)?,
        };
        if partial && tree.files.is_empty() {
            self.publish_exclusions(&mut tree)?;
            return Ok(tree);
        }
        let dir = self.history_dir()?;
        let mut keys = tree.files.clone();
        let mut moved_dirs = if partial {
            BTreeMap::new()
        } else {
            self.moved_directories(&tree)?
        };
        if !partial {
            keys.extend(moved_dirs.keys().cloned());
            keys.extend(self.tracks.keys().cloned());
            keys.extend(tree.empty.iter().cloned());
        }
        for key in keys {
            self.control.check()?;
            // An unreadable placeholder isn't an instruction to exclude data.
            if !tree.rules.deferred.is_empty() && !local::rule_file(&key) {
                continue;
            }
            *current = Some(key.clone());
            let moved = if !partial
                && tree.files.contains(&key)
                && self.tracks.get(&key).is_none_or(|t| {
                    t.base.as_ref().is_none_or(|h| h.step.content.deleted())
                        && t.applying.is_none()
                        && (t.pending.is_empty()
                            || t.tip().is_some_and(|s| s.renamed_from.is_some()))
                }) {
                self.moved_source(&tree, &key)?
            } else {
                moved_dirs.remove(&key)
            };
            let t = self
                .tracks
                .entry(key.clone())
                .or_insert_with(|| Track::new(&key));
            if tree.rules.excludes(&key) {
                if !t.excluded {
                    t.excluded = true;
                    t.save(&dir)?
                }
                continue;
            }
            // Record the move first. A simultaneous content change becomes
            // its child and is uploaded normally, preserving both revisions.
            let renamed = if let Some((src, head)) = moved {
                t.observe_rename(&src, &head, self.drive_id)?
            } else {
                false
            };
            let content = if tree.files.contains(&key) {
                drive::capture(&self.local.join(&key), t, self.repo, &self.control)?
            } else if tree.dirs.contains(&key) {
                Content::Dir
            } else {
                Content::Deleted
            };
            if let Some(h) = t.applying.clone() {
                if h.step.content == content {
                    // Same bytes may still carry the OLD placeholder identity
                    // when a metadata-only fast-forward was interrupted.
                    if !tree.files.contains(&key)
                        || drive::identity_applied(&self.local.join(&key), &key, self.repo, &h)?
                    {
                        if key.ends_with('/') {
                            t.directory_id = if content.deleted() {
                                None
                            } else {
                                Some(drive::directory_id(&self.local.join(&key))?)
                            };
                        }
                        t.accept(h);
                        t.save(&dir)?;
                    } else {
                        // Finish a pending identity update before observing this
                        // version as a new edit on a receiving device.
                        continue;
                    }
                } else if content.deleted() && !h.step.content.deleted() {
                    // A staged replacement may have removed the old file before
                    // creation. Resume the apply, never publish a new deletion.
                    continue;
                } else if t.tip().is_none_or(|s| s.content != content) {
                    // Another editor saved before the local apply finished.
                    // Keep its actual parent and reconcile it as a new edit.
                    t.applying = None;
                }
            }
            if content.deleted()
                && t.base.is_none()
                && t.flight.is_none()
                && t.applying.is_none()
                && t.conflict.is_none()
            {
                if !t.pending.is_empty() {
                    t.pending.clear();
                    t.save(&dir)?
                }
            } else if t.observe(content, self.drive_id) || renamed {
                t.save(&dir)?
            }
        }
        *current = None;
        if !partial && tree.rules.deferred.is_empty() {
            self.check_excluded_moves(&tree, current)?;
        }
        self.publish_exclusions(&mut tree)?;
        Ok(tree)
    }

    async fn check_path(
        &self,
        io: &Transfer<'_>,
        dir: &Path,
        t: &mut Track,
        object: Option<&remote::Object>,
        stat: Option<&remote::Object>,
        indexing: bool,
    ) -> Result<Work> {
        let repo = self.repo.ok_or(BAD)?;
        let key = t.key.clone();
        let full = format!("{}{key}", self.prefix);
        #[cfg(target_os = "macos")]
        let needs_rule = |t: &Track| t.needs_rule();
        #[cfg(not(target_os = "macos"))]
        let needs_rule = |_: &Track| false;
        // Clean paths need neither a log GET nor a replay of their graph.
        // A cached but unapplied cloud observation is not an accepted base.
        if let (Some(base), Some(stat)) = (&t.base, stat)
            && !needs_rule(t)
            && t.seen_rev == Some(base.step.rev)
            && t.seen_tag.as_ref() == Some(&stat.version.0)
            && t.seen.len() as u64 == stat.version.1
            && base.matches(object)
            && t.pending.is_empty()
            && t.applying.is_none()
            && t.flight.is_none()
            && t.blocked.is_none()
            && t.conflict.is_none()
        {
            return Ok(Work {
                key,
                log: Log {
                    graph: Default::default(),
                    path: String::new(),
                    repo,
                    other_kind_active: false,
                    other_key: None,
                },
                plan: Plan::Idle,
                choice: None,
                incoming: None,
            });
        }
        let old_tag = t.seen_tag.clone();
        let mut log = history::read_log(io.op, &self.prefix, repo, t, stat).await?;
        let manual = self.decision.as_ref().is_some_and(|d| {
            d.key == key
                && d.choice == Choice::Recover
                && log.graph.pending.as_ref().is_some_and(|i| i.op == d.local)
        });
        let recovering = log.graph.pending.is_some() || t.flight.is_some() || t.blocked.is_some();
        if recovering {
            history::recover(io, &full, dir, t, &mut log, self.drive_id, manual).await?;
            t.save(dir)?;
        }
        let now;
        let object = if recovering {
            now = io.op.object(&full).await?;
            now.as_ref()
        } else {
            object
        };
        if let Some(h) = &log.graph.head {
            if !h.matches(object) {
                return Err(BAD);
            }
        } else if let Some(obj) = object {
            if !indexing || !self.initializing_from_cloud() {
                return Err(BAD);
            }
            let (tag, size) = &obj.version;
            let content = if key.ends_with('/') {
                Content::Dir
            } else {
                Content::File {
                    size: *size,
                    sha256: io.remote_digest(&full, tag, *size).await?,
                }
            };
            let intent = Intent {
                op: Uuid::new_v4(),
                base: None,
                before: None,
                device: self.drive_id,
                steps: vec![Step::new(content, vec![], self.drive_id)],
                copy: None,
            };
            log.index(io.op, t, &full, intent, tag).await?;
        }
        if old_tag != t.seen_tag {
            t.save(dir)?
        }
        if let Some(h) = &t.applying
            && log.graph.nodes.get(&h.step.rev) != Some(&h.step)
        {
            return Err(BAD);
        }
        let plan = log.graph.decide(t)?;
        // Recovery can advance the base without bringing the rule bytes with it.
        let plan = if plan == Plan::Idle && needs_rule(t) {
            Plan::Pull
        } else {
            plan
        };
        let incoming = if plan == Plan::Pull {
            log.graph.origin(&self.tracks)
        } else {
            None
        };
        if matches!(plan, Plan::Pull | Plan::Idle) {
            // A pull only needs its head, not a second copy of every ancestor.
            log.graph = history::Graph {
                head: log.graph.head.take(),
                ..Default::default()
            };
        }
        let choice = t.update_conflict(dir, plan, &log.graph, self.decision.as_ref())?;
        Ok(Work {
            key,
            log,
            plan,
            choice,
            incoming,
        })
    }

    // A local save can be the first event after a peer changed its rules.
    // Check only the relevant journals before taking the fast upload path.
    pub(super) async fn rules_changed(
        &self,
        op: &Session,
        files: &BTreeSet<String>,
    ) -> Result<bool> {
        let mut checked = BTreeSet::new();
        for file in files {
            for end in std::iter::once(0).chain(file.match_indices('/').map(|(i, _)| i + 1)) {
                let dir = &file[..end];
                if checked.insert(dir) && self.directory_rules_changed(op, dir).await? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn directory_rules_changed(&self, op: &Session, dir: &str) -> Result<bool> {
        self.control.check()?;
        // Object keys are case-sensitive. A peer can create a spelling
        // we have never seen, so probing only the local spelling is unsafe.
        let journal = history::journal_key(&self.prefix, &format!("{dir}.ignore"));
        let Some(parent) = journal.strip_suffix(".ignore.jsonl") else {
            // Long keys use hashed journals with no searchable prefix.
            return Ok(true);
        };
        for initial in [".i", ".I"] {
            let prefix = format!("{parent}{initial}");
            let mut entries = op.lister(&prefix).await.map_err(remote)?;
            let mut seen = BTreeSet::new();
            while let Some(entry) = entries.next().await {
                self.control.check()?;
                let entry = entry.map_err(remote)?;
                let name = entry
                    .path()
                    .strip_prefix(parent)
                    .ok_or(SyncError::InvalidListing)?;
                let Some(name) = name.strip_suffix(".jsonl").filter(|s| local::is_ignore(s)) else {
                    continue;
                };
                let key = format!("{dir}{name}");
                let Some(t) = self.tracks.get(&key) else {
                    return Ok(true);
                };
                if !seen.insert(key)
                    || t.seen_tag.is_none()
                    || entry.metadata().etag() != t.seen_tag.as_deref()
                    || entry.metadata().content_length() != t.seen.len() as u64
                    || t.excluded
                    || t.applying.is_some()
                    || t.conflict.is_some()
                    || t.blocked.is_some()
                    || t.flight.is_some()
                    || !t.pending.is_empty()
                    || t.seen_rev != t.base.as_ref().map(|h| h.step.rev)
                {
                    return Ok(true);
                }
            }
            let start = format!("{dir}{initial}");
            if self
                .tracks
                .range(start.clone()..)
                .take_while(|(k, _)| k.starts_with(&start))
                .any(|(k, _)| local::is_ignore(&k[dir.len()..]) && !seen.contains(k))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn transfer(
        &mut self,
        op: &Session,
        mut tree: local::Tree,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
        report: &mut impl FnMut(usize, usize, &str),
        changed: &mut bool,
    ) -> Result<Pass> {
        let control = self.control.clone();
        let partial = control.is_partial();
        let dir = self.history_dir()?;
        let cache = self.local.join(snapshot::DIR);
        let io = Transfer {
            op,
            cache: &cache,
            control: &control,
        };
        let rules = std::mem::take(&mut tree.rules);
        #[cfg(target_os = "macos")]
        let mut exclusions = ExclusionReport::default();
        let (mut objects, logs) = if partial {
            if self.rules_changed(op, &tree.files).await? {
                return Ok(Pass::Rescan);
            }
            let mut objects = Objects::new();
            let mut logs = Objects::new();
            for k in &tree.files {
                let p = history::journal_key(&self.prefix, k);
                if let Some(o) = op.object(&p).await? {
                    logs.insert(p, o);
                }
                let Some(o) = op.object(&format!("{}{k}", self.prefix)).await? else {
                    return Ok(Pass::Rescan);
                };
                objects.insert(k.clone(), o);
            }
            (objects, logs)
        } else {
            // Initial indexing is repo-wide, even if this device excludes paths.
            // Excluded entries are never materialized on disk.
            op.inventory(
                &self.prefix,
                |key| {
                    let excluded = rules.excludes(key);
                    #[cfg(target_os = "macos")]
                    if excluded && !key.ends_with('/') && !local::rule_file(key) {
                        exclusions.count(key);
                    }
                    excluded && !self.initializing_from_cloud()
                },
                &control,
            )
            .await?
        };
        // An offline client can miss the deletion between a file and a
        // directory of the same name. Only its unchanged, tracked entry
        // can be retired, and only after verifying the committed tombstone.
        let mut retire = BTreeSet::new();
        for key in tree.files.iter().chain(&tree.empty) {
            if objects.contains_key(key) || !self.versions.contains_key(key) {
                continue;
            }
            let replaced = if let Some(file) = key.strip_suffix('/') {
                objects.contains_key(file)
            } else {
                let dir = format!("{key}/");
                objects
                    .range(dir.clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&dir))
            };
            if replaced
                && self.tracks.get(key).is_some_and(|t| {
                    t.pending.is_empty()
                        && t.flight.is_none()
                        && t.conflict.is_none()
                        && t.blocked.is_none()
                })
            {
                retire.insert(key.clone());
            }
        }
        let collision = path_collision(&tree, &objects, &retire);
        if let Some((k, e)) = collision.clone()
            && (self.repo.is_none() || self.initializing || partial)
        {
            *current = Some(k);
            return Err(e);
        }
        let indexing = history::project(op, self, !logs.is_empty()).await?;
        let repo = self.repo.ok_or(BAD)?;
        #[cfg(windows)]
        if let Some(c) = &self.connection {
            c.set_repo(repo)
        }
        if self.initializing_from_cloud() {
            if indexing {
                for (key, obj) in objects.iter().filter(|(k, _)| rules.excludes(k)) {
                    *current = Some(key.clone());
                    let mut temp = Track::new(key);
                    temp.excluded = true;
                    self.check_path(
                        &io,
                        &dir,
                        &mut temp,
                        Some(obj),
                        logs.get(&history::journal_key(&self.prefix, key)),
                        true,
                    )
                    .await?;
                }
            }
            objects.retain(|key, _| !rules.excludes(key));
        }
        let files = local_entries(&tree, &objects);
        let mut keys: BTreeSet<_> = files.iter().chain(objects.keys()).cloned().collect();
        if !partial {
            keys.extend(self.tracks.keys().filter(|k| !rules.excludes(k)).cloned());
            let known: BTreeSet<_> = keys
                .iter()
                .map(|k| history::journal_key(&self.prefix, k))
                .collect();
            for (p, o) in &logs {
                if !known.contains(p) && *p != format!("{}.arcsync/project.jsonl", self.prefix) {
                    let key = history::discover(op, &self.prefix, p, o, repo).await?;
                    if !rules.excludes(&key) {
                        keys.insert(key);
                    }
                }
            }
        }
        let mut works = Vec::new();
        let mut failure = None;
        let mut log_keys = BTreeMap::new();
        // A pulled rule can hide any of its descendants. Reconcile the
        // shallowest changed rules first, then recapture under their contents.
        // Initial indexing still needs a journal for every existing object.
        let mut order: Vec<_> = keys
            .iter()
            .filter(|k| local::rule_file(k))
            .cloned()
            .collect();
        let depths = self.rule_depths(op, &order, &objects, &logs).await?;
        order.sort_by_key(|k| depths[k]);
        order.extend(keys.iter().filter(|k| !local::rule_file(k)).cloned());
        let mut order = std::collections::VecDeque::from(order);
        let mut rule_depth = None;
        let mut moved_rules = Vec::new();
        while let Some(ref key) = order.pop_front() {
            let rule = local::rule_file(key);
            if !indexing
                && rule_depth
                    .is_some_and(|d| !rule || depths.get(key).is_none_or(|depth| *depth > d))
            {
                if !rename::unchanged_rules(self, &works) {
                    break;
                }
                moved_rules.append(&mut works);
                rule_depth = None;
            }
            control.check()?;
            *current = Some(key.clone());
            let p = history::journal_key(&self.prefix, key);
            let stem = key.trim_end_matches('/');
            if log_keys
                .insert(p.clone(), stem.to_owned())
                .is_some_and(|old| old != stem)
            {
                return Err(UNSAFE);
            }
            let mut t = self.tracks.remove(key).unwrap_or_else(|| Track::new(key));
            let result = self
                .check_path(&io, &dir, &mut t, objects.get(key), logs.get(&p), indexing)
                .await;
            self.tracks.insert(key.clone(), t);
            match result {
                Ok(mut work) => {
                    // A fresh peer must learn both tombstones, even when
                    // only the current kind is visible in the object list.
                    if !partial
                        && let Some(other) = work.log.other_key.take()
                        && !rules.excludes(&other)
                        && keys.insert(other.clone())
                    {
                        order.push_back(other);
                    }
                    if rule
                        && (matches!(work.plan, Plan::Pull | Plan::Conflict)
                            || self.tracks[key].applying.is_some())
                    {
                        let depth = *depths.get(key).ok_or(BAD)?;
                        if rule_depth.is_none() {
                            rule_depth = Some(depth);
                            works.clear();
                        }
                        if rule_depth == Some(depth) {
                            works.push(work);
                        }
                    } else if rule_depth.is_none() {
                        works.push(work);
                    }
                }
                Err(e) if rule => return Err(e),
                Err(e @ (history::WAIT | history::UNCERTAIN | history::RETRY)) => {
                    failure.get_or_insert((key.clone(), e));
                }
                Err(e) => return Err(e),
            }
        }
        if rule_depth.is_some() && rename::unchanged_rules(self, &works) {
            moved_rules.append(&mut works);
            rule_depth = None;
        }
        let rescan_rules = !moved_rules.is_empty();
        works.append(&mut moved_rules);
        if indexing {
            if let Some((k, e)) = failure {
                *current = Some(k);
                return Err(e);
            }
            history::ready(op, self).await?;
        }
        if rule_depth.is_none()
            && let Some((dir, error)) = rules.deferred.first_key_value()
        {
            *current = Some(format!("{dir}.ignore"));
            return Err(*error);
        }
        if !retire.is_empty() && rule_depth.is_none() {
            // Apply these deletions in a separate pass. Never create a
            // replacement over an unverified local file or a nonempty folder.
            works.retain(|w| retire.contains(&w.key));
            if works.len() != retire.len()
                || works.iter().any(|w| {
                    w.plan != Plan::Pull
                        || !w
                            .log
                            .graph
                            .head
                            .as_ref()
                            .is_some_and(|h| h.step.content.deleted())
                })
            {
                return Err(BAD);
            }
        }
        if partial
            && works.iter().any(|w| {
                w.plan == Plan::Pull
                    && w.log
                        .graph
                        .head
                        .as_ref()
                        .is_some_and(|h| h.step.content.deleted())
            })
        {
            return Err(history::RETRY);
        }
        let renames = self.rename_plan(&tree, &objects, &works, &retire, collision, current)?;
        if rescan_rules && retire.is_empty() {
            // Re-evaluate exclusions at the new prefix before touching new
            // or unmatched children, including previously ignored files.
            works.retain(|w| renames.folder_entries.contains(&w.key) || local::rule_file(&w.key));
        }
        if !partial {
            *current = None;
            self.review_deletes(&works, &files, &objects, &renames.paired, changed)?
        }
        #[cfg(windows)]
        self.apply_folders(&renames, &works, &dir)?;
        // A destination must be durable before source deletion, children before parents.
        let deleting = |w: &Work| match w.plan {
            Plan::Push => self.tracks[&w.key]
                .tip()
                .is_some_and(|s| s.content.deleted()),
            Plan::Pull => w
                .log
                .graph
                .head
                .as_ref()
                .is_some_and(|h| h.step.content.deleted()),
            _ => false,
        };
        works.sort_by(|a, b| {
            deleting(a).cmp(&deleting(b)).then_with(|| {
                if deleting(a) {
                    b.key.cmp(&a.key)
                } else {
                    (!local::rule_file(&a.key), a.plan == Plan::Conflict)
                        .cmp(&(!local::rule_file(&b.key), b.plan == Plan::Conflict))
                        .then_with(|| a.key.cmp(&b.key))
                }
            })
        });
        let split = works.iter().position(deleting).unwrap_or(works.len());
        for w in &works {
            let size = objects.get(&w.key).map_or_else(
                || self.tracks[&w.key].tip().map_or(0, |s| s.content.size()),
                |o| o.version.1,
            );
            self.pending.insert(w.key.clone(), (size, Status::Pending));
        }
        if !partial {
            *control.rows.lock().unwrap() = Some(
                works
                    .iter()
                    .map(|w| SyncFile {
                        path: w.key.clone(),
                        size: self.pending[&w.key].0,
                        status: Status::Pending,
                    })
                    .collect(),
            )
        }
        let paths = SyncPaths {
            keys,
            rules,
            #[cfg(windows)]
            renames,
        };
        let total = works.len();
        let conflict = works
            .iter()
            .any(|w| w.plan == Plan::Conflict && w.choice.is_none());
        for (n, mut w) in works.into_iter().enumerate() {
            control.reset();
            control.check()?;
            let key = w.key.clone();
            *current = Some(key.clone());
            report(n, total, &key);
            control.check()?;
            if w.plan == Plan::Conflict && w.choice.is_none() {
                self.pending
                    .insert(key.clone(), (self.pending[&key].0, Status::Failed));
                continue;
            }
            if n >= split && (conflict || failure.is_some()) {
                continue;
            }
            let mut t = self.tracks.remove(&key).ok_or(BAD)?;
            let result = self
                .execute(&io, &dir, &mut t, &mut w, &paths, recycle)
                .await;
            if let Some(v) = t.base.as_ref().and_then(|h| h.live()) {
                if self.versions.get(&key) != Some(&v) {
                    self.versions.insert(key.clone(), v);
                    *changed = true;
                }
            } else {
                *changed |= self.versions.remove(&key).is_some()
            }
            self.tracks.insert(key.clone(), t);
            result?;
            self.pending.remove(&key);
        }
        *current = None;
        if let Some((k, e)) = failure {
            *current = Some(k);
            return Err(e);
        }
        if conflict {
            return Err(CONFLICT);
        }
        if rescan_rules || rule_depth.is_some() || !retire.is_empty() {
            return Ok(Pass::Rescan);
        }
        #[cfg(windows)]
        self.publish_directories(&paths.keys, partial);
        #[cfg(target_os = "macos")]
        self.save_exclusions(exclusions)?;
        *changed |= std::mem::take(&mut self.initializing);
        Ok(Pass::Complete)
    }

    async fn execute(
        &mut self,
        io: &Transfer<'_>,
        dir: &Path,
        t: &mut Track,
        w: &mut Work,
        paths: &SyncPaths,
        recycle: &impl Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        #[cfg(target_os = "macos")]
        let path = self.staged(&t.key);
        #[cfg(not(target_os = "macos"))]
        let path = self.local.join(&t.key);
        let object = format!("{}{}", self.prefix, t.key);
        if w.plan == Plan::Idle && t.applying.is_none() {
            #[cfg(windows)]
            if t.key.ends_with('/')
                && t.directory_id.is_none()
                && t.base.as_ref().is_some_and(|h| h.etag.is_some())
            {
                t.directory_id = Some(drive::directory_id(&path)?);
                t.save(dir)?;
            }
            if t.excluded {
                t.excluded = false;
                t.save(dir)?
            }
            if let Some(h) = &t.base
                && h.etag.is_some()
                && !t.key.ends_with('/')
            {
                drive::apply(self, t, h, recycle)?;
            }
            return Ok(());
        }
        let mut copy = None;
        if w.choice == Some(Choice::Both) {
            copy = Some(
                self.save_conflict_copy(io, dir, t, &paths.keys, &paths.rules)
                    .await?,
            )
        }
        let h = if matches!(w.plan, Plan::Pull | Plan::Idle) {
            let h = w.log.graph.head.clone().ok_or(BAD)?;
            let stat = io.op.object(&w.log.path).await?.ok_or(BAD)?;
            if Some(stat.version.0) != t.seen_tag || stat.version.1 != t.seen.len() as u64 {
                return Err(history::RETRY);
            }
            if !h.matches(io.op.object(&object).await?.as_ref()) {
                return Err(history::RETRY);
            }
            h
        } else {
            let local = t.tip().ok_or(BAD)?.clone();
            if local.content.deleted() {
                if local::exists_key(&path, &t.key)? {
                    return Err(DRIVE_BUSY);
                }
            } else if !t.key.ends_with('/')
                && !(cfg!(target_os = "macos") && local.renamed_from.is_some())
                && drive::capture(&path, t, self.repo, &self.control)? != local.content
            {
                return Err(DRIVE_BUSY);
            }
            let mut steps = Vec::new();
            if let Some(src) = t.pending.first().and_then(|s| s.renamed_from.as_ref()) {
                let source = self.tracks.get(&src.key).ok_or(BAD)?;
                if source.excluded
                    || !source.tip().is_some_and(|s| s.content.deleted())
                    || source.base.as_ref().and_then(|h| h.etag.as_deref()) != Some(&src.etag)
                {
                    return Err(history::RETRY);
                }
                steps = w.log.inherit(source, src.rev)?;
            }
            steps.extend(
                t.pending
                    .iter()
                    .filter(|s| !w.log.graph.nodes.contains_key(&s.rev))
                    .cloned(),
            );
            if w.plan != Plan::Push {
                let remote = &w.log.graph.head.as_ref().ok_or(BAD)?.step;
                let content = if w.choice == Some(Choice::Local) {
                    local.content
                } else {
                    remote.content.clone()
                };
                steps.push(Step::new(
                    content,
                    vec![remote.rev, local.rev],
                    self.drive_id,
                ))
            }
            let intent = Intent {
                op: Uuid::new_v4(),
                device: self.drive_id,
                base: w.log.graph.rev(),
                before: w.log.graph.tag(),
                steps,
                copy,
            };
            history::publish(io, &object, &path, dir, t, &mut w.log, intent).await?
        };
        let own = t.tip().is_some_and(|s| s.content == h.step.content);
        #[cfg(target_os = "macos")]
        {
            if local::rule_file(&t.key)
                && let Some(src) = &w.incoming
            {
                t.rule_text = self.tracks[src].rule_text.clone();
            }
            t.cache_rule(io, &object, &h).await?;
        }
        if t.applying.as_ref() != Some(&h) {
            t.applying = Some(h.clone());
            t.save(dir)?;
        }
        #[cfg(windows)]
        if let Some(src) = paths.renames.peers.get(&t.key) {
            drive::move_peer(
                self,
                src,
                &t.key,
                &h,
                paths.renames.folder_entries.contains(&t.key),
            )?;
        }
        let applied = drive::apply(self, t, &h, recycle);
        if applied.is_ok() || (own && w.plan == Plan::Push) {
            #[cfg(windows)]
            if t.key.ends_with('/') {
                t.directory_id = if h.step.content.deleted() {
                    None
                } else {
                    Some(drive::directory_id(&path)?)
                };
            }
            t.accept(h);
            t.save(dir)?;
        }
        applied
    }
}

fn local_entries(tree: &local::Tree, objects: &Objects) -> BTreeSet<String> {
    let mut files = tree.files.clone();
    // Only empty leaf directories need S3 markers. Preserve explicit markers
    // even if they now contain files. Never remove a populated directory.
    // A remote child makes an implicit directory, even without a marker.
    files.extend(
        tree.empty
            .iter()
            .filter(|d| {
                !objects
                    .range((*d).clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(*d))
            })
            .cloned(),
    );
    files.extend(
        tree.dirs
            .iter()
            .filter(|d| objects.contains_key(*d))
            .cloned(),
    );
    files
}

// File/parent collisions and case aliases can materialize as the same NTFS
// entry. Do not publish the first file before validating the final one.
fn path_collision(
    tree: &local::Tree,
    objects: &Objects,
    retire: &BTreeSet<String>,
) -> Option<(String, SyncError)> {
    let mut names = BTreeMap::new();
    for key in tree
        .dirs
        .iter()
        .chain(&tree.files)
        .filter(|k| !retire.contains(*k))
        .chain(objects.keys())
    {
        let path = key.trim_end_matches('/');
        for end in path
            .match_indices('/')
            .map(|(i, _)| i)
            .chain(std::iter::once(path.len()))
        {
            let name = &path[..end];
            let kind = (name, end != path.len() || key.ends_with('/'));
            if kind.1 && local::rule_file(name) {
                return Some((name.to_owned(), ".ignore 必须是文件，不能是目录".into()));
            }
            let folded = local::fold(name);
            if let Some(seen) = names.insert(folded, kind)
                && seen != kind
            {
                let reason = if seen.1 != kind.1 {
                    "同一路径同时用作文件和目录，请将其中一项改名后重试"
                } else {
                    "路径大小写或 Unicode 表示不一致，请统一两端的文件和目录名称后重试"
                };
                return Some((name.to_owned(), reason.into()));
            }
        }
    }
    None
}

#[test]
fn namespace_preflight_checks_ancestors_aliases_and_implicit_directories() {
    let mut tree = local::Tree::default();
    tree.files.insert("work/É.txt".into());
    for peer in [
        "WORK/other",
        "work/é.TXT",
        "work/e\u{301}.txt",
        "work/É.txt/child",
        "work",
    ] {
        let objects = Objects::from([(
            peer.into(),
            remote::Object {
                version: ("tag".into(), 1),
            },
        )]);
        assert!(
            path_collision(&tree, &objects, &BTreeSet::new()).is_some(),
            "{peer}"
        );
    }
    let identical = Objects::from([(
        "work/É.txt".into(),
        remote::Object {
            version: ("v".into(), 1),
        },
    )]);
    assert!(path_collision(&tree, &identical, &BTreeSet::new()).is_none());
}
