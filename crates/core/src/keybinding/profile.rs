//! defaultProfile.xml: every action, its default inputs, the activation modes.

use super::input::{Device, Input, is_mouse_key};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use xmltree::Element;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivationMode {
    pub name: String,
    pub on_press: bool,
    pub on_hold: bool,
    pub on_release: bool,
    pub multi_tap: u32,
    /// Single presses wait until it is clear that no double tap follows.
    pub multi_tap_blocks: bool,
    /// Seconds; `None` when the mode has none.
    pub press_threshold: Option<f64>,
    pub release_threshold: Option<f64>,
    /// Held longer than this, a toggle ends with the release.
    pub release_delay: Option<f64>,
    /// Repeats while held.
    pub repeats: bool,
}

#[derive(Debug, Clone)]
pub struct Action {
    /// `map/name`.
    pub id: String,
    pub map: String,
    pub name: String,
    /// A localization key (`@ui_CIPitchUp`); empty when the game hides it.
    pub label: String,
    pub description: String,
    pub activation_mode: Option<String>,
    /// Bound defaults only.
    pub defaults: BTreeMap<Device, Input>,
    default_modes: BTreeMap<Device, String>,
    /// Its page in the game's response curves: only axes have one.
    pub option_group: Option<String>,
    /// What the player may bind it on.
    pub devices: BTreeSet<Device>,
}

impl Action {
    pub fn mode_for(&self, device: Device) -> Option<&str> {
        self.default_modes.get(&device).or(self.activation_mode.as_ref()).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct ActionMap {
    pub name: String,
    pub label: String,
    pub category: String,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Default)]
pub struct DefaultProfile {
    pub maps: Vec<ActionMap>,
    pub modes: BTreeMap<String, ActivationMode>,
    by_id: HashMap<String, (usize, usize)>,
}

impl DefaultProfile {
    /// Parses the text form (the archive stores CryXML).
    pub fn parse(xml: &str) -> Result<Self> {
        let root = Element::parse(xml.as_bytes()).context("defaultProfile.xml")?;
        let mut profile = Self::default();
        read_modes(&root, &mut profile.modes);
        for map in elements(&root, "actionmap") {
            let Some(name) = map.attributes.get("name") else { continue };
            let actions = elements(map, "action").filter_map(|a| read_action(name, a)).collect();
            profile.maps.push(ActionMap {
                name: name.clone(),
                label: attribute(map, "UILabel"),
                category: attribute(map, "UICategory"),
                actions,
            });
        }
        for (m, map) in profile.maps.iter().enumerate() {
            for (a, action) in map.actions.iter().enumerate() {
                profile.by_id.insert(action.id.clone(), (m, a));
            }
        }
        Ok(profile)
    }

    pub fn action(&self, id: &str) -> Option<&Action> {
        let (map, action) = *self.by_id.get(id)?;
        Some(&self.maps[map].actions[action])
    }

    pub fn actions(&self) -> impl Iterator<Item = &Action> {
        self.maps.iter().flat_map(|map| &map.actions)
    }

