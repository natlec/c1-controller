//! An icon in the desktop's status area that shows and hides the window.
//!
//! It speaks the StatusNotifierItem protocol, which KDE and most other
//! desktops show natively. GNOME Shell does not: there the icon only
//! appears if the user has an extension for it, such as "AppIndicator and
//! KStatusNotifierItem Support". Everything the icon offers is also in the
//! window's own menu, so nothing is lost without it.

use std::path::Path;

use futures_channel::mpsc::UnboundedSender;
use ksni::blocking::TrayMethods;

/// What the user asked for through the icon.
pub enum Event {
    /// Show the window if it is hidden, hide it if it is showing.
    Toggle,
    Quit,
}

struct Icon {
    events: UnboundedSender<Event>,
}

impl Icon {
    fn send(&self, event: Event) {
        // Nobody listening means the app is on its way out.
        let _ = self.events.unbounded_send(event);
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        crate::window::APP_ID.into()
    }

    fn title(&self) -> String {
        "C1 Controller".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn icon_name(&self) -> String {
        "camera-web-symbolic".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Event::Toggle);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "Show or Hide Window".into(),
                activate: Box::new(|icon: &mut Self| icon.send(Event::Toggle)),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|icon: &mut Self| icon.send(Event::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// The icon, for as long as this is kept.
pub struct Tray(ksni::blocking::Handle<Icon>);

/// Put the icon up, sending what the user does with it to `events`. `None`
/// if there is no session bus to offer it on. With a bus but no desktop
/// support the icon simply waits, and appears if support turns up.
pub fn start(events: UnboundedSender<Event>) -> Option<Tray> {
    // The protocol has each icon own a bus name with its process number in
    // it, which a sandbox does not allow.
    let sandboxed = Path::new("/.flatpak-info").exists();
    let icon = Icon { events };
    let handle = icon.disable_dbus_name(sandboxed).assume_sni_available(true).spawn();
    handle.ok().map(Tray)
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}
