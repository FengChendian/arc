use super::*;
use sha2::{Digest, Sha256};

pub(in crate::sync) fn journal_key(prefix: &str, key: &str) -> String {
    let path = key.trim_end_matches('/');
    let direct = format!("{prefix}.arcsync/history/{path}.jsonl");
    if direct.len() <= 1023 {
        direct
    } else {
        format!(
            "{prefix}.arcsync/history-by-id/{}.jsonl",
            hex::encode(Sha256::digest(path.as_bytes()))
        )
    }
}
fn line(value: &impl Serialize) -> Result<String> {
    let mut s = serde_json::to_string(value).map_err(|_| BAD)?;
    s.push('\n');
    Ok(s)
}

async fn fetch(op: &Session, path: &str, tag: &str, len: u64, prefix: &str) -> Result<String> {
    let start = prefix.len() as u64;
    if start >= len || len > 5 * 1024 * 1024 * 1024 {
        return Err(BAD);
    }
    let bytes = op
        .read_with(path)
        .if_match(tag)
        .range(start..len)
        .await
        .map_err(remote)?
        .to_bytes();
    if bytes.len() as u64 != len - start {
        return Err(BAD);
    }
    let mut raw = String::from(prefix);
    raw.push_str(std::str::from_utf8(&bytes).map_err(|_| BAD)?);
    if !raw.ends_with('\n') {
        return Err(BAD);
    }
    Ok(raw)
}

