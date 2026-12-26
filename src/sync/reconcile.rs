//! Validate the whole namespace and deletion plan before writing either side.
use super::*;
use remote::Objects;

pub(super) type DeletePlan = Vec<(String, Origin, String)>;

pub(super) const COPY_NOTICE: &str =
    "检测到冲突，本地修改已另存。请核对后重试，保留的副本会同步到云端";

impl Binding {
    pub(super) fn review_message(&self) -> Option<String> {
        if let Some(copy) = &self.conflict_copy {
            return Some(format!("{COPY_NOTICE} · {copy}"));
        }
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

    fn plan_deletes(
        &self,
        keys: &BTreeSet<String>,
        files: &BTreeSet<String>,
        objects: &Objects,
    ) -> (BTreeSet<String>, Option<DeletePlan>) {
        let mut plan = Vec::new();
        if !self.initializing {
            for k in keys {
                let Some(v) = self.versions.get(k) else {
                    continue;
                };
                if !files.contains(k) {
                    // A local deletion cannot remove a later cloud edit. Restore its placeholder.
                    if let Some((tag, size)) = objects.get(k).map(|o| &o.version)
                        && *tag == v.etag
                        && *size == v.size
                    {
                        plan.push((k.clone(), Origin::Cloud, tag.clone()));
                    }
                } else if !objects.contains_key(k) {
                    plan.push((k.clone(), Origin::Local, v.etag.clone()));
                }
            }
        }
        if plan.is_empty() {
            return (BTreeSet::new(), None);
        }
        let keys = plan.iter().map(|(k, _, _)| k.clone()).collect();
        let emptied = files.is_empty()
            || objects.is_empty()
            || (plan.iter().any(|(k, _, _)| !k.ends_with('/'))
                && (files.iter().all(|k| k.ends_with('/'))
                    || objects.keys().all(|k| k.ends_with('/'))));
        let review = match &self.approved {
            Some(old) => old != &plan,
            _ => {
                !self.delete_review.is_empty()
                    || emptied
                    || plan.len() >= 10
                    || (plan.len() >= 3 && plan.len() * 10 >= self.versions.len() * 3)
            }
        };
        (keys, review.then_some(plan))
    }

    async fn delete_item(
        &self,
        op: &Session,
        key: &str,
        cloud: Option<&(String, u64)>,
        recycle: &impl Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        let old = self.versions.get(key).ok_or(CONFLICT)?;
        let path = self.local.join(key);
        if let Some((tag, size)) = cloud {
            if (tag != &old.etag && !(key.ends_with('/') && old.etag.is_empty()))
                || *size != old.size
                || path.try_exists().map_err(|_| LOCAL)?
            {
                return Err(CONFLICT);
            }
            op.delete_with(&format!("{}{key}", self.prefix))
                .if_match(tag)
                .await
                .map_err(remote)?;
        } else if key.ends_with('/') {
            fs::remove_dir(&path).map_err(|_| CONFLICT)?;
        } else {
            let cache = self.local.join(snapshot::DIR);
            #[cfg(windows)]
            return drive::remove_clean(&cache, &path, key, &old.etag, recycle);
            #[cfg(not(windows))]
            return Err(UNSAFE);
        }
        Ok(())
    }

    pub(super) async fn transfer(
        &mut self,
        op: &Session,
        scope: Option<BTreeSet<String>>,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
        report: &mut impl FnMut(usize, usize, &str),
        changed: &mut bool,
    ) -> Result<()> {
        if self.local.canonicalize().map_err(|_| LOCAL)? != self.local
            || !self.prefix.strip_suffix('/').is_some_and(valid_component)
        {
            return Err(UNSAFE);
        }
        let rules = local::Rules::parse(&self.excludes)?;
        let control = self.control.clone();
        control.check()?;
        let partial = scope.is_some();
        let (tree, objects) = if let Some(files) = scope {
            let mut objects = Objects::new();
            for key in &files {
                control.check()?;
                *current = Some(key.clone());
                if let Some(object) = op.object(&format!("{}{key}", self.prefix)).await? {
                    objects.insert(key.clone(), object);
                }
            }
            (
                local::Tree {
                    files,
                    ..Default::default()
                },
                objects,
            )
        } else {
            let tree = local::walk(
                &self.local,
                #[cfg(windows)]
                drive::placeholder,
                #[cfg(not(windows))]
                |_| Ok(false),
                &rules,
                &control,
            )?;
            let objects = op.objects(&self.prefix, &rules, &control).await?;
            (tree, objects)
        };
        if let Some((path, error)) = path_collision(&tree, &objects) {
            *current = Some(path);
            return Err(error);
        }
        let files = local_entries(tree, &objects);
        let keys: BTreeSet<String> = files.iter().chain(objects.keys()).cloned().collect();
        for k in &keys {
            let size = objects
                .get(k)
                .map(|v| v.version.1)
                .or_else(|| self.versions.get(k).map(|v| v.size))
                .unwrap_or(0);
            self.pending.insert(k.clone(), (size, Status::Pending));
        }
        // Partial batches contain only existing local files. Never infer deletions
        // from absent entries or prune unrelated versions from the journal.
        let (deletes, review) = if partial {
            (BTreeSet::new(), None)
        } else {
            self.plan_deletes(&keys, &files, &objects)
        };
        // Freeze the plan before any ordinary writes can change its denominator.
        if let Some(plan) = review {
            if self.delete_review != plan {
                self.delete_review = plan;
                *changed = true;
            }
            return Err(SyncError::ConfirmDeletes);
        }
        if !partial {
            let count = self.versions.len();
            self.versions.retain(|k, _| keys.contains(k));
            *changed |= count != self.versions.len();
        }
        let cache = self.local.join(snapshot::DIR);
        let io = Transfer {
            op,
            control: &control,
            cache: &cache,
        };
        // A rename must commit the new name before the old one is removed.
        let order = keys.difference(&deletes).chain(deletes.iter().rev());
        if !partial {
            *control.rows.lock().unwrap() = Some(
                order
                    .clone()
                    .map(|key| SyncFile {
                        path: key.clone(),
                        size: self.pending[key].0,
                        status: Status::Pending,
                    })
                    .collect(),
            );
        }
        for (n, key) in order.enumerate() {
            control.reset();
            *current = Some(key.clone());
            report(n, keys.len(), key);
            control.check()?;
            let exists = files.contains(key);
            let remote = objects.get(key);
            let cloud = remote.map(|o| &o.version);
            let path = self.local.join(key);
            let object = format!("{}{key}", self.prefix);
            let old = self.versions.get(key);
            let old_present = old.is_some();
            let result = async {
                if deletes.contains(key) {
                    self.delete_item(op, key, cloud, recycle).await?;
                    return Ok(None);
                }
                if key.ends_with('/') {
                    let mut tag = cloud.map_or_else(String::new, |c| c.0.clone());
                    if !exists {
                        fs::create_dir_all(&path).map_err(|_| LOCAL)?;
                    } else if cloud.is_none() {
                        if self.initializing_from_cloud() {
                            return Err(CONFLICT);
                        }
                        tag = op.create_marker(&object).await?;
                    }
                    return Ok(Some((
                        Version {
                            etag: tag,
                            digest: String::new(),
                            size: 0,
                            modified: None,
                        },
                        Ok(()),
                    )));
                }
                #[cfg(windows)]
                return self.drive_file(&io, key, exists, remote, old).await;
                #[cfg(not(windows))]
                Err(UNSAFE)
            }
            .await;
            match result {
                Ok(Some((version, verified))) => {
                    if self.versions.get(key) != Some(&version) {
                        self.versions.insert(key.clone(), version);
                        *changed = true;
                    }
                    verified?;
                    if !exists && !self.initializing && old_present && !key.ends_with('/') {
                        return Err(
                            "本地删除时云端文件已更新，已保留云端版本并恢复本地占位文件".into()
                        );
                    }
                }
                Ok(None) if deletes.contains(key) => {
                    self.versions.remove(key);
                    *changed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    #[cfg(windows)]
                    if error == CONFLICT
                        && exists
                        && !key.ends_with('/')
                        && (!self.initializing || cloud.is_some())
                    {
                        let copy = self.keep_drive_conflict(&io, key, &objects)?;
                        if let Some(o) = remote {
                            self.versions.insert(key.clone(), o.placeholder());
                        } else {
                            self.versions.remove(key);
                        }
                        *changed = true;
                        self.pending.remove(key);
                        self.conflict_copy = Some(copy.clone());
                        *current = Some(copy);
                        return Err(COPY_NOTICE.into());
                    }
                    return Err(error);
                }
            }
            self.pending.remove(key);
        }
        *current = None;
        control.check()?;
        if !self.delete_review.is_empty() {
            self.delete_review.clear();
            *changed = true;
        }
        #[cfg(windows)]
        self.publish_directories(&keys, partial);
        *changed |= std::mem::take(&mut self.initializing);
        Ok(())
    }
}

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
