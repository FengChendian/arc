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
    pub oss: Option<oss::Client>,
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
            .with_http_transport(HttpTransporter::new(CheckedTransport {
                inner: op.context().http_transport().clone(),
                bucket: storage.bucket.clone(),
                seen_tokens: Default::default(),
            }));
        Ok(Self {
            operator: op.with_context(ctx),
            oss: oss::Client::for_storage(&storage)?,
            storage,
        })
    }
    pub async fn prepare_directory(&self, prefix: &str, source: Origin) -> Result<()> {
        // A zero-byte prefix marker alone represents an empty S3 folder.
        // Look past it, including children that sync rules would normally hide.
        let mut listing = self
            .lister_with(prefix)
            .recursive(true)
            .limit(2)
            .await
            .map_err(remote)?;
        let mut marker = false;
        while let Some(item) = listing.next().await {
            let item = item.map_err(remote)?;
            let key = item.path().strip_prefix(prefix).ok_or(UNSAFE)?;
            if source == Origin::Cloud {
                return Ok(());
            }
            if !key.is_empty() {
                return Err("云端文件夹不为空，请选择空文件夹或新建文件夹".into());
            }
            marker = true;
        }
        if source == Origin::Cloud {
            return Err("云端目录不存在，请刷新后重新选择".into());
        }
        if !marker {
            self.create_marker(prefix).await?;
        }
        Ok(())
    }

    // Operator::create_dir writes unconditionally and write_with rejects trailing
    // slashes. Use the same S3 service writer, with a create-only precondition.
    pub async fn create_marker(&self, path: &str) -> Result<String> {
        if let Some(oss) = &self.oss {
            return oss.put(self, path, None, vec![]).await;
        }
        use opendal::{
            options::WriteOptions,
            raw::{OpWrite, Service, oio::Write},
        };
        let service = self.service();
        let opts = WriteOptions {
            if_not_exists: true,
            ..Default::default()
        };
        let (args, _) = OpWrite::from_options(&service.capability(), opts).map_err(remote)?;
        let mut writer = service.write(self.context(), path, args).map_err(remote)?;
        let meta = writer.close().await.map_err(remote)?;
        Ok(meta.etag().unwrap_or_default().to_owned())
    }

    pub async fn object(&self, key: &str) -> Result<Option<Object>> {
        if key.ends_with('/') {
            // stat on directories can synthesize a directory without an ETag.
            // Only the exact zero-byte marker is a versioned object.
            let mut pages = self
                .lister_with(key)
                .recursive(true)
                .limit(1)
                .await
                .map_err(remote)?;
            if let Some(obj) = pages.next().await {
                let obj = obj.map_err(remote)?;
                if obj.path() == key {
                    return Ok(Some(Object::from_meta(obj.metadata())?));
                }
            }
            return Ok(None);
        }
        match self.stat(key).await {
            Ok(meta) => Ok(Some(Object::from_meta(&meta)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(remote(e)),
        }
    }

    #[cfg(all(test, not(feature = "sandbox")))]
    pub async fn objects(
        &self,
        prefix: &str,
        rules: &local::Rules,
        control: &job::Control,
    ) -> Result<Objects> {
        Ok(self
            .inventory(prefix, |key| rules.excludes(key), control)
            .await?
            .0)
    }
    pub async fn inventory(
        &self,
        prefix: &str,
        mut excluded: impl FnMut(&str) -> bool,
        control: &job::Control,
    ) -> Result<(Objects, Objects)> {
        let mut logs = Objects::new();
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
            if key.starts_with(".arcsync/") && key.ends_with(".jsonl") {
                if logs
                    .insert(item.path().to_string(), Object::from_meta(item.metadata())?)
                    .is_some()
                {
                    return Err(SyncError::InvalidListing);
                }
                continue;
            }
            if key.is_empty() || snapshot::reserved(key) || excluded(key) {
                continue;
            }
            let path = key.strip_suffix('/').unwrap_or(key);
            if !path.split('/').all(valid_component) {
                return Err(UNSAFE);
            }
            if objects
                .insert(key.to_owned(), Object::from_meta(item.metadata())?)
                .is_some()
            {
                return Err(SyncError::InvalidListing);
            }
        }
        Ok((objects, logs))
    }
}
#[derive(Clone)]
pub(super) struct Object {
    pub version: (String, u64),
}
impl Object {
    fn from_meta(meta: &opendal::Metadata) -> Result<Self> {
        let tag = meta
            .etag()
            .filter(|s| !s.is_empty())
            .ok_or("云端未返回文件版本，无法安全同步")?;
        Ok(Self {
            version: (tag.to_owned(), meta.content_length()),
        })
    }
}
pub(super) type Objects = BTreeMap<String, Object>;

// The S3 decoder defaults missing Contents to an empty list. Validate the
// envelope of every page before an empty result can authorize any deletion.
struct CheckedTransport {
    inner: HttpTransporter,
    bucket: String,
    // Each session lists sequentially. Reset continuation tracking on the first page.
    seen_tokens: std::sync::Mutex<BTreeSet<String>>,
}

