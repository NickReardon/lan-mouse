//! Placement rules and geometry of the arrangement view, free of GTK types.
//!
//! The monitors of this device are the anchor: every client docks to a slot,
//! which is an edge of a monitor without another monitor next to it. A slot
//! shows a single client. The daemon only ever has one *active* client per
//! slot, but inactive ones may share it; those are listed as not placed.

use input_event::edge;
use lan_mouse_ipc::{ClientHandle, Monitor, MonitorChoice, Placement, Position};

/// size of a client, smaller next to monitors that are smaller than this
pub const TILE_WIDTH: f64 = 112.0;
pub const TILE_HEIGHT: f64 = 56.0;
/// largest size of all monitors together
const MONITORS_WIDTH: f64 = 260.0;
const MONITORS_HEIGHT: f64 = 170.0;
/// between a monitor and the clients docked to it
const GAP: f64 = 8.0;
/// taken off every side of a monitor to tell it from its neighbors
const MONITOR_INSET: f64 = 1.0;
/// between the outer tiles and the border of the view
const MARGIN: f64 = 12.0;
const CAPTION_HEIGHT: f64 = 28.0;
const TILES_PER_ROW: usize = 4;

pub const STAGE_WIDTH: f64 = MONITORS_WIDTH + 2.0 * (TILE_WIDTH + GAP + MARGIN);

pub const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub handle: ClientHandle,
    pub name: Option<String>,
    pub placement: Placement,
    pub active: bool,
}

/// An edge of a monitor that a client can be docked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub pos: Position,
    /// index of the monitor
    pub monitor: usize,
}

/// Position and size within the view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Area {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// The monitors of this device and the slots around them.
#[derive(Debug)]
pub struct Layout {
    /// empty if clients can only be attached to the whole desktop, which is
    /// then shown as a single monitor
    monitors: Vec<Monitor>,
    geometry: Vec<edge::Monitor>,
    monitor_areas: Vec<Area>,
    slots: Vec<(Slot, Area)>,
    /// height of the part holding the slots, without the tiles that are not placed
    height: f64,
}

impl Layout {
    pub fn new(monitors: Vec<Monitor>) -> Self {
        let whole_desktop = [Monitor {
            id: String::new(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }];
        let shown = if monitors.is_empty() {
            &whole_desktop[..]
        } else {
            &monitors[..]
        };
        let geometry: Vec<_> = shown.iter().map(Monitor::geometry).collect();
        let rects: Vec<_> = geometry.iter().map(|m| m.rect).collect();
        let bounds = edge::bounds(&rects).expect("at least one monitor");
        let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        let scale = (MONITORS_WIDTH / width).min(MONITORS_HEIGHT / height);

        let left = (STAGE_WIDTH - width * scale) / 2.0;
        let top = MARGIN + TILE_HEIGHT + GAP;
        let monitor_areas: Vec<_> = rects
            .iter()
            .map(|rect| Area {
                x: left + (rect.left - bounds.left) * scale + MONITOR_INSET,
                y: top + (rect.top - bounds.top) * scale + MONITOR_INSET,
                width: (rect.right - rect.left) * scale - 2.0 * MONITOR_INSET,
                height: (rect.bottom - rect.top) * scale - 2.0 * MONITOR_INSET,
            })
            .collect();
        let slots = EDGES
            .into_iter()
            .flat_map(|pos| (0..geometry.len()).map(move |monitor| Slot { pos, monitor }))
            .filter(|slot| edge::is_free(&geometry, slot.monitor, slot.pos.edge()))
            .map(|slot| (slot, slot_area(monitor_areas[slot.monitor], slot.pos)))
            .collect();
        Self {
            geometry,
            monitor_areas,
            slots,
            height: top + height * scale + GAP + TILE_HEIGHT + MARGIN,
            monitors,
        }
    }

    pub fn monitors(&self) -> &[Monitor] {
        &self.monitors
    }

    pub fn monitor_areas(&self) -> &[Area] {
        &self.monitor_areas
    }

    pub fn slots(&self) -> &[(Slot, Area)] {
        &self.slots
    }

    pub fn slot_area(&self, slot: Slot) -> Option<Area> {
        self.slots
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|&(_, area)| area)
    }

