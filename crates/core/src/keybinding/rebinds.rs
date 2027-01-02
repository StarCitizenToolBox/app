//! The player's overrides, and the files they live in.

use super::input::{Device, Input};
use super::profile::elements;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use xmltree::{AttributeMap, Element, EmitterConfig, XMLNode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebind {
    pub input: Input,
    pub activation_mode: Option<String>,
    pub multi_tap: Option<u32>,
}

impl Rebind {
    pub fn new(input: Input) -> Self {
        Self { input, activation_mode: None, multi_tap: None }
    }
}

/// By action id (`map/name`), one slot per device as the game stores them.
pub type Rebinds = BTreeMap<String, BTreeMap<Device, Rebind>>;

/// Joystick numbers: as recorded in the file → as shown now.
pub type Renumber = BTreeMap<u32, u32>;

/// An `<options>` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceOption {
    pub device: Device,
    pub instance: u32,
    pub product: Option<String>,
}

/// `Profiles/default/actionmaps.xml` (its content under `<ActionProfiles>`) or
/// a layout from `Controls/Mappings` (directly under `<ActionMaps>`). Only the
/// `<actionmap>`s and the sticks' `<options>` are rewritten; curves,
/// inversion, `<modifiers>` and everything unknown stay as they are.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileDocument {
    root: Element,
}

const EMPTY: &str = r#"<ActionMaps>
 <ActionProfiles version="1" optionsVersion="2" rebindVersion="2" profileName="default">
  <options type="keyboard" instance="1" Product="Keyboard  {6F1D2B61-D5A0-11CF-BFC7-444553540000}"/>
  <modifiers />
 </ActionProfiles>
</ActionMaps>"#;

impl ProfileDocument {
    pub fn parse(xml: &str) -> Result<Self> {
        Ok(Self { root: Element::parse(xml.as_bytes()).context("not a control profile")? })
    }

    /// What the game writes for a player who changed nothing.
    pub fn empty() -> Self {
        Self::parse(EMPTY).unwrap_or_else(|_| Self { root: Element::new("ActionMaps") })
    }

    pub fn is_layout(&self) -> bool {
        self.root.get_child("ActionProfiles").is_none()
    }

    fn container(&self) -> &Element {
        self.root.get_child("ActionProfiles").unwrap_or(&self.root)
    }

    fn container_mut(&mut self) -> &mut Element {
        if self.is_layout() {
            return &mut self.root;
        }
        self.root.get_mut_child("ActionProfiles").expect("checked above")
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.container().attributes.get(name).map(String::as_str)
    }

