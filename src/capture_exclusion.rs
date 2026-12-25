use gtk::{glib, prelude::*};

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use gdk_wayland::prelude::WaylandSurfaceExtManual;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    protocol::{
        wl_callback::{Event as WlCallbackEvent, WlCallback},
        wl_registry::{Event as WlRegistryEvent, WlRegistry},
    },
};

// Vendored from plasma-wayland-protocols (commit 81f22d75443d225e50d797f3888e2a6a3c308331),
// licensed under LGPL-2.1-or-later (SPDX header preserved in the XML file).
#[allow(
    clippy::all,
    clippy::pedantic,
    dead_code,
    deprecated,
    unused_imports,
    non_camel_case_types,
    non_upper_case_globals
)]
mod plasma_window_protocol {
    use self::__interfaces::*;
    use wayland_client;
    use wayland_client::protocol::{wl_output, wl_surface};

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;

        wayland_scanner::generate_interfaces!("build-aux/protocols/plasma-window-management.xml");
    }

    wayland_scanner::generate_client_code!("build-aux/protocols/plasma-window-management.xml");
}

use plasma_window_protocol::{
    org_kde_plasma_window::{Event as WindowEvent, OrgKdePlasmaWindow},
    org_kde_plasma_window_management::{Event as WmEvent, OrgKdePlasmaWindowManagement},
};

const KWIN_WM_INTERFACE_NAME: &str = "org_kde_plasma_window_management";
// `exclude_from_capture` was introduced in version 20 of the interface.
const KWIN_WM_INTERFACE_VERSION: u32 = 20;
const EXCLUDE_FROM_CAPTURE_FLAG: u32 = 0x20_0000;

const SETUP_TIMEOUT: Duration = Duration::from_millis(400);
const SETUP_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
struct KwinState {
    _registry: Option<WlRegistry>,
    wm: Option<OrgKdePlasmaWindowManagement>,
    windows: Vec<OrgKdePlasmaWindow>,
    matched_window: Option<OrgKdePlasmaWindow>,
    active_window_unmapped: bool,
    initial_sync_done: bool,
}

