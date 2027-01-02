//! What the modules' capabilities mean, in the app's language.

use sctoolbox_plugins::Text;
use sctoolbox_ui::i18n::t;

pub fn say(text: &Text) -> String {
    let value = |name| text.value(name, t::common::list(), &say);
    match text.id {
        "files_read_all" => t::capability::files_read_all(value("place")),
        "files_read" => t::capability::files_read(value("place"), value("paths")),
        "files_write_all" => t::capability::files_write_all(value("place")),
        "files_write" => t::capability::files_write(value("place"), value("paths")),
        "files_delete_all" => t::capability::files_delete_all(value("place")),
        "files_delete" => t::capability::files_delete(value("place"), value("paths")),
        "files_pick" => t::capability::files_pick().into(),
        "place_game" => t::capability::place_game().into(),
        "place_games" => t::capability::place_games().into(),
        "place_launcher" => t::capability::place_launcher().into(),
        "place_shaders" => t::capability::place_shaders().into(),
        "place_own" => t::capability::place_own().into(),
        "net_fetch" => t::capability::net_fetch(value("hosts")),
        "game_info" => t::capability::game_info().into(),
        "notify_show" => t::capability::notify_show().into(),
        "clipboard_write" => t::capability::clipboard_write().into(),
        "links_open" => t::capability::links_open(value("hosts")),
        "links_open_all" => t::capability::links_open_all().into(),
        "elevate_run" => t::capability::elevate_run(value("operations")),
        "system_info" => t::capability::system_info().into(),
        "system_processes" => t::capability::system_processes(value("names")),
        "registry_read" => t::capability::registry_read(value("keys")),
        "telemetry_read" => t::capability::telemetry_read().into(),
        "telemetry_act" => t::capability::telemetry_act(actions(value("actions").split(' '))),
        "p4k_read" => t::capability::p4k_read().into(),
        "p4k_export" => t::capability::p4k_export().into(),
        "localization_read" => t::capability::localization_read().into(),
        "keybindings_read" => t::capability::keybindings_read().into(),
        "keybindings_write" => t::capability::keybindings_write().into(),
        "input_capture" => t::capability::input_capture().into(),
        "input_listen" => t::capability::input_listen(value("devices")),
        "device_keyboard" => t::capability::device_keyboard().into(),
        "device_mouse" => t::capability::device_mouse().into(),
        "device_joystick" => t::capability::device_joystick().into(),
        "device_gamepad" => t::capability::device_gamepad().into(),
        "elevate_set_hosts" => t::capability::elevate_set_hosts().into(),
        "elevate_nvme" => t::capability::elevate_nvme().into(),
        "elevate_anti_cheat" => t::capability::elevate_anti_cheat().into(),
        "elevate_launcher" => t::capability::elevate_launcher().into(),
        "overlay_show" => t::capability::overlay_show().into(),
        "server_listen" => t::capability::server_listen().into(),
        "sound_play" => t::capability::sound_play().into(),
        "hotkey_listen" => t::capability::hotkey_listen(value("keys")),
        "hosts_check" => t::capability::hosts_check().into(),
        "repair_check" => t::capability::repair_check().into(),
        "repair_folders" => t::capability::repair_folders().into(),
        "repair_anti_cheat" => t::capability::repair_anti_cheat().into(),
        // A capability without a text stays visible.
        unknown => unknown.into(),
    }
}

/// What the game's actions of these names do, each thing once.
pub fn actions<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut said: Vec<String> = Vec::new();
    for words in names.into_iter().map(action) {
        if !said.contains(&words) {
            said.push(words);
        }
    }
    said.join(t::common::list())
}

/// By how its name begins, the longer ones first; the name itself where we have
/// no words for it.
fn action(name: &str) -> String {
    let words: &[(&str, &str)] = &[
        // What can't be taken back.
        ("v_self_destruct", t::game_action::self_destruct()),
        ("v_eject", t::game_action::eject()),
        ("v_emergency_exit", t::game_action::emergency_exit()),
        ("v_jettison", t::game_action::jettison()),
        ("v_power_set_shields", t::game_action::shields()),
        ("v_power_toggle_shields", t::game_action::shields()),
        ("v_power_set_weapons", t::game_action::weapons()),
        ("v_power_toggle_weapons", t::game_action::weapons()),
        ("v_power_set_thrusters", t::game_action::engines()),
        ("v_power_toggle_thrusters", t::game_action::engines()),
        ("v_power_", t::game_action::power()),
        ("v_lights", t::game_action::lights()),
        ("v_toggle_landing_system", t::game_action::gear()),
        ("v_deploy_landing_system", t::game_action::gear()),
        ("v_retract_landing_system", t::game_action::gear()),
        ("v_vtol", t::game_action::vtol()),
        ("v_transform", t::game_action::transform()),
        ("v_open_all_doors", t::game_action::doors()),
        ("v_close_all_doors", t::game_action::doors()),
        ("v_toggle_all_doors", t::game_action::doors()),
        ("v_toggle_all_", t::game_action::door_locks()),
        ("v_lock_all_", t::game_action::door_locks()),
        ("v_unlock_all_", t::game_action::door_locks()),
        ("v_ifcs_vector_decoupling", t::game_action::decoupled()),
        ("v_ifcs_throttle", t::game_action::cruise()),
        ("v_ifcs_", t::game_action::flight_assist()),
        ("v_flight_advanced_hud", t::game_action::flight_assist()),
        ("v_flightready", t::game_action::flight_ready()),
        ("v_master_mode", t::game_action::master_mode()),
        ("v_operator_mode", t::game_action::operator_mode()),
        ("v_set_", t::game_action::operator_mode()),
        ("v_toggle_qdrive", t::game_action::quantum_jump()),
        ("v_invoke_ping", t::game_action::scan()),
        ("v_scanning", t::game_action::scan()),
        ("v_inc_scan", t::game_action::scan()),
        ("v_dec_scan", t::game_action::scan()),
        ("v_atc_", t::game_action::landing()),
        ("v_toggle_docking", t::game_action::docking()),
        ("v_target_hail", t::game_action::hail()),
        ("v_enter_remote_turret", t::game_action::turret()),
        ("v_light_amplification", t::game_action::night_vision()),
        ("v_weapon_", t::game_action::aiming()),
        ("v_salvage", t::game_action::salvage()),
        ("tractor_beam", t::game_action::salvage()),
        ("v_mining", t::game_action::mining()),
        ("v_toggle_mining", t::game_action::mining()),
        ("emote_", t::game_action::emotes()),
        ("foip_", t::game_action::head_tracking()),
        ("head", t::game_action::head_tracking()),
        ("hmd_", t::game_action::head_tracking()),
        ("mobiglas", t::game_action::mobiglas()),
        ("v_starmap", t::game_action::mobiglas()),
        ("pc_pit_inventory", t::game_action::mobiglas()),
        ("toggleEquipHelmet", t::game_action::helmet()),
        ("toggle_flashlight", t::game_action::helmet()),
        ("visor_wipe", t::game_action::helmet()),
    ];
    let known = words.iter().find(|(begins, _)| name.starts_with(begins));
    known.map_or(name, |(_, words)| words).into()
}
