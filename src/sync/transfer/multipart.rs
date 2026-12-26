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
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("{}?{query}", self.url))
            .header("content-length", body.len());
        if condition.is_some() {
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
fn query(id: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("uploadId", id)
        .finish()
        .replace('+', "%20")
}
impl Transfer<'_> {
    pub(super) async fn multipart(
        &self,
        key: &str,
        file: &mut fs::File,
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
        let path = self
            .cache
            .join(format!("upload-{}.json", self.cache_key(key)));
        let part_size = (CHUNK as u64).max(size.div_ceil(10000));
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
            file.seek(SeekFrom::Start(offset)).map_err(|_| LOCAL)?;
            self.control.start(size, offset);
            while offset < size {
                self.control.check()?;
                let n = part_size.min(size - offset);
                let mut buf = vec![0; n as usize];
                file.read_exact(&mut buf).map_err(|_| LOCAL)?;
                let request = format!("partNumber={}&{q}", upload.parts.len() + 1);
                let res = client.send("PUT", &request, buf, None).await?;
                let tag = res
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| !v.is_empty())
                    .ok_or("云端未返回分片版本")?;
                upload.parts.push(tag.to_owned());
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
