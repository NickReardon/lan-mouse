mod imp;
mod layout;

use adw::subclass::prelude::*;
use gtk::glib;
use lan_mouse_ipc::{ClientHandle, Monitor, Position};

pub use layout::Device;

glib::wrapper! {
    /// Shows the clients docked to the monitors of this device and lets the user
    /// move them by dragging or with the arrow keys.
    ///
    /// Emits `request-placements` with the changes as boxed
    /// `Vec<(ClientHandle, Placement)>`.
    pub struct Arrangement(ObjectSubclass<imp::Arrangement>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Arrangement {
    pub fn set_devices(&self, devices: Vec<Device>) {
        self.imp().set_devices(devices);
    }

    pub fn set_monitors(&self, monitors: Vec<Monitor>) {
        self.imp().set_monitors(monitors);
    }

    /// Whether there is a choice between one and all monitors.
    pub fn has_several_monitors(&self) -> bool {
        self.imp().has_several_monitors()
    }

    /// Move a client to another side, clients that are already there move out
    /// of the way. Returns `false` if there is no room for them.
    pub fn move_to_side(&self, handle: ClientHandle, pos: Position) -> bool {
        self.imp().move_to_side(handle, pos)
    }

    /// Attach a client to the edge of all monitors or only of one.
    pub fn set_all_monitors(&self, handle: ClientHandle, all: bool) {
        self.imp().set_all_monitors(handle, all);
    }
}
