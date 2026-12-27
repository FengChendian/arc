//! A separate owner outlives the GUI, its background jobs and all CFAPI handles.
//! The owner never reads workspace JSON or accepts cleanup paths from the child.
mod store;
#[cfg(test)]
mod tests;
pub(crate) use store::mock_operator;

use crate::{cloud::Storage, workspace::Workspace};
use std::{
    collections::HashSet,
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{LazyLock, Mutex, OnceLock},
};
use uuid::Uuid;

pub const ENDPOINT: &str = "https://arc-sandbox.invalid";
const MOCK_KEY: &str = "sandbox-id";
const MOCK_SECRET: &str = "sandbox-secret";
const WORKER: &str = "--arc-sandbox-worker";
const DENIED: &str = "隔离模式仅允许本次创建的测试目录";
static SESSION: OnceLock<PathBuf> = OnceLock::new();
static FOLDERS: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Default::default);

pub fn profile() -> Storage {
    Storage {
        name: "沙盒模拟存储".into(),
        endpoint: ENDPOINT.into(),
        bucket: "arc-test".into(),
        region: "us-east-1".into(),
        access_key_id: MOCK_KEY.into(),
        access_key_secret: MOCK_SECRET.into(),
        ..Default::default()
    }
}

pub fn is_mock(storage: &Storage) -> bool {
    storage.endpoint == ENDPOINT
        && storage.access_key_id == MOCK_KEY
        && storage.access_key_secret == MOCK_SECRET
        && !storage.region.trim().is_empty()
}

pub fn start() -> io::Result<Option<Workspace>> {
    if env::args_os().nth(1).as_deref() == Some(WORKER.as_ref()) {
        let base = env::current_dir()?;
        if !base
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("arc-sandbox-"))
            || temp_parent()? != base.canonicalize()?
        {
            return Err(io::Error::other(DENIED));
        }
        return initialize(&base).map(Some);
    }
    supervise(Command::new(env::current_exe()?).arg(WORKER))?;
    Ok(None)
}

fn temp_parent() -> io::Result<PathBuf> {
    #[cfg(windows)]
    return crate::sync::validate_sandbox_parent(&env::temp_dir()).map_err(io::Error::other);
    #[cfg(not(windows))]
    env::temp_dir().canonicalize()
}

fn supervise(command: &mut Command) -> io::Result<()> {
    with_temp_workspace(temp_parent(), |base| {
        let status = command
            .current_dir(base)
            .env("TMP", base)
            .env("TEMP", base)
            .env("TMPDIR", base)
            .status()?;
        if !status.success() {
            return Err(io::Error::other("隔离测试进程异常退出"));
        }
        Ok(())
    })
}

fn with_temp_workspace(
    parent: io::Result<PathBuf>,
    worker: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    // Pin creation to the checked location instead of resolving TEMP again.
    let owner = tempfile::Builder::new()
        .prefix("arc-sandbox-")
        .tempdir_in(parent?)?;
    let base = owner.path().canonicalize()?;
    eprintln!("Arc 隔离测试目录（退出后清空） {}", base.display());
    let result = worker(&base);
    let cleanup = cleanup(&base);
    let removed = owner.close();
    cleanup?;
    removed?;
    result
}

fn initialize(base: &Path) -> io::Result<Workspace> {
    let session = base.join("run");
    fs::create_dir(&session)?;
    let session = session.canonicalize()?;
    for dir in ["roots", "exports", "recycle", "registrations"] {
        fs::create_dir(session.join(dir))?;
    }
    SESSION
        .set(session.clone())
        .map_err(|_| io::Error::other(DENIED))?;
    Workspace::sandbox(&session.join("config"))
}

fn session() -> &'static Path {
    SESSION.get().expect("sandbox is not initialized")
}

fn directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.is_symlink() {
        return Err(io::Error::other(DENIED));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !crate::sync::sandbox_placeholder(path).unwrap_or(false)
        {
            return Err(io::Error::other(DENIED));
        }
    }
    if path.canonicalize()? != path {
        return Err(io::Error::other(DENIED));
    }
    Ok(())
}

pub fn new_folder(upload: bool) -> io::Result<PathBuf> {
    let roots = session().join("roots");
    directory(&roots)?;
    let id = Uuid::new_v4();
    let path = roots.join(id.to_string());
    fs::create_dir(&path)?;
    if upload {
        fs::write(path.join("本地示例.txt"), "Arc sandbox\n")?;
    }
    FOLDERS.lock().unwrap().insert(id);
    Ok(path)
}

