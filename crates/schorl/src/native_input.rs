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

use std::time::Duration;

use schorl_input::{ButtonState, Keycode, PointerButton};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::ModifiersState;
use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit::platform::scancode::PhysicalKeyExtScancode;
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
    window: Option<Window>,
    events: Vec<NativeHostInputEvent>,
    modifiers: ModifiersState,
}

impl ApplicationHandler for InputApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("schorl-native [focus to type in Quest 3 | F8: win | F9: zoom | F10: recenter | C-A-t: term]")
            .with_inner_size(LogicalSize::new(720.0, 260.0));
        if let Ok(win) = event_loop.create_window(attrs) {
            win.set_ime_allowed(true);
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
