use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::OnceLock;

use adw::subclass::prelude::*;
use gtk::glib::subclass::Signal;
use gtk::glib::{self, clone};
use gtk::{gdk, prelude::*};

use lan_mouse_ipc::{ClientHandle, Position};

use super::layout::{self, Device, EDGES};

/// Pointer travel below this is a click, not a drag.
const DRAG_THRESHOLD: f64 = 6.0;

#[derive(Clone, Copy)]
struct Drag {
    handle: ClientHandle,
    /// top left corner of the tile when it was picked up
    origin: (f64, f64),
    /// current top left corner of the tile, `None` until it is moved
    current: Option<(f64, f64)>,
}

impl Drag {
    fn target(&self) -> Option<Position> {
        self.current.and_then(|(x, y)| layout::snap_edge(x, y))
    }
}

struct Tile {
    root: gtk::Box,
    name: gtk::Label,
    status: gtk::Label,
}

impl Tile {
    fn new() -> Self {
        let label = |class| {
            gtk::Label::builder()
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes([class])
                .build()
        };
        let name = label("heading");
        let status = label("caption");
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .spacing(2)
            .build();
        content.append(&name);
        content.append(&status);
        let root = gtk::Box::builder()
            .accessible_role(gtk::AccessibleRole::Group)
            .css_classes(["arrangement-tile"])
            .build();
        root.append(&content);
        set_tile_size(&root);
        Self { root, name, status }
    }

    fn set_text(&self, name: &str, status: &str) {
        self.name.set_text(name);
        self.status.set_text(status);
        self.root
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "{name}, {status}"
            ))]);
    }

    /// Highlight the sides that the cursor can cross.
    fn set_linked(&self, linked: impl Fn(Position) -> bool) {
        for edge in EDGES {
            set_class(&self.root, &format!("linked-{edge}"), linked(edge));
        }
    }
}

fn set_tile_size(widget: &impl IsA<gtk::Widget>) {
    widget.set_size_request(layout::TILE_WIDTH as i32, layout::TILE_HEIGHT as i32);
}

fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, enabled: bool) {
    if enabled {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

pub struct Arrangement {
    stage: gtk::Fixed,
    this_device: Tile,
    /// outlines of the edges, in the order of [`EDGES`]
    slots: [gtk::Box; 4],
    unplaced_caption: gtk::Label,
    tiles: RefCell<HashMap<ClientHandle, Tile>>,
    devices: RefCell<Vec<Device>>,
    drag: Cell<Option<Drag>>,
}

impl Default for Arrangement {
    fn default() -> Self {
        Self {
            stage: gtk::Fixed::new(),
            this_device: Tile::new(),
            slots: EDGES.map(|_| {
                let slot = gtk::Box::builder()
                    .css_classes(["arrangement-slot"])
                    .build();
                set_tile_size(&slot);
                slot
            }),
            unplaced_caption: gtk::Label::builder()
                .css_classes(["caption", "dim-label"])
                .build(),
            tiles: Default::default(),
            devices: Default::default(),
            drag: Default::default(),
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for Arrangement {
    const NAME: &'static str = "LanMouseArrangement";
    type Type = super::Arrangement;
    type ParentType = gtk::Widget;

    fn class_init(klass: &mut Self::Class) {
        klass.set_layout_manager_type::<gtk::BinLayout>();
    }
}

impl ObjectImpl for Arrangement {
    fn constructed(&self) {
        self.parent_constructed();
        self.stage.set_halign(gtk::Align::Center);
        self.stage.set_parent(&*self.obj());

        for (slot, edge) in self.slots.iter().zip(EDGES) {
            let (x, y) = layout::edge_origin(edge);
            self.stage.put(slot, x, y);
        }
        let (x, y) = layout::center_origin();
        self.stage.put(&self.this_device.root, x, y);
        self.this_device.root.add_css_class("this-device");
        let hostname = hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok())
            .unwrap_or_default();
        self.this_device.set_text(&hostname, "This device");
        let (x, y) = layout::caption_origin();
        self.stage.put(&self.unplaced_caption, x, y);

        self.setup_drag();
        self.setup_keys();
        self.update();
    }

    fn dispose(&self) {
        self.stage.unparent();
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("request-move")
                    .param_types([ClientHandle::static_type(), String::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for Arrangement {}

impl Arrangement {
    pub(super) fn set_devices(&self, devices: Vec<Device>) {
        if *self.devices.borrow() == devices {
            return;
        }
        let exists = |handle| devices.iter().any(|d| d.handle == handle);
        if self.drag.get().is_some_and(|drag| !exists(drag.handle)) {
            self.drag.set(None);
        }
        self.tiles.borrow_mut().retain(|&handle, tile| {
            let keep = exists(handle);
            if !keep {
                self.stage.remove(&tile.root);
            }
            keep
        });
        for device in &devices {
            self.tiles
                .borrow_mut()
                .entry(device.handle)
                .or_insert_with(|| {
                    let tile = Tile::new();
                    tile.root.set_focusable(true);
                    tile.root.set_cursor_from_name(Some("grab"));
                    tile.root
                        .update_property(&[gtk::accessible::Property::Description(
                            "Press an arrow key to move to that edge of this device",
                        )]);
                    self.stage.put(&tile.root, 0.0, 0.0);
                    tile
                });
        }
        self.devices.replace(devices);
        self.update();
    }

    /// Move and restyle all tiles. While a tile is dragged, the others are
    /// shown where they would end up if it was dropped now.
    fn update(&self) {
        let drag = self.drag.get().filter(|drag| drag.current.is_some());
        let mut devices = self.devices.borrow().clone();
        let mut drop_edge = None;
        if let Some(drag) = drag {
            if let Some(target) = drag.target() {
                if let Some(moves) = layout::plan_move(&devices, drag.handle, target) {
                    layout::apply_moves(&mut devices, &moves);
                    drop_edge = Some(target);
                }
            }
        }

        let tiles = self.tiles.borrow();
        let mut unplaced = 0;
        for device in &devices {
            let Some(tile) = tiles.get(&device.handle) else {
                continue;
            };
            let placed = layout::is_placed(&devices, device.handle);
            let mut origin = if placed {
                layout::edge_origin(device.pos)
            } else {
                unplaced += 1;
                layout::unplaced_origin(unplaced - 1)
            };
            let dragged = drag.filter(|drag| drag.handle == device.handle);
            if let Some(current) = dragged.and_then(|drag| drag.current) {
                origin = current;
            }
            self.stage.move_(&tile.root, origin.0, origin.1);

            let status = match (placed, device.active) {
                (true, true) => device.pos.to_string(),
                (true, false) => format!("{}, off", device.pos),
                (false, _) => "not placed".to_string(),
            };
            tile.set_text(device.name.as_deref().unwrap_or("no hostname"), &status);
            // the dragged tile is not docked, its edge is highlighted instead
            tile.set_linked(|edge| {
                placed && device.active && dragged.is_none() && edge == device.pos.opposite()
            });
            set_class(&tile.root, "inactive", !device.active);
            set_class(&tile.root, "dragging", dragged.is_some());
        }

        self.this_device
            .set_linked(|edge| layout::occupant(&devices, edge).is_some_and(|d| d.active));
        for (slot, edge) in self.slots.iter().zip(EDGES) {
            set_class(slot, "drop-target", drop_edge == Some(edge));
            let docked = layout::occupant(&devices, edge)
                .is_some_and(|d| drag.is_none_or(|drag| drag.handle != d.handle));
            slot.set_visible(!docked);
        }

        self.unplaced_caption.set_visible(unplaced > 0);
        let full = EDGES
            .iter()
            .all(|&edge| layout::occupant(&devices, edge).is_some());
        self.unplaced_caption.set_text(if full {
            "Not placed: all four edges are in use"
        } else {
            "Not placed: drag onto an edge"
        });
        let mut height = layout::total_height(unplaced) as i32;
        if drag.is_some() {
            // keep the way back to the tiles that are not placed open
            height = height.max(self.stage.height());
        }
        self.stage
            .set_size_request(layout::STAGE_WIDTH as i32, height);
    }

    fn setup_drag(&self) {
        // Attached to the stage rather than the tiles: gesture coordinates are
        // relative to the widget, which must not move along with the pointer.
        let gesture = gtk::GestureDrag::new();
        gesture.connect_drag_begin(clone!(
            #[weak(rename_to = arrangement)]
            self,
            move |gesture, x, y| {
                if arrangement.begin_drag(x, y) {
                    // keep the surrounding scrolled window from panning
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                } else {
                    gesture.set_state(gtk::EventSequenceState::Denied);
                }
            }
        ));
        gesture.connect_drag_update(clone!(
            #[weak(rename_to = arrangement)]
            self,
            move |_, dx, dy| arrangement.update_drag(dx, dy)
        ));
        // emitted before `drag-end`, which then has nothing left to drop
        gesture.connect_cancel(clone!(
            #[weak(rename_to = arrangement)]
            self,
            move |_, _| arrangement.cancel_drag()
        ));
        gesture.connect_drag_end(clone!(
            #[weak(rename_to = arrangement)]
            self,
            move |_, _, _| arrangement.end_drag()
        ));
        self.stage.add_controller(gesture);
    }

    fn setup_keys(&self) {
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(clone!(
            #[weak(rename_to = arrangement)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, _| arrangement.handle_key(key)
        ));
        self.stage.add_controller(keys);
    }

    fn begin_drag(&self, x: f64, y: f64) -> bool {
        let Some(picked) = self.stage.pick(x, y, gtk::PickFlags::DEFAULT) else {
            return false;
        };
        let tiles = self.tiles.borrow();
        let Some((&handle, tile)) = tiles
            .iter()
            .find(|(_, tile)| picked == tile.root || picked.is_ancestor(&tile.root))
        else {
            return false;
        };
        tile.root.grab_focus();
        // draw the dragged tile above the others
        tile.root.insert_before(&self.stage, gtk::Widget::NONE);
        self.drag.set(Some(Drag {
            handle,
            origin: self.stage.child_position(&tile.root),
            current: None,
        }));
        true
    }

    fn update_drag(&self, dx: f64, dy: f64) {
        let Some(mut drag) = self.drag.get() else {
            return;
        };
        if drag.current.is_none() && dx.hypot(dy) < DRAG_THRESHOLD {
            return;
        }
        let max_x = f64::from(self.stage.width()) - layout::TILE_WIDTH;
        let max_y = f64::from(self.stage.height()) - layout::TILE_HEIGHT;
        drag.current = Some((
            (drag.origin.0 + dx).clamp(0.0, max_x.max(0.0)),
            (drag.origin.1 + dy).clamp(0.0, max_y.max(0.0)),
        ));
        self.drag.set(Some(drag));
        self.update();
    }

    fn cancel_drag(&self) {
        if self.drag.take().is_some() {
            self.update();
        }
    }

    fn end_drag(&self) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag.target() {
            Some(target) => self.request_move(drag.handle, target),
            None => self.update(),
        }
    }

    fn handle_key(&self, key: gdk::Key) -> glib::Propagation {
        if key == gdk::Key::Escape && self.drag.get().is_some() {
            self.cancel_drag();
            return glib::Propagation::Stop;
        }
        let target = match key {
            gdk::Key::Left | gdk::Key::KP_Left => Position::Left,
            gdk::Key::Right | gdk::Key::KP_Right => Position::Right,
            gdk::Key::Up | gdk::Key::KP_Up => Position::Top,
            gdk::Key::Down | gdk::Key::KP_Down => Position::Bottom,
            _ => return glib::Propagation::Proceed,
        };
        let focused = self
            .tiles
            .borrow()
            .iter()
            .find(|(_, tile)| tile.root.has_focus())
            .map(|(&handle, _)| handle);
        let Some(handle) = focused else {
            return glib::Propagation::Proceed;
        };
        // the pointer decides where a dragged tile goes
        if self.drag.get().is_none() {
            self.request_move(handle, target);
        }
        glib::Propagation::Stop
    }

    /// Show the move right away and ask the window to apply it. The daemon's
    /// answer replaces what is shown here.
    fn request_move(&self, handle: ClientHandle, target: Position) {
        let moves = layout::plan_move(&self.devices.borrow(), handle, target);
        let changed = moves.is_some_and(|moves| {
            layout::apply_moves(&mut self.devices.borrow_mut(), &moves);
            !moves.is_empty()
        });
        self.update();
        if changed {
            self.obj()
                .emit_by_name::<()>("request-move", &[&handle, &target.to_string()]);
        }
    }
}