impl Dispatch<WlRegistry, ()> for KwinState {
    fn event(
        state: &mut Self,
        proxy: &WlRegistry,
        event: WlRegistryEvent,
        _data: &(),
        _conn: &Connection,
        qhandle: &QueueHandle<Self>,
    ) {
        if let WlRegistryEvent::Global {
            name,
            interface,
            version,
        } = event
            && interface == KWIN_WM_INTERFACE_NAME
            && state.wm.is_none()
            && version >= KWIN_WM_INTERFACE_VERSION
        {
            let wm: OrgKdePlasmaWindowManagement =
                proxy.bind(name, KWIN_WM_INTERFACE_VERSION, qhandle, ());
            state.wm = Some(wm);
        }
    }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for KwinState {
    fn event(
        state: &mut Self,
        proxy: &OrgKdePlasmaWindowManagement,
        event: WmEvent,
        _data: &(),
        _conn: &Connection,
        qhandle: &QueueHandle<Self>,
    ) {
        if let WmEvent::WindowWithUuid { uuid, .. } = event {
            let window = proxy.get_window_by_uuid(uuid, qhandle, ());
            state.windows.push(window);
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, ()> for KwinState {
    fn event(
        state: &mut Self,
        proxy: &OrgKdePlasmaWindow,
        event: WindowEvent,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            WindowEvent::PidChanged { pid } => {
                if pid == std::process::id() && state.matched_window.is_none() {
                    state.matched_window = Some(proxy.clone());
                }
            }
            WindowEvent::Unmapped => {
                if let Some(matched) = &state.matched_window
                    && matched.id() == proxy.id()
                {
                    state.active_window_unmapped = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for KwinState {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        event: WlCallbackEvent,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let WlCallbackEvent::Done { .. } = event {
            state.initial_sync_done = true;
        }
    }
}

#[derive(Debug)]
struct KwinQueueData {
    state: KwinState,
    event_queue: EventQueue<KwinState>,
}

/// Keeps `KWin`'s exclude-from-capture flag set on Kooha's window while alive.
///
/// `KWin` renders `PipeWire` screen-cast streams without excluded windows while
/// still drawing them on the physical screen.
#[derive(Debug)]
pub struct KwinExclusion {
    active_window: Option<OrgKdePlasmaWindow>,
    timeout_source: Rc<RefCell<Option<glib::SourceId>>>,
    _queue_data: Rc<RefCell<KwinQueueData>>,
    connection: Connection,
}

impl Drop for KwinExclusion {
    fn drop(&mut self) {
        if let Some(source_id) = self.timeout_source.borrow_mut().take() {
            source_id.remove();
        }

        if let Some(window) = self.active_window.take() {
            window.set_state(EXCLUDE_FROM_CAPTURE_FLAG, 0);
            let _ = self.connection.flush();
            window.destroy();
            let _ = self.connection.flush();
        }
    }
}

impl KwinExclusion {
    /// Enables `KWin` capture exclusion on the window, returning `None` if the
    /// compositor does not expose `org_kde_plasma_window_management` or if the
    /// window cannot be found in time.
    pub async fn enable(window: &impl IsA<gtk::Window>) -> Option<Self> {
        let surface = window.as_ref().surface()?;
        let toplevel = surface.downcast_ref::<gdk_wayland::WaylandToplevel>()?;
        let wl_surface = toplevel.wl_surface()?;
        let backend = wl_surface.backend().upgrade()?;
        let connection = Connection::from_backend(backend);

        // Guest connection on GDK's Wayland display: GDK reads the socket and we
        // only flush outgoing requests and dispatch buffered events via dispatch_pending.
        let mut event_queue = connection.new_event_queue::<KwinState>();
        let mut state = KwinState::default();
        let registry: WlRegistry = connection.display().get_registry(&event_queue.handle(), ());
        state._registry = Some(registry);
        let _sync_callback = connection.display().sync(&event_queue.handle(), ());

        let deadline = Instant::now() + SETUP_TIMEOUT;
        while Instant::now() < deadline {
            let _ = connection.flush();
            let _ = event_queue.dispatch_pending(&mut state);
            if state.matched_window.is_some() {
                break;
            }
            // `wl_display.sync` Done is ordered after the initial wl_registry globals,
            // so a missing compositor interface is detected without waiting for timeout.
            if state.initial_sync_done && state.wm.is_none() {
                tracing::debug!(
                    "Compositor does not advertise org_kde_plasma_window_management; using fallback"
                );
                return None;
            }
            glib::timeout_future(SETUP_POLL_INTERVAL).await;
        }

        let active_window = state.matched_window.take()?;
        active_window.set_state(EXCLUDE_FROM_CAPTURE_FLAG, EXCLUDE_FROM_CAPTURE_FLAG);

        for window in state.windows.drain(..) {
            if window.id() != active_window.id() {
                window.destroy();
            }
        }
        let _ = connection.flush();

        let queue_data = Rc::new(RefCell::new(KwinQueueData { state, event_queue }));
        let timeout_source: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let weak_queue_data = Rc::downgrade(&queue_data);
        let weak_timeout = Rc::downgrade(&timeout_source);
        let timer_connection = connection.clone();

        let source_id = glib::timeout_add_local(MAINTENANCE_INTERVAL, move || {
            let Some(queue_data) = weak_queue_data.upgrade() else {
                if let Some(timeout) = weak_timeout.upgrade() {
                    timeout.borrow_mut().take();
                }
                return glib::ControlFlow::Break;
            };

            {
                let mut queue_data = queue_data.borrow_mut();
                let KwinQueueData { state, event_queue } = &mut *queue_data;
                let _ = event_queue.dispatch_pending(state);
                if state.active_window_unmapped {
                    if let Some(timeout) = weak_timeout.upgrade() {
                        timeout.borrow_mut().take();
                    }
                    return glib::ControlFlow::Break;
                }
            }

            let _ = timer_connection.flush();
            glib::ControlFlow::Continue
        });
        *timeout_source.borrow_mut() = Some(source_id);

        Some(Self {
            active_window: Some(active_window),
            timeout_source,
            _queue_data: queue_data,
            connection,
        })
    }
}