// OSS compares the byte position. S3 must replace the complete log conditionally.
async fn append(
    op: &Session,
    path: &str,
    prev: &str,
    tag: Option<&str>,
    suffix: &str,
) -> Result<String> {
    let outcome = if let Some(oss) = &op.oss {
        oss.append(op, path, prev.len() as u64, suffix.as_bytes().to_vec())
            .await
    } else {
        let put = op.write_with(path, [prev, suffix].concat().into_bytes());
        let result = match tag {
            None if prev.is_empty() => put.if_not_exists(true).await,
            Some(t) => put.if_match(t).await,
            _ => return Err(BAD),
        };
        result.map(|_| ()).map_err(|e| match remote(e) {
            CONFLICT => RETRY,
            other => other,
        })
    };
    // Receipt loss may mean success. Never resend at a freshly discovered position.
    if let Err(e) = outcome
        && !matches!(e, SyncError::Network | RETRY)
    {
        return Err(e);
    }
    let Some(obj) = op.object(path).await? else {
        return Err(outcome.err().unwrap_or(SyncError::Network));
    };
    let (new_tag, len) = obj.version;
    if len != (prev.len() + suffix.len()) as u64 {
        return Err(outcome.err().unwrap_or(RETRY));
    }
    if outcome.is_err() && fetch(op, path, &new_tag, len, prev).await? != [prev, suffix].concat() {
        return Err(RETRY);
    }
    Ok(new_tag)
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Root {
    schema: u32,
    repo: Uuid,
    owner: Uuid,
    backend: String,
    ready: bool,
}
pub(in crate::sync) async fn project(
    op: &Session,
    b: &mut Binding,
    has_logs: bool,
) -> Result<bool> {
    let path = format!("{}.arcsync/project.jsonl", b.prefix);
    let backend = if op.oss.is_some() {
        "oss-append"
    } else {
        "s3-cas"
    };
    let (repo, indexing) = if let Some(o) = op.object(&path).await? {
        if o.version.1 > 4096 {
            return Err(BAD);
        }
        let raw = fetch(op, &path, &o.version.0, o.version.1, "").await?;
        let rows: Vec<Root> = raw
            .lines()
            .map(|l| serde_json::from_str(l).map_err(|_| BAD))
            .collect::<Result<_>>()?;
        let root = rows.first().ok_or(BAD)?;
        if root.schema != 1
            || root.backend != backend
            || rows.len() > 2
            || root.ready
            || rows.get(1).is_some_and(|r| {
                !r.ready
                    || r.owner != root.owner
                    || r.repo != root.repo
                    || r.backend != backend
                    || r.schema != 1
            })
        {
            return Err(BAD);
        }
        if rows.len() == 1 && root.owner != b.drive_id {
            return Err("云端项目尚在建立索引，请先在创建它的设备完成同步".into());
        }
        (root.repo, rows.len() == 1)
    } else {
        if !b.initializing || b.repo.is_some() || has_logs {
            return Err(BAD);
        }
        let root = Root {
            schema: 1,
            repo: Uuid::new_v4(),
            owner: b.drive_id,
            backend: backend.into(),
            ready: false,
        };
        append(op, &path, "", None, &line(&root)?).await?;
        (root.repo, true)
    };
    if b.repo.is_some_and(|r| r != repo) {
        return Err(BAD);
    }
    if b.repo.is_none() {
        b.repo = Some(repo);
        b.save_snapshot()?
    }
    Ok(indexing)
}
pub(in crate::sync) async fn ready(op: &Session, b: &Binding) -> Result<()> {
    let path = format!("{}.arcsync/project.jsonl", b.prefix);
    let root = Root {
        schema: 1,
        repo: b.repo.ok_or(BAD)?,
        owner: b.drive_id,
        backend: if op.oss.is_some() {
            "oss-append"
        } else {
            "s3-cas"
        }
        .into(),
        ready: false,
    };
    let first = line(&root)?;
    let o = op.object(&path).await?.ok_or(BAD)?;
    if fetch(op, &path, &o.version.0, o.version.1, "").await? != first {
        return Err(BAD);
    }
    if op.oss.is_none() {
        // Only the initializer may touch this unfinished record. Both writes
        // must be refused. Same bytes keep the project unready on broken endpoints.
        for create in [true, false] {
            let put = op.write_with(&path, first.clone().into_bytes());
            let attempt = if create {
                put.if_not_exists(true).await
            } else {
                put.if_match("\"arc-must-reject-this-etag\"").await
            };
            match attempt {
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::AlreadyExists | ErrorKind::ConditionNotMatch
                    ) => {}
                Err(e) => return Err(remote(e)),
                Ok(_) => return Err("存储服务忽略条件写入，无法安全启用多端同步".into()),
            }
        }
    }
    append(
        op,
        &path,
        &first,
        Some(&o.version.0),
        &line(&Root {
            ready: true,
            ..root
        })?,
    )
    .await?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct Row {
    repo: Uuid,
    key: String,
    #[serde(flatten)]
    event: Event,
}
pub(in crate::sync) struct Log {
    pub graph: Graph,
    pub path: String,
    pub repo: Uuid,
    pub other_kind_active: bool,
    pub other_key: Option<String>,
}

fn active(graph: &Graph) -> bool {
    graph.pending.is_some()
        || graph
            .head
            .as_ref()
            .is_some_and(|h| !h.step.content.deleted())
}

// "item" and "item/" deliberately share a CAS/append position. Preserve the
// existing journal and validate each kind's ancestry separately. A new kind
// must never take over while the other has a live head or unfinished write.
fn replay(raw: &str, repo: Uuid, key: &str) -> Result<(Graph, Graph)> {
    let mut graph = Graph::default();
    let mut other = Graph::default();
    for line in raw.lines() {
        let row: Row = serde_json::from_str(line).map_err(|_| BAD)?;
        if row.repo != repo {
            return Err(BAD);
        }
        if row.key == key {
            if active(&other) {
                return Err(BAD);
            }
            graph.apply(key, row.event)?;
        } else if row.key.trim_end_matches('/') == key.trim_end_matches('/')
            && row.key.ends_with('/') != key.ends_with('/')
            && !row.key.ends_with("//")
        {
            if active(&graph) {
                return Err(BAD);
            }
            other.apply(&row.key, row.event)?;
        } else {
            return Err(BAD);
        }
    }
    Ok((graph, other))
}

#[test]
fn journal_kind_switch_requires_a_committed_tombstone() {
    let repo = Uuid::new_v4();
    let device = Uuid::new_v4();
    let prepare = |key: &str, content| {
        let intent = Intent {
            op: Uuid::new_v4(),
            device,
            base: None,
            before: None,
            copy: None,
            steps: vec![Step::new(content, vec![], device)],
        };
        let commit = Event::Commit {
            op: intent.op,
            rev: intent.steps[0].rev,
            etag: Some("v".into()),
        };
        let encode = |event| {
            line(&Row {
                repo,
                key: key.into(),
                event,
            })
            .unwrap()
        };
        (encode(Event::Prepare { intent }), encode(commit))
    };
    let (dir, commit) = prepare("item/", Content::Dir);
    let (file, _) = prepare(
        "item",
        Content::File {
            size: 1,
            sha256: "a".repeat(64),
        },
    );
    for raw in [&dir, &format!("{dir}{commit}")] {
        assert!(active(&replay(raw, repo, "item").unwrap().1));
        for key in ["item", "item/"] {
            assert_eq!(replay(&format!("{raw}{file}"), repo, key).unwrap_err(), BAD);
        }
    }
    assert_eq!(replay(&dir, repo, "other").unwrap_err(), BAD);
    assert_eq!(replay(&dir, Uuid::new_v4(), "item").unwrap_err(), BAD);
}

pub(in crate::sync) async fn read_log(
    op: &Session,
    prefix: &str,
    repo: Uuid,
    t: &mut Track,
    stat: Option<&remote::Object>,
) -> Result<Log> {
    let path = journal_key(prefix, &t.key);
    let raw = match stat {
        None if t.seen.is_empty() && t.base.is_none() => String::new(),
        None => return Err(BAD),
        Some(o) => {
            let (tag, len) = &o.version;
            if *len < t.seen.len() as u64 || *len == 0 {
                return Err(BAD);
            }
            if *len == t.seen.len() as u64 {
                if t.seen_tag.as_ref() != Some(tag) {
                    return Err(BAD);
                }
                t.seen.clone()
            } else if op.oss.is_some() {
                fetch(op, &path, tag, *len, &t.seen).await?
            } else {
                let raw = fetch(op, &path, tag, *len, "").await?;
                if !raw.starts_with(&t.seen) {
                    return Err(BAD);
                }
                raw
            }
        }
    };
    let (graph, other) = replay(&raw, repo, &t.key)?;
    let other_key = (other.head.is_some() || other.pending.is_some()).then(|| {
        t.key
            .strip_suffix('/')
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/", t.key))
    });
    t.seen_rev = if graph.pending.is_none() {
        graph.rev()
    } else {
        None
    };
    t.seen = raw;
    t.seen_tag = stat.map(|o| o.version.0.clone());
    Ok(Log {
        graph,
        path,
        repo,
        other_kind_active: active(&other),
        other_key,
    })
}
impl Log {
    // Import missing ancestors in parent-first order. Reusing an old name
    // (A -> B -> A) must retain its tombstone without duplicating shared nodes.
    pub(in crate::sync) fn inherit(&self, source: &Track, rev: Uuid) -> Result<Vec<Step>> {
        let (graph, _) = replay(&source.seen, self.repo, &source.key)?;
        if graph.rev() != Some(rev) || graph.head != source.base || graph.pending.is_some() {
            return Err(RETRY);
        }
        let mut todo = vec![(rev, false)];
        let mut added = BTreeSet::new();
        let mut steps = vec![];
        while let Some((id, visited)) = todo.pop() {
            if added.contains(&id) {
                continue;
            }
            let step = graph.nodes.get(&id).ok_or(BAD)?;
            if let Some(existing) = self.graph.nodes.get(&id) {
                if existing != step {
                    return Err(BAD);
                }
            } else if visited {
                added.insert(id);
                steps.push(step.clone())
            } else {
                todo.push((id, true));
                todo.extend(step.parents.iter().map(|p| (*p, false)));
            }
        }
        Ok(steps)
    }

    pub(in crate::sync) async fn index(
        &mut self,
        op: &Session,
        t: &mut Track,
        object: &str,
        intent: Intent,
        tag: &str,
    ) -> Result<()> {
        let size = intent.steps.last().ok_or(BAD)?.content.size();
        let original = op.object(object).await?;
        if self.graph.head.is_some()
            || original.is_none_or(|o| o.version.0 != tag || o.version.1 != size)
        {
            return Err(RETRY);
        }
        self.add(
            op,
            t,
            Event::Meta {
                intent,
                etag: Some(tag.into()),
            },
        )
        .await
    }
    pub(super) async fn add(&mut self, op: &Session, t: &mut Track, event: Event) -> Result<()> {
        if self.other_kind_active {
            return Err(RETRY);
        }
        let suffix = line(&Row {
            repo: self.repo,
            key: t.key.clone(),
            event: event.clone(),
        })?;
        self.graph.apply(&t.key, event)?;
        let tag = append(op, &self.path, &t.seen, t.seen_tag.as_deref(), &suffix).await?;
        t.seen_rev = if self.graph.pending.is_none() {
            self.graph.rev()
        } else {
            None
        };
        t.seen.push_str(&suffix);
        t.seen_tag = Some(tag);
        Ok(())
    }
}
pub(in crate::sync) async fn discover(
    op: &Session,
    prefix: &str,
    path: &str,
    o: &remote::Object,
    repo: Uuid,
) -> Result<String> {
    let data = fetch(op, path, &o.version.0, o.version.1, "").await?;
    let row: Row = serde_json::from_str(data.lines().next_back().ok_or(BAD)?).map_err(|_| BAD)?;
    Track::new(&row.key).check()?;
    if row.repo != repo || journal_key(prefix, &row.key) != path {
        return Err(BAD);
    }
    Ok(row.key)
}
