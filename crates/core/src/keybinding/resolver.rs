//! What is in effect, and what clashes.

use super::input::{Device, Input};
use super::profile::{Action, DefaultProfile};
use super::rebinds::{Rebind, Rebinds};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// Nothing bound, and no default.
    None,
    Default,
    /// Something else than the default.
    Custom,
    /// The default was removed.
    Cleared,
}

/// One action on one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub device: Device,
    /// What triggers it now.
    pub input: Option<Input>,
    pub state: SlotState,
    pub activation_mode: Option<String>,
    pub mode_changed: bool,
    /// So many presses, where the player set that.
    pub multi_tap: Option<u32>,
}

impl Slot {
    pub fn is_modified(&self) -> bool {
        matches!(self.state, SlotState::Custom | SlotState::Cleared) || self.mode_changed || self.multi_tap.is_some()
    }
}

pub fn resolve_slot(action: &Action, device: Device, rebinds: Option<&BTreeMap<Device, Rebind>>) -> Slot {
    let default = action.defaults.get(&device);
    let default_mode = action.mode_for(device);
    let Some(rebind) = rebinds.and_then(|slots| slots.get(&device)) else {
        return Slot {
            device,
            input: default.cloned(),
            state: if default.is_some() { SlotState::Default } else { SlotState::None },
            activation_mode: default_mode.map(str::to_owned),
            mode_changed: false,
            multi_tap: None,
        };
    };
    let state = match (rebind.input.is_unbound(), default) {
        (true, None) => SlotState::None,
        (true, Some(_)) => SlotState::Cleared,
        (false, Some(default)) if *default == rebind.input => SlotState::Default,
        (false, _) => SlotState::Custom,
    };
    let mode = rebind.activation_mode.as_deref();
    Slot {
        device,
        input: (!rebind.input.is_unbound()).then(|| rebind.input.clone()),
        state,
        activation_mode: mode.or(default_mode).map(str::to_owned),
        mode_changed: mode.is_some() && mode != default_mode,
        multi_tap: rebind.multi_tap.filter(|_| !rebind.input.is_unbound()),
    }
}

/// The situations an action map is live in. Maps not listed are live on their
/// own; "global" ones everywhere.
fn contexts(map: &str) -> Option<&'static [&'static str]> {
    Some(match map {
        "seat_general" | "vehicle_mfd" | "lights_controller" | "vehicle_mobiglas" => &["ship", "ground"],
        "turret_movement" | "turret_advanced" => &["turret"],
        "vehicle_general" | "vehicle_driver" => &["ground"],
        "player" | "prone" | "incapacitated" => &["fps"],
        "tractor_beam" | "player_emotes" => &["fps", "eva"],
        "zero_gravity_eva" | "zero_gravity_traversal" => &["eva"],
        "default" | "ui_notification" | "player_choice" | "player_input_optical_tracking" | "stopwatch" => &["global"],
        "spaceship_general"
        | "spaceship_view"
        | "spaceship_movement"
        | "spaceship_quantum"
        | "spaceship_docking"
        | "spaceship_targeting"
        | "spaceship_targeting_advanced"
        | "spaceship_target_hailing"
        | "spaceship_radar"
        | "spaceship_scanning"
        | "spaceship_mining"
        | "spaceship_salvage"
        | "spaceship_weapons"
        | "spaceship_missiles"
        | "spaceship_defensive"
        | "spaceship_auto_weapons"
        | "spaceship_power"
        | "spaceship_hud" => &["ship"],
        _ => return None,
    })
}

/// A part of the game to look at on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scene {
    Flight,
    OnFoot,
    Eva,
}

impl Scene {
    /// Whether an action map is live in it.
    pub fn includes(self, map: &str) -> bool {
        let wanted: &[&str] = match self {
            Self::Flight => &["ship", "ground", "turret", "global"],
            Self::OnFoot => &["fps", "global"],
            Self::Eva => &["eva", "global"],
        };
        contexts(map).is_some_and(|live| live.iter().any(|c| wanted.contains(c)))
    }
}

/// Only one of a ship's operator modes is live at a time.
fn operator_mode(map: &str) -> Option<&'static str> {
    Some(match map {
        "spaceship_weapons" | "spaceship_auto_weapons" => "guns",
        "spaceship_missiles" => "missiles",
        "spaceship_mining" => "mining",
        "spaceship_salvage" => "salvage",
        "spaceship_scanning" => "scanning",
        "spaceship_quantum" => "quantum",
        _ => return None,
    })
}

