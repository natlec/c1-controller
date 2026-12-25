//! The main window: camera preview, and one row per [`Control`] the selected
//! [`Camera`] reports.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::portal;
use super::preview::{self, Access, Event, Mode, Preview};
use super::tray::{self, Tray};
use crate::camera::{self, Action, Camera, CameraInfo, Control, Group, Kind};
use crate::strings;
use futures_channel::mpsc;
use futures_util::StreamExt;

pub const APP_ID: &str = "io.github.natlec.c1-controller";

/// `.autohide` widgets float on top of the window's content. While the
/// window is collapsed to the preview they fade out unless the pointer or the
/// keyboard focus is inside it.
///
/// The window buttons keep their padding in both states, so that gaining a
/// background when collapsed does not move them.
const CSS: &str = "
.preview { background-color: black; color: white; }
.mirrored { transform: scaleX(-1); }
.floating-controls {
  padding: 3px;
  border-radius: 99px;
  transition: opacity 200ms ease-out, background-color 200ms ease-out;
}
.autohide { transition: opacity 200ms ease-out; }
.collapsed .autohide { opacity: 0; }
.collapsed:hover .autohide,
.collapsed:focus-within .autohide { opacity: 1; }
";

// Legal notices for the About dialog. They match LICENSE and NOTICE.
const COPYRIGHT: &str = "© 2026 Nathan Lecompte";
const C1_TUNE: &str = "c1-tune";
const C1_TUNE_COPYRIGHT: &str = "© 2026 Ryan Kirkman";

/// The window's default width, and the preview height that shows 16:9 video
/// at that width without bars.
const DEFAULT_WIDTH: i32 = 400;
const PREVIEW_HEIGHT: i32 = DEFAULT_WIDTH * 9 / 16;
/// The smallest height the window can have while its settings are shown.
const MIN_HEIGHT: i32 = 420;
/// How long collapsing or expanding the window takes, in milliseconds.
const TRANSITION_MS: u32 = 250;

enum Widget {
    Toggle(adw::SwitchRow),
    Range { row: adw::PreferencesRow, scale: gtk::Scale },
    Choice { row: adw::ComboRow, values: Vec<i64> },
    Action(adw::ActionRow),
}

struct Row {
    id: u32,
    group: Group,
    widget: Widget,
}

/// Whether the preview may reach PipeWire yet.
enum AccessState {
    Unasked,
    /// The camera portal has been asked and has not answered.
    Asking,
    Ready(Rc<Access>),
    /// The portal refused or failed. The text says which.
    Refused(String),
}

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    pages: gtk::Stack,
    camera_list: gtk::DropDown,
    /// The window's content, with the window buttons floating on top.
    root: gtk::Overlay,
    toolbar: adw::ToolbarView,
    /// The preview with the collapse button floating on top.
    preview_overlay: gtk::Overlay,
    preview_area: gtk::Stack,
    picture: gtk::Picture,
    /// Collapses the window to the preview, or expands it again.
    collapse_button: gtk::Button,
    /// Mirrors the preview left to right. Only the picture drawn here is
    /// flipped; the camera's output is not.
    mirror_button: gtk::ToggleButton,
    /// Close, maximize and minimize. They float at the window's top right
    /// corner, over the header bar or, collapsed, over the preview, so they
    /// stay where they are when the header bar goes.
    window_controls: gtk::WindowControls,
    /// Whether the window shows only the preview.
    collapsed: Cell<bool>,
    /// The window's height before it was collapsed.
    expanded_height: Cell<i32>,
    /// The animation of the window's height, while collapsing or expanding.
    transition: RefCell<Option<adw::TimedAnimation>>,
    message: gtk::Label,
    page: adw::PreferencesPage,
    mode_row: adw::ComboRow,
    preview_row: adw::SwitchRow,

    cameras: RefCell<Vec<CameraInfo>>,
    /// The entry of `cameras` that `camera` was opened from.
    current: RefCell<Option<CameraInfo>>,
    camera: RefCell<Option<Box<dyn Camera>>>,
    modes: RefCell<Vec<Mode>>,
    groups: RefCell<Vec<(Group, adw::PreferencesGroup)>>,
    rows: RefCell<Vec<Row>>,
    preview: RefCell<Option<Preview>>,
    /// How the preview reaches PipeWire, once that is settled.
    access: RefCell<AccessState>,
    /// True while widgets are being updated from the camera's state, so their
    /// change handlers do not send the values back. Set through
    /// [`Ui::sync_guard`].
    syncing: Cell<bool>,
    refresh_timer: RefCell<Option<glib::SourceId>>,
    rescan_timer: RefCell<Option<glib::SourceId>>,
    _monitor: RefCell<Option<gio::FileMonitor>>,
    tray: RefCell<Option<Tray>>,
    /// True once quitting has started. Hiding the window then does not mean
    /// "run in the background".
    quitting: Cell<bool>,
    /// Whether the "still running" notification has been shown.
    told: Cell<bool>,
    /// True while one of the camera's own dialogs is open.
    prompting: Cell<bool>,
}