    fn attached(&self, pos: Position, monitor: &MonitorChoice) -> Slot {
        let monitor = edge::attached(&self.geometry, pos.edge(), monitor.attachment());
        Slot {
            pos,
            monitor: monitor.unwrap_or_default(),
        }
    }

    pub fn slot_of(&self, placement: &Placement) -> Slot {
        self.attached(placement.pos, &placement.monitor)
    }

    /// Whether the client is shown here only while its monitor is gone.
    fn is_fallback(&self, placement: &Placement) -> bool {
        !self.monitors.is_empty()
            && edge::is_fallback(
                &self.geometry,
                placement.pos.edge(),
                placement.monitor.attachment(),
            )
    }

    /// The client shown at `slot`: the active one, otherwise the first.
    pub fn occupant<'a>(&self, devices: &'a [Device], slot: Slot) -> Option<&'a Device> {
        let mut at_slot = devices
            .iter()
            .filter(|d| self.slot_of(&d.placement) == slot);
        at_slot
            .clone()
            .find(|d| d.active && !self.is_fallback(&d.placement))
            .or_else(|| at_slot.clone().find(|d| d.active))
            .or_else(|| at_slot.next())
    }

    pub fn is_placed(&self, devices: &[Device], device: &Device) -> bool {
        self.occupant(devices, self.slot_of(&device.placement))
            .is_some_and(|d| d.handle == device.handle)
    }

    pub fn is_full(&self, devices: &[Device]) -> bool {
        self.free_slot(devices).is_none()
    }

    fn free_slot(&self, devices: &[Device]) -> Option<Slot> {
        self.slots
            .iter()
            .map(|&(slot, _)| slot)
            .find(|&slot| self.occupant(devices, slot).is_none())
    }

    /// Whether the cursor crosses to a client at `placement` from this monitor.
    pub fn leads_to(&self, monitor: usize, placement: &Placement) -> bool {
        let attachment = placement.monitor.attachment();
        if attachment != edge::Attachment::Desktop {
            return self.slot_of(placement).monitor == monitor;
        }
        let edge = placement.pos.edge();
        let extent = |m: &edge::Monitor| m.rect.extent(edge);
        self.geometry
            .iter()
            .all(|m| extent(m) <= extent(&self.geometry[monitor]))
    }

    /// The placement of a client that is docked to `slot`.
    fn placement_at(&self, slot: Slot, current: &MonitorChoice) -> Placement {
        let keeps_choice = match current {
            _ if self.monitors.is_empty() => true,
            // still shown at the slot standing in for all monitors
            MonitorChoice::Desktop => self.attached(slot.pos, current) == slot,
            _ => false,
        };
        let monitor = if keeps_choice {
            current.clone()
        } else {
            MonitorChoice::Monitor(self.monitors[slot.monitor].id.clone())
        };
        Placement {
            pos: slot.pos,
            monitor,
        }
    }

    /// The placement changes that dock `handle` to `target`.
    ///
    /// Clients already there take the slot that `handle` leaves, or a free one
    /// if it was not placed, so that no client has to be deactivated. `None` if
    /// there is nowhere for them to go.
    pub fn plan_move(
        &self,
        devices: &[Device],
        handle: ClientHandle,
        target: Slot,
    ) -> Option<Vec<(ClientHandle, Placement)>> {
        let device = devices.iter().find(|d| d.handle == handle)?;
        let current = self.slot_of(&device.placement);
        let placed = self.is_placed(devices, device);
        if placed && current == target {
            return Some(vec![]);
        }
        let mut moves = vec![];
        if self.occupant(devices, target).is_some() {
            let vacated = if placed {
                current
            } else {
                self.free_slot(devices)?
            };
            moves.extend(
                devices
                    .iter()
                    .filter(|d| d.handle != handle && self.slot_of(&d.placement) == target)
                    .map(|d| (d.handle, self.placement_at(vacated, &d.placement.monitor))),
            );
        }
        let placement = self.placement_at(target, &device.placement.monitor);
        if device.placement != placement {
            moves.push((handle, placement));
        }
        Some(moves)
    }

    /// The slot on side `pos` for a client: at its current monitor if possible.
    pub fn slot_at_side(&self, placement: &Placement, pos: Position) -> Slot {
        if placement.monitor == MonitorChoice::Desktop {
            return self.attached(pos, &MonitorChoice::Desktop);
        }
        let slot = Slot {
            pos,
            monitor: self.slot_of(placement).monitor,
        };
        match self.slot_area(slot) {
            Some(_) => slot,
            None => self.attached(pos, &MonitorChoice::Auto),
        }
    }

    /// The slot that follows on the same side, at another monitor.
    pub fn next_slot_at_side(&self, slot: Slot) -> Slot {
        let at_side: Vec<_> = self
            .slots
            .iter()
            .map(|&(s, _)| s)
            .filter(|s| s.pos == slot.pos)
            .collect();
        let index = at_side.iter().position(|&s| s == slot);
        index.map_or(slot, |index| at_side[(index + 1) % at_side.len()])
    }

    /// The placement changes that attach `handle` to the edge of all monitors,
    /// or only to that of the monitor it is shown at.
    pub fn plan_all_monitors(
        &self,
        devices: &[Device],
        handle: ClientHandle,
        all: bool,
    ) -> Vec<(ClientHandle, Placement)> {
        let Some(device) = devices.iter().find(|d| d.handle == handle) else {
            return vec![];
        };
        let pos = device.placement.pos;
        if !all {
            let monitor = self.monitors.get(self.slot_of(&device.placement).monitor);
            let monitor = monitor.map_or(MonitorChoice::Auto, |monitor| {
                MonitorChoice::Monitor(monitor.id.clone())
            });
            return vec![(handle, Placement { pos, monitor })];
        }
        // The monitor standing in for all of them can be another one, whose
        // client has to move out of the way.
        let target = self.attached(pos, &MonitorChoice::Desktop);
        let mut moves = self.plan_move(devices, handle, target).unwrap_or_default();
        moves.retain(|(h, _)| *h != handle);
        let monitor = MonitorChoice::Desktop;
        moves.push((handle, Placement { pos, monitor }));
        moves
    }

    /// The slot that a tile with its center at `(x, y)` snaps to, `None` while
    /// it is below the slots.
    pub fn snap(&self, (x, y): (f64, f64)) -> Option<Slot> {
        if y > self.height {
            return None;
        }
        let distance = |area: Area| {
            let (slot_x, slot_y) = area.center();
            (x - slot_x).powi(2) + (y - slot_y).powi(2)
        };
        self.slots
            .iter()
            .min_by(|(_, a), (_, b)| distance(*a).total_cmp(&distance(*b)))
            .map(|&(slot, _)| slot)
    }

    pub fn caption_origin(&self) -> (f64, f64) {
        (MARGIN, self.height)
    }

    /// area of the nth tile that is not placed
    pub fn unplaced_area(&self, n: usize) -> Area {
        let column = (n % TILES_PER_ROW) as f64;
        let row = (n / TILES_PER_ROW) as f64;
        Area {
            x: MARGIN + column * (TILE_WIDTH + GAP),
            y: self.height + CAPTION_HEIGHT + row * (TILE_HEIGHT + GAP),
            width: TILE_WIDTH,
            height: TILE_HEIGHT,
        }
    }

    /// height of the whole view with `unplaced` tiles below the slots
    pub fn total_height(&self, unplaced: usize) -> f64 {
        match unplaced.checked_sub(1) {
            Some(last) => self.unplaced_area(last).y + TILE_HEIGHT + MARGIN,
            None => self.height,
        }
    }
}