/// Whether two action maps can be live at the same time.
pub fn contexts_overlap(a: &str, b: &str) -> bool {
    let (a_in, b_in) = (contexts(a), contexts(b));
    let global = |c: Option<&[&str]>| c == Some(&["global"]);
    if global(a_in) || global(b_in) {
        return true;
    }
    if let (Some(a), Some(b)) = (operator_mode(a), operator_mode(b))
        && a != b
    {
        return false;
    }
    match (a_in, b_in) {
        (Some(a), Some(b)) => a.iter().any(|c| b.contains(c)),
        _ => a == b,
    }
}

/// A short press and a long press (or double tap) on one input are a
/// deliberate combination, not a clash.
pub fn is_mode_pair(a: Option<&str>, b: Option<&str>) -> bool {
    let family = |mode: Option<&str>| {
        ["tap", "delayed_", "double_tap"].iter().position(|prefix| mode.is_some_and(|m| m.starts_with(prefix)))
    };
    matches!((family(a), family(b)), (Some(a), Some(b)) if a != b)
}

/// Another action on the same input in the same situation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// Its id.
    pub action: String,
    pub slot: Slot,
    /// The game tells them apart by timing.
    pub is_pair: bool,
}

/// Every binding in effect, by input.
#[derive(Debug, Clone, Default)]
pub struct BindingIndex {
    by_input: HashMap<Input, Vec<Bound>>,
}

#[derive(Debug, Clone)]
struct Bound {
    action: String,
    map: String,
    slot: Slot,
}

impl BindingIndex {
    pub fn new(profile: &DefaultProfile, rebinds: &Rebinds) -> Self {
        let mut by_input = HashMap::<Input, Vec<Bound>>::new();
        for action in profile.actions() {
            for device in Device::ALL {
                let slot = resolve_slot(action, device, rebinds.get(&action.id));
                let Some(input) = slot.input.clone() else { continue };
                let bound = Bound { action: action.id.clone(), map: action.map.clone(), slot };
                by_input.entry(input).or_default().push(bound);
            }
        }
        Self { by_input }
    }

    /// What else `input` triggers while `action` is live.
    pub fn relations(&self, action: &Action, input: &Input, mode: Option<&str>) -> Vec<Relation> {
        self.related(action, input, mode).map(|(bound, is_pair)| relation(bound, is_pair)).collect()
    }

    fn related<'a>(
        &'a self,
        action: &'a Action,
        input: &Input,
        mode: Option<&'a str>,
    ) -> impl Iterator<Item = (&'a Bound, bool)> {
        let bound = self.by_input.get(input).map_or(&[][..], Vec::as_slice);
        bound
            .iter()
            .filter(|b| b.action != action.id && contexts_overlap(&action.map, &b.map))
            .map(move |b| (b, is_mode_pair(mode, b.slot.activation_mode.as_deref())))
    }

    fn clashes<'a>(&'a self, action: &'a Action, slot: &'a Slot) -> impl Iterator<Item = &'a Bound> {
        let related = slot.input.iter().flat_map(|i| self.related(action, i, slot.activation_mode.as_deref()));
        // The game ships with many overlaps of its own: one side has to be
        // the player's.
        related
            .filter(|(b, pair)| !pair && (slot.state == SlotState::Custom || b.slot.state == SlotState::Custom))
            .map(|(b, _)| b)
    }

    /// Clashes worth telling the player about.
    pub fn conflicts(&self, action: &Action, slot: &Slot) -> Vec<Relation> {
        self.clashes(action, slot).map(|bound| relation(bound, false)).collect()
    }

    pub fn has_conflict(&self, action: &Action, rebinds: &Rebinds) -> bool {
        Device::ALL.into_iter().any(|device| {
            let slot = resolve_slot(action, device, rebinds.get(&action.id));
            self.clashes(action, &slot).next().is_some()
        })
    }
}

