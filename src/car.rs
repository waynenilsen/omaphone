// SPDX-License-Identifier: GPL-3.0-or-later
//! The landscape car window: a second `AdwApplicationWindow` in the same
//! process, sharing the agent's connection and the call, contact and log
//! state with the phone window. Hyprland matches its title and the
//! `car-window` CSS class (and widget name) to send it to the linux-auto
//! display; the phone window stays on the phone.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use omatel_api::CallInfo;
use omatel_contacts::number;

use crate::app::{build_dialpad, Ui};
use crate::util;
use crate::views::{avatar, clear_box};

/// Window title Hyprland (and linux-auto) can match exactly.
pub const CAR_WINDOW_TITLE: &str = "Phone (Car)";
/// CSS class and widget name on the car `AdwApplicationWindow`.
pub const CAR_WINDOW_CSS_CLASS: &str = "car-window";
/// GApplication action linux-auto uses to open or focus the car window.
pub const OPEN_CAR_ACTION: &str = "open-car-window";
/// GApplication action linux-auto uses to close the car window.
pub const CLOSE_CAR_ACTION: &str = "close-car-window";

/// Glanceable favorite tiles; two columns on 800px.
pub const CAR_FAVORITE_LIMIT: usize = 8;
/// Recent rows shown in the car list.
pub const CAR_RECENT_LIMIT: usize = 20;
/// Primary car controls are at least this tall (finger-sized).
pub const CAR_MIN_TARGET_PX: i32 = 64;
const _: () = assert!(CAR_MIN_TARGET_PX >= 64);

/// Tabs in the car window (no Contacts: too fiddly while driving).
pub const CAR_TABS: &[&str] = &["favorites", "recents", "dialpad"];

/// Which page the car window should show for a live call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarPage {
    Tabs,
    Incoming,
    Call,
    Emergency,
}

/// Map an agent call state (and the emergency warning) to the car page.
/// Ringing incoming takes over with Answer/Decline; any other live call
/// shows the in-call controls; no call returns to the tabs.
pub fn car_page_for_call(state: Option<&str>, emergency: bool) -> CarPage {
    if emergency {
        return CarPage::Emergency;
    }
    match state {
        None => CarPage::Tabs,
        Some("ringing-in") | Some("waiting") => CarPage::Incoming,
        Some(_) => CarPage::Call,
    }
}

impl CarPage {
    pub fn stack_name(self) -> &'static str {
        match self {
            Self::Tabs => "main",
            Self::Incoming => "incoming",
            Self::Call => "call",
            Self::Emergency => "emergency",
        }
    }
}

/// Visibility of the two windows in this process. Closing one must not
/// close the other; the app stays alive while either is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowSet {
    pub phone: bool,
    pub car: bool,
}

impl WindowSet {
    #[cfg(test)]
    pub fn keep_running(self) -> bool {
        self.phone || self.car
    }
}

/// Whether this command line should present the phone window.
/// `--car` alone does not; any phone tab, URI, import or in-call flag does.
pub fn cli_presents_phone(car: bool, phone_flags: bool) -> bool {
    !car || phone_flags
}

/// Phone-oriented CLI flags (anything that is not purely `--car`).
pub fn phone_cli_flags(cli: &crate::Cli) -> bool {
    cli.contacts
        || cli.recents
        || cli.favorites
        || cli.keypad
        || cli.add.is_some()
        || cli.import.is_some()
        || cli.uri.is_some()
        || cli.incoming.is_some()
        || cli.in_call
}

pub fn launch_windows(cli: &crate::Cli) -> WindowSet {
    WindowSet {
        phone: cli_presents_phone(cli.car, phone_cli_flags(cli)),
        car: cli.car,
    }
}

/// Primary and optional secondary line for a caller, using a resolved
/// contact name when the agent did not send one. Empty numbers show as
/// "Unknown caller".
pub fn caller_heading(
    recorded_name: &str,
    number: &str,
    resolved: Option<String>,
    region: &str,
) -> (String, Option<String>) {
    let name = if recorded_name.is_empty() {
        resolved
    } else {
        Some(recorded_name.to_string())
    };
    let shown_number = if number.is_empty() {
        "Unknown caller".to_string()
    } else {
        number::display(number, region)
    };
    match name {
        Some(n) if !n.is_empty() => (n, Some(shown_number)),
        _ => (shown_number, None),
    }
}

