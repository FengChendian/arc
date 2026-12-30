//! OpenDAL's high-level writer does not expose upload IDs across runs.
//! Persist S3 part receipts and use the same transport and SigV4 provider.
use super::*;
use http::{Request, Response};
use opendal::Buffer;
use reqsign::{Context, Signer, aws};
use std::time::Duration;

#[derive(Serialize, Deserialize)]
struct Upload {
    id: String,
    digest: String,
    base: Option<String>,
    part_size: u64,
    parts: Vec<String>,
}
#[derive(Deserialize)]
struct Created {
    #[serde(rename = "UploadId")]
    id: String,
}
#[derive(Deserialize)]
struct Completed {
    #[serde(rename = "ETag")]
    tag: String,
}

#[derive(Clone, Copy)]
pub(super) struct CopySource<'a> {
    key: &'a str,
    etag: &'a str,
}

pub(super) enum Source<'a> {
    Local(&'a mut fs::File),
    Cloud(CopySource<'a>, Option<u64>),
}

enum UploadSigner<'a> {
    S3(aws::DefaultSigner),
    Oss(&'a oss::Client, oss::WriteGuard),
}
struct Client<'a> {
    op: &'a Session,
    signer: UploadSigner<'a>,
    url: String,
}
impl Client<'_> {
    async fn send(
        &self,
        method: &str,
        query: &str,
        body: Vec<u8>,
        condition: Option<Option<&str>>,
    ) -> Result<Response<Buffer>> {
        self.request(method, query, body, condition, None).await
    }

    async fn request(
        &self,
        method: &str,
        query: &str,
        body: Vec<u8>,
        condition: Option<Option<&str>>,
        copy: Option<(CopySource<'_>, Option<(u64, u64)>)>,
    ) -> Result<Response<Buffer>> {
        let url = if query.is_empty() {
            self.url.clone()
        } else {
            format!("{}?{query}", self.url)
        };
        let mut builder = Request::builder()
            .method(method)
            .uri(url)
            .header("content-length", body.len());
        if let Some((CopySource { key, etag }, range)) = copy {
            let service = if self.op.oss.is_some() { "oss" } else { "amz" };
            let src = format!(
                "/{}/{}",
                self.op.storage.bucket,
                opendal::raw::percent_encode_path(key)
            );
            builder = builder
                .header(format!("x-{service}-copy-source"), src)
                .header(format!("x-{service}-copy-source-if-match"), etag);
            if let Some((first, last)) = range {
                builder = builder.header(
                    format!("x-{service}-copy-source-range"),
                    format!("bytes={first}-{last}"),
                );
            }
        } else if condition.is_some() {
            builder = builder.header("content-type", "application/xml");
        }
        let request = match &self.signer {
            UploadSigner::Oss(oss, guard) => {
                if condition.is_some() {
                    builder = guard.condition(builder);
                }
                oss.signed(builder, body).await?
            }
            UploadSigner::S3(signer) => {
                if let Some(base) = condition {
                    builder = match base {
                        Some(tag) => builder.header("if-match", tag),
                        None => builder.header("if-none-match", "*"),
                    };
                }
                let (mut parts, body) = builder
                    .header("x-amz-content-sha256", fingerprint(&body))
                    .body(Buffer::from(body))
                    .map_err(|_| UNSAFE)?
                    .into_parts();
                signer
                    .sign(&mut parts, None)
                    .await
                    .map_err(|_| "无法签署分片请求")?;
                Request::from_parts(parts, body)
            }
        };
        let res = tokio::time::timeout(
            Duration::from_secs(120),
            self.op.context().http_transport().send(request),
        )
        .await
        .map_err(|_| SyncError::Network)?
        .map_err(remote)?;
        match res.status().as_u16() {
            200..=299 => Ok(res),
            409 | 412 => Err(CONFLICT),
            404 => Err(SyncError::Expired),
            401 | 403 => Err("云端拒绝分片上传，请检查权限".into()),
            408 | 429 | 500..=599 => Err(SyncError::Network),
            _ => Err("分片上传失败，请检查存储服务是否支持条件分片上传".into()),
        }
    }
}
// S3 can return HTTP 200 with an embedded Error. Require a copy receipt.
fn copy_tag(res: &Response<Buffer>) -> Result<String> {
    let completed: Completed = quick_xml::de::from_reader(res.body().to_bytes().as_ref())
        .map_err(|_| SyncError::Network)?;
    if completed.tag.is_empty() {
        return Err(SyncError::Network);
    }
    Ok(completed.tag)
}