impl HttpTransport for CheckedTransport {
    async fn fetch(&self, req: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        let query = req.uri().query().unwrap_or_default();
        let list =
            req.method() == http::Method::GET && query.split('&').any(|s| s == "list-type=2");
        let conditional = matches!(*req.method(), http::Method::PUT | http::Method::POST)
            && (req.headers().contains_key("if-match")
                || req.headers().contains_key("if-none-match"));
        if !list && !conditional {
            return self.inner.fetch(req).await;
        }
        let args: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        let response = self.inner.fetch(req).await?;
        if (list && !response.status().is_success())
            || (conditional && !matches!(response.status().as_u16(), 400 | 501))
        {
            return Ok(response);
        }
        let (parts, mut body) = response.into_parts();
        let data = body.to_buffer().await?;
        if list {
            self.check_page(&data.to_bytes(), &args).map_err(|error| {
                opendal::Error::new(ErrorKind::Unexpected, "InvalidListResponse").set_source(error)
            })?;
        } else {
            #[derive(Deserialize)]
            struct Rejection {
                #[serde(rename = "Code")]
                code: String,
            }
            if let Ok(err) = quick_xml::de::from_reader::<_, Rejection>(data.to_bytes().as_ref())
                && matches!(err.code.as_str(), "NotImplemented" | "UnsupportedHeader")
            {
                return Err(
                    opendal::Error::new(ErrorKind::Unsupported, "ConditionalWrite").set_source(
                        SyncError::Message("云端不支持条件写入，已停止上传以防覆盖同名文件"),
                    ),
                );
            }
        }
        let size = data.len() as u64;
        Ok(Response::from_parts(
            parts,
            HttpBody::new(futures_lite::stream::once(Ok(data)), Some(size)),
        ))
    }
}

impl CheckedTransport {
    fn check_page(&self, data: &[u8], args: &BTreeMap<String, String>) -> Result<()> {
        use SyncError::InvalidListing as invalid;
        use quick_xml::{Reader, events::Event};
        let arg = |name: &str| args.get(name).map_or("", String::as_str);
        if arg("continuation-token").is_empty() {
            self.seen_tokens.lock().unwrap().clear()
        }
        let mut reader = Reader::from_reader(data);
        reader.config_mut().trim_text(true);
        reader.config_mut().expand_empty_elements = true;
        let mut fields = BTreeMap::new();
        let mut actual = 0usize;
        let mut opened = false;
        let mut closed = false;
        loop {
            let start = reader.buffer_position() as usize;
            match reader.read_event().map_err(|_| invalid)? {
                Event::Start(el) if !opened && el.name().as_ref() == "ListBucketResult" => {
                    opened = true
                }
                Event::Start(el) if opened && !closed => {
                    let name = el.name();
                    match name.as_ref() {
                        "Contents" => {
                            // OpenDAL converts slash-terminated keys to zero-sized directories.
                            // Validate their wire size before that information is lost.
                            reader.read_to_end(name).map_err(|_| invalid)?;
                            #[derive(Deserialize)]
                            #[serde(rename_all = "PascalCase")]
                            struct Object {
                                key: String,
                                size: u64,
                            }
                            let entry: Object = quick_xml::de::from_reader(
                                &data[start..reader.buffer_position() as usize],
                            )
                            .map_err(|_| invalid)?;
                            if entry.key.ends_with('/') && entry.size != 0 {
                                return Err("云端存在以 / 结尾的非空对象，无法作为目录同步".into());
                            }
                            actual += 1;
                        }
                        "CommonPrefixes" if !arg("delimiter").is_empty() => {
                            reader.read_to_end(name).map_err(|_| invalid)?;
                            actual += 1;
                        }
                        "IsTruncated"
                        | "KeyCount"
                        | "Name"
                        | "Prefix"
                        | "MaxKeys"
                        | "Delimiter"
                        | "ContinuationToken"
                        | "NextContinuationToken"
                        | "StartAfter"
                        | "EncodingType" => {
                            let raw = reader.read_text(name).map_err(|_| invalid)?;
                            let value = quick_xml::escape::unescape(&raw).map_err(|_| invalid)?;
                            if fields
                                .insert(name.as_ref().to_owned(), value.into_owned())
                                .is_some()
                            {
                                return Err(invalid);
                            }
                        }
                        _ => return Err(invalid),
                    }
                }
                Event::End(el) if opened && !closed && el.name().as_ref() == "ListBucketResult" => {
                    closed = true
                }
                Event::Decl(_) | Event::Comment(_) => {}
                Event::Eof if closed => break,
                _ => return Err(invalid),
            }
        }
        let field = |name: &str| fields.get(name).map(String::as_str);
        let next = field("NextContinuationToken").unwrap_or_default();
        if field("Name") != Some(self.bucket.as_str())
            || field("Prefix") != Some(arg("prefix"))
            || field("KeyCount").and_then(|n| n.parse().ok()) != Some(actual)
            || field("ContinuationToken").unwrap_or_default() != arg("continuation-token")
            || field("Delimiter").unwrap_or_default() != arg("delimiter")
            || field("StartAfter").unwrap_or_default() != arg("start-after")
            || !field("EncodingType").unwrap_or_default().is_empty()
            || field("IsTruncated") != Some(if next.is_empty() { "false" } else { "true" })
            || (!next.is_empty()
                && (next.trim().is_empty()
                    || !self.seen_tokens.lock().unwrap().insert(next.to_owned())))
        {
            return Err(invalid);
        }
        Ok(())
    }
}
