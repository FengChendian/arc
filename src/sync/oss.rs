//! OSS PutObject rejects S3 If-None-Match. Its native create-only condition
//! works only on buckets that have never enabled versioning.
use super::*;
use http::{Request, Response, request::Builder};
use opendal::{Buffer, raw::percent_encode_path};
use reqsign::{Context, RustCryptoProvider, Signer, aliyun, crypto::CryptoProvider};
use std::time::Duration;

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

    pub async fn check_versioning(&self, op: &Session) -> Result<()> {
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
            _ => Err("无法确认 OSS 版本控制状态，请检查区域和 oss:GetBucketVersioning 权限".into()),
        }
    }

    pub async fn create(&self, op: &Session, key: &str, bytes: Vec<u8>) -> Result<String> {
        self.check_versioning(op).await?;
        let builder = Request::put(self.url(key))
            .header("content-length", bytes.len())
            .header("x-oss-forbid-overwrite", "true");
        let res = self.send(op, builder, bytes).await?;
        match res.status().as_u16() {
            200 => res
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .ok_or("上传后未返回文件版本，请检查云端文件".into()),
            409 | 412 => Err(CONFLICT),
            401 | 403 => Err("OSS 拒绝上传，请检查区域和 oss:PutObject 权限".into()),
            408 | 429 | 500..=599 => Err(SyncError::Network),
            _ => Err("OSS 拒绝创建文件，请检查存储桶配置".into()),
        }
    }
}

// Only a complete, empty VersioningConfiguration authorizes a create.
fn check_configuration(data: &[u8]) -> Result<()> {
    use quick_xml::{Reader, events::Event};
    let invalid = SyncError::Message("无法确认 OSS 版本控制状态，已停止上传");
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    let mut opened = false;
    let mut closed = false;
    loop {
        match reader.read_event().map_err(|_| invalid)? {
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Start(e) if !opened && e.name().as_ref() == "VersioningConfiguration" => {
                opened = true
            }
            Event::Start(e) if opened && e.name().as_ref() == "Status" => {
                return Err(
                    "此 OSS 存储桶已开启或暂停版本控制，无法保证不覆盖同名文件，已停止上传".into(),
                );
            }
            Event::End(e)
                if opened && !closed && e.name().as_ref() == "VersioningConfiguration" =>
            {
                closed = true
            }
            Event::Eof if closed => return Ok(()),
            _ => return Err(invalid),
        }
    }
}
