use crate::client::{ClientManager, ConnectTarget};
use crate::config::local_commit;
use crate::crypto;
use lan_mouse_ipc::ClientHandle;
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
    #[error(transparent)]
    PeerIdentity(#[from] PeerIdentityError),
    #[error("client changed while connecting")]
    TargetChanged,
}

/// The peer presented a certificate that does not establish the
/// identity expected for this client.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub(crate) enum PeerIdentityError {
    #[error("peer presented certificate `{received}`, but `{expected}` is pinned for this client")]
    Mismatch { expected: String, received: String },
    #[error("peer presented {0} certificates, expected exactly one")]
    CertificateCount(usize),
}

/// Check the certificates the peer presented during the handshake
/// against the pinned fingerprint, if any. Returns the fingerprint of
/// the peer's certificate.
///
/// The handshake has already verified the peer's key-exchange signature
/// against this certificate, so a matching fingerprint proves the peer
/// holds the pinned key. `insecure_skip_verify` only disables CA chain
/// validation, which self-signed certificates cannot pass anyway.
fn verify_peer(certs: &[Vec<u8>], expected: Option<&str>) -> Result<String, PeerIdentityError> {
    let [cert] = certs else {
        return Err(PeerIdentityError::CertificateCount(certs.len()));
    };
    let received = crypto::generate_fingerprint(cert);
    match expected {
        Some(expected) if expected != received => Err(PeerIdentityError::Mismatch {
            expected: expected.to_string(),
            received,
        }),
        _ => Ok(received),
    }
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// An established connection together with the fingerprint of the
/// certificate the peer presented.
type Connected = (Arc<dyn Conn + Sync + Send>, SocketAddr, String);

/// An open connection and the fingerprint of the peer certificate it
/// was established with.
#[derive(Clone)]
struct PeerConn {
    conn: Arc<dyn Conn + Send + Sync>,
    fingerprint: String,
}

/// What outgoing connections report to the service.
#[derive(Debug)]
pub(crate) enum PeerEvent {
    /// the client had no pin and now pins the certificate it connected with
    Pinned(ClientHandle),
    /// the peer's certificate does not match the client's pin
    Rejected {
        handle: ClientHandle,
        expected: String,
        received: String,
    },
    /// the peer told where this device is relative to it
    Placed {
        handle: ClientHandle,
        pos: lan_mouse_proto::Position,
        changed: u64,
    },
}

/// Where a connection reports to.
#[derive(Clone)]
struct ReportTx {
    /// events for the capture
    recv: Sender<(ClientHandle, ProtoEvent)>,
    /// events for the service
    peer: Sender<PeerEvent>,
}

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    expected: Option<String>,
) -> Result<Connected, (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    // result of the peer certificate check, written by the handshake
    let peer_check: Arc<SyncMutex<Option<Result<String, PeerIdentityError>>>> = Default::default();
    let verify_peer_certificate = {
        let peer_check = peer_check.clone();
        Arc::new(move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
            let result = verify_peer(certs, expected.as_deref());
            let verified = result.is_ok();
            peer_check.lock().expect("lock").replace(result);
            if verified {
                Ok(())
            } else {
                Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
            }
        })
    };
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        verify_peer_certificate: Some(verify_peer_certificate),
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    let result = tokio::select! {
        _ = timeout => return Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => result,
    };
    let peer_check = peer_check.lock().expect("lock").take();
    let dtls_conn = match result {
        Ok(dtls_conn) => dtls_conn,
        Err(e) => {
            let e = match peer_check {
                Some(Err(identity)) => identity.into(),
                _ => e.into(),
            };
            return Err((addr, e));
        }
    };
    match peer_check {
        Some(Ok(fingerprint)) => Ok((Arc::new(dtls_conn), addr, fingerprint)),
        // fail closed: the handshake completed without a certificate check
        Some(Err(e)) => {
            let _ = dtls_conn.close().await;
            Err((addr, e.into()))
        }
        None => {
            let _ = dtls_conn.close().await;
            Err((addr, PeerIdentityError::CertificateCount(0).into()))
        }
    }
}

