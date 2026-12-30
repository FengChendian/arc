use super::store::Flight;
use super::*;

pub(in crate::sync) struct Dispatch<'a> {
    track: &'a mut Track,
    dir: &'a Path,
    log: &'a Log,
    pub digest: &'a str,
}
impl Dispatch<'_> {
    // Persist this boundary before the one request that makes the bytes visible.
    pub async fn send(&mut self, op: &Session) -> Result<()> {
        let stat = op.object(&self.log.path).await?.ok_or(BAD)?;
        if self.track.seen_tag.as_ref() != Some(&stat.version.0)
            || self.track.seen.len() as u64 != stat.version.1
        {
            return Err(RETRY);
        }
        let f = self.track.flight.as_mut().ok_or(BAD)?;
        if f.sent || self.log.graph.pending.as_ref().map(|i| i.op) != Some(f.op) {
            return Err(UNCERTAIN);
        }
        f.sent = true;
        self.track.save(self.dir)
    }
}

fn before(g: &Graph, obj: Option<&remote::Object>) -> bool {
    g.head.as_ref().map_or(obj.is_none(), |h| h.matches(obj))
}
async fn confirm(
    io: &Transfer<'_>,
    object: &str,
    target: &Content,
    stat: Option<&remote::Object>,
) -> Result<bool> {
    Ok(match (target, stat) {
        (Content::Deleted, None) => true,
        (Content::Dir, Some(o)) => o.version.1 == 0,
        (Content::File { sha256, size }, Some(o)) if o.version.1 == *size => {
            io.remote_digest(object, &o.version.0, *size).await? == *sha256
        }
        _ => false,
    })
}

pub(in crate::sync) async fn recover(
    io: &Transfer<'_>,
    object: &str,
    dir: &Path,
    t: &mut Track,
    log: &mut Log,
    device: Uuid,
    manual: bool,
) -> Result<()> {
    if let Some(i) = log.graph.pending.clone() {
        let owned = i.device == device && t.flight.as_ref().is_some_and(|f| f.op == i.op);
        t.blocked = Some(i.clone());
        t.save(dir)?;
        if !owned && !manual {
            return Err(WAIT);
        }
        let stat = io.op.object(object).await?;
        let last = i.steps.last().ok_or(BAD)?;
        // A durable copy receipt lets the owner finish a lost commit without
        // downloading the destination to hash it again.
        let copied = owned
            && last.renamed_from.is_some()
            && stat.as_ref().is_some_and(|o| {
                t.flight.as_ref().and_then(|f| f.copied_etag.as_ref()) == Some(&o.version.0)
                    && o.version.1 == last.content.size()
            });
        let event = if copied || confirm(io, object, &last.content, stat.as_ref()).await? {
            Event::Commit {
                op: i.op,
                rev: last.rev,
                etag: stat.map(|o| o.version.0),
            }
        } else if before(&log.graph, stat.as_ref())
            && (manual || t.flight.as_ref().is_some_and(|f| !f.sent))
        {
            Event::Abort { op: i.op }
        } else {
            return Err(UNCERTAIN);
        };
        log.add(io.op, t, event).await?;
    }
    // An earlier PUT or metadata append may have succeeded before the local
    // checkpoint. Remove only the confirmed prefix, never newer local edits.
    if let Some((n, h)) = t.pending.iter().enumerate().rev().find_map(|(n, s)| {
        log.graph
            .receipts
            .get(&s.rev)
            .filter(|h| h.step == *s)
            .map(|h| (n, h))
    }) {
        t.base = Some(h.clone());
        t.pending.drain(..=n);
    }
    t.flight = None;
    t.blocked = None;
    Ok(())
}

pub(in crate::sync) async fn publish(
    io: &Transfer<'_>,
    object: &str,
    path: &Path,
    dir: &Path,
    t: &mut Track,
    log: &mut Log,
    intent: Intent,
) -> Result<Head> {
    let target = intent.steps.last().ok_or(BAD)?.clone();
    let op = intent.op;
    let original = io.op.object(object).await?;
    t.flight = Some(Flight {
        op,
        sent: false,
        copied_etag: None,
    });
    t.save(dir)?;
    if !before(&log.graph, original.as_ref()) {
        return Err(RETRY);
    } else if log
        .graph
        .head
        .as_ref()
        .map_or(target.content.deleted(), |h| {
            h.step.content == target.content
        })
    {
        log.add(
            io.op,
            t,
            Event::Meta {
                intent,
                etag: log.graph.tag(),
            },
        )
        .await?;
    } else {
        io.control.check()?;
        log.add(
            io.op,
            t,
            Event::Prepare {
                intent: intent.clone(),
            },
        )
        .await?;
        t.save(dir)?;
        if !before(&log.graph, io.op.object(object).await?.as_ref()) {
            return Err(BAD);
        }
        let mut d = Dispatch {
            track: t,
            dir,
            log,
            digest: target.content.digest(),
        };
        let result: Result<Option<String>> = async {
            match &target.content {
                Content::Deleted => {
                    if local::exists_key(path, &d.track.key)? {
                        return Err(DRIVE_BUSY);
                    }
                    let tag = intent.before.as_deref().ok_or(BAD)?;
                    d.send(io.op).await?;
                    if let Some(oss) = &io.op.oss {
                        oss.delete_owned(io.op, object, &d).await?
                    } else {
                        io.op
                            .delete_with(object)
                            .if_match(tag)
                            .await
                            .map_err(remote)?
                    }
                    Ok(None)
                }
                Content::Dir => {
                    d.send(io.op).await?;
                    Ok(Some(io.op.create_marker(object).await?))
                }
                Content::File { size, .. } if target.renamed_from.is_some() => {
                    let src = target.renamed_from.as_ref().ok_or(BAD)?;
                    let prefix = object.strip_suffix(&d.track.key).ok_or(BAD)?;
                    let source = format!("{prefix}{}", src.key);
                    if intent.before.is_some()
                        || !io
                            .op
                            .object(&source)
                            .await?
                            .is_some_and(|o| o.version.0 == src.etag && o.version.1 == *size)
                    {
                        return Err(RETRY);
                    }
                    let tag = io
                        .copy_file(object, &source, &src.etag, *size, &mut d)
                        .await?;
                    d.track.flight.as_mut().ok_or(BAD)?.copied_etag = Some(tag.clone());
                    d.track.save(dir)?;
                    Ok(Some(tag))
                }
                Content::File { .. } => Ok(Some(
                    io.write_file(object, path, intent.before.as_deref(), None, Some(&mut d))
                        .await?
                        .etag,
                )),
            }
        }
        .await;
        let etag = match result {
            Ok(tag) => tag,
            Err(e) => {
                if t.flight.as_ref().is_some_and(|f| !f.sent) {
                    log.add(io.op, t, Event::Abort { op }).await?;
                    t.flight = None;
                    t.save(dir)?;
                }
                return Err(e);
            }
        };
        let actual = io.op.object(object).await?;
        if !(Head {
            step: target.clone(),
            etag: etag.clone(),
        })
        .matches(actual.as_ref())
        {
            return Err(UNCERTAIN);
        }
        log.add(
            io.op,
            t,
            Event::Commit {
                op,
                rev: target.rev,
                etag,
            },
        )
        .await?;
    }
    let h = log.graph.head.clone().ok_or(BAD)?;
    t.flight = None;
    t.applying = Some(h.clone());
    t.save(dir)?;
    Ok(h)
}
