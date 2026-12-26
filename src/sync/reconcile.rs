//! Reconcile observed local edits with committed cloud tips. Absence alone
//! never authorizes removing a remote or local file.
use super::*;
use history::{BAD, Conflict, Content, Decision, Intent, Log, Plan, Step, Track};
use remote::Objects;

pub(super) type DeletePlan = Vec<(String, Origin, String)>;

type Issue = (String, String, Vec<(Choice, &'static str)>);
struct Work {
    key: String,
    log: Log,
    plan: Plan,
    choice: Option<Choice>,
}

impl Binding {
    pub(super) fn review_message(&self) -> Option<String> {
        self.deletion_list()
            .map(|_| SyncError::ConfirmDeletes.to_string())
    }
    pub fn deletion_list(&self) -> Option<&[(String, Origin, String)]> {
        (!self.delete_review.is_empty()).then_some(&self.delete_review)
    }
    pub fn approve_deletes(&mut self) -> bool {
        if self.progress.is_some() || self.delete_review.is_empty() {
            return false;
        }
        self.approved = Some(self.delete_review.clone());
        true
    }
    pub fn issues(&self) -> Vec<Issue> {
        let describe = |s: &Step| {
            let label = match &s.content {
                Content::File { sha256, size } => {
                    format!("{size} B · {}", sha256.get(..12).unwrap_or("?"))
                }
                Content::Deleted => "已删除".into(),
                Content::Dir => "目录".into(),
            };
            format!("{label} · {} · {}", &s.device.to_string()[..8], s.at)
        };
        self.tracks
            .values()
            .filter_map(|t| {
                if let Some(i) = &t.blocked {
                    return Some((
                        t.key.clone(),
                        format!(
                            "设备 {} 写入未结束 · {}",
                            i.device,
                            describe(i.steps.last()?)
                        ),
                        vec![(Choice::Recover, "核对并恢复")],
                    ));
                }
                let c = t.conflict.as_ref()?;
                let ancestor = t.base.as_ref().map_or_else(
                    || "无共同版本".to_string(),
                    |h| format!("共同版本 {}", &h.step.rev.to_string()[..8]),
                );
                let mut options = Vec::new();
                if !c.local.content.deleted()
                    && !c.remote.content.deleted()
                    && !t.key.ends_with('/')
                {
                    options.push((Choice::Both, "全部保留"))
                }
                options.push((
                    Choice::Local,
                    if c.local.content.deleted() {
                        "确认删除云端"
                    } else {
                        "保留本地"
                    },
                ));
                options.push((
                    Choice::Cloud,
                    if c.remote.content.deleted() {
                        "确认删除本地"
                    } else {
                        "保留云端"
                    },
                ));
                if matches!(c.remote.content, Content::File { .. }) {
                    options.push((Choice::Download, "另存云端文件"))
                }
                Some((
                    t.key.clone(),
                    format!(
                        "{ancestor}\n本地（尚未上传） {}\n云端 {}",
                        describe(&c.local),
                        describe(&c.remote)
                    ),
                    options,
                ))
            })
            .collect()
    }
    pub(crate) fn resolution(&self, key: &str, choice: Choice) -> Option<Decision> {
        if self.progress.is_some() {
            return None;
        }
        let t = self.tracks.get(key)?;
        let (local, remote) = match (&t.conflict, &t.blocked, choice) {
            (_, Some(i), Choice::Recover) => (i.op, i.op),
            (Some(c), None, _)
                if matches!(choice, Choice::Local | Choice::Cloud | Choice::Both) =>
            {
                (c.local.rev, c.remote.rev)
            }
            _ => return None,
        };
        Some(Decision {
            key: key.into(),
            local,
            remote,
            choice,
        })
    }
    pub(crate) fn choose(&mut self, d: Decision) -> bool {
        if self.resolution(&d.key, d.choice).as_ref() != Some(&d) {
            return false;
        }
        self.decision = Some(d);
        true
    }

    // No cloud calls before capturing the actual work-tree base.
    pub(super) fn capture_tree(
        &mut self,
        scope: Option<BTreeSet<String>>,
        current: &mut Option<String>,
    ) -> Result<local::Tree> {
        if self.local.canonicalize().map_err(|_| LOCAL)? != self.local
            || !self.prefix.strip_suffix('/').is_some_and(valid_component)
        {
            return Err(UNSAFE);
        }
        let dir = self.history_dir()?;
        let rules = local::Rules::parse(&self.excludes)?;
        let partial = scope.is_some();
        let tree = if let Some(files) = scope {
            local::Tree {
                files,
                ..Default::default()
            }
        } else {
            local::walk(&self.local, drive::placeholder, &rules, &self.control)?
        };
        let mut keys = tree.files.clone();
        if !partial {
            keys.extend(self.tracks.keys().cloned());
            keys.extend(tree.empty.iter().cloned());
        }
        for key in keys {
            self.control.check()?;
            *current = Some(key.clone());
            let t = self
                .tracks
                .entry(key.clone())
                .or_insert_with(|| Track::new(&key));
            if rules.excludes(&key) {
                if !t.excluded {
                    t.excluded = true;
                    t.save(&dir)?
                }
                continue;
            }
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
                        t.accept(h);
                        t.save(&dir)?;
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
            } else if t.observe(content, self.drive_id) {
                t.save(&dir)?
            }
        }
        *current = None;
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
        // Clean paths need neither a log GET nor a replay of their graph.
        // A cached but unapplied cloud observation is not an accepted base.
        if let (Some(base), Some(stat)) = (&t.base, stat)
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
                },
                plan: Plan::Idle,
                choice: None,
            });
        }
        let old_tag = t.seen_tag.clone();
        let mut log = history::read_log(io.op, &self.prefix, repo, t, stat).await?;
        let decision = self.decision.as_ref().filter(|d| d.key == key);
        let manual = decision.is_some_and(|d| {
            d.choice == Choice::Recover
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
        if matches!(plan, Plan::Pull | Plan::Idle) {
            // A pull only needs its head, not a second copy of every ancestor.
            log.graph = history::Graph {
                head: log.graph.head.take(),
                ..Default::default()
            };
        }
        let mut choice = None;
        if plan == Plan::Conflict {
            let local = t.tip().ok_or(BAD)?.clone();
            let remote = log.graph.head.as_ref().ok_or(BAD)?.step.clone();
            if t.conflict
                .as_ref()
                .is_none_or(|c| c.local != local || c.remote != remote)
            {
                t.conflict = Some(Conflict {
                    local: local.clone(),
                    remote: remote.clone(),
                    copy: None,
                });
                t.save(dir)?;
            }
            choice = decision
                .filter(|d| d.local == local.rev && d.remote == remote.rev)
                .map(|d| d.choice);
        } else if t.conflict.take().is_some() {
            t.save(dir)?
        }
        Ok(Work {
            key,
            log,
            plan,
            choice,
        })
    }

    fn review(
        &mut self,
        works: &[Work],
        files: &BTreeSet<String>,
        objects: &Objects,
        changed: &mut bool,
    ) -> Result<()> {
        let mut deletes = vec![];
        let mut excluded = false;
        for w in works {
            let t = &self.tracks[&w.key];
            let local = t.tip();
            let remote = w.log.graph.head.as_ref().map(|h| &h.step);
            let side = match (w.plan, local, remote) {
                (Plan::Push, Some(l), Some(r)) if l.content.deleted() && !r.content.deleted() => {
                    Origin::Cloud
                }
                (Plan::Pull, Some(l), Some(r)) if !l.content.deleted() && r.content.deleted() => {
                    Origin::Local
                }
                _ => continue,
            };
            excluded |= t.excluded;
            deletes.push((
                w.key.clone(),
                side,
                format!("{}:{}", local.unwrap().rev, remote.unwrap().rev),
            ));
        }
        let n = deletes.len();
        let clear = files.is_empty()
            || objects.is_empty()
            || (deletes.iter().any(|(k, _, _)| !k.ends_with('/'))
                && (files.iter().all(|k| k.ends_with('/'))
                    || objects.keys().all(|k| k.ends_with('/'))));
        let review = self.approved.as_ref().map_or(
            excluded
                || !self.delete_review.is_empty()
                || clear
                || n >= 10
                || (n >= 3 && 10 * n >= self.versions.len() * 3),
            |old| old != &deletes,
        );
        if n != 0 && review {
            if self.delete_review != deletes {
                self.delete_review = deletes;
                *changed = true
            }
            return Err(SyncError::ConfirmDeletes);
        }
        if !self.delete_review.is_empty() {
            self.delete_review.clear();
            *changed = true
        }
        Ok(())
    }

    pub(super) async fn transfer(
        &mut self,
        op: &Session,
        tree: local::Tree,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
        report: &mut impl FnMut(usize, usize, &str),
        changed: &mut bool,
    ) -> Result<()> {
        let control = self.control.clone();
        let partial = control.is_partial();
        let dir = self.history_dir()?;
        let cache = self.local.join(snapshot::DIR);
        let io = Transfer {
            op,
            cache: &cache,
            control: &control,
        };
        let rules = local::Rules::parse(&self.excludes)?;
        let (mut objects, logs) = if partial {
            let mut objects = Objects::new();
            let mut logs = Objects::new();
            for k in &tree.files {
                let p = history::journal_key(&self.prefix, k);
                if let Some(o) = op.object(&p).await? {
                    logs.insert(p, o);
                }
                if let Some(o) = op.object(&format!("{}{k}", self.prefix)).await? {
                    objects.insert(k.clone(), o);
                }
            }
            (objects, logs)
        } else {
            // Initial indexing is repo-wide, even if this device excludes paths.
            // Excluded entries are never materialized on disk.
            let all = local::Rules::parse("")?;
            op.inventory(
                &self.prefix,
                if self.initializing_from_cloud() {
                    &all
                } else {
                    &rules
                },
                &control,
            )
            .await?
        };
        if let Some((k, e)) = path_collision(&tree, &objects) {
            *current = Some(k);
            return Err(e);
        }
        let indexing = history::project(op, self, !logs.is_empty()).await?;
        let repo = self.repo.ok_or(BAD)?;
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
        let files = local_entries(tree, &objects);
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
        let mut log_keys = BTreeSet::new();
        for key in &keys {
            control.check()?;
            *current = Some(key.clone());
            let p = history::journal_key(&self.prefix, key);
            if !log_keys.insert(p.clone()) {
                return Err(UNSAFE);
            }
            let mut t = self.tracks.remove(key).unwrap_or_else(|| Track::new(key));
            let result = self
                .check_path(&io, &dir, &mut t, objects.get(key), logs.get(&p), indexing)
                .await;
            self.tracks.insert(key.clone(), t);
            match result {
                Ok(work) => works.push(work),
                Err(e @ (history::WAIT | history::UNCERTAIN | history::RETRY)) => {
                    failure.get_or_insert((key.clone(), e));
                }
                Err(e) => return Err(e),
            }
        }
        if indexing {
            if let Some((k, e)) = failure {
                *current = Some(k);
                return Err(e);
            }
            history::ready(op, self).await?;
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
        if !partial {
            self.review(&works, &files, &objects, changed)?
        }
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
                    (a.plan == Plan::Conflict)
                        .cmp(&(b.plan == Plan::Conflict))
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
                .execute(&io, &dir, &mut t, &mut w, &keys, recycle)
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
        self.publish_directories(&keys, partial);
        *changed |= std::mem::take(&mut self.initializing);
        Ok(())
    }

    async fn save_copy(
        &mut self,
        io: &Transfer<'_>,
        dir: &Path,
        t: &mut Track,
        keys: &BTreeSet<String>,
    ) -> Result<String> {
        let path = self.local.join(&t.key);
        let conflict = t.conflict.as_mut().ok_or(BAD)?;
        let digest = conflict.local.content.clone();
        let name = match &conflict.copy {
            Some(name) => name.clone(),
            None => {
                let name = drive::conflict_name(&t.key, std::time::SystemTime::now(), |name| {
                    Ok(keys.iter().any(|k| {
                        k.eq_ignore_ascii_case(name)
                            || k.to_lowercase()
                                .starts_with(&format!("{name}/").to_lowercase())
                    }) || self.local.join(name).try_exists().map_err(|_| LOCAL)?)
                })?;
                if local::Rules::parse(&self.excludes)?.excludes(&name) {
                    return Err("冲突副本会被排除，请先调整排除规则".into());
                }
                conflict.copy = Some(name.clone());
                t.save(dir)?;
                name
            }
        };
        if !name.split('/').all(valid_component)
            || snapshot::reserved(&name)
            || Path::new(&name).parent() != Path::new(&t.key).parent()
        {
            return Err(UNSAFE);
        }
        let dest = self.local.join(&name);
        // Materialize the approved copy first. A crash while uploading it must
        // never turn a missing, not-yet-created local path into a deletion.
        if !dest.try_exists().map_err(|_| LOCAL)? {
            let mut staged = tempfile::NamedTempFile::new_in(self.local.parent().ok_or(UNSAFE)?)
                .map_err(|_| LOCAL)?;
            let mut source = fs::File::open(&path).map_err(|_| DRIVE_BUSY)?;
            std::io::copy(&mut source, &mut staged).map_err(|_| LOCAL)?;
            staged.as_file().sync_all().map_err(|_| LOCAL)?;
            if self.control.digest(staged.path())? != digest.digest() {
                return Err(DRIVE_BUSY);
            }
            staged.persist_noclobber(&dest).map_err(|_| RETRY_COPY)?;
        }
        let full = format!("{}{name}", self.prefix);
        let mut copy = self
            .tracks
            .remove(&name)
            .unwrap_or_else(|| Track::new(&name));
        let result = async {
            let stat = io
                .op
                .object(&history::journal_key(&self.prefix, &name))
                .await?;
            let mut log = history::read_log(
                io.op,
                &self.prefix,
                self.repo.ok_or(BAD)?,
                &mut copy,
                stat.as_ref(),
            )
            .await?;
            history::recover(io, &full, dir, &mut copy, &mut log, self.drive_id, false).await?;
            if drive::capture(&dest, &mut copy, self.repo, &self.control)? != digest {
                return Err(RETRY_COPY);
            }
            let h = if let Some(h) = log.graph.head.clone() {
                if h.step.content != digest || !h.matches(io.op.object(&full).await?.as_ref()) {
                    return Err(RETRY_COPY);
                }
                h
            } else {
                if io.op.object(&full).await?.is_some() {
                    return Err(RETRY_COPY);
                }
                copy.observe(digest, self.drive_id);
                let intent = Intent {
                    op: Uuid::new_v4(),
                    device: self.drive_id,
                    base: None,
                    before: None,
                    steps: copy.pending.clone(),
                    copy: None,
                };
                history::publish(io, &full, &dest, dir, &mut copy, &mut log, intent).await?
            };
            copy.applying = Some(h.clone());
            copy.save(dir)?;
            drive::apply(self, &copy, &h, &|_| Err(RECYCLE))?;
            self.versions.insert(name.clone(), h.live().ok_or(BAD)?);
            copy.accept(h);
            copy.save(dir)?;
            Ok(name.clone())
        }
        .await;
        self.tracks.insert(name, copy);
        result
    }

    async fn execute(
        &mut self,
        io: &Transfer<'_>,
        dir: &Path,
        t: &mut Track,
        w: &mut Work,
        keys: &BTreeSet<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        let path = self.local.join(&t.key);
        let object = format!("{}{}", self.prefix, t.key);
        if w.plan == Plan::Idle && t.applying.is_none() {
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
            copy = Some(self.save_copy(io, dir, t, keys).await?)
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
                if path.try_exists().map_err(|_| LOCAL)? {
                    return Err(DRIVE_BUSY);
                }
            } else if !t.key.ends_with('/')
                && drive::capture(&path, t, self.repo, &self.control)? != local.content
            {
                return Err(DRIVE_BUSY);
            }
            let mut steps: Vec<_> = t
                .pending
                .iter()
                .filter(|s| !w.log.graph.nodes.contains_key(&s.rev))
                .cloned()
                .collect();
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
        t.applying = Some(h.clone());
        t.save(dir)?;
        let applied = drive::apply(self, t, &h, recycle);
        if applied.is_ok() || (own && w.plan == Plan::Push) {
            t.accept(h);
            t.save(dir)?;
        }
        applied
    }
}
const RETRY_COPY: SyncError = SyncError::Message("冲突副本路径已变化，已保留原文件，请核对副本");

fn local_entries(tree: local::Tree, objects: &Objects) -> BTreeSet<String> {
    let mut files = tree.files;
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
fn path_collision(tree: &local::Tree, objects: &Objects) -> Option<(String, SyncError)> {
    let mut names = BTreeMap::new();
    for key in tree.dirs.iter().chain(&tree.files).chain(objects.keys()) {
        let path = key.trim_end_matches('/');
        for end in path
            .match_indices('/')
            .map(|(i, _)| i)
            .chain(std::iter::once(path.len()))
        {
            let name = &path[..end];
            let kind = (name, end != path.len() || key.ends_with('/'));
            if let Some(seen) = names.insert(name.to_lowercase(), kind)
                && seen != kind
            {
                let reason = if seen.1 != kind.1 {
                    "同一路径同时用作文件和目录，请将其中一项改名后重试"
                } else {
                    "路径大小写不一致，请统一两端的文件和目录名称后重试"
                };
                return Some((name.to_owned(), reason.into()));
            }
        }
    }
    None
}
