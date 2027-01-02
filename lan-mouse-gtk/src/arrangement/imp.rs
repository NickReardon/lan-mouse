use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::OnceLock;

use adw::subclass::prelude::*;
use gtk::glib::subclass::Signal;
use gtk::glib::{self, clone};
use gtk::{gdk, prelude::*};

use lan_mouse_ipc::{ClientHandle, Monitor, MonitorChoice, Placement, Position};

use super::layout::{self, Area, Device, EDGES, Layout, Slot};

/// Pointer travel below this is a click, not a drag.
const DRAG_THRESHOLD: f64 = 6.0;
/// Smaller tiles have no room for a second line.
const MIN_STATUS_HEIGHT: f64 = 52.0;

#[derive(Clone, Copy)]
struct Drag {
    handle: ClientHandle,
    /// top left corner of the tile when it was picked up
    origin: (f64, f64),
    /// current top left corner of the tile, `None` until it is moved
    current: Option<(f64, f64)>,
}

impl Drag {
    fn area(&self) -> Option<Area> {
        self.current.map(|(x, y)| Area {
            x,
            y,
            width: layout::TILE_WIDTH,
            height: layout::TILE_HEIGHT,
        })
    }

    fn target(&self, layout: &Layout) -> Option<Slot> {
        self.area().and_then(|area| layout.snap(area.center()))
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
                // long names must not widen the tile
                .max_width_chars(1)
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

    fn set_area(&self, stage: &gtk::Fixed, area: Area) {
        put(stage, &self.root, area);
        self.status
            .set_visible(area.height >= MIN_STATUS_HEIGHT && !self.status.text().is_empty());
    }

    /// Highlight the sides that the cursor can cross.
    fn set_linked(&self, linked: impl Fn(Position) -> bool) {
        for edge in EDGES {
            set_class(&self.root, &format!("linked-{edge}"), linked(edge));
        }
    }
}

/// Move and resize a child of the stage.
fn put(stage: &gtk::Fixed, widget: &impl IsA<gtk::Widget>, area: Area) {
    widget.set_size_request(area.width as i32, area.height as i32);
    stage.move_(widget, area.x, area.y);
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
    layout: RefCell<Layout>,
    /// this device, in the order of [`Layout::monitor_areas`]
    monitors: RefCell<Vec<Tile>>,
    /// outlines of the free edges, in the order of [`Layout::slots`]
    slots: RefCell<Vec<gtk::Box>>,
    unplaced_caption: gtk::Label,
    tiles: RefCell<HashMap<ClientHandle, Tile>>,
    devices: RefCell<Vec<Device>>,
    drag: Cell<Option<Drag>>,
}

impl Default for Arrangement {
    fn default() -> Self {
        Self {
            stage: gtk::Fixed::new(),
            layout: RefCell::new(Layout::new(vec![])),
            monitors: Default::default(),
            slots: Default::default(),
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

        self.stage.put(&self.unplaced_caption, 0.0, 0.0);
        self.setup_drag();
        self.setup_keys();
        self.show_layout();
    }

    fn dispose(&self) {
        self.stage.unparent();
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("request-placements")
                    .param_types([glib::BoxedAnyObject::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for Arrangement {}

impl Arrangement {
    pub(super) fn has_several_monitors(&self) -> bool {
        self.layout.borrow().monitors().len() > 1
    }

    pub(super) fn set_monitors(&self, monitors: Vec<Monitor>) {
        if self.layout.borrow().monitors() == monitors {
            return;
        }
        // the slots move away under the pointer
        self.drag.set(None);
        self.layout.replace(Layout::new(monitors));
        self.show_layout();
    }

    /// Create the widgets for the monitors and slots.
    fn show_layout(&self) {
        let layout = self.layout.borrow();
        for tile in self.monitors.take() {
            self.stage.remove(&tile.root);
        }
        for slot in self.slots.take() {
            self.stage.remove(&slot);
        }
        let hostname = hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok())
            .unwrap_or_default();
        for (i, &area) in layout.monitor_areas().iter().enumerate() {
            let tile = Tile::new();
            tile.root.add_css_class("this-device");
            match layout.monitors().get(i) {
                Some(m) if !m.primary => {
                    tile.set_text(&format!("{} x {}", m.width, m.height), "");
                    tile.name.set_css_classes(&["caption"]);
                }
                _ => tile.set_text(&hostname, "This device"),
            }
            self.stage.put(&tile.root, area.x, area.y);
            tile.set_area(&self.stage, area);
            // clients are drawn above
            tile.root.insert_after(&self.stage, gtk::Widget::NONE);
            self.monitors.borrow_mut().push(tile);
        }
        for &(_, area) in layout.slots() {
            let slot = gtk::Box::builder()
                .css_classes(["arrangement-slot"])
                .build();
            self.stage.put(&slot, area.x, area.y);
            put(&self.stage, &slot, area);
            slot.insert_after(&self.stage, gtk::Widget::NONE);
            self.slots.borrow_mut().push(slot);
        }
        let (x, y) = layout.caption_origin();
        self.stage.move_(&self.unplaced_caption, x, y);
        drop(layout);
        self.update();
    }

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
                            "Press an arrow key to move to that side of this device, again for the next monitor",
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
        let layout = self.layout.borrow();
        let drag = self.drag.get().filter(|drag| drag.current.is_some());
        let mut devices = self.devices.borrow().clone();
        let mut drop_slot = None;
        if let Some(drag) = drag {
            if let Some(target) = drag.target(&layout) {
                if let Some(moves) = layout.plan_move(&devices, drag.handle, target) {
                    layout::apply_moves(&mut devices, &moves);
                    drop_slot = Some(target);
                }
            }
        }

        let tiles = self.tiles.borrow();
        let mut unplaced = 0;
        for device in &devices {
            let Some(tile) = tiles.get(&device.handle) else {
                continue;
            };
            let Placement { pos, monitor } = &device.placement;
            let slot = layout.slot_area(layout.slot_of(&device.placement));
            let slot = slot.filter(|_| layout.is_placed(&devices, device));
            let placed = slot.is_some();
            let mut area = slot.unwrap_or_else(|| {
                unplaced += 1;
                layout.unplaced_area(unplaced - 1)
            });
            let dragged = drag.filter(|drag| drag.handle == device.handle);
            if let Some(current) = dragged.and_then(|drag| drag.area()) {
                area = current;
            }

            let all_monitors = layout.monitors().len() > 1 && *monitor == MonitorChoice::Desktop;
            let status = match (placed, device.active) {
                (true, true) if all_monitors => format!("{pos}, all"),
                (true, true) => pos.to_string(),
                (true, false) => format!("{pos}, off"),
                // its monitor is gone and the edge standing in is taken
                (false, true) => "edge in use".to_string(),
                (false, false) => "not placed".to_string(),
            };
            tile.set_text(device.name.as_deref().unwrap_or("no hostname"), &status);
            tile.set_area(&self.stage, area);
            // the dragged tile is not docked, its edge is highlighted instead
            tile.set_linked(|edge| {
                placed && device.active && dragged.is_none() && edge == pos.opposite()
            });
            set_class(&tile.root, "inactive", !device.active);
            set_class(&tile.root, "dragging", dragged.is_some());
        }

        for (i, tile) in self.monitors.borrow().iter().enumerate() {
            tile.set_linked(|edge| {
                devices.iter().any(|d| {
                    d.active && d.placement.pos == edge && layout.leads_to(i, &d.placement)
                })
            });
        }
        for (widget, &(slot, _)) in self.slots.borrow().iter().zip(layout.slots()) {
            set_class(widget, "drop-target", drop_slot == Some(slot));
            let docked = layout
                .occupant(&devices, slot)
                .is_some_and(|d| drag.is_none_or(|drag| drag.handle != d.handle));
            widget.set_visible(!docked);
        }

        self.unplaced_caption.set_visible(unplaced > 0);
        self.unplaced_caption.set_text(if layout.is_full(&devices) {
            "Not placed: all edges are in use"
        } else {
            "Not placed: drag onto an edge"
        });
        let mut height = layout.total_height(unplaced) as i32;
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
        let target = drag.target(&self.layout.borrow());
        match target {
            Some(target) => {
                self.request_move(drag.handle, target);
            }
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
            let placement = self.placement(handle);
            let next = placement.filter(|p| p.pos == target).map(|p| {
                let layout = self.layout.borrow();
                layout.next_slot_at_side(layout.slot_of(&p))
            });
            match next {
                Some(next) => self.request_move(handle, next),
                None => self.move_to_side(handle, target),
            };
        }
        glib::Propagation::Stop
    }

    fn placement(&self, handle: ClientHandle) -> Option<Placement> {
        let devices = self.devices.borrow();
        let device = devices.iter().find(|d| d.handle == handle);
        device.map(|d| d.placement.clone())
    }

    pub(super) fn move_to_side(&self, handle: ClientHandle, pos: Position) -> bool {
        let Some(placement) = self.placement(handle) else {
            return false;
        };
        let target = self.layout.borrow().slot_at_side(&placement, pos);
        self.request_move(handle, target)
    }

    pub(super) fn set_all_monitors(&self, handle: ClientHandle, all: bool) {
        let layout = self.layout.borrow();
        let moves = layout.plan_all_monitors(&self.devices.borrow(), handle, all);
        drop(layout);
        self.request_placements(moves);
    }

    /// Returns `false` if there is no room for clients that are already there.
    fn request_move(&self, handle: ClientHandle, target: Slot) -> bool {
        let layout = self.layout.borrow();
        let moves = layout.plan_move(&self.devices.borrow(), handle, target);
        drop(layout);
        let possible = moves.is_some();
        self.request_placements(moves.unwrap_or_default());
        possible
    }

    /// Show the changes right away and ask the window to apply them. The
    /// daemon's answer replaces what is shown here.
    fn request_placements(&self, moves: Vec<(ClientHandle, Placement)>) {
        layout::apply_moves(&mut self.devices.borrow_mut(), &moves);
        self.update();
        if !moves.is_empty() {
            let moves = glib::BoxedAnyObject::new(moves);
            self.obj()
                .emit_by_name::<()>("request-placements", &[&moves]);
        }
    }
}
