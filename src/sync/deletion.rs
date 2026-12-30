//! Review destructive sync plans and bind approval to both revisions of each path.
use super::*;
use history::Plan;
use reconcile::Work;
use remote::Objects;

pub(super) type DeletePlan = Vec<(String, Origin, String)>;

impl Binding {
    pub(super) fn review_message(&self) -> Option<String> {
        self.deletion_list()
            .map(|_| SyncError::ConfirmDeletes.to_string())
    }
    pub fn deletion_list(&self) -> Option<&[(String, Origin, String)]> {
        (!self.delete_review.is_empty()).then_some(&self.delete_review)
    }
    pub fn approve_deletes(&mut self) -> bool {
        if self.progress.is_some() || self.delete_review.is_empty() {
            return false;
        }
        self.approved = Some(self.delete_review.clone());
        true
    }

    pub(super) fn review_deletes(
        &mut self,
        works: &[Work],
        files: &BTreeSet<String>,
        objects: &Objects,
        paired: &BTreeSet<String>,
        changed: &mut bool,
    ) -> Result<()> {
        let mut deletes = vec![];
        let mut excluded = false;
        for w in works {
            let t = &self.tracks[&w.key];
            let (Some(local), Some(head)) = (t.tip(), &w.log.graph.head) else {
                continue;
            };
            let remote = &head.step;
            let side = match (w.plan, local.content.deleted(), remote.content.deleted()) {
                (Plan::Push, true, false) => Origin::Cloud,
                (Plan::Pull, false, true) => Origin::Local,
                _ => continue,
            };
            // A verified move retains a live copy. Only count genuinely
            // destructive operations towards bulk deletion review.
            if !t.excluded && paired.contains(&w.key) {
                continue;
            }
            excluded |= t.excluded;
            deletes.push((w.key.clone(), side, format!("{}:{}", local.rev, remote.rev)));
        }
        let n = deletes.len();
        let clear = files.is_empty()
            || objects.is_empty()
            || (deletes.iter().any(|(k, _, _)| !k.ends_with('/'))
                && (files.iter().all(|k| k.ends_with('/'))
                    || objects.keys().all(|k| k.ends_with('/'))));
        let review = self.approved.as_ref().map_or(
            excluded
                || !self.delete_review.is_empty()
                || clear
                || n >= 10
                || (n >= 3 && 10 * n >= self.versions.len() * 3),
            |old| old != &deletes,
        );
        if n != 0 && review {
            if self.delete_review != deletes {
                self.delete_review = deletes;
                *changed = true
            }
            return Err(SyncError::ConfirmDeletes);
        }
        if !self.delete_review.is_empty() {
            self.delete_review.clear();
            *changed = true
        }
        Ok(())
    }
}
