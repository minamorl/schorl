//! Direct `zwp_text_input_manager_v3` bridge for forwarding host IME
//! (preedit & commit strings, e.g. Japanese `ibus` via `winit`) straight into
//! focused Wayland clients (`foot`, browsers, editors) without needing a
//! separate nested input-method daemon.

use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::{
    zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use smithay::reexports::wayland_server::backend::{ClientId, GlobalId};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::state::SchorlCompositor;

#[derive(Debug)]
struct TextInputClient {
    resource: ZwpTextInputV3,
    serial: u32,
    pending_enable: Option<bool>,
    enabled: bool,
}

/// Compositor-owned `zwp_text_input_v3` bridge state.
#[derive(Debug)]
pub struct TextInputBridge {
    _global: GlobalId,
    clients: Vec<TextInputClient>,
    focused_surface: Option<WlSurface>,
}

impl TextInputBridge {
    /// Advertise `zwp_text_input_manager_v3` (version 1) on `display`.
    pub fn new(display: &DisplayHandle) -> Self {
        let global = display.create_global::<SchorlCompositor, ZwpTextInputManagerV3, _>(1, ());
        Self {
            _global: global,
            clients: Vec::new(),
            focused_surface: None,
        }
    }

    /// Synchronize text-input focus with the seat's keyboard focus.
    pub fn set_focus(&mut self, next: Option<WlSurface>) {
        if self.focused_surface.as_ref().map(Resource::id) == next.as_ref().map(Resource::id) {
            return;
        }
        if let Some(prev) = self.focused_surface.take()
            && prev.is_alive()
        {
            for ti in &mut self.clients {
                if ti.resource.id().same_client_as(&prev.id()) {
                    ti.enabled = false;
                    ti.resource.leave(&prev);
                }
            }
        }
        if let Some(surface) = next
            && surface.is_alive()
        {
            for ti in &self.clients {
                if ti.resource.id().same_client_as(&surface.id()) {
                    ti.resource.enter(&surface);
                }
            }
            self.focused_surface = Some(surface);
        }
    }

    /// Deliver an IME preedit string (or clear preedit when `text` is `None`)
    /// to the focused client's enabled text-input object.
    pub fn send_preedit(&self, text: Option<&str>, cursor_begin: i32, cursor_end: i32) {
        let Some(surface) = self.focused_surface.as_ref().filter(|s| s.is_alive()) else {
            return;
        };
        for ti in &self.clients {
            if ti.enabled && ti.resource.id().same_client_as(&surface.id()) {
                ti.resource
                    .preedit_string(text.map(str::to_owned), cursor_begin, cursor_end);
                ti.resource.done(ti.serial);
            }
        }
    }

    /// Deliver a committed UTF-8 string (e.g. converted Japanese kanji/kana)
    /// to the focused client's enabled text-input object.
    pub fn send_commit(&self, text: &str) {
        let Some(surface) = self.focused_surface.as_ref().filter(|s| s.is_alive()) else {
            return;
        };
        for ti in &self.clients {
            if ti.enabled && ti.resource.id().same_client_as(&surface.id()) {
                ti.resource.preedit_string(None, 0, 0);
                ti.resource.commit_string(Some(text.to_owned()));
                ti.resource.done(ti.serial);
            }
        }
    }

    /// Returns whether the currently focused client has an active enabled text input.
    pub fn is_active_for_focus(&self) -> bool {
        let Some(surface) = self.focused_surface.as_ref().filter(|s| s.is_alive()) else {
            return false;
        };
        self.clients
            .iter()
            .any(|ti| ti.enabled && ti.resource.id().same_client_as(&surface.id()))
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for SchorlCompositor {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<ZwpTextInputManagerV3>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for SchorlCompositor {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwp_text_input_manager_v3::Request::GetTextInput { id, seat: _ } => {
                let instance = data_init.init(id, ());
                if let Some(surface) = state
                    .text_input
                    .focused_surface
                    .as_ref()
                    .filter(|s| s.is_alive())
                    && instance.id().same_client_as(&surface.id())
                {
                    instance.enter(surface);
                }
                state.text_input.clients.push(TextInputClient {
                    resource: instance,
                    serial: 0,
                    pending_enable: None,
                    enabled: false,
                });
            }
            zwp_text_input_manager_v3::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for SchorlCompositor {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(entry) = state
            .text_input
            .clients
            .iter_mut()
            .find(|ti| ti.resource == *resource)
        else {
            return;
        };
        match request {
            zwp_text_input_v3::Request::Enable => {
                entry.pending_enable = Some(true);
            }
            zwp_text_input_v3::Request::Disable => {
                entry.pending_enable = Some(false);
            }
            zwp_text_input_v3::Request::Commit => {
                entry.serial = entry.serial.wrapping_add(1);
                if let Some(en) = entry.pending_enable.take() {
                    entry.enabled = en;
                }
            }
            zwp_text_input_v3::Request::Destroy => {
                let id = resource.id();
                state
                    .text_input
                    .clients
                    .retain(|ti| ti.resource.id() != id);
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &ZwpTextInputV3,
        _data: &(),
    ) {
        let id = resource.id();
        state
            .text_input
            .clients
            .retain(|ti| ti.resource.id() != id);
    }
}