    /// A layout's `label` or `description` in the game's list.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.root.get_child("CustomisationUIHeader")?.attributes.get(name).map(String::as_str)
    }

    pub fn options(&self) -> Vec<DeviceOption> {
        let read = |e: &Element| {
            Some(DeviceOption {
                device: Device::from_xml_name(e.attributes.get("type")?)?,
                instance: e.attributes.get("instance")?.parse().ok()?,
                product: e.attributes.get("Product").filter(|p| !p.trim().is_empty()).cloned(),
            })
        };
        elements(self.container(), "options").filter_map(read).collect()
    }

    pub fn rebinds(&self) -> Rebinds {
        let mut all = Rebinds::new();
        for map in elements(self.container(), "actionmap") {
            let Some(map_name) = map.attributes.get("name") else { continue };
            for action in elements(map, "action") {
                let Some(name) = action.attributes.get("name") else { continue };
                let mut slots = BTreeMap::<Device, Rebind>::new();
                for element in elements(action, "rebind") {
                    let Some(rebind) = read_rebind(element) else { continue };
                    let device = rebind.input.device;
                    // A layout may clear js1, js2 and js3 one by one: a real
                    // binding wins over a clear.
                    if rebind.input.is_unbound() && slots.get(&device).is_some_and(|r| !r.input.is_unbound()) {
                        continue;
                    }
                    slots.insert(device, rebind);
                }
                if !slots.is_empty() {
                    all.insert(format!("{map_name}/{name}"), slots);
                }
            }
        }
        all
    }

    /// Replaces every `<actionmap>`; `map_order` is the game's order.
    pub fn set_rebinds(&mut self, rebinds: &Rebinds, map_order: &[&str]) {
        let mut maps = BTreeMap::<(usize, &str), Vec<XMLNode>>::new();
        for (id, slots) in rebinds.iter().filter(|(_, slots)| !slots.is_empty()) {
            let Some((map, name)) = id.split_once('/') else { continue };
            let rank = map_order.iter().position(|m| *m == map).unwrap_or(map_order.len());
            let mut action = element("action", [("name", name.to_owned())]);
            for rebind in slots.values() {
                let mut line = element("rebind", [("input", rebind.input.to_string())]);
                if let Some(mode) = &rebind.activation_mode {
                    line.attributes.insert("activationMode".into(), mode.clone());
                }
                if let Some(taps) = rebind.multi_tap {
                    line.attributes.insert("multiTap".into(), taps.to_string());
                }
                action.children.push(XMLNode::Element(line));
            }
            maps.entry((rank, map)).or_default().push(XMLNode::Element(action));
        }
        let container = self.container_mut();
        container.children.retain(|n| n.as_element().is_none_or(|e| e.name != "actionmap"));
        for ((_, name), actions) in maps {
            let mut map = element("actionmap", [("name", name.to_owned())]);
            map.children = actions;
            container.children.push(XMLNode::Element(map));
        }
    }

    /// Renumbers the sticks' `<options>` and names the product of each. What
    /// is inside a line (inversion, curves) moves with its stick.
    pub fn set_joysticks(&mut self, products: &BTreeMap<u32, String>, renumber: &Renumber) {
        let container = self.container_mut();
        let mut seen = BTreeSet::new();
        for node in &mut container.children {
            let Some(line) = node.as_mut_element().filter(|e| is_joystick(e)) else { continue };
            let Some(old) = line.attributes.get("instance").and_then(|v| v.parse().ok()) else { continue };
            let instance = renumber.get(&old).copied().unwrap_or(old);
            line.attributes.insert("instance".into(), instance.to_string());
            if let Some(product) = products.get(&instance) {
                line.attributes.insert("Product".into(), product.clone());
            }
            seen.insert(instance);
        }
        let anchor = container
            .children
            .iter()
            .position(|n| n.as_element().is_some_and(|e| e.name == "modifiers" || e.name == "actionmap"));
        let at = anchor.unwrap_or(container.children.len());
        let added: Vec<XMLNode> = products
            .iter()
            .filter(|(instance, _)| !seen.contains(instance))
            .map(|(instance, product)| {
                let attributes =
                    [("type", "joystick".into()), ("instance", instance.to_string()), ("Product", product.clone())];
                XMLNode::Element(element("options", attributes))
            })
            .collect();
        container.children.splice(at..at, added);
    }

    pub fn to_xml(&self) -> Result<String> {
        self.write(false)
    }

    fn write(&self, declaration: bool) -> Result<String> {
        let config =
            EmitterConfig::new().perform_indent(true).indent_string(" ").write_document_declaration(declaration);
        let mut xml = Vec::new();
        self.root.write_with_config(&mut xml, config)?;
        Ok(String::from_utf8(xml)?)
    }

    /// A file for `Controls/Mappings` that the game's "load profile" screen
    /// and `pp_RebindKeys` take, with this document's device options.
    pub fn to_layout(&self, name: &str, rebinds: &Rebinds, map_order: &[&str]) -> Result<String> {
        let mut instances = BTreeSet::from([(Device::Keyboard, 1), (Device::Mouse, 1)]);
        let used = rebinds.values().flat_map(BTreeMap::values);
        instances.extend(used.map(|rebind| (rebind.input.device, rebind.input.instance)));
        let mut devices = Element::new("devices");
        devices.children = instances
            .into_iter()
            .map(|(d, i)| XMLNode::Element(element(d.xml_name(), [("instance", i.to_string())])))
            .collect();
        let mut header = element(
            "CustomisationUIHeader",
            [("label", name.to_owned()), ("description", String::new()), ("image", String::new())],
        );
        header.children.push(XMLNode::Element(devices));
        let mut root = element(
            "ActionMaps",
            [
                ("version", "1".to_owned()),
                ("optionsVersion", "2".to_owned()),
                ("rebindVersion", "2".to_owned()),
                ("profileName", name.to_owned()),
            ],
        );
        root.children.push(XMLNode::Element(header));
        root.children.extend(elements(self.container(), "options").cloned().map(XMLNode::Element));
        root.children.push(XMLNode::Element(Element::new("modifiers")));
        let mut layout = Self { root };
        layout.set_rebinds(rebinds, map_order);
        layout.write(true)
    }
}

