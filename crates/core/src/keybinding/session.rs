//! An editing session: the working copy of the player's bindings, the sticks
//! behind the numbers, and what a save writes.

use super::game::{GameData, Put, Repository, SaveError};
use super::input::{Device, Input, ProductId, build_product, product_id, product_name};
use super::profile::Action;
use super::rebinds::{ProfileDocument, Rebind, Rebinds, Renumber, compose_renumber, swap_joysticks, swapped};
use super::resolver::{BindingIndex, Relation, Slot, resolve_slot};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// A page of the game's options: `航行` and its action maps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub label: String,
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// `category/group`.
    pub id: String,
    pub label: String,
    /// Action ids.
    pub actions: Vec<String>,
}

/// What the tree has selected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    All,
    Category(String),
    Group(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Searches everywhere, whatever the scope.
    pub query: String,
    pub only_modified: bool,
    pub only_conflicts: bool,
    pub joystick: Option<u32>,
}

/// A stick or pad the system reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedDevice {
    pub id: String,
    pub name: String,
    pub product: ProductId,
    pub is_xinput: bool,
}

/// A joystick number and the stick behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Joystick {
    pub product: Option<ProductId>,
    pub name: String,
    /// The player's own name for it.
    pub alias: String,
    /// The connected device.
    pub device: Option<String>,
    /// Recorded in the profile; otherwise the number is a guess.
    pub recorded: bool,
}

/// One slot an import changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub action: String,
    pub before: Slot,
    pub after: Slot,
}

/// The player's names for sticks, by device and by model.
pub type Aliases = BTreeMap<String, String>;

pub struct Session {
    repository: Repository,
    data: GameData,
    categories: Vec<Category>,
    /// Ids of every action in the tree.
    listed: BTreeSet<String>,
    rebinds: Rebinds,
    saved: Rebinds,
    index: BindingIndex,
    /// What a save is written on top of: the file as read, or a backup.
    base: ProfileDocument,
    /// `base` came from a backup, so there is something to save.
    restored: bool,
    /// actionmaps.xml as last read or written here.
    disk: Option<String>,
    joysticks: BTreeMap<u32, Joystick>,
    renumber: Renumber,
    gamepad: Option<String>,
}

impl Session {
    pub fn load(repository: Repository, unpacking: impl FnOnce()) -> Result<Self> {
        let data = repository.load(unpacking)?;
        Self::with_data(repository, data)
    }

    pub fn with_data(repository: Repository, data: GameData) -> Result<Self> {
        let disk = repository.action_maps_text()?;
        let base = read_or_empty(disk.as_deref())?;
        let categories = catalog(&data);
        let listed = categories.iter().flat_map(|c| &c.groups).flat_map(|g| g.actions.iter().cloned()).collect();
        let rebinds = base.rebinds();
        Ok(Self {
            index: BindingIndex::new(&data.profile, &rebinds),
            saved: rebinds.clone(),
            repository,
            data,
            categories,
            listed,
            rebinds,
            base,
            restored: false,
            disk,
            joysticks: BTreeMap::new(),
            renumber: Renumber::new(),
            gamepad: None,
        })
    }

    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    pub fn data(&self) -> &GameData {
        &self.data
    }

    pub fn categories(&self) -> &[Category] {
        &self.categories
    }

    pub fn action(&self, id: &str) -> Option<&Action> {
        self.data.profile.action(id)
    }

    /// The game hides some actions; those can still clash with others.
    pub fn is_listed(&self, id: &str) -> bool {
        self.listed.contains(id)
    }

    pub fn label(&self, action: &Action) -> String {
        self.data.text(&action.label).unwrap_or_else(|| action.name.clone())
    }

    /// The name of the action's map.
    pub fn group_label(&self, action: &Action) -> String {
        let map = self.data.profile.map(&action.map);
        map.and_then(|m| self.data.text(&m.label)).unwrap_or_else(|| action.map.clone())
    }

    pub fn slot(&self, action: &Action, device: Device) -> Slot {
        resolve_slot(action, device, self.rebinds.get(&action.id))
    }

    pub fn is_modified(&self, action: &Action) -> bool {
        Device::ALL.into_iter().any(|d| self.slot(action, d).is_modified())
    }

    pub fn has_conflict(&self, action: &Action) -> bool {
        self.index.has_conflict(action, &self.rebinds)
    }

    pub fn conflicts(&self, action: &Action, device: Device) -> Vec<Relation> {
        self.index.conflicts(action, &self.slot(action, device))
    }

    /// Everything else its input triggers, pairs included.
    pub fn relations(&self, action: &Action, device: Device) -> Vec<Relation> {
        let slot = self.slot(action, device);
        slot.input.map_or_else(Vec::new, |i| self.index.relations(action, &i, slot.activation_mode.as_deref()))
    }

