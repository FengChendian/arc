use super::*;
pub(super) fn run<T>(storage: &Storage, f: impl AsyncFnOnce(Session) -> Result<T>) -> Result<T> {
    let storage = storage.authorized()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "无法启动网络服务")?
        .block_on(async { f(Session::new(storage)?).await })
}

// Each entry owns one top-level prefix. Never treat the whole bucket as a project.
pub fn directories(storage: &Storage) -> Result<Vec<String>> {
    run(storage, async |op| {
        let mut names = BTreeSet::new();
        let mut listing = op.lister("/").await.map_err(remote)?;
        while let Some(item) = listing.next().await {
            let item = item.map_err(remote)?;
            if let Some(name) = item.path().strip_suffix('/')
                && valid_component(name)
            {
                names.insert(name.to_owned());
            }
        }
        Ok(names.into_iter().collect())
    })
}

use http::{Request, Response};
use opendal::{Buffer, HttpBody, HttpTransport, HttpTransporter};

pub(super) struct Session {
    operator: Operator,
    pub storage: Storage,
}
impl std::ops::Deref for Session {
    type Target = Operator;
    fn deref(&self) -> &Operator {
        &self.operator
    }
}
impl Session {
    fn new(storage: Storage) -> Result<Self> {
        let op = cloud::operator(&storage).map_err(remote)?;
        let ctx = op
            .context()
            .with_http_transport(HttpTransporter::new(CheckedLists(
                op.context().http_transport().clone(),
            )));
        Ok(Self {
            operator: op.with_context(ctx),
            storage,
        })
    }
    pub async fn objects(
        &self,
        prefix: &str,
        rules: &local::Rules,
        control: &job::Control,
    ) -> Result<Objects> {
        let mut objects = Objects::new();
        let mut listing = self
            .lister_with(prefix)
            .recursive(true)
            .await
            .map_err(remote)?;
        while let Some(item) = listing.next().await {
            control.check()?;
            let item = item.map_err(remote)?;
            let key = item.path().strip_prefix(prefix).ok_or(UNSAFE)?;
            if key.is_empty() || snapshot::reserved(key) || rules.excludes(key) {
                continue;
            }
            let path = key.strip_suffix('/').unwrap_or(key);
            if !path.split('/').all(valid_component) {
                return Err(UNSAFE);
            }
            let meta = item.metadata();
            let tag = meta
                .etag()
                .filter(|s| !s.is_empty())
                .ok_or("云端未返回文件版本，无法安全同步")?;
            if objects
                .insert(key.to_owned(), (tag.to_owned(), meta.content_length()))
                .is_some()
            {
                return Err(SyncError::InvalidListing);
            }
        }
        Ok(objects)
    }
}
pub(super) type Objects = BTreeMap<String, (String, u64)>;

// The S3 decoder defaults missing Contents to an empty list. Validate the
// envelope of every page before an empty result can authorize any deletion.
struct CheckedLists(HttpTransporter);
impl HttpTransport for CheckedLists {
    async fn fetch(&self, req: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        let list = req.method() == http::Method::GET
            && req
                .uri()
                .query()
                .is_some_and(|q| q.split('&').any(|s| s == "list-type=2"));
        let grouped = req.uri().query().is_some_and(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .any(|(k, v)| k == "delimiter" && !v.is_empty())
        });
        let response = self.0.fetch(req).await?;
        if !list || !response.status().is_success() {
            return Ok(response);
        }
        let (parts, mut body) = response.into_parts();
        let data = body.to_buffer().await?;
        if !valid_page(&data.to_bytes(), grouped) {
            return Err(
                opendal::Error::new(ErrorKind::Unexpected, "InvalidListResponse")
                    .set_source(SyncError::InvalidListing),
            );
        }
        let size = data.len() as u64;
        Ok(Response::from_parts(
            parts,
            HttpBody::new(futures_lite::stream::once(Ok(data)), Some(size)),
        ))
    }
}
fn valid_page(data: &[u8], grouped: bool) -> bool {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    let mut depth = 0;
    let mut closed = false;
    let mut truncated = None;
    let mut token = false;
    let mut count = None;
    let mut actual = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(el)) => {
                let name = el.name();
                if depth == 0 && (closed || name.as_ref() != "ListBucketResult") {
                    return false;
                }
                if depth == 1 {
                    match name.as_ref() {
                        "IsTruncated" if truncated.is_none() => {
                            truncated = match reader.read_text(name).as_deref() {
                                Ok("true") => Some(true),
                                Ok("false") => Some(false),
                                _ => return false,
                            };
                            continue;
                        }
                        "KeyCount" if count.is_none() => {
                            let Ok(n) = reader.read_text(name) else {
                                return false;
                            };
                            let Ok(n) = n.parse::<usize>() else {
                                return false;
                            };
                            count = Some(n);
                            continue;
                        }
                        "NextContinuationToken" => {
                            token = reader.read_text(name).is_ok_and(|t| !t.trim().is_empty());
                            continue;
                        }
                        "Contents" => actual += 1,
                        "CommonPrefixes" if grouped => actual += 1,
                        "Name" | "Prefix" | "MaxKeys" | "Delimiter" | "ContinuationToken"
                        | "StartAfter" | "EncodingType" => {}
                        _ => return false,
                    }
                }
                depth += 1
            }
            Ok(Event::End(_)) => {
                depth -= 1;
                if depth == 0 {
                    closed = true
                }
            }
            Ok(Event::Eof) => {
                return closed
                    && depth == 0
                    && truncated == Some(token)
                    && count.is_none_or(|n| n == actual);
            }
            Ok(Event::Empty(el))
                if depth == 1
                    && matches!(
                        el.name().as_ref(),
                        "Prefix"
                            | "Delimiter"
                            | "StartAfter"
                            | "ContinuationToken"
                            | "NextContinuationToken"
                    ) => {}
            Ok(Event::Empty(_)) if depth >= 2 => {}
            Ok(Event::Decl(_) | Event::Comment(_)) => {}
            Ok(Event::Text(_) | Event::GeneralRef(_) | Event::CData(_)) if depth >= 2 => {}
            _ => return false,
        }
    }
}