/// Connect to the first address that completes a handshake with the
/// expected peer. If none does, a peer identity failure takes precedence
/// over other errors so that it can be reported.
async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    expected: Option<String>,
) -> Result<Connected, LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone(), expected.clone()));
    }
    let mut identity_error = None;
    loop {
        match joinset.join_next().await {
            None => {
                return Err(identity_error
                    .map(LanMouseConnectionError::PeerIdentity)
                    .unwrap_or(LanMouseConnectionError::NotConnected));
            }
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, LanMouseConnectionError::PeerIdentity(e))) => {
                    log::warn!("rejected peer at {a}: {e}");
                    identity_error.get_or_insert(e);
                }
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

/// Several clients may share an address, e.g. to reach the same device from two
/// sides. Each has its own connection, as replies are attributed to the client
/// that owns the connection they arrive on.
type ConnectionKey = (ClientHandle, SocketAddr);
type Connections = HashMap<ConnectionKey, PeerConn>;
type Conns = Rc<Mutex<Connections>>;

pub(crate) struct LanMouseConnection {
    cert: Certificate,
    client_manager: ClientManager,
    conns: Conns,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    peer_tx: Sender<PeerEvent>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
}

impl LanMouseConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        peer_tx: Sender<PeerEvent>,
    ) -> Self {
        let (recv_tx, recv_rx) = channel();
        Self {
            cert,
            client_manager,
            conns: Default::default(),
            connecting: Default::default(),
            recv_rx,
            recv_tx,
            peer_tx,
            ping_response: Default::default(),
        }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let peer = {
                let conns = self.conns.lock().await;
                conns.get(&(handle, addr)).cloned()
            };
            // the pin was changed while connected: drop the connection and
            // reconnect below so the new pin is enforced by a handshake
            let peer = match peer {
                Some(peer)
                    if !self
                        .client_manager
                        .fingerprint_matches(handle, &peer.fingerprint) =>
                {
                    log::info!("client {handle}: pinned certificate changed, reconnecting");
                    let _ = peer.conn.close().await;
                    disconnect(&self.client_manager, handle, addr, &self.conns).await;
                    None
                }
                peer => peer,
            };
            if let Some(PeerConn { conn, .. }) = peer {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(&self.client_manager, handle, addr, &self.conns).await;
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            let connect = connect_to_handle(
                self.client_manager.clone(),
                self.cert.clone(),
                handle,
                self.conns.clone(),
                self.connecting.clone(),
                ReportTx {
                    recv: self.recv_tx.clone(),
                    peer: self.peer_tx.clone(),
                },
                self.ping_response.clone(),
            );
            let peer_tx = self.peer_tx.clone();
            spawn_local(async move {
                let event = match connect.await {
                    Ok(true) => Some(PeerEvent::Pinned(handle)),
                    Err(LanMouseConnectionError::PeerIdentity(PeerIdentityError::Mismatch {
                        expected,
                        received,
                    })) => Some(PeerEvent::Rejected {
                        handle,
                        expected,
                        received,
                    }),
                    Ok(false) | Err(_) => None,
                };
                if let Some(event) = event {
                    if peer_tx.send(event).is_err() {
                        log::debug!("service gone, dropping peer identity event");
                    }
                }
            });
        }
        Err(LanMouseConnectionError::NotConnected)
    }
}

/// Apply a completed handshake to the client it was made for. Returns
/// whether the peer's certificate was pinned on first use.
fn accept_handshake(
    client_manager: &ClientManager,
    handle: ClientHandle,
    target: &ConnectTarget,
    fingerprint: &str,
) -> Result<bool, LanMouseConnectionError> {
    // the client may have been edited or removed while the handshake was
    // in flight: never apply the result to it
    if client_manager.connect_target(handle).as_ref() != Some(target) {
        return Err(LanMouseConnectionError::TargetChanged);
    }
    // a pinned client was already verified during the handshake
    if target.fingerprint.is_some() {
        return Ok(false);
    }
    // KNOWN LIMIT: trust on first use. An unpinned client accepts and pins
    // whichever peer completes the first handshake, including the fastest
    // of several addresses. Upgrade path: confirm before pinning.
    Ok(client_manager.pin_fingerprint(handle, fingerprint))
}

