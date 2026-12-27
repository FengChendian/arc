use super::Storage;
use uuid::Uuid;
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, &'static str>;

pub fn save(storage: &Storage) -> Result<Uuid> {
    let id = Uuid::new_v4();
    // Keep both keys inside the protected blob. Bind them to the destination
    // so an edited workspace file cannot redirect automatic signed requests.
    let mut blob = Zeroizing::new(Vec::new());
    serde_json::to_writer(
        &mut *blob,
        &(
            &storage.endpoint,
            &storage.bucket,
            &storage.region,
            &storage.access_key_id,
            &storage.access_key_secret,
        ),
    )
    .map_err(|_| "无法编码存储凭据")?;
    platform::write(id, &mut blob)?;
    Ok(id)
}

pub fn restore(storage: &mut Storage) -> Result<()> {
    let id = storage.credential_id.ok_or("请补填访问密钥并保存")?;
    let blob = platform::read(id)?;
    let (endpoint, bucket, region, key, secret): (String, String, String, String, String) =
        serde_json::from_slice(&blob).map_err(|_| "凭据格式无效，请重新保存")?;
    if endpoint != storage.endpoint || bucket != storage.bucket || region != storage.region {
        return Err("配置与系统凭据不匹配，请核对后重新保存");
    }
    if key.is_empty() || secret.is_empty() {
        return Err("访问密钥不完整，请重新保存");
    }
    storage.access_key_id = key;
    storage.access_key_secret = secret;
    Ok(())
}

pub use platform::delete;

#[cfg(feature = "sandbox")]
mod platform {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };

    static KEYS: LazyLock<Mutex<HashMap<Uuid, Zeroizing<Vec<u8>>>>> =
        LazyLock::new(Default::default);

    pub fn write(id: Uuid, blob: &mut [u8]) -> Result<()> {
        KEYS.lock()
            .unwrap()
            .insert(id, Zeroizing::new(blob.to_vec()));
        Ok(())
    }

    pub fn read(id: Uuid) -> Result<Zeroizing<Vec<u8>>> {
        KEYS.lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or("隔离测试凭据不存在")
    }

    pub fn delete(id: Uuid) -> Result<()> {
        KEYS.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[cfg(all(windows, not(feature = "sandbox")))]
mod platform {
    use super::*;
    use windows_sys::Win32::{
        Foundation::{ERROR_NOT_FOUND, GetLastError},
        Security::Credentials::*,
    };

    fn target(id: Uuid) -> Vec<u16> {
        let namespace = if cfg!(feature = "demo") {
            "ArcSync/Demo/S3"
        } else {
            "ArcSync/S3"
        };
        format!("{namespace}/{id}\0").encode_utf16().collect()
    }

    pub fn write(id: Uuid, blob: &mut [u8]) -> Result<()> {
        if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err("凭据过长，无法保存到系统凭据管理器");
        }
        let mut name = target(id);
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // Both backing buffers remain alive until the synchronous call returns.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err("无法写入 Windows 凭据管理器，请检查系统权限");
        }
        Ok(())
    }

    pub fn read(id: Uuid) -> Result<Zeroizing<Vec<u8>>> {
        let mut ptr = std::ptr::null_mut();
        // CredReadW returns one owned allocation, including the blob.
        if unsafe { CredReadW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) } == 0 {
            return Err("无法读取系统凭据，请检查凭据管理器或重新填写密钥");
        }
        unsafe {
            let cred = &*ptr;
            let mut blob = Zeroizing::new(Vec::new());
            if !cred.CredentialBlob.is_null() {
                blob.extend_from_slice(std::slice::from_raw_parts(
                    cred.CredentialBlob,
                    cred.CredentialBlobSize as usize,
                ));
            }
            CredFree(ptr.cast());
            Ok(blob)
        }
    }

    pub fn delete(id: Uuid) -> Result<()> {
        // Missing credentials are already in the desired state.
        if unsafe { CredDeleteW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0) } == 0
            && unsafe { GetLastError() } != ERROR_NOT_FOUND
        {
            return Err("无法移除旧凭据，请检查 Windows 凭据管理器");
        }
        Ok(())
    }
}

#[cfg(all(target_os = "macos", not(feature = "sandbox")))]
use crate::apple::credentials as platform;

#[cfg(not(any(windows, target_os = "macos", feature = "sandbox")))]
mod platform {
    use super::*;
    const UNSUPPORTED: &str = "当前系统尚未支持凭据管理器";
    pub fn write(_: Uuid, _: &mut [u8]) -> Result<()> {
        Err(UNSUPPORTED)
    }
    pub fn read(_: Uuid) -> Result<Zeroizing<Vec<u8>>> {
        Err(UNSUPPORTED)
    }
    pub fn delete(_: Uuid) -> Result<()> {
        Err(UNSUPPORTED)
    }
}
