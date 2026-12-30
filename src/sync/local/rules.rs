use super::{LOCAL, Result, UNSAFE, is_link};
use crate::sync::SyncError;
#[cfg(windows)]
use crate::sync::drive;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{collections::BTreeMap, fs, io, path::Path};

const FILE: &str = ".ignore";
const INVALID: &str = ".ignore 规则无效，请检查通配符和方括号";
const READ: &str = "无法读取 .ignore，请检查权限和 UTF-8 编码";

pub(in crate::sync) fn is_ignore(name: &str) -> bool {
    name.eq_ignore_ascii_case(FILE)
}

pub(in crate::sync) fn rule_file(key: &str) -> bool {
    is_ignore(key.rsplit('/').next().unwrap())
}

// Keys are relative directory prefixes, including the trailing slash.
// Each sync job keeps one snapshot from capture through reconciliation.
#[derive(Default)]
pub(in crate::sync) struct Rules {
    matchers: BTreeMap<String, Gitignore>,
    // A clean online-only placeholder can no longer hydrate after a peer
    // replaces its revision. Reconcile that rule before using this subtree.
    pub deferred: BTreeMap<String, SyncError>,
}

impl Rules {
    pub fn load(
        &mut self,
        base: &Path,
        dir: &str,
        _repo: Option<uuid::Uuid>,
        mut report: Option<&mut ExclusionReport>,
    ) -> Result<()> {
        let path = base.join(dir).join(FILE);
        let clean = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(READ.into()),
            Ok(meta) if !meta.is_file() => return Err(".ignore 必须是文件，不能是目录".into()),
            #[cfg(windows)]
            Ok(meta) if is_link(&meta) => {
                drive::rule_placeholder(&path, &format!("{dir}{FILE}"), _repo)?
            }
            #[cfg(not(windows))]
            Ok(meta) if is_link(&meta) => return Err(UNSAFE),
            Ok(_) => false,
        };
        let result = fs::read_to_string(path)
            .map_err(|_| SyncError::from(READ))
            .and_then(|text| self.parse(dir, &text, report.as_deref_mut()));
        if clean
            && report.is_none()
            && let Err(error) = result
        {
            self.deferred.insert(dir.to_owned(), error);
            return Ok(());
        }
        result
    }

    pub(in crate::sync) fn parse(
        &mut self,
        dir: &str,
        text: &str,
        report: Option<&mut ExclusionReport>,
    ) -> Result<()> {
        let text = text.trim_start_matches('\u{feff}');
        let mut builder = GitignoreBuilder::new(".");
        builder
            .case_insensitive(cfg!(any(windows, target_os = "macos")))
            .map_err(|_| INVALID)?
            .allow_unclosed_class(false);
        for line in text.lines() {
            builder.add_line(None, line).map_err(|_| INVALID)?;
        }
        let matcher = builder.build().map_err(|_| INVALID)?;
        if !matcher.is_empty() {
            self.matchers.insert(dir.to_owned(), matcher);
        }
        if let Some(report) = report {
            let lines = text
                .lines()
                .filter(|l| !l.starts_with('#') && !l.trim_end_matches(' ').is_empty())
                .map(String::from)
                .collect();
            report.sources.insert(format!("{dir}{FILE}"), lines);
        }
        Ok(())
    }

    // The nearest rule file with a match wins, including a negation.
    // Use this directly only when the ancestors have already been checked.
    pub fn matches(&self, path: &str, is_dir: bool) -> bool {
        self.exclusion_source(path, is_dir).is_some()
    }

    // Keep the prefix of the winning rule so a directory move can tell
    // whether that rule travels with the excluded entry.
    pub(super) fn exclusion_source<'a>(&self, path: &'a str, is_dir: bool) -> Option<&'a str> {
        if (!is_dir && rule_file(path)) || (self.matchers.is_empty() && self.deferred.is_empty()) {
            return None;
        }
        for start in path.rmatch_indices('/').map(|(i, _)| i + 1).chain([0]) {
            let (dir, relative) = path.split_at(start);
            if self.deferred.contains_key(dir) {
                return Some(dir);
            }
            if let Some(matcher) = self.matchers.get(dir) {
                let result = matcher.matched(relative, is_dir);
                if !result.is_none() {
                    return result.is_ignore().then_some(dir);
                }
            }
        }
        None
    }

    // Flat cloud keys and history entries must respect directory pruning too.
    pub fn excludes(&self, key: &str) -> bool {
        let path = key.trim_end_matches('/');
        if self.matchers.is_empty() && self.deferred.is_empty() {
            return false;
        }
        path.match_indices('/')
            .any(|(i, _)| self.matches(&path[..i], true))
            || self.matches(path, key.ends_with('/'))
    }
}

#[derive(Default)]
#[cfg_attr(
    target_os = "macos",
    derive(serde::Serialize, serde::Deserialize, PartialEq)
)]
pub struct ExclusionReport {
    pub types: BTreeMap<String, usize>,
    pub sources: BTreeMap<String, Vec<String>>,
    pub skipped: usize,
}

impl ExclusionReport {
    pub fn scan(base: &Path, _drive_id: uuid::Uuid, repo: Option<uuid::Uuid>) -> Result<Self> {
        #[cfg(feature = "sandbox")]
        if crate::sandbox::check_tree(base)? != _drive_id {
            return Err(UNSAFE);
        }
        if base.canonicalize().map_err(|_| LOCAL)? != base {
            return Err(UNSAFE);
        }
        #[cfg(target_os = "macos")]
        if !cfg!(feature = "sandbox")
            || repo.is_some()
            || base.join(crate::sync::snapshot::DIR).is_dir()
        {
            if crate::sync::drive::id_for_root(base)? != _drive_id {
                return Err(UNSAFE);
            }
            let path = base
                .join(crate::sync::snapshot::DIR)
                .join("exclusions.json");
            return Ok(crate::sync::transfer::load(&path)?.unwrap_or_default());
        }
        let mut report = Self::default();
        super::scan(
            base,
            #[cfg(windows)]
            drive::placeholder,
            #[cfg(not(windows))]
            |_| Ok(false),
            repo,
            &Default::default(),
            Some(&mut report),
        )?;
        Ok(report)
    }

    pub(in crate::sync) fn count(&mut self, name: &str) {
        let kind = Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| !ext.is_empty())
            .map(|ext| format!(".{}", ext.to_lowercase()))
            .unwrap_or_else(|| "无扩展名".into());
        *self.types.entry(kind).or_default() += 1;
    }
}