pub fn build(app: &adw::Application) {
    if let Some(display) = gdk::Display::default() {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let ui = Ui::new(app);
    Ui::connect(&ui);
    ui.window.present();
    ui.rescan();
    ui.start_tray(app);

    // Closing the window hides it (`hide_on_close`). The camera is released by
    // the quit action, which also owns the `Ui` until then.
    let keep = RefCell::new(Some(ui));
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate({
        let app = app.clone();
        move |_, _| {
            if let Some(ui) = keep.take() {
                // Dropping the camera can block for a few seconds while the C1
                // is handed back, so hide the window first.
                ui.quitting.set(true);
                ui.window.set_visible(false);
                // The hide is only sent to the compositor when the display
                // connection is flushed, which would otherwise happen after
                // this handler returns.
                WidgetExt::display(&ui.window).flush();
                ui.tray.take();
                ui.preview.take();
                ui.camera.take();
            }
            app.quit();
        }
    });
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
}

/// Sets `Ui::syncing` until dropped.
struct SyncGuard<'a>(&'a Cell<bool>);

impl Drop for SyncGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Disables a scale's built-in scroll handling, so scrolling over it scrolls
/// the page instead of changing the value. Returns the number of scroll
/// controllers disabled.
fn ignore_scrolling(scale: &gtk::Scale) -> usize {
    let controllers = scale.observe_controllers();
    let scrolls = (0..controllers.n_items()).filter_map(|index| {
        controllers.item(index).and_downcast::<gtk::EventControllerScroll>()
    });
    scrolls
        .map(|scroll| scroll.set_propagation_phase(gtk::PropagationPhase::None))
        .count()
}