    /// The clashes `input` would make on `action`.
    pub fn conflicts_if_bound(&self, action: &Action, input: &Input) -> Vec<Relation> {
        let mode = self.slot(action, input.device).activation_mode;
        let mut relations = self.index.relations(action, input, mode.as_deref());
        relations.retain(|r| !r.is_pair);
        relations
    }

    fn listed_actions(&self) -> impl Iterator<Item = &Action> {
        let ids = self.categories.iter().flat_map(|c| &c.groups).flat_map(|g| &g.actions);
        ids.filter_map(|id| self.action(id))
    }

    /// Slots that differ from the game's.
    pub fn modified_count(&self) -> usize {
        let slots = self.listed_actions().flat_map(|a| Device::ALL.map(|d| self.slot(a, d).is_modified()));
        slots.filter(|modified| *modified).count()
    }

    /// Actions with a clash.
    pub fn conflict_count(&self) -> usize {
        self.listed_actions().filter(|a| self.has_conflict(a)).count()
    }

    /// The actions to list. `shown` is how an input is displayed: searching
    /// finds that text as well as the game's token.
    pub fn visible(&self, scope: &Scope, filter: &Filter, shown: impl Fn(&Input) -> String) -> Vec<&Action> {
        let query = filter.query.trim().to_lowercase();
        let in_scope = |category: &Category, group: &Group| {
            !query.is_empty()
                || match scope {
                    Scope::All => true,
                    Scope::Category(label) => category.label == *label,
                    Scope::Group(id) => group.id == *id,
                }
        };
        let matches = |action: &Action| {
            if filter.only_modified && !self.is_modified(action) || filter.only_conflicts && !self.has_conflict(action)
            {
                return false;
            }
            let on = |number| self.slot(action, Device::Joystick).input.is_some_and(|i| i.instance == number);
            if filter.joystick.is_some_and(|number| !on(number)) {
                return false;
            }
            let found = |text: &str| text.to_lowercase().contains(&query);
            query.is_empty()
                || found(&self.label(action))
                || found(&action.name)
                || Device::ALL
                    .iter()
                    .filter_map(|d| self.slot(action, *d).input)
                    .any(|i| found(&i.to_string()) || found(&shown(&i)))
        };
        let groups = self.categories.iter().flat_map(|c| c.groups.iter().map(move |g| (c, g)));
        groups
            .filter(|(c, g)| in_scope(c, g))
            .flat_map(|(_, g)| &g.actions)
            .filter_map(|id| self.action(id))
            .filter(|action| matches(action))
            .collect()
    }

    // --------------------------------------------------------------- editing

    pub fn rebinds(&self) -> &Rebinds {
        &self.rebinds
    }

    /// Replaces the working copy, e.g. with one from before a cancelled edit.
    pub fn set_rebinds(&mut self, rebinds: Rebinds) {
        self.rebinds = rebinds;
        self.index = BindingIndex::new(&self.data.profile, &self.rebinds);
    }

    fn edit(&mut self, change: impl FnOnce(&GameData, &mut Rebinds)) {
        let mut rebinds = std::mem::take(&mut self.rebinds);
        change(&self.data, &mut rebinds);
        self.set_rebinds(rebinds);
    }

    /// Binds `input`; with `replace` the clashing actions lose it.
    pub fn bind(&mut self, id: &str, input: Input, replace: bool) {
        let Some(action) = self.action(id) else { return };
        let losers = if replace { self.conflicts_if_bound(action, &input) } else { Vec::new() };
        self.edit(|data, rebinds| {
            let slots = rebinds.entry(id.to_owned()).or_default();
            // How it is pressed stays as it was.
            let old = slots.remove(&input.device);
            let (activation_mode, multi_tap) = old.map_or((None, None), |r| (r.activation_mode, r.multi_tap));
            slots.insert(input.device, Rebind { input, activation_mode, multi_tap });
            normalize(data, rebinds, id);
            for loser in losers {
                clear_slot(data, rebinds, &loser.action, loser.slot.device);
            }
        });
    }

    pub fn clear(&mut self, id: &str, device: Device) {
        self.edit(|data, rebinds| clear_slot(data, rebinds, id, device));
    }

    /// Back to the default, on one device or on all.
    pub fn reset(&mut self, id: &str, device: Option<Device>) {
        self.edit(|_, rebinds| {
            let Some(slots) = rebinds.get_mut(id) else { return };
            slots.retain(|d, _| device.is_some_and(|only| *d != only));
            if slots.is_empty() {
                rebinds.remove(id);
            }
        });
    }

    pub fn reset_all(&mut self) {
        self.set_rebinds(Rebinds::new());
    }

    /// `None` is the action's own mode.
    pub fn set_activation_mode(&mut self, id: &str, device: Device, mode: Option<String>) {
        self.edit(|data, rebinds| {
            let default = data.profile.action(id).and_then(|a| a.defaults.get(&device));
            let current = rebinds.get(id).and_then(|slots| slots.get(&device)).map(|r| &r.input);
            let Some(input) = current.or(default).cloned() else { return };
            let rebind = Rebind { activation_mode: mode, ..Rebind::new(input) };
            rebinds.entry(id.to_owned()).or_default().insert(device, rebind);
            normalize(data, rebinds, id);
        });
    }