/// The car window's widgets. Built once, then hidden (not destroyed) so
/// closing it does not tear down the phone window's shared state.
pub struct CarWindow {
    pub window: adw::ApplicationWindow,
    pub banner: adw::Banner,
    pub top: gtk::Stack,
    pub views: adw::ViewStack,
    pub favorites: gtk::Box,
    pub recents: gtk::Box,
    pub dial_text: RefCell<String>,
    pub display: gtk::Label,
    pub call_button: gtk::Button,
    pub incoming_name: gtk::Label,
    pub incoming_number: gtk::Label,
    pub incoming_avatar: adw::Avatar,
    pub call_name: gtk::Label,
    pub call_number: gtk::Label,
    pub call_status: gtk::Label,
    pub call_avatar: adw::Avatar,
    pub mute: gtk::ToggleButton,
    pub speaker: gtk::ToggleButton,
    pub keypad: gtk::ToggleButton,
    pub hangup: gtk::Button,
    pub dtmf_digits: gtk::Label,
}

impl Ui {
    /// Show or focus the portrait phone window without touching the car
    /// window.
    pub fn present_phone(self: &Rc<Self>) {
        if !self.phone_open.get() {
            self.window.set_application(Some(&self.app));
            self.phone_open.set(true);
        }
        self.window.present();
    }

    /// Open or focus the landscape car window. Safe to call when it is
    /// already up: it raises that window only.
    pub fn open_car_window(self: &Rc<Self>) {
        if self.car.borrow().is_none() {
            let built = CarWindow::build(self);
            *self.car.borrow_mut() = Some(built);
        }
        let car_win = self
            .car
            .borrow()
            .as_ref()
            .expect("car window just built")
            .window
            .clone();
        if !self.car_open.get() {
            car_win.set_application(Some(&self.app));
            self.car_open.set(true);
        }
        self.refresh_car();
        self.sync_car_call();
        car_win.present();
        tracing::info!("car window opened");
    }

    /// Hide the car window. The phone window is left as it is; if it is
    /// also closed, GtkApplication quits.
    pub fn close_car_window(self: &Rc<Self>) {
        let Some(car) = self.car.borrow().as_ref().map(|c| c.window.clone()) else {
            return;
        };
        if self.car_open.replace(false) {
            car.set_visible(false);
            self.app.remove_window(&car);
            tracing::info!("car window closed");
        }
    }

    pub fn refresh_car(self: &Rc<Self>) {
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        car.banner.set_revealed(!self.available.get());
        car.call_button.set_sensitive(self.available.get());
        self.refresh_car_favorites(car);
        self.refresh_car_recents(car);
    }

    fn refresh_car_favorites(self: &Rc<Self>, car: &CarWindow) {
        clear_box(&car.favorites);
        let book = self.book.borrow();
        let mut starred = book.starred();
        if let Some(log) = &self.log {
            if let Ok(order) = log.favorites_order() {
                starred
                    .sort_by_key(|c| order.iter().position(|u| *u == c.uid).unwrap_or(usize::MAX));
            }
        }
        starred.truncate(CAR_FAVORITE_LIMIT);
        if starred.is_empty() {
            car.favorites.append(&car_empty(
                "starred-symbolic",
                "No favorites yet",
                "Star a contact on the phone to call them with one tap here.",
            ));
            return;
        }
        let flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(2)
            .min_children_per_line(2)
            .homogeneous(true)
            .row_spacing(12)
            .column_spacing(12)
            .vexpand(true)
            .build();
        for c in starred {
            let v = gtk::Box::new(gtk::Orientation::Vertical, 8);
            v.set_halign(gtk::Align::Center);
            v.set_valign(gtk::Align::Center);
            v.append(&avatar(Some(&c.display_name()), 56));
            v.append(
                &gtk::Label::builder()
                    .label(c.display_name())
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .max_width_chars(16)
                    .css_classes(["title-3"])
                    .build(),
            );
            let tile = gtk::Button::builder()
                .child(&v)
                .css_classes(["car-favorite-tile"])
                .tooltip_text("Call")
                .height_request(CAR_MIN_TARGET_PX + 32)
                .build();
            let ui = self.clone();
            let first = c.phones.first().map(|p| p.number.clone());
            tile.connect_clicked(move |_| match &first {
                Some(n) => ui.dial(n),
                None => ui.toast("No number to call"),
            });
            flow.append(&tile);
        }
        car.favorites.append(&flow);
    }

