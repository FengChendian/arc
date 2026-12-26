//! Keep the CFAPI connection alive between scans. Never hold a sync job lock
//! while Windows is waiting on a FETCH_DATA request.
use super::watch::Watch;
use super::*;
use crate::cloud::Storage;
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, LazyLock, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use windows_sys::Win32::Foundation::STATUS_CLOUD_FILE_UNSUCCESSFUL;

struct Source {
    storage: RwLock<Storage>,
    prefix: String,
    repo: RwLock<Option<Uuid>>,
}

// Use opaque cookies instead of passing a borrowed pointer across the FFI
// boundary. A callback can finish independently of disconnect or shutdown.
static SOURCES: LazyLock<Mutex<HashMap<usize, Arc<Source>>>> = LazyLock::new(Default::default);
static NEXT: AtomicUsize = AtomicUsize::new(1);

pub(crate) struct Connection {
    key: CF_CONNECTION_KEY,
    cookie: usize,
    source: Arc<Source>,
    watch: Mutex<Watch>,
    shell_registered: bool,
    directory_warning: AtomicBool,
}

impl Connection {
    pub(in crate::sync) fn set_repo(&self, repo: Uuid) {
        *self.source.repo.write().unwrap() = Some(repo);
    }
    pub(in crate::sync) fn modified(&self) -> bool {
        self.watch.lock().unwrap().modified()
    }

    pub(in crate::sync) fn changes(&self, root: &Path) -> Result<Option<BTreeMap<String, bool>>> {
        let mut watcher = self.watch.lock().unwrap();
        match watcher.take() {
            Ok(batch) => Ok(batch),
            Err(_) => {
                *watcher = Watch::start(root).map_err(|_| DRIVE_BUSY)?;
                Ok(None)
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        SOURCES.lock().unwrap().remove(&self.cookie);
        unsafe {
            CfDisconnectSyncRoot(self.key);
        }
    }
}

pub(super) fn ensure_filter(path: &Path, id: Uuid) -> Result<()> {
    let root = wide(path);
    let identity = id.as_bytes();
    // Never use REGISTER_FLAG_UPDATE: an unrelated provider may own this path.
    let mut buf = [0u64; 1024];
    let hr = unsafe {
        CfGetSyncRootInfoByPath(
            root.as_ptr(),
            CF_SYNC_ROOT_INFO_STANDARD,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            null_mut(),
        )
    };
    if hr >= 0 {
        let info = unsafe { &*buf.as_ptr().cast::<CF_SYNC_ROOT_STANDARD_INFO>() };
        let start = offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity);
        let bytes =
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size_of_val(&buf)) };
        if info.SyncRootIdentityLength != 16 || &bytes[start..start + 16] != identity {
            return Err("此文件夹已属于其他同步盘，请选择独立的文件夹".into());
        }
    } else {
        let registration = CF_SYNC_REGISTRATION {
            StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
            ProviderName: windows_sys::core::w!("Arc"),
            ProviderVersion: windows_sys::core::w!("0.1.0"),
            SyncRootIdentity: identity.as_ptr().cast(),
            SyncRootIdentityLength: 16,
            ..Default::default()
        };
        let policies = CF_SYNC_POLICIES {
            StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
            Hydration: CF_HYDRATION_POLICY {
                Primary: CF_HYDRATION_POLICY_FULL,
                Modifier: CF_HYDRATION_POLICY_MODIFIER_ALLOW_FULL_RESTART_HYDRATION,
            },
            Population: CF_POPULATION_POLICY {
                Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
                Modifier: 0,
            },
            InSync: CF_INSYNC_POLICY_TRACK_FILE_LAST_WRITE_TIME,
            ..Default::default()
        };
        check(
            unsafe {
                CfRegisterSyncRoot(
                    root.as_ptr(),
                    &registration,
                    &policies,
                    CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT,
                )
            },
            "无法注册同步盘，请检查本机 NTFS 目录、Windows 云文件服务和其他同步盘".into(),
        )?;
    }

    Ok(())
}