    /// The working copy after an import: all of `incoming`, or over what is
    /// there. Actions this game doesn't have are left out.
    fn imported(&self, incoming: &Rebinds, merge: bool) -> Rebinds {
        let mut result = if merge { self.rebinds.clone() } else { Rebinds::new() };
        for (id, slots) in incoming.iter().filter(|(id, _)| self.action(id).is_some()) {
            result.entry(id.clone()).or_default().extend(slots.clone());
            normalize(&self.data, &mut result, id);
        }
        result
    }

    pub fn preview_import(&self, incoming: &Rebinds, merge: bool) -> Vec<Change> {
        let after = self.imported(incoming, merge);
        let slots = self.listed_actions().flat_map(|a| a.devices.iter().map(move |d| (a, *d)));
        slots
            .filter_map(|(action, device)| {
                let before = self.slot(action, device);
                let after = resolve_slot(action, device, after.get(&action.id));
                let changed = before.multi_tap != after.multi_tap
                    || before.input != after.input
                    || before.activation_mode != after.activation_mode;
                changed.then(|| Change { action: action.id.clone(), before, after })
            })
            .collect()
    }

    pub fn import(&mut self, incoming: &Rebinds, merge: bool) {
        self.set_rebinds(self.imported(incoming, merge));
    }

    /// Brings back a whole backup: bindings, stick numbers, axis settings.
    /// On disk with the next save.
    pub fn restore(&mut self, backup: ProfileDocument) {
        self.import(&backup.rebinds(), false);
        self.base = backup;
        self.restored = true;
        self.renumber.clear();
        self.joysticks.clear();
    }

    pub fn is_dirty(&self) -> bool {
        self.rebinds != self.saved || !self.renumber.is_empty() || self.restored
    }

    /// Back to what is on disk as last read. Call
    /// [`refresh_joysticks`](Self::refresh_joysticks) after it.
    pub fn discard(&mut self) -> Result<()> {
        self.base = read_or_empty(self.disk.as_deref())?;
        self.restored = false;
        self.renumber.clear();
        // Sticks not in the profile keep their number across refreshes: it
        // may come from the swap that is discarded.
        self.joysticks.clear();
        self.set_rebinds(self.saved.clone());
        Ok(())
    }

    // ------------------------------------------------------------- joysticks

    pub fn joysticks(&self) -> &BTreeMap<u32, Joystick> {
        &self.joysticks
    }

    /// The connected pad.
    pub fn gamepad(&self) -> Option<&str> {
        self.gamepad.as_deref()
    }

    /// Matches numbers with sticks: first those the profile records, then the
    /// other connected ones on free numbers.
    pub fn refresh_joysticks(&mut self, connected: &[ConnectedDevice], aliases: &Aliases) {
        self.gamepad = connected.iter().find(|d| d.is_xinput).map(|d| d.name.clone());
        let mut free: Vec<&ConnectedDevice> = connected.iter().filter(|d| !d.is_xinput).collect();
        let mut found = BTreeMap::<u32, Joystick>::new();
        for option in self.base.options().into_iter().filter(|o| o.device == Device::Joystick) {
            let Some(text) = &option.product else { continue };
            let Some(product) = product_id(text) else { continue };
            let device = free.iter().position(|d| d.product == product).map(|at| free.remove(at));
            let number = self.renumber.get(&option.instance).copied().unwrap_or(option.instance);
            let stick = Joystick {
                product: Some(product),
                name: device.map_or_else(|| product_name(text).to_owned(), |d| d.name.clone()),
                device: device.map(|d| d.id.clone()),
                recorded: true,
                ..Joystick::default()
            };
            found.insert(number, stick);
        }
        let guess = |device: &ConnectedDevice| Joystick {
            product: Some(device.product),
            name: device.name.clone(),
            device: Some(device.id.clone()),
            ..Joystick::default()
        };
        free.retain(|device| {
            let same = |j: &Joystick| !j.recorded && j.device.as_ref() == Some(&device.id);
            let known = self.joysticks.iter().find(|(_, j)| same(j)).map(|(number, _)| *number);
            let Some(number) = known.filter(|number| !found.contains_key(number)) else { return true };
            found.insert(number, guess(device));
            false
        });
        for device in free {
            let number = (1..).find(|n| !found.contains_key(n)).unwrap_or(1);
            found.insert(number, guess(device));
        }
        // Numbers that are bound but have no stick get a row as well.
        for input in self.rebinds.values().filter_map(|s| s.get(&Device::Joystick)).map(|r| &r.input) {
            if !input.is_unbound() {
                found.entry(input.instance).or_default();
            }
        }
        for (number, stick) in &mut found {
            let keys = alias_keys(*number, stick);
            stick.alias = keys.iter().find_map(|key| aliases.get(key)).cloned().unwrap_or_default();
        }
        self.joysticks = found;
    }

