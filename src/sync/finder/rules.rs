use super::*;
use sha2::{Digest, Sha256};

impl Track {
    // Older Finder journals have no cached rule. Pull it again even when
    // the remote revision has not changed. Never use bytes from another tip.
    pub(in crate::sync) fn needs_rule(&self) -> bool {
        local::rule_file(&self.key)
            && self.base.as_ref().is_some_and(|h| {
                matches!(h.step.content, Content::File { .. })
                    && self.rule_text.as_ref().is_none_or(|text| {
                        hex::encode(Sha256::digest(text.as_bytes())) != h.step.content.digest()
                    })
            })
    }

    pub(in crate::sync) async fn cache_rule(
        &mut self,
        io: &Transfer<'_>,
        object: &str,
        head: &Head,
    ) -> Result<()> {
        if !local::rule_file(&self.key) {
            return Ok(());
        }
        let Some(version) = head.live() else {
            self.rule_text = None;
            return Ok(());
        };
        let bytes = io
            .op
            .read_with(object)
            .if_match(&version.etag)
            .await
            .map_err(remote)?
            .to_vec();
        if bytes.len() as u64 != version.size
            || hex::encode(Sha256::digest(&bytes)) != version.digest
        {
            return Err(history::BAD);
        }
        let text = String::from_utf8(bytes).map_err(|_| ".ignore 必须使用 UTF-8 编码")?;
        local::Rules::default().parse("", &text, None)?;
        self.rule_text = Some(text);
        Ok(())
    }
}

impl Binding {
    // Keys are ordered so each ancestor's .ignore precedes its descendants.
    // A pending Finder edit is the local tip until reconciliation accepts it.
    pub(super) fn finder_rules(
        &self,
        mut report: Option<&mut ExclusionReport>,
    ) -> Result<local::Rules> {
        let mut rules = local::Rules::default();
        let mut files: Vec<_> = self
            .tracks
            .values()
            .filter(|t| local::rule_file(&t.key))
            .collect();
        files.sort_by_key(|t| t.key.matches('/').count());
        for t in files {
            if rules.excludes(&t.key) {
                continue;
            }
            let Some(Content::File { sha256, .. }) = t.tip().map(|s| &s.content) else {
                continue;
            };
            let dir = &t.key[..t.key.len() - ".ignore".len()];
            let staged;
            let text = if !t.pending.is_empty() {
                staged = fs::read_to_string(self.staged(&t.key)).map_err(|_| LOCAL)?;
                if hex::encode(Sha256::digest(staged.as_bytes())) != *sha256 {
                    return Err(DRIVE_BUSY);
                }
                &staged
            } else if t.needs_rule() {
                rules.deferred.insert(dir.to_owned(), history::RETRY);
                continue;
            } else {
                t.rule_text.as_ref().ok_or(history::BAD)?
            };
            rules.parse(dir, text, report.as_deref_mut())?;
        }
        Ok(rules)
    }

    pub(in crate::sync) fn save_exclusions(&self, mut report: ExclusionReport) -> Result<()> {
        self.finder_rules(Some(&mut report))?;
        let path = self.metadata_dir(false)?.join("exclusions.json");
        if transfer::load::<ExclusionReport>(&path)?.as_ref() != Some(&report) {
            transfer::checkpoint(&path, &report)?;
        }
        Ok(())
    }
}
