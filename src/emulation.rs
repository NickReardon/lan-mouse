use crate::client::ClientManager;
use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{
    EmulationError, EmulationHandle, InputEmulation, InputEmulationError, WindowIdentifier,
};
use input_event::{Event, KeyboardEvent, PointerEvent};
use lan_mouse_proto::{Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// Normalized entry coordinate, once per capture session.
        fraction: Option<u16>,
        serial: u32,
        placement: u64,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// the system refused the input of this handle, e.g. because it is locked
    Refused(EmulationHandle),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// capture should be released
    ReleaseNotify,
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
    /// the peer told where this device is relative to it
    Placed {
        fingerprint: String,
        pos: Position,
        changed: u64,
    },
}

enum EmulationRequest {
    Reenable,
    EntryReady(SocketAddr, u32, u64),
    Release(SocketAddr, Option<u16>),
    ChangePort(u16),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: LanMouseListener,
        client_manager: ClientManager,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let emulation_proxy = EmulationProxy::new(backend, window_id, notify_startup);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            client_manager,
            emulation_proxy,
            request_rx,
            event_tx,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn entry_ready(&self, addr: SocketAddr, serial: u32, placement: u64) {
        self.request_tx
            .send(EmulationRequest::EntryReady(addr, serial, placement))
            .expect("channel closed");
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr, fraction: Option<u16>) {
        self.request_tx
            .send(EmulationRequest::Release(addr, fraction))
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

struct ListenTask {
    listener: LanMouseListener,
    client_manager: ClientManager,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Crossing {
    serial: u32,
    phase: Phase,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    Placing(u64),
    Ready,
    #[default]
    Left,
}

#[derive(Debug, PartialEq, Eq)]
enum EnterAction {
    Start,
    Ack,
    Leave,
    Ignore,
}

impl Crossing {
    fn is_older(&self, serial: u32) -> bool {
        // Compare within half the serial space. Zero is unnumbered, even at wrap.
        self.serial != 0 && serial != 0 && (serial.wrapping_sub(self.serial) as i32) < 0
    }

    fn enter(&mut self, serial: u32, placement: Option<u64>) -> EnterAction {
        if self.is_older(serial) {
            return EnterAction::Ignore;
        }
        if serial == self.serial {
            match self.phase {
                Phase::Placing(_) => return EnterAction::Ignore,
                Phase::Ready => return EnterAction::Ack,
                // The sender may still be waiting for Ack if our Leave was lost.
                Phase::Left if serial != 0 => return EnterAction::Leave,
                Phase::Left => {} // Legacy senders reuse zero after Leave.
            }
        }
        self.serial = serial;
        self.phase = placement.map_or(Phase::Ready, Phase::Placing);
        EnterAction::Start
    }

    fn entry_ready(&mut self, serial: u32, placement: u64) -> bool {
        if self.serial != serial || self.phase != Phase::Placing(placement) {
            return false;
        }
        self.phase = Phase::Ready;
        true
    }

    fn leave(&mut self, serial: u32) -> bool {
        if self.is_older(serial) {
            return false;
        }
        self.serial = serial;
        self.return_cursor();
        true
    }

    fn return_cursor(&mut self) -> u32 {
        self.phase = Phase::Left;
        self.serial
    }
}

fn release_owner(
    owners: &mut HashMap<EmulationHandle, SocketAddr>,
    handle: EmulationHandle,
    addr: SocketAddr,
) -> bool {
    if owners.get(&handle) != Some(&addr) {
        return false;
    }
    owners.remove(&handle);
    true
}

fn timed_out_connections(
    last_response: &mut HashMap<SocketAddr, (Instant, EmulationHandle)>,
    owners: &mut HashMap<EmulationHandle, SocketAddr>,
) -> Vec<(SocketAddr, Option<EmulationHandle>)> {
    last_response
        .extract_if(|_, (instant, _)| instant.elapsed() > RESPONSE_TIMEOUT)
        .map(|(addr, (_, handle))| {
            let release = release_owner(owners, handle, addr);
            (addr, release.then_some(handle))
        })
        .collect()
}

// A previous connection can still be flushing releases before Leave.
fn is_release(event: Event) -> bool {
    matches!(
        event,
        Event::Keyboard(KeyboardEvent::Key { state: 0, .. })
            | Event::Pointer(PointerEvent::Button { state: 0, .. })
            | Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            })
    )
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut last_response = HashMap::new();
        // Pings keep a connection alive but never transfer its device.
        let mut owners = HashMap::new();
        let mut rejected_connections = HashMap::new();
        let mut entered = HashMap::<SocketAddr, Crossing>::new();
        // A placement can outlive a connection. A restarted peer can reuse both
        // its address and its serial while the old completion is still queued.
        let mut next_placement = 0u64;
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr, handle }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, (Instant::now(), handle));
                        match event {
                            ProtoEvent::Enter(pos, fraction, serial) => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    let replacing = entered.contains_key(&addr);
                                    let placement = next_placement;
                                    let crossing = entered.entry(addr).or_default();
                                    match crossing.enter(serial, fraction.map(|_| placement)) {
                                        EnterAction::Ignore => continue,
                                        EnterAction::Ack => {
                                            self.listener.reply(addr, ProtoEvent::Ack(serial)).await;
                                            continue;
                                        }
                                        EnterAction::Leave => {
                                            self.listener.reply(addr, ProtoEvent::Leave(serial, None)).await;
                                            continue;
                                        }
                                        EnterAction::Start => next_placement = next_placement.wrapping_add(1),
                                    }
                                    // A lost Leave can strand held keys on this address's device.
                                    if replacing && release_owner(&mut owners, handle, addr) {
                                        self.emulation_proxy.remove(handle);
                                    }
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.event_tx.send(EmulationEvent::ReleaseNotify).expect("channel closed");
                                    if fraction.is_none() { self.listener.reply(addr, ProtoEvent::Ack(serial)).await; }
                                    self.event_tx.send(EmulationEvent::Entered {
                                        addr, pos: to_ipc_pos(pos), fraction, serial, placement, fingerprint,
                                    }).expect("channel closed");
                                }
                            }
                            ProtoEvent::Leave(serial, _) => {
                                if !entered.entry(addr).or_default().leave(serial) {
                                    continue;
                                }
                                if release_owner(&mut owners, handle, addr) {
                                    self.emulation_proxy.remove(handle);
                                }
                            }
                            ProtoEvent::Input(event) => {
                                if owners.get(&handle) != Some(&addr) {
                                    if is_release(event) {
                                        continue;
                                    }
                                    if owners.insert(handle, addr).is_some() {
                                        // Clear old presses before the new sender's first input.
                                        self.emulation_proxy.remove(handle);
                                    }
                                }
                                self.emulation_proxy.consume(event, handle);
                            }
                            ProtoEvent::Ping => {
                                self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.emulation_active.get())).await;
                                let fingerprint = self.listener.get_certificate_fingerprint(addr).await;
                                let placed = fingerprint.and_then(|fp| self.client_manager.placed_event(&fp));
                                if let Some(placed) = placed {
                                    // old peers skip this, see `Hello` below
                                    self.listener.reply(addr, placed).await;
                                }
                            }
                            ProtoEvent::Placed { pos, changed } => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    self.event_tx.send(EmulationEvent::Placed { fingerprint, pos, changed }).expect("channel closed");
                                }
                            }
                            // Peer's version handshake reply (or proactive Hello
                            // from an older main build). We already sent our own
                            // Hello on Accept, so record the peer's commit without
                            // echoing again.
                            ProtoEvent::Hello { commit } => {
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, handle, fingerprint }) => {
                        // A restarted peer may reuse the address and restart its serials.
                        entered.remove(&addr);
                        if let Some((_, previous)) = last_response.remove(&addr) {
                            if release_owner(&mut owners, previous, addr) {
                                self.emulation_proxy.remove(previous);
                            }
                        }
                        if let Some(&owner) = owners.get(&handle) {
                            let expired = last_response.get(&owner)
                                .is_none_or(|(last, _)| last.elapsed() > RESPONSE_TIMEOUT);
                            if owner == addr || expired
                                || self.listener.get_certificate_fingerprint(owner).await.is_none()
                            {
                                owners.remove(&handle);
                                self.emulation_proxy.remove(handle);
                            }
                        }
                        // Even a pre-created device with no input needs timeout cleanup.
                        last_response.insert(addr, (Instant::now(), handle));
                        owners.entry(handle).or_insert(addr);
                        // some backends need time to set up a client's devices
                        self.emulation_proxy.create(handle);
                        // Initiate the version handshake from the listen side: v0.11.0
                        // connect-side receive_loop silently skips unknown EventType::Hello,
                        // whereas v0.11.0 listeners would drop the connection (#559).
                        self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    if let EmulationEvent::Refused(handle) = event {
                        // Input that was already on its way may be refused after this.
                        if let Some(addr) = owners.remove(&handle) {
                            log::info!("handing the cursor back to {addr}: the system refuses input");
                            let serial = entered.get_mut(&addr).map_or(0, Crossing::return_cursor);
                            self.emulation_proxy.remove(handle);
                            self.listener.reply(addr, ProtoEvent::Leave(serial, None)).await;
                        }
                        continue;
                    }
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    EmulationRequest::EntryReady(addr, serial, placement) => {
                        if entered.get_mut(&addr).is_some_and(|c| c.entry_ready(serial, placement)) {
                            self.listener.reply(addr, ProtoEvent::Ack(serial)).await;
                        }
                    },
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr, fraction) => {
                        let serial = entered.get_mut(&addr).map_or(0, Crossing::return_cursor);
                        // a peer that timed out was already released
                        if let Some(&(_, handle)) = last_response.get(&addr) {
                            if release_owner(&mut owners, handle, addr) {
                                self.emulation_proxy.remove(handle);
                            }
                        }
                        self.listener.reply(addr, ProtoEvent::Leave(serial, fraction)).await;
                    },
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    for (addr, release) in timed_out_connections(&mut last_response, &mut owners) {
                        entered.remove(&addr);
                        if let Some(handle) = release {
                            log::warn!("releasing keys: {addr} not responding!");
                            self.emulation_proxy.remove(handle);
                        }
                        self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                    }
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Create(EmulationHandle),
    Input(Event, EmulationHandle),
    Remove(EmulationHandle),
    Terminate,
    Reenable,
}

