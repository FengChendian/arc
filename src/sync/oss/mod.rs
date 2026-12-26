//! OSS PutObject rejects S3 If-None-Match. Its native create-only condition
//! works only on buckets that have never enabled versioning.
use super::*;
mod versions;
use http::{Request, Response, request::Builder};
use opendal::{Buffer, raw::percent_encode_path};
use reqsign::{Context, RustCryptoProvider, Signer, aliyun, crypto::CryptoProvider};
use std::time::Duration;
pub(super) use versions::WriteGuard;

pub(super) struct Client {
    root: String,
    signer: aliyun::DefaultSigner,
}

impl Client {
    pub fn for_storage(storage: &Storage) -> Result<Option<Self>> {
        let mut url = url::Url::parse(&storage.endpoint).map_err(|_| "云端地址无效")?;
        let Some(host) = url.domain() else {
            return Ok(None);
        };
        let service = host
            .strip_prefix(&format!("{}.", storage.bucket))
            .unwrap_or(host);
        if !service.starts_with("oss-") || !service.ends_with(".aliyuncs.com") {
            return Ok(None);
        }
        let host = format!("{}.{service}", storage.bucket);
        url.set_host(Some(&host)).map_err(|_| "OSS 地址无效")?;
        Ok(Some(Self::new(storage, url.into())))
    }

    pub fn new(storage: &Storage, root: String) -> Self {
        let signer = Signer::new(
            Context::new().with_crypto(RustCryptoProvider),
            aliyun::StaticCredentialProvider::new(
                &storage.access_key_id,
                &storage.access_key_secret,
            ),
            aliyun::RequestSigner::new(&storage.bucket)
                .with_region(&storage.region)
                .with_signing_version(aliyun::SigningVersion::V4),
        );
        Self { root, signer }
    }

    pub fn url(&self, key: &str) -> String {
        format!("{}{}", self.root, percent_encode_path(key))
    }

    pub async fn signed(&self, mut request: Builder, body: Vec<u8>) -> Result<Request<Buffer>> {
        if !body.is_empty() {
            let digest = RustCryptoProvider
                .md5(&body)
                .map_err(|_| "无法计算 OSS 上传校验值")?;
            request = request.header("content-md5", reqsign::hash::base64_encode(&digest));
        }
        let (mut parts, body) = request
            .body(Buffer::from(body))
            .map_err(|_| UNSAFE)?
            .into_parts();
        // reqsign-aliyun-oss 4.0 emits an empty AdditionalHeaders on bare GETs.
        // Sign Host explicitly so OSS V4 accepts the request (EC 0002-00000209).
        let host = parts.uri.authority().ok_or(UNSAFE)?.as_str();
        parts
            .headers
            .insert(http::header::HOST, host.parse().map_err(|_| UNSAFE)?);
        self.signer
            .sign(&mut parts, None)
            .await
            .map_err(|_| "无法签署 OSS 请求")?;
        Ok(Request::from_parts(parts, body))
    }

    async fn send(
        &self,
        op: &Session,
        builder: Builder,
        bytes: Vec<u8>,
    ) -> Result<Response<Buffer>> {
        let req = self.signed(builder, bytes).await?;
        tokio::time::timeout(
            Duration::from_secs(45),
            op.context().http_transport().send(req),
        )
        .await
        .map_err(|_| SyncError::Network)?
        .map_err(remote)
    }

    async fn check_versioning(&self, op: &Session) -> Result<Mode> {
        let res = self
            .send(
                op,
                Request::get(format!("{}?versioning", self.root)),
                vec![],
            )
            .await?;
        match res.status().as_u16() {
            200 => check_configuration(&res.body().to_bytes()),
            408 | 429 | 500..=599 => Err(SyncError::Network),
            status => Err(versioning_error(status, &res.body().to_bytes())),
        }
    }

