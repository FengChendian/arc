use super::{credentials, s3};
use gpui_kit::{App, Hsla, component::ActiveTheme};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Failed(String),
}

impl ConnectionStatus {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Disconnected => "未连接",
            Self::Connecting => "连接中",
            Self::Connected => "已连接",
            Self::Failed(_) => "连接失败",
        }
    }

    pub fn color(&self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Self::Disconnected => theme.muted_foreground.opacity(0.5),
            Self::Connecting => theme.blue,
            Self::Connected => theme.green,
            Self::Failed(_) => theme.danger,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Storage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<uuid::Uuid>,
    pub name: String,
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<uuid::Uuid>,
    #[serde(skip)]
    pub access_key_id: String,
    #[serde(skip)]
    pub access_key_secret: String,
    #[serde(skip)]
    pub status: ConnectionStatus,
    #[serde(skip)]
    pub demo: bool,
}

impl Storage {
    // Legacy profiles already have a unique identifier. Keep it across key rotations.
    pub fn id(&self) -> Option<uuid::Uuid> {
        self.profile_id.or(self.credential_id)
    }

    pub(super) fn authorized(&self) -> Result<Self, &'static str> {
        if self.demo {
            return Err("演示配置不能用于实际同步");
        }
        let mut profile = self.clone();
        if profile.access_key_id.is_empty() || profile.access_key_secret.is_empty() {
            credentials::restore(&mut profile)?;
        }
        Ok(profile)
    }

    pub(super) fn restore_and_probe(&mut self) {
        self.status = match credentials::restore(self) {
            Ok(()) => s3::probe(self),
            Err(message) => ConnectionStatus::Failed(message.into()),
        };
    }

    pub(super) fn same_connection(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.bucket == other.bucket
            && self.region == other.region
            && self.access_key_id == other.access_key_id
            && self.access_key_secret == other.access_key_secret
    }

    pub(super) fn parse(
        [name, endpoint, bucket, region]: [String; 4],
    ) -> Result<Self, &'static str> {
        if name.is_empty() {
            return Err("请输入显示名称");
        }
        if !url::Url::parse(&endpoint).is_ok_and(|url| {
            matches!(url.scheme(), "https" | "http")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/"
        }) || endpoint.chars().any(char::is_whitespace)
        {
            return Err("请输入完整的 HTTP 或 HTTPS 服务地址，不含路径或凭据");
        }
        if bucket.is_empty()
            || bucket == "."
            || bucket.contains("..")
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        {
            return Err("请输入存储桶名称，不含路径或空格");
        }
        if region.is_empty() || region.chars().any(char::is_whitespace) {
            return Err("请输入区域标识，例如 cn-hangzhou");
        }
        Ok(Self {
            name,
            endpoint,
            bucket,
            region,
            ..Self::default()
        })
    }

    #[cfg(test)]
    pub fn test_profile(endpoint: &str) -> Result<Self, &'static str> {
        Self::parse(["Backup", endpoint, "arc-backup", "cn-hangzhou"].map(str::to_owned))
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionStatus, Storage};

    #[test]
    fn connection_state_is_independent_and_transient() {
        let mut first = Storage::test_profile("https://example.com").unwrap();
        let second = Storage::test_profile("https://example.org").unwrap();
        first.status = ConnectionStatus::Failed("timeout".into());
        first.access_key_id = "test-id".into();
        first.access_key_secret = "test-secret".into();
        assert_eq!(second.status, ConnectionStatus::Disconnected);
        let data = serde_json::to_value(first).unwrap();
        assert!(data.get("status").is_none());
        assert!(!data.to_string().contains("test-id"));
        assert!(!data.to_string().contains("test-secret"));
        let restored: Storage = serde_json::from_value(data).unwrap();
        assert_eq!(restored.status, ConnectionStatus::Disconnected);
    }

    #[test]
    fn registration_requires_a_bucket() {
        for bucket in ["", ".", "a/b"] {
            assert!(
                Storage::parse(
                    ["Backup", "https://example.org", bucket, "us-east-1"].map(str::to_owned)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn legacy_profiles_need_credentials_before_probing() {
        let mut storage: Storage = serde_json::from_str(r#"{"name":"Legacy","endpoint":"https://example.org","bucket":"backup","region":"test"}"#).unwrap();
        storage.restore_and_probe();
        assert!(
            matches!(storage.status, ConnectionStatus::Failed(reason) if reason.contains("补填"))
        );
    }

    #[test]
    fn endpoint_excludes_credentials_and_object_urls() {
        for endpoint in [
            "",
            "ftp://host",
            "https://key:secret@host",
            "https://host/file",
            "https://host/?token=abc",
        ] {
            assert!(Storage::test_profile(endpoint).is_err());
        }
        assert!(Storage::test_profile("http://localhost:9000").is_ok());
    }
}
