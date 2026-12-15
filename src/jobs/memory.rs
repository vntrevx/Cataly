//! Transition memory and once-per-change emission (WS req. 4, OJ req. 3-6), shared by every job kind.
//! A tick loads its job's memory, asks [`Memory::transition`] for each condition, and commits the
//! collected writes only after its events are in the stream.

use std::collections::{BTreeMap, HashMap};

use crate::store::MemoryWrite;

/// The stored conditions of one job (live or dry), plus the changes a tick makes to them.
#[derive(Debug, Clone)]
pub(crate) struct Memory {
    job: String,
    dry: bool,
    entries: HashMap<String, BTreeMap<String, String>>,
    changed: HashMap<(String, String), usize>,
    sequence: usize,
}

impl Memory {
    pub(crate) fn new(job: &str, dry: bool, rows: Vec<(String, String, String)>) -> Self {
        let mut entries = HashMap::<String, BTreeMap<String, String>>::new();
        for (subject, condition, value) in rows {
            entries.entry(condition).or_default().insert(subject, value);
        }
        Self {
            job: job.to_string(),
            dry,
            entries,
            changed: HashMap::new(),
            sequence: 0,
        }
    }

    pub(crate) fn get(&self, subject: &str, condition: &str) -> Option<&str> {
        self.entries
            .get(condition)?
            .get(subject)
            .map(String::as_str)
    }

    /// Stores `value`; returns `true` when it differs from what was stored (a transition, including the
    /// first value), `false` when it is the same.
    pub(crate) fn transition(&mut self, subject: &str, condition: &str, value: &str) -> bool {
        if self.get(subject, condition) == Some(value) {
            return false;
        }
        self.entries
            .entry(condition.to_string())
            .or_default()
            .insert(subject.to_string(), value.to_string());
        self.record(subject, condition);
        true
    }

    /// Every stored `(subject, value)` with this condition, sorted by subject.
    pub(crate) fn with_condition(&self, condition: &str) -> Vec<(String, String)> {
        self.condition(condition)
            .into_iter()
            .flatten()
            .map(|(s, v)| (s.clone(), v.clone()))
            .collect()
    }

    pub(super) fn condition(&self, condition: &str) -> Option<&BTreeMap<String, String>> {
        self.entries.get(condition)
    }

    /// Forgets a condition; returns what was stored.
    pub(crate) fn clear(&mut self, subject: &str, condition: &str) -> Option<String> {
        let previous = self.entries.get_mut(condition)?.remove(subject);
        if previous.is_some() {
            self.record(subject, condition);
        }
        previous
    }

    fn record(&mut self, subject: &str, condition: &str) {
        self.changed
            .insert((subject.to_owned(), condition.to_owned()), self.sequence);
        self.sequence += 1;
    }

    /// Emit one write per key in last-change order. An absent final value is a deletion.
    pub(crate) fn into_writes(mut self) -> Vec<MemoryWrite> {
        let mut changes: Vec<_> = self.changed.into_iter().collect();
        changes.sort_unstable_by_key(|(_, order)| *order);
        changes
            .into_iter()
            .map(|((subject, condition), _)| MemoryWrite {
                job: self.job.clone(),
                value: self
                    .entries
                    .get_mut(&condition)
                    .and_then(|values| values.remove(&subject)),
                subject,
                condition,
                dry: self.dry,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_only_on_change_and_collects_one_write_per_key() {
        let mut m = Memory::new("j", false, vec![("s".into(), "c".into(), "ok".into())]);
        assert!(!m.transition("s", "c", "ok"));
        assert!(m.transition("s", "c", "bad"));
        assert!(!m.transition("s", "c", "bad"));
        assert!(m.transition("s", "c", "worse"));
        assert!(m.transition("t", "c", "new"));
        assert_eq!(m.clear("t", "c").as_deref(), Some("new"));
        assert_eq!(m.clear("t", "c"), None);
        assert_eq!(m.get("s", "c"), Some("worse"));
        let writes = m.into_writes();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].value.as_deref(), Some("worse"));
        assert_eq!(writes[1].value, None);
    }

    #[test]
    fn conditions_are_independent_and_writes_keep_last_change_order() {
        let rows = [
            ("z", "c", "old"),
            ("a", "c", "original"),
            ("a", "other", "isolated"),
            ("z", "c", "later"),
        ]
        .into_iter()
        .map(|(s, c, v)| (s.to_string(), c.to_string(), v.to_string()))
        .collect();
        let mut m = Memory::new("j", true, rows);
        assert_eq!(
            m.with_condition("c"),
            vec![
                ("a".to_string(), "original".to_string()),
                ("z".to_string(), "later".to_string()),
            ]
        );
        assert_eq!(m.with_condition("missing"), Vec::<(String, String)>::new());
        assert_eq!(m.get("a", "other"), Some("isolated"));
        assert_eq!(m.get("a", "missing"), None);
        assert!(m.transition("z", "c", "next"));
        assert!(m.transition("a", "other", "changed"));
        assert_eq!(m.clear("z", "c").as_deref(), Some("next"));
        assert!(m.transition("b", "c", "new"));
        assert_eq!(m.clear("missing", "c"), None);
        assert_eq!(m.clear("a", "missing"), None);
        assert!(!m.transition("a", "c", "original"));
        assert!(m.transition("a", "c", "updated"));
        assert_eq!(m.get("z", "c"), None);
        assert_eq!(m.get("a", "other"), Some("changed"));
        assert_eq!(
            m.with_condition("c"),
            vec![
                ("a".to_string(), "updated".to_string()),
                ("b".to_string(), "new".to_string()),
            ]
        );
        let writes = m.into_writes();
        assert!(writes.iter().all(|w| w.job == "j" && w.dry));
        assert_eq!(
            writes
                .iter()
                .map(|w| (w.subject.as_str(), w.condition.as_str(), w.value.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("a", "other", Some("changed")),
                ("z", "c", None),
                ("b", "c", Some("new")),
                ("a", "c", Some("updated")),
            ]
        );
    }
}