    /// The number of a stick that was just moved; an unknown one gets the next
    /// free number.
    pub fn joystick_number(&mut self, device: &ConnectedDevice) -> u32 {
        let by_id = |j: &Joystick| j.device.as_ref() == Some(&device.id);
        let by_model = |j: &Joystick| j.device.is_none() && j.product == Some(device.product);
        let sticks = &self.joysticks;
        let known = sticks.iter().find(|(_, j)| by_id(j)).or_else(|| sticks.iter().find(|(_, j)| by_model(j)));
        if let Some((number, _)) = known {
            return *number;
        }
        let taken = |n: &u32| sticks.get(n).is_some_and(|j| j.product.is_some());
        let number = (1..).find(|n| !taken(n)).unwrap_or(1);
        let stick = Joystick {
            product: Some(device.product),
            name: device.name.clone(),
            device: Some(device.id.clone()),
            ..Joystick::default()
        };
        self.joysticks.insert(number, stick);
        number
    }

    /// Exchanges two numbers in the bindings, the table and, on save, the
    /// profile's `<options>`.
    pub fn swap_joysticks(&mut self, a: u32, b: u32) {
        if a == b {
            return;
        }
        self.renumber = compose_renumber(&self.renumber, a, b);
        let sticks = std::mem::take(&mut self.joysticks);
        self.joysticks = sticks.into_iter().map(|(n, stick)| (swapped(n, a, b), stick)).collect();
        self.edit(|_, rebinds| swap_joysticks(rebinds, a, b));
    }

    /// Names a stick; the caller keeps `aliases`.
    pub fn set_alias(&mut self, number: u32, alias: &str, aliases: &mut Aliases) {
        let Some(stick) = self.joysticks.get_mut(&number) else { return };
        stick.alias = alias.trim().to_owned();
        // By device, as two sticks can be the same model, and by model, so the
        // name survives another USB port.
        for key in alias_keys(number, stick) {
            aliases.insert(key, stick.alias.clone());
        }
    }

    // ---------------------------------------------------------------- saving

    fn map_order(&self) -> Vec<&str> {
        self.data.profile.maps.iter().map(|m| m.name.as_str()).collect()
    }

    fn document(&self) -> ProfileDocument {
        let mut document = self.base.clone();
        document.set_rebinds(&self.rebinds, &self.map_order());
        let product = |(number, stick): (&u32, &Joystick)| Some((*number, build_product(&stick.name, stick.product?)));
        document.set_joysticks(&self.joysticks.iter().filter_map(product).collect(), &self.renumber);
        document
    }

    /// Writes a layout for the game's "load profile" into each channel.
    pub fn export_layout(&self, name: &str, channels: &[String], put: Put) -> Result<Vec<PathBuf>, SaveError> {
        let xml = self.document().to_layout(name, &self.rebinds, &self.map_order())?;
        channels.iter().map(|c| self.repository.sibling(c).write_layout(name, &xml, put)).collect()
    }

    /// The layouts an export would overwrite.
    pub fn existing_layouts(&self, name: &str, channels: &[String]) -> Vec<PathBuf> {
        let files = channels.iter().map(|c| self.repository.sibling(c).layout_file(name));
        files.filter(|file| file.exists()).collect()
    }

    /// The game changed the live profile since it was read: saving would undo
    /// that.
    pub fn changed_on_disk(&self) -> Result<bool> {
        Ok(self.repository.action_maps_text()? != self.disk)
    }

    /// Writes the live profile of each channel (with the game closed), each
    /// backed up first. Returns the backups by channel.
    pub fn save(&mut self, channels: &[String], put: Put) -> Result<BTreeMap<String, Option<PathBuf>>, SaveError> {
        let document = self.document();
        let own = self.repository.channel();
        let mut backups = BTreeMap::new();
        // This channel first and noted right away: a failing sibling must not
        // make it look unsaved.
        if channels.contains(&own) {
            backups.insert(own.clone(), self.repository.write_action_maps(&document, put)?);
            self.disk = self.repository.action_maps_text()?;
            self.base = document.clone();
            self.saved = self.rebinds.clone();
            self.restored = false;
            self.renumber.clear();
        }
        for channel in channels.iter().filter(|c| **c != own) {
            backups.insert(channel.clone(), self.repository.sibling(channel).write_action_maps(&document, put)?);
        }
        Ok(backups)
    }
}

fn read_or_empty(text: Option<&str>) -> Result<ProfileDocument> {
    text.map_or_else(|| Ok(ProfileDocument::empty()), ProfileDocument::parse)
}

