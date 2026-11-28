//! wlr-layer-shell role for the OSK window (niri, sway, Hyprland, ...).
//!
//! A regular xdg toplevel — even floating — always renders BELOW the
//! compositor's layer-shell surfaces, so shells like Noctalia (bar,
//! launcher, control center: all layer surfaces) covered the keyboard
//! exactly when it was needed to type into them. As an OVERLAY layer
//! surface the OSK sits above all of them, anchored bottom-center by the
//! compositor itself (no window rules / re-anchoring needed), and with
//! keyboard_interactivity = none it can never take keyboard focus.
//!
//! SDL supports this officially (docs/README-wayland.md, "custom Wayland
//! windowing protocols"): the SDL_Window is created with
//! SURFACE_ROLE_CUSTOM, SDL keeps doing rendering, input and HiDPI scaling
//! on the roleless wl_surface, and we give that surface its role here,
//! talking to SDL's own wl_display through a separate event queue.
//!
//! Compositors without layer-shell (GNOME/Mutter) report no
//! zwlr_layer_shell_v1 global; `available()` is then false and the caller
//! keeps the old xdg-toplevel window.

use std::ffi::c_void;
use std::sync::OnceLock;

use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

#[derive(Default)]
struct St {
    configured: bool,
    closed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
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

impl Dispatch<ZwlrLayerShellV1, ()> for St {
    fn event(
        _: &mut Self,
        _: &ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for St {
    fn event(
        st: &mut Self,
        ls: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                // We always ask for an explicit size; the compositor's
                // suggestion (0 = "pick yourself") needs no handling.
                ls.ack_configure(serial);
                st.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => st.closed = true,
            _ => {}
        }
    }
}

fn connection(display: *mut c_void) -> Connection {
    // SAFETY: `display` is SDL's live wl_display (SDL owns and outlives
    // every Layer: the video subsystem is never quit while the OSK runs).
    Connection::from_backend(unsafe { Backend::from_foreign_display(display.cast()) })
}

/// True when the compositor offers zwlr_layer_shell_v1 (probed once).
/// `KEEBS_OSK_LAYER=0` forces the plain toplevel window.
pub fn available(display: *mut c_void) -> bool {
    static AVAIL: OnceLock<bool> = OnceLock::new();
    *AVAIL.get_or_init(|| {
        if std::env::var("KEEBS_OSK_LAYER").is_ok_and(|v| v.trim() == "0") {
            return false;
        }
        if display.is_null() {
            return false;
        }
        let conn = connection(display);
        match registry_queue_init::<St>(&conn) {
            Ok((globals, _q)) => globals
                .contents()
                .with_list(|l| l.iter().any(|g| g.interface == ZwlrLayerShellV1::interface().name)),
            Err(_) => false,
        }
    })
}

pub struct Layer {
    conn: Connection,
    queue: EventQueue<St>,
    st: St,
    surface: ZwlrLayerSurfaceV1,
    wl_surface: WlSurface,
    _shell: ZwlrLayerShellV1,
}

impl Layer {
    /// Give SDL's roleless `surface` the overlay layer role, sized `w`x`h`
    /// logical px, anchored to the bottom edge (centered horizontally) of
    /// the output the compositor picks (niri: the focused one). Blocks
    /// until the first configure is acked, so SDL's first present maps it.
    pub fn new(display: *mut c_void, surface: *mut c_void, w: i32, h: i32) -> Result<Self, String> {
        let conn = connection(display);
        let (globals, mut queue) = registry_queue_init::<St>(&conn).map_err(|e| e.to_string())?;
        let qh = queue.handle();
        let shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ()).map_err(|e| e.to_string())?;
        // SAFETY: SDL's wl_surface, alive until SDL_DestroyWindow (Layer is
        // dropped first, see render.rs Drop for Screen).
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }
            .map_err(|e| format!("{e:?}"))?;
        let wl_surface = WlSurface::from_id(&conn, id).map_err(|e| format!("{e:?}"))?;
        let ls = shell.get_layer_surface(
            &wl_surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "keebs".into(),
            &qh,
            (),
        );
        ls.set_size(w.max(1) as u32, h.max(1) as u32);
        ls.set_anchor(zwlr_layer_surface_v1::Anchor::Bottom);
        ls.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        ls.set_exclusive_zone(0);
        wl_surface.commit();
        let mut st = St::default();
        while !st.configured && !st.closed {
            queue.blocking_dispatch(&mut st).map_err(|e| e.to_string())?;
        }
        if st.closed {
            return Err("layer surface closed before first configure".into());
        }
        Ok(Self {
            conn,
            queue,
            st,
            surface: ls,
            wl_surface,
            _shell: shell,
        })
    }

    /// New logical size; applied with SDL's next present (it commits).
    pub fn set_size(&mut self, w: i32, h: i32) {
        self.surface.set_size(w.max(1) as u32, h.max(1) as u32);
        self.wl_surface.commit();
        let _ = self.conn.flush();
    }

    /// Handle configures/close that SDL's event pump already read off the
    /// socket into our queue. Call once per frame.
    pub fn dispatch(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.st);
        let _ = self.conn.flush();
    }

    /// Compositor dropped the surface (output gone): caller recreates.
    pub fn closed(&self) -> bool {
        self.st.closed
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.surface.destroy();
        let _ = self.conn.flush();
    }
}
