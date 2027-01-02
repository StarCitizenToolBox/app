//! The native abilities of this app, and the gate in front of them.

use crate::manifest::{Declared, Right, Shown};
use crate::module::{Caller, EventSource, HostError, Module};
use serde_json::{Map, Value as Json, json};
use std::sync::Arc;

/// Who has an event source, and the parameters it was granted with.
type Source = (Arc<dyn Module>, &'static EventSource, Vec<Json>);

/// Hears of each call that was let through: the plugin, the operation, and why
/// it failed.
pub type Watch = Arc<dyn Fn(&str, &str, Option<&HostError>) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Modules(Vec<Arc<dyn Module>>, Option<Watch>);

impl Modules {
    /// Adds the abilities of one domain.
    pub fn with(mut self, module: impl Module + 'static) -> Self {
        self.0.push(Arc::new(module));
        self
    }

    /// Tells `watch` what plugins do, on their threads.
    pub fn watched(mut self, watch: Watch) -> Self {
        self.1 = Some(watch);
        self
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<dyn Module>> {
        self.0.iter()
    }

    /// The names of everything a plugin can call, listen to and declare, each
    /// with the capability it needs: what the SDKs are compared with.
    pub fn interface(&self) -> Json {
        let named = |names: &[&str]| names.iter().map(|name| ((*name).into(), Json::Null)).collect::<Map<_, _>>();
        let (mut ops, mut events) = (named(crate::session::OPS), named(&["message"]));
        let mut capabilities = Vec::new();
        for module in &self.0 {
            let op = |op: &crate::module::Op| (format!("{}.{}", module.name(), op.name), op.needs.into());
            ops.extend(module.ops().iter().map(op));
            events.extend(module.events().iter().map(|event| (event.name.into(), event.needs.into())));
            capabilities.extend(module.capabilities().into_iter().map(|capability| capability.name));
        }
        capabilities.sort_unstable();
        json!({ "ops": ops, "events": events, "capabilities": capabilities })
    }

    /// A manifest's entry in words, or what is wrong with it.
    pub fn describe(&self, declared: &Declared) -> Result<Shown, String> {
        let (module, capability) = (self.0.iter())
            .find_map(|module| {
                let capability = module.capabilities().into_iter().find(|capability| capability.name == declared.name);
                capability.map(|capability| (module, capability))
            })
            .ok_or_else(|| format!("unknown capability {:?}", declared.name))?;
        let params = Json::Object(declared.params.clone());
        let text = module.describe(&capability, &params).map_err(|error| format!("{}: {error}", declared.name))?;
        Ok(Shown {
            name: declared.name.clone(),
            text,
            reason: declared.reason.clone(),
            risk: (capability.risk)(&params),
        })
    }

    /// The one way from a plugin to anything native. `rights` are those of the
    /// signed manifest the user agreed to.
    pub(crate) fn call(
        &self,
        name: &str,
        args: &Json,
        rights: &[Right],
        caller: impl FnOnce(Vec<Json>) -> Caller,
    ) -> Result<Json, HostError> {
        let unknown = || HostError::invalid(format!("there is no {name}"));
        let (module, op) = name.split_once('.').ok_or_else(unknown)?;
        let module = self.0.iter().find(|candidate| candidate.name() == module).ok_or_else(unknown)?;
        let op = module.ops().iter().find(|candidate| candidate.name == op).ok_or_else(unknown)?;
        let caller = caller(grants(name, op.needs, rights)?);
        let result = module.call(op.name, args, &caller);
        if let Some(watch) = &self.1 {
            watch(&caller.plugin, name, result.as_ref().err());
        }
        result
    }

    /// The same gate for a file a page shows without reading it.
    pub(crate) fn open(
        &self,
        source: &Json,
        rights: &[Right],
        caller: impl FnOnce(Vec<Json>) -> Caller,
    ) -> Result<std::fs::File, HostError> {
        let files = self.0.iter().find(|module| module.name() == "files");
        let files = files.ok_or_else(|| HostError::invalid("there are no files here"))?;
        let needs = if source["scope"] == "picked" { "files.pick" } else { "files.read" };
        files.open(source, &caller(grants("a picture from a file", Some(needs), rights)?))
    }

    pub(crate) fn is_quick(&self, name: &str) -> bool {
        let Some((module, op)) = name.split_once('.') else { return false };
        self.0.iter().any(|own| own.name() == module && own.is_quick(op))
    }

    /// The same gate for what scripts listen to.
    pub(crate) fn source(&self, name: &str, rights: &[Right]) -> Result<Source, HostError> {
        let mut all = self.0.iter().flat_map(|module| module.events().iter().map(move |source| (module, source)));
        let found = all.find(|(_, source)| source.name == name);
        let (module, source) = found.ok_or_else(|| HostError::invalid(format!("there are no events {name:?}")))?;
        Ok((module.clone(), source, grants(name, source.needs, rights)?))
    }

    pub(crate) fn close(&self, session: u64) {
        self.0.iter().for_each(|module| module.close(session));
    }
}

/// The parameters of what the manifest declares for a capability; at least one
/// when something is needed.
fn grants(what: &str, needs: Option<&str>, rights: &[Right]) -> Result<Vec<Json>, HostError> {
    let Some(needed) = needs else { return Ok(Vec::new()) };
    let grants: Vec<_> = rights.iter().filter(|right| right.name == needed).map(|right| right.params.clone()).collect();
    if grants.is_empty() {
        return Err(HostError::denied(format!("{what} needs {needed}, which the manifest doesn't declare")));
    }
    Ok(grants)
}

/// For [`crate::module::Capability::describe`]: parameters are a closed list
/// too, so that nothing in a manifest goes unread.
pub fn only_keys(params: &Json, known: &[&str]) -> Result<(), String> {
    match params.as_object().and_then(|params| params.keys().find(|key| !known.contains(&key.as_str()))) {
        Some(key) => Err(format!("unknown parameter {key:?}")),
        None => Ok(()),
    }
}

/// A list of at least one short text.
pub fn strings<'a>(params: &'a Json, key: &str) -> Result<Vec<&'a str>, String> {
    let list = params.get(key).and_then(Json::as_array).ok_or_else(|| format!("{key:?} is a list of texts"))?;
    let list: Option<Vec<_>> =
        list.iter().map(|item| item.as_str().filter(|s| !s.is_empty() && s.len() <= 200)).collect();
    list.filter(|list| !list.is_empty() && list.len() <= 50).ok_or_else(|| format!("{key:?} is a list of texts"))
}

/// A text argument.
pub fn text<'a>(args: &'a Json, key: &str) -> Result<&'a str, HostError> {
    args.get(key).and_then(Json::as_str).ok_or_else(|| HostError::invalid(format!("{key:?} is a text")))
}