    pub fn map(&self, name: &str) -> Option<&ActionMap> {
        self.maps.iter().find(|map| map.name == name)
    }
}

pub(super) fn elements<'a>(parent: &'a Element, name: &'a str) -> impl Iterator<Item = &'a Element> {
    parent.children.iter().filter_map(|n| n.as_element()).filter(move |e| e.name == name)
}

fn attribute(element: &Element, name: &str) -> String {
    element.attributes.get(name).map(|v| v.trim().to_owned()).unwrap_or_default()
}

fn read_modes(element: &Element, modes: &mut BTreeMap<String, ActivationMode>) {
    for child in element.children.iter().filter_map(|n| n.as_element()) {
        if child.name != "ActivationMode" {
            read_modes(child, modes);
            continue;
        }
        let Some(name) = child.attributes.get("name") else { continue };
        let flag = |key: &str| child.attributes.get(key).is_some_and(|v| v == "1");
        let seconds = |key: &str| child.attributes.get(key)?.parse().ok().filter(|v: &f64| *v >= 0.0);
        let mode = ActivationMode {
            name: name.clone(),
            on_press: flag("onPress"),
            on_hold: flag("onHold"),
            on_release: flag("onRelease"),
            multi_tap: child.attributes.get("multiTap").and_then(|v| v.parse().ok()).unwrap_or(1),
            multi_tap_blocks: child.attributes.get("multiTapBlock").is_none_or(|v| v != "0"),
            press_threshold: seconds("pressTriggerThreshold"),
            release_threshold: seconds("releaseTriggerThreshold"),
            release_delay: seconds("releaseTriggerDelay").filter(|v| *v > 0.0),
            repeats: flag("retriggerable"),
        };
        modes.insert(name.clone(), mode);
    }
}

fn read_action(map: &str, element: &Element) -> Option<Action> {
    let name = element.attributes.get("name")?;
    let mut defaults = BTreeMap::new();
    let mut default_modes = BTreeMap::new();
    let mut devices = BTreeSet::new();
    for device in Device::ALL {
        if let Some(body) = element.attributes.get(device.xml_name()) {
            devices.insert(device);
            let input = Input::parse_body(device, body, 1);
            if !input.is_unbound() {
                defaults.insert(device, input);
            }
        }
    }
    // `<gamepad activationMode=".." input=".."/>` or with `<inputdata input=".."/>` inside.
    for child in element.children.iter().filter_map(|n| n.as_element()) {
        let Some(device) = Device::from_xml_name(&child.name) else { continue };
        if let Some(mode) = child.attributes.get("activationMode") {
            default_modes.insert(device, mode.clone());
        }
        let first = || elements(child, "inputdata").find_map(|e| e.attributes.get("input"));
        if let Some(body) = child.attributes.get("input").or_else(first) {
            devices.insert(device);
            defaults.remove(&device);
            let input = Input::parse_body(device, body, 1);
            if !input.is_unbound() {
                defaults.insert(device, input);
            }
        }
    }
    // Mouse buttons are kept under the keyboard attribute (keyboard="mouse3");
    // the game binds them through the mouse slot.
    if let Some(keyboard) = defaults.remove(&Device::Keyboard) {
        if is_mouse_key(keyboard.key()) {
            defaults.entry(Device::Mouse).or_insert(keyboard.on(Device::Mouse));
        } else {
            defaults.insert(Device::Keyboard, keyboard);
        }
    }
    // Both share one column in the game's options.
    if devices.contains(&Device::Keyboard) {
        devices.insert(Device::Mouse);
    } else if devices.contains(&Device::Mouse) && !defaults.get(&Device::Mouse).is_some_and(Input::is_axis) {
        devices.insert(Device::Keyboard);
    }
    let mode = ["activationMode", "ActivationMode"].iter().find_map(|key| element.attributes.get(*key));
    Some(Action {
        id: format!("{map}/{name}"),
        map: map.to_owned(),
        name: name.clone(),
        label: attribute(element, "UILabel"),
        description: attribute(element, "UIDescription"),
        activation_mode: mode.cloned(),
        option_group: element.attributes.get("optionGroup").cloned(),
        defaults,
        default_modes,
        devices,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reads_maps_modes_and_defaults() {
        let profile = DefaultProfile::parse(include_str!("../../tests/fixtures/defaultProfile.xml")).unwrap();
        assert!(profile.map("seat_general").is_some() && profile.map("spaceship_movement").is_some());
        assert_eq!(profile.modes["delayed_press"].press_threshold, Some(0.25));
        assert_eq!(profile.modes["press"].press_threshold, None);
        assert_eq!(profile.modes["double_tap"].multi_tap, 2);
        assert!(profile.modes["double_tap"].multi_tap_blocks && !profile.modes["tap"].repeats);
        assert_eq!(profile.modes["tap"].release_delay, None);

        let exit = profile.action("seat_general/v_emergency_exit").unwrap();
        assert_eq!(exit.defaults[&Device::Keyboard].to_string(), "kb1_lshift+u");
        assert!(!exit.defaults.contains_key(&Device::Joystick));
        assert_eq!(exit.devices, BTreeSet::from([Device::Keyboard, Device::Mouse, Device::Joystick]));

        // Mouse keys under `keyboard` belong to the mouse.
        let cycle = profile.action("seat_general/v_operator_mode_cycle_forward").unwrap();
        assert!(!cycle.defaults.contains_key(&Device::Keyboard));
        assert_eq!(cycle.defaults[&Device::Mouse].to_string(), "mo1_mouse3");

        let destruct = profile.action("spaceship_movement/v_self_destruct").unwrap();
        assert!(!destruct.defaults.contains_key(&Device::Gamepad));
        assert_eq!(destruct.mode_for(Device::Gamepad), Some("delayed_press_medium"));
        assert_eq!(profile.action("player/gp_group").unwrap().defaults[&Device::Gamepad].key(), "dpad_up");
    }

    #[test]
    fn broken_xml_is_an_error() {
        assert!(DefaultProfile::parse("<profile><actionmap").is_err());
    }
}
