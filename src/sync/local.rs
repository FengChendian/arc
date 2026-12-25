use super::{LOCAL, Result, UNSAFE};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, io::Read, path::Path, time::SystemTime};

pub(super) mod commit;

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

pub(super) struct Rules(Vec<glob::Pattern>);
impl Rules {
    pub fn parse(text: &str) -> Result<Self> {
        let mut patterns = Vec::new();
        for value in text
            .split([';', '；', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pattern = value.trim_end_matches('/');
            if pattern.is_empty()
                || pattern.starts_with('/')
                || pattern.contains('\\')
                || pattern.split('/').any(|p| p == "..")
            {
                return Err("排除规则须使用相对路径和正斜杠".into());
            }
            patterns.push(glob::Pattern::new(pattern).map_err(|_| "排除规则格式错误")?);
        }
        Ok(Self(patterns))
    }
    pub fn excludes(&self, key: &str) -> bool {
        let mut path = key.trim_end_matches('/');
        let opts = glob::MatchOptions {
            case_sensitive: !cfg!(windows),
            require_literal_separator: true,
            require_literal_leading_dot: false,
        };
        loop {
            if self.0.iter().any(|p| {
                p.matches_with(path, opts)
                    || (!p.as_str().contains('/')
                        && p.matches_with(path.rsplit('/').next().unwrap(), opts))
            }) {
                return true;
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                return false;
            };
            path = parent;
        }
    }
}

#[cfg(test)]
pub fn local_files(base: &Path) -> Result<BTreeSet<String>> {
    scan(base, |_| Ok(false))
}
#[cfg(any(test, windows))]
pub(super) fn scan(
    base: &Path,
    allow_file: impl Fn(&Path) -> Result<bool>,
) -> Result<BTreeSet<String>> {
    walk(base, allow_file, &Rules(Vec::new()), &Default::default()).map(|t| t.files)
}

#[derive(Default)]
pub(super) struct Tree {
    pub files: BTreeSet<String>,
    pub dirs: BTreeSet<String>,
    pub empty: BTreeSet<String>,
}
pub(super) fn walk(
    base: &Path,
    allow_file: impl Fn(&Path) -> Result<bool>,
    rules: &Rules,
    control: &super::job::Control,
) -> Result<Tree> {
    let mut tree = Tree::default();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let mut empty = true;
        for item in fs::read_dir(base.join(&dir)).map_err(|_| LOCAL)? {
            control.check()?;
            empty = false;
            let item = item.map_err(|_| LOCAL)?;
            let name = item.file_name().into_string().map_err(|_| UNSAFE)?;
            let key = format!("{dir}{name}");
            if !super::snapshot::reserved(&key) && rules.excludes(&key) {
                continue;
            }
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
                tree.dirs.insert(format!("{key}/"));
                pending.push(format!("{key}/"));
            } else if meta.is_file() {
                tree.files.insert(key);
            } else {
                return Err(UNSAFE);
            }
        }
        if empty && !dir.is_empty() {
            tree.empty.insert(dir);
        }
    }
    Ok(tree)
}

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
