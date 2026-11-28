mod camera;
mod convert;
mod firmware;
mod preview;
mod settings;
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
    // Close the window on Ctrl+C or a polite kill, as if the user had, so
    // that a camera in use is handed back properly.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let app = app.clone();
        glib_unix::unix_signal_add_local(signal, move || {
            app.windows().iter().for_each(|window| window.close());
            glib::ControlFlow::Continue
        });
    }
    app.run()
}