impl Ui {
    fn new(app: &adw::Application) -> Rc<Self> {
        let camera_list = gtk::DropDown::from_strings(&[]);
        camera_list.set_visible(false);
        camera_list
            .set_tooltip_text(Some(strings::window::CAMERA_LIST_TOOLTIP));

        let menu = gio::Menu::new();
        menu.append(Some(strings::window::MENU_RESET), Some("win.reset"));
        menu.append(Some(strings::window::MENU_RESCAN), Some("win.rescan"));
        menu.append(Some(strings::window::MENU_ABOUT), Some("win.about"));
        menu.append(Some(strings::window::MENU_QUIT), Some("app.quit"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .primary(true)
            .tooltip_text(strings::window::MENU_TOOLTIP)
            .build();

        // The window buttons are not the header bar's own: see
        // `Ui::window_controls`. A spacer of the same width keeps the header
        // bar's other widgets clear of them.
        let window_controls = gtk::WindowControls::builder()
            .side(gtk::PackType::End)
            .valign(gtk::Align::Center)
            .css_classes(["floating-controls", "autohide"])
            .build();
        let controls_area = gtk::Box::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_end(3)
            .build();
        controls_area.append(&window_controls);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        // A desktop can put every window button on the other side.
        for widget in [&controls_area, &spacer] {
            window_controls
                .bind_property("empty", widget, "visible")
                .invert_boolean()
                .sync_create()
                .build();
        }

        let header =
            adw::HeaderBar::builder().show_end_title_buttons(false).build();
        header.pack_start(&camera_list);
        header.pack_end(&spacer);
        header.pack_end(&menu_button);
        let widths = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        widths.add_widget(&spacer);
        widths.add_widget(&controls_area);
        // As tall as the header bar, so the buttons are centred in it.
        let heights = gtk::SizeGroup::new(gtk::SizeGroupMode::Vertical);
        heights.add_widget(&header);
        heights.add_widget(&controls_area);

        let picture = gtk::Picture::builder().can_shrink(true).build();
        let message = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_start(24)
            .margin_end(24)
            .build();
        let preview_area = gtk::Stack::builder()
            .height_request(PREVIEW_HEIGHT)
            .css_classes(["preview"])
            .build();
        preview_area.add_named(&message, Some("message"));
        preview_area.add_named(&picture, Some("picture"));

        let collapse_button = gtk::Button::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_end(12)
            .margin_bottom(12)
            .css_classes(["osd", "circular", "autohide"])
            .visible(false)
            .build();
        let mirror_button = gtk::ToggleButton::builder()
            .icon_name("object-flip-horizontal-symbolic")
            .halign(gtk::Align::Start)
            .valign(gtk::Align::End)
            .margin_start(12)
            .margin_bottom(12)
            .css_classes(["osd", "circular", "autohide"])
            .visible(false)
            .build();
        // The handle makes the preview a place to drag the window by, which
        // is the only one left once the header bar is hidden. Right-clicking
        // it opens the desktop's window menu.
        let handle = gtk::WindowHandle::builder().child(&preview_area).build();
        let preview_overlay = gtk::Overlay::builder()
            .child(&handle)
            .css_classes(["preview-overlay"])
            .build();
        preview_overlay.add_overlay(&collapse_button);
        preview_overlay.add_overlay(&mirror_button);

        let mode_row = adw::ComboRow::builder()
            .title(strings::preview::RESOLUTION)
            .subtitle(strings::preview::RESOLUTION_SUBTITLE)
            .build();
        let preview_row = adw::SwitchRow::builder()
            .title(strings::preview::SWITCH)
            .subtitle(strings::preview::SWITCH_SUBTITLE)
            .active(true)
            .build();
        let video = adw::PreferencesGroup::builder()
            .title(strings::preview::GROUP)
            .build();
        video.add(&mode_row);
        video.add(&preview_row);
        let page = adw::PreferencesPage::new();
        page.set_vexpand(true);
        page.add(&video);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&preview_overlay);
        content.append(&page);

        let retry = gtk::Button::builder()
            .label(strings::window::NO_CAMERA_RETRY)
            .action_name("win.rescan")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("camera-web-symbolic")
            .title(strings::window::NO_CAMERA_TITLE)
            .description(strings::window::NO_CAMERA_DESCRIPTION)
            .child(&retry)
            .build();

        let pages = gtk::Stack::new();
        pages.add_named(&empty, Some("empty"));
        pages.add_named(&content, Some("camera"));

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&pages));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));

        let root = gtk::Overlay::builder().child(&toolbar).build();
        root.add_overlay(&controls_area);

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(strings::APP_NAME)
            .default_width(DEFAULT_WIDTH)
            .default_height(840)
            .width_request(340)
            .height_request(MIN_HEIGHT)
            .hide_on_close(true)
            .content(&root)
            .build();

        Rc::new(Self {
            window,
            toasts,
            pages,
            camera_list,
            root,
            toolbar,
            preview_overlay,
            preview_area,
            picture,
            collapse_button,
            mirror_button,
            window_controls,
            collapsed: Cell::new(false),
            expanded_height: Cell::new(0),
            transition: RefCell::default(),
            message,
            page,
            mode_row,
            preview_row,
            cameras: RefCell::default(),
            current: RefCell::default(),
            camera: RefCell::default(),
            modes: RefCell::default(),
            groups: RefCell::default(),
            rows: RefCell::default(),
            preview: RefCell::default(),
            access: RefCell::new(AccessState::Unasked),
            syncing: Cell::new(false),
            refresh_timer: RefCell::default(),
            rescan_timer: RefCell::default(),
            _monitor: RefCell::default(),
            tray: RefCell::default(),
            quitting: Cell::new(false),
            told: Cell::new(false),
            prompting: Cell::new(false),
        })
    }

    fn connect(ui: &Rc<Self>) {
        /// Wraps `f` in a closure that holds a weak reference to the `Ui` and
        /// does nothing once it is gone.
        fn with(
            ui: &Rc<Ui>,
            f: impl Fn(&Rc<Ui>) + 'static,
        ) -> impl Fn() + 'static {
            let weak = Rc::downgrade(ui);
            move || {
                if let Some(ui) = weak.upgrade() {
                    f(&ui)
                }
            }
        }

        let action = |name: &str, f: fn(&Rc<Ui>)| {
            let action = gio::SimpleAction::new(name, None);
            let run = with(ui, f);
            action.connect_activate(move |_, _| run());
            ui.window.add_action(&action);
        };
        action("reset", |ui| ui.reset());
        action("rescan", |ui| ui.rescan());
        action("about", |ui| ui.about());

        let run = with(ui, |ui| {
            if !ui.syncing.get() {
                ui.open_camera(ui.camera_list.selected() as usize);
            }
        });
        ui.camera_list.connect_selected_notify(move |_| run());
        let run = with(ui, |ui| {
            if !ui.syncing.get() {
                ui.restart_preview();
            }
        });
        ui.mode_row.connect_selected_notify(move |_| run());
        let run = with(ui, |ui| {
            // Switching the preview on is also how to ask again after
            // camera access was refused.
            let refused =
                matches!(*ui.access.borrow(), AccessState::Refused(_));
            if refused {
                ui.access.replace(AccessState::Unasked);
            }
            ui.restart_preview()
        });
        ui.preview_row.connect_active_notify(move |_| run());
        let run = with(ui, |ui| ui.visibility_changed());
        ui.window.connect_visible_notify(move |_| run());
        let run = with(ui, |ui| ui.ask_for_camera_access_if_due());
        ui.window.connect_is_active_notify(move |_| run());
        let run = with(ui, |ui| ui.set_collapsed(!ui.collapsed.get()));
        ui.collapse_button.connect_clicked(move |_| run());
        let run = with(ui, |ui| {
            if ui.mirror_button.is_active() {
                ui.picture.add_css_class("mirrored");
            } else {
                ui.picture.remove_css_class("mirrored");
            }
            ui.sync_preview_controls();
        });
        ui.mirror_button.connect_toggled(move |_| run());
        ui.sync_preview_controls();

        // Rescan when a video device node is created or removed.
        let monitor = gio::File::for_path("/dev")
            .monitor_directory(
                gio::FileMonitorFlags::NONE,
                gio::Cancellable::NONE,
            )
            .ok();
        if let Some(monitor) = &monitor {
            let on_change = with(ui, |ui| ui.schedule_rescan());
            monitor.connect_changed(move |_, file, _, event| {
                let is_video = file.basename().is_some_and(|name| {
                    name.to_string_lossy().starts_with("video")
                });
                let relevant = matches!(
                    event,
                    gio::FileMonitorEvent::Created
                        | gio::FileMonitorEvent::Deleted
                );
                if is_video && relevant {
                    on_change();
                }
            });
        }
        ui._monitor.replace(monitor);

        // Poll the camera for state changes it makes on its own.
        let weak = Rc::downgrade(ui);
        glib::timeout_add_local(Duration::from_millis(300), move || match weak
            .upgrade()
        {
            Some(ui) => {
                ui.poll();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
    }

    /// Starts the status icon and handles its events. The icon runs on its own
    /// thread and sends events over a channel.
    fn start_tray(self: &Rc<Self>, app: &adw::Application) {
        let (sender, mut events) = mpsc::unbounded();
        self.tray.replace(tray::start(sender));
        let weak = Rc::downgrade(self);
        let app = app.clone();
        glib::spawn_future_local(async move {
            while let Some(event) = events.next().await {
                let Some(ui) = weak.upgrade() else { break };
                match event {
                    tray::Event::Toggle if ui.window.is_visible() => {
                        ui.window.set_visible(false)
                    }
                    tray::Event::Toggle => ui.window.present(),
                    tray::Event::Quit => app.activate_action("quit", None),
                }
            }
        });
    }

    /// Called when the window is shown or hidden. Stops the preview while
    /// hidden, which also frees the camera for other applications.
    fn visibility_changed(self: &Rc<Self>) {
        if self.window.is_visible() {
            return self.restart_preview();
        }
        self.preview.take();
        if self.quitting.get() || self.told.replace(true) {
            return;
        }
        if let Some(app) = self.window.application() {
            let note =
                gio::Notification::new(strings::notice::BACKGROUND_TITLE);
            note.set_body(Some(strings::notice::BACKGROUND_BODY));
            app.send_notification(Some("background"), &note);
        }
    }

    /// Marks widgets as being updated from the camera's state until the
    /// returned guard is dropped.
    fn sync_guard(&self) -> SyncGuard<'_> {
        self.syncing.set(true);
        SyncGuard(&self.syncing)
    }

    fn toast(&self, text: &str) {
        // Not markup: some of this text comes from the camera or the
        // system.
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        self.toasts.add_toast(toast);
    }

    // ---- cameras -------------------------------------------------------

    fn schedule_rescan(self: &Rc<Self>) {
        if let Some(timer) = self.rescan_timer.take() {
            timer.remove();
        }
        // Debounce: device nodes appear in bursts, and udev sets their
        // permissions slightly after they appear.
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(
            Duration::from_millis(800),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.rescan_timer.take();
                    ui.rescan();
                }
            },
        );
        self.rescan_timer.replace(Some(timer));
    }

    fn rescan(self: &Rc<Self>) {
        // While the camera is changing stage it can be missing from the list.
        // Try again once it is no longer busy.
        let busy = self
            .camera
            .borrow()
            .as_ref()
            .is_some_and(|camera| camera.status().is_some());
        if busy {
            return self.schedule_rescan();
        }
        let cameras = camera::discover();
        let names: Vec<&str> =
            cameras.iter().map(|c| c.name.as_str()).collect();
        let current =
            self.current.borrow().clone().filter(CameraInfo::stays_open);
        let kept = cameras.iter().position(|c| Some(c) == current.as_ref());

        let syncing = self.sync_guard();
        self.camera_list.set_model(Some(&gtk::StringList::new(&names)));
        self.camera_list.set_visible(cameras.len() > 1);
        if let Some(index) = kept {
            self.camera_list.set_selected(index as u32);
        }
        drop(syncing);

        self.cameras.replace(cameras);
        if kept.is_none() {
            self.open_camera(0);
        }
    }

    /// Shows the camera's pending [`Prompt`](camera::Prompt), if any, and
    /// applies it if the user accepts.
    fn ask(self: &Rc<Self>) {
        let prompt = self
            .camera
            .borrow_mut()
            .as_mut()
            .and_then(|camera| camera.take_prompt());
        let Some(prompt) = prompt else { return };
        let dialog =
            adw::AlertDialog::new(Some(&prompt.heading), Some(&prompt.body));
        if let Action::Copy(text) = &prompt.action {
            let label = gtk::Label::builder()
                .label(text)
                .selectable(true)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .css_classes(["monospace", "caption"])
                .build();
            dialog.set_extra_child(Some(&label));
        }
        dialog.add_responses(&[
            ("cancel", strings::prompt::CANCEL),
            ("accept", &prompt.accept),
        ]);
        dialog.set_response_appearance(
            "accept",
            adw::ResponseAppearance::Suggested,
        );
        dialog.set_default_response(Some("accept"));
        dialog.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        dialog.connect_response(Some("accept"), move |_, _| {
            let Some(ui) = weak.upgrade() else { return };
            match &prompt.action {
                Action::Set { id, value } => ui.apply(*id, *value),
                Action::Copy(text) => {
                    ui.window.clipboard().set_text(text);
                    ui.toast(strings::notice::COMMAND_COPIED);
                }
            }
        });
        self.prompting.set(true);
        let weak = Rc::downgrade(self);
        dialog.connect_closed(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.prompting.set(false);
                ui.ask_for_camera_access_if_due();
            }
        });
        dialog.present(Some(&self.window));
    }

    /// Polls the camera and updates the window if its state changed.
    fn poll(self: &Rc<Self>) {
        let news = self
            .camera
            .borrow_mut()
            .as_mut()
            .map(|camera| (camera.poll(), camera.take_error()));
        let Some((changed, error)) = news else { return };
        if let Some(error) = error {
            self.toast(&error);
        }
        self.ask();
        if changed {
            self.load_modes();
            self.refresh();
            self.restart_preview();
        }
    }

    fn open_camera(self: &Rc<Self>, index: usize) {
        self.preview.take();
        self.camera.take();
        self.current.take();

        let info = self.cameras.borrow().get(index).cloned();
        let opened = info.as_ref().map(camera::open);
        let camera = match opened {
            Some(Ok(camera)) => camera,
            Some(Err(err)) => {
                self.toast(&strings::notice::open_failed(err));
                self.show_no_camera();
                return;
            }
            None => {
                self.show_no_camera();
                return;
            }
        };

        self.current.replace(info);
        self.camera.replace(Some(camera));
        self.load_modes();
        self.rebuild_controls();
        self.pages.set_visible_child_name("camera");
        // Before the preview starts: the preview may ask for camera access,
        // and the desktop's dialog for that waits its turn behind this one.
        self.ask();
        self.restart_preview();
    }

    /// Fills the preview resolution list from the camera's video device.
    fn load_modes(&self) {
        let path = self
            .camera
            .borrow()
            .as_ref()
            .and_then(|c| c.video_device().map(|p| p.to_path_buf()));
        let modes = path.as_deref().map(preview::modes).unwrap_or_default();
        let labels: Vec<String> = modes.iter().map(Mode::label).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let preferred =
            modes.iter().position(|m| m.height == 1080).unwrap_or(0);

        let syncing = self.sync_guard();
        self.mode_row.set_model(Some(&gtk::StringList::new(&labels)));
        self.mode_row.set_selected(preferred as u32);
        self.mode_row.set_sensitive(!modes.is_empty());
        // Hide the row when there is only one mode to choose from.
        self.mode_row.set_visible(modes.len() != 1);
        drop(syncing);
        self.modes.replace(modes);
    }

    // ---- controls ------------------------------------------------------

    fn read_controls(&self) -> Vec<Control> {
        let result =
            self.camera.borrow_mut().as_mut().map(|camera| camera.controls());
        match result {
            Some(Ok(controls)) => controls,
            Some(Err(err)) => {
                self.toast(&strings::notice::controls_unreadable(err));
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    fn rebuild_controls(self: &Rc<Self>) {
        for (_, group) in self.groups.take() {
            self.page.remove(&group);
        }
        let mut controls = self.read_controls();
        controls.sort_by_key(|c| c.group);

        let mut groups: Vec<(Group, adw::PreferencesGroup)> = Vec::new();
        let mut rows = Vec::new();
        for control in &controls {
            if groups.last().map(|(group, _)| *group) != Some(control.group) {
                let group = adw::PreferencesGroup::builder()
                    .title(control.group.title())
                    .build();
                self.page.add(&group);
                groups.push((control.group, group));
            }
            let widget = self.build_row(control);
            let (_, group) = groups.last().expect("a group was just added");
            match &widget {
                Widget::Toggle(row) => group.add(row),
                Widget::Range { row, .. } => group.add(row),
                Widget::Choice { row, .. } => group.add(row),
                Widget::Action(row) => group.add(row),
            }
            rows.push(Row { id: control.id, group: control.group, widget });
        }
        self.groups.replace(groups);
        self.rows.replace(rows);
        self.sync(&controls);
    }

    fn build_row(self: &Rc<Self>, control: &Control) -> Widget {
        let id = control.id;
        let weak: Weak<Self> = Rc::downgrade(self);
        let apply = move |value: i64| {
            if let Some(ui) = weak.upgrade() {
                ui.apply(id, value);
            }
        };

        match &control.kind {
            Kind::Toggle => {
                let row = adw::SwitchRow::builder()
                    .title(&control.name)
                    .use_markup(false)
                    .build();
                row.connect_active_notify(move |row| {
                    apply(i64::from(row.is_active()))
                });
                Widget::Toggle(row)
            }
            Kind::Range { min, max, step } => {
                let (min, step) = (*min, *step);
                let page = (step * 10).min((max - min).max(1));
                let adjustment = gtk::Adjustment::new(
                    control.value as f64,
                    min as f64,
                    *max as f64,
                    step as f64,
                    page as f64,
                    0.0,
                );
                let scale = gtk::Scale::builder()
                    .adjustment(&adjustment)
                    .hexpand(true)
                    .draw_value(false)
                    .build();
                scale.update_property(&[gtk::accessible::Property::Label(
                    &control.name,
                )]);
                ignore_scrolling(&scale);

                let title = gtk::Label::builder()
                    .label(&control.name)
                    .xalign(0.0)
                    .hexpand(true)
                    .build();
                let value = gtk::Label::builder()
                    .css_classes(["dim-label", "numeric"])
                    .build();
                let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                heading.append(&title);
                heading.append(&value);
                let content = gtk::Box::builder()
                    .orientation(gtk::Orientation::Vertical)
                    .margin_top(10)
                    .margin_bottom(4)
                    .margin_start(12)
                    .margin_end(12)
                    .build();
                content.append(&heading);
                content.append(&scale);

                let sent = Cell::new(control.value);
                scale.connect_value_changed(move |scale| {
                    // Snap to a multiple of the control's step.
                    let snapped = min
                        + ((scale.value() - min as f64) / step as f64).round()
                            as i64
                            * step;
                    value.set_label(&snapped.to_string());
                    if sent.replace(snapped) != snapped {
                        apply(snapped);
                    }
                });

                let row = adw::PreferencesRow::builder()
                    .activatable(false)
                    .child(&content)
                    .build();
                Widget::Range { row, scale }
            }
            Kind::Choice(items) => {
                let labels: Vec<&str> =
                    items.iter().map(|(_, label)| label.as_str()).collect();
                let values: Vec<i64> =
                    items.iter().map(|(value, _)| *value).collect();
                let row = adw::ComboRow::builder()
                    .title(&control.name)
                    .use_markup(false)
                    .model(&gtk::StringList::new(&labels))
                    .build();
                row.connect_selected_notify({
                    let values = values.clone();
                    move |row| {
                        if let Some(value) = values.get(row.selected() as usize)
                        {
                            apply(*value);
                        }
                    }
                });
                Widget::Choice { row, values }
            }
            Kind::Action => {
                let button = gtk::Button::builder()
                    .label(strings::control::RUN)
                    .valign(gtk::Align::Center)
                    .build();
                button.connect_clicked(move |_| apply(1));
                let row = adw::ActionRow::builder()
                    .title(&control.name)
                    .use_markup(false)
                    .build();
                row.add_suffix(&button);
                Widget::Action(row)
            }
        }
    }

    /// Updates the widgets to match `controls`.
    fn sync(&self, controls: &[Control]) {
        let syncing = self.sync_guard();
        let rows = self.rows.borrow();
        for (row, control) in rows.iter().zip(controls) {
            match &row.widget {
                Widget::Toggle(w) => {
                    w.set_active(control.value != 0);
                    w.set_sensitive(control.enabled);
                }
                Widget::Range { row, scale } => {
                    scale.set_value(control.value as f64);
                    // `set_value` does not emit `value-changed` if the value is
                    // unchanged. Emit it so the handler fills in the value
                    // label.
                    scale.emit_by_name::<()>("value-changed", &[]);
                    row.set_sensitive(control.enabled);
                }
                Widget::Choice { row, values } => {
                    if let Some(index) =
                        values.iter().position(|v| *v == control.value)
                    {
                        row.set_selected(index as u32);
                    }
                    row.set_sensitive(control.enabled);
                }
                Widget::Action(w) => w.set_sensitive(control.enabled),
            }
        }
        for (group, widget) in self.groups.borrow().iter() {
            let locked = controls
                .iter()
                .filter(|c| c.group == *group)
                .all(|c| !c.enabled);
            widget.set_description(
                locked.then_some(strings::control::GROUP_LOCKED),
            );
        }
        drop(syncing);
    }

    fn apply(self: &Rc<Self>, id: u32, value: i64) {
        if self.syncing.get() {
            return;
        }
        let result = self
            .camera
            .borrow_mut()
            .as_mut()
            .map(|camera| camera.set(id, value));
        if let Some(Err(err)) = result {
            self.toast(&strings::notice::change_rejected(err));
        }
        self.ask();
        self.schedule_refresh();
    }

    /// Schedules a refresh 150 ms after the last change, so dragging a slider
    /// does not re-read every control on each step.
    fn schedule_refresh(self: &Rc<Self>) {
        if let Some(timer) = self.refresh_timer.take() {
            timer.remove();
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(
            Duration::from_millis(150),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.refresh_timer.take();
                    ui.refresh();
                }
            },
        );
        self.refresh_timer.replace(Some(timer));
    }

    fn refresh(self: &Rc<Self>) {
        let mut controls = self.read_controls();
        controls.sort_by_key(|c| c.group);
        let unchanged = {
            let rows = self.rows.borrow();
            rows.len() == controls.len()
                && rows
                    .iter()
                    .zip(&controls)
                    .all(|(r, c)| r.id == c.id && r.group == c.group)
        };
        if unchanged {
            self.sync(&controls);
        } else {
            self.rebuild_controls();
        }
    }

    fn reset(self: &Rc<Self>) {
        // Reset modes before sliders: a slider can be disabled until its
        // automatic mode is switched off.
        for sliders in [false, true] {
            for control in self.read_controls() {
                let is_slider = matches!(control.kind, Kind::Range { .. });
                let skip = matches!(control.kind, Kind::Action)
                    || is_slider != sliders;
                if skip || !control.enabled || control.value == control.default
                {
                    continue;
                }
                if let Some(camera) = self.camera.borrow_mut().as_mut() {
                    let _ = camera.set(control.id, control.default);
                }
            }
        }
        self.refresh();
    }

    // ---- preview -------------------------------------------------------

    fn show_message(&self, text: &str) {
        self.message.set_label(text);
        self.preview_area.set_visible_child_name("message");
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.sync_preview_controls();
    }

    /// Shows the "No Camera Found" page. The preview is not part of it, so a
    /// collapsed window is expanded first.
    fn show_no_camera(self: &Rc<Self>) {
        self.set_collapsed(false);
        self.pages.set_visible_child_name("empty");
    }

    /// Collapses the window to just the preview, or expands it again, with
    /// an animation.
    ///
    /// Only the height changes. The collapsed window is as tall as the
    /// preview was, and expanding restores the height it had before.
    fn set_collapsed(self: &Rc<Self>, collapsed: bool) {
        if self.collapsed.replace(collapsed) == collapsed {
            return;
        }
        // Finish a transition that is still running, so that this one
        // starts from a settled window.
        let running = self.transition.take();
        if let Some(running) = running {
            running.skip();
        }

        let window = &self.window;
        let from = window.height();
        let to = if collapsed {
            self.expanded_height.set(from);
            self.preview_overlay.height()
        } else {
            self.expanded_height.get()
        };
        // The header bar slides away or back while the height changes.
        self.toolbar.set_reveal_top_bars(!collapsed);
        if collapsed {
            window.set_height_request(-1);
        } else {
            // The settings come back first and are uncovered as the window
            // grows. Collapsing hides them last, in `settle`.
            self.page.set_visible(true);
            self.preview_overlay.set_vexpand(false);
            self.picture.set_content_fit(gtk::ContentFit::Contain);
            self.root.remove_css_class("collapsed");
            self.window_controls.remove_css_class("osd");
        }
        self.sync_preview_controls();

        // A maximized or fullscreen window keeps the size the desktop gave
        // it.
        if window.is_maximized() || window.is_fullscreen() {
            return self.settle(collapsed, None);
        }
        let width = window.width();
        let resize = adw::CallbackAnimationTarget::new({
            let window = window.clone();
            move |height| window.set_default_size(width, height.round() as i32)
        });
        let animation = adw::TimedAnimation::builder()
            .widget(window)
            .value_from(f64::from(from))
            .value_to(f64::from(to))
            .duration(TRANSITION_MS)
            .easing(adw::Easing::EaseOutCubic)
            .target(&resize)
            .build();
        let weak = Rc::downgrade(self);
        animation.connect_done(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.transition.take();
                ui.settle(collapsed, Some((width, to)));
            }
        });
        self.transition.replace(Some(animation.clone()));
        animation.play();
    }

    /// Puts the window in its final layout once a transition has ended.
    /// `size` is the size the transition was heading for, if it changed the
    /// window's size.
    fn settle(self: &Rc<Self>, collapsed: bool, size: Option<(i32, i32)>) {
        let window = &self.window;
        if collapsed {
            self.page.set_visible(false);
            // The preview is now all there is, so it takes whatever size
            // the window is given and the video is cropped to fill it.
            self.preview_overlay.set_vexpand(true);
            self.picture.set_content_fit(gtk::ContentFit::Cover);
            self.root.add_css_class("collapsed");
            self.window_controls.add_css_class("osd");
        } else {
            window.set_height_request(MIN_HEIGHT);
        }
        let Some((width, height)) = size else { return };
        window.set_default_size(width, height);
        if !collapsed {
            return;
        }
        // The window cannot shrink to the preview until the header bar has
        // finished sliding away, which can be a moment after the height
        // animation ends. Ask once more when it has.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(
            Duration::from_millis(TRANSITION_MS.into()),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                if ui.collapsed.get() && ui.transition.borrow().is_none() {
                    ui.window.set_default_size(width, height);
                }
            },
        );
    }

    /// Updates the widgets that float on the preview to match its state.
    fn sync_preview_controls(&self) {
        let collapsed = self.collapsed.get();
        let showing = self.preview_area.visible_child_name().as_deref()
            == Some("picture");
        // Collapsing is offered once there is video. Expanding always is,
        // or a collapsed window that lost its video could not be restored.
        self.collapse_button.set_visible(collapsed || showing);
        let (icon, tooltip) = if collapsed {
            ("go-down-symbolic", strings::preview::EXPAND_TOOLTIP)
        } else {
            ("go-up-symbolic", strings::preview::COLLAPSE_TOOLTIP)
        };
        self.collapse_button.set_icon_name(icon);
        self.collapse_button.set_tooltip_text(Some(tooltip));

        self.mirror_button.set_visible(showing);
        let tooltip = if self.mirror_button.is_active() {
            strings::preview::UNMIRROR_TOOLTIP
        } else {
            strings::preview::MIRROR_TOOLTIP
        };
        self.mirror_button.set_tooltip_text(Some(tooltip));
    }

    /// Returns how the preview reaches PipeWire. In a sandbox this asks the
    /// camera portal the first time; until it has answered, and if it
    /// refuses, the preview area says so and `None` is returned.
    fn camera_access(self: &Rc<Self>) -> Option<Rc<Access>> {
        let waiting = match &*self.access.borrow() {
            AccessState::Ready(access) => return Some(access.clone()),
            AccessState::Refused(reason) => {
                self.show_message(reason);
                return None;
            }
            AccessState::Asking => true,
            AccessState::Unasked => false,
        };
        if !waiting && !preview::sandboxed() {
            let access = Rc::new(Access::Direct);
            self.access.replace(AccessState::Ready(access.clone()));
            return Some(access);
        }
        self.show_message(strings::preview::WAITING_FOR_ACCESS);
        // The desktop only shows its permission dialog for the focused
        // application, and refuses the request otherwise. It also should not
        // open over one of the camera's own dialogs. In either case the
        // request is made later, by `ask_for_camera_access_if_due`.
        if !waiting && self.window.is_active() && !self.prompting.get() {
            self.access.replace(AccessState::Asking);
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let answer = portal::open_camera_remote().await;
                let Some(ui) = weak.upgrade() else { return };
                ui.access.replace(match answer {
                    Ok(connection) => {
                        AccessState::Ready(Rc::new(Access::Portal(connection)))
                    }
                    Err(error) => AccessState::Refused(error.to_string()),
                });
                ui.restart_preview();
            });
        }
        None
    }

    /// Starts the preview if it has been waiting for a moment when the
    /// camera portal can be asked (see [`Ui::camera_access`]).
    fn ask_for_camera_access_if_due(self: &Rc<Self>) {
        let unasked = matches!(*self.access.borrow(), AccessState::Unasked);
        if unasked
            && preview::sandboxed()
            && self.window.is_active()
            && !self.prompting.get()
        {
            self.restart_preview();
        }
    }

    fn restart_preview(self: &Rc<Self>) {
        self.preview.take();
        if !self.window.is_visible() {
            return;
        }

        if !self.preview_row.is_active() {
            return self.show_message(strings::preview::OFF);
        }
        let (path, status) = match self.camera.borrow().as_ref() {
            Some(camera) => (
                camera.video_device().map(|p| p.to_path_buf()),
                camera.status(),
            ),
            None => (None, None),
        };
        let Some(path) = path else {
            return self.show_message(
                status.as_deref().unwrap_or(strings::preview::NONE),
            );
        };
        let mode =
            self.modes.borrow().get(self.mode_row.selected() as usize).copied();
        let Some(mode) = mode else {
            return self.show_message(strings::preview::NO_FORMAT);
        };

        let Some(access) = self.camera_access() else { return };
        self.show_message(strings::preview::STARTING);
        let weak = Rc::downgrade(self);
        let preview = Preview::start(access, &path, mode, move |event| {
            let Some(ui) = weak.upgrade() else { return };
            match event {
                Event::Showing(paintable) => {
                    ui.picture.set_paintable(Some(&paintable));
                    ui.preview_area.set_visible_child_name("picture");
                    ui.sync_preview_controls();
                }
                Event::Stopped(reason) => ui.show_message(&reason),
            }
        });
        self.preview.replace(Some(preview));
    }

    fn about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name(strings::APP_NAME)
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .comments(strings::APP_SUMMARY)
            .website(env!("CARGO_PKG_REPOSITORY"))
            .copyright(COPYRIGHT)
            .license_type(gtk::License::MitX11)
            .build();
        // The MIT licence asks that the notice of work this is derived from
        // is kept with it (see the NOTICE file).
        about.add_legal_section(
            C1_TUNE,
            Some(C1_TUNE_COPYRIGHT),
            gtk::License::MitX11,
            None,
        );
        about.present(Some(&self.window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that GTK still gives a scale exactly one scroll controller, which
    /// is what `ignore_scrolling` relies on. Needs a display:
    ///
    /// ```text
    /// cargo test -- --ignored scale_has_a_scroll_handler
    /// ```
    #[gtk::test]
    #[ignore = "needs a display"]
    fn scale_has_a_scroll_handler_to_switch_off() {
        let scale = gtk::Scale::with_range(
            gtk::Orientation::Horizontal,
            0.0,
            10.0,
            1.0,
        );
        assert_eq!(ignore_scrolling(&scale), 1);
    }
}
