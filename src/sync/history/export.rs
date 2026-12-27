use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;

// Export the exact cloud side shown in the conflict dialog, never the
// current path unconditionally. A changed tip invalidates the user's choice.
pub(crate) struct Export {
    storage: Storage,
    prefix: String,
    key: String,
    repo: Uuid,
    step: Step,
    roots: Vec<PathBuf>,
}
impl Workspace {
    pub(crate) fn conflict_export(&self, index: usize, key: &str) -> Option<Export> {
        let b = self.entries.get(index)?.binding.as_ref()?;
        let step = b.tracks.get(key)?.conflict.as_ref()?.remote.clone();
        if !matches!(step.content, Content::File { .. }) {
            return None;
        }
        Some(Export {
            storage: self.profile(b.storage_id)?.clone(),
            prefix: b.prefix.clone(),
            key: key.into(),
            repo: b.repo?,
            step,
            roots: self.bindings().map(|(_, b)| b.local.clone()).collect(),
        })
    }
}
#[cfg(target_os = "macos")]
impl Binding {
    pub(in crate::sync) fn fetch_version(
        &self,
        storage: &Storage,
        key: &str,
        dest: &Path,
    ) -> Result<()> {
        let head = self
            .tracks
            .get(key)
            .and_then(|t| t.base.as_ref())
            .ok_or(BAD)?;
        if !matches!(head.step.content, Content::File { .. }) {
            return Err(UNSAFE);
        }
        Export {
            storage: storage.clone(),
            prefix: self.prefix.clone(),
            key: key.to_string(),
            repo: self.repo.ok_or(BAD)?,
            step: head.step.clone(),
            roots: vec![self.local.clone()],
        }
        .save(dest)
    }
}

impl Export {
    pub(crate) fn save(self, dest: &Path) -> Result<()> {
        #[cfg(feature = "sandbox")]
        crate::sandbox::check_export(dest)?;
        let dir = dest
            .parent()
            .ok_or(UNSAFE)?
            .canonicalize()
            .map_err(|_| LOCAL)?;
        if self.roots.iter().any(|root| dir.starts_with(root)) {
            return Err("请将云端文件另存到同步盘之外".into());
        }
        let name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| valid_component(s))
            .ok_or(UNSAFE)?;
        let path = dir.join(name);
        let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(|_| LOCAL)?;
        run(&self.storage, async |op| {
            let log_key = journal_key(&self.prefix, &self.key);
            let stat = op.object(&log_key).await?.ok_or(BAD)?;
            let mut t = Track::new(&self.key);
            let log = read_log(&op, &self.prefix, self.repo, &mut t, Some(&stat)).await?;
            let h = log
                .graph
                .head
                .filter(|h| h.step == self.step)
                .ok_or(RETRY)?;
            if log.graph.pending.is_some() {
                return Err(WAIT);
            }
            let object = format!("{}{}", self.prefix, self.key);
            let reader = op
                .reader_with(&object)
                .if_match(h.etag.as_deref().ok_or(BAD)?)
                .await
                .map_err(remote)?;
            let mut stream = reader.into_stream(..).await.map_err(remote)?;
            let mut hash = Sha256::new();
            let mut size = 0u64;
            while let Some(part) = stream.next().await {
                let bytes = part.map_err(remote)?.to_bytes();
                size += bytes.len() as u64;
                if size > self.step.content.size() {
                    return Err(BAD);
                }
                hash.update(&bytes);
                file.write_all(&bytes).map_err(|_| LOCAL)?;
            }
            if size != self.step.content.size()
                || hex::encode(hash.finalize()) != self.step.content.digest()
            {
                return Err(BAD);
            }
            Ok(())
        })?;
        file.as_file().sync_all().map_err(|_| LOCAL)?;
        file.persist_noclobber(path)
            .map_err(|_| "无法保存副本，请使用未被占用的文件名")?;
        Ok(())
    }
}
