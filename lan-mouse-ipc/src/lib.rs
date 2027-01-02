use std::{
    collections::{HashMap, HashSet},
    env::VarError,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};
use thiserror::Error;

#[cfg(unix)]
use std::{
    env,
    path::{Path, PathBuf},
};

use input_event::edge::{self, Edge};
use serde::{Deserialize, Serialize};

mod connect;
mod connect_async;
mod listen;

pub use connect::{
    FrontendEventReader, FrontendRequestWriter, connect, connect_verified, try_connect,
};
pub use connect_async::{
    AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async, finish,
};
pub use listen::AsyncFrontendListener;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(transparent)]
    SocketPath(#[from] SocketPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("connection timed out")]
    Timeout,
}

#[derive(Debug, Error)]
pub enum IpcListenerCreationError {
    #[error("could not determine socket-path: `{0}`")]
    SocketPath(#[from] SocketPathError),
    #[error("service already running!")]
    AlreadyRunning,
    #[error("failed to bind lan-mouse socket: `{0}`")]
    Bind(io::Error),
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error occured: `{0}`")]
    Io(#[from] io::Error),
    #[error("invalid json: `{0}`")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Listen(#[from] IpcListenerCreationError),
}

pub const DEFAULT_PORT: u16 = 4242;

#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Position::Right,
            Position::Right => Position::Left,
            Position::Top => Position::Bottom,
            Position::Bottom => Position::Top,
        }
    }

    pub fn edge(self) -> Edge {
        match self {
            Position::Left => Edge::Left,
            Position::Right => Edge::Right,
            Position::Top => Edge::Top,
            Position::Bottom => Edge::Bottom,
        }
    }
}

/// The monitor whose edge leads to a client.
#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Serialize, Deserialize)]
pub enum MonitorChoice {
    /// the primary monitor, or the outermost one if another monitor is next to
    /// that edge of the primary monitor
    #[default]
    Auto,
    /// the outer edge of all monitors together
    Desktop,
    /// the monitor with this id, `Auto` while it is not available
    Monitor(String),
}

impl MonitorChoice {
    pub fn attachment(&self) -> edge::Attachment {
        match self {
            Self::Auto => edge::Attachment::Auto,
            Self::Desktop => edge::Attachment::Desktop,
            Self::Monitor(id) => edge::Attachment::Monitor(edge::MonitorId::new(id)),
        }
    }
}

/// Where a client is, relative to the monitors of this device.
#[derive(Debug, Default, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct Placement {
    pub pos: Position,
    pub monitor: MonitorChoice,
}

/// A monitor of this device.
#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct Monitor {
    /// stays the same across restarts, see [`MonitorChoice::Monitor`]
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

impl Monitor {
    pub fn geometry(&self) -> edge::Monitor {
        edge::Monitor {
            id: edge::MonitorId::new(&self.id),
            rect: edge::Rect {
                left: f64::from(self.x),
                top: f64::from(self.y),
                right: f64::from(self.x + self.width),
                bottom: f64::from(self.y + self.height),
            },
            primary: self.primary,
        }
    }
}

#[derive(Debug, Error)]
#[error("not a valid position: {pos}")]
pub struct PositionParseError {
    pos: String,
}

impl FromStr for Position {
    type Err = PositionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            _ => Err(PositionParseError { pos: s.into() }),
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Position::Left => "left",
                Position::Right => "right",
                Position::Top => "top",
                Position::Bottom => "bottom",
            }
        )
    }
}

impl TryFrom<&str> for Position {
    type Error = ();

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "left" => Ok(Position::Left),
            "right" => Ok(Position::Right),
            "top" => Ok(Position::Top),
            "bottom" => Ok(Position::Bottom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// hostname of this client
    pub hostname: Option<String>,
    /// fix ips, determined by the user
    pub fix_ips: Vec<IpAddr>,
    /// both active_addr and addrs can be None / empty so port needs to be stored seperately
    pub port: u16,
    /// position of a client on screen
    pub pos: Position,
    /// monitor whose edge leads to the client
    #[serde(default)]
    pub monitor: MonitorChoice,
    /// when `pos` was last changed on this device or the client, in
    /// milliseconds since the unix epoch, 0 if never. The later change wins
    /// when they disagree.
    #[serde(default)]
    pub pos_changed: u64,
    /// enter hook
    pub cmd: Option<String>,
    /// leave hook
    pub leave_cmd: Option<String>,
    /// pinned sha256 fingerprint of the client's certificate,
    /// `None` until the first successful connection pins it
    #[serde(default)]
    pub fingerprint: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            monitor: Default::default(),
            pos_changed: 0,
            cmd: None,
            leave_cmd: None,
            fingerprint: None,
        }
    }
}

/// Number of bytes in a sha256 certificate fingerprint.
const FINGERPRINT_LEN: usize = 32;

#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid certificate fingerprint `{0}`: expected 32 hex-encoded bytes (sha256)")]
pub struct InvalidFingerprint(pub String);

/// Normalize a sha256 certificate fingerprint to the canonical
/// lowercase, colon-separated form used throughout Lan Mouse
/// (`ab:cd:...`). Accepts upper- or lowercase hex with or without
/// colon separators and surrounding whitespace.
pub fn normalize_fingerprint(fingerprint: &str) -> Result<String, InvalidFingerprint> {
    let invalid = || InvalidFingerprint(fingerprint.to_string());
    let hex = fingerprint.trim().replace(':', "").to_ascii_lowercase();
    if hex.len() != FINGERPRINT_LEN * 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let pairs = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).expect("ascii hex"))
        .collect::<Vec<_>>();
    Ok(pairs.join(":"))
}

