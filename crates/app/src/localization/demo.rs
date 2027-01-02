//! The dialog filled from `demo/`, one function for each baseline picture.

use super::{Offer, Source, advanced, order};
use crate::state::Main;
use sctoolbox_core::api::{ExtensionInfo, InputMethodInfo};
use sctoolbox_core::localization::{Advanced, Installed, Status, Version};
use sctoolbox_core::settings::Settings;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Demo {
    installed_version: String,
    enabled: bool,
    advanced: bool,
    input_method_version: String,
    extensions: Vec<ExtensionInfo>,
    installed_extensions: BTreeMap<String, Option<String>>,
    versions: Vec<Version>,
}

const ENGLISH: &str = include_str!("../../../../demo/p4k/english.ini");
const CHINESE: &str = include_str!("../../../../demo/p4k/chinese.ini");

pub fn open(app: &mut Main) {
    let demo: Demo = serde_json::from_str(include_str!("../../../../demo/localization.json"))
        .expect("demo/localization.json is a localization page");
    let page = &mut app.localization;
    page.open = true;
    page.status = Some(Status {
        enabled: demo.enabled,
        installed: Installed::Version(demo.installed_version),
        advanced: demo.advanced,
        input_method: Some(demo.input_method_version.clone()),
        extensions: demo.installed_extensions,
    });
    page.input_method = Some(InputMethodInfo { file: "zh.txt".into(), version: demo.input_method_version });
    page.extensions = demo.extensions;
    page.offer = Offer::Ready(demo.versions);
    let mut config = Settings::default();
    config.localization.vehicle_order = vec!["vehicle_NameAEGS_Gladius".into()];
    app.config = Some(config);
}

pub fn installing(app: &mut Main) {
    open(app);
    app.localization.working = Some("4.5.0(LIVE)_V4".into());
}

/// Nothing installed, and a list that didn't load.
pub fn failed(app: &mut Main) {
    open(app);
    app.localization.status = Some(Status { enabled: true, ..Status::default() });
    app.localization.offer = Offer::Failed("timeout: connect".into());
}

pub fn options(app: &mut Main) {
    open(app);
    let page = &mut app.localization;
    if let Offer::Ready(versions) = &page.offer {
        page.chosen = versions.first().cloned();
    }
    page.reset_options(app.config.as_ref());
    page.options.with_extensions = true;
    page.options.extensions.insert("mission_hint.ini".into());
}

pub fn custom_file(app: &mut Main) {
    open(app);
    app.localization.show_custom(CHINESE, false, app.config.as_ref());
}

pub fn classes(app: &mut Main) {
    open(app);
    let texts = Advanced::new(ENGLISH, CHINESE).expect("the classes' patterns are valid");
    app.localization.advanced = Some(advanced::Page::ready(Some("4.5.0(LIVE)_V4".into()), texts));
}

pub fn class_texts(app: &mut Main) {
    classes(app);
    if let Some(page) = &mut app.localization.advanced {
        page.preview = Some(1);
    }
}

pub fn vehicles(app: &mut Main) {
    open(app);
    let before = ["vehicle_NameANVL_Arrow", "vehicle_NameAEGS_Gladius"].map(String::from);
    app.localization.order = Some(order::Order::new(Source::Custom(CHINESE.into()), CHINESE, &before));
}

pub fn override_question(app: &mut Main) {
    open(app);
    app.localization.overridden = true;
}
