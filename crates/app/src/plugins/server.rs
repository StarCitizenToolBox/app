//! Plugins' pages for phones in the local network: the dialogs that turn one
//! on, let a device in and say what is open. They are the app's, so that a
//! plugin can neither turn its server on nor see a pairing code.

use super::{Ask, Leave, Plugins, Store, host, list, pins};
use crate::about::qr;
use crate::shell::picture;
use crate::state::{Main, Page, Tab};
use rune::{El, Icon, Pixels, TextEdit, Tx, col, el, icon, row};
use rune_kit::{Callout, Checkbox, Switch, TextInput};
use sctoolbox_plugins::manifest::Form;
use sctoolbox_plugins::server::{Device, LandingTexts, Network, PairState, Pairing, PairingTexts};
use sctoolbox_plugins::store::{Choice, Item, PairProblem, ServerItem, ServerProblem};
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, line, note, styled};
use std::net::IpAddr;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// What is open of it, one at a time.
pub enum Open {
    Start(Box<Start>),
    Pair(Box<Code>),
    /// What the user decided, and the devices.
    Settings,
}

/// The question whether to turn it on.
#[derive(Default)]
pub struct Start {
    pub(super) networks: Vec<Network>,
    pub(super) address: Option<IpAddr>,
    pub(super) port: TextEdit,
    pub(super) with_app: bool,
    pub(super) telemetry: bool,
    pub(super) busy: bool,
    pub(super) problem: Option<String>,
    /// The plugin's call waits until this is gone.
    pub(super) _waits: Option<Sender<()>>,
}

pub struct Code {
    pairing: Pairing,
    picture: Option<Pixels>,
}

/// When to say what may be wrong if no device came.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long a code counts.
const VALID: Duration = Duration::from_secs(300);

const WIDTH: f32 = 560.0;

fn close(app: &mut Main) {
    app.plugins.dialog = None;
}

/// Over whatever page there is, or in the plugin's own window where it has one:
/// `here` is that window's plugin.
pub fn ask(app: &Main, page: &mut Page, here: Option<&str>) {
    let Some(Ask::Server(id, open)) = &app.plugins.dialog else { return };
    let windowed = app.plugins.open.get(id).is_some_and(|open| open.form() == Form::Window);
    // The settings are opened from the list.
    let windowed = windowed && !matches!(open, Open::Settings);
    if here != windowed.then_some(id.as_str()) {
        return;
    }
    let Some(item) = app.plugins.item(id) else { return };
    let Some(server) = &item.server else { return };
    let dialog = match open {
        Open::Start(start) => question(app, page, item, server, start),
        Open::Pair(code) => pair(page, id, server, code),
        Open::Settings => settings(app, page, item, server),
    };
    page.layer.push(dialog.build(page.window, close));
}

fn cancel(page: &Page) -> El {
    Action::new("cancel", t::common::cancel(), |app: &mut Main, _: &mut Tx| close(app)).build(page.k)
}

fn callout(page: &Page, key: &'static str, callout: Callout) -> El {
    col().key(key).w_full().child(callout.build(page.k))
}

