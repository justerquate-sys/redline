//! Items the person removed from "needs attention" (`<data>/attention-dismissed.json`): a job id and when it was
//! removed. A job stays hidden only while it has not changed since, so asking for the video again (a new job, or the
//! same job's new save attempt) shows a new failure again. Nothing is deleted: transcripts, files and the video's
//! records stay, and the video is not excluded from anything.
use parking_lot::Mutex;
use scribe_common::{Result, atomic_json, now, read_json_optional};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

/// Records kept at most (the oldest go first).
const MAX: usize = 5000;

pub(crate) struct Dismissals {
    path: PathBuf,
    items: Mutex<BTreeMap<String, String>>,
}
impl Dismissals {
    /// A damaged file is only a list of hidden notices: it never stops the helper, the notices just show again.
    pub fn open(data: &std::path::Path) -> Self {
        let path = data.join("attention-dismissed.json");
        let items = read_json_optional(&path)
            .ok()
            .flatten()
            .and_then(|v| v["items"].as_object().cloned())
            .map(|m| {
                m.into_iter()
                    .filter(|(id, _)| crate::jobs::valid_id(id))
                    .filter_map(|(id, at)| at.as_str().map(|at| (id, at.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            items: Mutex::new(items),
        }
    }
    /// Hidden: dismissed, and not updated after that.
    pub fn hidden(&self, job: &Value) -> bool {
        let id = job["id"].as_str().unwrap_or("");
        let updated = job["updated_at"].as_str().unwrap_or("");
        self.items
            .lock()
            .get(id)
            .is_some_and(|at| updated <= at.as_str())
    }
    pub fn add(&self, ids: &[String]) -> Result<usize> {
        let stamp = now();
        let mut items = self.items.lock();
        let mut next = items.clone();
        let mut count = 0;
        for id in ids.iter().filter(|id| crate::jobs::valid_id(id)) {
            next.insert(id.clone(), stamp.clone());
            count += 1;
        }
        while next.len() > MAX {
            let oldest = next
                .iter()
                .min_by(|a, b| a.1.cmp(b.1))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => next.remove(&k),
                None => break,
            };
        }
        atomic_json(&self.path, &json!({"schema_version":1,"items":next}))?;
        *items = next;
        Ok(count)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn dismissed_until_changed_and_kept_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        let job = json!({"id":id,"updated_at":"2026-01-01T00:00:00Z"});
        let d = Dismissals::open(dir.path());
        assert!(!d.hidden(&job));
        assert_eq!(d.add(&[id.clone(), "../bad".into()]).unwrap(), 1);
        assert!(d.hidden(&job));
        let again = Dismissals::open(dir.path());
        assert!(again.hidden(&job), "survives a restart");
        let changed = json!({"id":id,"updated_at":"2999-01-01T00:00:00Z"});
        assert!(!again.hidden(&changed), "a new attempt shows again");
        std::fs::write(dir.path().join("attention-dismissed.json"), b"{broken").unwrap();
        assert!(
            !Dismissals::open(dir.path()).hidden(&job),
            "a damaged file only shows notices again"
        );
    }
}