pub type ClientHandle = u64;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// tracks whether or not the client is available for emulation
    pub alive: bool,
    /// ips from dns
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// client has pressed keys
    pub has_pressed_keys: bool,
    /// dns resolving in progress
    pub resolving: bool,
    /// Peer's build short commit hash from the [`Hello`] proto
    /// event. `None` means we haven't received a Hello yet — either
    /// the connection is fresh, or the peer is on an older build
    /// that predates the Hello event. The frontend uses this to
    /// soft-warn on version mismatch.
    pub peer_commit: Option<[u8; 8]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    /// Identifies the daemon for launch-time readiness and targeted shutdown.
    InstanceInfo { pid: u32 },
    /// The daemon is shutting down; frontends must quit without restarting it.
    ShuttingDown,
    /// a client was created
    Created(ClientHandle, ClientConfig, ClientState),
    /// no such client
    NoSuchClient(ClientHandle),
    /// state changed
    State(ClientHandle, ClientConfig, ClientState),
    /// the client was deleted
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    /// the monitors that clients can be attached to, empty if only the edges
    /// of the whole desktop are supported
    Monitors(Vec<Monitor>),
    /// an error occured
    Error(String),
    /// capture status
    CaptureStatus(Status),
    /// emulation status
    EmulationStatus(Status),
    /// authorized public key fingerprints have been updated
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// new device connected
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// incoming device entered the screen
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// incoming disconnected
    IncomingDisconnected(SocketAddr),
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt { fingerprint: String },
    /// an outgoing connection was refused because the peer presented a
    /// certificate that does not match the client's pinned fingerprint
    PeerIdentityRejected {
        handle: ClientHandle,
        expected: String,
        received: String,
    },
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// Request the daemon's process identity (local IPC protocol 0.4).
    Identify,
    /// Gracefully stop this daemon and its frontends, only if the PID matches.
    Shutdown { pid: u32 },
    /// activate/deactivate client
    Activate(ClientHandle, bool),
    /// add a new client
    Create,
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// remove a client
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    /// resolve dns
    ResolveDns(ClientHandle),
    /// update hostname
    UpdateHostname(ClientHandle, Option<String>),
    /// update port
    UpdatePort(ClientHandle, u16),
    /// update position
    UpdatePosition(ClientHandle, Position),
    /// update the placements of several clients at once, e.g. to exchange two
    /// active clients without deactivating either
    UpdatePlacements(Vec<(ClientHandle, Placement)>),
    /// check whether the monitors changed
    RefreshMonitors,
    /// update fix-ips
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    /// request reenabling input capture
    EnableCapture,
    /// request reenabling input emulation
    EnableEmulation,
    /// synchronize all state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the hook command
    UpdateEnterHook(u64, Option<String>),
    /// change the leave hook command
    UpdateLeaveHook(u64, Option<String>),
    /// save config file
    SaveConfiguration,
    /// set or clear the pinned certificate fingerprint of a client
    UpdateFingerprint(ClientHandle, Option<String>),
    /// window identifier used to present input-capture / remote-desktop prompts.
    /// The frontend always sends this once on startup (`None` if no handle is
    /// available on this platform) so a service started with `--wait-for-window`
    /// does not block forever. `None` also clears a previously sent identifier,
    /// e.g. once the window was closed and its handle became invalid.
    WindowIdentifier(Option<WindowIdentifier>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowIdentifier {
    Wayland(String),
    X11(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Disabled,
    Enabled,
}

impl From<Status> for bool {
    fn from(status: Status) -> Self {
        match status {
            Status::Enabled => true,
            Status::Disabled => false,
        }
    }
}

#[cfg(unix)]
const LAN_MOUSE_SOCKET_NAME: &str = "lan-mouse-socket.sock";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let xdg_runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(Path::new(xdg_runtime_dir.as_str()).join(LAN_MOUSE_SOCKET_NAME))
}

#[cfg(all(unix, target_os = "macos"))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(Path::new(home.as_str())
        .join("Library")
        .join("Caches")
        .join(LAN_MOUSE_SOCKET_NAME))
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(unix)]
pub fn is_service_running() -> bool {
    let Ok(socket_path) = default_socket_path() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(windows)]
pub fn is_service_running() -> bool {
    std::net::TcpStream::connect("127.0.0.1:5252").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANONICAL: &str = "00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff";

    #[test]
    fn normalize_accepts_canonical_form() {
        assert_eq!(normalize_fingerprint(CANONICAL).as_deref(), Ok(CANONICAL));
    }

    #[test]
    fn normalize_accepts_uppercase_without_separators() {
        let input = format!("  {}\n", CANONICAL.replace(':', "").to_uppercase());
        assert_eq!(normalize_fingerprint(&input).as_deref(), Ok(CANONICAL));
    }

    #[test]
    fn normalize_rejects_wrong_length_and_non_hex() {
        assert!(normalize_fingerprint("").is_err());
        assert!(normalize_fingerprint(&CANONICAL[3..]).is_err());
        assert!(normalize_fingerprint(&format!("{CANONICAL}:00")).is_err());
        assert!(normalize_fingerprint(&CANONICAL.replace("ff", "fg")).is_err());
    }

    #[test]
    fn client_config_without_fingerprint_deserializes() {
        let json = r#"{"hostname":null,"fix_ips":[],"port":4242,"pos":"left","cmd":null,"leave_cmd":null}"#;
        let config: ClientConfig = serde_json::from_str(json).expect("valid client config");
        assert_eq!(config.fingerprint, None);
    }
}
