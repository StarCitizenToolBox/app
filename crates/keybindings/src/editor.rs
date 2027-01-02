//! One page's editing session, and what it looks like as JSON. Everything a
//! plugin sends or gets is one of the types here; changing them needs a new
//! [`VERSION`].

use crate::capture::Hardware;
use crate::recorder::Captured;
use crate::text::{self, MODES, Names};
use sctoolbox_core::keybinding::{
    Action, ActivationMode, Aliases, ConnectedDevice, Device, Filter, GameData, Group, Input, Joystick, Preset,
    ProductId, ProfileDocument, Put, Rebinds, Relation, Repository, SaveError, Scene, Scope, Session, Slot, SlotState,
};
use sctoolbox_plugins::module::{ErrorKind, HostError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Of the JSON types.
pub const VERSION: u32 = 1;

/// `keyboard`, `mouse`, `joystick`, `gamepad`.
pub mod device_name {
    use sctoolbox_core::keybinding::Device;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(device: &Device, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(device.xml_name())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Device, D::Error> {
        let name = String::deserialize(from)?;
        Device::from_xml_name(&name).ok_or_else(|| D::Error::custom(format!("no device {name:?}")))
    }
}

// ---------------------------------------------------------------- what comes in

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoadArgs {
    /// What inputs are called in the page's language.
    pub names: Names,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListArgs {
    /// Everything without one.
    category: Option<String>,
    group: Option<String>,
    /// Searches everywhere, whatever the scope.
    #[serde(default)]
    query: String,
    #[serde(default)]
    modified: bool,
    #[serde(default)]
    conflicts: bool,
    joystick: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActionArgs {
    action: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SlotArgs {
    action: String,
    device: DeviceName,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct DeviceName(#[serde(with = "device_name")] pub Device);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModeArgs {
    action: String,
    device: DeviceName,
    /// `null`: the game's.
    mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResetArgs {
    action: String,
    /// All without one.
    device: Option<DeviceName>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BindArgs {
    action: String,
    /// `js1_lalt+button3`.
    input: String,
    /// Takes it from the actions it would clash with.
    #[serde(default)]
    replace: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedArgs {
    action: Option<String>,
    captured: Captured,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputArgs {
    input: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateArgs {
    input: String,
    query: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceArgs {
    devices: Vec<DeviceName>,
    joystick: Option<u32>,
    #[serde(default)]
    layer: Layer,
    scene: Option<SceneName>,
}

/// Keys on their own, with modifiers, or both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Layer {
    Base,
    Combo,
    #[default]
    All,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum SceneName {
    Flight,
    OnFoot,
    Eva,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwapArgs {
    a: u32,
    b: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AliasArgs {
    joystick: u32,
    alias: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportArgs {
    from: Incoming,
    /// Over what is there, instead of everything.
    #[serde(default)]
    merge: bool,
}

/// Where bindings come from. `id`s are those of the lists.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum Incoming {
    Preset {
        id: String,
    },
    /// A backup of the live profile: it also brings back stick numbers and
    /// axis settings.
    Backup {
        id: String,
    },
    /// A layout's content.
    Text {
        text: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LayoutArgs {
    name: String,
    /// Of [`SaveInfo::channels`], at least one.
    channels: Vec<String>,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveArgs {
    /// Of [`SaveInfo::channels`], at least one.
    channels: Vec<String>,
    /// Also when the game wrote the profile since it was read.
    #[serde(default)]
    overwrite: bool,
}

// ---------------------------------------------------------------- what goes out

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loaded {
    version: u32,
    channel: String,
    /// To show; no operation takes paths.
    folder: String,
    game_version: String,
    game_language: String,
    /// In the game's order.
    modes: Vec<Mode>,
    status: Status,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Mode {
    id: &'static str,
    /// What it does, as the game's files say.
    on_press: bool,
    on_hold: bool,
    on_release: bool,
    multi_tap: u32,
    multi_tap_blocks: bool,
    /// Seconds; `null` when they play no part.
    press_threshold: Option<f64>,
    release_threshold: Option<f64>,
    release_delay: Option<f64>,
    repeats: bool,
}

impl Mode {
    /// Nothing is set when this version of the game doesn't describe it.
    fn new(id: &'static str, mode: Option<&ActivationMode>) -> Self {
        let mode = mode.cloned().unwrap_or_default();
        let some = |seconds: Option<f64>| seconds.filter(|s| *s > 0.0);
        Self {
            id,
            on_press: mode.on_press,
            on_hold: mode.on_hold,
            on_release: mode.on_release,
            multi_tap: mode.multi_tap,
            multi_tap_blocks: mode.multi_tap_blocks,
            press_threshold: some(mode.press_threshold),
            release_threshold: some(mode.release_threshold),
            release_delay: some(mode.release_delay),
            repeats: mode.repeats,
        }
    }
}

/// What may change with every edit.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// Something is not saved.
    dirty: bool,
    /// Slots that differ from the game's.
    modified: usize,
    /// Actions with a clash.
    conflicts: usize,
    all: Count,
    categories: Vec<Branch>,
    /// How many actions use the keyboard or mouse, and the pad.
    keyboard_bound: usize,
    gamepad_bound: usize,
    /// The connected pad.
    gamepad: Option<String>,
    joysticks: Vec<Stick>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    actions: usize,
    modified: usize,
    conflict: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Branch {
    /// What `list` takes as `category` or `group`.
    id: String,
    label: String,
    #[serde(flatten)]
    count: Count,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<Branch>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stick {
    number: u32,
    name: String,
    alias: String,
    /// `231D:0200`.
    usb: Option<String>,
    connected: bool,
    /// The profile records the number; otherwise it is a guess.
    recorded: bool,
    bound: usize,
}

/// An action in the list. Modes are ids everywhere, `axis` for axes; `null` is
/// the plain "press and release".
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    id: String,
    name: String,
    label: String,
    group: String,
    mode: Option<String>,
    modified: bool,
    conflict: bool,
    /// Those with something to show.
    keys: Vec<Key>,
}

/// One slot on a chip.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Key {
    #[serde(with = "device_name")]
    device: Device,
    /// The game's token.
    input: String,
    /// What it is called.
    text: String,
    look: Look,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Look {
    Default,
    Custom,
    /// The default is off.
    Cleared,
    Conflict,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    id: String,
    name: String,
    label: String,
    group: String,
    /// The game has one for some.
    description: Option<String>,
    modified: bool,
    slots: Vec<SlotDetail>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SlotDetail {
    #[serde(with = "device_name")]
    device: Device,
    key: Option<Key>,
    /// What it was before it was changed; `null` without a default.
    default: Option<String>,
    bound: bool,
    modified: bool,
    /// Axes have no mode.
    axis: bool,
    /// The player's choice.
    mode: Option<String>,
    /// The game's choice.
    default_mode: Option<String>,
    /// The one in effect.
    active_mode: Option<String>,
    related: Vec<Related>,
}

/// Another action on the same input.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Related {
    id: String,
    label: String,
    group: String,
    mode: Option<String>,
    kind: Kind,
    /// The game's options list it, so it can be shown.
    listed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Conflict,
    /// Told apart by timing: a tap and a long press.
    Pair,
    /// The game's own defaults overlap.
    Default,
}

/// An input that was recorded, before it is bound.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recorded {
    input: String,
    text: String,
    joystick: Option<u32>,
    /// What it would clash with on the action.
    conflicts: Vec<Related>,
}

/// An input seen from the device.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDetail {
    /// As the game writes it: modifiers in its order.
    input: String,
    text: String,
    axis: bool,
    /// Those it can be combined with.
    modifiers: Vec<Modifier>,
    actions: Vec<Bound>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Modifier {
    id: &'static str,
    label: String,
    on: bool,
    /// The input with this one switched.
    input: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bound {
    id: String,
    name: String,
    label: String,
    group: String,
    mode: Option<String>,
    conflict: bool,
}

/// An input of a device and all it triggers.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceKey {
    key: Key,
    /// The token's last part: where it sits on a picture.
    spot: String,
    modifiers: Vec<String>,
    actions: Vec<Bound>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetInfo {
    id: String,
    label: String,
    description: String,
    /// `js1 Gladiator`.
    joysticks: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    id: String,
    /// Milliseconds since 1970.
    modified: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    changes: Vec<Change>,
    /// Sticks that are another model than those it was made for.
    other_sticks: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    label: String,
    name: String,
    group: String,
    #[serde(with = "device_name")]
    device: Device,
    before: Option<Key>,
    after: Option<Key>,
    /// Before and after, when that changes too.
    modes: Option<(Option<String>, Option<String>)>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveInfo {
    /// What is installed next to each other (`LIVE`, `PTU`, …), this one first.
    channels: Vec<String>,
    game_running: bool,
    layout_folder: String,
    backup_folder: String,
}

/// What was written for one channel.
#[derive(Debug, PartialEq, Serialize)]
pub struct Written {
    channel: String,
    /// The layout, or where the old profile is now.
    file: Option<String>,
}

/// A channel that got nothing while others did.
#[derive(Debug, PartialEq, Serialize)]
pub struct NotWritten {
    channel: String,
    message: String,
}

/// How writing went. Only `saved` changed anything.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "camelCase")]
pub enum Outcome {
    Saved {
        written: Vec<Written>,
        failed: Vec<NotWritten>,
    },
    /// The folder belongs to an administrator.
    AccessDenied {
        message: String,
    },
    /// It writes its profile when it exits.
    GameRunning,
    /// The game wrote the profile since it was read: ask, then `overwrite`.
    ChangedOnDisk,
    /// Layouts of that name: ask, then `overwrite`.
    Exists {
        files: Vec<String>,
    },
}

// ---------------------------------------------------------------- the session

type Answer<T> = Result<T, HostError>;

pub struct Editor {
    session: Session,
    names: Names,
    /// To go back to when a dialog is cancelled.
    checkpoint: Option<Rebinds>,
    presets: Vec<Preset>,
}

impl Editor {
    pub fn new(
        repository: Repository,
        data: GameData,
        names: Names,
        hardware: &dyn Hardware,
        aliases: &Aliases,
    ) -> Answer<Self> {
        let session = Session::with_data(repository, data).map_err(failed)?;
        let mut editor = Self { session, names, checkpoint: None, presets: Vec::new() };
        editor.refresh(hardware, aliases);
        Ok(editor)
    }

    /// The page's language changed.
    pub fn rename(&mut self, args: LoadArgs) {
        self.names = args.names;
    }

    /// Looks at what is connected.
    pub fn refresh(&mut self, hardware: &dyn Hardware, aliases: &Aliases) {
        let connected = hardware.connected().unwrap_or_else(|error| {
            tracing::warn!(%error, "no list of sticks and pads");
            Vec::new()
        });
        self.session.refresh_joysticks(&connected, aliases);
    }

    // ------------------------------------------------------------- reading

    pub fn loaded(&self) -> Loaded {
        let (data, repository) = (self.session.data(), self.session.repository());
        Loaded {
            version: VERSION,
            channel: repository.channel(),
            folder: repository.game().display().to_string(),
            game_version: data.version.clone(),
            game_language: data.language.clone(),
            modes: MODES.into_iter().map(|id| Mode::new(id, data.profile.modes.get(id))).collect(),
            status: self.status(),
        }
    }

    pub fn status(&self) -> Status {
        let session = &self.session;
        let count = |ids: &[String]| {
            let actions = ids.iter().filter_map(|id| session.action(id));
            let mut count = Count { actions: ids.len(), ..Count::default() };
            for action in actions {
                count.modified += usize::from(session.is_modified(action));
                count.conflict |= session.has_conflict(action);
            }
            count
        };
        let categories: Vec<Branch> = session
            .categories()
            .iter()
            .map(|category| {
                let branch = |g: &Group| Branch {
                    id: g.id.clone(),
                    label: g.label.clone(),
                    count: count(&g.actions),
                    groups: Vec::new(),
                };
                let groups: Vec<Branch> = category.groups.iter().map(branch).collect();
                let count = sum(groups.iter().map(|g| &g.count));
                Branch { id: category.label.clone(), label: category.label.clone(), count, groups }
            })
            .collect();
        let bound = |devices: &[Device], number: Option<u32>| {
            let on = |action: &Action, device: Device| {
                let input = session.slot(action, device).input;
                input.is_some_and(|i| number.is_none_or(|number| i.instance == number))
            };
            self.listed().filter(|a| devices.iter().any(|d| on(a, *d))).count()
        };
        let stick = |(number, stick): (&u32, &Joystick)| Stick {
            number: *number,
            name: stick.name.clone(),
            alias: stick.alias.clone(),
            usb: stick.product.map(|id| format!("{:04X}:{:04X}", id.vendor, id.product)),
            connected: stick.device.is_some(),
            recorded: stick.recorded,
            bound: bound(&[Device::Joystick], Some(*number)),
        };
        Status {
            dirty: session.is_dirty(),
            modified: session.modified_count(),
            conflicts: session.conflict_count(),
            all: sum(categories.iter().map(|c| &c.count)),
            categories,
            keyboard_bound: bound(&[Device::Keyboard, Device::Mouse], None),
            gamepad_bound: bound(&[Device::Gamepad], None),
            gamepad: session.gamepad().map(str::to_owned),
            joysticks: session.joysticks().iter().map(stick).collect(),
        }
    }

    pub fn list(&self, args: ListArgs) -> Vec<Row> {
        let scope = match (args.group, args.category) {
            (Some(group), _) => Scope::Group(group),
            (None, Some(category)) => Scope::Category(category),
            (None, None) => Scope::All,
        };
        let filter = Filter {
            query: args.query,
            only_modified: args.modified,
            only_conflicts: args.conflicts,
            joystick: args.joystick,
        };
        let actions = self.session.visible(&scope, &filter, |input| self.name(input));
        actions.into_iter().map(|action| self.row(action)).collect()
    }

    fn row(&self, action: &Action) -> Row {
        let keys = Device::ALL.into_iter().filter_map(|d| self.key(action, &self.session.slot(action, d)));
        Row {
            id: action.id.clone(),
            name: action.name.clone(),
            label: self.session.label(action),
            group: self.session.group_label(action),
            mode: text::mode(action.activation_mode.as_deref(), action),
            modified: self.session.is_modified(action),
            conflict: self.session.has_conflict(action),
            keys: keys.collect(),
        }
    }

    /// The slot's chip: a cleared one shows what was there.
    fn key(&self, action: &Action, slot: &Slot) -> Option<Key> {
        let clash = || !self.session.conflicts(action, slot.device).is_empty();
        self.plain_key(action, slot).map(|key| match slot.input {
            Some(_) if clash() => Key { look: Look::Conflict, ..key },
            _ => key,
        })
    }

    fn plain_key(&self, action: &Action, slot: &Slot) -> Option<Key> {
        let input = slot.input.as_ref().or_else(|| action.defaults.get(&slot.device))?;
        let look = match slot.state {
            SlotState::None => return None,
            SlotState::Default if slot.is_modified() => Look::Custom,
            SlotState::Default => Look::Default,
            SlotState::Custom => Look::Custom,
            SlotState::Cleared => Look::Cleared,
        };
        Some(Key { device: slot.device, input: input.to_string(), text: self.name(input), look })
    }

    pub fn detail(&self, args: &ActionArgs) -> Answer<Detail> {
        let action = self.action(&args.action)?;
        let description = self.session.data().text(&action.description);
        Ok(Detail {
            id: action.id.clone(),
            name: action.name.clone(),
            label: self.session.label(action),
            group: self.session.group_label(action),
            description,
            modified: self.session.is_modified(action),
            slots: action.devices.iter().map(|d| self.slot(action, *d)).collect(),
        })
    }

    fn slot(&self, action: &Action, device: Device) -> SlotDetail {
        let session = &self.session;
        let slot = session.slot(action, device);
        let own = session.rebinds().get(&action.id).and_then(|slots| slots.get(&device));
        let clashes = session.conflicts(action, device);
        let related = session.relations(action, device).into_iter().map(|relation| {
            let kind = match relation.is_pair {
                true => Kind::Pair,
                false if clashes.contains(&relation) => Kind::Conflict,
                false => Kind::Default,
            };
            self.related(&relation, kind)
        });
        SlotDetail {
            device,
            key: self.key(action, &slot),
            default: action.defaults.get(&device).map(|i| self.name(i)),
            bound: slot.input.is_some(),
            modified: slot.is_modified(),
            axis: slot.input.as_ref().is_some_and(Input::is_axis),
            mode: own.and_then(|r| r.activation_mode.clone()),
            default_mode: text::mode(action.mode_for(device), action),
            active_mode: slot.activation_mode,
            related: related.flatten().collect(),
        }
    }

    fn related(&self, relation: &Relation, kind: Kind) -> Option<Related> {
        let action = self.session.action(&relation.action)?;
        Some(Related {
            id: action.id.clone(),
            label: self.session.label(action),
            group: self.session.group_label(action),
            mode: text::mode(relation.slot.activation_mode.as_deref(), action),
            kind,
            listed: self.session.is_listed(&action.id),
        })
    }

    /// Gives a recorded input its stick's number and looks for clashes.
    pub fn recorded(&mut self, args: RecordedArgs) -> Answer<Recorded> {
        let Captured { device, body, source } = args.captured;
        let joystick = match (device, source) {
            (Device::Joystick, Some(source)) => {
                let product = ProductId { vendor: source.vendor, product: source.product };
                let (id, name) = (source.id, source.name);
                let stick = ConnectedDevice { id, name, product, is_xinput: false };
                Some(self.session.joystick_number(&stick))
            }
            (Device::Joystick, None) => return Err(HostError::invalid("a stick's input without the stick")),
            _ => None,
        };
        let input = Input::parse_body(device, &body, joystick.unwrap_or(1));
        let conflicts = match &args.action {
            Some(id) => self.session.conflicts_if_bound(self.action(id)?, &input),
            None => Vec::new(),
        };
        Ok(Recorded {
            input: input.to_string(),
            text: self.name(&input),
            joystick,
            conflicts: conflicts.iter().filter_map(|r| self.related(r, Kind::Conflict)).collect(),
        })
    }

    pub fn input(&self, args: &InputArgs) -> Answer<InputDetail> {
        let input = parse(&args.input)?;
        let modifier = |id: &&'static str| {
            let on = input.modifiers().iter().any(|m| m == id);
            let others = input.modifiers().iter().map(String::as_str).filter(|m| m != id);
            let parts: Vec<&str> = others.chain((!on).then_some(*id)).chain([input.key()]).collect();
            let switched = Input::parse_body(input.device, &parts.join("+"), input.instance);
            Modifier { id, label: text::modifier(input.device, id), on, input: switched.to_string() }
        };
        let modifiers = if input.is_axis() { &[][..] } else { input.device.modifiers() };
        let actions = self.listed().filter(|a| self.session.slot(a, input.device).input.as_ref() == Some(&input));
        Ok(InputDetail {
            input: input.to_string(),
            text: self.name(&input),
            axis: input.is_axis(),
            modifiers: modifiers.iter().map(modifier).collect(),
            actions: actions.map(|a| self.bound(a, input.device)).collect(),
        })
    }

    /// Actions that could take the input, at most fifty.
    pub fn candidates(&self, args: &CandidateArgs) -> Answer<Vec<Bound>> {
        let input = parse(&args.input)?;
        let query = args.query.trim().to_lowercase();
        let fits = |action: &&Action| {
            let found = |text: String| text.to_lowercase().contains(&query);
            action.devices.contains(&input.device)
                && self.session.slot(action, input.device).input.as_ref() != Some(&input)
                && (found(self.session.label(action))
                    || found(self.session.group_label(action))
                    || found(action.name.clone()))
        };
        Ok(self.listed().filter(fits).take(50).map(|a| self.bound(a, input.device)).collect())
    }

    fn bound(&self, action: &Action, device: Device) -> Bound {
        let mode = self.session.slot(action, device).activation_mode;
        Bound {
            id: action.id.clone(),
            name: action.name.clone(),
            label: self.session.label(action),
            group: self.session.group_label(action),
            mode: text::mode(mode.as_deref(), action),
            conflict: !self.session.conflicts(action, device).is_empty(),
        }
    }

    /// Everything the devices trigger, by input: for a picture of them.
    pub fn device(&self, args: &DeviceArgs) -> Vec<DeviceKey> {
        let scene = args.scene.map(|scene| match scene {
            SceneName::Flight => Scene::Flight,
            SceneName::OnFoot => Scene::OnFoot,
            SceneName::Eva => Scene::Eva,
        });
        let wanted = |input: &Input| {
            args.joystick.is_none_or(|number| input.device != Device::Joystick || input.instance == number)
                && match args.layer {
                    Layer::Base => input.modifiers().is_empty(),
                    Layer::Combo => !input.modifiers().is_empty(),
                    Layer::All => true,
                }
        };
        let mut found = Vec::<(Input, DeviceKey)>::new();
        for action in self.listed().filter(|a| scene.is_none_or(|s| s.includes(&a.map))) {
            for DeviceName(device) in &args.devices {
                let slot = self.session.slot(action, *device);
                let Some(input) = slot.input.clone().filter(|i| wanted(i)) else { continue };
                let Some(mut key) = self.key(action, &slot) else { continue };
                key.text = self.names.body(&input);
                let bound = self.bound(action, *device);
                match found.iter_mut().find(|(i, _)| *i == input) {
                    Some((_, entry)) => {
                        entry.actions.push(bound);
                        if key.look == Look::Conflict || entry.key.look == Look::Default {
                            entry.key.look = key.look;
                        }
                    }
                    None => {
                        let (spot, modifiers) = (input.key().to_owned(), input.modifiers().to_vec());
                        found.push((input, DeviceKey { key, spot, modifiers, actions: vec![bound] }));
                    }
                }
            }
        }
        found.sort_by_key(|(input, _)| order(input.key()));
        found.into_iter().map(|(_, entry)| entry).collect()
    }

    // ------------------------------------------------------------- editing

    pub fn bind(&mut self, args: &BindArgs) -> Answer<Status> {
        let input = parse(&args.input)?;
        let action = self.action(&args.action)?;
        // The keyboard's column in the game's options takes mouse buttons too.
        if !action.devices.contains(&input.device) {
            return Err(HostError::invalid(format!("{} can't be bound on that device", args.action)));
        }
        self.session.bind(&args.action, input, args.replace);
        Ok(self.status())
    }

    pub fn clear(&mut self, args: &SlotArgs) -> Answer<Status> {
        self.action(&args.action)?;
        self.session.clear(&args.action, args.device.0);
        Ok(self.status())
    }

    pub fn reset(&mut self, args: &ResetArgs) -> Answer<Status> {
        self.action(&args.action)?;
        self.session.reset(&args.action, args.device.map(|d| d.0));
        Ok(self.status())
    }

    pub fn reset_all(&mut self) -> Status {
        self.session.reset_all();
        self.status()
    }

    pub fn set_mode(&mut self, args: ModeArgs) -> Answer<Status> {
        self.action(&args.action)?;
        if args.mode.as_ref().is_some_and(|mode| !MODES.contains(&mode.as_str())) {
            return Err(HostError::invalid("no such mode"));
        }
        self.session.set_activation_mode(&args.action, args.device.0, args.mode);
        Ok(self.status())
    }

    pub fn swap(&mut self, args: &SwapArgs) -> Answer<Status> {
        let known = |number| self.session.joysticks().contains_key(&number);
        if !known(args.a) || !known(args.b) {
            return Err(HostError::invalid("no such stick"));
        }
        self.session.swap_joysticks(args.a, args.b);
        Ok(self.status())
    }

    /// The caller keeps `aliases`.
    pub fn set_alias(&mut self, args: &AliasArgs, aliases: &mut Aliases) -> Answer<Status> {
        if !self.session.joysticks().contains_key(&args.joystick) || args.alias.chars().count() > 40 {
            return Err(HostError::invalid("no such stick, or too long a name"));
        }
        self.session.set_alias(args.joystick, &args.alias, aliases);
        Ok(self.status())
    }

    /// Remembers the bindings for [`Self::rollback`].
    pub fn checkpoint(&mut self) {
        self.checkpoint = Some(self.session.rebinds().clone());
    }

    pub fn rollback(&mut self) -> Status {
        if let Some(rebinds) = self.checkpoint.take() {
            self.session.set_rebinds(rebinds);
        }
        self.status()
    }

    pub fn discard(&mut self, hardware: &dyn Hardware, aliases: &Aliases) -> Answer<Status> {
        self.session.discard().map_err(failed)?;
        self.refresh(hardware, aliases);
        Ok(self.status())
    }

    // --------------------------------------------------- presets and backups

    /// `unpacking` is called when that takes a while.
    pub fn presets(&mut self, unpacking: impl FnOnce()) -> Answer<Vec<PresetInfo>> {
        self.presets = self.session.repository().presets(unpacking).map_err(failed)?;
        let data = self.session.data();
        let info = |preset: &Preset| PresetInfo {
            id: preset.file_name.clone(),
            label: preset.name(data),
            description: data.text(&preset.description).unwrap_or_default(),
            joysticks: preset.joysticks().iter().map(|(number, name)| format!("js{number} {name}")).collect(),
        };
        Ok(self.presets.iter().map(info).collect())
    }

    pub fn backups(&self) -> Answer<Vec<FileInfo>> {
        let info = |path: PathBuf| {
            let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let since = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            let millis = since.and_then(|s| u64::try_from(s.as_millis()).ok());
            FileInfo { id: file_name(&path), modified: millis.unwrap_or_default() }
        };
        Ok(self.session.repository().backups().map_err(failed)?.into_iter().map(info).collect())
    }

    fn incoming(&self, from: &Incoming) -> Answer<ProfileDocument> {
        let missing = |id: &str| HostError::new(ErrorKind::Missing, format!("no {id:?}"));
        match from {
            Incoming::Preset { id } => {
                let preset = self.presets.iter().find(|p| p.file_name == *id).ok_or_else(|| missing(id))?;
                Ok(preset.document.clone())
            }
            Incoming::Backup { id } => {
                // Found in the list, never made into a path.
                let backups = self.session.repository().backups().map_err(failed)?;
                let path = backups.into_iter().find(|path| file_name(path) == *id).ok_or_else(|| missing(id))?;
                Repository::read_document(&path).map_err(failed)
            }
            Incoming::Text { text } => ProfileDocument::parse(text).map_err(|e| HostError::invalid(format!("{e:#}"))),
        }
    }

    pub fn preview(&self, args: &ImportArgs) -> Answer<Preview> {
        let document = self.incoming(&args.from)?;
        let merge = args.merge && !matches!(args.from, Incoming::Backup { .. });
        let changes = self.session.preview_import(&document.rebinds(), merge).into_iter().filter_map(|change| {
            let action = self.session.action(&change.action)?;
            let mode = |slot: &Slot| text::mode(slot.activation_mode.as_deref(), action);
            let changed = change.before.activation_mode != change.after.activation_mode;
            Some(Change {
                label: self.session.label(action),
                name: action.name.clone(),
                group: self.session.group_label(action),
                device: change.before.device,
                before: self.plain_key(action, &change.before),
                after: self.plain_key(action, &change.after),
                modes: changed.then(|| (mode(&change.before), mode(&change.after))),
            })
        });
        let preset = match &args.from {
            Incoming::Preset { id } => self.presets.iter().find(|p| p.file_name == *id),
            _ => None,
        };
        let made_for = preset.map(Preset::joysticks).unwrap_or_default();
        let other = made_for.iter().filter_map(|(number, name)| {
            let own = &self.session.joysticks().get(number)?.name;
            (!own.is_empty() && own != name).then(|| format!("js{number}: {name} ≠ {own}"))
        });
        Ok(Preview { changes: changes.collect(), other_sticks: other.collect() })
    }

    pub fn import(&mut self, args: &ImportArgs, hardware: &dyn Hardware, aliases: &Aliases) -> Answer<Status> {
        let document = self.incoming(&args.from)?;
        match args.from {
            Incoming::Backup { .. } => self.session.restore(document),
            _ => self.session.import(&document.rebinds(), args.merge),
        }
        self.refresh(hardware, aliases);
        Ok(self.status())
    }

    // -------------------------------------------------------------- saving

    pub fn save_info(&self, hardware: &dyn Hardware) -> SaveInfo {
        let repository = self.session.repository();
        SaveInfo {
            channels: repository.channels(),
            game_running: hardware.game_is_running(),
            layout_folder: repository.layouts_dir().display().to_string(),
            backup_folder: repository.backup_dir().display().to_string(),
        }
    }

    /// A layout for the game's "load profile"; the live profile stays.
    pub fn export(&self, args: &LayoutArgs, put: Put) -> Answer<Outcome> {
        let fits = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if args.name.is_empty() || args.name.len() > 64 || !args.name.chars().all(fits) {
            return Err(HostError::invalid("a layout's name has letters, digits, _ and - only"));
        }
        let channels = self.targets(&args.channels)?;
        let there = self.session.existing_layouts(&args.name, &channels);
        if !args.overwrite && !there.is_empty() {
            return Ok(Outcome::Exists { files: there.iter().map(|file| file.display().to_string()).collect() });
        }
        write_each(channels, |channel| {
            Ok(self.session.export_layout(&args.name, std::slice::from_ref(channel), put)?.pop())
        })
    }

    /// The live profile of each channel, backed up first.
    pub fn save(&mut self, args: &SaveArgs, hardware: &dyn Hardware, put: Put) -> Answer<Outcome> {
        if hardware.game_is_running() {
            return Ok(Outcome::GameRunning);
        }
        let channels = self.targets(&args.channels)?;
        let own = channels.contains(&self.session.repository().channel());
        if own && !args.overwrite && self.session.changed_on_disk().map_err(failed)? {
            return Ok(Outcome::ChangedOnDisk);
        }
        write_each(channels, |channel| {
            Ok(self.session.save(std::slice::from_ref(channel), put)?.into_values().flatten().next())
        })
    }

    /// The installed ones of these, this one first.
    fn targets(&self, wanted: &[String]) -> Answer<Vec<String>> {
        let installed = self.session.repository().channels();
        if wanted.is_empty() || wanted.iter().any(|channel| !installed.contains(channel)) {
            return Err(HostError::invalid(format!("channels: at least one of {}", installed.join(", "))));
        }
        Ok(installed.into_iter().filter(|channel| wanted.contains(channel)).collect())
    }

    // ------------------------------------------------------------- helpers

    fn listed(&self) -> impl Iterator<Item = &Action> {
        let ids = self.session.categories().iter().flat_map(|c| &c.groups).flat_map(|g| &g.actions);
        ids.filter_map(|id| self.session.action(id))
    }

    fn action(&self, id: &str) -> Answer<&Action> {
        let unknown = || HostError::new(ErrorKind::Missing, format!("no action {id:?}"));
        self.session.action(id).ok_or_else(unknown)
    }

    /// What the input is called, with the player's name for its stick.
    fn name(&self, input: &Input) -> String {
        self.names.input(input, |number| {
            let alias = &self.session.joysticks().get(&number)?.alias;
            (!alias.is_empty()).then(|| format!("JS{number} {alias}"))
        })
    }
}

fn sum<'a>(counts: impl Iterator<Item = &'a Count>) -> Count {
    counts.fold(Count::default(), |all, count| Count {
        actions: all.actions + count.actions,
        modified: all.modified + count.modified,
        conflict: all.conflict || count.conflict,
    })
}

fn parse(input: &str) -> Answer<Input> {
    let known = Input::parse(input).filter(|i| !i.is_unbound());
    known.ok_or_else(|| HostError::invalid(format!("no input {input:?}")))
}

fn failed(error: anyhow::Error) -> HostError {
    HostError::failed(format!("{error:#}"))
}

/// An error before anything is written ends it; later ones don't keep the other
/// channels from getting theirs.
fn write_each(
    channels: Vec<String>,
    mut write: impl FnMut(&String) -> Result<Option<PathBuf>, SaveError>,
) -> Answer<Outcome> {
    let (mut done, mut not_done) = (Vec::new(), Vec::new());
    for channel in channels {
        match write(&channel) {
            Ok(file) => done.push(Written { channel, file: file.map(|file| file.display().to_string()) }),
            Err(SaveError::AccessDenied(error)) if done.is_empty() => {
                return Ok(Outcome::AccessDenied { message: format!("{error:#}") });
            }
            Err(SaveError::Other(error)) if done.is_empty() => return Err(failed(error)),
            Err(SaveError::AccessDenied(error) | SaveError::Other(error)) => {
                not_done.push(NotWritten { channel, message: format!("{error:#}") });
            }
        }
    }
    Ok(Outcome::Saved { written: done, failed: not_done })
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Axes, then hats, then buttons by number, then the rest by letter.
fn order(key: &str) -> (u32, u32, String) {
    const AXES: [&str; 8] = ["x", "y", "z", "rotx", "roty", "rotz", "slider1", "slider2"];
    const WAYS: [&str; 4] = ["up", "right", "down", "left"];
    let number = |text: &str| text.parse::<u32>().ok();
    let at = |list: &[&str], item: &str| list.iter().position(|i| *i == item).and_then(|at| u32::try_from(at).ok());
    let hat = || {
        let (hat, way) = key.strip_prefix("hat")?.split_once('_')?;
        Some(number(hat)? * 10 + at(&WAYS, way)?)
    };
    let button = || key.strip_prefix("button").or_else(|| key.strip_prefix("mouse")).and_then(number);
    let (rank, place) = match (at(&AXES, key), hat(), button()) {
        (Some(axis), ..) => (0, axis),
        (_, Some(hat), _) => (1, hat),
        (_, _, Some(button)) => (2, button),
        _ => (3, 0),
    };
    (rank, place, key.to_owned())
}
