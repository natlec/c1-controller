mod camera;
mod convert;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod firmware;
mod preview;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod settings;
// Not used until the firmware-loading backend exists.
#[allow(dead_code)]
mod usbfs;
mod v4l2;
mod window;

use adw::prelude::*;
use gtk::glib;

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(window::APP_ID).build();
    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
    });
    app.connect_activate(|app| match app.active_window() {
        Some(window) => window.present(),
        None => window::build(app),
    });
    app.run()
}
