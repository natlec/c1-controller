mod camera;
mod convert;
mod firmware;
mod preview;
mod settings;
mod tray;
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
    // Starting the app again while it is running in the background brings
    // its window back.
    app.connect_activate(|app| match app.windows().first() {
        Some(window) => window.present(),
        None => window::build(app),
    });
    // Quit on Ctrl+C or a polite kill the way the menu does, so that a
    // camera in use is handed back properly.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let app = app.clone();
        glib_unix::unix_signal_add_local(signal, move || {
            match app.has_action("quit") {
                true => app.activate_action("quit", None),
                false => app.quit(),
            }
            glib::ControlFlow::Continue
        });
    }
    app.run()
}