fn question(app: &Main, page: &mut Page, item: &Item, server: &ServerItem, start: &Start) -> Dialog {
    /// The open question again, for what its fields change.
    fn open(app: &mut Main) -> Option<&mut Start> {
        match &mut app.plugins.dialog {
            Some(Ask::Server(_, Open::Start(start))) => Some(start),
            _ => None,
        }
    }
    let current = start.address.map(|address| address.to_string()).unwrap_or_default();
    let options = start.networks.iter().map(|network| {
        let address = network.address.to_string();
        (address.clone(), format!("{address}  ·  {}", network.name))
    });
    let select = widgets::select(
        page.k,
        &mut page.layer,
        &app.plugins.menus,
        |app: &mut Main| &mut app.plugins.menus,
        "server-network",
        t::server::network(),
        &current,
        options.collect::<Vec<_>>(),
        None,
        |app: &mut Main, chosen, _| {
            let address = chosen.parse().ok();
            open(app).into_iter().for_each(|start| start.address = address);
        },
    );
    let port = port(&start.port.text);
    let input = TextInput::new(&start.port)
        .label(t::server::port())
        .large()
        .width(None)
        .invalid(port.is_none())
        .disabled(start.busy)
        .on_edit(|app: &mut Main| match &mut app.plugins.dialog {
            Some(Ask::Server(_, Open::Start(start))) => &mut start.port,
            _ => &mut app.plugins.search,
        });
    let labelled = |key: &'static str, label: &'static str, field: El| {
        col().key(key).gap(6.0).child(body(label).key("label")).child(field.w_full())
    };
    let fields = row()
        .key("fields")
        .w_full()
        .gap(12.0)
        .child(labelled("network", t::server::network(), select).grow(1.0).w(0.0).min_w(0.0))
        .child(labelled("port", t::server::port(), widgets::field(page.k, input)).w(110.0));
    let no_network = || callout(page, "no-network", Callout::warning().title(t::server::no_network()));
    let fields = if start.networks.is_empty() { no_network() } else { fields };
    let check = |on: bool, label: &'static str, flip: fn(&mut Start)| {
        let check = Checkbox::new(on).label(label);
        check.on_toggle(move |app: &mut Main| open(app).into_iter().for_each(flip)).build(page.k)
    };
    let telemetry = server.reads_telemetry.then(|| {
        let check = check(start.telemetry, t::server::telemetry(), |start| start.telemetry = !start.telemetry);
        let about = note(t::server::telemetry_about()).key("about").pl(30.0);
        col().key("telemetry").w_full().gap(2.0).child(check).child(about)
    });
    let with_app = check(start.with_app, t::server::with_app(), |start| start.with_app = !start.with_app);
    let problem = start.problem.as_ref().map(|why| callout(page, "problem", Callout::danger().title(why)));
    let content = col()
        .key("server-start")
        .w_full()
        .gap(16.0)
        .child(body(t::server::about()).key("about"))
        .child(fields)
        .child(with_app.key("with-app"))
        .children(telemetry)
        .child(callout(page, "warning", Callout::warning().title(t::server::warning())))
        .children(cfg!(windows).then(|| note(t::server::firewall_asks()).key("firewall")))
        .children(problem);
    let yes = Action::new("server-yes", t::server::start(), |app: &mut Main, tx: &mut Tx| app.start_server(tx))
        .primary()
        .disabled(start.busy || port.is_none() || start.address.is_none());
    let title = t::server::title(pins::name(item));
    Dialog::new("server-start", title, WIDTH).child(content).action(yes.build(page.k)).action(cancel(page))
}

fn port(text: &str) -> Option<u16> {
    text.trim().parse().ok().filter(|port| *port >= 1024)
}

fn pair(page: &mut Page, id: &str, server: &ServerItem, code: &Code) -> Dialog {
    let pairing = &code.pairing;
    let (state, own) = (pairing.state(), id.to_string());
    let again = Action::new("server-again", t::server::new_code(), move |app: &mut Main, _: &mut Tx| app.pair(&own));
    let again = again.primary().build(page.k);
    let end = |label| Action::new("server-end", label, |app: &mut Main, _: &mut Tx| close(app));
    let said = |picture: &'static Icon, color, title: String, about: &str| {
        col()
            .key("said")
            .w_full()
            .items_center()
            .gap(10.0)
            .py(20.0)
            .child(icon(picture, 44.0).color(color))
            .child(styled(title, theme::SUBTITLE, theme::ink()).key("title"))
            .children((!about.is_empty()).then(|| note(about).key("about").max_w(420.0)))
    };
    let dialog = Dialog::new("server-pair", t::server::add(), WIDTH);
    match state {
        PairState::Waiting => {
            // The seconds, and whether a device is in.
            page.wake_at(Some((page.now / 1000 + 1) * 1000));
            let dialog = dialog.child(waiting(page, code));
            dialog.action(end(t::common::cancel()).build(page.k))
        }
        PairState::Paired(device) => {
            let said = said(&icons::COMPLETED, theme::good(), t::server::paired(device), t::server::paired_about());
            dialog.child(said).action(end(t::server::done()).primary().build(page.k))
        }
        PairState::Expired => {
            let said = said(&icons::CLOCK, theme::muted(), t::server::expired().into(), "");
            dialog.child(said).action(again).action(end(t::common::close()).build(page.k))
        }
        PairState::Guessed => {
            let said = said(&icons::WARNING, theme::caution(), t::server::guessed().into(), t::server::guessed_about());
            let own = id.to_string();
            let stop = move |app: &mut Main, _: &mut Tx| {
                close(app);
                app.stop_server(&own);
            };
            let stop = Action::new("server-stop", t::server::stop_access(), stop).build(page.k);
            dialog.child(said).action(again).action(stop).action(end(t::common::close()).build(page.k))
        }
        PairState::Off => {
            let why = server.problem.as_ref().map(explain).unwrap_or_default();
            let said = said(&icons::POWER_BUTTON, theme::muted(), t::server::off().into(), &why);
            dialog.child(said).action(end(t::common::close()).build(page.k))
        }
    }
}

