//! Resolution-independent desktop edge coordinates.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Desktop coordinates; right and bottom are exclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl Rect {
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        self.left <= x && x < self.right && self.top <= y && y < self.bottom
    }

    /// whether the point lies past `edge`, regardless of the other axis
    fn is_past(&self, edge: Edge, (x, y): (f64, f64)) -> bool {
        match edge {
            Edge::Left => x < self.left,
            Edge::Right => x >= self.right,
            Edge::Top => y < self.top,
            Edge::Bottom => y >= self.bottom,
        }
    }

    /// the closest point inside, i.e. where the cursor is held back
    pub fn clamp(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            x.clamp(self.left, (self.right - 1.0).max(self.left)),
            y.clamp(self.top, (self.bottom - 1.0).max(self.top)),
        )
    }

    /// how far out `edge` is, larger is further
    pub fn extent(&self, edge: Edge) -> f64 {
        match edge {
            Edge::Left => -self.left,
            Edge::Right => self.right,
            Edge::Top => -self.top,
            Edge::Bottom => self.bottom,
        }
    }

    /// whether `other` lies directly against a stretch of `edge`
    fn is_adjacent(&self, edge: Edge, other: &Rect) -> bool {
        let touches = match edge {
            Edge::Left => other.right == self.left,
            Edge::Right => other.left == self.right,
            Edge::Top => other.bottom == self.top,
            Edge::Bottom => other.top == self.bottom,
        };
        let overlaps = match edge {
            Edge::Left | Edge::Right => other.top < self.bottom && self.top < other.bottom,
            Edge::Top | Edge::Bottom => other.left < self.right && self.left < other.right,
        };
        touches && overlaps
    }
}

/// Time without a push after which [`Resistance`] starts over.
pub const PUSH_WINDOW_MS: u32 = 250;

/// Holds the cursor back at an edge until it was pushed far enough past it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Resistance {
    /// push needed to cross in pixels, 0 crosses immediately
    distance: f64,
    push: Option<Push>,
}

#[derive(Clone, Copy, Debug)]
struct Push {
    edge: (Edge, Attachment),
    distance: f64,
    time: u32,
}

impl Resistance {
    pub const fn new(distance: f64) -> Self {
        Self {
            distance,
            push: None,
        }
    }

    /// Add a motion past `edge` that is held back at `from` instead of reaching
    /// `curr`. `time` is in milliseconds and may wrap around. Returns the
    /// part of the needed push that is done, which is 1 when it crosses.
    pub fn push(
        &mut self,
        edge: (Edge, Attachment),
        from: Rect,
        curr: (f64, f64),
        time: u32,
    ) -> f64 {
        let held = from.clamp(curr);
        let motion = match edge.0 {
            Edge::Left | Edge::Right => (curr.0 - held.0).abs(),
            Edge::Top | Edge::Bottom => (curr.1 - held.1).abs(),
        };
        let pushed = self
            .push
            .filter(|p| p.edge == edge && time.wrapping_sub(p.time) <= PUSH_WINDOW_MS)
            .map_or(0.0, |p| p.distance);
        let distance = pushed + motion;
        let crosses = distance >= self.distance;
        self.push = (!crosses).then_some(Push {
            edge,
            distance,
            time,
        });
        if crosses {
            1.0
        } else {
            distance / self.distance
        }
    }

    /// The part of the needed push that is done at `time`.
    pub fn progress(&self, time: u32) -> f64 {
        self.push
            .filter(|p| time.wrapping_sub(p.time) <= PUSH_WINDOW_MS)
            .map_or(0.0, |p| p.distance / self.distance)
    }

    /// Start over, e.g. after the cursor was placed somewhere else.
    pub fn reset(&mut self) {
        self.push = None;
    }
}

/// Identifies a monitor by a hash of the name the OS knows it by, so that it
/// stays the same across restarts and can be copied freely.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MonitorId(u64);