/// Centered along the edge and never longer than it, so that the slots of
/// monitors next to each other do not overlap.
///
/// Slots can still overlap in rare arrangements, such as monitors that only
/// touch at a corner. They would have to be pushed apart then.
fn slot_area(monitor: Area, pos: Position) -> Area {
    let (width, height) = match pos {
        Position::Left | Position::Right => (TILE_WIDTH, TILE_HEIGHT.min(monitor.height)),
        Position::Top | Position::Bottom => (TILE_WIDTH.min(monitor.width), TILE_HEIGHT),
    };
    let (center_x, center_y) = monitor.center();
    let (x, y) = match pos {
        Position::Left => (monitor.x - GAP - width, center_y - height / 2.0),
        Position::Right => (monitor.x + monitor.width + GAP, center_y - height / 2.0),
        Position::Top => (center_x - width / 2.0, monitor.y - GAP - height),
        Position::Bottom => (center_x - width / 2.0, monitor.y + monitor.height + GAP),
    };
    Area {
        x,
        y,
        width,
        height,
    }
}

pub fn apply_moves(devices: &mut [Device], moves: &[(ClientHandle, Placement)]) {
    for (handle, placement) in moves {
        if let Some(device) = devices.iter_mut().find(|d| d.handle == *handle) {
            device.placement = placement.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Position::*;

    const MAIN: usize = 0;
    const SIDE: usize = 1;

    /// a large primary monitor with a smaller one to its left, tops aligned
    fn two_monitors() -> Layout {
        let monitor = |id: &str, x, width, height, primary| Monitor {
            id: id.into(),
            x,
            y: 0,
            width,
            height,
            primary,
        };
        Layout::new(vec![
            monitor("main", 0, 3840, 2160, true),
            monitor("side", -2560, 2560, 1440, false),
        ])
    }

    fn whole_desktop() -> Layout {
        Layout::new(vec![])
    }

    fn slot(pos: Position, monitor: usize) -> Slot {
        Slot { pos, monitor }
    }

    fn on(id: &str) -> MonitorChoice {
        MonitorChoice::Monitor(id.into())
    }

    fn device_on(
        handle: ClientHandle,
        pos: Position,
        monitor: MonitorChoice,
        active: bool,
    ) -> Device {
        Device {
            handle,
            name: None,
            placement: Placement { pos, monitor },
            active,
        }
    }

    fn device(handle: ClientHandle, pos: Position, active: bool) -> Device {
        device_on(handle, pos, MonitorChoice::Auto, active)
    }

    fn moved(
        layout: &Layout,
        devices: &[Device],
        handle: ClientHandle,
        target: Slot,
    ) -> Vec<Device> {
        let mut devices = devices.to_vec();
        let moves = layout
            .plan_move(&devices, handle, target)
            .expect("possible move");
        apply_moves(&mut devices, &moves);
        devices
    }

    fn occupants(layout: &Layout, devices: &[Device]) -> Vec<Option<ClientHandle>> {
        layout
            .slots()
            .iter()
            .map(|&(slot, _)| layout.occupant(devices, slot).map(|d| d.handle))
            .collect()
    }

    #[test]
    fn whole_desktop_has_four_slots_and_keeps_the_monitor_setting() {
        let layout = whole_desktop();
        let slots: Vec<_> = layout.slots().iter().map(|(slot, _)| *slot).collect();
        assert_eq!(slots, EDGES.map(|pos| slot(pos, 0)));
        for monitor in [MonitorChoice::Auto, MonitorChoice::Desktop, on("gone")] {
            let devices = [device_on(1, Left, monitor.clone(), true)];
            let placement = Placement { pos: Top, monitor };
            assert_eq!(
                layout.plan_move(&devices, 1, slot(Top, 0)),
                Some(vec![(1, placement)])
            );
        }
    }

    #[test]
    fn no_slots_between_monitors() {
        let layout = two_monitors();
        let slots: Vec<_> = layout.slots().iter().map(|(slot, _)| *slot).collect();
        let expected = [
            slot(Left, SIDE),
            slot(Right, MAIN),
            slot(Top, MAIN),
            slot(Top, SIDE),
            slot(Bottom, MAIN),
            slot(Bottom, SIDE),
        ];
        assert_eq!(slots, expected);
    }

    #[test]
    fn slots_do_not_overlap_each_other_or_monitors() {
        for layout in [whole_desktop(), two_monitors()] {
            let mut areas = layout.monitor_areas().to_vec();
            areas.extend(layout.slots().iter().map(|(_, area)| *area));
            for (i, a) in areas.iter().enumerate() {
                assert!(a.x >= 0.0 && a.x + a.width <= STAGE_WIDTH, "{a:?}");
                assert!(a.y >= 0.0 && a.y + a.height <= layout.total_height(0));
                for b in &areas[i + 1..] {
                    let apart = a.x + a.width <= b.x
                        || b.x + b.width <= a.x
                        || a.y + a.height <= b.y
                        || b.y + b.height <= a.y;
                    assert!(apart, "{a:?} overlaps {b:?}");
                }
            }
        }
    }

    #[test]
    fn automatic_choice_is_the_primary_monitor_if_its_edge_is_free() {
        let layout = two_monitors();
        let shown_at = |pos| layout.slot_of(&device(1, pos, true).placement);
        assert_eq!(shown_at(Bottom), slot(Bottom, MAIN));
        assert_eq!(shown_at(Left), slot(Left, SIDE));
    }

    #[test]
    fn moving_attaches_to_the_monitor() {
        let layout = two_monitors();
        let devices = [device(1, Left, true)];
        let devices = moved(&layout, &devices, 1, slot(Bottom, SIDE));
        assert_eq!(devices[0].placement.pos, Bottom);
        assert_eq!(devices[0].placement.monitor, on("side"));
    }

    #[test]
    fn two_clients_share_a_side_at_different_monitors() {
        let layout = two_monitors();
        let devices = [device(1, Bottom, true), device(2, Left, true)];
        let devices = moved(&layout, &devices, 2, slot(Bottom, SIDE));
        assert_eq!(
            occupants(&layout, &devices),
            [None, None, None, None, Some(1), Some(2)]
        );
    }

    #[test]
    fn client_of_a_missing_monitor_does_not_take_a_slot_in_use() {
        let layout = two_monitors();
        let gone = device_on(1, Bottom, on("gone"), true);
        let main = device_on(2, Bottom, on("main"), true);
        let shown = |devices: &[Device]| {
            let occupant = layout.occupant(devices, slot(Bottom, MAIN));
            occupant.map(|d| d.handle)
        };
        assert_eq!(shown(&[gone.clone(), main]), Some(2));
        assert_eq!(shown(&[gone]), Some(1));
    }

    #[test]
    fn whole_desktop_choice_survives_only_at_the_slot_standing_in_for_it() {
        let layout = two_monitors();
        let devices = [device_on(1, Left, MonitorChoice::Desktop, true)];
        let bottom = moved(&layout, &devices, 1, slot(Bottom, MAIN));
        assert_eq!(bottom[0].placement.monitor, MonitorChoice::Desktop);
        let bottom = moved(&layout, &devices, 1, slot(Bottom, SIDE));
        assert_eq!(bottom[0].placement.monitor, on("side"));
    }

    #[test]
    fn whole_desktop_is_crossed_from_the_outermost_monitors() {
        let layout = two_monitors();
        let crossed_from = |pos, monitor| {
            let placement = Placement { pos, monitor };
            [MAIN, SIDE].map(|monitor| layout.leads_to(monitor, &placement))
        };
        assert_eq!(crossed_from(Top, MonitorChoice::Desktop), [true, true]);
        assert_eq!(crossed_from(Bottom, MonitorChoice::Desktop), [true, false]);
        assert_eq!(crossed_from(Top, on("side")), [false, true]);
    }

    #[test]
    fn switching_to_all_monitors_and_back() {
        let layout = two_monitors();
        let mut devices = vec![
            device_on(1, Bottom, on("side"), true),
            device_on(2, Bottom, on("main"), true),
        ];
        let moves = layout.plan_all_monitors(&devices, 1, true);
        apply_moves(&mut devices, &moves);
        assert_eq!(devices[0].placement.monitor, MonitorChoice::Desktop);
        // moved out of the way instead of being turned off
        assert_eq!(devices[1].placement.monitor, on("side"));
        let moves = layout.plan_all_monitors(&devices, 1, false);
        apply_moves(&mut devices, &moves);
        // stays where it was shown
        assert_eq!(devices[0].placement.monitor, on("main"));
        assert_eq!(devices[1].placement.monitor, on("side"));
    }

    #[test]
    fn side_prefers_the_current_monitor() {
        let layout = two_monitors();
        let placement = device_on(1, Bottom, on("side"), true).placement;
        assert_eq!(layout.slot_at_side(&placement, Top), slot(Top, SIDE));
        assert_eq!(layout.slot_at_side(&placement, Right), slot(Right, MAIN));
        assert_eq!(layout.next_slot_at_side(slot(Top, SIDE)), slot(Top, MAIN));
        assert_eq!(layout.next_slot_at_side(slot(Top, MAIN)), slot(Top, SIDE));
        let right = slot(Right, MAIN);
        assert_eq!(layout.next_slot_at_side(right), right);
    }

    #[test]
    fn swaps_with_occupant() {
        let layout = whole_desktop();
        let devices = [
            device(1, Left, true),
            device(2, Right, true),
            device(3, Top, true),
            device(4, Bottom, true),
        ];
        let devices = moved(&layout, &devices, 1, slot(Bottom, 0));
        assert_eq!(
            occupants(&layout, &devices),
            [Some(4), Some(2), Some(3), Some(1)]
        );
    }

    #[test]
    fn dropping_in_place_changes_nothing() {
        let devices = [device(1, Left, true), device(2, Right, true)];
        let moves = two_monitors().plan_move(&devices, 1, slot(Left, SIDE));
        assert_eq!(moves, Some(vec![]));
    }

    #[test]
    fn active_client_occupies_shared_slot() {
        let layout = whole_desktop();
        let devices = [device(1, Left, false), device(2, Left, true)];
        assert_eq!(occupants(&layout, &devices), [Some(2), None, None, None]);
        assert!(!layout.is_placed(&devices, &devices[0]));
    }

    #[test]
    fn unplaced_client_pushes_occupant_to_free_slot() {
        let layout = whole_desktop();
        let devices = [device(1, Left, false), device(2, Left, true)];
        let devices = moved(&layout, &devices, 1, slot(Left, 0));
        assert_eq!(occupants(&layout, &devices), [Some(1), Some(2), None, None]);
    }

    #[test]
    fn moved_client_is_always_shown_on_its_target() {
        // two inactive clients share the target slot
        let layout = whole_desktop();
        let devices = [
            device(1, Right, false),
            device(2, Right, false),
            device(3, Left, false),
        ];
        let devices = moved(&layout, &devices, 3, slot(Right, 0));
        let occupant = layout.occupant(&devices, slot(Right, 0));
        assert_eq!(occupant.map(|d| d.handle), Some(3));
    }

    #[test]
    fn unplaced_client_cannot_displace_when_all_slots_are_taken() {
        let layout = whole_desktop();
        let devices = [
            device(1, Left, true),
            device(2, Right, true),
            device(3, Top, true),
            device(4, Bottom, true),
            device(5, Left, false),
        ];
        assert!(layout.is_full(&devices));
        assert_eq!(layout.plan_move(&devices, 5, slot(Top, 0)), None);
    }

    #[test]
    fn no_move_puts_two_active_clients_on_one_slot() {
        let layout = two_monitors();
        let devices = [
            device(1, Left, false),
            device(2, Left, true),
            device_on(3, Bottom, MonitorChoice::Desktop, true),
            device_on(4, Bottom, on("side"), true),
            device_on(5, Top, on("gone"), true),
        ];
        for handle in 1..=5 {
            for &(target, _) in layout.slots() {
                let devices = moved(&layout, &devices, handle, target);
                for &(slot, _) in layout.slots() {
                    let active = devices
                        .iter()
                        .filter(|d| d.active && layout.slot_of(&d.placement) == slot);
                    assert!(active.count() <= 1, "{handle} -> {target:?}: {devices:?}");
                }
            }
        }
    }

    #[test]
    fn unknown_client_cannot_be_moved() {
        let layout = whole_desktop();
        assert_eq!(layout.plan_move(&[], 1, slot(Left, 0)), None);
    }

    #[test]
    fn snaps_to_nearest_slot() {
        let layout = two_monitors();
        for &(slot, area) in layout.slots() {
            let (x, y) = area.center();
            assert_eq!(layout.snap((x + 20.0, y - 15.0)), Some(slot));
        }
        assert_eq!(layout.snap(layout.unplaced_area(0).center()), None);
    }
}
