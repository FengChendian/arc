//! Validate the whole namespace and deletion plan before writing either side.
use super::*;
use remote::Objects;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Decision {
    Conflict {
        key: String,
        local: Option<String>,
        cloud: Option<(String, u64)>,
        choice: Option<Origin>,
    },
    Deletes(Vec<(String, Origin, String)>),
}

impl Binding {
    pub fn conflict(&self) -> Option<(&str, bool, bool)> {
        match &self.decision {
            Some(Decision::Conflict {
                key, local, cloud, ..
            }) => Some((
                key,
                local.is_some() && self.initial != Some(Origin::Cloud),
                cloud.is_some() && self.initial != Some(Origin::Local),
            )),
            _ => None,
        }
    }
    pub fn deletion_list(&self) -> Option<&[(String, Origin, String)]> {
        match &self.decision {
            Some(Decision::Deletes(items)) => Some(items),
            _ => None,
        }
    }
    pub fn approve(&mut self, choice: Option<Origin>) -> bool {
        if self.progress.is_some() || (self.initial.is_some() && choice != self.initial) {
            return false;
        }
        let Some(mut decision) = self.decision.clone() else {
            return false;
        };
        match &mut decision {
            Decision::Deletes(_) if choice.is_none() => {}
            Decision::Conflict {
                choice: c,
                local,
                cloud,
                ..
            } if matches!(choice,Some(Origin::Local) if local.is_some())
                || matches!(choice,Some(Origin::Cloud) if cloud.is_some()) =>
            {
                *c = choice
            }
            _ => return false,
        }
        self.approved = Some(decision);
        true
    }

    fn plan_deletes(
        &self,
        keys: &BTreeSet<String>,
        files: &BTreeSet<String>,
        objects: &Objects,
    ) -> (BTreeSet<String>, Option<Decision>) {
        let mut plan = Vec::new();
        if self.initial.is_none() {
            for k in keys {
                if matches!(&self.approved,Some(Decision::Conflict{key,..}) if key==k) {
                    continue;
                }
                let Some(v) = self.versions.get(k) else {
                    continue;
                };
                if !files.contains(k) {
                    if let Some((tag, _)) = objects.get(k) {
                        plan.push((k.clone(), Origin::Cloud, tag.clone()));
                    }
                } else if !objects.contains_key(k) {
                    plan.push((k.clone(), Origin::Local, v.etag.clone()));
                }
            }
        }
        let keys = plan.iter().map(|(k, _, _)| k.clone()).collect();
        let review = match &self.approved {
            Some(Decision::Deletes(old)) => !plan.is_empty() && old != &plan,
            _ => {
                plan.len() >= 10 || (plan.len() >= 3 && plan.len() * 10 >= self.versions.len() * 3)
            }
        };
        (keys, review.then_some(Decision::Deletes(plan)))
    }

