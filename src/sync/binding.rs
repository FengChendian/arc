use super::*;
fn same_endpoint(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) drive_id: Option<Uuid>,
    #[cfg(windows)]
    #[serde(skip)]
    pub(super) connection: Option<std::sync::Arc<drive::Connection>>,
    pub storage_id: Uuid,
    pub prefix: String,
    pub local: PathBuf,
    pub initial: Option<Origin>,
    #[serde(flatten)]
    pub schedule: SyncSchedule,
    #[serde(skip)]
    pub settings_error: Option<&'static str>,
    #[serde(skip)]
    pub(super) versions: BTreeMap<String, Version>,
    #[serde(default, rename = "versions", skip_serializing_if = "Option::is_none")]
    pub(super) legacy: Option<BTreeMap<String, Version>>,
    #[serde(skip)]
    pub progress: Option<SyncProgress>,
    #[serde(skip)]
    pub(super) last_attempt: Option<Instant>,
    #[serde(skip)]
    pub(super) retryable: bool,
    #[serde(skip)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excludes: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(skip)]
    pub(super) failures: u32,
    #[serde(skip)]
    pub(super) control: std::sync::Arc<job::Control>,
    #[serde(skip)]
    pub(super) pending: BTreeMap<String, (u64, Status)>,
    #[serde(skip)]
    pub(super) decision: Option<reconcile::Decision>,
    #[serde(skip)]
    pub(super) approved: Option<reconcile::Decision>,
    #[serde(skip)]
    pub(super) delete_review: reconcile::DeletePlan,
    #[serde(skip)]
    pub(super) detach_lock: Option<std::sync::Arc<fs::File>>,
    #[serde(skip)]
    pub(super) detach: bool,
}

impl Workspace {
    pub fn validate_storage_change(
        &self,
        old: &Storage,
        replacement: Option<&Storage>,
    ) -> std::result::Result<(), &'static str> {
        if self.bindings().any(|(_, b)| Some(b.storage_id) == old.id())
            && replacement.is_none_or(|s| {
                s.bucket != old.bucket
                    || !same_endpoint(&s.endpoint, &old.endpoint)
                    || s.region != old.region
            })
        {
            return Err("该存储已关联项目或库，不能移除或更改服务地址、区域和 Bucket");
        }
        Ok(())
    }

    pub fn validate_directory(
        &self,
        storage: &Storage,
        directory: &str,
    ) -> std::result::Result<(), &'static str> {
        for (_, binding) in self.bindings() {
            if binding.prefix.strip_suffix('/') == Some(directory)
                && self.profile(binding.storage_id).is_some_and(|s| {
                    same_endpoint(&s.endpoint, &storage.endpoint) && s.bucket == storage.bucket
                })
            {
                return Err("该云端目录已关联其他项目或库");
            }
        }
        Ok(())
    }
}

impl Binding {
    #[cfg(test)]
    pub fn prepare(
        storage: &Storage,
        origin: Origin,
        directory: &str,
        local: &Path,
        reserved: &[PathBuf],
    ) -> Result<Self> {
        Self::prepare_filtered(storage, origin, directory, local, reserved, String::new())
    }
    pub fn prepare_filtered(
        storage: &Storage,
        origin: Origin,
        directory: &str,
        local: &Path,
        reserved: &[PathBuf],
        excludes: String,
    ) -> Result<Self> {
        let rules = local::Rules::parse(&excludes)?;
        if !valid_component(directory) {
            return Err("请选择或输入有效的一级云端目录名".into());
        }
        if !local.is_absolute() {
            return Err("请选择本地目录".into());
        }
        let local = local.canonicalize().map_err(|_| LOCAL)?;
        if local
            .join(snapshot::DIR)
            .join(snapshot::FILE)
            .try_exists()
            .map_err(|_| LOCAL)?
        {
            return Err("本地目录已有 .arcsync/versions.json，请检查已有同步记录".into());
        }
        if reserved
            .iter()
            .any(|path| local.starts_with(path) || path.starts_with(&local))
        {
            return Err("本地目录与已有同步目录或工作区配置重叠".into());
        }
        match origin {
            Origin::Cloud => {
                for item in fs::read_dir(&local).map_err(|_| LOCAL)? {
                    let item = item.map_err(|_| LOCAL)?;
                    let meta = fs::symlink_metadata(item.path()).map_err(|_| LOCAL)?;
                    if !snapshot::reserved(&item.file_name().to_string_lossy())
                        || !meta.is_dir()
                        || local::is_link(&meta)
                    {
                        return Err("从云端拉取需要选择空的本地目录".into());
                    }
                }
            }
            Origin::Local => {
                local::walk(&local, |_| Ok(false), &rules, &Default::default())?;
            }
        }
        let storage_id = storage.id().ok_or("请先保存云端存储凭据")?;
        let prefix = format!("{directory}/");
        run(storage, async |op| {
            let mut listing = op
                .lister_with(&prefix)
                .recursive(true)
                .limit(1)
                .await
                .map_err(remote)?;
            let exists = listing.next().await.transpose().map_err(remote)?.is_some();
            match (origin, exists) {
                (Origin::Cloud, false) => Err("云端目录不存在，请刷新后重新选择".into()),
                (Origin::Local, true) => Err("云端目录已存在，请换一个目录名".into()),
                (Origin::Local, false) => op.create_marker(&prefix).await.map(|_| ()),
                (Origin::Cloud, true) => Ok(()),
            }
        })?;
        Ok(Self {
            drive_id: None,
            #[cfg(windows)]
            connection: None,
            storage_id,
            prefix,
            local,
            initial: Some(origin),
            schedule: SyncSchedule::NEW,
            settings_error: None,
            versions: BTreeMap::new(),
            legacy: None,
            progress: None,
            last_attempt: None,
            retryable: false,
            failures: 0,
            excludes,
            paused: false,
            control: Default::default(),
            pending: Default::default(),
            decision: None,
            approved: None,
            delete_review: Vec::new(),
            detach_lock: None,
            detach: false,
            error: None,
        })
    }

