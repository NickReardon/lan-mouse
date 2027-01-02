use crate::{
    capture::{Capture, CaptureType, ICaptureEvent, to_capture_pos},
    client::ClientManager,
    config::{Config, ConfigClient},
    connect::{LanMouseConnection, PeerEvent},
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent, to_ipc_pos},
    listen::{LanMouseListener, ListenerCreationError},
};
use futures::StreamExt;
use input_capture::ScreenEdge;
use input_event::edge;
use lan_mouse_ipc::{
    AsyncFrontendListener, ClientHandle, FrontendEvent, FrontendRequest, IpcError,
    IpcListenerCreationError, Monitor, MonitorChoice, Placement, Position, Status,
};
use local_channel::mpsc::{Receiver, channel};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// configuration
    config: Config,
    /// monitors that clients can be attached to
    monitors: Vec<Monitor>,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    shutdown_requested: bool,
    /// what outgoing connections report
    peer_rx: Receiver<PeerEvent>,
    /// last reported identity rejection per client, to avoid repeating
    /// the same report on every reconnect attempt
    last_rejection: HashMap<ClientHandle, (String, Instant)>,
    capture_window_id: Arc<Mutex<Option<input_capture::WindowIdentifier>>>,
    emulation_window_id: Arc<Mutex<Option<input_emulation::WindowIdentifier>>>,
    /// triggered once the frontend reported its window id (or that it has none);
    /// a token instead of `Notify` so the signal is not lost if it arrives early
    notify_window_id: Option<CancellationToken>,
    hooks: HookCommands,
    /// the client that is being controlled
    entered: Option<ClientHandle>,
}

/// Minimum interval between repeated reports of the same rejected peer.
const REJECTION_REPORT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
    /// where the cursor returns to the peer
    edge: ScreenEdge,
}

/// how long to wait for the frontend to report its window identifier
/// before starting input capture / emulation without one
const WINDOW_ID_TIMEOUT: Duration = Duration::from_secs(5);

/// largest integer that fits into the config file
const MAX_CHANGE: u64 = i64::MAX as u64;

/// Later than the previous change even if the clock is behind that of the peer.
fn next_change(previous: u64, now: u64) -> u64 {
    now.max(previous.saturating_add(1)).min(MAX_CHANGE)
}

fn connected_monitors() -> Vec<Monitor> {
    input_capture::monitors()
        .into_iter()
        .map(|m| Monitor {
            id: m.name,
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            primary: m.primary,
        })
        .collect()
}

fn to_screen_edge(placement: &Placement) -> ScreenEdge {
    ScreenEdge {
        pos: to_capture_pos(placement.pos),
        attachment: placement.monitor.attachment(),
    }
}

/// index into `monitors`
fn attached_monitor(monitors: &[Monitor], placement: &Placement) -> Option<usize> {
    let geometry: Vec<_> = monitors.iter().map(Monitor::geometry).collect();
    let attachment = placement.monitor.attachment();
    edge::attached(&geometry, placement.pos.edge(), attachment)
}

/// Whether only one of the clients at `a` and `b` can be active.
///
/// Clients of an unplugged monitor do not count: they stay active for when it
/// returns, without turning off the client whose edge they fall back to.
fn is_same_edge(monitors: &[Monitor], a: &Placement, b: &Placement) -> bool {
    if a == b {
        return true;
    }
    if a.pos != b.pos || attached_monitor(monitors, a) != attached_monitor(monitors, b) {
        return false;
    }
    let geometry: Vec<_> = monitors.iter().map(Monitor::geometry).collect();
    let is_fallback =
        |p: &Placement| edge::is_fallback(&geometry, p.pos.edge(), p.monitor.attachment());
    !is_fallback(a) && !is_fallback(b)
}

/// `None` if there is no portal backend that could make use of the identifier
fn to_emulation_window_id(
    handle: Option<lan_mouse_ipc::WindowIdentifier>,
) -> Option<input_emulation::WindowIdentifier> {
    #[cfg(any(libei_emulation, rdp_emulation))]
    return handle.map(|handle| match handle {
        lan_mouse_ipc::WindowIdentifier::Wayland(handle) => {
            input_emulation::WindowIdentifier::Wayland(handle)
        }
        lan_mouse_ipc::WindowIdentifier::X11(xid) => {
            input_emulation::WindowIdentifier::X11(xid.into())
        }
    });
    #[cfg(not(any(libei_emulation, rdp_emulation)))]
    handle.and(None)
}