fn waiting(page: &Page, code: &Code) -> El {
    const SIDE: f32 = 196.0;
    let pairing = &code.pairing;
    let left = pairing.left();
    let seconds = left.as_secs();
    let picture = picture(&code.picture, SIDE, SIDE).key("code");
    // A camera needs the white around it.
    let picture = el().key("picture").padding(12.0).shrink_by(0.0).radius(10.0).fill(rune::Color::WHITE).child(picture);
    let address = pairing.address();
    let (first, last) = pairing.digits.split_at(pairing.digits.len() / 2);
    let digits = rune::TextStyle { family: rune::Family::Mono, ..theme::TITLE };
    let steps = col()
        .key("steps")
        .grow(1.0)
        .min_w(0.0)
        .gap(8.0)
        .child(styled(t::server::scan(), theme::SUBTITLE, theme::ink()).key("scan"))
        .child(body(t::server::or_type()).key("or"))
        .child(styled(address, BODY, theme::accent()).selectable(true).key("address"))
        .child(styled(format!("{first} {last}"), digits, theme::ink()).selectable(true).key("digits").my(2.0))
        .child(note(t::server::left(format!("{}:{:02}", seconds / 60, seconds % 60))).key("left"));
    let both = row().key("both").w_full().center_y().gap(20.0).child(picture).child(steps);
    let tried = pairing.wrong().then(|| callout(page, "tried", Callout::warning().title(t::server::someone_tries())));
    let help = (VALID.saturating_sub(left) >= PATIENCE).then(|| {
        let text = if cfg!(windows) {
            t::server::no_answer_windows().to_string()
        } else {
            t::server::no_answer_linux(pairing.port())
        };
        note(text).key("help")
    });
    let warns = note(t::server::warns()).key("warns");
    col().key("server-pair").w_full().gap(14.0).child(both).child(warns).children(tried).children(help)
}

fn settings(app: &Main, page: &Page, item: &Item, server: &ServerItem) -> Dialog {
    let (saved, on) = (&server.saved, server.on.is_some());
    let setting = |key: &'static str, title: &'static str, about: Option<El>, control: El| {
        let texts = col().key("texts").grow(1.0).min_w(0.0).gap(2.0).child(body(title).key("title")).children(about);
        row().key(key).w_full().min_h(40.0).center_y().gap(16.0).child(texts).child(control)
    };
    let switch = |on: bool, label: &'static str, press: Box<dyn Fn(&mut Main)>| {
        Switch::new(on).hide_label().label(label).on_toggle(move |app: &mut Main| press(app)).build(page.k)
    };
    let id = item.id.clone();
    let turn = switch(
        on,
        t::server::access(),
        Box::new(move |app| if on { app.stop_server(&id) } else { app.ask_to_serve(&id, None) }),
    );
    let about = match (&server.on, &server.problem) {
        (Some(address), _) => styled(address, SMALL, theme::accent()).selectable(true),
        (None, Some(problem)) => styled(explain(problem), SMALL, theme::caution()),
        (None, None) => note(t::server::off()),
    };
    let access = setting("access", t::server::access(), Some(about.key("about")), turn);
    let (with_app, telemetry) = (saved.with_app, saved.telemetry);
    let change = |with_app: bool, telemetry: bool| -> Box<dyn Fn(&mut Main)> {
        let id = item.id.clone();
        Box::new(move |app| {
            let id = id.clone();
            app.change_plugins(move |store| store.set_server(&id, with_app, telemetry));
        })
    };
    // Only what has a network and a port can start by itself.
    let starts = saved.address.is_some().then(|| {
        let label = t::server::with_app();
        setting("with-app", label, None, switch(with_app, label, change(!with_app, telemetry)))
    });
    let reads = server.reads_telemetry.then(|| {
        let label = t::server::telemetry();
        let about = note(t::server::telemetry_about()).key("about");
        setting("telemetry", label, Some(about), switch(telemetry, label, change(with_app, !telemetry)))
    });
    // On only after the app's question: there may be something to set up.
    let acts = server.acts.then(|| {
        let (label, on, id) = (t::server::actions(), saved.actions && app.telemetry().actions, item.id.clone());
        let about = note(t::server::actions_about()).key("about");
        let press = move |app: &mut Main| {
            let id = id.clone();
            if on {
                app.change_plugins(move |store| store.allow_actions(&id, false));
            } else {
                app.ask_phone_actions(&id, None);
            }
        };
        setting("actions", label, Some(about), switch(on, label, Box::new(press)))
    });
    let certificate = server.certificate.as_ref().map(|print| {
        let new = Action::new("server-certificate", t::server::certificate_new(), |app: &mut Main, _: &mut Tx| {
            app.change_plugins(Store::renew_certificate);
        });
        let about = note(t::server::certificate_about(print)).key("about");
        setting("certificate", t::server::certificate(), Some(about), new.small().build(page.k))
    });
    let add = on.then(|| {
        let id = item.id.clone();
        let add = Action::new("server-add", t::server::add(), move |app: &mut Main, _: &mut Tx| app.pair(&id));
        add.icon(&icons::ADD).small().build(page.k)
    });
    let head = row()
        .key("devices-head")
        .w_full()
        .min_h(32.0)
        .center_y()
        .child(styled(t::server::devices(), theme::SUBTITLE, theme::ink()).key("title").grow(1.0))
        .children(add);
    let none = saved.devices.is_empty().then(|| note(t::server::no_devices()).key("none"));
    let devices = saved.devices.iter().map(|own| device(page, &item.id, own));
    let list = col().key("devices").w_full().gap(6.0).child(head).children(none).children(devices);
    let content = col().key("server-settings").w_full().gap(12.0);
    let content = content.child(access).children(starts).children(reads).children(acts);
    let content = content.children(certificate);
    let content = content.child(widgets::rule().key("rule")).child(list);
    let title = format!("{} · {}", pins::name(item), t::server::access());
    let dialog = Dialog::new("server-settings", title, WIDTH).child(content);
    dialog.action(widgets::close_action(page.k, |app: &mut Main, _: &mut Tx| close(app)))
}