    pub fn with_schedule(mut self, schedule: SyncSchedule) -> Self {
        self.schedule = schedule;
        self
    }

    pub fn into_drive(mut self) -> Result<Self> {
        if !cfg!(windows) || self.initial != Some(Origin::Cloud) {
            return Err("同步盘需要 Windows 和已有云端目录".into());
        }
        #[cfg(windows)]
        drive::validate_root(&self.local)?;
        self.drive_id = Some(Uuid::new_v4());
        self.schedule = SyncSchedule::NEW;
        Ok(self)
    }

    pub fn is_drive(&self) -> bool {
        self.drive_id.is_some()
    }

    pub(super) fn files(&self) -> Vec<SyncFile> {
        let mut rows: BTreeMap<_, _> = self
            .versions
            .iter()
            .filter(|(k, _)| !k.ends_with('/'))
            .map(|(k, v)| (k.clone(), (v.size, Status::Done)))
            .collect();
        rows.extend(self.pending.clone());
        rows.into_iter()
            .map(|(path, (size, status))| SyncFile { path, size, status })
            .collect()
    }
    pub fn status(&self) -> Status {
        if self.progress.is_some() {
            Status::Syncing
        } else if self.paused {
            Status::Paused
        } else if self.error.is_some() {
            Status::Failed
        } else if self.initial.is_some() && (self.schedule.enabled || self.is_drive()) {
            Status::Pending
        } else if self.initial.is_some() {
            Status::Paused
        } else {
            Status::Done
        }
    }
}

impl Binding {
    pub fn validate_excludes(text: &str) -> Result<()> {
        local::Rules::parse(text).map(|_| ())
    }
    #[cfg(test)]
    pub fn with_excludes(mut self, text: String) -> Self {
        self.excludes = text;
        self
    }

    pub(super) fn disconnect(
        &mut self,
        _storage: &Storage,
        _report: impl FnMut(usize, usize, &str),
    ) -> Result<()> {
        #[cfg(windows)]
        if let Some(id) = self.drive_id {
            if self.local.canonicalize().map_err(|_| LOCAL)? != self.local {
                return Err(UNSAFE);
            }
            self.release_drive(_storage, id, _report)?;
        }
        Ok(())
    }
}
impl Workspace {
    pub fn set_excludes(&mut self, index: usize, text: String) -> Result<()> {
        Binding::validate_excludes(&text)?;
        let b = self
            .entries
            .get_mut(index)
            .and_then(|e| e.binding.as_mut())
            .ok_or(LOCAL)?;
        if b.progress.is_some() {
            return Err(DRIVE_BUSY);
        }
        let old = std::mem::replace(&mut b.excludes, text);
        b.decision = None;
        if self.save().is_err() {
            self.entries[index].binding.as_mut().unwrap().excludes = old;
            return Err("无法保存排除规则".into());
        }
        Ok(())
    }
}
