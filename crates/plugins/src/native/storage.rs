//! A plugin's own small store: one JSON file.

use crate::module::{Caller, Capability, ErrorKind, HostError, Module, Op};
use crate::modules::text;
use serde_json::{Map, Value as Json, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

const LIMIT: usize = 1 << 20;

pub struct Storage {
    data: PathBuf,
    /// What is on disk, for the plugins that used it.
    stores: Mutex<HashMap<String, Map<String, Json>>>,
}

impl Storage {
    pub fn new(data: &Path) -> Self {
        Self { data: data.to_path_buf(), stores: Mutex::default() }
    }
}

/// Where a plugin's store and its `own` folder are.
pub(crate) fn plugin_data(data: &Path, plugin: &str) -> PathBuf {
    data.join(plugin)
}

impl Module for Storage {
    fn name(&self) -> &'static str {
        "storage"
    }

    fn capabilities(&self) -> Vec<Capability> {
        Vec::new()
    }

    fn ops(&self) -> &'static [Op] {
        const fn op(name: &'static str) -> Op {
            Op { name, needs: None }
        }
        const OPS: &[Op] = &[op("get"), op("set"), op("remove"), op("keys")];
        OPS
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let file = plugin_data(&self.data, &caller.plugin).join("storage.json");
        let mut stores = self.stores.lock().unwrap_or_else(PoisonError::into_inner);
        // Gone with the plugin, which may be here anew.
        if !stores.contains_key(&caller.plugin) || !file.exists() {
            stores.insert(caller.plugin.clone(), crate::store::read(&file).map_err(HostError::failed)?.0);
        }
        let store = stores.entry(caller.plugin.clone()).or_default();
        match op {
            "get" => return Ok(store.get(text(args, "key")?).cloned().unwrap_or_default()),
            "keys" => return Ok(json!(store.keys().collect::<Vec<_>>())),
            _ => {}
        }
        let mut changed = store.clone();
        let key = text(args, "key")?;
        if op == "set" {
            changed.insert(key.into(), args["value"].clone());
        } else {
            changed.remove(key);
        }
        let json = serde_json::to_vec(&changed).map_err(HostError::failed)?;
        if json.len() > LIMIT {
            return Err(HostError::new(ErrorKind::Limit, "the store is full"));
        }
        crate::store::write(&file, &json).map_err(HostError::failed)?;
        *store = changed;
        Ok(Json::Null)
    }
}