impl EmulationProxy {
    fn new(
        backend: Option<input_emulation::Backend>,
        window_id: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            window_id,
            notify_startup,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        if let EmulationEvent::EmulationEnabled = event {
            self.emulation_active.replace(true);
        }
        if let EmulationEvent::EmulationDisabled = event {
            self.emulation_active.replace(false);
        }
        event
    }

    fn create(&self, handle: EmulationHandle) {
        self.request_tx
            .send(ProxyRequest::Create(handle))
            .expect("channel closed");
    }

    fn consume(&self, event: Event, handle: EmulationHandle) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Input(event, handle))
                .expect("channel closed");
        }
    }

    fn remove(&self, handle: EmulationHandle) {
        self.request_tx
            .send(ProxyRequest::Remove(handle))
            .expect("channel closed");
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashSet<EmulationHandle>,
    window_id: Arc<Mutex<Option<input_emulation::WindowIdentifier>>>,
    notify_startup: Option<CancellationToken>,
}

impl EmulationTask {
    async fn run(mut self) {
        if let Some(startup) = self.notify_startup.clone() {
            tokio::select! {
                _ = startup.cancelled() => {}
                // emulation is not active yet -> other requests are ignored
                _ = wait_for_termination(&mut self.request_rx) => return,
            }
        }
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // wait for reenable request
            loop {
                match self.request_rx.recv().await.expect("channel closed") {
                    ProxyRequest::Reenable => break,
                    ProxyRequest::Terminate => return,
                    ProxyRequest::Create(..) => { /* created on first input */ }
                    ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
                    ProxyRequest::Remove(..) => { /* emulation inactive => ignore */ }
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend, self.window_id.clone()) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in &self.handles {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Create(handle) => {
                        if self.handles.insert(handle) {
                            emulation.create(handle).await;
                        }
                    }
                    ProxyRequest::Input(event, handle) => {
                        if self.handles.insert(handle) {
                            emulation.create(handle).await;
                        }
                        match emulation.consume(event, handle).await {
                            Err(EmulationError::Refused) => {
                                self.event_tx.send(EmulationEvent::Refused(handle)).expect("channel closed");
                            }
                            result => result?,
                        }
                    },
                    ProxyRequest::Remove(handle) => {
                        if self.handles.remove(&handle) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }
}

pub(crate) fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Create(_) => continue,
            ProxyRequest::Input(_, _) => continue,
            ProxyRequest::Remove(_) => continue,
            ProxyRequest::Reenable => continue,
        }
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
    use std::net::{IpAddr, Ipv4Addr};

    const FIRST: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1001);
    const SECOND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1002);

    #[test]
    fn newer_enter_replaces_a_crossing_even_without_leave() {
        let mut crossing = Crossing::default();
        assert_eq!(crossing.enter(1, Some(10)), EnterAction::Start);
        assert!(crossing.entry_ready(1, 10));
        assert_eq!(crossing.enter(2, Some(20)), EnterAction::Start);
        assert_eq!(crossing.enter(1, Some(10)), EnterAction::Ignore);
        assert!(!crossing.leave(1));
        assert!(crossing.entry_ready(2, 20));
        assert_eq!(crossing.enter(2, Some(20)), EnterAction::Ack);
        assert!(crossing.leave(2));
        assert_eq!(crossing.enter(2, Some(20)), EnterAction::Leave);
    }

    #[test]
    fn duplicate_enter_waits_for_its_own_placement() {
        let mut crossing = Crossing::default();
        assert_eq!(crossing.enter(1, Some(10)), EnterAction::Start);
        assert_eq!(crossing.enter(2, Some(20)), EnterAction::Start);
        assert!(!crossing.entry_ready(1, 10));
        assert!(!crossing.entry_ready(1, 20));
        assert_eq!(crossing.enter(2, Some(30)), EnterAction::Ignore);
        assert!(crossing.entry_ready(2, 20));
        assert_eq!(crossing.enter(2, Some(20)), EnterAction::Ack);
        assert_eq!(crossing.enter(3, None), EnterAction::Start);
        assert_eq!(crossing.enter(3, None), EnterAction::Ack);
    }

    #[test]
    fn ended_crossing_replies_with_leave_only_for_the_latest_serial() {
        let mut crossing = Crossing::default();
        assert!(crossing.leave(4));
        assert_eq!(crossing.enter(4, None), EnterAction::Leave);
        assert_eq!(crossing.enter(5, Some(0)), EnterAction::Start);
        assert!(crossing.leave(6));
        assert!(!crossing.entry_ready(5, 0));
        assert_eq!(crossing.enter(5, None), EnterAction::Ignore);
        assert_eq!(crossing.enter(6, None), EnterAction::Leave);
        assert_eq!(crossing.enter(7, Some(0)), EnterAction::Start);
        assert_eq!(crossing.return_cursor(), 7);
        assert_eq!(crossing.enter(7, Some(0)), EnterAction::Leave);
        assert!(!crossing.entry_ready(7, 0));
        assert_eq!(crossing.enter(7, Some(0)), EnterAction::Leave);
    }

    #[test]
    fn unnumbered_enter_starts_again_only_after_leave() {
        let mut crossing = Crossing::default();
        assert_eq!(crossing.enter(0, Some(10)), EnterAction::Start);
        assert_eq!(crossing.enter(0, Some(10)), EnterAction::Ignore);
        assert!(crossing.entry_ready(0, 10));
        assert_eq!(crossing.enter(0, Some(20)), EnterAction::Ack);
        assert!(crossing.leave(0));
        assert_eq!(crossing.enter(0, Some(20)), EnterAction::Start);
        assert!(!crossing.entry_ready(0, 10));
        assert!(crossing.entry_ready(0, 20));
        assert_eq!(crossing.return_cursor(), 0);
        assert_eq!(crossing.enter(0, None), EnterAction::Start);
    }

    #[test]
    fn old_placement_cannot_complete_a_reused_serial_after_reconnect() {
        let mut crossing = Crossing::default();
        assert_eq!(crossing.enter(1, Some(20)), EnterAction::Start);
        assert!(!crossing.entry_ready(1, 10));
        assert!(crossing.entry_ready(1, 20));
    }

    #[test]
    fn serial_order_wraps_past_zero() {
        let mut crossing = Crossing::default();
        assert_eq!(crossing.enter(u32::MAX, None), EnterAction::Start);
        assert_eq!(crossing.enter(1, None), EnterAction::Start);
        assert!(!crossing.leave(u32::MAX));
        assert_eq!(crossing.enter(u32::MAX, None), EnterAction::Ignore);
        assert_eq!(crossing.enter(1, None), EnterAction::Ack);
    }

    #[test]
    fn stale_barrier_or_leave_cannot_release_the_input_owner() {
        let mut owners = HashMap::from([(7, SECOND)]);
        assert!(!release_owner(&mut owners, 7, FIRST));
        assert_eq!(owners.get(&7), Some(&SECOND));
        assert!(release_owner(&mut owners, 7, SECOND));
        assert!(is_release(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 30,
            state: 0,
        })));
    }

    #[test]
    fn timeout_releases_only_the_current_owner() {
        for (owner, release) in [(FIRST, Some(7)), (SECOND, None)] {
            let now = Instant::now();
            let mut responses =
                HashMap::from([(FIRST, (now - 2 * RESPONSE_TIMEOUT, 7)), (SECOND, (now, 7))]);
            let mut owners = HashMap::from([(7, owner)]);
            assert_eq!(
                timed_out_connections(&mut responses, &mut owners),
                [(FIRST, release)]
            );
            assert_eq!(owners.get(&7).copied(), release.is_none().then_some(SECOND));
        }
    }
}
