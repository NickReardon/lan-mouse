//! Soft glow on the edge of the screen where the cursor crosses.
//!
//! The window lives on its own thread. The capture thread runs the low-level
//! hooks and must not wait for any drawing.

use std::ptr::null_mut;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use input_event::edge::{Edge, Rect};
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
const FRAME_MS: u32 = 15;
const TIMER_ID: usize = 1;
/// red, green, blue
const COLOR: [f64; 3] = [120.0, 185.0, 255.0];

#[derive(Clone, Copy, Debug)]
pub(super) struct Glow {
    /// monitor that the glow is confined to
    pub(super) monitor: Rect,
    pub(super) edge: Edge,
    /// center of the glow along the edge
    pub(super) at: (f64, f64),
    /// brightness from 0 to 1
    pub(super) level: f64,
}

pub(super) struct EdgeLight {
    /// only the latest glow matters
    next: Arc<Mutex<Option<Glow>>>,
    thread: Option<thread::JoinHandle<()>>,
    thread_id: u32,
}

impl EdgeLight {
    /// `None` if the window can't be created. Crossing works without it.
    pub(super) fn start() -> Option<Self> {
        let next = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let requests = Arc::clone(&next);
        let thread = thread::spawn(move || match unsafe { Overlay::new() } {
            Ok(overlay) => {
                let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
                overlay.run(&requests);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        });
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Some(Self {
                next,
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

    /// Show a glow, replacing the current one. Does not wait for it.
    pub(super) fn show(&self, glow: Glow) {
        self.next.lock().unwrap().replace(glow);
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
    edge: Edge,
    size: (i32, i32),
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

    fn run(mut self, requests: &Mutex<Option<Glow>>) {
        let mut current: Option<(Glow, Instant)> = None;
        let mut msg = MSG::default();
        // 0 is WM_QUIT, -1 an error
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            match msg.message {
                WM_USER => {
                    let Some(glow) = requests.lock().unwrap().take() else {
                        continue;
                    };
                    if current.is_none() && !animations_enabled() {
                        continue;
                    }
                    let start = current.is_none();
                    current = Some((glow, Instant::now()));
                    if let Err(e) = unsafe { self.draw(&glow, glow.level) } {
                        log::debug!("edge light: {e}");
                    } else if start {
                        unsafe { self.show() };
                    }
                }
                WM_TIMER => {
                    let Some((glow, since)) = current else {
                        continue;
                    };
                    let level = glow.level * fade(since.elapsed());
                    if level > 0.0 {
                        let _ = unsafe { self.draw(&glow, level) };
                    } else {
                        current = None;
                        unsafe { self.hide() };
                    }
                }
                _ => {
                    unsafe { DispatchMessageW(&msg) };
                }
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

    unsafe fn draw(&mut self, glow: &Glow, level: f64) -> windows::core::Result<()> {
        let size = glow_size(glow.monitor, glow.edge);
        self.prepare_image(glow.edge, size)?;
        let Some(part) = place(glow, size) else {
            return Ok(());
        };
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

    /// Render the glow at full brightness, unless that is what `dc` holds.
    unsafe fn prepare_image(&mut self, edge: Edge, size: (i32, i32)) -> windows::core::Result<()> {
        if let Some(image) = &self.image {
            if image.edge == edge && image.size == size {
                return Ok(());
            }
        }
        let (width, height) = size;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // negative for top-down rows
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let pixels =
            std::slice::from_raw_parts_mut(bits.cast::<u32>(), width as usize * height as usize);
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let (x, y) = (i as i32 % width, i as i32 / width);
            *pixel = premultiplied(intensity(edge, size, x, y));
        }
        let previous = SelectObject(self.dc, bitmap.into());
        match self.image.replace(Image { bitmap, edge, size }) {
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

/// Relative to the monitor, so that it looks alike on every resolution.
fn glow_size(monitor: Rect, edge: Edge) -> (i32, i32) {
    let short = (monitor.right - monitor.left).min(monitor.bottom - monitor.top);
    let along = (short / 3.0).max(1.0) as i32;
    let depth = (short / 36.0).max(1.0) as i32;
    match edge {
        Edge::Left | Edge::Right => (depth, along),
        Edge::Top | Edge::Bottom => (along, depth),
    }
}

#[derive(Debug, PartialEq)]
struct Part {
    position: POINT,
    size: SIZE,
    /// top left corner of the part within the image
    source: POINT,
}

/// Where the image goes on the screen, cut off at the bounds of the monitor.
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

/// Brightest at the edge next to the cursor, from 0 to 1.
fn intensity(edge: Edge, (width, height): (i32, i32), x: i32, y: i32) -> f64 {
    let relative = |v: i32, size: i32| (f64::from(v) + 0.5) / f64::from(size);
    let (x, y) = (relative(x, width), relative(y, height));
    let (depth, along) = match edge {
        Edge::Left => (x, y),
        Edge::Right => (1.0 - x, y),
        Edge::Top => (y, x),
        Edge::Bottom => (1.0 - y, x),
    };
    let along = along * 2.0 - 1.0;
    (1.0 - depth).powi(2) * (1.0 - along * along).powi(2)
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
            level: 1.0,
        }
    }

    #[test]
    fn glow_is_centered_on_the_cursor() {
        let size = glow_size(MONITOR, Edge::Right);
        assert_eq!(size, (40, 480));
        let part = place(&glow(Edge::Right, (-1.0, 700.0)), size).unwrap();
        assert_eq!(part.position, POINT { x: -40, y: 460 });
        assert_eq!(part.size, SIZE { cx: 40, cy: 480 });
        assert_eq!(part.source, POINT { x: 0, y: 0 });
    }

    #[test]
    fn glow_stays_on_its_monitor() {
        let size = glow_size(MONITOR, Edge::Top);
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
            let (width, height) = glow_size(MONITOR, edge);
            let at = |x, y| intensity(edge, (width, height), x, y);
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
    fn fades_out_completely() {
        assert_eq!(fade(Duration::ZERO), 1.0);
        assert_eq!(fade(FADE), 0.0);
        assert_eq!(fade(FADE * 2), 0.0);
    }

    /// `cargo test -p input-capture edge_light -- --ignored`
    #[test]
    #[ignore = "shows the light on the screen"]
    fn show_edge_light() {
        let light = EdgeLight::start().expect("edge light");
        let monitor = super::super::monitors()[0].geometry().rect;
        let at = (monitor.right - 1.0, (monitor.top + monitor.bottom) / 2.0);
        for i in 1..=100 {
            light.show(Glow {
                monitor,
                edge: Edge::Right,
                at,
                level: f64::from(i) / 100.0,
            });
            thread::sleep(Duration::from_millis(30));
        }
        thread::sleep(FADE * 2);
    }
}