impl MonitorId {
    pub fn new(name: &str) -> Self {
        // FNV-1a
        Self(name.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    pub id: MonitorId,
    pub rect: Rect,
    pub primary: bool,
}

/// The part of the desktop whose edge leads to a client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Attachment {
    /// a single monitor, chosen by [`attached`]
    #[default]
    Auto,
    /// the outermost edge of all monitors together
    Desktop,
    /// this monitor, or the automatic choice while its edge is not available
    Monitor(MonitorId),
}

/// Whether no other monitor lies against this edge. The cursor moves on to the
/// other monitor there, so only free edges can lead to a client.
pub fn is_free(monitors: &[Monitor], index: usize, edge: Edge) -> bool {
    let rect = monitors[index].rect;
    !monitors
        .iter()
        .any(|other| rect.is_adjacent(edge, &other.rect))
}

/// Index of the monitor that a client at `edge` is attached to. For
/// [`Attachment::Desktop`] this is the monitor standing in for all of them.
///
/// The automatic choice is the primary monitor, or the one furthest out if the
/// edge of the primary monitor is not free. `None` only without monitors.
pub fn attached(monitors: &[Monitor], edge: Edge, attachment: Attachment) -> Option<usize> {
    let free = || (0..monitors.len()).filter(|&i| is_free(monitors, i, edge));
    if let Attachment::Monitor(id) = attachment {
        if let Some(index) = free().find(|&i| monitors[i].id == id) {
            return Some(index);
        }
    }
    free().find(|&i| monitors[i].primary).or_else(|| {
        free().reduce(|a, b| {
            let further = monitors[b].rect.extent(edge) > monitors[a].rect.extent(edge);
            if further { b } else { a }
        })
    })
}

/// Whether another monitor stands in because the attached one is not available.
/// A client of that monitor takes precedence, see [`crossed`].
pub fn is_fallback(monitors: &[Monitor], edge: Edge, attachment: Attachment) -> bool {
    match (attachment, attached(monitors, edge, attachment)) {
        (Attachment::Monitor(id), Some(index)) => monitors[index].id != id,
        _ => false,
    }
}

/// The displays whose combined edge leads to a client. Positions along the
/// edge are relative to their [`bounds`].
pub fn area(monitors: &[Monitor], edge: Edge, attachment: Attachment) -> Vec<Rect> {
    match attachment {
        Attachment::Desktop => monitors.iter().map(|m| m.rect).collect(),
        _ => attached(monitors, edge, attachment)
            .map(|i| monitors[i].rect)
            .into_iter()
            .collect(),
    }
}

/// Index of the edge that is crossed when the cursor moves from `prev` to
/// `curr`, where it would be without being held back by the desktop bounds.
///
/// A client attached to the very monitor that is left takes precedence over one
/// that only falls back to it, and both over the edge of the whole desktop.
pub fn crossed(
    monitors: &[Monitor],
    edges: &[(Edge, Attachment)],
    prev: (f64, f64),
    curr: (f64, f64),
) -> Option<usize> {
    let from = monitors.iter().position(|m| m.rect.contains(prev))?;
    if monitors.iter().any(|m| m.rect.contains(curr)) {
        return None;
    }
    let leaves = |&(edge, attachment): &(Edge, Attachment)| {
        attachment != Attachment::Desktop
            && monitors[from].rect.is_past(edge, curr)
            && attached(monitors, edge, attachment) == Some(from)
    };
    let exact = Attachment::Monitor(monitors[from].id);
    edges
        .iter()
        .position(|e| e.1 == exact && leaves(e))
        .or_else(|| edges.iter().position(leaves))
        .or_else(|| {
            edges.iter().position(|&(edge, attachment)| {
                attachment == Attachment::Desktop
                    && monitors.iter().all(|m| m.rect.is_past(edge, curr))
            })
        })
}

/// Index of the closest edge that the cursor can cross from `at`, if it is at
/// most `share` of the shorter side of the monitor away.
pub fn near(
    monitors: &[Monitor],
    edges: &[(Edge, Attachment)],
    at: (f64, f64),
    share: f64,
) -> Option<usize> {
    let rect = monitors.iter().find(|m| m.rect.contains(at))?.rect;
    let limit = share * (rect.right - rect.left).min(rect.bottom - rect.top);
    [
        (at.0 - rect.left, (rect.left - 1.0, at.1)),
        (rect.right - 1.0 - at.0, (rect.right, at.1)),
        (at.1 - rect.top, (at.0, rect.top - 1.0)),
        (rect.bottom - 1.0 - at.1, (at.0, rect.bottom)),
    ]
    .into_iter()
    .filter(|&(distance, _)| distance <= limit)
    .filter_map(|(distance, past)| Some((distance, crossed(monitors, edges, at, past)?)))
    .min_by(|a, b| a.0.total_cmp(&b.0))
    .map(|(_, i)| i)
}

/// The previous cursor position to compare the next one with, after moving from
/// `prev` to `curr` without crossing an edge that leads to a client.
///
/// The desktop bounds hold the cursor back. Without accounting for that, it
/// would count as outside after sliding over from a monitor without a client,
/// and could not cross the edge of the next one.
pub fn held_back(monitors: &[Monitor], prev: (f64, f64), curr: (f64, f64)) -> (f64, f64) {
    if !monitors.iter().any(|m| m.rect.contains(prev)) {
        return curr;
    }
    let distance = |p: (f64, f64)| (p.0 - curr.0).powi(2) + (p.1 - curr.1).powi(2);
    monitors
        .iter()
        .map(|m| m.rect.clamp(curr))
        .min_by(|&a, &b| distance(a).total_cmp(&distance(b)))
        .unwrap_or(curr)
}

pub fn bounds(displays: &[Rect]) -> Option<Rect> {
    displays.iter().copied().reduce(|a, b| Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    })
}