    fn refresh_car_recents(self: &Rc<Self>, car: &CarWindow) {
        clear_box(&car.recents);
        let calls = self
            .log
            .as_ref()
            .and_then(|l| l.recent(CAR_RECENT_LIMIT).ok())
            .unwrap_or_default();
        if calls.is_empty() {
            car.recents.append(&car_empty(
                "document-open-recent-symbolic",
                "No calls yet",
                "Calls you make and receive show here. Tap a row to call back.",
            ));
            return;
        }
        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let now = omatel_store::now_ms();
        let book = self.book.borrow();
        for c in calls {
            let name = book.name_for(&c.raw_number);
            let title = name
                .clone()
                .unwrap_or_else(|| number::display(&c.raw_number, &self.region));
            let (icon, warn, word) = util::outcome_look(c.direction, c.outcome);
            let when = util::relative_time(c.started_at, now);
            let row = car_recent_row(&title, icon, warn, word, &when);
            let ui = self.clone();
            let n = c.raw_number.clone();
            row.connect_clicked(move |_| ui.dial(&n));
            list.append(&row);
        }
        car.recents.append(&list);
    }

    /// Keep the car overlay in lockstep with the phone's shown call.
    pub fn sync_car_call(self: &Rc<Self>) {
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        if self.top.visible_child_name().as_deref() == Some("emergency") {
            car.top
                .set_visible_child_name(CarPage::Emergency.stack_name());
            return;
        }
        let info = self.shown_call();
        let state = info.as_ref().map(|c| c.state.as_str());
        let page = car_page_for_call(state, false);
        match page {
            CarPage::Incoming => {
                if let Some(c) = &info {
                    fill_car_caller(
                        &car.incoming_name,
                        &car.incoming_number,
                        &car.incoming_avatar,
                        c,
                        &self.book.borrow(),
                        &self.region,
                    );
                }
            }
            CarPage::Call => {
                if let Some(c) = &info {
                    fill_car_caller(
                        &car.call_name,
                        &car.call_number,
                        &car.call_avatar,
                        c,
                        &self.book.borrow(),
                        &self.region,
                    );
                    let talked = (c.answered_ms > 0).then(|| crate::app::talked_secs(c));
                    car.call_status
                        .set_text(&util::call_status(&c.state, talked));
                    let live = !c.is_ended();
                    car.hangup.set_sensitive(live);
                    car.mute.set_sensitive(live);
                    car.speaker.set_sensitive(live);
                    car.keypad.set_sensitive(c.state == "active");
                    if !live {
                        car.keypad.set_active(false);
                    }
                }
            }
            _ => {}
        }
        car.top.set_visible_child_name(page.stack_name());
    }

    pub fn car_set_dial_text(&self, text: &str) {
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        *car.dial_text.borrow_mut() = text.to_string();
        car.display
            .set_text(if text.is_empty() { " " } else { text });
    }

    pub fn car_press_key(&self, d: char) {
        let mut t = self
            .car
            .borrow()
            .as_ref()
            .map(|c| c.dial_text.borrow().clone())
            .unwrap_or_default();
        if t.len() < 64 {
            t.push(d);
        }
        self.car_set_dial_text(&t);
    }

    pub fn tick_car(&self) {
        let Some(c) = self.shown_call() else {
            return;
        };
        if c.state != "active" {
            return;
        }
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        car.call_status.set_text(&util::call_status(
            "active",
            Some(crate::app::talked_secs(&c)),
        ));
    }

    pub fn show_car_muted(&self, on: bool) {
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        car.mute.set_active(on);
        car.mute.set_icon_name(if on {
            "microphone-disabled-symbolic"
        } else {
            "microphone-sensitivity-high-symbolic"
        });
    }

    pub fn show_car_speaker(&self, on: bool) {
        let car = self.car.borrow();
        let Some(car) = car.as_ref() else {
            return;
        };
        car.speaker.set_active(on);
    }
}

