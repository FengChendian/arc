//! Per-path, append-only metadata. Only committed heads represent cloud bytes.
use super::*;
mod export;
mod journal;
mod publish;
mod store;
pub(super) use journal::{Log, discover, journal_key, project, read_log, ready};
pub(super) use publish::{Dispatch, publish, recover};
pub(super) use store::Track;

pub(super) const BAD: SyncError =
    SyncError::Message("版本日志不完整或与文件不符，已停止覆盖，请核对云端和本地同步记录");
pub(super) const WAIT: SyncError = SyncError::Message("此路径有未完成的写入，请先让原设备恢复同步");
pub(super) const RETRY: SyncError = SyncError::Message("云端版本刚刚更新，需重新检查");
pub(super) const UNCERTAIN: SyncError =
    SyncError::Message("写入结果尚未确定，已暂停该路径，请核对后恢复");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Content {
    File { sha256: String, size: u64 },
    Dir,
    Deleted,
}
impl Content {
    pub fn size(&self) -> u64 {
        match self {
            Self::File { size, .. } => *size,
            _ => 0,
        }
    }
    pub fn digest(&self) -> &str {
        match self {
            Self::File { sha256, .. } => sha256,
            _ => "",
        }
    }
    pub fn deleted(&self) -> bool {
        *self == Self::Deleted
    }
    fn valid(&self, key: &str) -> bool {
        match self {
            Self::File { sha256, .. } => {
                !key.ends_with('/')
                    && sha256.len() == 64
                    && sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            }
            Self::Dir => key.ends_with('/'),
            Self::Deleted => true,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Rename {
    pub key: String,
    pub rev: Uuid,
    pub etag: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<Rename>,
    pub rev: Uuid,
    pub parents: Vec<Uuid>,
    pub device: Uuid,
    pub at: String,
    #[serde(flatten)]
    pub content: Content,
}
impl Step {
    pub fn new(content: Content, parents: Vec<Uuid>, device: Uuid) -> Self {
        Self {
            renamed_from: None,
            rev: Uuid::new_v4(),
            parents,
            device,
            at: jiff::Timestamp::now().to_string(),
            content,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Head {
    pub step: Step,
    pub etag: Option<String>,
}
impl Head {
    pub fn live(&self) -> Option<Version> {
        Some(Version {
            digest: self.step.content.digest().into(),
            size: self.step.content.size(),
            etag: self.etag.clone()?,
            modified: None,
        })
    }
    pub fn matches(&self, object: Option<&remote::Object>) -> bool {
        match (self.live(), object) {
            (None, None) => true,
            (Some(v), Some(o)) => v.etag == o.version.0 && v.size == o.version.1,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Intent {
    pub op: Uuid,
    pub device: Uuid,
    pub base: Option<Uuid>,
    pub before: Option<String>,
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    Prepare {
        #[serde(flatten)]
        intent: Intent,
    },
    Commit {
        op: Uuid,
        rev: Uuid,
        etag: Option<String>,
    },
    Abort {
        op: Uuid,
    },
    Meta {
        #[serde(flatten)]
        intent: Intent,
        etag: Option<String>,
    },
}
#[derive(Default, Debug)]
pub(super) struct Graph {
    pub head: Option<Head>,
    pub pending: Option<Intent>,
    pub nodes: BTreeMap<Uuid, Step>,
    pub(super) used: BTreeSet<Uuid>,
    // Receipts for earlier publications allow recovery even if another
    // device advanced the head while this device was offline.
    pub receipts: BTreeMap<Uuid, Head>,
}
impl Graph {
    // An offline peer may have missed several renames and edits. Match a
    // previously accepted revision along this file's lineage, never across
    // a tombstone, an unrelated name's history or an ambiguous merge.
    pub fn origin(&self, tracks: &BTreeMap<String, Track>) -> Option<String> {
        let mut step = &self.head.as_ref()?.step;
        let mut source: Option<&Rename> = None;
        while !step.content.deleted() {
            if let Some(src) = source
                && let Some(base) = tracks.get(&src.key).and_then(|t| t.base.as_ref())
                && &base.step == step
                && (step.rev != src.rev || base.etag.as_ref() == Some(&src.etag))
            {
                return Some(src.key.clone());
            }
            let parent = if let Some(src) = &step.renamed_from {
                source = Some(src);
                src.rev
            } else if let [parent] = step.parents.as_slice() {
                *parent
            } else {
                return None;
            };
            step = self.nodes.get(&parent)?;
        }
        None
    }

    pub fn rev(&self) -> Option<Uuid> {
        self.head.as_ref().map(|h| h.step.rev)
    }
    pub fn tag(&self) -> Option<String> {
        self.head.as_ref().and_then(|h| h.etag.clone())
    }
    fn validate(&self, key: &str, i: &Intent) -> Result<()> {
        if self.pending.is_some()
            || self.used.contains(&i.op)
            || i.base != self.rev()
            || i.before != self.tag()
            || i.steps.is_empty()
        {
            return Err(BAD);
        }
        let mut added = BTreeMap::new();
        for s in &i.steps {
            if let Some(src) = &s.renamed_from {
                Track::new(&src.key).check()?;
                if src.etag.is_empty()
                    || s.content.deleted()
                    || src.key.ends_with('/') != key.ends_with('/')
                    || s.parents.last() != Some(&src.rev)
                    || added
                        .get(&src.rev)
                        .copied()
                        .or_else(|| self.nodes.get(&src.rev).map(|s| &s.content))
                        != Some(&s.content)
                {
                    return Err(BAD);
                }
            }
            if !s.content.valid(key)
                || s.parents.len() > 2
                || s.parents.windows(2).any(|p| p[0] == p[1])
                || s.parents
                    .iter()
                    .any(|p| !added.contains_key(p) && !self.nodes.contains_key(p))
                || self.nodes.contains_key(&s.rev)
                || added.insert(s.rev, &s.content).is_some()
            {
                return Err(BAD);
            }
        }
        // All new nodes and the previous cloud tip must be ancestors of the new tip.
        let mut needed = BTreeSet::from([i.steps.last().unwrap().rev]);
        for s in i.steps.iter().rev() {
            if !needed.remove(&s.rev) {
                return Err(BAD);
            }
            needed.extend(s.parents.iter().copied());
        }
        if self.rev().is_some_and(|r| !needed.contains(&r)) {
            return Err(BAD);
        }
        Ok(())
    }
    fn finish(&mut self, i: Intent, etag: Option<String>) -> Result<()> {
        let step = i.steps.last().ok_or(BAD)?.clone();
        if step.content.deleted() != etag.is_none() || etag.as_ref().is_some_and(String::is_empty) {
            return Err(BAD);
        }
        self.nodes.extend(i.steps.into_iter().map(|s| (s.rev, s)));
        let head = Head { step, etag };
        self.receipts.insert(head.step.rev, head.clone());
        self.head = Some(head);
        Ok(())
    }
    fn apply(&mut self, key: &str, event: Event) -> Result<()> {
        match event {
            Event::Prepare { intent } => {
                self.validate(key, &intent)?;
                self.used.insert(intent.op);
                self.pending = Some(intent);
            }
            Event::Abort { op } => {
                self.pending.take().filter(|i| i.op == op).ok_or(BAD)?;
            }
            Event::Commit { op, rev, etag } => {
                let i = self
                    .pending
                    .take()
                    .filter(|i| i.op == op && i.steps.last().unwrap().rev == rev)
                    .ok_or(BAD)?;
                self.finish(i, etag)?;
            }
            Event::Meta { intent, etag } => {
                self.validate(key, &intent)?;
                if let Some(h) = &self.head
                    && (h.etag != etag || h.step.content != intent.steps.last().unwrap().content)
                {
                    return Err(BAD);
                }
                self.used.insert(intent.op);
                self.finish(intent, etag)?;
            }
        }
        Ok(())
    }
    pub fn decide(&self, t: &Track) -> Result<Plan> {
        if self.pending.is_some() {
            return Err(WAIT);
        }
        // The committed cloud tips form one chain (validate enforces this).
        // A local uncommitted suffix branches only from its actual base.
        if let Some(base) = &t.base
            && self.nodes.get(&base.step.rev) != Some(&base.step)
        {
            return Err(BAD);
        }
        let Some(last) = t.pending.last() else {
            return Ok(if t.base == self.head {
                Plan::Idle
            } else {
                Plan::Pull
            });
        };
        for step in &t.pending {
            if let Some(saved) = self.nodes.get(&step.rev)
                && step != saved
            {
                return Err(BAD);
            }
        }
        if self.nodes.contains_key(&last.rev) {
            return Ok(Plan::Pull);
        }
        if t.base == self.head {
            return Ok(Plan::Push);
        }
        if self
            .head
            .as_ref()
            .is_some_and(|h| last.content == h.step.content)
        {
            Ok(Plan::Merge)
        } else {
            Ok(Plan::Conflict)
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Plan {
    Idle,
    Pull,
    Push,
    Merge,
    Conflict,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Both,
    Local,
    Cloud,
    Recover,
    Download,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Conflict {
    pub local: Step,
    pub remote: Step,
    pub copy: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub key: String,
    pub local: Uuid,
    pub remote: Uuid,
    pub choice: Choice,
}
