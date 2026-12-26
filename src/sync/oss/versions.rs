//! OSS V4 has no If-Match on PutObject. A versioned write must extend the
//! exact history we inspected. Never delete a version to undo a racing write.
use super::*;

#[derive(PartialEq, Eq)]
pub(in crate::sync) enum WriteGuard {
    CreateOnly,
    Journal,
    Versioned(Option<Revision>),
}

#[derive(PartialEq, Eq)]
pub(in crate::sync) struct Revision {
    id: String,
    tag: Option<String>, // None is a delete marker, distinct from no history.
}

impl Client {
    pub(in crate::sync) async fn prepare(
        &self,
        op: &Session,
        key: &str,
        base: Option<&str>,
    ) -> Result<WriteGuard> {
        match self.check_versioning(op).await? {
            Mode::Unversioned if base.is_some() => {
                Err("此 OSS 桶未开启版本控制，无法安全覆盖已有文件".into())
            }
            Mode::Unversioned => Ok(WriteGuard::CreateOnly),
            Mode::Enabled => {
                let latest = self.history(op, key).await?.into_iter().next();
                if latest.as_ref().and_then(|r| r.tag.as_deref()) != base {
                    return Err(CONFLICT);
                }
                Ok(WriteGuard::Versioned(latest))
            }
        }
    }

    async fn history(&self, op: &Session, key: &str) -> Result<Vec<Revision>> {
        let url = format!(
            "{}?versions&prefix={}&max-keys=2",
            self.root,
            percent_encode_path(key)
        );
        let res = self.send(op, Request::get(url), vec![]).await?;
        match res.status().as_u16() {
            200 => history(&res.body().to_bytes(), &op.storage.bucket, key),
            401 | 403 => Err("无法读取 OSS 文件版本，请检查 oss:ListObjectVersions 权限".into()),
            408 | 429 | 500..=599 => Err(SyncError::Network),
            _ => Err("无法读取 OSS 文件版本，已停止上传".into()),
        }
    }
}

impl WriteGuard {
    pub(in crate::sync) fn condition(&self, request: Builder) -> Builder {
        match self {
            Self::CreateOnly => request.header("x-oss-forbid-overwrite", "true"),
            Self::Journal | Self::Versioned(_) => request,
        }
    }

    pub(in crate::sync) async fn verify(
        &self,
        client: &Client,
        op: &Session,
        key: &str,
        headers: &http::HeaderMap,
        tag: &str,
    ) -> Result<()> {
        let Self::Versioned(before) = self else {
            return Ok(());
        };
        // The write may already be visible. Never silently retry a failed verification.
        let uncertain =
            SyncError::Message("文件已提交，但无法核实 OSS 版本，请检查云端历史版本后重试");
        let id = headers
            .get("x-oss-version-id")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && *v != "null")
            .ok_or(uncertain)?;
        let versions = client.history(op, key).await.map_err(|_| uncertain)?;
        let latest = versions.first().ok_or(uncertain)?;
        if latest.id != id {
            return Err(CONFLICT);
        }
        if latest.tag.as_deref() != Some(tag) {
            return Err(uncertain);
        }
        if versions.get(1) != before.as_ref() {
            return Err(
                "上传期间发生冲突，本次写入已成为最新版本，请在 OSS 历史版本中核对并合并另一份改动"
                    .into(),
            );
        }
        Ok(())
    }
}

// ListObjectVersions sorts keys alphabetically and versions newest first.
// A prefix can also return siblings (a.txt.bak) or children of a directory.
fn history(data: &[u8], bucket: &str, key: &str) -> Result<Vec<Revision>> {
    use quick_xml::{Reader, events::Event};
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Page {
        name: String,
        prefix: String,
        max_keys: usize,
        is_truncated: bool,
        #[serde(default)]
        key_marker: String,
        #[serde(default)]
        version_id_marker: String,
        #[serde(default)]
        delimiter: String,
        #[serde(rename = "NextKeyMarker")]
        _next_key: Option<String>,
        #[serde(rename = "NextVersionIdMarker")]
        _next_id: Option<String>,
        #[serde(rename = "$value", default)]
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    enum Entry {
        Version(Item),
        DeleteMarker(Item),
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Item {
        key: String,
        version_id: String,
        is_latest: bool,
        #[serde(rename = "ETag")]
        tag: Option<String>,
    }
    let invalid = SyncError::Message("OSS 文件版本列表异常，已停止上传");
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event().map_err(|_| invalid)? {
            Event::Decl(_) | Event::Comment(_) => continue,
            Event::Start(e) if e.name().as_ref() == "ListVersionsResult" => break,
            _ => return Err(invalid),
        }
    }
    let page: Page = quick_xml::de::from_reader(data).map_err(|_| invalid)?;
    if page.name != bucket
        || page.prefix != key
        || page.max_keys != 2
        || !page.key_marker.is_empty()
        || !page.version_id_marker.is_empty()
        || !page.delimiter.is_empty()
        || page.entries.len() > 2
        || (page.is_truncated && page.entries.len() < 2)
    {
        return Err(invalid);
    }
    let mut versions = Vec::new();
    for (i, entry) in page.entries.into_iter().enumerate() {
        let item = match entry {
            Entry::Version(item) if item.tag.as_ref().is_some_and(|t| !t.is_empty()) => item,
            Entry::DeleteMarker(item) if item.tag.is_none() => item,
            _ => return Err(invalid),
        };
        if !item.key.starts_with(key) {
            return Err(invalid);
        }
        if item.key != key {
            continue;
        }
        if versions.len() != i
            || item.is_latest != (i == 0)
            || item.version_id.is_empty()
            || versions
                .first()
                .is_some_and(|v: &Revision| v.id == item.version_id)
        {
            return Err(invalid);
        }
        versions.push(Revision {
            id: item.version_id,
            tag: item.tag,
        });
    }
    Ok(versions)
}