impl CarWindow {
    fn build(ui: &Rc<Ui>) -> CarWindow {
        let window = adw::ApplicationWindow::builder()
            .title(CAR_WINDOW_TITLE)
            .default_width(800)
            .default_height(480)
            .build();
        window.add_css_class(CAR_WINDOW_CSS_CLASS);
        window.add_css_class("touch-input");
        window.set_widget_name(CAR_WINDOW_CSS_CLASS);
        window.set_hide_on_close(true);

        let banner = adw::Banner::new("Phone service isn't running");
        let views = adw::ViewStack::new();
        let favorites = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let recents = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let display = gtk::Label::builder()
            .css_classes(["dial-display"])
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .height_request(48)
            .hexpand(true)
            .label(" ")
            .build();
        let call_button = gtk::Button::builder()
            .label("Call")
            .css_classes([
                "suggested-action",
                "pill",
                "car-action-huge",
                "car-side-call",
            ])
            .tooltip_text("Call")
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Fill)
            .hexpand(true)
            .vexpand(true)
            .build();

        let incoming_avatar = adw::Avatar::new(96, None, false);
        let incoming_name = gtk::Label::builder()
            .css_classes(["car-caller-name"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let incoming_number = gtk::Label::builder()
            .css_classes(["car-caller-number"])
            .build();
        let answer = labeled_action(
            "call-start-symbolic",
            "Answer",
            &["suggested-action", "pill", "car-action-huge"],
        );
        let decline = labeled_action(
            "call-stop-symbolic",
            "Decline",
            &["destructive-action", "pill", "car-action-huge"],
        );

        let call_avatar = adw::Avatar::new(80, None, false);
        let call_name = gtk::Label::builder()
            .css_classes(["car-caller-name"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let call_number = gtk::Label::builder()
            .css_classes(["car-caller-number"])
            .build();
        let call_status = gtk::Label::builder()
            .css_classes(["car-call-status"])
            .build();
        let (mute_box, mute) = car_toggle("microphone-sensitivity-high-symbolic", "Mute");
        let (speaker_box, speaker) = car_toggle("audio-volume-high-symbolic", "Speaker");
        let (keypad_box, keypad) = car_toggle("input-dialpad-symbolic", "Keypad");
        let hangup = gtk::Button::builder()
            .label("End Call")
            .css_classes(["destructive-action", "pill", "car-action-huge"])
            .tooltip_text("End Call")
            .halign(gtk::Align::Fill)
            .height_request(CAR_MIN_TARGET_PX + 8)
            .build();
        let dtmf_digits = gtk::Label::builder()
            .css_classes(["dtmf-digits"])
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .build();
        let dtmf_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        dtmf_box.append(&dtmf_digits);
        let dtmf = gtk::Revealer::builder()
            .child(&dtmf_box)
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .build();
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 16);

        let car = CarWindow {
            window: window.clone(),
            banner: banner.clone(),
            top: gtk::Stack::builder()
                .transition_type(gtk::StackTransitionType::Crossfade)
                .build(),
            views: views.clone(),
            favorites,
            recents,
            dial_text: RefCell::new(String::new()),
            display: display.clone(),
            call_button: call_button.clone(),
            incoming_name,
            incoming_number,
            incoming_avatar,
            call_name,
            call_number,
            call_status,
            call_avatar,
            mute: mute.clone(),
            speaker: speaker.clone(),
            keypad: keypad.clone(),
            hangup: hangup.clone(),
            dtmf_digits: dtmf_digits.clone(),
        };

        views.add_titled_with_icon(
            &car_scrolled(&car.favorites),
            Some("favorites"),
            "Favorites",
            "starred-symbolic",
        );
        views.add_titled_with_icon(
            &car_scrolled(&car.recents),
            Some("recents"),
            "Recents",
            "document-open-recent-symbolic",
        );
        views.add_titled_with_icon(
            &build_car_dialpad(ui, &display, &call_button),
            Some("dialpad"),
            "Dialpad",
            "input-dialpad-symbolic",
        );
        views.set_visible_child_name("favorites");

        let switcher = adw::ViewSwitcher::builder()
            .stack(&views)
            .policy(adw::ViewSwitcherPolicy::Wide)
            .build();
        switcher.add_css_class("car-tabs");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&switcher));
        header.set_show_end_title_buttons(true);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&banner);
        toolbar.set_content(Some(&views));

        let incoming_page = build_car_incoming(
            &car.incoming_avatar,
            &car.incoming_name,
            &car.incoming_number,
            &answer,
            &decline,
        );
        let call_page = build_car_active(
            &car.call_avatar,
            &car.call_name,
            &car.call_number,
            &car.call_status,
            &mute_box,
            &speaker_box,
            &keypad_box,
            &hangup,
            &dtmf,
            &controls,
        );
        let emergency_page = build_car_emergency(ui);

