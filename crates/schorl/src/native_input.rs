//! Optional host keyboard/mouse/IME capture window for `schorl-native`.
//!
//! Opens a focusable host window via `winit` so typing on the physical Linux
//! keyboard (including Japanese IME via host `ibus`/`fcitx5`) and mouse/wheel
//! events route straight into the focused Wayland window inside Quest 3.
//!
//! Workspace shortcuts (do not collide with vim/tmux/shell):
//! - `F8` / `Shift+F8`: focus next / previous VR window
//! - `F9`: toggle reading zoom on the focused window
//! - `F10`: recenter all VR windows in front of the headset
//! - `Ctrl+Alt+T`: open a new `foot` terminal inside VR
//! - `Ctrl+Alt+L`: open the VR app launcher (`schorl-launcher`)
//! - `Ctrl+Alt+B`: open an isolated Wayland Chromium browser inside VR

use std::fs::File;
use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::time::Duration;

use schorl_input::{ButtonState, Keycode, PointerButton};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, delegate_noop};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::ModifiersState;
use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::platform::wayland::WindowAttributesExtWayland as _;
use winit::raw_window_handle::{
    HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
};
use winit::window::{Window, WindowId};

/// Input event captured from the physical Linux host keyboard/mouse/IME window.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeHostInputEvent {
    /// Linux evdev keycode press or release.
    Key {
        /// Evdev scancode expected by `schorl-compositor` seat.
        keycode: Keycode,
        /// Pressed or released.
        state: ButtonState,
    },
    /// Normalized pointer position `[0, 1] x [0, 1]` inside the input pad.
    Motion {
        /// Horizontal fraction (0 = left, 1 = right).
        x: f64,
        /// Vertical fraction (0 = top, 1 = bottom).
        y: f64,
    },
    /// Mouse button press/release.
    Button {
        /// Pointer button.
        button: PointerButton,
        /// Pressed or released.
        state: ButtonState,
    },
    /// Mouse wheel or touchpad scroll delta (positive = right / down).
    Scroll {
        /// Horizontal scroll amount.
        horizontal: f64,
        /// Vertical scroll amount.
        vertical: f64,
    },
    /// Host IME preedit composition update (e.g. Japanese kana conversion).
    ImePreedit {
        /// Active preedit text, or `None` when cleared.
        text: Option<String>,
        /// Byte offset of cursor start inside `text`.
        cursor_begin: i32,
        /// Byte offset of cursor end inside `text`.
        cursor_end: i32,
    },
    /// Host IME committed UTF-8 string.
    ImeCommit(String),
    /// `F8`: cycle keyboard focus to the next VR window.
    FocusNextWindow,
    /// `Shift+F8`: cycle keyboard focus to the previous VR window.
    FocusPrevWindow,
    /// `F9`: toggle reading zoom on the currently focused VR window.
    ToggleZoomFocused,
    /// `F10`: recenter all VR windows in front of the headset.
    RecenterWindows,
    /// `Ctrl+Alt+T`: spawn a fresh `foot` coding terminal in VR.
    SpawnTerminal,
    /// `Ctrl+Alt+L`: spawn the VR application launcher.
    SpawnLauncher,
    /// `Ctrl+Alt+B`: spawn an isolated Chromium browser in VR.
    SpawnBrowser,
    /// Host input window was closed.
    CloseRequested,
}

/// Non-blocking pumpable host keyboard/mouse/IME input bridge.
pub struct NativeHostInput {
    event_loop: EventLoop<()>,
    app: InputApp,
}

impl std::fmt::Debug for NativeHostInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeHostInput")
            .field("window_open", &self.app.window.is_some())
            .finish_non_exhaustive()
    }
}

impl NativeHostInput {
    /// Connect to the host display. Returns `Err` cleanly in headless sessions.
    pub fn open() -> Result<Self, String> {
        let event_loop = EventLoop::new().map_err(|e| e.to_string())?;
        Ok(Self {
            event_loop,
            app: InputApp::default(),
        })
    }

    /// Update the host capture window title (e.g. to show which VR window has focus).
    pub fn set_title(&self, title: &str) {
        if let Some(win) = self.app.window.as_ref() {
            win.set_title(title);
        }
    }

    /// Drain pending host keyboard/mouse/IME events without blocking.
    pub fn poll(&mut self) -> Vec<NativeHostInputEvent> {
        let status = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut self.app);
        if matches!(status, PumpStatus::Exit(_))
            && !self
                .app
                .events
                .iter()
                .any(|e| matches!(e, NativeHostInputEvent::CloseRequested))
        {
            self.app.events.push(NativeHostInputEvent::CloseRequested);
        }
        std::mem::take(&mut self.app.events)
    }
}

#[derive(Default)]
struct InputApp {
    // Drop `presenter` before `window` so `wl_buffer`/`wl_shm_pool` cleanup
    // flushes while winit's underlying `wl_display` is still alive.
    presenter: Option<WaylandShmPresenter>,
    window: Option<Window>,
    focused: bool,
    events: Vec<NativeHostInputEvent>,
    modifiers: ModifiersState,
}

