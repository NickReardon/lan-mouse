mod imp;
mod layout;

use adw::subclass::prelude::*;
use gtk::glib;

pub use layout::{Device, plan_move};

glib::wrapper! {
    /// Shows the clients docked to the edges of this device and lets the user
    /// move them by dragging or with the arrow keys.
    ///
    /// Emits `request-move` with the client handle and the edge it was moved to.
    pub struct Arrangement(ObjectSubclass<imp::Arrangement>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Arrangement {
    pub fn set_devices(&self, devices: Vec<Device>) {
        self.imp().set_devices(devices);
    }
}