fn query(id: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("uploadId", id)
        .finish()
        .replace('+', "%20")
}
impl Transfer<'_> {
    pub(in crate::sync) async fn copy_file(
        &self,
        key: &str,
        source: &str,
        etag: &str,
        size: u64,
        dispatch: &mut history::Dispatch<'_>,
    ) -> Result<String> {
        self.multipart(
            key,
            Source::Cloud(
                CopySource { key: source, etag },
                (size > 1024 * 1024 * 1024).then_some(256 * 1024 * 1024),
            ),
            size,
            dispatch.digest,
            None,
            Some(dispatch),
        )
        .await
    }

    pub(super) async fn multipart(
        &self,
        key: &str,
        mut source: Source<'_>,
        size: u64,
        digest: &str,
        base: Option<&str>,
        dispatch: Option<&mut history::Dispatch<'_>>,
    ) -> Result<String> {
        let storage = &self.op.storage;
        let (url, signer) = if let Some(oss) = &self.op.oss {
            // Avoid sending a whole file to a bucket that cannot commit it safely.
            // Check again at completion because uploads may span multiple runs.
            let guard = if dispatch.is_some() && base.is_some() {
                oss::WriteGuard::Journal
            } else {
                oss.prepare(self.op, key, base).await?
            };
            self.control.check()?;
            (oss.url(key), UploadSigner::Oss(oss, guard))
        } else {
            // Reuse OpenDAL's endpoint, bucket style and escaping. Never save a signed URL.
            let url = self
                .op
                .presign_write(key, Duration::from_secs(60))
                .await
                .map_err(remote)?
                .uri()
                .to_string();
            let signer = Signer::new(
                Context::new().with_crypto(reqsign::RustCryptoProvider),
                aws::StaticCredentialProvider::new(
                    &storage.access_key_id,
                    &storage.access_key_secret,
                ),
                aws::RequestSigner::new("s3", &storage.region),
            );
            (
                url.split_once('?').ok_or(UNSAFE)?.0.to_owned(),
                UploadSigner::S3(signer),
            )
        };
        let client = Client {
            op: self.op,
            url,
            signer,
        };
        // A single CopyObject has a smaller limit on OSS. Larger objects use
        // server-side range copies with the same source condition on every part.
        let (cache_name, chunk) = match &source {
            Source::Cloud(src, part_size) => {
                let Some(chunk) = part_size else {
                    self.control.check()?;
                    dispatch.ok_or(UNSAFE)?.send(self.op).await?;
                    let res = client
                        .request("PUT", "", vec![], Some(None), Some((*src, None)))
                        .await?;
                    let tag = copy_tag(&res)?;
                    if let UploadSigner::Oss(oss, guard) = &client.signer {
                        guard.verify(oss, self.op, key, res.headers(), &tag).await?;
                    }
                    return Ok(tag);
                };
                let id = self.cache_key(&format!("{key}\0{}\0{}", src.key, src.etag));
                (format!("copy-{id}.json"), *chunk)
            }
            Source::Local(_) => (format!("upload-{}.json", self.cache_key(key)), CHUNK as u64),
        };
        let path = self.cache.join(cache_name);
        let part_size = chunk.max(size.div_ceil(10000));
        let mut state = load::<Upload>(&path)?;
        if let Some(s) = &state
            && (s.digest != digest
                || s.base.as_deref() != base
                || s.part_size != part_size
                || s.parts.len() as u64 > size.div_ceil(part_size))
        {
            let _ = client.send("DELETE", &query(&s.id), vec![], None).await;
            state = None;
        }
        let mut upload = if let Some(state) = state {
            state
        } else {
            let res = client.send("POST", "uploads", vec![], None).await?;
            let created: Created = quick_xml::de::from_reader(res.body().to_bytes().as_ref())
                .map_err(|_| SyncError::Network)?;
            if created.id.is_empty() {
                return Err(SyncError::Network);
            }
            Upload {
                id: created.id,
                digest: digest.into(),
                base: base.map(str::to_owned),
                part_size,
                parts: vec![],
            }
        };
        let q = query(&upload.id);
        let result = async {
            checkpoint(&path, &upload)?;
            let mut offset = (upload.parts.len() as u64 * part_size).min(size);
            if let Source::Local(file) = &mut source {
                file.seek(SeekFrom::Start(offset)).map_err(|_| LOCAL)?;
            }
            self.control.start(size, offset);
            while offset < size {
                self.control.check()?;
                let n = part_size.min(size - offset);
                let request = format!("partNumber={}&{q}", upload.parts.len() + 1);
                let tag = match &mut source {
                    Source::Cloud(src, _) => {
                        let res = client
                            .request(
                                "PUT",
                                &request,
                                vec![],
                                None,
                                Some((*src, Some((offset, offset + n - 1)))),
                            )
                            .await?;
                        copy_tag(&res)?
                    }
                    Source::Local(file) => {
                        let mut buf = vec![0; n as usize];
                        file.read_exact(&mut buf).map_err(|_| LOCAL)?;
                        let res = client.send("PUT", &request, buf, None).await?;
                        res.headers()
                            .get("etag")
                            .and_then(|v| v.to_str().ok())
                            .filter(|v| !v.is_empty())
                            .ok_or("云端未返回分片版本")?
                            .to_owned()
                    }
                };
                upload.parts.push(tag);
                checkpoint(&path, &upload)?;
                self.control.advance(n);
                offset += n;
            }
            self.control.check()?;
            let mut xml = String::from("<CompleteMultipartUpload>");
            for (index, tag) in upload.parts.iter().enumerate() {
                xml.push_str(&format!(
                    "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                    index + 1,
                    quick_xml::escape::escape(tag)
                ));
            }
            xml.push_str("</CompleteMultipartUpload>");
            if let UploadSigner::Oss(oss, initial) = &client.signer {
                if *initial != oss::WriteGuard::Journal
                    && oss.prepare(self.op, key, base).await? != *initial
                {
                    return Err(CONFLICT);
                }
                self.control.check()?;
            }
            if let Some(d) = dispatch {
                d.send(self.op).await?;
            }
            let res = client
                .send("POST", &q, xml.into_bytes(), Some(base))
                .await?;
            let completed: Completed = quick_xml::de::from_reader(res.body().to_bytes().as_ref())
                .map_err(|_| SyncError::Network)?;
            if completed.tag.is_empty() {
                return Err(SyncError::Network);
            }
            Ok((completed.tag, res.into_parts().0.headers))
        }
        .await;
        if !matches!(result, Err(SyncError::Network | SyncError::Paused)) {
            if result.is_err() && result != Err(SyncError::Expired) {
                let _ = client.send("DELETE", &q, vec![], None).await;
            }
            let _ = fs::remove_file(path);
        }
        let (tag, headers) = result?;
        // An accepted completion consumes the upload ID, even if verification fails.
        if let UploadSigner::Oss(oss, guard) = &client.signer {
            guard.verify(oss, self.op, key, &headers, &tag).await?;
        }
        Ok(tag)
    }
}

#[cfg(all(test, feature = "sandbox"))]
#[test]
fn sandbox_multipart_copy_checks_source_and_assembles_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let mut profile = crate::sandbox::profile();
    profile.bucket = Uuid::new_v4().to_string();
    run(&profile, async |op| {
        let control = Control::default();
        let io = Transfer {
            op: &op,
            cache: dir.path(),
            control: &control,
        };
        let key = "data/目录/a +%.txt";
        let data = "123456789ab";
        op.write(key, data).await.map_err(remote)?;
        let tag = op.object(key).await?.unwrap().version.0;
        for etag in ["stale", &tag] {
            let result = io
                .multipart(
                    "data/new",
                    Source::Cloud(CopySource { key, etag }, Some(4)),
                    data.len() as u64,
                    &fingerprint(data.as_bytes()),
                    None,
                    None,
                )
                .await;
            if etag == "stale" {
                assert_eq!(result, Err(CONFLICT));
                assert!(op.object("data/new").await?.is_none());
            } else {
                result?;
                assert_eq!(op.read("data/new").await.unwrap().to_vec(), data.as_bytes());
            }
        }
        Ok(())
    })
    .unwrap();
}
