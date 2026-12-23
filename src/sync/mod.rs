mod local;
mod model;
mod snapshot;
#[cfg(test)]
mod tests;
mod transfer;

pub use model::{Origin, Status, SyncCommand, SyncFile, SyncTask};

use crate::cloud::{self, Storage};
use futures_lite::StreamExt;
use local::{hash, local_files, modified, valid_component};
use model::Version;
use opendal::{ErrorKind, Operator};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use transfer::{download, read_object, upload};
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;
const LOCAL: &str = "无法访问本地目录，请检查路径和读写权限";
const RECYCLE: &str = "无法将本地文件移入系统回收站，已停止同步";
const UNSAFE: &str = "文件路径无效、含链接或存在同名冲突，请检查目录";
const CONFLICT: &str = "两端文件均有更改，已停止同步以避免覆盖";

#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    pub storage_id: Uuid,
    pub prefix: String,
    pub local: PathBuf,
    pub initial: Option<Origin>,
    #[serde(skip)]
    versions: BTreeMap<String, Version>,
    #[serde(default, rename = "versions", skip_serializing_if = "Option::is_none")]
    legacy: Option<BTreeMap<String, Version>>,
    #[serde(skip)]
    pub running: bool,
    #[serde(skip)]
    pub error: Option<String>,
}

fn remote(error: opendal::Error) -> &'static str {
    match error.kind() {
        ErrorKind::PermissionDenied => "云端访问被拒绝，请检查凭据及 Bucket 读写权限",
        ErrorKind::NotFound => "找不到 Bucket 或云端文件，请刷新后重试",
        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists => CONFLICT,
        _ => "云端请求失败，请检查网络、服务地址和区域",
    }
}

fn run<T>(storage: &Storage, f: impl AsyncFnOnce(Operator) -> Result<T>) -> Result<T> {
    let storage = storage.authorized()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "无法启动网络服务")?
        .block_on(async { f(cloud::operator(&storage).map_err(remote)?).await })
}

// Each entry owns one top-level prefix. Never treat the whole bucket as a project.
pub fn directories(storage: &Storage) -> Result<Vec<String>> {
    run(storage, async |op| {
        let mut names = BTreeSet::new();
        let mut listing = op.lister("/").await.map_err(remote)?;
        while let Some(item) = listing.next().await {
            let item = item.map_err(remote)?;
            if let Some(name) = item.path().strip_suffix('/')
                && valid_component(name)
            {
                names.insert(name.to_owned());
            }
        }
        Ok(names.into_iter().collect())
    })
}