/// Fraction from the top (vertical edges) or left (horizontal edges).
pub fn fraction(bounds: Rect, edge: Edge, x: f64, y: f64) -> u16 {
    let (value, start, end) = match edge {
        Edge::Left | Edge::Right => (y, bounds.top, bounds.bottom),
        Edge::Top | Edge::Bottom => (x, bounds.left, bounds.right),
    };
    (((value - start) / (end - start - 1.0).max(1.0)).clamp(0.0, 1.0) * f64::from(u16::MAX)).round()
        as u16
}

/// Place just inside the outer desktop edge. Gaps select the nearest real
/// segment of that edge, rather than placing the cursor outside a monitor.
pub fn entry(displays: &[Rect], edge: Edge, fraction: u16) -> Option<(f64, f64)> {
    let b = bounds(displays)?;
    let vertical = matches!(edge, Edge::Left | Edge::Right);
    let (start, end) = if vertical {
        (b.top, b.bottom)
    } else {
        (b.left, b.right)
    };
    let target = start + f64::from(fraction) / f64::from(u16::MAX) * (end - start - 1.0).max(0.0);
    displays
        .iter()
        .filter(|d| match edge {
            Edge::Left => d.left == b.left,
            Edge::Right => d.right == b.right,
            Edge::Top => d.top == b.top,
            Edge::Bottom => d.bottom == b.bottom,
        })
        .map(|d| {
            let inset = |min: f64, max: f64| (min + 1.0).min(max - 1.0).max(min);
            let along = if vertical {
                target.clamp(
                    inset(d.top, d.bottom),
                    (d.bottom - 2.0).max(inset(d.top, d.bottom)),
                )
            } else {
                target.clamp(
                    inset(d.left, d.right),
                    (d.right - 2.0).max(inset(d.left, d.right)),
                )
            };
            let point = match edge {
                Edge::Left => (inset(d.left, d.right), along),
                Edge::Right => ((d.right - 2.0).max(d.left), along),
                Edge::Top => (along, inset(d.top, d.bottom)),
                Edge::Bottom => (along, (d.bottom - 2.0).max(d.top)),
            };
            ((along - target).abs(), point)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, point)| point)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_between_different_sizes_and_origins() {
        let source = Rect {
            left: -1920.,
            top: -100.,
            right: 0.,
            bottom: 901.,
        };
        let destination = Rect {
            left: 100.,
            top: 50.,
            right: 2660.,
            bottom: 2051.,
        };
        let f = fraction(source, Edge::Right, -1., 800.);
        let (x, y) = entry(&[destination], Edge::Left, f).unwrap();
        assert_eq!(x, 101.);
        assert!((y - 1850.).abs() < 0.1);
        let f = fraction(source, Edge::Bottom, -960., 900.);
        let (x, y) = entry(&[destination], Edge::Top, f).unwrap();
        assert!((x - 1380.).abs() < 1.);
        assert_eq!(y, 51.);
    }

    #[test]
    fn corners_and_gaps_stay_inside_real_displays() {
        let displays = [
            Rect {
                left: -100.,
                top: 0.,
                right: 100.,
                bottom: 100.,
            },
            Rect {
                left: -100.,
                top: 200.,
                right: 100.,
                bottom: 300.,
            },
        ];
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            for f in [0, u16::MAX / 2, u16::MAX] {
                let (x, y) = entry(&displays, edge, f).unwrap();
                assert!(
                    displays
                        .iter()
                        .any(|d| x > d.left && x < d.right - 1. && y > d.top && y < d.bottom - 1.)
                );
            }
        }
        assert!(entry(&[], Edge::Left, 0).is_none());
    }

    fn monitor(name: &str, x: f64, y: f64, width: f64, height: f64, primary: bool) -> Monitor {
        Monitor {
            id: MonitorId::new(name),
            rect: Rect {
                left: x,
                top: y,
                right: x + width,
                bottom: y + height,
            },
            primary,
        }
    }

    /// a small monitor to the left of a larger primary one, tops aligned
    fn side_by_side() -> [Monitor; 2] {
        [
            monitor("main", 0., 0., 3840., 2160., true),
            monitor("side", -2560., 0., 2560., 1440., false),
        ]
    }

    const MAIN: usize = 0;
    const SIDE: usize = 1;

    fn on(name: &str) -> Attachment {
        Attachment::Monitor(MonitorId::new(name))
    }

    #[test]
    fn edges_between_monitors_are_not_free() {
        let monitors = side_by_side();
        assert!(!is_free(&monitors, MAIN, Edge::Left));
        assert!(!is_free(&monitors, SIDE, Edge::Right));
        for edge in [Edge::Right, Edge::Top, Edge::Bottom] {
            assert!(is_free(&monitors, MAIN, edge));
        }
        for edge in [Edge::Left, Edge::Top, Edge::Bottom] {
            assert!(is_free(&monitors, SIDE, edge));
        }
    }

    #[test]
    fn monitors_touching_at_a_corner_keep_their_edges() {
        let monitors = [
            monitor("a", 0., 0., 100., 100., true),
            monitor("b", 100., 100., 100., 100., false),
        ];
        assert!(is_free(&monitors, 0, Edge::Right));
        assert!(is_free(&monitors, 0, Edge::Bottom));
    }

    #[test]
    fn automatic_choice_prefers_the_primary_monitor() {
        let monitors = side_by_side();
        for edge in [Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(attached(&monitors, edge, Attachment::Auto), Some(MAIN));
        }
        assert_eq!(
            attached(&monitors, Edge::Left, Attachment::Auto),
            Some(SIDE)
        );
        assert_eq!(attached(&[], Edge::Left, Attachment::Auto), None);
    }

    #[test]
    fn unavailable_monitor_falls_back_to_the_automatic_choice() {
        let monitors = side_by_side();
        assert_eq!(attached(&monitors, Edge::Top, on("side")), Some(SIDE));
        assert_eq!(attached(&monitors, Edge::Top, on("unplugged")), Some(MAIN));
        // covered by the other monitor
        assert_eq!(attached(&monitors, Edge::Left, on("main")), Some(SIDE));
    }

    #[test]
    fn only_the_attached_monitor_crosses() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("main"))];
        let up = |x: f64| crossed(&monitors, &edges, (x, 0.), (x, -5.));
        assert_eq!(up(100.), Some(0));
        assert_eq!(up(-100.), None);
    }

    #[test]
    fn monitors_on_one_side_lead_to_different_clients() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("main")), (Edge::Top, on("side"))];
        let up = |x: f64| crossed(&monitors, &edges, (x, 0.), (x, -5.));
        assert_eq!(up(100.), Some(0));
        assert_eq!(up(-100.), Some(1));
    }

    #[test]
    fn edge_that_is_not_outermost_crosses() {
        let monitors = side_by_side();
        let edges = [(Edge::Bottom, on("side"))];
        let down = crossed(&monitors, &edges, (-100., 1439.), (-100., 1450.));
        assert_eq!(down, Some(0));
        // the same client on the whole desktop is below the lower monitor
        let edges = [(Edge::Bottom, Attachment::Desktop)];
        let down = crossed(&monitors, &edges, (-100., 1439.), (-100., 1450.));
        assert_eq!(down, None);
    }

    #[test]
    fn moving_between_monitors_does_not_cross() {
        let monitors = side_by_side();
        let edges = [(Edge::Left, on("side")), (Edge::Left, Attachment::Desktop)];
        assert_eq!(crossed(&monitors, &edges, (5., 100.), (-5., 100.)), None);
        // the part of the primary monitor's left edge below the other monitor
        assert_eq!(crossed(&monitors, &edges, (5., 2000.), (-5., 2000.)), None);
    }

    #[test]
    fn whole_desktop_crosses_from_every_monitor() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, Attachment::Desktop)];
        for x in [-100., 100.] {
            assert_eq!(crossed(&monitors, &edges, (x, 0.), (x, -5.)), Some(0));
        }
    }

    #[test]
    fn attached_client_takes_precedence() {
        let monitors = side_by_side();
        let edges = [
            (Edge::Top, Attachment::Desktop),
            (Edge::Top, on("unplugged")),
            (Edge::Top, on("main")),
        ];
        let up = |edges: &[_], x: f64| crossed(&monitors, edges, (x, 0.), (x, -5.));
        assert_eq!(up(&edges, 100.), Some(2));
        assert_eq!(up(&edges[..2], 100.), Some(1));
        assert_eq!(up(&edges, -100.), Some(0));
    }

    #[test]
    fn full_edge_of_the_attached_monitor_is_used() {
        let monitors = side_by_side();
        let area = area(&monitors, Edge::Left, on("side"));
        let bounds = bounds(&area).unwrap();
        assert_eq!(fraction(bounds, Edge::Left, -2560., 1439.), u16::MAX);
        let (_, y) = entry(&area, Edge::Left, u16::MAX / 2).unwrap();
        assert!((y - 720.).abs() < 1.);
    }

    #[test]
    fn sliding_onto_another_monitor_can_still_cross() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("main"))];
        // over the corner in a single move
        let (prev, curr) = ((-5., 0.), (40., -10.));
        assert_eq!(crossed(&monitors, &edges, prev, curr), None);
        let prev = held_back(&monitors, prev, curr);
        assert_eq!(prev, (40., 0.));
        assert_eq!(crossed(&monitors, &edges, prev, (41., -9.)), Some(0));
    }

    #[test]
    fn near_finds_edges_that_can_be_crossed() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("main")), (Edge::Left, on("side"))];
        // 1% is 21.6 px on the primary monitor and 14.4 px on the other
        let near = |x: f64, y: f64| near(&monitors, &edges, (x, y), 0.01);
        assert_eq!(near(100., 21.), Some(0));
        assert_eq!(near(100., 22.), None);
        assert_eq!(near(-2550., 700.), Some(1));
        // no client above the other monitor, and no crossing between them
        assert_eq!(near(-100., 0.), None);
        assert_eq!(near(0., 700.), None);
        // outside of every monitor
        assert_eq!(near(100., -5.), None);
    }

    #[test]
    fn near_prefers_the_closer_edge_in_a_corner() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("side")), (Edge::Left, on("side"))];
        let near = |x: f64, y: f64| near(&monitors, &edges, (x, y), 0.01);
        assert_eq!(near(-2558., 5.), Some(1));
        assert_eq!(near(-2550., 1.), Some(0));
    }

    fn push_right(resistance: &mut Resistance, pixels: f64, time: u32) -> bool {
        let main = side_by_side()[MAIN].rect;
        let curr = (main.right - 1. + pixels, 100.);
        resistance.push((Edge::Right, Attachment::Auto), main, curr, time) >= 1.0
    }

    #[test]
    fn crossing_takes_the_configured_push() {
        let mut resistance = Resistance::new(50.);
        assert!(!push_right(&mut resistance, 30., 0));
        assert_eq!(resistance.progress(10), 0.6);
        assert!(!push_right(&mut resistance, 19., 10));
        assert!(push_right(&mut resistance, 1., 20));
        // the next crossing starts over
        assert!(!push_right(&mut resistance, 49., 30));
        resistance.reset();
        assert!(!push_right(&mut resistance, 49., 40));
        // a quick move crosses at once
        assert!(push_right(&mut Resistance::new(50.), 50., 0));
    }

    #[test]
    fn push_is_forgotten_after_a_pause() {
        let mut resistance = Resistance::new(50.);
        // the time wraps around in between
        assert!(!push_right(&mut resistance, 30., u32::MAX - 100));
        assert!(!push_right(&mut resistance, 10., 149));
        assert_eq!(resistance.progress(399), 0.8);
        assert_eq!(resistance.progress(400), 0.0);
        assert!(!push_right(&mut resistance, 40., 400));
        assert!(push_right(&mut resistance, 10., 650));
    }

    #[test]
    fn push_does_not_carry_over_to_another_edge() {
        let mut resistance = Resistance::new(50.);
        let main = side_by_side()[MAIN].rect;
        assert!(!push_right(&mut resistance, 40., 0));
        let up = (Edge::Top, Attachment::Auto);
        assert!(resistance.push(up, main, (100., -40.), 10) < 1.0);
    }

    #[test]
    fn sliding_along_the_edge_is_no_push() {
        let mut resistance = Resistance::new(50.);
        let main = side_by_side()[MAIN].rect;
        let edge = (Edge::Right, Attachment::Auto);
        for i in 0..40 {
            let curr = (main.right, 100. + f64::from(i) * 20.);
            assert!(resistance.push(edge, main, curr, i as u32) < 1.0);
        }
    }

    #[test]
    fn no_resistance_crosses_at_once() {
        assert!(push_right(&mut Resistance::new(0.), 1., 0));
    }

    #[test]
    fn cursor_outside_has_to_return_before_crossing_again() {
        let monitors = side_by_side();
        let edges = [(Edge::Top, on("main"))];
        // released while still pushing against the edge
        let (prev, curr) = ((40., -10.), (40., -12.));
        assert_eq!(crossed(&monitors, &edges, prev, curr), None);
        assert_eq!(held_back(&monitors, prev, curr), curr);
    }
}
