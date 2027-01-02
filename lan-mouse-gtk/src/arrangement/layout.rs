//! Placement rules and geometry of the arrangement view, free of GTK types.
//!
//! This device is the anchor: every client docks to one of its four edges.
//! An edge shows a single client. The daemon only ever has one *active* client
//! per edge, but inactive ones may share it; those are listed as not placed.

use lan_mouse_ipc::{ClientHandle, Position};

pub const TILE_WIDTH: f64 = 136.0;
pub const TILE_HEIGHT: f64 = 72.0;
/// between docked tiles
const GAP: f64 = 8.0;
/// between the outer tiles and the border of the view
const MARGIN: f64 = 12.0;
const CAPTION_HEIGHT: f64 = 28.0;
const TILES_PER_ROW: usize = 3;

pub const STAGE_WIDTH: f64 = 2.0 * MARGIN + 3.0 * TILE_WIDTH + 2.0 * GAP;
/// height of the part holding the edges, without the tiles that are not placed
pub const STAGE_HEIGHT: f64 = 2.0 * MARGIN + 3.0 * TILE_HEIGHT + 2.0 * GAP;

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
    pub pos: Position,
    pub active: bool,
}

/// The client shown at `edge`: the active one, otherwise the first.
pub fn occupant(devices: &[Device], edge: Position) -> Option<&Device> {
    let mut at_edge = devices.iter().filter(|d| d.pos == edge);
    at_edge
        .clone()
        .find(|d| d.active)
        .or_else(|| at_edge.next())
}

pub fn is_placed(devices: &[Device], handle: ClientHandle) -> bool {
    EDGES
        .iter()
        .any(|&edge| occupant(devices, edge).is_some_and(|d| d.handle == handle))
}

fn free_edge(devices: &[Device]) -> Option<Position> {
    EDGES
        .into_iter()
        .find(|&edge| occupant(devices, edge).is_none())
}

/// The position changes that put `handle` on `target`.
///
/// Clients already there take the edge that `handle` leaves, or a free one if
/// it was not placed, so that no client has to be deactivated. `None` if there
/// is nowhere for them to go.
pub fn plan_move(
    devices: &[Device],
    handle: ClientHandle,
    target: Position,
) -> Option<Vec<(ClientHandle, Position)>> {
    let device = devices.iter().find(|d| d.handle == handle)?;
    let placed = is_placed(devices, handle);
    if placed && device.pos == target {
        return Some(vec![]);
    }
    let mut moves = vec![];
    if occupant(devices, target).is_some() {
        let vacated = if placed {
            device.pos
        } else {
            free_edge(devices)?
        };
        moves.extend(
            devices
                .iter()
                .filter(|d| d.pos == target && d.handle != handle)
                .map(|d| (d.handle, vacated)),
        );
    }
    if device.pos != target {
        moves.push((handle, target));
    }
    Some(moves)
}

pub fn apply_moves(devices: &mut [Device], moves: &[(ClientHandle, Position)]) {
    for &(handle, pos) in moves {
        if let Some(device) = devices.iter_mut().find(|d| d.handle == handle) {
            device.pos = pos;
        }
    }
}

/// top left corner of this device's tile
pub fn center_origin() -> (f64, f64) {
    (MARGIN + TILE_WIDTH + GAP, MARGIN + TILE_HEIGHT + GAP)
}

/// top left corner of a tile docked at `edge`
pub fn edge_origin(edge: Position) -> (f64, f64) {
    let (x, y) = center_origin();
    match edge {
        Position::Left => (x - TILE_WIDTH - GAP, y),
        Position::Right => (x + TILE_WIDTH + GAP, y),
        Position::Top => (x, y - TILE_HEIGHT - GAP),
        Position::Bottom => (x, y + TILE_HEIGHT + GAP),
    }
}

pub fn caption_origin() -> (f64, f64) {
    (MARGIN, STAGE_HEIGHT)
}

/// top left corner of the nth tile that is not placed
pub fn unplaced_origin(n: usize) -> (f64, f64) {
    let column = (n % TILES_PER_ROW) as f64;
    let row = (n / TILES_PER_ROW) as f64;
    (
        MARGIN + column * (TILE_WIDTH + GAP),
        STAGE_HEIGHT + CAPTION_HEIGHT + row * (TILE_HEIGHT + GAP),
    )
}

