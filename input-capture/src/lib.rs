use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    mem::swap,
    sync::{Arc, Mutex},
    task::{Poll, ready},
};

use async_trait::async_trait;
use futures::StreamExt;
use futures_core::Stream;

use input_event::{
    Event, KeyboardEvent,
    edge::{Attachment, Monitor, MonitorId, Rect},
    scancode,
};

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};

pub mod error;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// Capture began at a normalized coordinate along the desktop edge.
    BeginAt(u16),
    /// input event coming from capture handle
    Input(Event),
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::BeginAt(fraction) => write!(f, "begin capture at {fraction}"),
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn edge(self) -> input_event::edge::Edge {
        match self {
            Self::Left => input_event::edge::Edge::Left,
            Self::Right => input_event::edge::Edge::Right,
            Self::Top => input_event::edge::Edge::Top,
            Self::Bottom => input_event::edge::Edge::Bottom,
        }
    }
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// An edge of the screen that can lead to a client.
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub struct ScreenEdge {
    pub pos: Position,
    /// ignored by backends without [`Capture::supports_monitors`]
    pub attachment: Attachment,
}

impl From<Position> for ScreenEdge {
    /// the edge of the whole desktop
    fn from(pos: Position) -> Self {
        Self {
            pos,
            attachment: Attachment::Desktop,
        }
    }
}

impl Display for ScreenEdge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.pos)
    }
}

/// A connected monitor, in the coordinates of the capture backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// identifies the monitor across restarts
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn geometry(&self) -> Monitor {
        Monitor {
            id: MonitorId::new(&self.name),
            rect: Rect {
                left: f64::from(self.x),
                top: f64::from(self.y),
                right: f64::from(self.x + self.width),
                bottom: f64::from(self.y + self.height),
            },
            primary: self.primary,
        }
    }
}

/// The monitors that clients can be attached to. Empty on platforms where only
/// the edges of the whole desktop are supported.
pub fn monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    return windows::monitors();
    #[cfg(not(windows))]
    vec![]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputCapture {
    /// capture backend
    capture: Box<dyn Capture>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from edge to ids
    position_map: HashMap<ScreenEdge, Vec<CaptureHandle>>,
    /// map from id to edge
    id_map: HashMap<CaptureHandle, ScreenEdge>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureEvent)>,
    /// currently active capture (if any)
    active: Option<ScreenEdge>,
}

/// identifies the window that portal dialogs are attached to
#[cfg(libei)]
pub use ashpd::WindowIdentifierType as WindowIdentifier;

/// no portal backend available -> there is never a window to attach to
#[cfg(not(libei))]
#[derive(Clone, Debug)]
pub enum WindowIdentifier {}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(
        &mut self,
        id: CaptureHandle,
        edge: ScreenEdge,
    ) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));
        let pos = self.supported_edge(edge);

        self.id_map.insert(id, pos);

        if let Some(v) = self.position_map.get_mut(&pos) {
            v.push(id);
            Ok(())
        } else {
            self.position_map.insert(pos, vec![id]);
            self.capture.create(pos).await
        }
    }

    /// Backends that do not know the monitors only see edges of the desktop, so
    /// that captures on the same side share one there.
    fn supported_edge(&self, edge: ScreenEdge) -> ScreenEdge {
        if self.capture.supports_monitors() {
            edge
        } else {
            edge.pos.into()
        }
    }

    /// Set how many pixels the cursor has to be pushed past an edge to cross
    /// it, where 0 crosses immediately. Only the Windows backend supports this.
    pub fn set_edge_resistance(&mut self, distance: u32) {
        self.capture.set_edge_resistance(f64::from(distance));
    }

    /// Report that the client behind the active capture has answered.
    pub fn confirm_crossing(&mut self) {
        self.capture.confirm_crossing();
    }

    pub fn active_pos(&self) -> Option<ScreenEdge> {
        self.active
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");

        log::debug!("destroying capture {id} @ {pos}");
        self.pending.retain(|&(handle, _)| handle != id);
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.capture.destroy(pos).await?;
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.active.take();
        self.pressed_keys.clear();
        self.capture.release().await
    }

    /// Release at the relative coordinate on the given local edge.
    pub async fn release_at(
        &mut self,
        edge: ScreenEdge,
        fraction: u16,
    ) -> Result<(), CaptureError> {
        self.active.take();
        self.pressed_keys.clear();
        let edge = self.supported_edge(edge);
        self.capture.release_at(edge, fraction).await
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(
        backend: Option<Backend>,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    ) -> Result<Self, CaptureCreationError> {
        let capture = create(backend, window_identifier).await?;
        Ok(Self {
            active: None,
            capture,
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
        })
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(e) = self.pending.pop_front() {
            return Poll::Ready(Some(Ok(e)));
        }

        // ready
        let event = ready!(self.capture.poll_next_unpin(cx));

        // stream closed
        let event = match event {
            Some(e) => e,
            None => return Poll::Ready(None),
        };

        // error occurred
        let (pos, event) = match event {
            Ok(e) => e,
            Err(e) => return Poll::Ready(Some(Err(e))),
        };

        // handle key presses
        if let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) = event {
            self.update_pressed_keys(key, state);
        }

        // note active capture
        if let CaptureEvent::Begin | CaptureEvent::BeginAt(_) = event {
            self.active = Some(pos);
        }

        let len = self
            .position_map
            .get(&pos)
            .map(|ids| ids.len())
            .unwrap_or(0);

        match len {
            0 => {
                // the backend was ready, so it did not register the waker
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            1 => Poll::Ready(Some(Ok((
                self.position_map.get(&pos).expect("no id")[0],
                event,
            )))),
            _ => {
                let mut position_map = HashMap::new();
                swap(&mut self.position_map, &mut position_map);
                {
                    for &id in position_map.get(&pos).expect("position") {
                        self.pending.push_back((id, event));
                    }
                }
                swap(&mut self.position_map, &mut position_map);

                Poll::Ready(Some(Ok(self.pending.pop_front().expect("event"))))
            }
        }
    }
}

