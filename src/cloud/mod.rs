pub mod credentials;
mod s3;
mod storage;

pub use s3::{operator, probe};
pub use storage::{ConnectionStatus, Storage};

// OpenDAL pools HTTP connections across sessions. A rescan can block in a
// .ignore read while CFAPI reuses that same connection to fetch the bytes.
// Keep the connection drivers running independently of both callers.
pub(crate) fn runtime() -> Result<&'static tokio::runtime::Runtime, &'static str> {
    use std::sync::LazyLock;
    use tokio::runtime::{Builder, Runtime};

    static NETWORK: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
    });
    NETWORK.as_ref().map_err(|_| "无法启动网络服务")
}
