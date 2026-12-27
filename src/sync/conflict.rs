//! Keep conflict decisions tied to the observed revisions and preserve both copies on request.
use super::*;
use history::{BAD, Conflict, Content, Decision, Graph, Intent, Plan, Step, Track};

const RETRY_COPY: SyncError = SyncError::Message("冲突副本路径已变化，已保留原文件，请核对副本");
type Issue = (String, String, Vec<(Choice, &'static str)>);

impl Binding {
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
            .filter(|t| !t.excluded || self.pending.contains_key(&t.key))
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

    pub(super) async fn save_conflict_copy(
        &mut self,
        io: &Transfer<'_>,
        dir: &Path,
        t: &mut Track,
        keys: &BTreeSet<String>,
        rules: &local::Rules,
    ) -> Result<String> {
        #[cfg(target_os = "macos")]
        let path = self.staged(&t.key);
        #[cfg(not(target_os = "macos"))]
        let path = self.local.join(&t.key);
        let conflict = t.conflict.as_mut().ok_or(BAD)?;
        let digest = conflict.local.content.clone();
        let name = match &conflict.copy {
            Some(name) => name.clone(),
            None => drive::conflict_name(&t.key, std::time::SystemTime::now(), |name| {
                let name_folded = local::fold(name);
                let prefix = format!("{name_folded}/");
                Ok(keys.iter().any(|k| {
                    let key = local::fold(k);
                    key == name_folded || key.starts_with(&prefix)
                }) || self.local.join(name).try_exists().map_err(|_| LOCAL)?)
            })?,
        };
        if rules.excludes(&name) {
            return Err("冲突副本会被排除，请先调整 .ignore".into());
        }
        if conflict.copy.is_none() {
            conflict.copy = Some(name.clone());
            t.save(dir)?;
        }
        if !name.split('/').all(valid_component)
            || snapshot::reserved(&name)
            || Path::new(&name).parent() != Path::new(&t.key).parent()
        {
            return Err(UNSAFE);
        }
        #[cfg(target_os = "macos")]
        let dest = self.staged(&name);
        #[cfg(not(target_os = "macos"))]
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
}

impl Track {
    pub(super) fn update_conflict(
        &mut self,
        dir: &Path,
        plan: Plan,
        graph: &Graph,
        decision: Option<&Decision>,
    ) -> Result<Option<Choice>> {
        if plan != Plan::Conflict {
            if self.conflict.take().is_some() {
                self.save(dir)?;
            }
            return Ok(None);
        }

        let local = self.tip().ok_or(BAD)?;
        let remote = &graph.head.as_ref().ok_or(BAD)?.step;
        let choice = decision
            .filter(|d| d.key == self.key && d.local == local.rev && d.remote == remote.rev)
            .map(|d| d.choice);
        if self
            .conflict
            .as_ref()
            .is_none_or(|c| &c.local != local || &c.remote != remote)
        {
            self.conflict = Some(Conflict {
                local: local.clone(),
                remote: remote.clone(),
                copy: None,
            });
            self.save(dir)?;
        }
        Ok(choice)
    }
}
