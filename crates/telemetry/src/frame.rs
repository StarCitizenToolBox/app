//! A frame as plugins read it: the SDK's message with names in camel case,
//! enums by their names without the prefix, and only what is there.

use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, EnumDescriptor, Kind, MessageDescriptor, ReflectMessage, Value};
use sc_telemetry_proto::v1::{ContractDetails, TelemetryStreamResponse};
use serde_json::{Map, Value as Json};
use std::sync::{Arc, LazyLock};

/// What a plugin can listen to, by the names in the frame.
pub const PARTS: [&str; 7] = ["game", "vehicle", "weapons", "turret", "actor", "events", "forceFeedback"];

static FRAME: LazyLock<Option<MessageDescriptor>> = LazyLock::new(|| {
    let pool = DescriptorPool::decode(&include_bytes!(concat!(env!("OUT_DIR"), "/telemetry.bin"))[..]).ok()?;
    pool.get_message_by_name("sc.game.telemetry.v1.TelemetryStreamResponse")
});

/// The frame's message in the schemas.
pub fn descriptor() -> Option<MessageDescriptor> {
    FRAME.clone()
}

/// The details of the tracked contract come once; who listens later gets them
/// with every frame.
pub(crate) fn read(frame: &TelemetryStreamResponse, details: Option<&Arc<ContractDetails>>) -> Map<String, Json> {
    let mut frame = frame.clone();
    let contract = frame.actor.as_mut().and_then(|actor| actor.state.as_mut()?.tracked_contract.as_mut());
    if let (Some(contract), Some(details)) = (contract, details) {
        contract.details.get_or_insert_with(|| details.as_ref().clone());
    }
    let read = FRAME.clone().and_then(|known| DynamicMessage::decode(known, frame.encode_to_vec().as_slice()).ok());
    read.map(|message| fields(&message)).unwrap_or_default()
}

fn fields(message: &DynamicMessage) -> Map<String, Json> {
    let known = message.descriptor();
    // A number that is 0 is told; what has no value is not.
    let there = known.fields().filter(|field| !field.supports_presence() || message.has_field(field));
    there.map(|field| (field.json_name().to_string(), json(&message.get_field(&field), &field.kind()))).collect()
}

fn json(value: &Value, kind: &Kind) -> Json {
    match value {
        Value::Bool(value) => (*value).into(),
        Value::I32(value) => (*value).into(),
        Value::I64(value) => (*value).into(),
        Value::U32(value) => (*value).into(),
        Value::U64(value) => (*value).into(),
        // As many digits as it has, not what a double makes of them.
        Value::F32(value) => value.to_string().parse::<f64>().ok().and_then(finite).unwrap_or(Json::Null),
        Value::F64(value) => finite(*value).unwrap_or(Json::Null),
        Value::String(value) => value.as_str().into(),
        Value::Bytes(value) => value.to_vec().into(),
        Value::EnumNumber(number) => match kind {
            Kind::Enum(known) => name(known, *number),
            _ => (*number).into(),
        },
        Value::Message(message) => Json::Object(fields(message)),
        Value::List(values) => values.iter().map(|value| json(value, kind)).collect(),
        Value::Map(_) => Json::Null,
    }
}

fn finite(value: f64) -> Option<Json> {
    serde_json::Number::from_f64(value).map(Json::Number)
}

/// `GAME_STATE_IN_GAME` of `GameState` as `IN_GAME`; the number for one that is
/// newer than we are.
fn name(known: &EnumDescriptor, number: i32) -> Json {
    known.get_value(number).map_or_else(|| number.into(), |value| short(known.name(), value.name()).into())
}

/// An enum's value without the enum's name.
pub fn short<'a>(name: &str, value: &'a str) -> &'a str {
    let mut prefix = String::new();
    for (i, c) in name.char_indices() {
        if i > 0 && c.is_ascii_uppercase() {
            prefix.push('_');
        }
        prefix.push(c.to_ascii_uppercase());
    }
    value.strip_prefix(&prefix).and_then(|rest| rest.strip_prefix('_')).unwrap_or(value)
}
