//! Keep the CFAPI connection alive between scans. Never hold a sync job lock
//! while Windows is waiting on a FETCH_DATA request.
use super::*;
use crate::cloud::Storage;
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, LazyLock, Mutex, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, STATUS_CLOUD_FILE_UNSUCCESSFUL, WAIT_TIMEOUT},
    System::Threading::WaitForSingleObject,
};

struct Source {
    storage: RwLock<Storage>,
    prefix: String,
}

// Use opaque cookies instead of passing a borrowed pointer across the FFI
// boundary. A callback can finish independently of disconnect or shutdown.
static SOURCES: LazyLock<Mutex<HashMap<usize, Arc<Source>>>> = LazyLock::new(Default::default);
static NEXT: AtomicUsize = AtomicUsize::new(1);

pub(crate) struct Connection {
    key: CF_CONNECTION_KEY,
    cookie: usize,
    source: Arc<Source>,
    watch: Option<usize>,
}

impl Connection {
    // Poll a native change signal without walking the tree or listing S3 on
    // every timer tick. Re-arm *before* a scan so concurrent saves are kept.
    pub(in crate::sync) fn modified(&self) -> bool {
        self.watch
            .is_none_or(|h| unsafe { WaitForSingleObject(h as HANDLE, 0) != WAIT_TIMEOUT })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        SOURCES.lock().unwrap().remove(&self.cookie);
        unsafe {
            if let Some(watch) = self.watch {
                FindCloseChangeNotification(watch as HANDLE);
            }
            CfDisconnectSyncRoot(self.key);
        }
    }
}

impl Binding {
    pub(in crate::sync) fn connect_drive(&mut self, storage: &Storage, id: Uuid) -> Result<()> {
        if !self.prefix.strip_suffix('/').is_some_and(valid_component) {
            return Err(UNSAFE);
        }
        if let Some(connection) = &self.connection {
            *connection.source.storage.write().unwrap() = storage.clone();
            if let Some(watch) = connection.watch
                && connection.modified()
            {
                unsafe {
                    FindNextChangeNotification(watch as HANDLE);
                }
            }
            return Ok(());
        }
        let root = wide(&self.local);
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
                return Err("此文件夹已属于其他同步盘，请选择独立的空文件夹".into());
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
        let source = Arc::new(Source {
            storage: RwLock::new(storage.clone()),
            prefix: self.prefix.clone(),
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
        let watch = unsafe {
            FindFirstChangeNotificationW(
                root.as_ptr(),
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
            )
        };
        self.connection = Some(Arc::new(Connection {
            watch: (watch != INVALID_HANDLE_VALUE).then_some(watch as usize),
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
                // A new size or ETag must invalidate *all* previously fetched ranges.
                let new = Identity::encode(&identity.key, tag)?;
                let metadata = metadata(meta.content_length())?;
                let restart = CF_OPERATION_PARAMETERS_0_3 {
                    Flags: CF_OPERATION_RESTART_HYDRATION_FLAG_MARK_IN_SYNC,
                    FsMetadata: &metadata,
                    FileIdentity: new.as_ptr().cast(),
                    FileIdentityLength: new.len() as u32,
                };
                let mut params = CF_OPERATION_PARAMETERS {
                    ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                        + size_of_val(&restart)) as u32,
                    Anonymous: CF_OPERATION_PARAMETERS_0 {
                        RestartHydration: restart,
                    },
                };
                let op = CF_OPERATION_INFO {
                    Type: CF_OPERATION_TYPE_RESTART_HYDRATION,
                    ..op
                };
                return check(unsafe { CfExecute(&op, &mut params) }, LOCAL);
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
        let files = local::scan(&self.local, placeholder)?;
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
        self.connection.take();
        check(
            unsafe { CfUnregisterSyncRoot(wide(&self.local).as_ptr()) },
            "无法注销同步盘，请关闭占用的文件后重试".into(),
        )
    }
}