impl Binding {
    pub fn shell_unavailable(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| !c.shell_registered || c.directory_warning.load(Ordering::Relaxed))
    }

    // Publish only ancestors of successfully reconciled entries. Never enumerate
    // the directory tree for badges or fail a transfer on a shell status error.
    pub(in crate::sync) fn publish_directories(&self, keys: &BTreeSet<String>, partial: bool) {
        let Some(connection) = &self.connection else {
            return;
        };
        let mut dirs = BTreeSet::new();
        for key in keys {
            if !self.versions.contains_key(key) {
                continue;
            }
            let mut item = key.as_str();
            while let Some((parent, _)) = item.rsplit_once('/') {
                if !dirs.insert(parent) {
                    break;
                }
                item = parent;
            }
        }
        let mut failed = false;
        for dir in dirs.into_iter().rev() {
            failed |= mark_directory(&self.local.join(dir)).is_err();
        }
        if !partial {
            failed |= mark_directory(&self.local).is_err();
        }
        if failed || !partial {
            connection
                .directory_warning
                .store(failed, Ordering::Relaxed);
        }
    }

    pub(in crate::sync) fn connect_drive(&mut self, storage: &Storage, id: Uuid) -> Result<()> {
        if !self.prefix.strip_suffix('/').is_some_and(valid_component) {
            return Err(UNSAFE);
        }
        if let Some(connection) = &self.connection {
            *connection.source.storage.write().unwrap() = storage.clone();
            return Ok(());
        }
        ensure_filter(&self.local, id)?;
        // Explorer integration is optional. Keep working on supported NTFS
        // folders even when Windows cannot expose their status in Explorer.
        let shell_registered =
            shell::visible(&self.local) && shell::register(&self.local, id).is_ok();
        let root = wide(&self.local);
        let watch =
            Watch::start(&self.local).map_err(|_| "无法监听同步盘文件变化，请检查文件夹权限")?;
        let source = Arc::new(Source {
            storage: RwLock::new(storage.clone()),
            prefix: self.prefix.clone(),
            repo: RwLock::new(self.repo),
        });
        let cookie = NEXT.fetch_add(1, Ordering::Relaxed);
        SOURCES.lock().unwrap().insert(cookie, source.clone());
        let callbacks = [
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_FETCH_DATA,
                Callback: Some(fetch),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NONE,
                Callback: None,
            },
        ];
        let mut key = 0;
        let hr = unsafe {
            CfConnectSyncRoot(
                root.as_ptr(),
                callbacks.as_ptr(),
                cookie as *const _,
                CF_CONNECT_FLAG_NONE,
                &mut key,
            )
        };
        if hr < 0 {
            SOURCES.lock().unwrap().remove(&cookie);
            return check(
                hr,
                "无法连接同步盘，请检查是否已在其他 Arc 进程中打开".into(),
            );
        }
        self.connection = Some(Arc::new(Connection {
            watch: Mutex::new(watch),
            shell_registered,
            directory_warning: AtomicBool::new(false),
            key,
            cookie,
            source,
        }));
        Ok(())
    }
}

unsafe extern "system" fn fetch(
    info: *const CF_CALLBACK_INFO,
    params: *const CF_CALLBACK_PARAMETERS,
) {
    // CFAPI owns the arguments until this synchronous callback returns.
    let info = unsafe { &*info };
    let request = unsafe { (*params).Anonymous.FetchData };
    let op = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        RequestKey: info.RequestKey,
        ..Default::default()
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        if info.FileIdentity.is_null()
            || info.FileIdentityLength > CF_PLACEHOLDER_MAX_FILE_IDENTITY_LENGTH
        {
            return Err(UNSAFE);
        }
        let data = unsafe {
            std::slice::from_raw_parts(
                info.FileIdentity.cast::<u8>(),
                info.FileIdentityLength as usize,
            )
        };
        let identity = Identity::decode(data)?;
        let source = SOURCES
            .lock()
            .unwrap()
            .get(&(info.CallbackContext as usize))
            .cloned()
            .ok_or(LOCAL)?;
        let storage = source.storage.read().unwrap().clone();
        if *source.repo.read().unwrap() != Some(identity.repo)
            || identity.size != info.FileSize as u64
        {
            return Err(UNSAFE);
        }
        let object = format!("{}{}", source.prefix, identity.key);
        let offset = request.RequiredFileOffset;
        let end = offset
            .checked_add(request.RequiredLength)
            .ok_or(UNSAFE)?
            .min(info.FileSize);
        if offset < 0 || end <= offset {
            return Err(UNSAFE);
        }
        run(&storage, async |client| {
            let meta = client.stat(&object).await.map_err(remote)?;
            let tag = meta.etag().ok_or(CONFLICT)?;
            if tag != identity.etag || meta.content_length() != info.FileSize as u64 {
                return Err(CONFLICT);
            }
            // Do not hydrate bytes from an unfinished replacement or splice revisions.
            let mut track = history::Track::new(&identity.key);
            let log_path = history::journal_key(&source.prefix, &identity.key);
            let stat = client.object(&log_path).await?.ok_or(CONFLICT)?;
            let log = history::read_log(
                &client,
                &source.prefix,
                identity.repo,
                &mut track,
                Some(&stat),
            )
            .await?;
            if log.graph.pending.is_some()
                || Identity::new(
                    &identity.key,
                    identity.repo,
                    log.graph.head.as_ref().ok_or(CONFLICT)?,
                )? != identity
            {
                return Err(CONFLICT);
            }
            let reader = client
                .reader_with(&object)
                .if_match(tag)
                .await
                .map_err(remote)?;
            let mut stream = reader
                .into_stream(offset as u64..end as u64)
                .await
                .map_err(remote)?;
            // S3 transport chunks need not be 4 KiB aligned. CFAPI requires
            // aligned transfers except at EOF. Bound buffering to 1 MiB.
            const BLOCK: usize = 1024 * 1024;
            let mut buffer = Vec::with_capacity(BLOCK);
            let mut position = offset;
            use sha2::{Digest, Sha256};
            let mut full = (offset == 0 && end == info.FileSize).then(Sha256::new);
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(remote)?.to_bytes();
                let mut part = bytes.as_ref();
                while !part.is_empty() {
                    let n = (BLOCK - buffer.len()).min(part.len());
                    buffer.extend_from_slice(&part[..n]);
                    part = &part[n..];
                    let next = position + buffer.len() as i64;
                    if next > end {
                        return Err(SyncError::Network);
                    }
                    if buffer.len() == BLOCK || next == end {
                        if let Some(hash) = full.as_mut() {
                            hash.update(&buffer);
                            if next == end
                                && hex::encode(hash.clone().finalize()) != identity.digest
                            {
                                return Err(history::BAD);
                            }
                        }
                        transfer(&op, position, buffer.len() as i64, Some(&buffer))?;
                        buffer.clear();
                        position = next;
                    }
                }
            }
            if position != end {
                return Err(SyncError::Network);
            }
            Ok(())
        })
    }));
    if !matches!(result, Ok(Ok(()))) {
        let _ = transfer(
            &op,
            request.RequiredFileOffset,
            request.RequiredLength,
            None,
        );
    }
}

