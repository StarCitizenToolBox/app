//! Writes the plugins' types for a frame, from the SDK's schemas:
//! `cargo run -p sctoolbox-telemetry --example types > ../plugins/packages/api/src/telemetry-frame.ts`

use prost_reflect::prost_types::source_code_info::Location;
use prost_reflect::{EnumDescriptor, Kind, MessageDescriptor};
use std::collections::BTreeSet;

fn comment(path: &[i32], places: &[Location], indent: &str) -> String {
    let found = places.iter().find(|place| place.path == path);
    let text = found.map(|place| {
        let text = [place.leading_comments(), place.trailing_comments()].join(" ");
        text.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /")
    });
    text.filter(|text| !text.is_empty()).map(|text| format!("{indent}/** {text} */\n")).unwrap_or_default()
}

/// `VehicleDoorState.DoorOpenState` as one name.
fn name(full: &str) -> String {
    full.trim_start_matches("sc.game.telemetry.v1.").replace('.', "")
}

fn main() {
    let frame = sctoolbox_telemetry::descriptor().expect("the schemas are built in");
    println!(
        "// Written by crates/telemetry/examples/types.rs of the app from the schemas of the Star Citizen SDK\n\
         // (https://github.com/cig-oss/starcitizen-sdk, sc-5.0.5), (c) Cloud Imperium Games, under the Star Citizen\n\
         // Developer Terms and Licence. Not edited by hand.\n"
    );
    let (mut waiting, mut known) = (vec![Kind::Message(frame)], BTreeSet::new());
    while let Some(kind) = waiting.pop() {
        match kind {
            Kind::Message(message) if known.insert(message.full_name().to_string()) => one(&message, &mut waiting),
            Kind::Enum(values) if known.insert(values.full_name().to_string()) => choices(&values),
            _ => {}
        }
    }
}

fn one(message: &MessageDescriptor, waiting: &mut Vec<Kind>) {
    let file = message.parent_file();
    let places = file.file_descriptor_proto().source_code_info.as_ref().map(|info| info.location.clone());
    let places = places.unwrap_or_default();
    let path = message.path().to_vec();
    let own =
        if message.name() == "TelemetryStreamResponse" { "TelemetryFrame".into() } else { name(message.full_name()) };
    let about = comment(&path, &places, "").replace(" */\n", "\n * @since 1.0\n */\n").replacen("/** ", "/**\n * ", 1);
    let about = if about.is_empty() { "/** @since 1.0 */\n".into() } else { about };
    println!("{about}export interface {own} {{");
    for field in message.fields() {
        let kind = match field.kind() {
            Kind::Bool => "boolean".into(),
            Kind::String => "string".into(),
            Kind::Message(inner) => name(inner.full_name()),
            Kind::Enum(values) => name(values.full_name()),
            _ => "number".into(),
        };
        let kind = if field.is_list() { format!("{kind}[]") } else { kind };
        let maybe = if field.supports_presence() { "?" } else { "" };
        println!("{}  {}{maybe}: {kind}", comment(field.path(), &places, "  "), field.json_name());
        waiting.push(field.kind());
    }
    println!("}}\n");
}

fn choices(values: &EnumDescriptor) {
    let names = values.values().map(|value| format!("\"{}\"", sctoolbox_telemetry::short(values.name(), value.name())));
    println!(
        "/** @since 1.0 */\nexport type {} =\n  | {}\n",
        name(values.full_name()),
        names.collect::<Vec<_>>().join("\n  | ")
    );
}