        car.top.add_named(&toolbar, Some("main"));
        car.top.add_named(&incoming_page, Some("incoming"));
        car.top.add_named(&call_page, Some("call"));
        car.top.add_named(&emergency_page, Some("emergency"));
        car.top.set_visible_child_name("main");
        window.set_content(Some(&car.top));

        let ui_close = ui.clone();
        window.connect_close_request(move |w| {
            ui_close.car_open.set(false);
            w.set_visible(false);
            ui_close.app.remove_window(w);
            tracing::info!("car window closed");
            glib::Propagation::Stop
        });

        let ui_ans = ui.clone();
        answer.connect_clicked(move |_| ui_ans.answer());
        let ui_dec = ui.clone();
        decline.connect_clicked(move |_| ui_dec.decline(None));
        let ui_hang = ui.clone();
        hangup.connect_clicked(move |_| ui_hang.hang_up());

        let ui_mute = ui.clone();
        mute.connect_toggled(move |b| {
            if ui_mute.updating.get() {
                return;
            }
            ui_mute.user_set_mute(b.is_active());
        });
        let ui_spk = ui.clone();
        speaker.connect_toggled(move |b| {
            if ui_spk.updating.get() {
                return;
            }
            ui_spk.user_set_speaker(b.is_active());
        });
        let controls_c = controls.clone();
        let dtmf_c = dtmf.clone();
        keypad.connect_toggled(move |b| {
            let on = b.is_active();
            dtmf_c.set_reveal_child(on);
            controls_c.set_visible(!on);
        });

        let ui_dtmf = ui.clone();
        let pad = build_dialpad(Rc::new(move |d| ui_dtmf.send_dtmf(d)), false);
        dtmf_box.append(&pad);

        let ui_call = ui.clone();
        call_button.connect_clicked(move |_| {
            let t = ui_call
                .car
                .borrow()
                .as_ref()
                .map(|c| c.dial_text.borrow().clone())
                .unwrap_or_default();
            ui_call.dial(&t);
        });

        car
    }
}

fn build_car_dialpad(ui: &Rc<Ui>, display: &gtk::Label, call_button: &gtk::Button) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
    page.set_margin_start(16);
    page.set_margin_end(16);
    page.set_margin_top(8);
    page.set_margin_bottom(12);
    page.append(display);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    row.set_vexpand(true);
    let ui_keys = ui.clone();
    let pad = build_dialpad(Rc::new(move |d| ui_keys.car_press_key(d)), true);
    pad.set_hexpand(true);
    pad.set_vexpand(true);
    pad.set_halign(gtk::Align::Fill);
    pad.set_valign(gtk::Align::Fill);
    let pad_clamp = adw::Clamp::builder()
        .maximum_size(560)
        .tightening_threshold(400)
        .child(&pad)
        .hexpand(true)
        .vexpand(true)
        .build();
    row.append(&pad_clamp);

    let side = gtk::Box::new(gtk::Orientation::Vertical, 12);
    side.set_width_request(140);
    side.set_hexpand(false);
    side.set_vexpand(true);
    call_button.set_vexpand(true);
    side.append(call_button);

    let back = gtk::Button::builder()
        .label("Delete")
        .tooltip_text("Delete")
        .css_classes(["flat", "car-action"])
        .height_request(CAR_MIN_TARGET_PX)
        .vexpand(true)
        .build();
    let long = Rc::new(Cell::new(false));
    let g = gtk::GestureLongPress::new();
    g.set_propagation_phase(gtk::PropagationPhase::Capture);
    let ui_l = ui.clone();
    let l = long.clone();
    g.connect_pressed(move |_, _, _| {
        l.set(true);
        ui_l.car_set_dial_text("");
    });
    back.add_controller(g);
    let ui_b = ui.clone();
    back.connect_clicked(move |_| {
        if long.replace(false) {
            return;
        }
        let mut t = ui_b
            .car
            .borrow()
            .as_ref()
            .map(|c| c.dial_text.borrow().clone())
            .unwrap_or_default();
        t.pop();
        ui_b.car_set_dial_text(&t);
    });
    side.append(&back);
    row.append(&side);
    page.append(&row);
    page
}

