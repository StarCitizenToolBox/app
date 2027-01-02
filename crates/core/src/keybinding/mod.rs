//! Star Citizen's key bindings: the game's defaults, the player's overrides,
//! what clashes, and the files the game reads.

mod game;
mod input;
mod profile;
mod rebinds;
mod resolver;
mod session;

pub use game::{GameData, Preset, Put, Repository, SaveError};
pub use input::{Device, Input, ProductId, build_product, product_id, product_name};
pub use profile::{Action, ActionMap, ActivationMode, DefaultProfile};
pub use rebinds::{DeviceOption, ProfileDocument, Rebind, Rebinds, Renumber, compose_renumber, swap_joysticks};
pub use resolver::{BindingIndex, Relation, Scene, Slot, SlotState, contexts_overlap, is_mode_pair, resolve_slot};
pub use session::{Aliases, Category, Change, ConnectedDevice, Filter, Group, Joystick, Scope, Session};
