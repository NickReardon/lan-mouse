//! Soft glow on the edge of the screen where the cursor crosses.
//!
//! The window lives on its own thread. The capture thread runs the low-level
//! hooks and must not wait for any drawing.

use std::ptr::null_mut;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use input_event::edge::{Edge, PUSH_WINDOW_MS, Rect};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC,
    HGDIOBJ, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_TOPMOST,
    KillTimer, MSG, PostThreadMessageW, RegisterClassW, SPI_GETCLIENTAREAANIMATION, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow,
    WM_QUIT, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const FADE: Duration = Duration::from_millis(300);
/// brightness that remains while the cursor is near the edge
const FLOOR_LEVEL: f64 = 0.25;
/// brightness just before a push crosses
const PUSHED_LEVEL: f64 = 0.85;
/// brightness of a flash away from the cursor, relative to that next to it
const FLASH_EDGE_LEVEL: f64 = 0.6;
/// size of the glow at a full push, relative to that without one
const PUSHED_SCALE: f64 = 2.0;
/// the size changes in steps, so that it isn't drawn again for every frame
const SCALE_STEPS: f64 = 64.0;
/// one soft pulse while the cursor stays at the edge
const BREATH: Duration = Duration::from_millis(1600);
/// part of the floor that goes away in between
const BREATH_DEPTH: f64 = 0.35;
/// time constant for changes, just enough to hide single steps
const EASING: Duration = Duration::from_millis(40);
/// a push is over if the mouse stood still for this long
const PUSH_TIMEOUT: Duration = Duration::from_millis(PUSH_WINDOW_MS as u64);
const FRAME_MS: u32 = 15;
const TIMER_ID: usize = 1;
/// red, green, blue
const COLOR: [f64; 3] = [120.0, 185.0, 255.0];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Glow {
    /// monitor that the glow is confined to
    pub(super) monitor: Rect,
    pub(super) edge: Edge,
    /// center of the glow along the edge
    pub(super) at: (f64, f64),
    /// part of the push needed to cross that is done, from 0 to 1
    pub(super) push: f64,
}

/// What to show. The light reads it on every frame.
#[derive(Default)]
struct Request {
    /// stays on until it is taken away, with the time of the last motion
    hold: Option<(Glow, Instant)>,
    /// fades out by itself
    flash: Option<Glow>,
}

pub(super) struct EdgeLight {
    request: Arc<Mutex<Request>>,
    thread: Option<thread::JoinHandle<()>>,
    thread_id: u32,
}

impl EdgeLight {
    /// `None` if the window can't be created. Crossing works without it.
    pub(super) fn start() -> Option<Self> {
        let request = Arc::new(Mutex::new(Request::default()));
        let (ready_tx, ready_rx) = mpsc::channel();
        let shared = Arc::clone(&request);
        let thread = thread::spawn(move || match unsafe { Overlay::new() } {
            Ok(overlay) => {
                let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
                overlay.run(&shared);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        });
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Some(Self {
                request,
                thread: Some(thread),
                thread_id,
            }),
            Ok(Err(e)) => {
                log::warn!("edge light unavailable: {e}");
                None
            }
            Err(_) => None,
        }
    }

    /// Light up the whole edge once and fade out. Does not wait for it.
    pub(super) fn flash(&self, glow: Glow) {
        *self.request.lock().unwrap() = Request {
            hold: None,
            flash: Some(glow),
        };
        self.wake();
    }

    /// Keep a soft pulse on until this is called with `None`.
    pub(super) fn hold(&self, glow: Option<Glow>) {
        let hold = glow.map(|glow| (glow, Instant::now()));
        let previous = std::mem::replace(&mut self.request.lock().unwrap().hold, hold);
        // while it is on, the light picks up changes by itself
        if previous.is_none() && glow.is_some() {
            self.wake();
        }
    }