/// `None` if there is no portal backend that could make use of the identifier
fn to_capture_window_id(
    handle: Option<lan_mouse_ipc::WindowIdentifier>,
) -> Option<input_capture::WindowIdentifier> {
    #[cfg(libei_capture)]
    return handle.map(|handle| match handle {
        lan_mouse_ipc::WindowIdentifier::Wayland(handle) => {
            input_capture::WindowIdentifier::Wayland(handle)
        }
        lan_mouse_ipc::WindowIdentifier::X11(xid) => {
            input_capture::WindowIdentifier::X11(xid.into())
        }
    });
    #[cfg(not(libei_capture))]
    handle.and(None)
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        let (peer_tx, peer_rx) = channel();
        let conn = LanMouseConnection::new(cert.clone(), client_manager.clone(), peer_tx);

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture_window_id = Arc::new(Mutex::new(None));
        let emulation_window_id = Arc::new(Mutex::new(None));
        let notify_window_id = config.wait_for_window().then(CancellationToken::new);
        if let Some(startup) = notify_window_id.clone() {
            // fallback in case the frontend never reports a window id (e.g. it crashed)
            tokio::task::spawn_local(async move {
                tokio::select! {
                    _ = startup.cancelled() => {}
                    _ = tokio::time::sleep(WINDOW_ID_TIMEOUT) => {
                        log::warn!("no window identifier received after {WINDOW_ID_TIMEOUT:?}, starting without");
                        startup.cancel();
                    }
                }
            });
        }
        let capture = Capture::new(
            capture_backend,
            conn,
            config.release_bind(),
            config.edge_resistance(),
            Arc::clone(&capture_window_id),
            notify_window_id.clone(),
        );
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(
            emulation_backend,
            listener,
            client_manager.clone(),
            Arc::clone(&emulation_window_id),
            notify_window_id.clone(),
        );

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let port = config.port();
        let service = Self {
            config,
            monitors: connected_monitors(),
            capture,
            emulation,
            frontend_listener,
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            shutdown_requested: false,
            peer_rx,
            last_rejection: Default::default(),
            capture_window_id,
            emulation_window_id,
            notify_window_id,
            hooks: HookCommands::default(),
            entered: None,
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        #[cfg(windows)]
        let close_requested = crate::close_request::listen()?;
        // other systems send signals
        #[cfg(not(windows))]
        let close_requested = CancellationToken::new();

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event).await,
                event = self.capture.event() => self.handle_capture_event(event),
                event = self.resolver.event() => self.handle_resolver_event(event),
                event = self.peer_rx.recv() => self.handle_peer_event(event.expect("channel closed")),
                _ = self.config.changed() => self.handle_config_change(),
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
                _ = close_requested.cancelled() => {
                    log::info!("asked to exit by the system");
                    break;
                }
            }
            if self.shutdown_requested {
                break;
            }
        }

        log::info!("terminating service ...");
        // Notify first so frontends do not treat EOF as a reason to restart.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            self.frontend_listener
                .broadcast(FrontendEvent::ShuttingDown),
        )
        .await;
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Identify => {
                self.pending_frontend_events
                    .push_back(FrontendEvent::InstanceInfo {
                        pid: std::process::id(),
                    });
                self.frontend_event_pending.notify_one();
            }
            FrontendRequest::Shutdown { pid } => {
                if pid == std::process::id() {
                    self.shutdown_requested = true;
                }
            }
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.mark_moved(&[(handle, pos)]);
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::UpdatePlacements(placements) => {
                let positions: Vec<_> = placements.iter().map(|(h, p)| (*h, p.pos)).collect();
                self.mark_moved(&positions);
                self.update_placements(placements);
                self.save_config();
            }
            FrontendRequest::RefreshMonitors => self.refresh_monitors(),
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook);
                self.save_config();
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook);
                self.save_config();
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::UpdateFingerprint(handle, fingerprint) => {
                self.update_fingerprint(handle, fingerprint);
                self.save_config();
            }
            FrontendRequest::WindowIdentifier(handle) => {
                log::info!("window identifier: {handle:?}");
                self.update_window_identifier(handle);
            }
        }
    }

    fn update_window_identifier(&self, handle: Option<lan_mouse_ipc::WindowIdentifier>) {
        // `None` clears a previous identifier, e.g. when the frontend window was closed
        // and its handle is no longer valid
        *self.capture_window_id.lock().unwrap() = to_capture_window_id(handle.clone());
        *self.emulation_window_id.lock().unwrap() = to_emulation_window_id(handle);
        // release capture / emulation even if no identifier is available
        if let Some(ref startup) = self.notify_window_id {
            startup.cancel();
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                monitor: c.monitor,
                pos_changed: c.pos_changed,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
                fingerprint: c.fingerprint,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        self.capture
            .set_edge_resistance(self.config.edge_resistance());
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    async fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fraction,
                serial,
                placement,
                fingerprint,
            } => {
                if let Some(fraction) = fraction {
                    let edge = self.incoming_edge(pos, &fingerprint);
                    if !self.capture.release_at(edge, fraction).await {
                        log::warn!(
                            "could not position cursor for incoming peer {addr}; continuing with existing position"
                        );
                    }
                    self.emulation.entry_ready(addr, serial, placement);
                }
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    let changed = self.port != port;
                    self.port = port;
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                    // keep a port set in the window across restarts
                    if changed {
                        self.config.set_port(port);
                        self.save_config();
                    }
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Refused(_) => { /* handled by the listen task */ }
            EmulationEvent::Connected { addr, fingerprint } => {
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
            EmulationEvent::Placed {
                fingerprint,
                pos,
                changed,
            } => {
                if let Some(handle) = self.client_manager.only_client_of(&fingerprint) {
                    self.follow_peer(handle, pos, changed);
                }
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle, fraction) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr, fraction);
                }
                // the startup lookup may have failed (e.g. network / mDNS
                // not ready yet) => retry instead of staying unreachable
                if let Some((_, s)) = self.client_manager.get_state(handle) {
                    if s.ips.is_empty() && !s.resolving {
                        self.resolve(handle);
                    }
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.entered = Some(handle);
                self.spawn_hook_command(handle, HookKind::Enter);
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                self.entered = None;
                self.spawn_hook_command(handle, HookKind::Leave);
            }
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.refresh_monitors();
        self.notify_frontend(FrontendEvent::Monitors(self.monitors.clone()));
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    /// The capture backend follows changes of the monitors on its own. This is
    /// for frontends and for telling which clients share an edge.
    fn refresh_monitors(&mut self) {
        let monitors = connected_monitors();
        if monitors != self.monitors {
            log::info!("monitors changed: {monitors:?}");
            self.monitors = monitors;
            self.notify_frontend(FrontendEvent::Monitors(self.monitors.clone()));
            self.refresh_incoming();
        }
    }

    /// The active client whose edge is the same as that of `placement`. The
    /// edge of all monitors counts as that of the monitor standing in for them.
    fn active_client_at(
        &self,
        placement: &Placement,
        except: Option<ClientHandle>,
    ) -> Option<ClientHandle> {
        self.client_manager
            .active_clients()
            .into_iter()
            .filter(|&handle| Some(handle) != except)
            .find(|&handle| {
                let other = self.client_manager.get_placement(handle);
                other.is_some_and(|other| is_same_edge(&self.monitors, &other, placement))
            })
    }

    /// The edge where a peer that controls this device entered, and where the
    /// cursor returns to it.
    ///
    /// The peer only knows the side. The monitor is that of the client on that
    /// side: if it is another device, both have to notice the cursor leaving.
    fn incoming_edge(&self, pos: Position, fingerprint: &str) -> ScreenEdge {
        let own_client = self
            .client_manager
            .active_clients()
            .into_iter()
            .filter_map(|handle| self.client_manager.get_state(handle))
            .find(|(c, _)| c.pos == pos && c.fingerprint.as_deref() == Some(fingerprint))
            .map(|(c, _)| c.monitor);
        let monitor = own_client.unwrap_or_else(|| {
            let automatic = Placement {
                pos,
                monitor: MonitorChoice::Auto,
            };
            let automatic_edge = attached_monitor(&self.monitors, &automatic);
            self.active_client_at(&automatic, None)
                .and_then(|handle| self.client_manager.get_placement(handle))
                .or_else(|| {
                    // a client that only falls back to this edge
                    self.client_manager
                        .active_clients()
                        .into_iter()
                        .filter_map(|handle| self.client_manager.get_placement(handle))
                        .find(|p| {
                            p.pos == pos && attached_monitor(&self.monitors, p) == automatic_edge
                        })
                })
                .unwrap_or(automatic)
                .monitor
        });
        to_screen_edge(&Placement { pos, monitor })
    }

    /// Move the edges of incoming connections along with the clients.
    fn refresh_incoming(&mut self) {
        let moved: Vec<_> = self
            .incoming_conn_info
            .values()
            .filter(|i| self.incoming_edge(i.pos, &i.fingerprint) != i.edge)
            .map(|i| (i.addr, i.pos, i.fingerprint.clone()))
            .collect();
        for (addr, pos, fingerprint) in moved {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint);
        }
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        let edge = self.incoming_edge(pos, &fingerprint);
        self.capture.create(handle, edge, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
                edge,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        let fp = fp.to_lowercase();
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        let fp = fp.to_lowercase();
        self.authorized_keys.write().expect("lock").remove(&fp);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.refresh_incoming();
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(placement) = self.client_manager.get_placement(handle) else {
            return;
        };
        // several, if they share the edge since a monitor was removed
        while let Some(other) = self.active_client_at(&placement, Some(handle)) {
            self.deactivate_client(other);
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            let edge = to_screen_edge(&placement);
            self.capture.create(handle, edge, CaptureType::Default);
            self.refresh_incoming();
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({edge})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if port == 0 {
            // binding to port 0 would listen on a random port chosen by the OS
            log::warn!("rejecting invalid listen port 0");
            self.notify_frontend(FrontendEvent::PortChanged(
                self.port,
                Some("port 0 is not a valid listen port".into()),
            ));
        } else if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
            self.refresh_incoming();
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        let Some(placement) = self.client_manager.get_placement(handle) else {
            return self.broadcast_client(handle);
        };
        let placement = Placement { pos, ..placement };
        // update state in event input emulator & input capture
        if self.client_manager.set_placement(handle, placement) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    /// Note which clients the user is about to move to another side, so that
    /// they learn of it and place this device on the opposite one.
    fn mark_moved(&self, positions: &[(ClientHandle, Position)]) {
        for &(handle, pos) in positions {
            let moved = self.client_manager.get_placement(handle);
            if moved.is_none_or(|placement| placement.pos == pos) {
                continue;
            }
            let previous = self.client_manager.pos_changed(handle).unwrap_or_default();
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let now = now.map_or(0, |time| time.as_millis() as u64);
            self.client_manager
                .set_pos_changed(handle, next_change(previous, now));
            if self.client_manager.active_clients().contains(&handle) {
                self.capture.connect(handle);
            }
        }
    }

    /// The peer has this device at `peer_pos`: place it on the opposite side,
    /// unless its position was changed here later.
    fn follow_peer(
        &mut self,
        handle: ClientHandle,
        peer_pos: lan_mouse_proto::Position,
        changed: u64,
    ) {
        // Moving the client releases the cursor. Peers repeat their position,
        // so this is made up for as soon as the cursor is back.
        if self.entered == Some(handle) {
            return;
        }
        let Some(current) = self.client_manager.get_placement(handle) else {
            return;
        };
        let known = self.client_manager.pos_changed(handle).unwrap_or_default();
        if changed <= known || changed > MAX_CHANGE {
            return;
        }
        self.client_manager.set_pos_changed(handle, changed);
        let pos = to_ipc_pos(peer_pos).opposite();
        if pos != current.pos {
            log::info!("client {handle} moved this device to its {peer_pos}: now at the {pos}");
            let placement = Placement {
                pos,
                monitor: current.monitor.clone(),
            };
            // KNOWN LIMIT: a client that has to make room is not told, its own
            // device keeps the old side until it is moved there or here. Passing
            // it on could go around in circles between three devices with layouts
            // that contradict each other. That needs one layout shared by all.
            let other = self.active_client_at(&placement, Some(handle));
            let is_active = self.client_manager.active_clients().contains(&handle);
            let mut placements = vec![(handle, placement)];
            placements.extend(other.filter(|_| is_active).map(|other| (other, current)));
            self.update_placements(placements);
        }
        self.save_config();
    }

    fn update_placements(&mut self, placements: Vec<(ClientHandle, Placement)>) {
        // Free all edges before occupying any of them, so that clients can
        // take each other's place.
        let moved = self.client_manager.set_placements(placements);
        for &handle in &moved {
            self.client_manager.deactivate_client(handle);
            self.capture.destroy(handle);
        }
        for handle in moved {
            let Some(placement) = self.client_manager.get_placement(handle) else {
                continue;
            };
            // only if the request did not account for a client at this edge
            while let Some(other) = self.active_client_at(&placement, None) {
                self.deactivate_client(other);
            }
            self.client_manager.activate_client(handle);
            let edge = to_screen_edge(&placement);
            self.capture.create(handle, edge, CaptureType::Default);
        }
        self.refresh_incoming();
        // one event, so that frontends never see a half finished exchange
        self.enumerate();
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    fn update_fingerprint(&mut self, handle: ClientHandle, fingerprint: Option<String>) {
        // validate at the IPC boundary: a malformed pin would silently
        // reject every connection to this client
        let fingerprint = match fingerprint
            .as_deref()
            .map(lan_mouse_ipc::normalize_fingerprint)
            .transpose()
        {
            Ok(fingerprint) => fingerprint,
            Err(e) => {
                log::warn!("client {handle}: {e}");
                self.notify_frontend(FrontendEvent::Error(e.to_string()));
                return;
            }
        };
        if self
            .client_manager
            .set_fingerprint(handle, fingerprint.clone())
        {
            self.last_rejection.remove(&handle);
            match &fingerprint {
                Some(fp) => log::info!("client {handle}: pinned certificate fingerprint {fp}"),
                None => log::info!("client {handle}: cleared pinned certificate fingerprint"),
            }
        }
        self.broadcast_client(handle);
    }

    fn handle_peer_event(&mut self, event: PeerEvent) {
        match event {
            PeerEvent::Pinned(handle) => {
                self.last_rejection.remove(&handle);
                self.save_config();
                self.broadcast_client(handle);
            }
            PeerEvent::Placed {
                handle,
                pos,
                changed,
            } => {
                let fingerprint = self
                    .client_manager
                    .get_state(handle)
                    .and_then(|(c, _)| c.fingerprint);
                if fingerprint.and_then(|fp| self.client_manager.only_client_of(&fp))
                    == Some(handle)
                {
                    self.follow_peer(handle, pos, changed);
                }
            }
            PeerEvent::Rejected {
                handle,
                expected,
                received,
            } => {
                let repeated = self.last_rejection.get(&handle).is_some_and(|(fp, at)| {
                    *fp == received && at.elapsed() < REJECTION_REPORT_INTERVAL
                });
                if repeated {
                    return;
                }
                log::warn!(
                    "client {handle}: rejected peer certificate {received}, pinned {expected}"
                );
                self.last_rejection
                    .insert(handle, (received.clone(), Instant::now()));
                self.notify_frontend(FrontendEvent::PeerIdentityRejected {
                    handle,
                    expected,
                    received,
                });
            }
        }
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&mut self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        self.hooks.spawn(handle, kind, cmd);
    }
}

/// how long later hooks wait for a hook to exit
const HOOK_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs hooks one after the other, in the order they were spawned.
struct HookCommands {
    last: Option<tokio::task::JoinHandle<()>>,
    /// A hook that takes longer keeps running, but does not hold up later hooks:
    /// a leave hook may be what stops the program started by an enter hook.
    timeout: Duration,
}

impl Default for HookCommands {
    fn default() -> Self {
        Self {
            last: None,
            timeout: HOOK_TIMEOUT,
        }
    }
}

impl HookCommands {
    fn spawn(&mut self, handle: ClientHandle, kind: HookKind, cmd: String) {
        // Capture the predecessor before spawning so execution follows event order,
        // including leave/enter transitions between different clients.
        let previous = self.last.take();
        let timeout = self.timeout;
        self.last = Some(tokio::task::spawn_local(async move {
            if let Some(previous) = previous {
                if let Err(e) = previous.await {
                    log::warn!("previous hook task failed: {e}");
                }
            }
            log::info!("spawning {kind} hook for client {handle}");
            let mut command = Command::new("sh");
            command.arg("-c").arg(cmd.as_str());
            // without a console to share, the shell would open its own window
            #[cfg(windows)]
            if !crate::logging::has_stderr() {
                command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match tokio::time::timeout(timeout, child.wait()).await {
                Ok(status) => log_hook_exit(handle, kind, &cmd, status),
                Err(_) => {
                    log::warn!(
                        "{kind} hook for client {handle} ({cmd}) is still running after {timeout:?}, \
                         no longer waiting for it. Add `&` to the command if it is meant to keep running."
                    );
                    // still log its exit
                    tokio::task::spawn_local(async move {
                        let status = child.wait().await;
                        log_hook_exit(handle, kind, &cmd, status);
                    });
                }
            }
        }));
    }
}

fn log_hook_exit(
    handle: ClientHandle,
    kind: HookKind,
    cmd: &str,
    status: io::Result<std::process::ExitStatus>,
) {
    match status {
        Ok(s) if s.success() => {
            log::info!("{kind} hook for client {handle} ({cmd}) exited successfully")
        }
        Ok(s) => log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}"),
        Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

#[cfg(all(test, unix))]
mod hook_tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn hook_commands(timeout: Duration) -> HookCommands {
        HookCommands {
            last: None,
            timeout,
        }
    }

    /// long enough to never be reached, even on a busy machine
    const NO_TIMEOUT: Duration = Duration::from_secs(60);

    struct Output(PathBuf);

    impl Output {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "lan-mouse-hooks-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn command(&self, body: &str) -> String {
            format!("{} >> '{}'", body, self.0.join("events").display())
        }

        fn read(&self) -> String {
            fs::read_to_string(self.0.join("events")).unwrap()
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn leave_waits_for_slow_enter() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let mut hooks = hook_commands(NO_TIMEOUT);
                hooks.spawn(
                    0,
                    HookKind::Enter,
                    output.command("sleep 0.2; printf enter"),
                );
                hooks.spawn(0, HookKind::Leave, output.command("printf leave"));
                hooks.last.take().unwrap().await.unwrap();
                assert_eq!(output.read(), "enterleave");
            })
            .await;
    }

    #[tokio::test]
    async fn failed_hook_does_not_skip_later_hooks_across_clients() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let mut hooks = hook_commands(NO_TIMEOUT);
                hooks.spawn(0, HookKind::Enter, "exit 1".into());
                hooks.spawn(
                    0,
                    HookKind::Leave,
                    output.command("sleep 0.2; printf leave0"),
                );
                hooks.spawn(1, HookKind::Enter, output.command("printf enter1"));
                hooks.spawn(1, HookKind::Leave, output.command("printf leave1"));
                hooks.last.take().unwrap().await.unwrap();
                assert_eq!(output.read(), "leave0enter1leave1");
            })
            .await;
    }

    #[tokio::test]
    async fn long_running_hook_does_not_block_later_hooks() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let output = Output::new();
                let dir = output.0.display();
                let mut hooks = hook_commands(Duration::from_millis(50));
                // only exits once the leave hook ran (or the test is over)
                hooks.spawn(
                    0,
                    HookKind::Enter,
                    format!("while [ -d '{dir}' ] && [ ! -e '{dir}/events' ]; do sleep 0.05; done"),
                );
                hooks.spawn(0, HookKind::Leave, output.command("printf leave"));
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !output.0.join("events").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("leave hook did not run");
            })
            .await;
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    #[test]
    fn change_is_later_than_the_previous_one() {
        assert_eq!(next_change(0, 1000), 1000);
        // the clock of the other device is ahead
        assert_eq!(next_change(5000, 1000), 5001);
        assert_eq!(next_change(u64::MAX, 1000), MAX_CHANGE);
    }

    #[test]
    fn clients_share_a_side_at_different_monitors() {
        let monitor = |id: &str, x, primary| Monitor {
            id: id.into(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            primary,
        };
        let on = |id: &str| MonitorChoice::Monitor(id.into());
        let both = [monitor("main", 0, true), monitor("side", 1920, false)];
        let same = |monitors: &[Monitor], a: MonitorChoice, b: MonitorChoice| {
            let [a, b] = [a, b].map(|monitor| Placement {
                pos: Position::Bottom,
                monitor,
            });
            is_same_edge(monitors, &a, &b)
        };
        assert!(!same(&both, on("main"), on("side")));
        assert!(same(&both, on("main"), MonitorChoice::Auto));
        assert!(same(&both, on("main"), MonitorChoice::Desktop));
        assert!(!same(&both, on("side"), MonitorChoice::Desktop));
        // "side" is unplugged
        assert!(!same(&both[..1], on("main"), on("side")));
        assert!(same(&both[..1], on("side"), on("side")));
        // the platform does not support monitors
        assert!(same(&[], on("main"), on("side")));
    }
}
