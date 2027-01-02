//! JSON data as a program left it, the reference's `Json`: like `serde_json::Value`, but its strings and keys are
//! [`HostString`]s, so a string with an unpaired surrogate stays exactly as the program had it.

use crate::{HostString, Json};

/// JSON data as a program left it: its result. Strings and keys keep unpaired surrogates ([`HostString`]);
/// [`Data::to_json`] gives a `serde_json::Value`, with U+FFFD for each.
#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(HostString),
    Array(Vec<Data>),
    /// Keys in the order the program's object had them.
    Object(Vec<(HostString, Data)>),
    /// A function in a run's result under [`TranslateFunctions::Mark`](crate::TranslateFunctions::Mark), the
    /// reference's `Host.functionMarker`. Its JSON leaves it out, as `JSON.stringify` does the function: an object's
    /// key is left out, an array's item and a whole result are `null`.
    FunctionMarker,
}

/// How deep `Data::copy` and `Data::discard` recurse at a time: little stack, and as deep as data usually is.
const LEVELS: usize = 64;

impl Data {
    /// The data as a `serde_json::Value`, with U+FFFD for each unpaired surrogate.
    pub fn to_json(&self) -> Json {
        match self {
            Data::Null | Data::FunctionMarker => Json::Null,
            Data::Bool(b) => Json::Bool(*b),
            Data::Number(n) => Json::Number(n.clone()),
            Data::String(s) => Json::String(s.to_string_lossy().into_owned()),
            // Plain loops rather than iterator chains, whose frames a debug build stacks up each level.
            Data::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.to_json());
                }
                Json::Array(out)
            }
            Data::Object(fields) => {
                let mut out = serde_json::Map::new();
                for (k, v) in fields {
                    if !matches!(v, Data::FunctionMarker) {
                        out.insert(k.to_string_lossy().into_owned(), v.to_json());
                    }
                }
                Json::Object(out)
            }
        }
    }

    /// The data of a `serde_json::Value`.
    pub fn from_json(json: &Json) -> Self {
        match json {
            Json::Null => Data::Null,
            Json::Bool(b) => Data::Bool(*b),
            Json::Number(n) => Data::Number(n.clone()),
            Json::String(s) => Data::String(s.into()),
            Json::Array(items) => Data::Array(items.iter().map(Data::from_json).collect()),
            Json::Object(map) => Data::Object(
                map.iter()
                    .map(|(k, v)| (k.into(), Data::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// The string, when the data is one.
    pub fn as_string(&self) -> Option<&HostString> {
        match self {
            Data::String(s) => Some(s),
            _ => None,
        }
    }

    /// The JSON text `JSON.stringify` writes for the data: compact, an unpaired surrogate as a `\u` escape.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Data::Null | Data::FunctionMarker => out.push_str("null"),
            Data::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Data::Number(n) => out.push_str(&Json::Number(n.clone()).to_string()),
            Data::String(s) => write_string(out, s),
            Data::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Data::Object(fields) => {
                out.push('{');
                let fields = fields
                    .iter()
                    .filter(|(_, v)| !matches!(v, Data::FunctionMarker));
                for (i, (k, v)) in fields.enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_string(out: &mut String, s: &HostString) {
    if let Some(text) = s.as_str() {
        out.push_str(&Json::String(text.to_owned()).to_string());
        return;
    }
    out.push('"');
    for unit in char::decode_utf16(s.to_utf16().iter().copied()) {
        match unit {
            Ok(c) => {
                let quoted = Json::String(c.to_string()).to_string();
                out.push_str(&quoted[1..quoted.len() - 1]);
            }
            Err(e) => out.push_str(&format!("\\u{:04x}", e.unpaired_surrogate())),
        }
    }
    out.push('"');
}

impl PartialEq<Json> for Data {
    /// Equal when the data is well formed and has the same JSON; numbers compare as `serde_json` does. An object's keys
    /// compare in order, or by name without `preserve-order`, when `Json` keeps none.
    fn eq(&self, other: &Json) -> bool {
        match (self, other) {
            (Data::Null, Json::Null) => true,
            (Data::Bool(a), Json::Bool(b)) => a == b,
            (Data::Number(a), Json::Number(b)) => a == b,
            (Data::String(a), Json::String(b)) => a == b,
            (Data::Array(a), Json::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == b)
            }
            #[cfg(feature = "preserve-order")]
            (Data::Object(a), Json::Object(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((ka, va), (kb, vb))| ka == kb && va == vb)
            }
            #[cfg(not(feature = "preserve-order"))]
            (Data::Object(a), Json::Object(b)) => {
                if a.len() != b.len() {
                    return false;
                }
                if a.len() <= 16 {
                    a.iter().enumerate().all(|(i, (k, v))| {
                        k.as_str().and_then(|s| b.get(s)).is_some_and(|j| v == j)
                            && a[..i].iter().all(|(prev, _)| prev != k)
                    })
                } else {
                    let mut seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                        a.len(),
                        Default::default(),
                    );
                    a.iter().all(|(k, v)| {
                        k.as_str()
                            .filter(|s| seen.insert(*s))
                            .and_then(|s| b.get(s))
                            .is_some_and(|j| v == j)
                    })
                }
            }
            _ => false,
        }
    }
}

impl From<Json> for Data {
    fn from(json: Json) -> Self {
        Data::from_json(&json)
    }
}

impl std::fmt::Display for Data {
    /// The JSON text `JSON.stringify` writes for the data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_json_string())
    }
}

impl Data {
    /// Whether it is `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Data::Null)
    }

    /// The value at `key`, when the data is an object that has it.
    pub fn get(&self, key: &str) -> Option<&Data> {
        match self {
            Data::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// A copy made recursing at most `LEVELS` deep at a time, so data of any depth (a durable call's, which the host
    /// makes) copies on any stack.
    pub(crate) fn copy(&self) -> Data {
        self.copy_within(LEVELS)
    }

    fn copy_within(&self, levels: usize) -> Data {
        match self {
            Data::Array(_) | Data::Object(_) if levels == 0 => self.copy_deep(),
            Data::Array(items) => {
                Data::Array(items.iter().map(|i| i.copy_within(levels - 1)).collect())
            }
            Data::Object(fields) => Data::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), v.copy_within(levels - 1)))
                    .collect(),
            ),
            scalar => scalar.clone(),
        }
    }

    /// A copy made with a stack of its own.
    fn copy_deep(&self) -> Data {
        enum Open<'d> {
            Array(std::slice::Iter<'d, Data>, Vec<Data>),
            Object(
                std::slice::Iter<'d, (HostString, Data)>,
                Vec<(HostString, Data)>,
                Option<HostString>,
            ),
        }
        let mut open = Vec::new();
        let mut next = self;
        loop {
            let mut done = match next {
                Data::Array(items) => {
                    open.push(Open::Array(items.iter(), Vec::with_capacity(items.len())));
                    None
                }
                Data::Object(fields) => {
                    let copied = Vec::with_capacity(fields.len());
                    open.push(Open::Object(fields.iter(), copied, None));
                    None
                }
                scalar => Some(scalar.clone()),
            };
            // The copy goes into what holds it, which may be complete in turn.
            loop {
                match open.last_mut() {
                    None => return done.unwrap_or(Data::Null),
                    Some(Open::Array(rest, copied)) => {
                        copied.extend(done.take());
                        if let Some(item) = rest.next() {
                            next = item;
                            break;
                        }
                    }
                    Some(Open::Object(rest, copied, key)) => {
                        if let (Some(k), Some(v)) = (key.take(), done.take()) {
                            copied.push((k, v));
                        }
                        if let Some((k, v)) = rest.next() {
                            *key = Some(k.clone());
                            next = v;
                            break;
                        }
                    }
                }
                done = match open.pop() {
                    Some(Open::Array(_, copied)) => Some(Data::Array(copied)),
                    Some(Open::Object(_, copied, _)) => Some(Data::Object(copied)),
                    None => None,
                };
            }
        }
    }

    /// Drops the data recursing at most `LEVELS` deep at a time, as `copy` makes it.
    pub(crate) fn discard(self) {
        let mut deeper = Vec::new();
        self.drop_within(LEVELS, &mut deeper);
        while let Some(d) = deeper.pop() {
            d.drop_within(LEVELS, &mut deeper);
        }
    }

    /// Drops `levels` levels of the data, leaving what is deeper in `deeper`.
    fn drop_within(self, levels: usize, deeper: &mut Vec<Data>) {
        match self {
            Data::Array(_) | Data::Object(_) if levels == 0 => deeper.push(self),
            Data::Array(items) => items
                .into_iter()
                .for_each(|i| i.drop_within(levels - 1, deeper)),
            Data::Object(fields) => fields
                .into_iter()
                .for_each(|(_, v)| v.drop_within(levels - 1, deeper)),
            _ => {}
        }
    }

    /// The data as a host value, for what saves it.
    pub(crate) fn to_host(&self) -> crate::HostValue {
        use crate::HostValue;
        match self {
            Data::Null => HostValue::Null,
            Data::FunctionMarker => HostValue::FunctionMarker,
            Data::Bool(b) => HostValue::Bool(*b),
            Data::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
            Data::String(s) => HostValue::String(s.clone()),
            Data::Array(items) => HostValue::array(items.iter().map(Data::to_host)),
            Data::Object(fields) => HostValue::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_host()))
                    .collect(),
            ),
        }
    }

    /// The data a host value saved by `to_host` holds.
    pub(crate) fn from_host(v: &crate::HostValue) -> Self {
        use crate::HostValue;
        match v {
            HostValue::Bool(b) => Data::Bool(*b),
            HostValue::Number(n) => match crate::HostValue::Number(*n).to_json() {
                Some(Json::Number(n)) => Data::Number(n),
                _ => Data::Null,
            },
            HostValue::String(s) => Data::String(s.clone()),
            HostValue::Array(items) => Data::Array(
                items
                    .iter()
                    .map(|i| i.as_ref().map_or(Data::Null, Data::from_host))
                    .collect(),
            ),
            HostValue::Object(fields) => Data::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), Data::from_host(v)))
                    .collect(),
            ),
            _ => Data::Null,
        }
    }
}

/// Data a run holds for its host (its metadata, a durable call's data), which the host makes and may nest at any depth:
/// dropped without recursing.
pub struct Kept(pub Data);

impl Kept {
    pub fn into_inner(mut self) -> Data {
        std::mem::replace(&mut self.0, Data::Null)
    }
}

impl std::ops::Deref for Kept {
    type Target = Data;

    fn deref(&self) -> &Data {
        &self.0
    }
}

impl std::ops::DerefMut for Kept {
    fn deref_mut(&mut self) -> &mut Data {
        &mut self.0
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        std::mem::replace(&mut self.0, Data::Null).discard();
    }
}

impl From<&str> for Data {
    fn from(s: &str) -> Self {
        Data::String(s.into())
    }
}

impl From<String> for Data {
    fn from(s: String) -> Self {
        Data::String(s.into())
    }
}

impl From<HostString> for Data {
    fn from(s: HostString) -> Self {
        Data::String(s)
    }
}