    pub async fn append(
        &self,
        op: &Session,
        key: &str,
        position: u64,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let next = position.checked_add(bytes.len() as u64).ok_or(UNSAFE)?;
        if bytes.is_empty() || next > 5 * 1024 * 1024 * 1024 {
            return Err("同步日志过大，已暂停此路径".into());
        }
        let url = format!("{}?append&position={position}", self.url(key));
        let res = self
            .send(
                op,
                Request::post(url)
                    .header("content-length", bytes.len())
                    .header("content-type", "application/x-ndjson"),
                bytes,
            )
            .await?;
        match res.status().as_u16() {
            200 if res
                .headers()
                .get("x-oss-next-append-position")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                == Some(next) =>
            {
                Ok(())
            }
            409 if res
                .body()
                .to_bytes()
                .windows(b"PositionNotEqualToLength".len())
                .any(|w| w == b"PositionNotEqualToLength") =>
            {
                Err(history::RETRY)
            }
            409 => Err("OSS 日志无法追加，请检查对象类型和保留策略".into()),
            401 | 403 => Err("OSS 拒绝写入同步日志，请检查权限".into()),
            200 | 408 | 429 | 500..=599 => Err(SyncError::Network),
            _ => Err("OSS 拒绝追加同步日志，请检查存储桶配置".into()),
        }
    }
    pub async fn delete_owned(
        &self,
        op: &Session,
        key: &str,
        _owner: &history::Dispatch<'_>,
    ) -> Result<()> {
        let res = self
            .send(op, Request::delete(self.url(key)), vec![])
            .await?;
        match res.status().as_u16() {
            204 | 200 => Ok(()),
            401 | 403 => Err("OSS 拒绝删除，请检查权限".into()),
            _ => Err(SyncError::Network),
        }
    }
    pub async fn put(
        &self,
        op: &Session,
        key: &str,
        base: Option<&str>,
        bytes: Vec<u8>,
    ) -> Result<String> {
        let guard = self.prepare(op, key, base).await?;
        self.guarded_put(op, key, bytes, guard).await
    }
    pub async fn guarded_put(
        &self,
        op: &Session,
        key: &str,
        bytes: Vec<u8>,
        guard: WriteGuard,
    ) -> Result<String> {
        let builder =
            guard.condition(Request::put(self.url(key)).header("content-length", bytes.len()));
        let res = self.send(op, builder, bytes).await?;
        match res.status().as_u16() {
            200 => {
                let tag = res
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| !v.is_empty())
                    .ok_or("上传后未返回文件版本，请检查云端文件")?;
                guard.verify(self, op, key, res.headers(), tag).await?;
                Ok(tag.to_owned())
            }
            409 | 412 => Err(CONFLICT),
            401 | 403 => Err("OSS 拒绝上传，请检查区域和 oss:PutObject 权限".into()),
            408 | 429 | 500..=599 => Err(SyncError::Network),
            _ => Err("OSS 拒绝写入文件，请检查存储桶配置".into()),
        }
    }
}

fn versioning_error(status: u16, data: &[u8]) -> SyncError {
    // OSS responses can contain credential and signature details. Never display raw XML.
    #[derive(Deserialize)]
    struct Rejection {
        #[serde(rename = "Code")]
        code: String,
        #[serde(rename = "EC")]
        ec: Option<String>,
    }
    let error = quick_xml::de::from_reader::<_, Rejection>(data).ok();
    let code = error.as_ref().map(|e| e.code.as_str());
    let ec = error.as_ref().and_then(|e| e.ec.as_deref());
    match (status, code, ec) {
        (400, _, Some("0002-00000209")) => "OSS 版本控制查询签名格式错误（AdditionalHeaders 为空）",
        (403, Some("AccessDenied"), _) => {
            "无权查询 OSS 版本控制状态，请检查 oss:GetBucketVersioning 权限"
        }
        (_, Some("SignatureDoesNotMatch"), _) => "OSS 版本控制查询签名不匹配，请检查区域和密钥",
        (400, _, _) => "OSS 版本控制查询请求无效（HTTP 400）",
        (401 | 403, _, _) => "OSS 拒绝版本控制查询，请检查凭据和访问策略",
        (404, _, _) => "查询 OSS 版本控制时找不到存储桶，请检查桶名和服务地址",
        _ => "无法查询 OSS 版本控制状态，请检查服务地址和区域",
    }
    .into()
}

enum Mode {
    Unversioned,
    Enabled,
}

fn check_configuration(data: &[u8]) -> Result<Mode> {
    use quick_xml::{Reader, events::Event};
    let invalid = SyncError::Message("无法确认 OSS 版本控制状态，已停止上传");
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    let mut mode = Mode::Unversioned;
    let mut opened = false;
    let mut closed = false;
    loop {
        match reader.read_event().map_err(|_| invalid)? {
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Start(e) if !opened && e.name().as_ref() == "VersioningConfiguration" => {
                opened = true
            }
            Event::Start(e)
                if opened
                    && !closed
                    && matches!(mode, Mode::Unversioned)
                    && e.name().as_ref() == "Status" =>
            {
                let status = reader.read_text(e.name()).map_err(|_| invalid)?;
                match status.trim() {
                    "Enabled" => mode = Mode::Enabled,
                    "Suspended" => {
                        return Err("此 OSS 桶已暂停版本控制，请恢复版本控制后再上传".into());
                    }
                    _ => return Err(invalid),
                }
            }
            Event::End(e)
                if opened && !closed && e.name().as_ref() == "VersioningConfiguration" =>
            {
                closed = true
            }
            Event::Eof if closed => return Ok(mode),
            _ => return Err(invalid),
        }
    }
}