fn is_joystick(element: &Element) -> bool {
    element.name == "options" && element.attributes.get("type").is_some_and(|t| t == "joystick")
}

fn element<const N: usize>(name: &str, attributes: [(&str, String); N]) -> Element {
    let mut element = Element::new(name);
    element.attributes = attributes.into_iter().map(|(k, v)| (k.into(), v)).collect::<AttributeMap<_, _>>();
    element
}

fn read_rebind(element: &Element) -> Option<Rebind> {
    let raw = element.attributes.get("input").map_or("", String::as_str);
    let input = if raw.trim().is_empty() {
        // <rebind device="joystick" input=" "/>
        Input::unbound(Device::from_xml_name(element.attributes.get("device")?)?, 1)
    } else {
        Input::parse(raw)?
    };
    Some(Rebind {
        input,
        activation_mode: element.attributes.get("activationMode").cloned(),
        multi_tap: element.attributes.get("multiTap").and_then(|v| v.parse().ok()),
    })
}

/// Exchanges two stick numbers in every binding.
pub fn swap_joysticks(rebinds: &mut Rebinds, a: u32, b: u32) {
    for rebind in rebinds.values_mut().filter_map(|slots| slots.get_mut(&Device::Joystick)) {
        rebind.input.instance = swapped(rebind.input.instance, a, b);
    }
}

pub(super) fn swapped(number: u32, a: u32, b: u32) -> u32 {
    match number {
        n if n == a => b,
        n if n == b => a,
        n => n,
    }
}