fn device(page: &Page, plugin: &str, device: &Device) -> El {
    let (id, own) = (plugin.to_string(), device.id.clone());
    let remove = Action::new("remove", t::server::remove(), move |app: &mut Main, _: &mut Tx| {
        let (id, own) = (id.clone(), own.clone());
        app.change_plugins(move |store| store.revoke(&id, &own));
    });
    let last = device.last as f64 * 1000.0;
    let last = sctoolbox_plugins::locale::format(i18n::locale().id, "date", last, &serde_json::Value::Null);
    let texts = col()
        .key("texts")
        .grow(1.0)
        .min_w(0.0)
        .child(line(&device.name, BODY, theme::ink()).key("name"))
        .child(note(t::server::last_used(last)).key("last"));
    widgets::row_card(format!("device-{}", device.id))
        .w_full()
        .px(14.0)
        .py(8.0)
        .gap(12.0)
        .child(icon(&icons::FA_MOBILE_SCREEN, 18.0).color(theme::muted()))
        .child(texts)
        .child(remove.small().build(page.k))
}

fn explain(problem: &ServerProblem) -> String {
    match problem {
        ServerProblem::PortTaken(port) => t::server::port_taken(port),
        ServerProblem::AddressGone => t::server::address_gone().into(),
        ServerProblem::TooMany => t::server::too_many().into(),
        ServerProblem::Failed(why) => t::server::failed(why),
    }
}

/// The line on a plugin's card: that it is open, or why it isn't any more.
pub(super) fn remark(page: &Page, item: &Item) -> Option<El> {
    let server = item.server.as_ref()?;
    let settings = {
        let id = item.id.clone();
        move |app: &mut Main, _: &mut Tx| app.plugins.dialog = Some(Ask::Server(id.clone(), Open::Settings))
    };
    let picture = &icons::FA_MOBILE_SCREEN;
    if server.on.is_some() {
        let id = item.id.clone();
        let devices = Action::new("devices", t::server::devices(), settings);
        let stop = Action::new("stop", t::server::stop(), move |app: &mut Main, _: &mut Tx| app.stop_server(&id));
        let text = t::server::on(server.clients as u64);
        return Some(list::remark("server", picture, theme::ink(), text, [devices, stop], page));
    }
    let why = explain(server.problem.as_ref()?);
    let see = Action::new("devices", t::plugins::settings(), settings);
    Some(list::remark("server", picture, theme::caution(), why, [see], page))
}

impl Plugins {
    /// How many are open to phones now.
    pub fn serving(&self) -> u64 {
        let on = |item: &&Item| item.server.as_ref().is_some_and(|server| server.on.is_some());
        self.items.iter().filter(on).count() as u64
    }
}

