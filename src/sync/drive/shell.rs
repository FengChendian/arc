//! Explorer needs a storage-provider registration in addition to the cloud filter.
use StorageProviderSyncRootManager as Manager;
use std::path::Path;
use uuid::Uuid;
use windows::{
    Security::Cryptography::CryptographicBuffer,
    Storage::{Provider::*, StorageFolder},
    Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::{
            Threading::{GetCurrentProcess, OpenProcessToken},
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
    },
    core::{Error, HSTRING, PWSTR, Result},
};

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

fn root_id(id: Uuid) -> Result<HSTRING> {
    // TOKEN_USER includes the SID in the returned buffer. Keep the buffer
    // aligned and alive until ConvertSidToStringSidW makes its own copy.
    let mut data = [0u64; 64];
    let mut len = 0;
    let mut text = PWSTR::null();
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let result = GetTokenInformation(
            token,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            size_of_val(&data) as u32,
            &mut len,
        );
        CloseHandle(token)?;
        result?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(format!("Arc!{}!{id}", sid?).into())
    }
}

fn folder(path: &Path) -> Result<StorageFolder> {
    let path = path.to_str().ok_or_else(Error::empty)?;
    StorageFolder::GetFolderFromPathAsync(&path.trim_start_matches(r"\\?\").into())?.join()
}

// Explorer can accept registration under a hidden/system folder, then refuse
// to return it by ID or path. Avoid leaving unreachable shell registrations.
pub(super) fn visible(path: &Path) -> bool {
    use super::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
    use std::os::windows::fs::MetadataExt;
    path.ancestors()
        .take_while(|p| p.parent().is_some())
        .all(|p| {
            p.metadata().is_ok_and(|m| {
                m.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) == 0
            })
        })
}

fn lookup(name: &HSTRING) -> Result<Option<StorageProviderSyncRootInfo>> {
    match Manager::GetSyncRootInformationForId(name) {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.code() == windows::core::HRESULT::from_win32(1168) => Ok(None), // ERROR_NOT_FOUND
        Err(e) => Err(e),
    }
}

pub(super) fn register(path: &Path, id: Uuid) -> Result<()> {
    let _apartment = Apartment::enter()?;
    let name = root_id(id)?;
    let folder = folder(path)?;
    if let Some(existing) = lookup(&name)? {
        if existing.Path()?.Path()? != folder.Path()? {
            return Err(Error::empty());
        }
        return Ok(());
    }
    let info = StorageProviderSyncRootInfo::new()?;
    info.SetId(&name)?;
    info.SetPath(&folder)?;
    info.SetContext(&CryptographicBuffer::CreateFromByteArray(id.as_bytes())?)?;
    info.SetDisplayNameResource(&format!("Arc · {}", folder.Name()?).into())?;
    let exe = std::env::current_exe().map_err(|_| Error::empty())?;
    info.SetIconResource(&format!("{},0", exe.display()).into())?;
    info.SetVersion(&env!("CARGO_PKG_VERSION").into())?;
    info.SetHydrationPolicy(StorageProviderHydrationPolicy::Full)?;
    info.SetHydrationPolicyModifier(
        StorageProviderHydrationPolicyModifier::AllowFullRestartHydration,
    )?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
    info.SetInSyncPolicy(StorageProviderInSyncPolicy::FileLastWriteTime)?;
    info.SetAllowPinning(false)?;
    Manager::Register(&info)
}

pub(super) fn unregister(path: &Path, id: Uuid) -> Result<bool> {
    let _apartment = Apartment::enter()?;
    let name = root_id(id)?;
    let Some(info) = lookup(&name)? else {
        return Ok(false);
    };
    if info.Path()?.Path()? != folder(path)?.Path()? {
        return Err(Error::empty());
    }
    Manager::Unregister(&name)?;
    Ok(true)
}

#[cfg(not(feature = "sandbox"))]
#[test]
#[ignore = "registers a temporary Windows Explorer sync root"]
fn explorer_registration_round_trip() {
    let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let path = dir.path().canonicalize().unwrap();
    let id = Uuid::new_v4();
    let _apartment = Apartment::enter().unwrap();
    super::provider::ensure_filter(&path, id).unwrap();
    assert!(visible(&path));
    register(&path, id).unwrap();
    let verify = || -> Result<bool> {
        let info = Manager::GetSyncRootInformationForFolder(&folder(&path)?)?;
        let mut bytes = windows::core::Array::new();
        CryptographicBuffer::CopyToByteArray(&info.Context()?, &mut bytes)?;
        Ok(info.Id()? == root_id(id)?
            && bytes.as_slice() == id.as_bytes()
            && info.HydrationPolicy()? == StorageProviderHydrationPolicy::Full)
    };
    let result = verify();
    let sub = path.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let mark = (|| -> crate::sync::Result<()> {
        for p in [&sub, &path] {
            super::mark_directory(p)?;
            super::mark_directory(p)?;
            assert_eq!(super::directory_status(&super::attributes(p)?)?, Some(true));
        }
        super::revert_directory(&sub)?;
        assert_eq!(super::directory_status(&super::attributes(&sub)?)?, None);
        Ok(())
    })();
    let again = register(&path, id);
    let identity = super::provider::ensure_filter(&path, id);
    let removed = unregister(&path, id);
    if !matches!(removed, Ok(true)) {
        let _ = Manager::Unregister(&root_id(id).unwrap());
    }
    assert!(removed.unwrap());
    super::validate_root(&path).unwrap();
    mark.unwrap();
    again.unwrap();
    identity.unwrap();
    assert!(result.unwrap());
    assert!(Manager::GetSyncRootInformationForId(&root_id(id).unwrap()).is_err());
}
