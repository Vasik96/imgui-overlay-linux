//! Focused-window information.
//!  * KWin: `org_kde_plasma_window_management` (title, app id, pid, geometry)
//!  * wlroots compositors: `zwlr_foreign_toplevel_manager_v1` (title, app id)

use std::collections::HashMap;

use wayland_client::{
    backend::ObjectId, event_created_child, globals::GlobalList, Connection, Dispatch, Proxy,
    QueueHandle,
};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window::{self, OrgKdePlasmaWindow},
    org_kde_plasma_window_management::{self, OrgKdePlasmaWindowManagement},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::wayland::Overlay;

#[derive(Debug, Clone, Default)]
pub struct FocusInfo {
    pub title: String,
    pub app_id: String,
    pub pid: Option<u32>,
    pub process: Option<String>,
    /// x, y, width, height in compositor (logical) coordinates.
    pub geometry: Option<(i32, i32, u32, u32)>,
}

#[derive(Default)]
pub struct Toplevels {
    windows: HashMap<ObjectId, (FocusInfo, bool)>,
    /// Last active window. Kept while the overlay itself has the keyboard.
    pub focused: Option<FocusInfo>,
}

impl Toplevels {
    pub fn bind(globals: &GlobalList, qh: &QueueHandle<Overlay>) {
        if globals
            .bind::<OrgKdePlasmaWindowManagement, _, _>(qh, 13..=18, ())
            .is_err()
            && globals
                .bind::<ZwlrForeignToplevelManagerV1, _, _>(qh, 1..=3, ())
                .is_err()
        {
            eprintln!("note: compositor offers no window list; focused window is not shown");
        }
    }

    fn update(&mut self, id: ObjectId, change: impl FnOnce(&mut FocusInfo, &mut bool)) {
        let (info, active) = self.windows.entry(id.clone()).or_default();
        let was_active = *active;
        change(info, active);
        if *active {
            self.focused = Some(info.clone());
        } else if was_active {
            self.focused = None;
        }
    }

    fn remove(&mut self, id: &ObjectId) {
        if let Some((_, true)) = self.windows.remove(id) {
            self.focused = None;
        }
    }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for Overlay {
    fn event(
        _: &mut Self,
        manager: &OrgKdePlasmaWindowManagement,
        event: org_kde_plasma_window_management::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event {
            manager.get_window_by_uuid(uuid, qh, ());
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, ()> for Overlay {
    fn event(
        state: &mut Self,
        window: &OrgKdePlasmaWindow,
        event: org_kde_plasma_window::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use org_kde_plasma_window::Event;
        let id = window.id();
        let list = &mut state.toplevels;
        match event {
            Event::TitleChanged { title } => list.update(id, |w, _| w.title = title),
            Event::AppIdChanged { app_id } => list.update(id, |w, _| w.app_id = app_id),
            Event::PidChanged { pid } => list.update(id, |w, _| {
                w.pid = (pid != 0).then_some(pid);
                w.process = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .ok()
                    .map(|s| s.trim().to_string());
            }),
            Event::Geometry {
                x,
                y,
                width,
                height,
            } => list.update(id, |w, _| w.geometry = Some((x, y, width, height))),
            // bit 0 = active
            Event::StateChanged { flags } => list.update(id, |_, active| *active = flags & 1 != 0),
            Event::Unmapped => {
                list.remove(&id);
                window.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Overlay {
    fn event(
        _: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        _: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Overlay, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Overlay {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let id = handle.id();
        let list = &mut state.toplevels;
        match event {
            Event::Title { title } => list.update(id, |w, _| w.title = title),
            Event::AppId { app_id } => list.update(id, |w, _| w.app_id = app_id),
            Event::State { state } => {
                let activated = state
                    .chunks_exact(4)
                    .any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == 2);
                list.update(id, |_, active| *active = activated);
            }
            Event::Closed => {
                list.remove(&id);
                handle.destroy();
            }
            _ => {}
        }
    }
}
