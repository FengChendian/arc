use super::{LOCAL, Result, UNSAFE};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, io::Read, path::Path, time::SystemTime};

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

pub fn local_files(base: &Path) -> Result<BTreeSet<String>> {
    scan(base, |_| Ok(false))
}

pub(super) fn scan(
    base: &Path,
    allow_file: impl Fn(&Path) -> Result<bool>,
) -> Result<BTreeSet<String>> {
    let mut pending = vec![String::new()];
    let mut files = BTreeSet::new();
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(base.join(&dir)).map_err(|_| LOCAL)? {
            let item = item.map_err(|_| LOCAL)?;
            let name = item.file_name().into_string().map_err(|_| UNSAFE)?;
            let meta = fs::symlink_metadata(item.path()).map_err(|_| LOCAL)?;
            if !valid_component(&name)
                || (is_link(&meta) && !(meta.is_file() && allow_file(&item.path())?))
            {
                return Err(UNSAFE);
            }
            if dir.is_empty() && super::snapshot::reserved(&name) {
                if !meta.is_dir() {
                    return Err(UNSAFE);
                }
                continue;
            }
            if meta.is_dir() {
                pending.push(format!("{dir}{name}/"));
            } else if meta.is_file() {
                files.insert(format!("{dir}{name}"));
            } else {
                return Err(UNSAFE);
            }
        }
    }
    Ok(files)
}

pub fn hash(path: &Path) -> Result<String> {
    hash_reader(fs::File::open(path).map_err(|_| LOCAL)?)
}

pub(super) fn hash_reader(mut file: impl Read) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|_| LOCAL)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}