impl ApplicationHandler for InputApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_name("schorl-native", "schorl-native")
            .with_title("schorl-native [focus to type in Quest 3 | F8: win | F9: zoom | F10: recenter | C-A-t: term]")
            .with_inner_size(LogicalSize::new(720.0, 260.0));
        if let Ok(win) = event_loop.create_window(attrs) {
            win.set_ime_allowed(true);
            self.presenter = WaylandShmPresenter::attach(&win);
            win.request_redraw();
            self.window = Some(win);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        match event {
            WindowEvent::Resized(size) => {
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.present(size.width, size.height, window.scale_factor(), self.focused);
                }
            }
            WindowEvent::RedrawRequested => {
                let sz = window.inner_size();
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.present(sz.width, sz.height, window.scale_factor(), self.focused);
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                let sz = window.inner_size();
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.present(sz.width, sz.height, window.scale_factor(), self.focused);
                }
            }
            WindowEvent::CloseRequested => {
                self.events.push(NativeHostInputEvent::CloseRequested);
                event_loop.exit();
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let sz = window.inner_size();
                if sz.width > 0 && sz.height > 0 {
                    self.events.push(NativeHostInputEvent::Motion {
                        x: (position.x / f64::from(sz.width)).clamp(0.0, 1.0),
                        y: (position.y / f64::from(sz.height)).clamp(0.0, 1.0),
                    });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let btn = match button {
                    MouseButton::Left => Some(PointerButton::Left),
                    MouseButton::Right => Some(PointerButton::Right),
                    MouseButton::Middle => Some(PointerButton::Middle),
                    _ => None,
                };
                if let Some(button) = btn {
                    self.events.push(NativeHostInputEvent::Button {
                        button,
                        state: map_state(state),
                    });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (horizontal, vertical) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (f64::from(x) * 20.0, f64::from(y) * -20.0)
                    }
                    MouseScrollDelta::PixelDelta(point) => (point.x, -point.y),
                };
                self.events.push(NativeHostInputEvent::Scroll {
                    horizontal,
                    vertical,
                });
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(text, cursor) => {
                    if text.is_empty() {
                        self.events.push(NativeHostInputEvent::ImePreedit {
                            text: None,
                            cursor_begin: 0,
                            cursor_end: 0,
                        });
                    } else {
                        let (begin, end) = cursor
                            .map(|(a, b)| (a as i32, b as i32))
                            .unwrap_or((text.len() as i32, text.len() as i32));
                        self.events.push(NativeHostInputEvent::ImePreedit {
                            text: Some(text),
                            cursor_begin: begin,
                            cursor_end: end,
                        });
                    }
                }
                Ime::Commit(text) => {
                    if !text.is_empty() {
                        self.events.push(NativeHostInputEvent::ImeCommit(text));
                    }
                }
                Ime::Enabled | Ime::Disabled => {}
            },
            WindowEvent::KeyboardInput { event, .. } => {
                let Some(scancode) = event.physical_key.to_scancode() else {
                    return;
                };
                let state = map_state(event.state);
                let ctrl_alt = self.modifiers.control_key() && self.modifiers.alt_key();

                // Linux input-event-codes.h:
                // KEY_F8 = 66, KEY_F9 = 67, KEY_F10 = 68, KEY_T = 20, KEY_L = 38, KEY_B = 48
                if scancode == 66 {
                    if state == ButtonState::Pressed && !event.repeat {
                        if self.modifiers.shift_key() {
                            self.events.push(NativeHostInputEvent::FocusPrevWindow);
                        } else {
                            self.events.push(NativeHostInputEvent::FocusNextWindow);
                        }
                    }
                    return;
                }
                if scancode == 67 {
                    if state == ButtonState::Pressed && !event.repeat {
                        self.events.push(NativeHostInputEvent::ToggleZoomFocused);
                    }
                    return;
                }
                if scancode == 68 {
                    if state == ButtonState::Pressed && !event.repeat {
                        self.events.push(NativeHostInputEvent::RecenterWindows);
                    }
                    return;
                }
                if ctrl_alt && matches!(scancode, 20 | 38 | 48) {
                    if state == ButtonState::Pressed && !event.repeat {
                        match scancode {
                            20 => self.events.push(NativeHostInputEvent::SpawnTerminal),
                            38 => self.events.push(NativeHostInputEvent::SpawnLauncher),
                            48 => self.events.push(NativeHostInputEvent::SpawnBrowser),
                            _ => {}
                        }
                    }
                    return;
                }

                self.events.push(NativeHostInputEvent::Key {
                    keycode: Keycode(scancode),
                    state,
                });
            }
            _ => {}
        }
    }
}

const fn map_state(state: ElementState) -> ButtonState {
    match state {
        ElementState::Pressed => ButtonState::Pressed,
        ElementState::Released => ButtonState::Released,
    }
}

/// Minimal Wayland `wl_shm` surface presenter so `winit`'s host input window
/// commits an actual buffer and gets mapped/focusable by Wayland compositors
/// such as Hyprland.
struct WaylandShmPresenter {
    conn: Connection,
    queue: EventQueue<ShmDispatch>,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    active: Option<ShmSlot>,
    last_state: Option<(u32, u32, bool)>,
    seq: u64,
}