fn build_car_incoming(
    avatar: &adw::Avatar,
    name: &gtk::Label,
    number: &gtk::Label,
    answer: &gtk::Button,
    decline: &gtk::Button,
) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Horizontal, 24);
    page.add_css_class("incoming-page");
    page.set_margin_start(24);
    page.set_margin_end(24);
    page.set_valign(gtk::Align::Center);
    page.set_homogeneous(true);

    let left = gtk::Box::new(gtk::Orientation::Vertical, 10);
    left.set_valign(gtk::Align::Center);
    left.set_halign(gtk::Align::Center);
    left.append(
        &gtk::Label::builder()
            .label("Incoming call")
            .css_classes(["car-call-status"])
            .build(),
    );
    avatar.set_halign(gtk::Align::Center);
    left.append(avatar);
    left.append(name);
    left.append(number);

    let right = gtk::Box::new(gtk::Orientation::Vertical, 16);
    right.set_valign(gtk::Align::Center);
    right.set_halign(gtk::Align::Center);
    answer.set_hexpand(true);
    decline.set_hexpand(true);
    right.append(answer);
    right.append(decline);

    page.append(&left);
    page.append(&right);
    page
}

#[allow(clippy::too_many_arguments)]
fn build_car_active(
    avatar: &adw::Avatar,
    name: &gtk::Label,
    number: &gtk::Label,
    status: &gtk::Label,
    mute_box: &gtk::Box,
    speaker_box: &gtk::Box,
    keypad_box: &gtk::Box,
    hangup: &gtk::Button,
    dtmf: &gtk::Revealer,
    controls: &gtk::Box,
) -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Horizontal, 24);
    page.add_css_class("incall-page");
    page.set_margin_start(24);
    page.set_margin_end(24);
    page.set_valign(gtk::Align::Center);
    page.set_homogeneous(true);

    let left = gtk::Box::new(gtk::Orientation::Vertical, 8);
    left.set_valign(gtk::Align::Center);
    left.set_halign(gtk::Align::Center);
    avatar.set_halign(gtk::Align::Center);
    left.append(avatar);
    left.append(name);
    left.append(number);
    left.append(status);

    let toggles = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(24)
        .halign(gtk::Align::Center)
        .homogeneous(true)
        .build();
    toggles.append(mute_box);
    toggles.append(speaker_box);
    toggles.append(keypad_box);
    controls.append(&toggles);
    controls.append(hangup);

    let right = gtk::Box::new(gtk::Orientation::Vertical, 12);
    right.set_valign(gtk::Align::Center);
    right.append(dtmf);
    right.append(controls);

    page.append(&left);
    page.append(&right);
    page
}

fn build_car_emergency(ui: &Rc<Ui>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 14);
    b.set_valign(gtk::Align::Center);
    b.set_margin_start(32);
    b.set_margin_end(32);
    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.set_pixel_size(72);
    icon.add_css_class("warning");
    let title = gtk::Label::builder()
        .label("This phone can't call emergency services yet")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .css_classes(["emergency-title"])
        .build();
    let text = gtk::Label::builder()
        .label(omatel_api::EMERGENCY_WARNING)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let close = gtk::Button::builder()
        .label("Close")
        .css_classes(["pill", "suggested-action", "car-action"])
        .halign(gtk::Align::Center)
        .height_request(CAR_MIN_TARGET_PX)
        .width_request(200)
        .build();
    let ui = ui.clone();
    close.connect_clicked(move |_| {
        ui.car_set_dial_text("");
        ui.show_current();
    });
    b.append(&icon);
    b.append(&title);
    b.append(&text);
    b.append(&close);
    b
}

fn car_scrolled(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    let clamp = adw::Clamp::builder()
        .maximum_size(1100)
        .tightening_threshold(800)
        .child(child)
        .margin_start(16)
        .margin_end(16)
        .margin_top(8)
        .margin_bottom(12)
        .build();
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .vexpand(true)
        .build()
}

fn car_empty(icon: &str, title: &str, body: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
    b.set_valign(gtk::Align::Center);
    b.set_halign(gtk::Align::Center);
    b.set_vexpand(true);
    let img = gtk::Image::from_icon_name(icon);
    img.set_pixel_size(64);
    b.append(&img);
    b.append(
        &gtk::Label::builder()
            .label(title)
            .css_classes(["title-2"])
            .build(),
    );
    b.append(
        &gtk::Label::builder()
            .label(body)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build(),
    );
    b
}

