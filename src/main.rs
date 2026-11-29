mod camera;
mod convert;
mod error;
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
    let app =
        adw::Application::builder().application_id(window::APP_ID).build();
    app.connect_startup(|_| {
        adw::StyleManager::default()
            .set_color_scheme(adw::ColorScheme::ForceDark);
    });
    // The application is single-instance. Launching it again activates the
    // running instance, which shows its window if it was hidden.
    app.connect_activate(|app| match app.windows().first() {
        Some(window) => window.present(),
        None => window::build(app),
    });
    // Handle SIGINT and SIGTERM through the quit action, so the camera is
    // handed back before the process exits.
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