// Reject foreign paths lexically before even stat'ing them. Only accept the
// exact, single-component UUID that the sandbox uses for its drive identity.
pub fn check_root(path: &Path) -> Result<Uuid, &'static str> {
    let roots = SESSION.get().ok_or(DENIED)?.join("roots");
    let id = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(DENIED)?;
    if path.as_os_str() != roots.join(id.to_string()).as_os_str()
        || !FOLDERS.lock().unwrap().contains(&id)
    {
        return Err(DENIED);
    }
    directory(session())
        .and_then(|_| directory(&roots))
        .and_then(|_| directory(path))
        .map_err(|_| DENIED)?;
    let metadata = path.join(".arcsync");
    match fs::symlink_metadata(&metadata) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Ok(_) => directory(&metadata).map_err(|_| DENIED)?,
        _ => return Err(DENIED),
    }
    Ok(id)
}

// Include ignored files and the journal. Both can otherwise introduce links
// that a later incremental scan or snapshot restore would not notice.
pub fn check_tree(path: &Path) -> Result<Uuid, &'static str> {
    let id = check_root(path)?;
    let mut pending = vec![path.to_owned()];
    while let Some(dir) = pending.pop() {
        directory(&dir).map_err(|_| DENIED)?;
        for entry in fs::read_dir(dir).map_err(|_| DENIED)? {
            let path = entry.map_err(|_| DENIED)?.path();
            let meta = fs::symlink_metadata(&path).map_err(|_| DENIED)?;
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                #[cfg(windows)]
                crate::sync::check_sandbox_file(&path).map_err(|_| DENIED)?;
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                    return Err(DENIED);
                }
            } else {
                return Err(DENIED);
            }
        }
    }
    Ok(id)
}

#[cfg(windows)]
pub fn record_registration(path: &Path, id: Uuid) -> Result<(), &'static str> {
    if check_root(path)? != id {
        return Err(DENIED);
    }
    let log = session().join("registrations");
    directory(&log).map_err(|_| DENIED)?;
    // Record intent before CfRegisterSyncRoot, even if CfConnectSyncRoot fails.
    match fs::create_dir(log.join(id.to_string())) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err("无法记录测试同步根"),
    }
}

#[cfg(windows)]
fn cleanup(base: &Path) -> io::Result<()> {
    cleanup_with(base, |root, id| {
        crate::sync::unregister(root, id).map_err(io::Error::other)
    })
}

#[cfg(windows)]
fn cleanup_with(
    base: &Path,
    mut unregister: impl FnMut(&Path, Uuid) -> io::Result<()>,
) -> io::Result<()> {
    let run = base.join("run");
    if !run.try_exists()? {
        return Ok(());
    }
    directory(&run)?;
    let log = run.join("registrations");
    if !log.try_exists()? {
        return Ok(());
    }
    directory(&log)?;
    let roots = run.join("roots");
    directory(&roots)?;
    let mut failed = false;
    for entry in fs::read_dir(log)? {
        let Ok(entry) = entry else {
            failed = true;
            continue;
        };
        let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) else {
            failed = true;
            continue;
        };
        let root = roots.join(id.to_string());
        let mut remove = || directory(&root).and_then(|_| unregister(&root, id));
        let mut result = remove();
        for _ in 0..2 {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            result = remove();
        }
        if let Err(error) = result {
            eprintln!("注销测试同步根失败 {} {error}", root.display());
            failed = true;
        }
    }
    if failed {
        return Err(io::Error::other("未能注销全部测试同步根"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn cleanup(_: &Path) -> io::Result<()> {
    Ok(())
}

pub fn export_path() -> PathBuf {
    session().join("exports").join(Uuid::new_v4().to_string())
}

pub fn check_export(path: &Path) -> Result<(), &'static str> {
    let dir = session().join("exports");
    if path.parent() != Some(dir.as_path()) {
        return Err(DENIED);
    }
    directory(&dir).map_err(|_| DENIED)
}

pub fn recycle(path: &Path) -> io::Result<()> {
    let dir = session().join("recycle");
    directory(&dir)?;
    if !path.starts_with(session().join("roots")) || path.canonicalize()? != path {
        return Err(io::Error::other(DENIED));
    }
    fs::rename(path, dir.join(Uuid::new_v4().to_string()))
}
