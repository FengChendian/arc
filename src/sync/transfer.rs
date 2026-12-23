use super::{
    CONFLICT, LOCAL, Result, UNSAFE,
    local::{hash, modified},
    model::Version,
    remote,
};
use futures_lite::StreamExt;
use opendal::Operator;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

const CHUNK: usize = 8 * 1024 * 1024;

pub async fn download(
    op: &Operator,
    key: &str,
    path: &Path,
    old: Option<String>,
    etag: &str,
    size: u64,
) -> Result<Version> {
    let dir = path.parent().ok_or(UNSAFE)?;
    fs::create_dir_all(dir).map_err(|_| LOCAL)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| LOCAL)?;
    let digest = read_object(op, key, etag, size, &mut temp).await?;
    // Windows may finalize the timestamp only when the writer closes.
    let temp = temp.into_temp_path();
    let modified = fs::metadata(&temp).ok().and_then(|m| modified(&m));
    if let Some(old) = old {
        if hash(path)? != old {
            return Err(CONFLICT);
        }
        temp.persist(path).map_err(|_| LOCAL)?;
    } else {
        temp.persist_noclobber(path).map_err(|_| LOCAL)?;
    }
    Ok(Version {
        digest,
        etag: etag.to_owned(),
        size,
        modified,
    })
}

pub async fn read_object(
    op: &Operator,
    key: &str,
    etag: &str,
    size: u64,
    mut output: impl Write,
) -> Result<String> {
    let mut digest = Sha256::new();
    let mut received = 0;
    let reader = op.reader_with(key).if_match(etag).await.map_err(remote)?;
    let mut stream = reader.into_stream(..).await.map_err(remote)?;
    while let Some(chunk) = stream.next().await {
        let data = chunk.map_err(remote)?.to_bytes();
        output.write_all(&data).map_err(|_| LOCAL)?;
        digest.update(&data);
        received += data.len() as u64;
    }
    if size != received {
        return Err("下载不完整，请重试");
    }
    Ok(hex::encode(digest.finalize()))
}

pub async fn upload(op: &Operator, key: &str, path: &Path, etag: Option<&str>) -> Result<Version> {
    let mut file = fs::File::open(path).map_err(|_| LOCAL)?;
    let modified = modified(&file.metadata().map_err(|_| LOCAL)?);
    let writer = op.writer_with(key).chunk(CHUNK);
    let mut writer = match etag {
        Some(tag) => writer.if_match(tag),
        None => writer.if_not_exists(true),
    }
    .await
    .map_err(remote)?;
    let mut digest = Sha256::new();
    let mut size = 0;
    let result = async {
        loop {
            let mut buf = vec![0; CHUNK];
            let n = file.read(&mut buf).map_err(|_| LOCAL)?;
            if n == 0 {
                break;
            }
            buf.truncate(n);
            size += n as u64;
            digest.update(&buf);
            writer.write(buf).await.map_err(remote)?;
        }
        writer.close().await.map_err(remote)
    }
    .await;
    if result.is_err() {
        let _ = writer.abort().await;
    }
    let meta = result?;
    let etag = meta
        .etag()
        .ok_or("上传后未返回文件版本，请检查云端文件")?
        .to_owned();
    Ok(Version {
        digest: hex::encode(digest.finalize()),
        etag,
        size,
        modified,
    })
}