/// Connect to the client and start its receive loop. Returns whether the
/// client pinned the peer's certificate on first use.
async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    handle: ClientHandle,
    conns: Conns,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: ReportTx,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) -> Result<bool, LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(target) = client_manager.connect_target(handle) {
        let addrs = target
            .ips
            .iter()
            .map(|&ip| SocketAddr::new(ip, target.port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert, target.fingerprint.clone()).await;
        let (conn, addr, fingerprint) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        let pinned_on_first_use =
            match accept_handshake(&client_manager, handle, &target, &fingerprint) {
                Ok(pinned) => pinned,
                Err(e) => {
                    let _ = conn.close().await;
                    connecting.lock().await.remove(&handle);
                    return Err(e);
                }
            };
        if pinned_on_first_use {
            log::info!("client ({handle}) pinned certificate {fingerprint} on first use");
        }
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert(
            (handle, addr),
            PeerConn {
                conn: conn.clone(),
                fingerprint,
            },
        );
        connecting.lock().await.remove(&handle);

        // Do not initiate Hello from the connect side: v0.11.0 listeners break
        // their read loop on unknown EventType::Hello, tearing down the
        // connection (#559). Instead, modern listeners send Hello on Accept and
        // `receive_loop` replies with our commit hash once it receives one.

        // poll connection for active
        spawn_local(ping_pong(
            client_manager.clone(),
            (handle, addr),
            conn.clone(),
            ping_response.clone(),
        ));

        // receiver
        spawn_local(receive_loop(
            client_manager,
            handle,
            addr,
            conn,
            conns,
            tx,
            ping_response.clone(),
        ));
        return Ok(pinned_on_first_use);
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

async fn ping_pong(
    client_manager: ClientManager,
    key: ConnectionKey,
    conn: Arc<dyn Conn + Send + Sync>,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) {
    let (handle, addr) = key;
    loop {
        let (buf, len) = ProtoEvent::Ping.into();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            if !client_manager.contains(handle) {
                log::info!("client {handle} was removed, closing connection to {addr}");
                let _ = conn.close().await;
                return;
            }
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            if let Some(event) = client_manager.placed_event_for(handle) {
                let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
                if let Err(e) = conn.send(&buf[..len]).await {
                    log::debug!("could not tell {addr} its position: {e}");
                }
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&key) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            return;
        }
    }
}

/// Receives one datagram, padded with zeros.
///
/// Older peers may send shorter events than we expect. The buffer must not be
/// reused, or the missing bytes are taken from the previous datagram.
pub(crate) async fn recv_datagram(
    conn: &(dyn Conn + Send + Sync),
) -> Result<[u8; MAX_EVENT_SIZE], webrtc_util::Error> {
    let mut buf = [0u8; MAX_EVENT_SIZE];
    conn.recv(&mut buf).await?;
    Ok(buf)
}

async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Conns,
    tx: ReportTx,
    ping_response: Rc<RefCell<HashSet<ConnectionKey>>>,
) {
    let mut sent_hello = false;
    while let Ok(buf) = recv_datagram(&*conn).await {
        match buf.try_into() {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(b) => {
                        client_manager.set_active_addr(handle, Some(addr));
                        client_manager.set_alive(handle, b);
                        ping_response.borrow_mut().insert((handle, addr));
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                        if !sent_hello {
                            sent_hello = true;
                            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Hello {
                                commit: local_commit(),
                            }
                            .into();
                            if let Err(e) = conn.send(&buf[..len]).await {
                                log::debug!("hello reply to {addr} failed: {e}");
                            }
                        }
                    }
                    ProtoEvent::Placed { pos, changed } => {
                        let event = PeerEvent::Placed {
                            handle,
                            pos,
                            changed,
                        };
                        if tx.peer.send(event).is_err() {
                            log::debug!("service gone, dropping position of {addr}");
                        }
                    }
                    event => tx.recv.send((handle, event)).expect("channel closed"),
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    disconnect(&client_manager, handle, addr, &conns).await;
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conns: &Mutex<Connections>,
) {
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.lock().await.remove(&(handle, addr));
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    let active: Vec<ConnectionKey> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc_dtls::{config::ClientAuthType::RequireAnyClientCert, listener::listen};
    use webrtc_util::conn::Listener;

    fn certificate() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate")
    }

    /// Start a DTLS server on localhost that presents `cert` and accepts
    /// any client certificate, mirroring the listener's handshake config.
    async fn serve(cert: Certificate) -> SocketAddr {
        let config = Config {
            certificates: vec![cert],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: RequireAnyClientCert,
            ..Default::default()
        };
        let listener = listen("127.0.0.1:0", config).await.expect("listen");
        let addr = listener.addr().await.expect("listener address");
        tokio::spawn(async move {
            let mut conns = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                conns.push(conn);
            }
        });
        addr
    }

    async fn connect_to(
        server: &Certificate,
        expected: Option<String>,
    ) -> Result<String, LanMouseConnectionError> {
        let addr = serve(server.clone()).await;
        match connect(addr, certificate(), expected).await {
            Ok((conn, _, fingerprint)) => {
                let _ = conn.close().await;
                Ok(fingerprint)
            }
            Err((_, e)) => Err(e),
        }
    }

    #[tokio::test]
    async fn unpinned_peer_is_accepted_and_identified() {
        let server = certificate();
        let fingerprint = connect_to(&server, None).await.expect("handshake");
        assert_eq!(fingerprint, crypto::certificate_fingerprint(&server));
    }

    #[tokio::test]
    async fn pinned_peer_is_accepted() {
        let server = certificate();
        let pinned = crypto::certificate_fingerprint(&server);
        let fingerprint = connect_to(&server, Some(pinned.clone()))
            .await
            .expect("handshake");
        assert_eq!(fingerprint, pinned);
    }

    #[tokio::test]
    async fn untrusted_peer_is_rejected() {
        let server = certificate();
        let pinned = crypto::certificate_fingerprint(&certificate());
        let err = connect_to(&server, Some(pinned.clone())).await.unwrap_err();
        let LanMouseConnectionError::PeerIdentity(PeerIdentityError::Mismatch {
            expected,
            received,
        }) = err
        else {
            panic!("expected an identity mismatch, got `{err}`");
        };
        assert_eq!(expected, pinned);
        assert_eq!(received, crypto::certificate_fingerprint(&server));
    }

    #[tokio::test]
    async fn changed_peer_certificate_is_rejected() {
        let original = certificate();
        let pinned = connect_to(&original, None).await.expect("first handshake");
        // the peer regenerates its certificate, e.g. after lan-mouse.pem was deleted
        let regenerated = certificate();
        let err = connect_to(&regenerated, Some(pinned)).await.unwrap_err();
        assert!(
            matches!(
                err,
                LanMouseConnectionError::PeerIdentity(PeerIdentityError::Mismatch { .. })
            ),
            "expected an identity mismatch, got `{err}`"
        );
    }

    #[tokio::test]
    async fn pin_is_reported_and_enforced_on_existing_connection() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let server = certificate();
                let addr = serve(server.clone()).await;
                let client_manager = ClientManager::default();
                let handle = client_manager.add_client();
                client_manager.set_fix_ips(handle, vec![addr.ip()]);
                client_manager.set_port(handle, addr.port());
                let (peer_tx, mut identity_rx) = channel();
                let conn = LanMouseConnection::new(certificate(), client_manager.clone(), peer_tx);
                let next_event = async |rx: &mut Receiver<PeerEvent>| {
                    tokio::time::timeout(Duration::from_secs(5), rx.recv())
                        .await
                        .expect("identity event")
                        .expect("channel open")
                };

                // first contact pins the peer's certificate
                assert!(conn.send(ProtoEvent::Ping, handle).await.is_err());
                let event = next_event(&mut identity_rx).await;
                assert!(matches!(event, PeerEvent::Pinned(h) if h == handle));
                let server_fingerprint = crypto::certificate_fingerprint(&server);
                assert_eq!(
                    client_manager
                        .connect_target(handle)
                        .and_then(|t| t.fingerprint)
                        .as_deref(),
                    Some(server_fingerprint.as_str())
                );

                // pinning a different certificate drops the open connection
                // and the reconnect is rejected
                let other = crypto::certificate_fingerprint(&certificate());
                client_manager.set_fingerprint(handle, Some(other.clone()));
                assert!(conn.send(ProtoEvent::Ping, handle).await.is_err());
                let PeerEvent::Rejected {
                    handle: h,
                    expected,
                    received,
                } = next_event(&mut identity_rx).await
                else {
                    panic!("expected a rejection");
                };
                assert_eq!(h, handle);
                assert_eq!(expected, other);
                assert_eq!(received, server_fingerprint);
            })
            .await;
    }

    fn unpinned_client(client_manager: &ClientManager, port: u16) -> ClientHandle {
        let handle = client_manager.add_client();
        client_manager.set_fix_ips(handle, vec!["127.0.0.1".parse().expect("ip")]);
        client_manager.set_port(handle, port);
        handle
    }

    fn pin_of(client_manager: &ClientManager, handle: ClientHandle) -> Option<String> {
        client_manager
            .connect_target(handle)
            .and_then(|target| target.fingerprint)
    }

    #[test]
    fn handshake_result_pins_unchanged_client() {
        let client_manager = ClientManager::default();
        let handle = unpinned_client(&client_manager, 4242);
        let target = client_manager.connect_target(handle).expect("client");
        let fingerprint = crypto::certificate_fingerprint(&certificate());
        assert!(matches!(
            accept_handshake(&client_manager, handle, &target, &fingerprint),
            Ok(true)
        ));
        assert_eq!(pin_of(&client_manager, handle), Some(fingerprint));
    }

    /// An edit made while a handshake is in flight; returns the handle of the
    /// client whose pin the handshake result must not touch.
    type InFlightChange = fn(&ClientManager, ClientHandle) -> ClientHandle;

    #[test]
    fn handshake_result_is_discarded_when_client_changed_in_flight() {
        let fingerprint = crypto::certificate_fingerprint(&certificate());
        let changes: [(&str, InFlightChange); 3] = [
            ("hostname edited", |m, h| {
                m.set_hostname(h, Some("other-host".into()));
                h
            }),
            ("pin set", |m, h| {
                let other = crypto::certificate_fingerprint(&certificate());
                m.set_fingerprint(h, Some(other));
                h
            }),
            ("removed and another client added", |m, h| {
                m.remove_client(h);
                let other = unpinned_client(m, 4343);
                assert_ne!(other, h, "handles are never reused");
                other
            }),
        ];
        for (change, apply) in changes {
            let client_manager = ClientManager::default();
            let handle = unpinned_client(&client_manager, 4242);
            let target = client_manager.connect_target(handle).expect("client");
            let affected = apply(&client_manager, handle);
            let pin_before = pin_of(&client_manager, affected);
            assert!(
                matches!(
                    accept_handshake(&client_manager, handle, &target, &fingerprint),
                    Err(LanMouseConnectionError::TargetChanged)
                ),
                "{change}: result must be discarded"
            );
            assert_eq!(
                pin_of(&client_manager, affected),
                pin_before,
                "{change}: pin must be untouched"
            );
        }
    }

    #[test]
    fn certificate_count_other_than_one_is_rejected() {
        assert_eq!(
            verify_peer(&[], None),
            Err(PeerIdentityError::CertificateCount(0))
        );
        let cert = vec![0u8; 8];
        assert_eq!(
            verify_peer(&[cert.clone(), cert], None),
            Err(PeerIdentityError::CertificateCount(2))
        );
    }

    use crate::{
        crypto,
        emulation::{Emulation, EmulationEvent},
        listen::{LanMouseListener, ListenEvent},
    };
    use futures::StreamExt;
    use lan_mouse_proto::Position;
    use std::{
        future::Future,
        net::{IpAddr, Ipv4Addr},
        sync::RwLock,
    };
    use tokio::{task::LocalSet, time::timeout};

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// Answers like a device with active emulation.
    async fn run_device(mut listener: LanMouseListener) {
        while let Some(event) = listener.next().await {
            if let ListenEvent::Msg { event, addr, .. } = event {
                match event {
                    ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                    ProtoEvent::Enter(_, _, serial) => {
                        listener.reply(addr, ProtoEvent::Ack(serial)).await
                    }
                    _ => {}
                }
            }
        }
    }

    async fn test_listener(cert: &Certificate) -> (LanMouseListener, u16) {
        let fingerprint = crypto::certificate_fingerprint(cert);
        let authorized = HashMap::from([(fingerprint, "test".to_owned())]);
        let port = std::net::UdpSocket::bind((LOCALHOST, 0))
            .and_then(|s| s.local_addr())
            .unwrap()
            .port();
        let listener =
            LanMouseListener::new(port, certificate(), Arc::new(RwLock::new(authorized)))
                .await
                .unwrap();
        (listener, port)
    }

    /// Starts a device that accepts `cert` and returns the port it listens on.
    async fn start_device(cert: &Certificate) -> u16 {
        let (listener, port) = test_listener(cert).await;
        spawn_local(run_device(listener));
        port
    }

    fn add_client(clients: &ClientManager, port: u16) -> ClientHandle {
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![LOCALHOST]);
        clients.set_port(handle, port);
        handle
    }

    async fn run(test: impl Future<Output = ()>) {
        LocalSet::new()
            .run_until(timeout(Duration::from_secs(20), test))
            .await
            .expect("timed out");
    }

    async fn enter(
        connection: &LanMouseConnection,
        handle: ClientHandle,
        fraction: Option<u16>,
        serial: u32,
    ) {
        while connection
            .send(ProtoEvent::Enter(Position::Left, fraction, serial), handle)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn acknowledged_client(connection: &mut LanMouseConnection) -> (ClientHandle, u32) {
        loop {
            if let (handle, ProtoEvent::Ack(serial)) = connection.recv().await {
                return (handle, serial);
            }
        }
    }

    async fn expect_entered(
        emulation: &mut Emulation,
        expected: u32,
        coordinate: u16,
    ) -> (SocketAddr, u64) {
        let mut released = false;
        loop {
            match emulation.event().await {
                EmulationEvent::ReleaseNotify => released = true,
                EmulationEvent::Entered {
                    addr,
                    serial,
                    placement,
                    fraction,
                    ..
                } => {
                    assert!(released);
                    assert_eq!((serial, fraction), (expected, Some(coordinate)));
                    return (addr, placement);
                }
                _ => {}
            }
        }
    }

    async fn emulation_client() -> (Emulation, LanMouseConnection, ClientHandle) {
        let cert = certificate();
        let (listener, port) = test_listener(&cert).await;
        let emulation = Emulation::new(
            Some(input_emulation::Backend::Dummy),
            listener,
            ClientManager::default(),
            Default::default(),
            None,
        );
        let clients = ClientManager::default();
        let handle = add_client(&clients, port);
        let connection = LanMouseConnection::new(cert, clients, channel().0);
        (emulation, connection, handle)
    }

    async fn first_crossing() -> (Emulation, LanMouseConnection, ClientHandle, SocketAddr) {
        let (mut emulation, mut connection, handle) = emulation_client().await;
        enter(&connection, handle, Some(1000), 1).await;
        let (addr, placement) = expect_entered(&mut emulation, 1, 1000).await;
        emulation.entry_ready(addr, 1, placement);
        assert_eq!(acknowledged_client(&mut connection).await, (handle, 1));
        (emulation, connection, handle, addr)
    }

    #[tokio::test]
    async fn repeated_enter_after_return_during_placement_gets_another_leave() {
        run(async {
            let (mut emulation, mut connection, handle) = emulation_client().await;
            enter(&connection, handle, Some(1000), 1).await;
            let (addr, _) = expect_entered(&mut emulation, 1, 1000).await;
            emulation.send_leave_event(addr, None);
            let leave = (handle, ProtoEvent::Leave(1, None));
            assert_eq!(connection.recv().await, leave);

            enter(&connection, handle, Some(1000), 1).await;
            assert_eq!(connection.recv().await, leave);
            emulation.terminate().await;
        })
        .await;
    }

    #[tokio::test]
    async fn new_crossing_places_again_after_lost_leave() {
        run(async {
            let (mut emulation, mut connection, handle, addr) = first_crossing().await;
            enter(&connection, handle, Some(50000), 2).await;
            let (peer, placement) = expect_entered(&mut emulation, 2, 50000).await;
            assert_eq!(peer, addr);
            emulation.entry_ready(addr, 2, placement);
            assert_eq!(acknowledged_client(&mut connection).await, (handle, 2));
            emulation.terminate().await;
        })
        .await;
    }

    #[tokio::test]
    async fn leave_then_enter_waits_for_new_placement_before_ack() {
        run(async {
            let (mut emulation, mut connection, handle, addr) = first_crossing().await;
            connection
                .send(ProtoEvent::Leave(1, None), handle)
                .await
                .unwrap();
            enter(&connection, handle, Some(2000), 2).await;
            let (peer, placement) = expect_entered(&mut emulation, 2, 2000).await;
            assert_eq!(peer, addr);
            emulation.entry_ready(addr, 1, placement);
            assert!(
                timeout(
                    Duration::from_millis(100),
                    acknowledged_client(&mut connection)
                )
                .await
                .is_err()
            );
            emulation.entry_ready(addr, 2, placement);
            assert_eq!(acknowledged_client(&mut connection).await, (handle, 2));
            emulation.terminate().await;
        })
        .await;
    }

    #[tokio::test]
    async fn short_datagram_is_padded_with_zeros() {
        run(async {
            let sender = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            let receiver = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
            sender
                .connect(receiver.local_addr().unwrap())
                .await
                .unwrap();
            receiver
                .connect(sender.local_addr().unwrap())
                .await
                .unwrap();

            for datagram in [&[0xff; MAX_EVENT_SIZE][..], &[1, 2]] {
                sender.send(datagram).await.unwrap();
                let mut expected = [0; MAX_EVENT_SIZE];
                expected[..datagram.len()].copy_from_slice(datagram);
                assert_eq!(recv_datagram(&receiver).await.unwrap(), expected);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn clients_with_the_same_address_get_their_own_replies() {
        run(async {
            let cert = certificate();
            let port = start_device(&cert).await;
            let clients = ClientManager::default();
            let left = add_client(&clients, port);
            let right = add_client(&clients, port);
            let mut connection = LanMouseConnection::new(cert, clients, channel().0);

            // `left` again once `right` is connected as well
            for handle in [left, right, left] {
                enter(&connection, handle, None, 1).await;
                assert_eq!(acknowledged_client(&mut connection).await, (handle, 1));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn new_client_does_not_use_the_connection_of_a_removed_one() {
        run(async {
            let cert = certificate();
            let old_port = start_device(&cert).await;
            let new_port = start_device(&cert).await;
            let clients = ClientManager::default();
            let removed = add_client(&clients, old_port);
            let connection = LanMouseConnection::new(cert, clients.clone(), channel().0);
            enter(&connection, removed, None, 1).await;

            clients.remove_client(removed);
            let new = add_client(&clients, new_port);
            // the removed client's connection is still being pinged
            tokio::time::sleep(Duration::from_millis(1200)).await;
            enter(&connection, new, None, 1).await;

            let addr = clients.active_addr(new).unwrap();
            assert_eq!(addr.port(), new_port);
            // the connection of the removed client is closed
            let conns = connection.conns.lock().await;
            assert_eq!(conns.keys().collect::<Vec<_>>(), [&(new, addr)]);
        })
        .await;
    }
}
