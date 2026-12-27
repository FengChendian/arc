use opendal::ErrorKind;

pub(super) type Result<T> = std::result::Result<T, SyncError>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    Network,
    Expired,
    Busy,
    Conflict,
    InvalidPath,
    Local,
    Recycle,
    Paused,
    Cancelled,
    InvalidListing,
    ConfirmDeletes,
    #[cfg(windows)]
    ExcludedMove,
    Message(&'static str),
}
pub(super) use SyncError::{
    Busy as DRIVE_BUSY, Conflict as CONFLICT, InvalidPath as UNSAFE, Local as LOCAL,
    Recycle as RECYCLE,
};

impl From<&'static str> for SyncError {
    fn from(s: &'static str) -> Self {
        Self::Message(s)
    }
}
impl std::error::Error for SyncError {}
impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl SyncError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Expired => "分片上传已过期，请重新同步",
            Self::Network => "云端请求失败，请检查网络、服务地址和区域",
            Self::Busy => "文件正在使用或已再次修改",
            Self::Conflict => "两端文件均有更改，请选择要保留的内容",
            Self::InvalidPath => "文件路径无效、含链接或存在同名冲突，请检查目录",
            Self::Local => "无法访问本地目录，请检查路径和读写权限",
            Self::Recycle => "无法将本地文件移入系统回收站，已停止同步",
            Self::InvalidListing => "云端目录列表异常，已停止同步",
            Self::ConfirmDeletes => "检测到批量删除或目录清空，请核对清单后确认",
            #[cfg(windows)]
            Self::ExcludedMove => {
                "占位文件已移入排除范围，云端原件已保留。请移回原路径或调整 .ignore 后重试"
            }
            Self::Paused => "已暂停",
            Self::Cancelled => "已取消本次同步",
            Self::Message(s) => s,
        }
    }
    pub(super) fn retryable(self) -> bool {
        matches!(
            self,
            Self::Network
                | Self::Busy
                | Self::Expired
                | super::history::RETRY
                | super::history::WAIT
        )
    }
}
pub(super) fn remote(e: opendal::Error) -> SyncError {
    if let Some(cause) = std::error::Error::source(&e).and_then(|s| s.downcast_ref::<SyncError>()) {
        return *cause;
    }
    match e.kind() {
        ErrorKind::PermissionDenied => "云端访问被拒绝，请检查凭据及 Bucket 读写权限".into(),
        ErrorKind::NotFound => "找不到 Bucket 或云端文件，请刷新后重试".into(),
        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists => CONFLICT,
        ErrorKind::ConfigInvalid | ErrorKind::Unsupported => "云端配置无效或操作不受支持".into(),
        ErrorKind::IsADirectory | ErrorKind::NotADirectory => UNSAFE,
        ErrorKind::ChecksumMismatch => "传输校验失败，请检查文件后重试".into(),
        ErrorKind::Conflict if !e.is_temporary() => CONFLICT,
        _ => SyncError::Network,
    }
}