    fn wake(&self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_USER, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for EdgeLight {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the light looks like at one moment.
#[derive(Clone, Copy, Debug)]
struct Frame {
    /// brightness of the spot next to the cursor
    spot: f64,
    /// brightness of the flash, which covers the whole edge of the monitor
    flash: f64,
    /// size relative to that without a push
    scale: f64,
}

impl Frame {
    /// Whether less than one step of brightness is left.
    fn is_dark(&self) -> bool {
        self.spot.max(self.flash) < 1.0 / 255.0
    }
}

/// Brightness and size over time while the light is on.
struct Light {
    /// where it is
    glow: Glow,
    since: Instant,
    updated: Instant,
    /// eased from 0 to 1 while the cursor is near the edge
    presence: f64,
    /// eased push
    push: f64,
    /// start of the last flash
    flash: Option<Instant>,
}

impl Light {
    fn new(glow: Glow, now: Instant) -> Self {
        Self {
            glow,
            since: now,
            updated: now,
            presence: 0.0,
            push: 0.0,
            flash: None,
        }
    }

    fn update(&mut self, hold: Option<Glow>, flash: Option<Glow>, now: Instant) -> Frame {
        if flash.is_some() {
            self.flash = Some(now);
        }
        if let Some(glow) = hold.or(flash) {
            if (glow.edge, glow.monitor) != (self.glow.edge, self.glow.monitor) {
                // fade in again at the other edge
                self.presence = 0.0;
                self.push = 0.0;
            }
            self.glow = glow;
        }
        let step = (now - self.updated).as_secs_f64() / EASING.as_secs_f64();
        let ease = 1.0 - (-step).exp();
        self.updated = now;
        let (presence, push) = hold.map_or((0.0, 0.0), |glow| (1.0, glow.push));
        self.presence += (presence - self.presence) * ease;
        self.push += (push - self.push) * ease;

        let floor = FLOOR_LEVEL * breath(now - self.since);
        let spot = self.presence * (floor + (PUSHED_LEVEL - floor) * self.push);
        let flash = self.flash.map_or(0.0, |start| fade(now - start));
        let scale = 1.0 + (PUSHED_SCALE - 1.0) * self.push.max(flash);
        Frame { spot, flash, scale }
    }
}

/// Click-through window that never takes the focus.
struct Overlay {
    window: HWND,
    dc: HDC,
    /// bitmap that was in `dc` originally
    initial: HGDIOBJ,
    image: Option<Image>,
}

struct Image {
    bitmap: HBITMAP,
    /// owned by the bitmap
    pixels: *mut u32,
    size: (i32, i32),
    /// edge of the spot at full brightness, if that is what it shows
    spot: Option<Edge>,
}

impl Overlay {
    unsafe fn new() -> windows::core::Result<Self> {
        // the capture thread reports physical pixels
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("lan-mouse-edge-light"),
            ..Default::default()
        };
        // fails if capture was restarted, the class is still registered then
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("lan-mouse-edge-light"),
            w!("lan-mouse-edge-light"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        Ok(Self {
            window,
            dc: CreateCompatibleDC(None),
            initial: HGDIOBJ::default(),
            image: None,
        })
    }

    fn run(mut self, request: &Mutex<Request>) {
        let mut light: Option<Light> = None;
        let mut msg = MSG::default();
        // 0 is WM_QUIT, -1 an error
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            if msg.message != WM_USER && msg.message != WM_TIMER {
                unsafe { DispatchMessageW(&msg) };
                continue;
            }
            let (hold, flash) = {
                let mut request = request.lock().unwrap();
                (request.hold, request.flash.take())
            };
            let now = Instant::now();
            let hold = hold.map(|(glow, moved)| Glow {
                push: if now.saturating_duration_since(moved) > PUSH_TIMEOUT {
                    0.0
                } else {
                    glow.push
                },
                ..glow
            });
            let start = light.is_none();
            if start {
                let Some(glow) = flash.or(hold).filter(|_| animations_enabled()) else {
                    continue;
                };
                light = Some(Light::new(glow, now));
            }
            let Some(current) = &mut light else { continue };
            let frame = current.update(hold, flash, now);
            if !start && hold.is_none() && frame.is_dark() {
                light = None;
                unsafe { self.hide() };
                continue;
            }
            if let Err(e) = unsafe { self.draw(&current.glow, &frame) } {
                log::debug!("edge light: {e}");
            }
            if start {
                unsafe { self.show() };
            }
        }
    }

    unsafe fn show(&self) {
        // also moves it above windows that became topmost since
        let _ = SetWindowPos(
            self.window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(Some(self.window), TIMER_ID, FRAME_MS, None);
    }

    unsafe fn hide(&self) {
        let _ = KillTimer(Some(self.window), TIMER_ID);
        let _ = ShowWindow(self.window, SW_HIDE);
    }

    unsafe fn draw(&mut self, glow: &Glow, frame: &Frame) -> windows::core::Result<()> {
        let size = glow_size(glow.monitor, glow.edge, frame.scale);
        if frame.flash >= 1.0 / 255.0 {
            // the size stays the same while it fades, to reuse the bitmap
            let strip = strip_size(glow.monitor, glow.edge);
            self.paint(strip, &strip_intensity(glow, frame, strip, size))?;
            let position = place_strip(glow, strip);
            return self.update_window(position, 1.0);
        }
        let image = self.image.as_ref();
        if !image.is_some_and(|i| i.spot == Some(glow.edge) && i.size == size) {
            self.paint(size, &spot_intensity(glow.edge, size))?;
            if let Some(image) = &mut self.image {
                image.spot = Some(glow.edge);
            }
        }
        match place(glow, size) {
            Some(part) => self.update_window(part, frame.spot),
            None => Ok(()),
        }
    }

    unsafe fn update_window(&self, part: Part, level: f64) -> windows::core::Result<()> {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (level.clamp(0.0, 1.0) * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            self.window,
            None,
            Some(&part.position),
            Some(&part.size),
            Some(self.dc),
            Some(&part.source),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    }

    /// Draw the product of the factors for each column and row.
    unsafe fn paint(
        &mut self,
        size: (i32, i32),
        (columns, rows): &(Vec<f64>, Vec<f64>),
    ) -> windows::core::Result<()> {
        if self.image.as_ref().is_none_or(|i| i.size != size) {
            self.resize(size)?;
        }
        let Some(image) = &mut self.image else {
            return Ok(());
        };
        image.spot = None;
        let (width, height) = (size.0 as usize, size.1 as usize);
        let pixels = std::slice::from_raw_parts_mut(image.pixels, width * height);
        // this covers a whole edge of the monitor on every frame of a flash
        let shades: [u32; 256] = std::array::from_fn(|i| premultiplied(i as f64 / 255.0));
        for (row, y) in pixels.chunks_exact_mut(width).zip(rows) {
            for (pixel, x) in row.iter_mut().zip(columns) {
                *pixel = shades[(x * y * 255.0 + 0.5) as usize & 255];
            }
        }
        Ok(())
    }

    unsafe fn resize(&mut self, size: (i32, i32)) -> windows::core::Result<()> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0,
                // negative for top-down rows
                biHeight: -size.1,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let previous = SelectObject(self.dc, bitmap.into());
        let image = Image {
            bitmap,
            pixels: bits.cast(),
            size,
            spot: None,
        };
        match self.image.replace(image) {
            Some(old) => {
                let _ = DeleteObject(old.bitmap.into());
            }
            None => self.initial = previous,
        }
        Ok(())
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if let Some(image) = self.image.take() {
                SelectObject(self.dc, self.initial);
                let _ = DeleteObject(image.bitmap.into());
            }
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.window);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

/// The "Animation effects" setting of Windows.
fn animations_enabled() -> bool {
    let mut enabled = windows::core::BOOL(1);
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_err() || enabled.as_bool()
}

fn fade(elapsed: Duration) -> f64 {
    let left = 1.0 - elapsed.as_secs_f64() / FADE.as_secs_f64();
    left.max(0.0).powi(2)
}

/// Soft pulse that starts at full brightness.
fn breath(elapsed: Duration) -> f64 {
    let phase = elapsed.as_secs_f64() / BREATH.as_secs_f64() * std::f64::consts::TAU;
    1.0 - BREATH_DEPTH * (1.0 - phase.cos()) / 2.0
}

/// Relative to the monitor, so that it looks alike on every resolution.
fn glow_size(monitor: Rect, edge: Edge, scale: f64) -> (i32, i32) {
    let scale = (scale * SCALE_STEPS).round() / SCALE_STEPS;
    let short = (monitor.right - monitor.left).min(monitor.bottom - monitor.top);
    let along = (short / 3.0 * scale).max(1.0) as i32;
    let depth = (short / 36.0 * scale).max(1.0) as i32;
    match edge {
        Edge::Left | Edge::Right => (depth, along),
        Edge::Top | Edge::Bottom => (along, depth),
    }
}

/// The whole edge of the monitor, as deep as the glow gets.
fn strip_size(monitor: Rect, edge: Edge) -> (i32, i32) {
    let (width, height) = glow_size(monitor, edge, PUSHED_SCALE);
    match edge {
        Edge::Left | Edge::Right => (width, (monitor.bottom - monitor.top) as i32),
        Edge::Top | Edge::Bottom => ((monitor.right - monitor.left) as i32, height),
    }
}

#[derive(Debug, PartialEq)]
struct Part {
    position: POINT,
    size: SIZE,
    /// top left corner of the part within the image
    source: POINT,
}

/// Where the spot goes on the screen, cut off at the bounds of the monitor.
fn place(glow: &Glow, (width, height): (i32, i32)) -> Option<Part> {
    let (at_x, at_y) = (glow.at.0 as i32, glow.at.1 as i32);
    let (left, top) = (glow.monitor.left as i32, glow.monitor.top as i32);
    let (right, bottom) = (glow.monitor.right as i32, glow.monitor.bottom as i32);
    let (x, y) = match glow.edge {
        Edge::Left => (left, at_y - height / 2),
        Edge::Right => (right - width, at_y - height / 2),
        Edge::Top => (at_x - width / 2, top),
        Edge::Bottom => (at_x - width / 2, bottom - height),
    };
    let position = POINT {
        x: x.max(left),
        y: y.max(top),
    };
    let size = SIZE {
        cx: (x + width).min(right) - position.x,
        cy: (y + height).min(bottom) - position.y,
    };
    let source = POINT {
        x: position.x - x,
        y: position.y - y,
    };
    (size.cx > 0 && size.cy > 0).then_some(Part {
        position,
        size,
        source,
    })
}

fn place_strip(glow: &Glow, (width, height): (i32, i32)) -> Part {
    let x = match glow.edge {
        Edge::Right => glow.monitor.right as i32 - width,
        _ => glow.monitor.left as i32,
    };
    let y = match glow.edge {
        Edge::Bottom => glow.monitor.bottom as i32 - height,
        _ => glow.monitor.top as i32,
    };
    Part {
        position: POINT { x, y },
        size: SIZE {
            cx: width,
            cy: height,
        },
        source: POINT { x: 0, y: 0 },
    }
}

/// Factors from 0 to 1 for each column and row, a pixel is the product of both.
/// `along` gets the pixels from the start of the edge, `depth` those from the
/// edge inwards.
fn intensity(
    edge: Edge,
    (width, height): (i32, i32),
    along: impl Fn(f64) -> f64,
    depth: impl Fn(f64) -> f64,
) -> (Vec<f64>, Vec<f64>) {
    let center = |v: i32| f64::from(v) + 0.5;
    let inwards = |size: i32| {
        let depth = &depth;
        (0..size).map(move |v| match edge {
            Edge::Left | Edge::Top => depth(center(v)),
            Edge::Right | Edge::Bottom => depth(f64::from(size) - center(v)),
        })
    };
    let along = |size: i32| (0..size).map(|v| along(center(v)));
    match edge {
        Edge::Left | Edge::Right => (inwards(width).collect(), along(height).collect()),
        Edge::Top | Edge::Bottom => (along(width).collect(), inwards(height).collect()),
    }
}

/// Falls off from the edge until `depth`.
fn depth_factor(v: f64, depth: f64) -> f64 {
    (1.0 - v / depth).max(0.0).powi(2)
}

/// Falls off to both sides, from the middle of `length`.
fn spot_factor(v: f64, length: f64) -> f64 {
    let v = v / length * 2.0 - 1.0;
    (1.0 - v * v).max(0.0).powi(2)
}

fn along_and_depth(edge: Edge, (width, height): (i32, i32)) -> (f64, f64) {
    match edge {
        Edge::Left | Edge::Right => (height.into(), width.into()),
        Edge::Top | Edge::Bottom => (width.into(), height.into()),
    }
}

/// Brightest at the edge next to the cursor.
fn spot_intensity(edge: Edge, size: (i32, i32)) -> (Vec<f64>, Vec<f64>) {
    let (length, depth) = along_and_depth(edge, size);
    intensity(
        edge,
        size,
        |v| spot_factor(v, length),
        |v| depth_factor(v, depth),
    )
}

/// The flash along the whole edge, brightest next to the cursor, which fades into a spot of size `spot`.
fn strip_intensity(
    glow: &Glow,
    frame: &Frame,
    strip: (i32, i32),
    spot: (i32, i32),
) -> (Vec<f64>, Vec<f64>) {
    let (length, depth) = along_and_depth(glow.edge, spot);
    let at = match glow.edge {
        Edge::Left | Edge::Right => glow.at.1 - glow.monitor.top,
        Edge::Top | Edge::Bottom => glow.at.0 - glow.monitor.left,
    };
    let start = at - length / 2.0;
    intensity(
        glow.edge,
        strip,
        |v| {
            let near = spot_factor(v - start, length);
            let flash = FLASH_EDGE_LEVEL + (1.0 - FLASH_EDGE_LEVEL) * near;
            (frame.flash * flash).max(frame.spot * near)
        },
        |v| depth_factor(v, depth),
    )
}

/// BGRA pixel as layered windows expect it
fn premultiplied(alpha: f64) -> u32 {
    let [r, g, b] = COLOR.map(|c| (c * alpha).round() as u32);
    ((alpha * 255.0).round() as u32) << 24 | r << 16 | g << 8 | b
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Rect = Rect {
        left: -2560.0,
        top: 0.0,
        right: 0.0,
        bottom: 1440.0,
    };

    fn glow(edge: Edge, at: (f64, f64)) -> Glow {
        Glow {
            monitor: MONITOR,
            edge,
            at,
            push: 1.0,
        }
    }

    #[test]
    fn glow_is_centered_on_the_cursor() {
        let size = glow_size(MONITOR, Edge::Right, 1.0);
        assert_eq!(size, (40, 480));
        let part = place(&glow(Edge::Right, (-1.0, 700.0)), size).unwrap();
        assert_eq!(part.position, POINT { x: -40, y: 460 });
        assert_eq!(part.size, SIZE { cx: 40, cy: 480 });
        assert_eq!(part.source, POINT { x: 0, y: 0 });
    }

    #[test]
    fn glow_stays_on_its_monitor() {
        let size = glow_size(MONITOR, Edge::Top, 1.0);
        // next to the monitor on the right
        let part = place(&glow(Edge::Top, (-1.0, 0.0)), size).unwrap();
        assert_eq!(part.position.x + part.size.cx, 0);
        assert_eq!(part.source.x, 0);
        let part = place(&glow(Edge::Top, (-2560.0, 0.0)), size).unwrap();
        assert_eq!(part.position.x, -2560);
        assert_eq!(part.source.x, 240);
        assert_eq!(part.size.cx, 240);
    }

    #[test]
    fn glow_is_brightest_at_the_edge() {
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let (width, height) = glow_size(MONITOR, edge, 1.0);
            let (columns, rows) = spot_intensity(edge, (width, height));
            let at = |x: i32, y: i32| columns[x as usize] * rows[y as usize];
            let (outer, inner) = match edge {
                Edge::Left => (at(0, height / 2), at(width - 1, height / 2)),
                Edge::Right => (at(width - 1, height / 2), at(0, height / 2)),
                Edge::Top => (at(width / 2, 0), at(width / 2, height - 1)),
                Edge::Bottom => (at(width / 2, height - 1), at(width / 2, 0)),
            };
            assert!(outer > 0.9 && inner < 0.1, "{edge:?}: {outer} {inner}");
        }
        assert!(premultiplied(1.0) >> 24 == 255 && premultiplied(0.0) == 0);
    }

    #[test]
    fn flash_covers_the_whole_edge() {
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let glow = glow(edge, (-2000.0, 100.0));
            let strip = strip_size(MONITOR, edge);
            let part = place_strip(&glow, strip);
            let (x, y) = (part.position.x, part.position.y);
            let (right, bottom) = (x + part.size.cx, y + part.size.cy);
            let expected = match edge {
                Edge::Left => (-2560, 0, -2480, 1440),
                Edge::Right => (-80, 0, 0, 1440),
                Edge::Top => (-2560, 0, 0, 80),
                Edge::Bottom => (-2560, 1360, 0, 1440),
            };
            assert_eq!((x, y, right, bottom), expected);

            let frame = Frame {
                spot: 0.25,
                flash: 0.5,
                scale: 1.5,
            };
            let spot = glow_size(MONITOR, edge, frame.scale);
            let (columns, rows) = strip_intensity(&glow, &frame, strip, spot);
            let (along, depth) = match edge {
                Edge::Left | Edge::Right => (rows, columns),
                Edge::Top | Edge::Bottom => (columns, rows),
            };
            let least = along.iter().copied().fold(1.0, f64::min);
            let most = along.iter().copied().fold(0.0, f64::max);
            assert_eq!(least, 0.5 * FLASH_EDGE_LEVEL, "{edge:?}");
            assert!((0.49..=0.5).contains(&most), "{edge:?}: {most}");
            let brightest = depth.iter().copied().fold(0.0, f64::max);
            assert!(brightest > 0.9 && depth.contains(&0.0), "{edge:?}");
        }
    }

    #[test]
    fn flash_fades_into_the_spot_at_the_cursor() {
        let glow = glow(Edge::Top, (-2000.0, 0.0));
        let frame = Frame {
            spot: 0.25,
            flash: 0.01,
            scale: 1.0,
        };
        let strip = strip_size(MONITOR, Edge::Top);
        let spot = glow_size(MONITOR, Edge::Top, frame.scale);
        let (along, _) = strip_intensity(&glow, &frame, strip, spot);
        assert!(along[560] > 0.24);
        let far = 0.01 * FLASH_EDGE_LEVEL;
        assert_eq!((along[0], along[2000]), (far, far));
    }

    #[test]
    fn fades_out_completely() {
        assert_eq!(fade(Duration::ZERO), 1.0);
        assert_eq!(fade(FADE), 0.0);
        assert_eq!(fade(FADE * 2), 0.0);
    }

    /// Time in ms, brightness and size of each frame, for the push and flash at
    /// that time. No push means that the cursor is not near the edge.
    fn frames(count: u32, request: impl Fn(u32) -> (Option<f64>, bool)) -> Vec<(u32, f64, f64)> {
        let start = Instant::now();
        let at_edge = glow(Edge::Right, (-1.0, 700.0));
        let mut light = Light::new(at_edge, start);
        (0..count)
            .map(|i| {
                let ms = i * FRAME_MS;
                let (push, flash) = request(ms);
                let hold = push.map(|push| Glow { push, ..at_edge });
                let now = start + Duration::from_millis(ms.into());
                let frame = light.update(hold, flash.then_some(at_edge), now);
                (ms, frame.spot.max(frame.flash), frame.scale)
            })
            .collect()
    }

    #[test]
    fn uneven_pressure_never_goes_below_the_floor() {
        // pushes and pauses in turn
        let push = |ms| if ms / 100 % 2 == 0 { 0.7 } else { 0.0 };
        let floor = FLOOR_LEVEL * (1.0 - BREATH_DEPTH);
        for (ms, level, _) in frames(400, |ms| (Some(push(ms)), false)) {
            assert!(ms < 200 || level > floor * 0.95, "{ms}: {level}");
        }
    }

    #[test]
    fn glow_grows_with_the_push() {
        let all = frames(80, |ms| (Some(f64::from(ms) / 1200.0), false));
        for pair in all.windows(2).skip(1) {
            assert!(pair[1].2 > pair[0].2, "{pair:?}");
        }
        let (_, level, scale) = all[79];
        assert!(level > 0.7 && scale > 1.9, "{level} {scale}");
        assert_eq!(glow_size(MONITOR, Edge::Right, 2.0), (80, 960));
    }

    #[test]
    fn goes_out_when_the_cursor_moves_away() {
        let all = frames(80, |ms| (Some(0.9).filter(|_| ms < 600), false));
        assert!(all[39].1 > 0.7);
        assert!(all[79].1 < 1.0 / 255.0);
    }

    #[test]
    fn flash_fades_into_the_floor() {
        let all = frames(60, |ms| (Some(0.0).filter(|_| ms > 0), ms == 0));
        assert_eq!((all[0].1, all[0].2), (1.0, PUSHED_SCALE));
        for (ms, level, _) in all {
            assert!(level > 0.15, "{ms}: {level}");
        }
    }

    /// `cargo test -p input-capture edge_light -- --ignored`
    #[test]
    #[ignore = "shows the light on the screen"]
    fn show_edge_light() {
        let light = EdgeLight::start().expect("edge light");
        let monitor = super::super::monitors()[0].geometry().rect;
        let at = (monitor.right - 1.0, (monitor.top + monitor.bottom) / 2.0);
        let glow = |push| Glow {
            monitor,
            edge: Edge::Right,
            at,
            push,
        };
        light.hold(Some(glow(0.0)));
        thread::sleep(Duration::from_secs(2));
        for i in 0..100 {
            light.hold(Some(glow(f64::from(i) / 100.0)));
            thread::sleep(Duration::from_millis(20));
        }
        // the push times out
        thread::sleep(Duration::from_secs(1));
        light.flash(glow(1.0));
        thread::sleep(FADE * 3);
    }
}