    async fn resolve(
        &self,
        io: &Transfer<'_>,
        key: &str,
        exists: bool,
        cloud: Option<&(String, u64)>,
    ) -> Result<Option<(Version, Result<()>)>> {
        let Some(Decision::Conflict {
            key: reviewed,
            local,
            cloud: remote_version,
            choice: Some(side),
        }) = &self.approved
        else {
            return Ok(None);
        };
        if key != reviewed {
            return Ok(None);
        }
        let path = self.local.join(key);
        let object = format!("{}{key}", self.prefix);
        let digest = exists.then(|| self.control.digest(&path)).transpose()?;
        if digest != *local || cloud != remote_version.as_ref() {
            return Err("冲突文件已再次变化，请重新检查".into());
        }
        let v = match side {
            Origin::Local => {
                io.upload(
                    &object,
                    &path,
                    cloud.map(|v| v.0.as_str()),
                    local.as_deref(),
                )
                .await?
            }
            Origin::Cloud => {
                let (tag, size) = cloud.ok_or(CONFLICT)?;
                io.download(&object, &path, local.clone(), tag, *size)
                    .await?
            }
        };
        #[cfg(windows)]
        if self.is_drive() {
            let checked = drive::mark_resolved(&path, key, &v);
            return Ok(Some((v, checked)));
        }
        let checked = verify_upload(&path, &v.digest);
        Ok(Some((v, checked)))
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
        } else if self.is_drive() {
            #[cfg(windows)]
            drive::remove_clean(&path, key, &old.etag, recycle)?;
        } else {
            if self.control.digest(&path)? != old.digest {
                return Err(CONFLICT);
            }
            self.control.check()?;
            recycle(&path)?;
        }
        Ok(())
    }

    pub(super) async fn transfer(
        &mut self,
        op: &Session,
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
        let tree = local::walk(
            &self.local,
            |_path| {
                #[cfg(windows)]
                if self.is_drive() {
                    return drive::placeholder(_path);
                }
                Ok(false)
            },
            &rules,
            &control,
        )?;
        let objects = op.objects(&self.prefix, &rules, &control).await?;
        if let Some((path, error)) = path_collision(&tree, &objects) {
            *current = Some(path);
            return Err(error);
        }
        let files = local_entries(tree, &objects);
        let keys: BTreeSet<String> = files.iter().chain(objects.keys()).cloned().collect();
        for k in &keys {
            let size = objects
                .get(k)
                .map(|v| v.1)
                .or_else(|| self.versions.get(k).map(|v| v.size))
                .unwrap_or(0);
            self.pending.insert(k.clone(), (size, Status::Pending));
        }
        let (deletes, mut review) = self.plan_deletes(&keys, &files, &objects);
        let count = self.versions.len();
        self.versions.retain(|k, _| keys.contains(k));
        *changed = count != self.versions.len();
        let cache = self.local.join(snapshot::DIR);
        let io = Transfer {
            op,
            control: &control,
            cache: &cache,
        };
        // A rename must commit the new name before the old one is removed.
        let order = keys.difference(&deletes).chain(deletes.iter().rev());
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
        for (n, key) in order.enumerate() {
            control.reset();
            if deletes.contains(key)
                && let Some(decision) = review.take()
            {
                self.decision = Some(decision);
                *current = None;
                return Err(SyncError::ConfirmDeletes);
            }
            *current = Some(key.clone());
            report(n, keys.len(), key);
            control.check()?;
            let exists = files.contains(key);
            let cloud = objects.get(key);
            let path = self.local.join(key);
            let object = format!("{}{key}", self.prefix);
            let old = self.versions.get(key);
            let result = async {
                if let Some(resolved) = self.resolve(&io, key, exists, cloud).await? {
                    return Ok(Some(resolved));
                }
                if deletes.contains(key) {
                    self.delete_item(op, key, cloud, recycle).await?;
                    return Ok(None);
                }
                if key.ends_with('/') {
                    if !exists {
                        if self.initial == Some(Origin::Local) {
                            return Err(CONFLICT);
                        }
                        fs::create_dir_all(&path).map_err(|_| LOCAL)?;
                    } else if cloud.is_none() {
                        if self.initial == Some(Origin::Cloud) {
                            return Err(CONFLICT);
                        }
                        op.create_dir(&object).await.map_err(remote)?;
                    }
                    let tag = cloud.map_or("", |c| c.0.as_str());
                    return Ok(Some((
                        Version {
                            etag: tag.into(),
                            digest: String::new(),
                            size: 0,
                            modified: None,
                        },
                        Ok(()),
                    )));
                }
                #[cfg(windows)]
                if self.is_drive() {
                    return self.drive_file(&io, key, exists, cloud, old).await;
                }
                self.ordinary_file(&io, key, exists, cloud, old).await
            }
            .await;
            match result {
                Ok(Some((version, verified))) => {
                    if self.versions.get(key) != Some(&version) {
                        self.versions.insert(key.clone(), version);
                        *changed = true;
                    }
                    verified?;
                }
                Ok(None) if deletes.contains(key) => {
                    self.versions.remove(key);
                    *changed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    if error == CONFLICT
                        && !key.ends_with('/')
                        && (self.initial.is_none() || (exists && cloud.is_some()))
                    {
                        let local = if exists {
                            Some(self.control.digest(&path)?)
                        } else {
                            None
                        };
                        self.decision = Some(Decision::Conflict {
                            key: key.clone(),
                            local,
                            cloud: cloud.cloned(),
                            choice: None,
                        });
                    }
                    return Err(error);
                }
            }
            self.pending.remove(key);
        }
        *current = None;
        control.check()?;
        *changed |= self.initial.take().is_some();
        Ok(())
    }

    async fn ordinary_file(
        &self,
        io: &Transfer<'_>,
        key: &str,
        exists: bool,
        cloud: Option<&(String, u64)>,
        old: Option<&Version>,
    ) -> Result<Option<(Version, Result<()>)>> {
        let path = self.local.join(key);
        let object = format!("{}{key}", self.prefix);
        let Some((tag, size)) = cloud else {
            if self.initial == Some(Origin::Cloud) {
                return Err(CONFLICT);
            }
            let v = io.upload(&object, &path, None, None).await?;
            let check = verify_upload(&path, &v.digest);
            return Ok(Some((v, check)));
        };
        if !exists {
            if self.initial == Some(Origin::Local) {
                return Err(CONFLICT);
            }
            return Ok(Some((
                io.download(&object, &path, None, tag, *size).await?,
                Ok(()),
            )));
        }
        // A restored mtime is common after a checkout. Hash even on metadata hits.
        let meta = fs::metadata(&path).map_err(|_| LOCAL)?;
        let modified = modified(&meta);
        let digest = self.control.digest(&path)?;
        let local_changed = old.is_none_or(|v| v.digest != digest);
        let remote_changed = old.is_none_or(|v| v.etag != *tag || v.size != *size);
        let version = match (local_changed, remote_changed) {
            (false, false) => Version {
                digest,
                etag: tag.clone(),
                size: *size,
                modified,
            },
            (true, false) if self.initial != Some(Origin::Cloud) => {
                let v = io.upload(&object, &path, Some(tag), Some(&digest)).await?;
                let check = verify_upload(&path, &v.digest);
                return Ok(Some((v, check)));
            }
            (false, true) if self.initial != Some(Origin::Local) => {
                io.download(&object, &path, Some(digest), tag, *size)
                    .await?
            }
            _ => {
                if meta.len() != *size
                    || io.read_object(&object, tag, *size, std::io::sink()).await? != digest
                {
                    return Err(CONFLICT);
                }
                Version {
                    digest,
                    etag: tag.clone(),
                    size: *size,
                    modified,
                }
            }
        };
        Ok(Some((version, Ok(()))))
    }
}
fn verify_upload(path: &Path, digest: &str) -> Result<()> {
    if hash(path).as_deref() == Ok(digest) {
        Ok(())
    } else {
        Err(DRIVE_BUSY)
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