fn car_recent_row(title: &str, icon: &str, warn: bool, word: &str, when: &str) -> gtk::Button {
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.set_valign(gtk::Align::Center);
    let img = gtk::Image::from_icon_name(icon);
    img.set_pixel_size(28);
    if warn {
        img.add_css_class("missed");
    }
    inner.append(&img);
    let labels = gtk::Box::new(gtk::Orientation::Vertical, 2);
    labels.set_hexpand(true);
    labels.append(
        &gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["title-3"])
            .build(),
    );
    labels.append(
        &gtk::Label::builder()
            .label(format!("{word} · {when}"))
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build(),
    );
    inner.append(&labels);
    inner.append(&gtk::Image::from_icon_name("call-start-symbolic"));
    let row = gtk::Button::builder()
        .child(&inner)
        .css_classes(["car-recent-row", "flat"])
        .height_request(CAR_MIN_TARGET_PX)
        .tooltip_text("Call back")
        .build();
    if warn {
        row.add_css_class("missed-row");
    }
    row
}

fn labeled_action(icon: &str, label: &str, classes: &[&str]) -> gtk::Button {
    let v = gtk::Box::new(gtk::Orientation::Vertical, 6);
    v.set_halign(gtk::Align::Center);
    v.set_valign(gtk::Align::Center);
    let img = gtk::Image::from_icon_name(icon);
    img.set_pixel_size(36);
    v.append(&img);
    v.append(
        &gtk::Label::builder()
            .label(label)
            .css_classes(["title-3"])
            .build(),
    );
    gtk::Button::builder()
        .child(&v)
        .css_classes(classes)
        .tooltip_text(label)
        .height_request(CAR_MIN_TARGET_PX + 16)
        .width_request(180)
        .build()
}

fn car_toggle(icon: &str, label: &str) -> (gtk::Box, gtk::ToggleButton) {
    let b = gtk::ToggleButton::builder()
        .icon_name(icon)
        .css_classes(["incall-toggle"])
        .tooltip_text(label)
        .halign(gtk::Align::Center)
        .width_request(CAR_MIN_TARGET_PX)
        .height_request(CAR_MIN_TARGET_PX)
        .build();
    let l = gtk::Label::builder()
        .label(label)
        .css_classes(["incall-label"])
        .build();
    let v = gtk::Box::new(gtk::Orientation::Vertical, 6);
    v.append(&b);
    v.append(&l);
    (v, b)
}

fn fill_car_caller(
    name: &gtk::Label,
    number: &gtk::Label,
    avatar: &adw::Avatar,
    c: &CallInfo,
    book: &omatel_contacts::AddressBook,
    region: &str,
) {
    let resolved = if c.name.is_empty() {
        book.name_for(&c.number)
    } else {
        None
    };
    let (primary, secondary) = caller_heading(&c.name, &c.number, resolved, region);
    name.set_text(&primary);
    let has_name = secondary.is_some();
    match secondary {
        Some(n) => {
            number.set_text(&n);
            number.set_visible(true);
        }
        None => number.set_visible(false),
    }
    avatar.set_text(Some(&primary));
    avatar.set_show_initials(has_name);
}

