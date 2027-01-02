use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, ScreenEdge,
    WindowIdentifier,
};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::connect::LanMouseConnection;

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle, Option<u16>),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered and acknowledged the connection.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is not triggered for unreachable clients and only
    /// when the capture was explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture), provided
    /// that the client was entered before.
    ClientLeft(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Debug)]
enum CaptureRequest {
    /// capture must release the mouse
    Release,
    ReleaseAt(ScreenEdge, u16, tokio::sync::oneshot::Sender<bool>),
    /// add a capture client
    Create(CaptureHandle, ScreenEdge, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// connect to a client in the background
    Connect(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// set the push needed to cross an edge
    SetEdgeResistance(u32),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        edge_resistance: u32,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            edge_resistance,
            state: Default::default(),
            serial: 0,
            entry_fraction: None,
            last_entry: None,
            window_identifier,
            notify_startup,
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(&self, handle: CaptureHandle, pos: ScreenEdge, capture_type: CaptureType) {
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    /// Connect to the client if it is not connected, without entering it.
    pub(crate) fn connect(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Connect(handle))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
    }

    pub(crate) async fn release_at(&self, pos: ScreenEdge, fraction: u16) -> bool {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send(CaptureRequest::ReleaseAt(pos, fraction, tx))
            .expect("channel closed");
        rx.await.unwrap_or(false)
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    pub(crate) fn set_edge_resistance(&mut self, distance: u32) {
        let _ = self
            .request_tx
            .send(CaptureRequest::SetEdgeResistance(distance));
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, ScreenEdge, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    /// push in pixels needed to cross an edge
    edge_resistance: u32,
    request_rx: Receiver<CaptureRequest>,
    state: State,
    serial: u32,
    entry_fraction: Option<u16>,
    /// Most recent cursor placement for an incoming crossing.
    last_entry: Option<(ScreenEdge, u16, Instant)>,
    window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    notify_startup: Option<CancellationToken>,
}

/// A peer configured in both directions reports one crossing twice: `Leave`
/// to our capture and `Enter` to our emulation, with the same position.
const DUPLICATE_ENTRY_WINDOW: Duration = Duration::from_millis(100);

fn next_serial(current: u32) -> u32 {
    current.wrapping_add(1).max(1)
}

fn matches_crossing(current: Option<u32>, received: u32) -> bool {
    // Older peers always reply with zero.
    current == Some(received) || received == 0
}

impl CaptureTask {
    /// Place the cursor for an incoming crossing, skipping a repeat of the
    /// placement that was just made for the same crossing. Returns whether the
    /// cursor is in place.
    async fn place_entry(
        &mut self,
        capture: &mut InputCapture,
        pos: ScreenEdge,
        fraction: u16,
    ) -> Result<bool, CaptureError> {
        if let Some((prev_pos, prev_fraction, at)) = self.last_entry {
            if prev_pos == pos && prev_fraction == fraction && at.elapsed() < DUPLICATE_ENTRY_WINDOW
            {
                log::debug!("edge-position entry: skipping duplicate placement on {pos} edge");
                return Ok(true);
            }
        }
        match capture.release_at(pos, fraction).await {
            // The system can refuse to place the cursor, e.g. on the Windows
            // lock screen. The capture itself still works.
            Err(CaptureError::Io(e)) => {
                log::warn!("could not place the cursor: {e}");
                return Ok(false);
            }
            result => result?,
        }
        self.last_entry = Some((pos, fraction, Instant::now()));
        Ok(true)
    }

    fn add_capture(&mut self, handle: CaptureHandle, pos: ScreenEdge, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, pos: ScreenEdge) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> ScreenEdge {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    fn get_type(&self, handle: CaptureHandle) -> CaptureType {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .2
    }

    async fn run(mut self) {
        if let Some(startup) = self.notify_startup.clone() {
            tokio::select! {
                _ = startup.cancelled() => {}
                _ = self.cancellation_token.cancelled() => return,
            }
        }
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            loop {
                tokio::select! {
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Reenable => break,
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release | CaptureRequest::ReleaseAt(..) | CaptureRequest::Connect(_) => { /* nothing to do */ }
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::SetEdgeResistance(distance) => self.edge_resistance = distance,
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new(self.backend, self.window_identifier.clone()) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };
        capture.set_edge_resistance(self.edge_resistance);

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;

        // A re-enabled capture starts a new crossing even for the same client.
        if self.active_client.is_some() {
            if let Err(e) = self.release_capture(&mut capture).await {
                log::warn!("could not release capture on shutdown: {e}");
            }
        }

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        loop {
            tokio::select! {
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                (handle, event) = self.conn.recv() => {
                    if let Some(active) = self.active_client {
                        if handle != active {
                            // we only care about events coming from the client we are currently connected to
                            // only `Ack` and `Leave` are relevant
                            continue
                        }
                    }

                    match event {
                        ProtoEvent::Ack(serial) if self.active_client == Some(handle)
                            && self.state == State::WaitingForAck
                            && matches_crossing(Some(self.serial), serial) => {
                            log::info!("client {handle} acknowledged the connection!");
                            self.state = State::Sending;
                            capture.confirm_crossing();
                            self.event_tx
                                .send(ICaptureEvent::ClientEntered(handle))
                                .expect("channel closed");
                        }
                        ProtoEvent::Leave(serial, fraction) => {
                            // The peer's connection outlives a deleted or deactivated
                            // client, so only the active client is known to have a capture.
                            let was_active = self.active_client == Some(handle);
                            // An ended crossing must not release a pending EnterOnly capture.
                            if !matches_crossing(was_active.then_some(self.serial), serial) {
                                continue;
                            }
                            if capture.active_pos().is_some() {
                                log::info!("releasing capture: left remote client device region");
                            }
                            self.release_capture(capture).await?;
                            if was_active {
                                if let Some(fraction) = fraction {
                                    let position = self.get_pos(handle);
                                    self.place_entry(capture, position, fraction).await?;
                                }
                            }
                        },
                        _ => {}
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Reenable => { /* already active */ },
                    CaptureRequest::Release => self.release_capture(capture).await?,
                    CaptureRequest::ReleaseAt(pos, fraction, done) => {
                        self.release_capture(capture).await?;
                        let placed = self.place_entry(capture, pos, fraction).await;
                        let _ = done.send(matches!(placed, Ok(true)));
                        placed?;
                    }
                    CaptureRequest::Connect(h) => {
                        // fails if it has to connect first, which goes on in the background
                        if let Err(e) = self.conn.send(ProtoEvent::Ping, h).await {
                            log::debug!("client {h}: {e}");
                        }
                    }
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p, t);
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        // If the capture we're tearing down is the
                        // currently-active one, treat this as a
                        // release for hook purposes. The release_capture
                        // path also clears active_client and flushes
                        // pressed-key state to the peer; without this,
                        // `cli deactivate` (or a hostname change
                        // re-creating the client) would skip leave_hook.
                        if self.active_client == Some(h) {
                            self.release_capture(capture).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                    CaptureRequest::SetEdgeResistance(distance) => {
                        self.edge_resistance = distance;
                        capture.set_edge_resistance(distance);
                    }
                },
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        let begin = matches!(event, CaptureEvent::Begin | CaptureEvent::BeginAt(_));
        let fraction = if let CaptureEvent::BeginAt(fraction) = event {
            Some(fraction)
        } else {
            None
        };
        if begin {
            if let Some(fraction) = fraction {
                let percent = f64::from(fraction) * 100.0 / f64::from(u16::MAX);
                let edge = self.get_pos(handle);
                log::info!(
                    "edge-position handoff: client={handle} type={:?} leaving={edge} entering={} position={percent:.3}% from top/left ({:.3}% from bottom/right) fraction={fraction}",
                    self.get_type(handle),
                    edge.pos.opposite(),
                    100.0 - percent
                );
            }
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle, fraction))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            if begin {
                // these only exist while the peer is connected
                capture.confirm_crossing();
            }
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if begin && Some(handle) != self.active_client {
            self.serial = next_serial(self.serial);
            self.entry_fraction = fraction;
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
        }

        let event = match event {
            CaptureEvent::Input(e) if self.state == State::Sending => ProtoEvent::Input(e),
            // Until acknowledged, repeat the original Enter only for the active crossing.
            _ if self.active_client == Some(handle) => {
                let opposite_pos = to_proto_pos(self.get_pos(handle).pos.opposite());
                ProtoEvent::Enter(opposite_pos, self.entry_fraction, self.serial)
            }
            _ => return Ok(()),
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle). The send just failed, so
            // skip the key-up/Leave messages: they fail the same way and
            // each logs a warning on every edge crossing.
            self.release_capture_with(capture, false).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        self.release_capture_with(capture, true).await
    }

    async fn release_capture_with(
        &mut self,
        capture: &mut InputCapture,
        notify_peer: bool,
    ) -> Result<(), CaptureError> {
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing. Without an `Ack` it was never entered.
            if std::mem::take(&mut self.state) == State::Sending {
                self.event_tx
                    .send(ICaptureEvent::ClientLeft(handle))
                    .expect("channel closed");
            }
            if !notify_peer {
                capture.take_pressed_keys();
                return capture.release().await;
            }
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in capture.take_pressed_keys() {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self
                .conn
                .send(ProtoEvent::Leave(self.serial, None), handle)
                .await
            {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        capture.release().await
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// waiting for connection
    #[default]
    WaitingForAck,
    /// connected
    Sending,
}

pub(crate) fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_and_leave_must_match_the_crossing_or_be_unnumbered() {
        assert!(matches_crossing(Some(2), 2));
        assert!(!matches_crossing(Some(2), 1));
        assert!(!matches_crossing(Some(2), 3));
        assert!(matches_crossing(Some(2), 0));
        assert!(!matches_crossing(None, 2));
        assert!(matches_crossing(None, 0));
    }

    #[test]
    fn crossing_serial_skips_zero() {
        assert_eq!(next_serial(0), 1);
        assert_eq!(next_serial(1), 2);
        assert_eq!(next_serial(u32::MAX), 1);
    }
}