impl Main {
    /// Opens the question. `waits` is kept until it is answered.
    pub(super) fn ask_to_serve(&mut self, id: &str, waits: Option<Sender<()>>) {
        let Some(store) = self.plugins.store.clone() else { return };
        let (own, id) = (id.to_string(), id.to_string());
        let look = move || {
            let networks = store.networks();
            let saved = store.list().into_iter().find(|item| item.id == own).and_then(|item| item.server);
            let saved = saved.map(|server| server.saved).unwrap_or_default();
            let last = saved.address.filter(|last| networks.iter().any(|own| own.address == *last));
            let address = last.or_else(|| networks.first().map(|own| own.address));
            let port = address.map(|address| store.suggested_port(&own, address));
            (networks, address, port, saved)
        };
        self.run(look, move |app, (networks, address, port, saved), _| {
            let port = port.map(|port| port.to_string()).unwrap_or_default();
            let start = Start {
                networks,
                address,
                port: TextEdit::new(port),
                with_app: saved.with_app,
                telemetry: saved.telemetry,
                busy: false,
                problem: None,
                _waits: waits,
            };
            app.plugins.dialog = Some(Ask::Server(id, Open::Start(Box::new(start))));
        });
    }

    /// The list with what is open, from any page.
    pub fn show_serving(&mut self, tx: &mut Tx) {
        if self.localization.advanced.is_some() {
            self.close_classes();
        }
        if let Some(full) = self.plugins.full.clone() {
            self.leaves(&full, Leave::Serving, tx);
            return;
        }
        self.open(Tab::Plugins);
    }

    fn start_server(&mut self, _: &mut Tx) {
        let Some(store) = self.plugins.store.clone() else { return };
        let Some(Ask::Server(id, Open::Start(start))) = &mut self.plugins.dialog else { return };
        let Some((address, port)) = start.address.zip(port(&start.port.text)) else { return };
        (start.busy, start.problem) = (true, None);
        let choice = Choice { address, port, with_app: start.with_app, telemetry: start.telemetry };
        let (own, id) = (id.clone(), id.clone());
        self.run(
            move || store.start_server(&own, choice).map(|()| has_devices(&store, &own)),
            move |app, started, _| {
                let Some(Ask::Server(asked, Open::Start(start))) = &mut app.plugins.dialog else { return };
                // Another one is asked about by now.
                if *asked != id || !start.busy {
                    return;
                }
                match started {
                    // Without a device there is nothing else to do.
                    Ok(false) => app.pair(&id),
                    Ok(true) => close(app),
                    Err(problem) => (start.busy, start.problem) = (false, Some(explain(&problem))),
                }
            },
        );
    }

    fn stop_server(&mut self, id: &str) {
        let id = id.to_string();
        self.change_plugins(move |store| {
            store.stop_server(&id);
            Ok(())
        });
    }

    /// Opens the dialog that lets a device in, with a new code.
    pub(super) fn pair(&mut self, id: &str) {
        let Some(pairing) = self.plugins.store.as_ref().map(|store| store.pair(id)) else { return };
        match pairing {
            Ok(pairing) => {
                let code = Code { picture: qr(&pairing.url), pairing };
                self.plugins.dialog = Some(Ask::Server(id.into(), Open::Pair(Box::new(code))));
            }
            Err(PairProblem::Full) => {
                self.notice = Some(t::server::full().into());
                self.plugins.dialog = Some(Ask::Server(id.into(), Open::Settings));
            }
            Err(PairProblem::Off) => self.notice = Some(t::server::off().into()),
        }
    }
}

fn has_devices(store: &Store, id: &str) -> bool {
    let item = store.list().into_iter().find(|item| item.id == id);
    item.and_then(|item| item.server).is_some_and(|server| !server.saved.devices.is_empty())
}

impl host::Host {
    /// Waits until the question is answered, whatever the answer.
    pub(super) fn ask_to_serve(&self, plugin: &str) {
        let (waits, answered) = std::sync::mpsc::channel::<()>();
        let plugin = plugin.to_string();
        self.do_later(move |app, _| app.ask_to_serve(&plugin, Some(waits)));
        let _ = answered.recv();
    }

    /// In the app's language, for who isn't paired yet.
    pub(super) fn words_for_pairing(language: String) -> PairingTexts {
        PairingTexts {
            language,
            title: t::server::page_title().into(),
            hint: t::server::page_hint().into(),
            button: t::server::page_button().into(),
            wrong: t::server::page_wrong().into(),
            closed: t::server::page_closed().into(),
            wait: t::server::page_wait().into(),
            offline: t::server::page_offline().into(),
            landing: LandingTexts {
                title: t::server::landing_title().into(),
                // Put in on the page.
                why: t::server::landing_why("{address}"),
                safari: t::server::landing_safari().into(),
                chrome: t::server::landing_chrome().into(),
                firefox: t::server::landing_firefox().into(),
                inside: t::server::landing_inside().into(),
                others: t::server::landing_others().into(),
                button: t::server::landing_button().into(),
            },
        }
    }
}
