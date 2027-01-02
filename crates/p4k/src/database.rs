//! Listings of a DataCore's records.

use crate::shelf::lock;
use sctoolbox_core::dcb::{DataCore, Hit};
use sctoolbox_plugins::module::{ErrorKind, HostError};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub struct Database {
    pub core: Arc<DataCore>,
    /// What was searched for last, in the XML of all records.
    last: Mutex<Option<(String, Arc<[Hit]>)>>,
    search: Mutex<Arc<AtomicBool>>,
}

/// Positions in the hits of a search, or without one in all records.
pub struct Records {
    core: Arc<DataCore>,
    hits: Option<Arc<[Hit]>>,
    rows: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordArgs {
    /// In the path or the XML of a record: takes all cores for a while.
    #[serde(default)]
    pub query: String,
    /// In the path.
    #[serde(default)]
    pub filter: String,
}

impl Database {
    pub fn new(core: DataCore) -> Self {
        Self { core: Arc::new(core), last: Mutex::default(), search: Mutex::default() }
    }

    pub fn list(&self, args: &RecordArgs) -> Result<Records, HostError> {
        let cancel = Arc::new(AtomicBool::new(false));
        std::mem::replace(&mut *lock(&self.search), cancel.clone()).store(true, Relaxed);
        let (query, filter) = (args.query.trim(), args.filter.trim().to_lowercase());
        let hits = if query.is_empty() {
            None
        } else {
            let known = lock(&self.last).as_ref().filter(|(last, _)| last == query).map(|(_, hits)| hits.clone());
            let hits = match known {
                Some(hits) => hits,
                None => {
                    let found = self.core.search(query, &cancel).map_err(|e| HostError::failed(format!("{e:#}")))?;
                    let cancelled = || HostError::new(ErrorKind::Cancelled, "another listing was asked for");
                    let hits: Arc<[Hit]> = found.ok_or_else(cancelled)?.into();
                    *lock(&self.last) = Some((query.into(), hits.clone()));
                    hits
                }
            };
            Some(hits)
        };
        let passes = |path: &str| filter.is_empty() || path.to_lowercase().contains(&filter);
        let rows = match &hits {
            Some(hits) => (0..).zip(hits.iter()).filter(|(_, hit)| passes(&hit.record.path)).map(|(i, _)| i).collect(),
            None => (0..).zip(self.core.records()).filter(|(_, record)| passes(&record.path)).map(|(i, _)| i).collect(),
        };
        Ok(Records { core: self.core.clone(), hits, rows })
    }
}

impl Records {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Of a search: how many lines each row has.
    pub fn lines(&self) -> Option<Vec<usize>> {
        let hits = self.hits.as_ref()?;
        Some(self.rows.iter().map(|&at| hits[at as usize].lines.len()).collect())
    }

    pub fn rows(&self, from: usize, to: usize) -> Json {
        let to = to.min(self.rows.len());
        let row = |&at: &u32| {
            let (record, lines) = match &self.hits {
                Some(hits) => (&hits[at as usize].record, &*hits[at as usize].lines),
                None => (&self.core.records()[at as usize], &[][..]),
            };
            let lines: Vec<Json> =
                lines.iter().map(|line| json!({ "number": line.number, "text": line.text })).collect();
            json!({ "record": record.index, "path": record.path, "lines": lines })
        };
        self.rows.get(from.min(to)..to).unwrap_or_default().iter().map(row).collect()
    }
}