fn transfer(op: &CF_OPERATION_INFO, offset: i64, length: i64, data: Option<&[u8]>) -> Result<()> {
    let transfer = CF_OPERATION_PARAMETERS_0_0 {
        CompletionStatus: if data.is_some() {
            0
        } else {
            STATUS_CLOUD_FILE_UNSUCCESSFUL
        },
        Buffer: data.map_or(null(), |v| v.as_ptr().cast()),
        Offset: offset,
        Length: length,
        Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
    };
    let mut params = CF_OPERATION_PARAMETERS {
        ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of_val(&transfer)) as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: transfer,
        },
    };
    check(unsafe { CfExecute(op, &mut params) }, LOCAL)
}

impl Binding {
    pub(in crate::sync) fn release_drive(
        &mut self,
        storage: &Storage,
        id: Uuid,
        mut report: impl FnMut(usize, usize, &str),
    ) -> Result<()> {
        // Re-open by ID, never unregister a different provider's root.
        self.connection.take();
        self.connect_drive(storage, id)?;
        let tree = local::walk(
            &self.local,
            placeholder,
            &local::Rules::parse("")?,
            &self.control,
        )?;
        let files = tree.files;
        for (index, key) in files.iter().enumerate() {
            report(index, files.len(), key);
            let path = self.local.join(key);
            if !placeholder(&path)? {
                continue;
            }
            let handle = attributes(&path)?;
            if handle.metadata().map_err(|_| LOCAL)?.len() > 0 {
                check(
                    unsafe {
                        CfHydratePlaceholder(
                            handle.as_raw_handle(),
                            0,
                            -1,
                            CF_HYDRATE_FLAG_NONE,
                            null_mut(),
                        )
                    },
                    "解绑前下载失败，已保留绑定".into(),
                )?;
            }
            if state(&handle)? & CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK != 0 {
                return Err(DRIVE_BUSY);
            }
        }
        // All data is available locally before converting the first file.
        for key in files {
            let path = self.local.join(key);
            if !placeholder(&path)? {
                continue;
            }
            let mut handle = null_mut();
            check(
                unsafe {
                    CfOpenFileWithOplock(
                        wide(&path).as_ptr(),
                        CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_WRITE_ACCESS,
                        &mut handle,
                    )
                },
                DRIVE_BUSY,
            )?;
            let handle = Exclusive(handle);
            check(
                unsafe { CfRevertPlaceholder(handle.0, CF_REVERT_FLAG_NONE, null_mut()) },
                DRIVE_BUSY,
            )?;
        }
        for dir in tree.dirs.into_iter().rev() {
            revert_directory(&self.local.join(dir.trim_end_matches('/')))?;
        }
        self.connection.take();
        // Manager::Unregister also removes the underlying cloud filter.
        if shell::visible(&self.local)
            && shell::unregister(&self.local, id)
                .map_err(|_| "无法注销资源管理器同步目录，请关闭占用的文件后重试")?
        {
            return Ok(());
        }
        check(
            unsafe { CfUnregisterSyncRoot(wide(&self.local).as_ptr()) },
            "无法注销同步盘，请关闭占用的文件后重试".into(),
        )
    }
}
