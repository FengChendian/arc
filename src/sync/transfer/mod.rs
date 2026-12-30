use super::*;
use job::Control;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};

mod multipart;
const CHUNK: usize = 8 * 1024 * 1024;

pub(super) struct Transfer<'a> {
    pub op: &'a Session,
    pub control: &'a Control,
    pub cache: &'a Path,
}

fn fingerprint(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub(super) fn checkpoint<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(UNSAFE)?).map_err(|_| LOCAL)?;
    serde_json::to_writer(&mut temp, value).map_err(|_| LOCAL)?;
    temp.as_file().sync_all().map_err(|_| LOCAL)?;
    let file = temp.persist(path).map_err(|_| LOCAL)?;
    #[cfg(windows)]
    drive::exclude_checkpoint(&file);
    Ok(())
}
pub(super) fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() || local::is_link(&m) => Err(UNSAFE),
        Ok(_) => serde_json::from_reader(fs::File::open(path).map_err(|_| LOCAL)?)
            .map(Some)
            .map_err(|_| LOCAL),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LOCAL),
    }
}

impl Transfer<'_> {
    fn cache_key(&self, key: &str) -> String {
        fingerprint(format!("{}:{}", self.op.storage.id().unwrap_or_default(), key).as_bytes())
    }

    // Never stream a mutable application file directly to the network.
    #[cfg(test)]
    pub async fn upload(
        &self,
        key: &str,
        path: &Path,
        etag: Option<&str>,
        previous: Option<&Version>,
    ) -> Result<Version> {
        self.write_file(key, path, etag, previous, None).await
    }
    pub async fn write_file(
        &self,
        key: &str,
        path: &Path,
        etag: Option<&str>,
        previous: Option<&Version>,
        dispatch: Option<&mut history::Dispatch<'_>>,
    ) -> Result<Version> {
        let mut temp = tempfile::NamedTempFile::new().map_err(|_| LOCAL)?;
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
        }
        let mut file = options.open(path).map_err(|_| DRIVE_BUSY)?;
        let meta = file.metadata().map_err(|_| LOCAL)?;
        let mut digest = Sha256::new();
        let mut buf = vec![0; 256 * 1024];
        loop {
            self.control.check()?;
            let n = file.read(&mut buf).map_err(|_| LOCAL)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
            temp.write_all(&buf[..n]).map_err(|_| LOCAL)?;
        }
        drop(file);
        let digest = hex::encode(digest.finalize());
        if self.control.digest(path)? != digest {
            return Err(DRIVE_BUSY);
        }
        if let Some(d) = &dispatch
            && d.digest != digest
        {
            return Err(DRIVE_BUSY);
        }
        if let Some(old) = previous
            && etag == Some(old.etag.as_str())
            && old.digest == digest
            && meta.len() == old.size
        {
            return Ok(Version {
                modified: modified(&meta),
                ..old.clone()
            });
        }
        self.send_snapshot(key, temp.path(), etag, digest, modified(&meta), dispatch)
            .await
    }

    async fn send_snapshot(
        &self,
        key: &str,
        path: &Path,
        etag: Option<&str>,
        digest: String,
        modified: Option<std::time::SystemTime>,
        dispatch: Option<&mut history::Dispatch<'_>>,
    ) -> Result<Version> {
        let mut file = fs::File::open(path).map_err(|_| LOCAL)?;
        let size = file.metadata().map_err(|_| LOCAL)?.len();
        self.control.check()?;
        let tag = if size > CHUNK as u64 {
            self.multipart(
                key,
                multipart::Source::Local(&mut file),
                size,
                &digest,
                etag,
                dispatch,
            )
            .await?
        } else {
            self.control.start(size, 0);
            let mut bytes = Vec::with_capacity(size as usize);
            file.read_to_end(&mut bytes).map_err(|_| LOCAL)?;
            let coordinated = dispatch.is_some();
            if let Some(d) = dispatch {
                d.send(self.op).await?
            }
            let tag = if let Some(oss) = &self.op.oss {
                if coordinated && etag.is_some() {
                    oss.guarded_put(self.op, key, bytes, oss::WriteGuard::Journal)
                        .await?
                } else {
                    oss.put(self.op, key, etag, bytes).await?
                }
            } else {
                let put = self.op.write_with(key, bytes);
                let meta = match etag {
                    Some(v) => put.if_match(v),
                    None => put.if_not_exists(true),
                }
                .await
                .map_err(remote)?;
                meta.etag()
                    .ok_or("上传后未返回文件版本，请检查云端文件")?
                    .to_owned()
            };
            self.control.advance(size);
            tag
        };
        Ok(Version {
            digest,
            etag: tag,
            size,
            modified,
        })
    }

    pub async fn remote_digest(&self, key: &str, etag: &str, size: u64) -> Result<String> {
        let mut digest = Sha256::new();
        let mut received = 0;
        self.control.start(size, 0);
        let reader = self
            .op
            .reader_with(key)
            .if_match(etag)
            .await
            .map_err(remote)?;
        let mut stream = reader.into_stream(..).await.map_err(remote)?;
        while let Some(chunk) = stream.next().await {
            self.control.check()?;
            let data = chunk.map_err(remote)?.to_bytes();
            digest.update(&data);
            received += data.len() as u64;
            self.control.advance(data.len() as u64);
        }
        if size != received {
            return Err(SyncError::Network);
        }
        Ok(hex::encode(digest.finalize()))
    }
}

#[cfg(all(test, feature = "sandbox"))]
#[test]
fn sandbox_transfers_use_the_mock_for_single_and_multipart_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.bin");
    let mut profile = crate::sandbox::profile();
    profile.bucket = Uuid::new_v4().to_string();
    run(&profile, async |op| {
        let control = Control::default();
        let transfer = Transfer {
            op: &op,
            control: &control,
            cache: dir.path(),
        };
        op.prepare_directory("data/", Origin::Local).await?;
        let key = "data/sample.bin";
        let mut version = None;
        for size in [10, CHUNK + 1] {
            fs::write(&path, vec![0x42; size]).unwrap();
            let uploaded = transfer
                .upload(key, &path, version.as_deref(), None)
                .await?;
            assert_eq!(uploaded.size, size as u64);
            assert_eq!(
                transfer
                    .remote_digest(key, &uploaded.etag, uploaded.size)
                    .await?,
                uploaded.digest
            );
            version = Some(uploaded.etag);
        }
        Ok(())
    })
    .unwrap();
}
