//! A status-area icon that shows and hides the window.
//!
//! The icon uses the StatusNotifierItem protocol. KDE and most other desktops
//! display it natively. GNOME Shell only displays it with an extension such as
//! "AppIndicator and KStatusNotifierItem Support". Everything the icon offers
//! is also in the window's menu.

use std::path::Path;

use futures_channel::mpsc::UnboundedSender;
use ksni::blocking::TrayMethods;

/// An action requested through the icon.
pub enum Event {
    /// Show the window if it is hidden, otherwise hide it.
    Toggle,
    Quit,
}

struct Icon {
    events: UnboundedSender<Event>,
}

impl Icon {
    fn send(&self, event: Event) {
        // The receiver is only dropped when the application is quitting.
        let _ = self.events.unbounded_send(event);
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        super::APP_ID.into()
    }

    fn title(&self) -> String {
        crate::strings::APP_NAME.into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn icon_name(&self) -> String {
        "camera-web-symbolic".into()
    }

    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        self.send(Event::Toggle);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: crate::strings::tray::TOGGLE_WINDOW.into(),
                activate: Box::new(|icon: &mut Self, _| {
                    icon.send(Event::Toggle)
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: crate::strings::tray::QUIT.into(),
                activate: Box::new(|icon: &mut Self, _| icon.send(Event::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// A running status icon. Dropping it removes the icon.
pub struct Tray(ksni::blocking::Handle<Icon>);

/// Registers the icon and sends the user's actions to `events`.
///
/// Returns `None` if there is no session bus. If there is a bus but no
/// StatusNotifierItem host, the icon stays registered and appears when a host
/// starts.
pub fn start(events: UnboundedSender<Event>) -> Option<Tray> {
    // The protocol expects each item to own a well-known bus name containing
    // its PID, which the Flatpak sandbox does not permit. Hosts also accept the
    // connection's unique name.
    let sandboxed = Path::new("/.flatpak-info").exists();
    let icon = Icon { events };
    let handle =
        icon.disable_dbus_name(sandboxed).assume_sni_available(true).spawn();
    handle.ok().map(Tray)
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}