/// Adds a swap to those not saved yet, so that saving rewrites each
/// `<options>` line once, to its final number.
pub fn compose_renumber(pending: &Renumber, a: u32, b: u32) -> Renumber {
    let origin: BTreeMap<u32, u32> = pending.iter().map(|(old, now)| (*now, *old)).collect();
    let numbers: BTreeSet<u32> = [a, b].into_iter().chain(origin.keys().copied()).collect();
    numbers
        .into_iter()
        .map(|now| (origin.get(&now).copied().unwrap_or(now), swapped(now, a, b)))
        .filter(|(old, now)| old != now)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ACTION_MAPS: &str = include_str!("../../tests/fixtures/actionmaps.xml");

    fn document() -> ProfileDocument {
        ProfileDocument::parse(ACTION_MAPS).unwrap()
    }

    fn input(rebinds: &Rebinds, id: &str, device: Device) -> String {
        rebinds[id][&device].input.to_string()
    }

    #[test]
    fn a_real_binding_beats_a_clear() {
        let document = document();
        assert!(!document.is_layout());
        assert_eq!(document.options().iter().filter(|o| o.device == Device::Joystick).count(), 2);
        let rebinds = document.rebinds();
        assert_eq!(input(&rebinds, "spaceship_movement/v_strafe_up", Device::Joystick), "js2_button5");
        let mode = &rebinds["spaceship_movement/v_strafe_up"][&Device::Joystick].activation_mode;
        assert_eq!(mode.as_deref(), Some("tap"));
    }

    #[test]
    fn writing_keeps_what_it_does_not_know() {
        let mut document = document();
        let mut rebinds = document.rebinds();
        let jump = Rebind::new(Input::parse("kb1_lalt+j").unwrap());
        rebinds.insert("player/jump".into(), BTreeMap::from([(Device::Keyboard, jump)]));
        document.set_rebinds(&rebinds, &["spaceship_movement", "spaceship_targeting", "player"]);
        document.set_joysticks(&BTreeMap::new(), &Renumber::from([(1, 2), (2, 1)]));

        let xml = document.to_xml().unwrap();
        let read = ProfileDocument::parse(&xml).unwrap();
        assert_eq!(read.rebinds(), rebinds);
        let first =
            elements(read.container(), "options").find(|e| is_joystick(e) && e.attributes["instance"] == "1").unwrap();
        assert!(first.attributes["Product"].contains("NXT L"));
        assert!(first.get_child("flight_move_strafe_longitudinal").is_some());
        assert!(xml.contains("<modifiers"));
        // Maps in the game's order, options before them.
        let at = |needle: &str| xml.find(needle).unwrap();
        assert!(at("<options") < at("\"spaceship_movement\""));
        assert!(at("\"spaceship_movement\"") < at("\"spaceship_targeting\""));
        assert!(at("\"spaceship_targeting\"") < at("\"player\""));
    }

    #[test]
    fn a_new_stick_gets_a_line_before_the_modifiers() {
        let mut document = ProfileDocument::empty();
        document.set_joysticks(&BTreeMap::from([(1, "A".into()), (2, "B".into())]), &Renumber::new());
        let products: Vec<_> = document.options().into_iter().skip(1).map(|o| (o.instance, o.product)).collect();
        assert_eq!(products, [(1, Some("A".into())), (2, Some("B".into()))]);
        let xml = document.to_xml().unwrap();
        assert!(xml.find("joystick").unwrap() < xml.find("<modifiers").unwrap());
    }

    #[test]
    fn an_exported_layout_reads_back() {
        let document = document();
        let order = ["spaceship_movement", "spaceship_targeting"];
        let xml = document.to_layout("sctoolbox_测试 & <1>", &document.rebinds(), &order).unwrap();
        let layout = ProfileDocument::parse(&xml).unwrap();
        assert!(layout.is_layout());
        assert_eq!(layout.attribute("profileName"), Some("sctoolbox_测试 & <1>"));
        assert_eq!(layout.header("label"), Some("sctoolbox_测试 & <1>"));
        assert_eq!(layout.rebinds(), document.rebinds());
        assert_eq!(layout.options(), document.options());
        assert!(xml.starts_with("<?xml") && xml.contains(r#"<joystick instance="2""#), "{xml}");
    }

    #[test]
    fn swapping_moves_joystick_bindings_only() {
        let original = document().rebinds();
        let mut rebinds = original.clone();
        swap_joysticks(&mut rebinds, 1, 2);
        assert_eq!(input(&rebinds, "spaceship_movement/v_strafe_up", Device::Joystick), "js1_button5");
        assert_eq!(input(&rebinds, "spaceship_targeting/lock1", Device::Joystick), "js2_hat1_left");
        swap_joysticks(&mut rebinds, 1, 2);
        assert_eq!(rebinds, original);
    }

    #[test]
    fn renumbering_composes() {
        let once = compose_renumber(&Renumber::new(), 1, 2);
        assert_eq!(once, Renumber::from([(1, 2), (2, 1)]));
        assert_eq!(compose_renumber(&once, 1, 2), Renumber::new());
        // What was 1 is at 2 now and moves on to 3.
        assert_eq!(compose_renumber(&once, 2, 3), Renumber::from([(1, 3), (2, 1), (3, 2)]));
    }
}