fn alias_keys(number: u32, stick: &Joystick) -> Vec<String> {
    // The same keys as the old app's.
    let device = stick.device.as_ref().map(|id| format!("dev:{id}"));
    let model = stick.product.map_or_else(|| format!("js{number}"), |p| format!("{}_{}", p.vendor, p.product));
    device.into_iter().chain([model]).collect()
}

/// Drops overrides that say what the default says, so they don't count as
/// changes.
fn normalize(data: &GameData, rebinds: &mut Rebinds, id: &str) {
    let (Some(action), Some(slots)) = (data.profile.action(id), rebinds.get_mut(id)) else { return };
    slots.retain(|device, rebind| {
        let default = action.defaults.get(device);
        let same_input = if rebind.input.is_unbound() { default.is_none() } else { default == Some(&rebind.input) };
        let mode = rebind.activation_mode.as_deref();
        !(same_input && rebind.multi_tap.is_none() && (mode.is_none() || mode == action.mode_for(*device)))
    });
    if slots.is_empty() {
        rebinds.remove(id);
    }
}

fn clear_slot(data: &GameData, rebinds: &mut Rebinds, id: &str, device: Device) {
    let Some(action) = data.profile.action(id) else { return };
    let slots = rebinds.entry(id.to_owned()).or_default();
    let old = slots.remove(&device);
    if let Some(default) = action.defaults.get(&device) {
        let input = Input::unbound(device, default.instance);
        let (activation_mode, multi_tap) = old.map_or((None, None), |r| (r.activation_mode, r.multi_tap));
        slots.insert(device, Rebind { input, activation_mode, multi_tap });
    }
    normalize(data, rebinds, id);
}