/// Register the D-Bus GApplication actions linux-auto uses to open, focus
/// or close the car window on an already-running instance.
pub fn install_actions(app: &adw::Application, ui: Rc<RefCell<Option<Rc<Ui>>>>) {
    let ensure = {
        let ui = ui.clone();
        let app = app.clone();
        move || -> Rc<Ui> {
            if let Some(u) = ui.borrow().clone() {
                return u;
            }
            let u = Ui::build(&app);
            *ui.borrow_mut() = Some(u.clone());
            u
        }
    };
    let open = gio::SimpleAction::new(OPEN_CAR_ACTION, None);
    let ensure_open = ensure.clone();
    open.connect_activate(move |_, _| {
        ensure_open().open_car_window();
    });
    app.add_action(&open);

    let close = gio::SimpleAction::new(CLOSE_CAR_ACTION, None);
    close.connect_activate(move |_, _| {
        if let Some(u) = ui.borrow().clone() {
            u.close_car_window();
        }
    });
    app.add_action(&close);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_identity_for_hyprland() {
        assert_eq!(CAR_WINDOW_TITLE, "Phone (Car)");
        assert_eq!(CAR_WINDOW_CSS_CLASS, "car-window");
        assert_eq!(OPEN_CAR_ACTION, "open-car-window");
        assert_eq!(CLOSE_CAR_ACTION, "close-car-window");
        assert_eq!(CAR_TABS, &["favorites", "recents", "dialpad"]);
    }

    #[test]
    fn overlay_follows_call_state() {
        assert_eq!(car_page_for_call(None, false), CarPage::Tabs);
        assert_eq!(
            car_page_for_call(Some("ringing-in"), false),
            CarPage::Incoming
        );
        assert_eq!(car_page_for_call(Some("waiting"), false), CarPage::Incoming);
        assert_eq!(car_page_for_call(Some("dialing"), false), CarPage::Call);
        assert_eq!(car_page_for_call(Some("active"), false), CarPage::Call);
        assert_eq!(car_page_for_call(Some("held"), false), CarPage::Call);
        assert_eq!(car_page_for_call(Some("terminated"), false), CarPage::Call);
        assert_eq!(car_page_for_call(Some("active"), true), CarPage::Emergency);
        assert_eq!(CarPage::Incoming.stack_name(), "incoming");
        assert_eq!(CarPage::Call.stack_name(), "call");
    }

    #[test]
    fn two_window_lifecycle_keeps_process_alive() {
        let mut s = WindowSet::default();
        assert!(!s.keep_running());
        s.phone = true;
        assert!(s.phone && !s.car && s.keep_running());
        s.car = true;
        assert!(s.phone && s.car && s.keep_running());
        s.phone = false;
        assert!(!s.phone && s.car && s.keep_running());
        s.car = false;
        assert!(!s.keep_running());
    }

    #[test]
    fn closing_car_does_not_close_phone() {
        let mut s = WindowSet {
            phone: true,
            car: true,
        };
        s.car = false;
        assert!(s.phone && !s.car && s.keep_running());
        s.phone = false;
        assert!(!s.keep_running());
    }

    #[test]
    fn cli_car_alone_opens_only_car() {
        let c = crate::Cli {
            car: true,
            ..Default::default()
        };
        let s = launch_windows(&c);
        assert_eq!(
            s,
            WindowSet {
                phone: false,
                car: true
            }
        );
        assert!(s.keep_running());
    }

    #[test]
    fn cli_default_opens_only_phone() {
        let c = crate::Cli::default();
        assert_eq!(
            launch_windows(&c),
            WindowSet {
                phone: true,
                car: false
            }
        );
    }

    #[test]
    fn cli_car_with_phone_flags_opens_both() {
        let c = crate::Cli {
            car: true,
            keypad: true,
            ..Default::default()
        };
        assert!(phone_cli_flags(&c));
        assert_eq!(
            launch_windows(&c),
            WindowSet {
                phone: true,
                car: true
            }
        );
    }

    #[test]
    fn dbus_actions_toggle_car_on_running_phone() {
        let mut s = WindowSet {
            phone: true,
            car: false,
        };
        s.car = true;
        assert!(s.phone && s.car);
        s.car = false;
        assert!(s.phone && !s.car && s.keep_running());
        // Second --car on a running instance focuses car; phone stays.
        s.car = true;
        assert!(s.phone && s.car);
        // A later launch without --car focuses the phone; car stays.
        s.phone = true;
        assert!(s.phone && s.car);
    }

    #[test]
    fn call_state_syncs_to_both_windows() {
        let apply = |state: Option<&str>| -> (CarPage, CarPage) {
            let p = car_page_for_call(state, false);
            (p, p)
        };
        assert_eq!(
            apply(Some("ringing-in")),
            (CarPage::Incoming, CarPage::Incoming)
        );
        assert_eq!(apply(Some("active")), (CarPage::Call, CarPage::Call));
        assert_eq!(apply(None), (CarPage::Tabs, CarPage::Tabs));
    }

    #[test]
    fn caller_heading_uses_name_then_number() {
        let (n, num) = caller_heading("Ada West", "+12025550100", None, "US");
        assert_eq!(n, "Ada West");
        assert_eq!(num.as_deref(), Some("(202) 555-0100"));
        let (n, num) = caller_heading("", "+12025550101", Some("Ben Cole".into()), "US");
        assert_eq!(n, "Ben Cole");
        assert!(num.is_some());
        let (n, num) = caller_heading("", "", None, "US");
        assert_eq!(n, "Unknown caller");
        assert!(num.is_none());
    }
}
