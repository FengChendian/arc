use super::*;

fn same_endpoint(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Cloud,
    Local,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    pub(crate) drive_id: Uuid,
    #[cfg(windows)]
    #[serde(skip)]
    pub(super) connection: Option<std::sync::Arc<drive::Connection>>,
    pub storage_id: Uuid,
    pub prefix: String,
    pub local: PathBuf,
    #[serde(default)]
    pub(super) initializing: bool,
    #[serde(default)]
    pub(super) initial_source: Origin,
    #[serde(flatten)]
    pub schedule: SyncSchedule,
    #[serde(skip)]
    pub settings_error: Option<&'static str>,
    #[serde(skip)]
    pub(super) versions: BTreeMap<String, Version>,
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
    pub(super) approved: Option<deletion::DeletePlan>,
    #[serde(skip)]
    pub(super) delete_review: deletion::DeletePlan,
    #[serde(skip)]
    pub(super) tracks: BTreeMap<String, history::Track>,
    #[serde(skip)]
    pub(super) repo: Option<Uuid>,
    #[serde(skip)]
    pub(super) decision: Option<history::Decision>,
    #[serde(skip)]
    pub(super) detach_lock: Option<std::sync::Arc<fs::File>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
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
        directory: &str,
        local: &Path,
        reserved: &[PathBuf],
    ) -> Result<Self> {
        Self::prepare_filtered(
            storage,
            directory,
            local,
            reserved,
            String::new(),
            Origin::Cloud,
        )
    }
    pub fn prepare_filtered(
        storage: &Storage,
        directory: &str,
        local: &Path,
        reserved: &[PathBuf],
        excludes: String,
        initial_source: Origin,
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
        if !cfg!(any(windows, target_os = "macos")) {
            return Err("同步盘需要 Windows".into());
        }
        #[cfg(windows)]
        drive::validate_root(&local)?;
        #[cfg(target_os = "macos")]
        let drive_id = drive::id_for_root(&local)?;
        match initial_source {
            Origin::Cloud => {
                for item in fs::read_dir(&local).map_err(|_| LOCAL)? {
                    let item = item.map_err(|_| LOCAL)?;
                    let meta = fs::symlink_metadata(item.path()).map_err(|_| LOCAL)?;
                    if !snapshot::reserved(&item.file_name().to_string_lossy())
                        || !meta.is_dir()
                        || local::is_link(&meta)
                    {
                        return Err("从云端同步到本地需要本机 NTFS 空文件夹".into());
                    }
                }
            }
            Origin::Local => {
                // Validate the source before creating a folder in the bucket.
                local::walk(&local, |_| Ok(false), &rules, &Default::default())?;
            }
        }
        let storage_id = storage.id().ok_or("请先保存云端存储凭据")?;
        let prefix = format!("{directory}/");
        run(storage, async |op| {
            op.prepare_directory(&prefix, initial_source).await
        })?;
        Ok(Self {
            #[cfg(not(target_os = "macos"))]
            drive_id: Uuid::new_v4(),
            #[cfg(target_os = "macos")]
            drive_id,
            #[cfg(windows)]
            connection: None,
            storage_id,
            prefix,
            local,
            initializing: true,
            initial_source,
            schedule: SyncSchedule::NEW,
            settings_error: None,
            versions: BTreeMap::new(),
            progress: None,
            last_attempt: None,
            retryable: false,
            failures: 0,
            excludes,
            paused: false,
            control: Default::default(),
            pending: Default::default(),
            approved: None,
            delete_review: Vec::new(),
            tracks: Default::default(),
            repo: None,
            decision: None,
            detach_lock: None,
            detach: false,
            error: None,
        })
    }

    pub(super) fn initializing_from_cloud(&self) -> bool {
        self.initializing && self.initial_source == Origin::Cloud
    }

    #[cfg(not(windows))]
    pub fn shell_unavailable(&self) -> bool {
        !cfg!(target_os = "macos")
    }

    pub fn with_schedule(mut self, schedule: SyncSchedule) -> Self {
        self.schedule = schedule;
        self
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
    pub(super) fn has_conflicts_only(&self) -> bool {
        self.error.as_deref() == Some(CONFLICT.message())
            && self.tracks.values().any(|t| t.conflict.is_some())
    }
    pub fn status(&self) -> Status {
        if self.progress.is_some() {
            Status::Syncing
        } else if self.paused {
            Status::Paused
        } else if self.error.is_some() {
            Status::Failed
        } else if self.initializing {
            Status::Pending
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

    pub(super) fn disconnect(&mut self) -> Result<()> {
        #[cfg(windows)]
        {
            if self.local.canonicalize().map_err(|_| LOCAL)? != self.local {
                return Err(UNSAFE);
            }
            self.release_drive()?;
        }
        #[cfg(target_os = "macos")]
        self.remove_domain()?;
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
        b.approved = None;
        if self.save().is_err() {
            self.entries[index].binding.as_mut().unwrap().excludes = old;
            return Err("无法保存排除规则".into());
        }
        Ok(())
    }
}
