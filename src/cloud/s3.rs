use super::{ConnectionStatus, Storage};
use futures_lite::StreamExt;
use opendal::{ErrorKind, Operator, services::S3};
use std::time::Duration;

fn virtual_host(endpoint: &str) -> bool {
    url::Url::parse(endpoint).ok().is_some_and(|url| {
        url.domain().is_some_and(|host| {
            host.ends_with(".aliyuncs.com")
                || host.ends_with(".amazonaws.com")
                || host.ends_with(".amazonaws.com.cn")
        })
    })
}

pub fn operator(storage: &Storage) -> opendal::Result<Operator> {
    #[cfg(feature = "sandbox")]
    if !crate::sandbox::is_mock(storage) {
        return Err(opendal::Error::new(
            ErrorKind::ConfigInvalid,
            "仅限沙盒模拟存储",
        ));
    }
    let mut builder = S3::default()
        .endpoint(&storage.endpoint)
        .bucket(&storage.bucket)
        .region(&storage.region)
        .access_key_id(&storage.access_key_id)
        .secret_access_key(&storage.access_key_secret)
        .disable_config_load()
        .disable_ec2_metadata();
    // disable_config_load alone leaves the container credential chain enabled.
    #[cfg(feature = "sandbox")]
    {
        builder = builder.credential_provider(reqsign::aws::StaticCredentialProvider::new(
            &storage.access_key_id,
            &storage.access_key_secret,
        ));
    }
    if virtual_host(&storage.endpoint) {
        builder = builder.enable_virtual_host_style();
    }
    let op = Operator::new(builder)?
        .layer(opendal::layers::TimeoutLayer::default().with_io_timeout(Duration::from_secs(45)));
    #[cfg(feature = "sandbox")]
    let op = crate::sandbox::mock_operator(op, &storage.bucket);
    Ok(op)
}

async fn list_one(storage: &Storage) -> opendal::Result<()> {
    let op = operator(storage)?;
    // Operator::check accepts NotFound, which can also mean a missing bucket.
    let mut list = op.lister_with("/").limit(1).await?;
    list.next().await.transpose()?;
    Ok(())
}

pub fn probe(storage: &Storage) -> ConnectionStatus {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return ConnectionStatus::Failed("无法启动网络服务".into());
    };
    let result = runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(12), list_one(storage)).await });
    // Do not display raw request headers, service responses or credentials.
    let reason = match result {
        Ok(Ok(())) => return ConnectionStatus::Connected,
        Err(_) => "请求超时，请检查网络和服务地址",
        Ok(Err(error)) => match error.kind() {
            ErrorKind::PermissionDenied => "访问被拒绝，请检查密钥、区域和列举对象权限",
            ErrorKind::NotFound => "找不到存储桶，请检查名称和服务地址",
            ErrorKind::ConfigInvalid => "找不到存储桶或配置无效，请检查地址和区域",
            _ => "无法列出对象，请检查网络、服务地址、区域和凭据",
        },
    };
    ConnectionStatus::Failed(reason.into())
}

#[cfg(all(test, not(feature = "sandbox")))]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn oss_uses_bucket_subdomain() {
        assert!(virtual_host("https://oss-cn-hangzhou.aliyuncs.com"));
        assert!(!virtual_host("http://127.0.0.1:9000"));
    }

    fn local_probe(status: &str, body: &str) -> ConnectionStatus {
        with_local_bucket(status, body, |storage| probe(&storage))
    }

    fn with_local_bucket(
        status: &str,
        body: &str,
        check: impl FnOnce(Storage) -> ConnectionStatus,
    ) -> ConnectionStatus {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let storage = Storage {
            endpoint: format!("http://{}", server.local_addr().unwrap()),
            bucket: "test-bucket".into(),
            region: "us-east-1".into(),
            access_key_id: "sample-id".into(),
            access_key_secret: "sample-secret".into(),
            ..Storage::default()
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let request = BufReader::new(&socket)
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            socket.write_all(response.as_bytes()).unwrap();
            tx.send(request).unwrap();
        });
        let result = check(storage);
        let request = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("signed request");
        assert!(request.starts_with("GET /test-bucket"));
        assert!(request.contains("max-keys=1"));
        assert!(request.contains("AWS4-HMAC-SHA256 Credential=sample-id/"));
        assert!(!request.contains("sample-secret"));
        result
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "uses a temporary Windows Credential Manager entry"]
    fn startup_restores_credentials_and_signs_request() {
        let result = with_local_bucket(
            "200 OK",
            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
            |mut storage| {
                let id = crate::cloud::credentials::save(&storage).unwrap();
                storage.credential_id = Some(id);
                let mut reopened: Storage =
                    serde_json::from_value(serde_json::to_value(storage).unwrap()).unwrap();
                reopened.restore_and_probe();
                crate::cloud::credentials::delete(id).unwrap();
                reopened.status
            },
        );
        assert_eq!(result, ConnectionStatus::Connected);
    }

    #[test]
    fn signed_list_accepts_empty_bucket() {
        assert_eq!(
            local_probe(
                "200 OK",
                "<ListBucketResult><Name>test-bucket</Name><IsTruncated>false</IsTruncated></ListBucketResult>"
            ),
            ConnectionStatus::Connected
        );
    }

    #[test]
    fn signed_list_rejects_missing_bucket_and_denied_access() {
        for (status, code, expected) in [
            ("404 Not Found", "NoSuchBucket", "找不到"),
            ("403 Forbidden", "AccessDenied", "拒绝"),
        ] {
            let body = format!("<Error><Code>{code}</Code><Message>private</Message></Error>");
            let result = local_probe(status, &body);
            assert!(
                matches!(&result,ConnectionStatus::Failed(reason) if reason.contains(expected) && !reason.contains("private")),
                "{result:?}"
            );
        }
    }
}