/// height of the whole view with `unplaced` tiles below the edges
pub fn total_height(unplaced: usize) -> f64 {
    match unplaced.checked_sub(1) {
        Some(last) => unplaced_origin(last).1 + TILE_HEIGHT + MARGIN,
        None => STAGE_HEIGHT,
    }
}

/// The edge a tile with its top left corner at `(x, y)` snaps to, `None` while
/// it is below the edges.
pub fn snap_edge(x: f64, y: f64) -> Option<Position> {
    if y + TILE_HEIGHT / 2.0 > STAGE_HEIGHT {
        return None;
    }
    let distance = |edge| {
        let (edge_x, edge_y) = edge_origin(edge);
        (x - edge_x).powi(2) + (y - edge_y).powi(2)
    };
    EDGES
        .into_iter()
        .min_by(|&a, &b| distance(a).total_cmp(&distance(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Position::*;

    fn device(handle: ClientHandle, pos: Position, active: bool) -> Device {
        Device {
            handle,
            name: None,
            pos,
            active,
        }
    }

    fn moved(devices: &[Device], handle: ClientHandle, target: Position) -> Vec<Device> {
        let mut devices = devices.to_vec();
        let moves = plan_move(&devices, handle, target).expect("possible move");
        apply_moves(&mut devices, &moves);
        devices
    }

    fn occupants(devices: &[Device]) -> [Option<ClientHandle>; 4] {
        EDGES.map(|edge| occupant(devices, edge).map(|d| d.handle))
    }

    #[test]
    fn moves_to_free_edge() {
        let devices = [device(1, Left, true)];
        assert_eq!(plan_move(&devices, 1, Top), Some(vec![(1, Top)]));
    }

    #[test]
    fn swaps_with_occupant() {
        let devices = [
            device(1, Left, true),
            device(2, Right, true),
            device(3, Top, true),
            device(4, Bottom, true),
        ];
        let devices = moved(&devices, 1, Bottom);
        assert_eq!(occupants(&devices), [Some(4), Some(2), Some(3), Some(1)]);
    }

    #[test]
    fn dropping_in_place_changes_nothing() {
        let devices = [device(1, Left, true), device(2, Right, true)];
        assert_eq!(plan_move(&devices, 1, Left), Some(vec![]));
    }

    #[test]
    fn active_client_occupies_shared_edge() {
        let devices = [device(1, Left, false), device(2, Left, true)];
        assert_eq!(occupants(&devices), [Some(2), None, None, None]);
        assert!(!is_placed(&devices, 1));
    }

    #[test]
    fn unplaced_client_pushes_occupant_to_free_edge() {
        let devices = [device(1, Left, false), device(2, Left, true)];
        let devices = moved(&devices, 1, Left);
        assert_eq!(occupants(&devices), [Some(1), Some(2), None, None]);
    }

    #[test]
    fn moved_client_is_always_shown_on_its_target() {
        // two inactive clients share the target edge
        let devices = [
            device(1, Right, false),
            device(2, Right, false),
            device(3, Left, false),
        ];
        let devices = moved(&devices, 3, Right);
        assert_eq!(occupant(&devices, Right).map(|d| d.handle), Some(3));
    }

    #[test]
    fn unplaced_client_cannot_displace_when_all_edges_are_taken() {
        let devices = [
            device(1, Left, true),
            device(2, Right, true),
            device(3, Top, true),
            device(4, Bottom, true),
            device(5, Left, false),
        ];
        assert_eq!(plan_move(&devices, 5, Top), None);
    }

    #[test]
    fn no_move_puts_two_active_clients_on_one_edge() {
        let devices = [
            device(1, Left, false),
            device(2, Left, true),
            device(3, Right, true),
            device(4, Bottom, false),
        ];
        for handle in 1..=4 {
            for target in EDGES {
                let devices = moved(&devices, handle, target);
                for edge in EDGES {
                    let active = devices.iter().filter(|d| d.active && d.pos == edge);
                    assert!(active.count() <= 1, "{handle} -> {target}: {devices:?}");
                }
            }
        }
    }

    #[test]
    fn unknown_client_cannot_be_moved() {
        assert_eq!(plan_move(&[], 1, Left), None);
    }

    #[test]
    fn snaps_to_nearest_edge() {
        for edge in EDGES {
            let (x, y) = edge_origin(edge);
            assert_eq!(snap_edge(x + 20.0, y - 15.0), Some(edge));
        }
        let (x, y) = unplaced_origin(0);
        assert_eq!(snap_edge(x, y), None);
    }
}