// async_trait marks its boxed futures #[must_use], which clippy flags as redundant.
// Fixed in async-trait 0.1.92. Remove this allow with the dependency refresh in #35.
#[allow(clippy::double_must_use)]
#[async_trait]
trait Capture: Stream<Item = Result<(ScreenEdge, CaptureEvent), CaptureError>> + Unpin {
    /// Whether edges of a single monitor are supported. If not, every edge is
    /// that of the whole desktop.
    fn supports_monitors(&self) -> bool {
        false
    }

    /// Set how many pixels the cursor has to be pushed past an edge to cross
    /// it. Backends that can't measure the push cross immediately.
    fn set_edge_resistance(&mut self, _distance: f64) {}

    /// The client of the active capture is there, so the cursor did cross.
    /// Backends can show this to the user. Repeated calls are ignored.
    fn confirm_crossing(&mut self) {}

    /// create a new client with the given id
    async fn create(&mut self, edge: ScreenEdge) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, edge: ScreenEdge) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    async fn release_at(&mut self, edge: ScreenEdge, fraction: u16) -> Result<(), CaptureError>;

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;
}

async fn create_backend(
    backend: Backend,
    _window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
) -> Result<Box<dyn Capture>, CaptureCreationError> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(Box::new(
            libei::LibeiInputCapture::new(_window_identifier).await?,
        )),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(Box::new(layer_shell::LayerShellInputCapture::new()?)),
        #[cfg(x11)]
        Backend::X11 => Ok(Box::new(x11::X11InputCapture::new()?)),
        #[cfg(windows)]
        Backend::Windows => Ok(Box::new(windows::WindowsInputCapture::new())),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(Box::new(macos::MacOSInputCapture::new().await?)),
        Backend::Dummy => Ok(Box::new(dummy::DummyInputCapture::new())),
    }
}

async fn create(
    backend: Option<Backend>,
    window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
) -> Result<Box<dyn Capture>, CaptureCreationError> {
    if let Some(backend) = backend {
        let b = create_backend(backend, window_identifier).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
    ] {
        match create_backend(backend, window_identifier.clone()).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::Pin, task::Context, time::Duration};
    use tokio::{
        sync::mpsc,
        task::{LocalSet, spawn_local},
        time::timeout,
    };

    struct TestCapture(mpsc::Receiver<(ScreenEdge, CaptureEvent)>);

    impl Stream for TestCapture {
        type Item = Result<(ScreenEdge, CaptureEvent), CaptureError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx).map(|e| e.map(Ok))
        }
    }

    #[async_trait]
    impl Capture for TestCapture {
        async fn create(&mut self, _: ScreenEdge) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn destroy(&mut self, _: ScreenEdge) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release_at(&mut self, _: ScreenEdge, _: u16) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn terminate(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn destroy_only_discards_pending_events_for_that_handle() {
        let mut capture = InputCapture::new(Some(Backend::Dummy), Default::default())
            .await
            .unwrap();
        for id in 1..=3 {
            capture.create(id, Position::Left.into()).await.unwrap();
        }
        assert_eq!(
            capture.next().await.unwrap().unwrap(),
            (1, CaptureEvent::Begin)
        );
        capture.destroy(2).await.unwrap();
        assert_eq!(
            capture.next().await.unwrap().unwrap(),
            (3, CaptureEvent::Begin)
        );
        assert!(capture.pending.is_empty());
    }

    #[tokio::test]
    async fn event_without_capture_does_not_stall_the_stream() {
        let (tx, rx) = mpsc::channel(10);
        let mut capture = InputCapture {
            capture: Box::new(TestCapture(rx)),
            pressed_keys: Default::default(),
            position_map: Default::default(),
            id_map: Default::default(),
            pending: Default::default(),
            active: None,
        };
        capture.create(1, Position::Left.into()).await.unwrap();
        capture.create(2, Position::Right.into()).await.unwrap();
        capture.destroy(1).await.unwrap();

        // still queued by the backend when the capture was destroyed
        tx.send((Position::Left.into(), CaptureEvent::Begin))
            .await
            .unwrap();
        let test = async {
            // in its own task, so that only the stream can wake it
            let next = spawn_local(async move { capture.next().await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send((Position::Right.into(), CaptureEvent::Begin))
                .await
                .unwrap();
            let event = timeout(Duration::from_secs(1), next).await;
            let event = event.expect("stalled").unwrap().unwrap().unwrap();
            assert_eq!(event, (2, CaptureEvent::Begin));
        };
        LocalSet::new().run_until(test).await;
    }
}
