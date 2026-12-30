use super::{LOCAL, Result, UNSAFE};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, io::Read, path::Path, time::SystemTime};

pub(super) mod commit;

// Both clients must reject names that would collide on either filesystem.
pub(super) fn fold(key: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfc()
        .normalize(&key.to_lowercase())
        .into_owned()
}

// Resolve each component of the managed key. A child of a renamed folder
// still opens under the old spelling on case-insensitive volumes.
pub(super) fn exists_key(path: &Path, key: &str) -> Result<bool> {
    for component in path
        .ancestors()
        .take(key.trim_end_matches('/').split('/').count())
    {
        if !exists_exact(component)? {
            return Ok(false);
        }
    }
    Ok(true)
}

// On case-insensitive NTFS the old spelling can still open the new file.
// Never use the alias as the target of a tombstone.
pub(super) fn exists_exact(path: &Path) -> Result<bool> {
    if !path.try_exists().map_err(|_| LOCAL)? {
        return Ok(false);
    }
    #[cfg(windows)]
    if let Some(name) = path.file_name() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
        };
        // Query the directory entry itself without following reparse points
        // or enumerating an entire directory for every tombstone.
        let path: Vec<_> = path
            .with_file_name(name)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut data) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(LOCAL);
        }
        unsafe { FindClose(handle) };
        return Ok(name
            .encode_wide()
            .eq(data.cFileName.into_iter().take_while(|c| *c != 0)));
    }
    Ok(true)
}

pub fn modified(meta: &fs::Metadata) -> Option<SystemTime> {
    meta.modified()
        .ok()
        .filter(|time| *time >= SystemTime::UNIX_EPOCH)
}

pub fn valid_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|base| {
        stem.strip_prefix(base).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

pub(super) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

mod rules;
pub use rules::ExclusionReport;
pub(super) use rules::{Rules, is_ignore, rule_file};

#[cfg(all(test, not(feature = "sandbox")))]
pub fn local_files(base: &Path) -> Result<BTreeSet<String>> {
    walk(base, |_| Ok(false), None, &Default::default()).map(|t| t.files)
}

#[derive(Default)]
pub(super) struct Tree {
    pub rules: Rules,
    pub files: BTreeSet<String>,
    pub dirs: BTreeSet<String>,
    pub empty: BTreeSet<String>,
    #[cfg(windows)]
    pub pin_changes: std::collections::BTreeMap<String, bool>,
    #[cfg(windows)]
    pub excluded_roots: Vec<String>,
    // (parent directory, prefix of the rule excluding a child).
    // Store one pair per directory and rule, even for large ignored sets.
    #[cfg(windows)]
    pub unmanaged: BTreeSet<(String, String)>,
}
pub(super) fn walk(
    base: &Path,
    allow_placeholder: impl Fn(&Path) -> Result<bool>,
    repo: Option<uuid::Uuid>,
    control: &super::job::Control,
) -> Result<Tree> {
    scan(base, allow_placeholder, repo, control, None)
}

// Sync skips excluded subtrees. The report counts their file names without
// opening the files or applying any more rules inside those directories.
fn scan(
    base: &Path,
    allow_placeholder: impl Fn(&Path) -> Result<bool>,
    repo: Option<uuid::Uuid>,
    control: &super::job::Control,
    mut report: Option<&mut ExclusionReport>,
) -> Result<Tree> {
    let mut tree = Tree::default();
    let mut pending = vec![(String::new(), false)];
    while let Some((dir, inherited)) = pending.pop() {
        control.check()?;
        if !inherited {
            tree.rules.load(base, &dir, repo, report.as_deref_mut())?;
        }
        let mut empty = true;
        for item in fs::read_dir(base.join(&dir)).map_err(|_| LOCAL)? {
            control.check()?;
            empty = false;
            let item = item.map_err(|_| LOCAL)?;
            let name = item.file_name().into_string().map_err(|_| UNSAFE)?;
            let key = format!("{dir}{name}");
            if report.is_some() && is_ignore(&name) {
                continue;
            }
            let meta = fs::symlink_metadata(item.path()).map_err(|_| LOCAL)?;
            if dir.is_empty() && super::snapshot::reserved(&name) {
                if !meta.is_dir() || is_link(&meta) {
                    return Err(UNSAFE);
                }
                continue;
            }
            let source = tree.rules.exclusion_source(&key, meta.is_dir());
            let excluded = inherited || source.is_some();
            if let Some(report) = report.as_deref_mut() {
                if is_link(&meta) && !allow_placeholder(&item.path()).unwrap_or(false) {
                    report.skipped += 1;
                } else if meta.is_dir() {
                    pending.push((format!("{key}/"), excluded));
                } else if excluded && meta.is_file() {
                    report.count(&name);
                }
                continue;
            }
            #[cfg(windows)]
            tree.check_exclusion(&key, &meta, excluded);
            if excluded {
                #[cfg(windows)]
                {
                    if let Some(source) = source {
                        tree.unmanaged.insert((dir.clone(), source.to_owned()));
                    }
                    if meta.is_dir() || is_link(&meta) {
                        tree.excluded_roots.push(key);
                    }
                }
                continue;
            }
            if !valid_component(&name) || (is_link(&meta) && !allow_placeholder(&item.path())?) {
                return Err(UNSAFE);
            }
            if meta.is_dir() {
                tree.dirs.insert(format!("{key}/"));
                pending.push((format!("{key}/"), false));
            } else if meta.is_file() {
                tree.files.insert(key);
            } else {
                return Err(UNSAFE);
            }
        }
        if report.is_none() && empty && !dir.is_empty() {
            tree.empty.insert(dir);
        }
    }
    Ok(tree)
}

#[cfg(all(test, not(feature = "sandbox")))]
pub fn hash(path: &Path) -> Result<String> {
    super::job::Control::default().digest(path)
}

impl super::job::Control {
    pub fn digest(&self, path: &Path) -> Result<String> {
        self.hash_reader(fs::File::open(path).map_err(|_| LOCAL)?)
    }
    pub fn hash_reader(&self, mut file: impl Read) -> Result<String> {
        let mut digest = Sha256::new();
        let mut buf = [0; 65536];
        loop {
            self.check()?;
            let n = file.read(&mut buf).map_err(|_| LOCAL)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
        Ok(hex::encode(digest.finalize()))
    }
}