fn catalog(data: &GameData) -> Vec<Category> {
    let mut categories: Vec<Category> = Vec::new();
    for map in &data.profile.maps {
        let Some(label) = data.text(&map.label) else { continue };
        let shown = |a: &&Action| !a.label.trim_matches('@').is_empty() && !a.devices.is_empty();
        let actions: Vec<String> = map.actions.iter().filter(shown).map(|a| a.id.clone()).collect();
        if actions.is_empty() {
            continue;
        }
        let prefix = || label.split_once(" - ").map_or(label.as_str(), |(head, _)| head).to_owned();
        let name = data.text(&map.category).unwrap_or_else(prefix);
        let at = categories.iter().position(|c| c.label == name).unwrap_or_else(|| {
            categories.push(Category { label: name.clone(), groups: Vec::new() });
            categories.len() - 1
        });
        let id = format!("{name}/{label}");
        let groups = &mut categories[at].groups;
        match groups.iter_mut().find(|g| g.id == id) {
            Some(group) => group.actions.extend(actions),
            None => groups.push(Group { id, label, actions }),
        }
    }
    categories
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::game::tests::fake_game;
    use super::*;
    use crate::files::write_all;

    const UP: &str = "spaceship_movement/v_strafe_up";
    const LANDING: &str = "spaceship_movement/v_toggle_landing_system";
    const LOCK: &str = "spaceship_targeting/lock1";

    fn session() -> (tempfile::TempDir, Session) {
        let (dir, repository) = fake_game();
        let mut session = Session::load(repository, || panic!("cached")).unwrap();
        session.refresh_joysticks(&devices(), &Aliases::new());
        (dir, session)
    }

    fn device(id: &str, name: &str, vendor: u16, product: u16) -> ConnectedDevice {
        let product = ProductId { vendor, product };
        ConnectedDevice { id: id.into(), name: name.into(), product, is_xinput: id == "xinput0" }
    }

    fn devices() -> Vec<ConnectedDevice> {
        vec![
            device("dev-l", "VKB-Sim Gladiator NXT L", 0x231D, 0x0201),
            device("dev-r", "VKB-Sim Gladiator NXT R", 0x231D, 0x0200),
            device("dev-p", "T-Rudder", 0x044F, 0xB679),
            device("xinput0", "Xbox Controller 1", 0, 0),
        ]
    }

    fn input(raw: &str) -> Input {
        Input::parse(raw).unwrap()
    }

    fn bound(session: &Session, id: &str, device: Device) -> Option<String> {
        session.slot(session.action(id).unwrap(), device).input.map(|i| i.to_string())
    }

    #[test]
    fn the_catalog_follows_the_games_options() {
        let (_dir, session) = session();
        let tree: Vec<(&str, Vec<&str>)> = session
            .categories()
            .iter()
            .map(|c| (c.label.as_str(), c.groups.iter().map(|g| g.id.as_str()).collect()))
            .collect();
        let expected = [
            // The map's own category, whatever the group is called.
            ("Flight", vec!["Flight/Flight - Movement", "Flight/Vehicles - Targeting"]),
            // No text for its category: the part before the dash.
            ("On Foot", vec!["On Foot/On Foot - General"]),
        ];
        assert_eq!(tree, expected);
        assert!(session.is_listed(UP));
        // A map without a name is hidden.
        assert!(!session.is_listed("seat_general/v_emergency_exit"));
        let hidden = session.action("seat_general/v_operator_mode_cycle_forward").unwrap();
        assert_eq!(
            (session.label(hidden), session.group_label(hidden)),
            ("Next Operator Mode".into(), "seat_general".into())
        );
    }

    #[test]
    fn a_long_press_shares_a_key_with_a_tap_only() {
        let (_dir, mut session) = session();
        let key = || input("kb1_backspace");
        let clashes = |session: &Session, id: &str| -> Vec<String> {
            let conflicts = session.conflicts(session.action(id).unwrap(), Device::Keyboard);
            conflicts.into_iter().map(|c| c.action).collect()
        };
        // On foot, the ship's self destruct isn't live.
        session.bind("player/jump", key(), false);
        assert!(clashes(&session, "player/jump").is_empty());
        // Landing is a tap, self destruct a long press.
        session.bind(LANDING, key(), false);
        assert!(clashes(&session, LANDING).is_empty());
        let relations = session.relations(session.action(LANDING).unwrap(), Device::Keyboard);
        assert_eq!(relations.iter().map(|r| r.is_pair).collect::<Vec<_>>(), [true]);
        session.bind(UP, key(), false);
        assert_eq!(clashes(&session, UP), [LANDING, "spaceship_movement/v_self_destruct"]);
    }

    #[test]
    fn a_mode_on_a_default_binding_is_stored_with_its_input() {
        let (_dir, mut session) = session();
        let exit = "seat_general/v_emergency_exit";
        session.set_activation_mode(exit, Device::Keyboard, Some("double_tap".into()));
        let rebind = &session.rebinds()[exit][&Device::Keyboard];
        assert_eq!(rebind.input.to_string(), "kb1_lshift+u");
        assert_eq!(rebind.activation_mode.as_deref(), Some("double_tap"));
        assert!(session.is_modified(session.action(exit).unwrap()));
        session.set_activation_mode(exit, Device::Keyboard, None);
        assert!(!session.rebinds().contains_key(exit));
    }

    /// Written by the game or by hand: pressing twice is a change of its own.
    #[test]
    fn taps_are_kept_and_shown() {
        let (_dir, mut session) = session();
        session.reset(LANDING, None);
        let usual = session.action(LANDING).unwrap().defaults[&Device::Keyboard].clone();
        let twice = Rebind { multi_tap: Some(2), ..Rebind::new(usual.clone()) };
        let incoming = Rebinds::from([(LANDING.to_owned(), BTreeMap::from([(Device::Keyboard, twice)]))]);
        let changes = session.preview_import(&incoming, true);
        assert!(changes.iter().any(|change| change.action == LANDING));
        session.import(&incoming, true);
        session.bind(LANDING, input("kb1_k"), false);
        session.bind(LANDING, usual, false);
        assert_eq!(session.rebinds()[LANDING][&Device::Keyboard].multi_tap, Some(2));
        session.clear(LANDING, Device::Keyboard);
        assert_eq!(session.rebinds()[LANDING][&Device::Keyboard].multi_tap, Some(2));
        session.reset(LANDING, None);
        assert!(!session.rebinds().contains_key(LANDING));
    }

    #[test]
    fn swapped_guesses_last_until_discarded() {
        let (_dir, mut session) = session();
        let mut connected = devices();
        connected.push(device("dev-t", "Throttle", 0x044F, 0x0404));
        let names = |session: &Session| [3, 4].map(|n| session.joysticks()[&n].name.clone());
        session.refresh_joysticks(&connected, &Aliases::new());
        assert_eq!(names(&session), ["T-Rudder", "Throttle"]);
        session.swap_joysticks(3, 4);
        session.refresh_joysticks(&connected, &Aliases::new());
        assert_eq!(names(&session), ["Throttle", "T-Rudder"]);
        session.discard().unwrap();
        session.refresh_joysticks(&connected, &Aliases::new());
        assert_eq!(names(&session), ["T-Rudder", "Throttle"]);
        assert!(!session.is_dirty());
    }

    #[test]
    fn exporting_leaves_the_live_profile_alone() {
        let (_dir, mut session) = session();
        let here = ["LIVE".to_owned()];
        let before = session.repository().action_maps_text().unwrap();
        session.bind(LOCK, input("kb1_lalt+f"), false);
        assert!(session.existing_layouts("mine", &here).is_empty());
        let files = session.export_layout("mine", &here, &write_all).unwrap();
        assert_eq!(session.existing_layouts("mine", &here), files);
        let layout = Repository::read_document(&files[0]).unwrap();
        assert!(layout.is_layout());
        assert_eq!(layout.attribute("profileName"), Some("mine"));
        assert_eq!(layout.rebinds()[LOCK][&Device::Keyboard].input.to_string(), "kb1_lalt+f");
        assert!(std::fs::read_to_string(&files[0]).unwrap().contains(r#"<joystick instance="2""#));
        assert_eq!(session.repository().action_maps_text().unwrap(), before);
        assert!(session.is_dirty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_of_the_administrators_is_told_apart() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, mut session) = session();
        let live = vec![session.repository().channel()];
        session.save(&live, &write_all).unwrap();
        session.bind(UP, input("kb1_f9"), false);
        let folder = session.repository().backup_dir();
        let allow = |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode)).unwrap();
        allow(0o555);
        // Root may write anyway.
        let locked = std::fs::write(folder.join("probe"), "").is_err();
        let result = if locked {
            session.save(&live, &write_all)
        } else {
            Err(SaveError::AccessDenied(anyhow::anyhow!("root")))
        };
        allow(0o755);
        assert!(matches!(result, Err(SaveError::AccessDenied(_))), "{result:?}");
        assert!(session.is_dirty());
        session.save(&live, &write_all).unwrap();
        assert!(!session.is_dirty());
    }

    #[test]
    fn other_channels_get_the_same_profile() {
        let (dir, mut session) = session();
        std::fs::create_dir_all(dir.path().join("PTU/user")).unwrap();
        let both = ["LIVE".to_owned(), "PTU".to_owned()];
        session.bind("player/jump", input("kb1_lalt+j"), false);
        let backups = session.save(&both, &write_all).unwrap();
        // PTU had nothing to back up.
        assert!(backups["LIVE"].is_some() && backups["PTU"].is_none());
        let there = session.repository().sibling("PTU").action_maps_file();
        assert_eq!(Repository::read_document(&there).unwrap().rebinds(), *session.rebinds());

        // A folder in the file's place: that channel fails, this one is saved.
        std::fs::remove_file(&there).unwrap();
        std::fs::create_dir(&there).unwrap();
        session.reset_all();
        assert!(session.save(&both, &write_all).is_err());
        assert!(!session.is_dirty() && !session.changed_on_disk().unwrap());
    }

    #[test]
    fn recorded_sticks_keep_their_numbers_and_others_follow() {
        let (_dir, session) = session();
        let names: Vec<_> = session.joysticks().iter().map(|(n, j)| (*n, j.name.as_str(), j.recorded)).collect();
        let expected =
            [(1, "VKB-Sim Gladiator NXT R", true), (2, "VKB-Sim Gladiator NXT L", true), (3, "T-Rudder", false)];
        assert_eq!(names, expected);
        assert_eq!(session.gamepad(), Some("Xbox Controller 1"));
    }

    #[test]
    fn binding_and_taking_it_from_others() {
        let (_dir, mut session) = session();
        assert!(!session.is_dirty());
        session.bind(LOCK, input("js1_button12"), false);
        assert_eq!(session.conflict_count(), 2);
        session.bind(LOCK, input("js1_button12"), true);
        assert_eq!(bound(&session, LANDING, Device::Joystick), None);
        assert_eq!(session.conflict_count(), 0);
        assert!(session.is_dirty());
        // Binding the default again is no change.
        session.bind(LANDING, input("js1_button12"), false);
        assert!(!session.rebinds().contains_key(LANDING));
        session.discard().unwrap();
        assert!(!session.is_dirty());
        assert_eq!(bound(&session, LOCK, Device::Joystick).as_deref(), Some("js1_hat1_left"));
    }

    #[test]
    fn clearing_and_resetting() {
        let (_dir, mut session) = session();
        session.clear(UP, Device::Keyboard);
        assert_eq!(bound(&session, UP, Device::Keyboard), None);
        session.reset(UP, Some(Device::Keyboard));
        assert_eq!(bound(&session, UP, Device::Keyboard).as_deref(), Some("kb1_space"));
        assert_eq!(bound(&session, UP, Device::Joystick).as_deref(), Some("js2_button5"));
        session.reset(UP, None);
        assert_eq!(bound(&session, UP, Device::Joystick).as_deref(), Some("js1_button9"));
        session.set_activation_mode(UP, Device::Keyboard, Some("double_tap".into()));
        assert!(session.slot(session.action(UP).unwrap(), Device::Keyboard).mode_changed);
        session.set_activation_mode(UP, Device::Keyboard, None);
        assert!(!session.rebinds().contains_key(UP));
    }

    #[test]
    fn searching() {
        let (_dir, session) = session();
        let ids = |scope: Scope, filter: Filter| -> Vec<String> {
            let shown = |i: &Input| format!("«{}»", i.key());
            session.visible(&scope, &filter, shown).into_iter().map(|a| a.id.clone()).collect()
        };
        let query = |query: &str| Filter { query: query.into(), ..Filter::default() };
        assert_eq!(ids(Scope::All, query("向上")), [UP]);
        assert_eq!(ids(Scope::Group("none".into()), query("«BUTTON5»")), [UP]);
        assert_eq!(ids(Scope::Group("none".into()), Filter::default()), [""; 0]);
        let on_two = Filter { joystick: Some(2), ..Filter::default() };
        assert_eq!(ids(Scope::Category("Flight".into()), on_two), [UP]);
        assert!(ids(Scope::All, Filter { only_modified: true, ..Filter::default() }).contains(&UP.to_owned()));
    }

    #[test]
    fn a_swap_reaches_the_file_once() {
        let (_dir, mut session) = session();
        session.swap_joysticks(1, 2);
        session.refresh_joysticks(&devices(), &Aliases::new());
        assert_eq!(session.joysticks()[&1].name, "VKB-Sim Gladiator NXT L");
        assert_eq!(bound(&session, UP, Device::Joystick).as_deref(), Some("js1_button5"));
        session.save(&["LIVE".into()], &write_all).unwrap();
        assert!(!session.is_dirty());

        let fresh = Session::load(session.repository().clone(), || {}).unwrap();
        // The left stick's inversion went with it.
        let file = std::fs::read_to_string(session.repository().action_maps_file()).unwrap();
        let (first_stick, rest) = file.split_once("NXT L").unwrap();
        assert!(first_stick.contains(r#"instance="1""#) || rest.trim_start().contains(r#"instance="1""#));
        assert!(rest.split("</options>").next().unwrap().contains("flight_move_strafe_longitudinal"));
        let options = fresh.base.options();
        let first = options.iter().find(|o| o.device == Device::Joystick && o.instance == 1).unwrap();
        assert!(first.product.as_ref().unwrap().contains("NXT L"));
        assert_eq!(fresh.rebinds(), session.rebinds());
        // And back again.
        session.swap_joysticks(1, 2);
        assert!(session.is_dirty());
        session.swap_joysticks(1, 2);
        assert!(!session.is_dirty());
    }

    #[test]
    fn saving_notices_the_game_was_there_first() {
        let (_dir, mut session) = session();
        assert!(!session.changed_on_disk().unwrap());
        std::fs::write(session.repository().action_maps_file(), "<ActionMaps/>").unwrap();
        assert!(session.changed_on_disk().unwrap());
        session.save(&["LIVE".into()], &write_all).unwrap();
        assert!(!session.changed_on_disk().unwrap());
    }

    #[test]
    fn importing_shows_what_changes_first() {
        let (_dir, mut session) = session();
        let slot = BTreeMap::from([(Device::Keyboard, Rebind::new(input("kb1_k")))]);
        let incoming = Rebinds::from([(LANDING.to_owned(), slot.clone()), ("gone/with_this_version".into(), slot)]);
        let merged = session.preview_import(&incoming, true);
        assert_eq!(merged.iter().map(|c| c.action.as_str()).collect::<Vec<_>>(), [LANDING]);
        // All three overrides go as well.
        let replaced: BTreeSet<_> = session.preview_import(&incoming, false).into_iter().map(|c| c.action).collect();
        assert_eq!(replaced, [LANDING, LOCK, "spaceship_targeting/pin1_hold", UP].map(str::to_owned).into());
        session.import(&incoming, true);
        assert_eq!(bound(&session, LANDING, Device::Keyboard).as_deref(), Some("kb1_k"));
        assert!(!session.rebinds().contains_key("gone/with_this_version"));
    }

    #[test]
    fn restoring_a_backup_is_something_to_save() {
        let (_dir, mut session) = session();
        session.swap_joysticks(1, 2);
        let backup = session.save(&["LIVE".into()], &write_all).unwrap()["LIVE"].clone().unwrap();
        let backup = Repository::read_document(&backup).unwrap();
        session.restore(backup.clone());
        assert!(session.is_dirty());
        assert_eq!(bound(&session, UP, Device::Joystick).as_deref(), Some("js2_button5"));
        session.discard().unwrap();
        assert!(!session.is_dirty());
        assert_eq!(bound(&session, UP, Device::Joystick).as_deref(), Some("js1_button5"));

        // The numbers come back too, not just the bindings.
        session.restore(backup);
        session.refresh_joysticks(&devices(), &Aliases::new());
        assert_eq!(session.joysticks()[&1].name, "VKB-Sim Gladiator NXT R");
        session.save(&["LIVE".into()], &write_all).unwrap();
        let written = Repository::read_document(&session.repository().action_maps_file()).unwrap();
        let first = written.options().into_iter().find(|o| o.device == Device::Joystick && o.instance == 1).unwrap();
        assert!(first.product.unwrap().contains("NXT R"));
    }

    #[test]
    fn names_follow_a_stick_to_another_port() {
        let (_dir, mut session) = session();
        let mut aliases = Aliases::new();
        session.set_alias(2, " 左杆 ", &mut aliases);
        let mut moved = devices();
        moved[0].id = "other port".into();
        session.refresh_joysticks(&moved, &aliases);
        assert_eq!(session.joysticks()[&2].alias, "左杆");
        assert_eq!(session.joystick_number(&device("new", "New", 1, 1)), 4);
        assert_eq!(session.joystick_number(&moved[0]), 2);
    }
}
