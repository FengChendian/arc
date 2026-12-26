#[derive(Clone)]
pub struct SyncFile {
    pub path: String,
    pub size: u64,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Syncing,
    Paused,
    Failed,
    Done,
}