impl Binding {
    pub fn prepare(
        storage: &Storage,
        origin: Origin,
        directory: &str,
        local: &Path,
        reserved: &[PathBuf],
    ) -> Result<Self> {
        if !valid_component(directory) {
            return Err("请选择或输入有效的一级云端目录名");
        }
        if !local.is_absolute() {
            return Err("请选择本地目录");
        }
        let local = local.canonicalize().map_err(|_| LOCAL)?;
        if local
            .join(snapshot::DIR)
            .join(snapshot::FILE)
            .try_exists()
            .map_err(|_| LOCAL)?
        {
            return Err("本地目录已有 .arcsync/versions.json，请检查已有同步记录");
        }
        if reserved
            .iter()
            .any(|path| local.starts_with(path) || path.starts_with(&local))
        {
            return Err("本地目录与已有同步目录或工作区配置重叠");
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
                        return Err("从云端拉取需要选择空的本地目录");
                    }
                }
            }
            Origin::Local => {
                local_files(&local)?;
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
                (Origin::Cloud, false) => Err("云端目录不存在，请刷新后重新选择"),
                (Origin::Local, true) => Err("云端目录已存在，请换一个目录名"),
                (Origin::Local, false) => op.create_dir(&prefix).await.map_err(remote),
                (Origin::Cloud, true) => Ok(()),
            }
        })?;
        Ok(Self {
            storage_id,
            prefix,
            local,
            initial: Some(origin),
            versions: BTreeMap::new(),
            legacy: None,
            running: false,
            error: None,
        })
    }

    pub fn files(&self) -> Vec<SyncFile> {
        self.versions
            .iter()
            .map(|(path, version)| SyncFile {
                path: path.clone(),
                size: version.size,
                status: Status::Done,
            })
            .collect()
    }

    pub fn sync(&mut self, storage: &Storage) {
        self.sync_with_recycle(storage, |path| trash::delete(path).map_err(|_| RECYCLE));
    }

    fn sync_with_recycle(&mut self, storage: &Storage, recycle: impl Fn(&Path) -> Result<()>) {
        let mut current = None;
        let result = self.load_snapshot().and_then(|_| {
            let result = run(storage, async |op| {
                self.transfer(&op, &mut current, &recycle).await
            });
            // Keep completed work even when a later file conflicts.
            self.save_snapshot()?;
            result
        });
        self.running = false;
        self.error = result.err().map(|error| match current {
            Some(key) => format!("{error} · {key}"),
            None => error.to_owned(),
        });
    }

    async fn transfer(
        &mut self,
        op: &Operator,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        if self.local.canonicalize().map_err(|_| LOCAL)? != self.local
            || !self.prefix.strip_suffix('/').is_some_and(valid_component)
        {
            return Err(UNSAFE);
        }
        let local = local_files(&self.local)?;
        let mut objects = BTreeMap::new();
        let mut listing = op
            .lister_with(&self.prefix)
            .recursive(true)
            .await
            .map_err(remote)?;
        while let Some(item) = listing.next().await {
            let item = item.map_err(remote)?;
            let key = item.path().strip_prefix(&self.prefix).ok_or(UNSAFE)?;
            if item.metadata().is_dir() || snapshot::reserved(key) {
                continue;
            }
            if !key.split('/').all(valid_component) {
                return Err(UNSAFE);
            }
            let etag = item
                .metadata()
                .etag()
                .ok_or("云端未返回文件版本，无法安全同步")?;
            objects.insert(
                key.to_owned(),
                (etag.to_owned(), item.metadata().content_length()),
            );
        }
        let keys: BTreeSet<_> = local.iter().chain(objects.keys()).collect();
        let mut seen = BTreeSet::new();
        for &key in &keys {
            if !seen.insert(key.to_lowercase()) {
                return Err(UNSAFE);
            }
            if !self.versions.contains_key(key)
                && ((self.initial == Some(Origin::Cloud) && !objects.contains_key(key))
                    || (self.initial == Some(Origin::Local) && !local.contains(key)))
            {
                *current = Some(key.clone());
                return Err(CONFLICT);
            }
        }
        // Finish copies before propagating deletions (including renames).
        let mut deletions = Vec::new();
        self.versions
            .retain(|key, _| local.contains(key) || objects.contains_key(key));
        for key in keys {
            *current = Some(key.clone());
            let path = self.local.join(key);
            let object = format!("{}{key}", self.prefix);
            let previous = self.versions.get_mut(key);
            let cloud = objects.get(key);
            if previous.is_some() && (cloud.is_none() || !local.contains(key)) {
                deletions.push(key);
                continue;
            }
            let version = match cloud {
                None => upload(op, &object, &path, None).await?,
                Some((etag, size)) if !local.contains(key) => {
                    download(op, &object, &path, None, etag, *size).await?
                }
                Some((etag, size)) => {
                    let meta = fs::metadata(&path).map_err(|_| LOCAL)?;
                    let modified = modified(&meta);
                    let cached = previous.as_ref().is_some_and(|v| {
                        modified.is_some() && v.modified == modified && v.size == meta.len()
                    });
                    let cloud_changed = previous.as_ref().is_none_or(|v| v.etag != *etag);
                    if cached && !cloud_changed {
                        continue;
                    }
                    // Verify the actual bytes before any overwrite, even on a cache hit.
                    let digest = hash(&path)?;
                    let local_changed = previous.as_ref().is_none_or(|v| v.digest != digest);
                    match (local_changed, cloud_changed) {
                        (false, false) => {
                            if let Some(v) = previous {
                                v.modified = modified;
                            }
                            continue;
                        }
                        (true, false) => upload(op, &object, &path, Some(etag)).await?,
                        (false, true) => {
                            download(op, &object, &path, Some(digest), etag, *size).await?
                        }
                        // The app may have stopped after a transfer but before saving
                        // its version. Only resume when the bytes actually match.
                        (true, true) => {
                            if meta.len() != *size
                                || read_object(op, &object, etag, *size, std::io::sink()).await?
                                    != digest
                            {
                                return Err(CONFLICT);
                            }
                            Version {
                                digest,
                                etag: etag.clone(),
                                size: *size,
                                modified,
                            }
                        }
                    }
                }
            };
            self.versions.insert(key.clone(), version);
        }
        for key in deletions {
            *current = Some(key.clone());
            let path = self.local.join(key);
            let previous = &self.versions[key];
            if let Some((etag, size)) = objects.get(key) {
                if *etag != previous.etag
                    || *size != previous.size
                    || path.try_exists().map_err(|_| LOCAL)?
                {
                    return Err(CONFLICT);
                }
                op.delete_with(&format!("{}{key}", self.prefix))
                    .if_match(etag)
                    .await
                    .map_err(remote)?;
            } else {
                // A restored timestamp can hide edits. Never delete on metadata alone.
                if hash(&path)? != previous.digest {
                    return Err(CONFLICT);
                }
                recycle(&path)?;
            }
            self.versions.remove(key);
        }
        self.initial = None;
        Ok(())
    }
}
