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
fn checkpoint<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(UNSAFE)?).map_err(|_| LOCAL)?;
    serde_json::to_writer(&mut temp, value).map_err(|_| LOCAL)?;
    temp.as_file().sync_all().map_err(|_| LOCAL)?;
    temp.persist(path).map_err(|_| LOCAL)?;
    Ok(())
}
fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() || local::is_link(&m) => Err(UNSAFE),
        Ok(_) => serde_json::from_reader(fs::File::open(path).map_err(|_| LOCAL)?)
            .map(Some)
            .map_err(|_| LOCAL),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LOCAL),
    }
}

#[derive(Serialize, Deserialize)]
struct Download {
    etag: String,
    size: u64,
    parts: Vec<String>,
}

impl Transfer<'_> {
    fn cache_key(&self, key: &str) -> String {
        fingerprint(format!("{}:{}", self.op.storage.id().unwrap_or_default(), key).as_bytes())
    }

    // Never stream a mutable application file directly to the network.
    pub async fn upload(
        &self,
        key: &str,
        path: &Path,
        etag: Option<&str>,
        expected: Option<&str>,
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
        if expected.is_some_and(|v| v != digest) || self.control.digest(path)? != digest {
            return Err(DRIVE_BUSY);
        }
        self.send_snapshot(key, temp.path(), etag, digest, modified(&meta))
            .await
    }

    pub async fn send_snapshot(
        &self,
        key: &str,
        path: &Path,
        etag: Option<&str>,
        digest: String,
        modified: Option<std::time::SystemTime>,
    ) -> Result<Version> {
        let mut file = fs::File::open(path).map_err(|_| LOCAL)?;
        let size = file.metadata().map_err(|_| LOCAL)?.len();
        self.control.check()?;
        if self.op.oss.is_some() && etag.is_some() {
            // A HEAD followed by an unconditional PUT could overwrite a concurrent edit.
            return Err("OSS 不支持按文件版本安全覆盖，请将修改另存为新文件再同步".into());
        }
        let tag = if size > CHUNK as u64 {
            self.multipart(key, &mut file, size, &digest, etag).await?
        } else {
            self.control.start(size, 0);
            let mut bytes = Vec::with_capacity(size as usize);
            file.read_to_end(&mut bytes).map_err(|_| LOCAL)?;
            let tag = if let Some(oss) = &self.op.oss {
                oss.create(self.op, key, bytes).await?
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

    pub async fn download(
        &self,
        key: &str,
        path: &Path,
        old: Option<String>,
        etag: &str,
        size: u64,
    ) -> Result<Version> {
        let dir = path.parent().ok_or(UNSAFE)?;
        fs::create_dir_all(dir).map_err(|_| LOCAL)?;
        self.control.check()?;
        let (temp, digest) = if size > CHUNK as u64 {
            self.resume_download(key, etag, size).await?
        } else {
            let mut temp = tempfile::NamedTempFile::new_in(self.cache).map_err(|_| LOCAL)?;
            let digest = self.read_object(key, etag, size, &mut temp).await?;
            (temp.into_temp_path(), digest)
        };
        self.control.check()?;
        let modified = fs::metadata(&temp).ok().and_then(|m| modified(&m));
        if let Some(old) = old {
            local::commit::verified(self.cache, path, self.control, &old)?.publish(temp)?;
        } else {
            temp.persist_noclobber(path).map_err(|_| LOCAL)?;
        }
        Ok(Version {
            digest,
            etag: etag.into(),
            size,
            modified,
        })
    }

    pub async fn read_object(
        &self,
        key: &str,
        etag: &str,
        size: u64,
        mut output: impl Write,
    ) -> Result<String> {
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
            output.write_all(&data).map_err(|_| LOCAL)?;
            digest.update(&data);
            received += data.len() as u64;
            self.control.advance(data.len() as u64);
        }
        if size != received {
            return Err(SyncError::Network);
        }
        Ok(hex::encode(digest.finalize()))
    }

    async fn resume_download(
        &self,
        key: &str,
        etag: &str,
        size: u64,
    ) -> Result<(tempfile::TempPath, String)> {
        let id = self.cache_key(key);
        let record = self.cache.join(format!("download-{id}.json"));
        let data = self.cache.join(format!("download-{id}.part"));
        let mut state = load::<Download>(&record)?
            .filter(|s| s.etag == etag && s.size == size)
            .unwrap_or_else(|| Download {
                etag: etag.into(),
                size,
                parts: Vec::new(),
            });
        let mut previous = match fs::symlink_metadata(&data) {
            Ok(m) if !m.is_file() || local::is_link(&m) => return Err(UNSAFE),
            Ok(_) => Some(fs::File::open(&data).map_err(|_| LOCAL)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(LOCAL),
        };
        let mut temp = tempfile::NamedTempFile::new_in(self.cache).map_err(|_| LOCAL)?;
        let mut digest = Sha256::new();
        let mut offset = 0;
        let mut buf = vec![0; CHUNK];
        let result = async {
            for part in &state.parts {
                self.control.check()?;
                let n = (size - offset).min(CHUNK as u64) as usize;
                if n == 0
                    || previous
                        .as_mut()
                        .is_none_or(|file| file.read_exact(&mut buf[..n]).is_err())
                    || fingerprint(&buf[..n]) != *part
                {
                    break;
                }
                temp.write_all(&buf[..n]).map_err(|_| LOCAL)?;
                digest.update(&buf[..n]);
                offset += n as u64;
            }
            state.parts.truncate(offset.div_ceil(CHUNK as u64) as usize);
            drop(previous);
            let mut file = temp.persist(&data).map_err(|_| LOCAL)?;
            self.control.start(size, offset);
            while offset < size {
                self.control.check()?;
                let end = (offset + CHUNK as u64).min(size);
                let bytes = self
                    .op
                    .read_with(key)
                    .if_match(etag)
                    .range(offset..end)
                    .await
                    .map_err(remote)?
                    .to_bytes();
                if bytes.len() as u64 != end - offset {
                    return Err(SyncError::Network);
                }
                file.write_all(&bytes)
                    .and_then(|_| file.sync_data())
                    .map_err(|_| LOCAL)?;
                state.parts.push(fingerprint(&bytes));
                checkpoint(&record, &state)?;
                digest.update(&bytes);
                self.control.advance(end - offset);
                offset = end;
            }
            self.control.check()
        }
        .await;
        if result == Err(SyncError::Cancelled) {
            let _ = fs::remove_file(&data);
            let _ = fs::remove_file(&record);
        }
        result?;
        let _ = fs::remove_file(record);
        Ok((
            tempfile::TempPath::try_from_path(data).map_err(|_| LOCAL)?,
            hex::encode(digest.finalize()),
        ))
    }
}