fn relation(bound: &Bound, is_pair: bool) -> Relation {
    Relation { action: bound.action.clone(), slot: bound.slot.clone(), is_pair }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::rebinds::ProfileDocument;
    use super::*;

    fn game() -> (DefaultProfile, Rebinds) {
        let profile = DefaultProfile::parse(include_str!("../../tests/fixtures/defaultProfile.xml")).unwrap();
        let document = ProfileDocument::parse(include_str!("../../tests/fixtures/actionmaps.xml")).unwrap();
        (profile, document.rebinds())
    }

    fn joystick(raw: &str) -> BTreeMap<Device, Rebind> {
        BTreeMap::from([(Device::Joystick, Rebind::new(Input::parse(raw).unwrap()))])
    }

    #[test]
    fn slot_states() {
        let (profile, rebinds) = game();
        let up = profile.action("spaceship_movement/v_strafe_up").unwrap();
        let slot = resolve_slot(up, Device::Joystick, rebinds.get(&up.id));
        assert_eq!(slot.state, SlotState::Custom);
        assert_eq!(slot.input.unwrap().to_string(), "js2_button5");
        assert!(slot.mode_changed);
        assert_eq!(resolve_slot(up, Device::Keyboard, rebinds.get(&up.id)).state, SlotState::Default);
        let cleared = resolve_slot(up, Device::Joystick, Some(&joystick("js1_ ")));
        assert_eq!((cleared.state, cleared.input), (SlotState::Cleared, None));
    }

    #[test]
    fn tap_and_long_press_are_a_pair() {
        let (profile, rebinds) = game();
        let index = BindingIndex::new(&profile, &rebinds);
        let lock = profile.action("spaceship_targeting/lock1").unwrap();
        let slot = resolve_slot(lock, Device::Joystick, rebinds.get(&lock.id));
        let relations = index.relations(lock, slot.input.as_ref().unwrap(), slot.activation_mode.as_deref());
        assert_eq!(relations.iter().map(|r| r.is_pair).collect::<Vec<_>>(), [true]);
        assert_eq!(index.conflicts(lock, &slot), []);
        // A double tap isn't a tap, though its name ends with it.
        assert!(is_mode_pair(Some("tap"), Some("double_tap")));
        assert!(!is_mode_pair(Some("tap"), Some("tap_quicker")));
        assert!(!is_mode_pair(Some("tap"), Some("press")));
    }

    #[test]
    fn a_custom_binding_clashes_in_its_own_situation_only() {
        let (profile, mut rebinds) = game();
        rebinds.insert("spaceship_targeting/lock1".into(), joystick("js1_button12"));
        rebinds.insert("player/jump".into(), joystick("js1_button12"));
        let index = BindingIndex::new(&profile, &rebinds);
        let lock = profile.action("spaceship_targeting/lock1").unwrap();
        let slot = resolve_slot(lock, Device::Joystick, rebinds.get(&lock.id));
        let conflicts: Vec<_> = index.conflicts(lock, &slot).into_iter().map(|c| c.action).collect();
        assert_eq!(conflicts, ["spaceship_movement/v_toggle_landing_system"]);
        assert!(index.has_conflict(lock, &rebinds));
    }

    #[test]
    fn overlaps_of_the_defaults_are_not_reported() {
        let (profile, rebinds) = game();
        let index = BindingIndex::new(&profile, &rebinds);
        let landing = profile.action("spaceship_movement/v_toggle_landing_system").unwrap();
        assert_eq!(index.conflicts(landing, &resolve_slot(landing, Device::Keyboard, None)), []);
    }

    #[test]
    fn scenes_show_what_is_live_in_them() {
        let live = |scene: Scene, map| scene.includes(map);
        assert!(live(Scene::Flight, "turret_movement") && !live(Scene::OnFoot, "turret_movement"));
        assert!(live(Scene::OnFoot, "tractor_beam") && live(Scene::Eva, "tractor_beam"));
        assert!(live(Scene::Eva, "default") && !live(Scene::Eva, "something_new"));
    }

    #[test]
    fn which_situations_overlap() {
        for (a, b, overlap) in [
            ("spaceship_weapons", "spaceship_mining", false),
            ("spaceship_salvage", "spaceship_scanning", false),
            ("spaceship_weapons", "spaceship_auto_weapons", true),
            ("spaceship_mining", "spaceship_movement", true),
            ("spaceship_mining", "player", false),
            ("spaceship_mining", "default", true),
            ("something_new", "something_new", true),
            ("something_new", "player", false),
        ] {
            assert_eq!(contexts_overlap(a, b), overlap, "{a} {b}");
            assert_eq!(contexts_overlap(b, a), overlap, "{b} {a}");
        }
    }
}