struct ShmSlot {
    _file: File,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

struct ShmDispatch;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ShmDispatch {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(ShmDispatch: ignore wl_shm::WlShm);
delegate_noop!(ShmDispatch: ignore wl_shm_pool::WlShmPool);
delegate_noop!(ShmDispatch: ignore wl_buffer::WlBuffer);
delegate_noop!(ShmDispatch: ignore wl_surface::WlSurface);

impl WaylandShmPresenter {
    fn attach(window: &Window) -> Option<Self> {
        let display_ptr = match window.display_handle().ok()?.as_raw() {
            RawDisplayHandle::Wayland(h) => h.display.as_ptr(),
            _ => return None,
        };
        let surface_ptr = match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Wayland(h) => h.surface.as_ptr(),
            _ => return None,
        };
        // SAFETY: `winit::window::Window` keeps the underlying `wl_display` and
        // `wl_surface` alive for at least as long as `InputApp::window` lives
        // (and `presenter` is dropped before or together with `window`).
        let backend = unsafe { Backend::from_foreign_display(display_ptr.cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<ShmDispatch>(&conn).ok()?;
        let qh = queue.handle();
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).ok()?;
        let surface_id =
            unsafe { ObjectId::from_ptr(wl_surface::WlSurface::interface(), surface_ptr.cast()) }
                .ok()?;
        let surface = wl_surface::WlSurface::from_id(&conn, surface_id).ok()?;
        Some(Self {
            conn,
            queue,
            shm,
            surface,
            active: None,
            last_state: None,
            seq: 0,
        })
    }

    fn present(&mut self, raw_w: u32, raw_h: u32, scale_factor: f64, focused: bool) {
        let align = (scale_factor.ceil() as u32).clamp(1, 4);
        let w = (raw_w / align).max(1) * align;
        let h = (raw_h / align).max(1) * align;
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return;
        }
        if self.last_state == Some((w, h, focused)) {
            return;
        }
        let Ok(slot) = self.build_slot(w, h, focused) else {
            return;
        };
        self.surface.attach(Some(&slot.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, w as i32, h as i32);
        self.surface.commit();
        if let Some(old) = self.active.replace(slot) {
            old.buffer.destroy();
            old.pool.destroy();
        }
        let _ = self.conn.flush();
        self.last_state = Some((w, h, focused));
    }

    fn build_slot(&mut self, w: u32, h: u32, focused: bool) -> Result<ShmSlot, std::io::Error> {
        let stride = (w as usize) * 4;
        let byte_len = stride * (h as usize);
        let mut pixels = vec![0u8; byte_len];
        render_input_pad(&mut pixels, w as usize, h as usize, focused);

        self.seq = self.seq.wrapping_add(1);
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        let path = dir.join(format!(
            "schorl-native-input-{}-{}",
            std::process::id(),
            self.seq
        ));
        let mut file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        let _ = std::fs::remove_file(&path);
        file.write_all(&pixels)?;
        file.flush()?;

        let qh = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), byte_len as i32, &qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            stride as i32,
            wl_shm::Format::Xrgb8888,
            &qh,
            (),
        );
        Ok(ShmSlot {
            _file: file,
            pool,
            buffer,
        })
    }
}

impl Drop for WaylandShmPresenter {
    fn drop(&mut self) {
        if let Some(slot) = self.active.take() {
            slot.buffer.destroy();
            slot.pool.destroy();
            let _ = self.conn.flush();
        }
    }
}

/// Paint a clean dark slate input-pad surface (XRGB8888 little-endian: `[B, G, R, 0xFF]`)
/// with an active cyan top bar when focused so the owner can tell at a glance that
/// physical keyboard/IME input is routed into Quest 3.
fn render_input_pad(buf: &mut [u8], w: usize, h: usize, focused: bool) {
    let bg: [u8; 4] = [0x22, 0x16, 0x10, 0xFF];
    let grid: [u8; 4] = [0x2C, 0x1E, 0x17, 0xFF];
    let accent: [u8; 4] = if focused {
        [0xFF, 0xB6, 0x38, 0xFF] // vibrant cyan (#38B6FF)
    } else {
        [0x55, 0x41, 0x33, 0xFF] // muted slate (#334155)
    };
    let border: [u8; 4] = if focused {
        [0xFF, 0xB6, 0x38, 0xFF]
    } else {
        [0x44, 0x30, 0x24, 0xFF]
    };

    for y in 0..h {
        let row_off = y * w * 4;
        let is_top_bar = y < 8;
        let is_y_border = y < 2 || y + 2 >= h;
        let is_y_grid = (y % 48) == 0;
        for x in 0..w {
            let px = if is_top_bar {
                accent
            } else if is_y_border || x < 2 || x + 2 >= w {
                border
            } else if is_y_grid || (x % 48) == 0 {
                grid
            } else {
                bg
            };
            let off = row_off + x * 4;
            buf[off..off + 4].copy_from_slice(&px);
        }
    }
}
