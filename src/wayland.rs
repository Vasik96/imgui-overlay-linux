//! The overlay surface: a full-output `wlr-layer-shell` surface on the overlay layer.
//!
//! Input model: the surface's *input region* covers only the interactive ImGui windows, so
//! the compositor delivers real pointer events there and everything else clicks through.
//! Keyboard focus is "on demand": click an overlay window to type, click an app to leave.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use imgui::{Key, MouseButton};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RepeatInfo},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    delegate_noop,
    globals::GlobalList,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1::{
    self, KdeOutputOrderV1,
};

use crate::monitors::Choice;
use crate::toplevel::Toplevels;

/// A layer surface on one monitor and the objects tied to it.
pub struct Surface {
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    pub layer: LayerSurface,
    /// Position of this surface inside the UI canvas, logical pixels.
    pub origin: (i32, i32),
    /// Logical size from the last configure; (0, 0) until then.
    pub size: (u32, u32),
    /// Output scale (1.0, 1.25, 2.0, ...).
    pub scale: f64,
    /// A frame should be drawn.
    pub redraw: bool,
    /// Waiting for the compositor's frame callback.
    pub frame_pending: bool,
    input_rects: Option<Vec<[i32; 4]>>,
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(f) = self.fractional.take() {
            f.destroy();
        }
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
    }
}

/// A connected monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub label: String,
    pub position: (i32, i32),
    pub size: (i32, i32),
}

struct Repeat {
    raw_code: u32,
    ch: char,
    next: Instant,
}

pub struct Overlay {
    pub conn: Connection,
    pub qh: QueueHandle<Overlay>,
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    on_demand_focus: bool,
    shm: Shm,
    viewporter: Option<WpViewporter>,
    fractional_manager: Option<WpFractionalScaleManagerV1>,

    /// One per covered monitor.
    pub surfaces: Vec<Surface>,
    /// Size of the UI canvas, logical pixels (all surfaces together).
    canvas: (i32, i32),
    /// Where the default window positions start: the leftmost covered monitor.
    pub home: (i32, i32),
    pub choice: Choice,
    /// Monitors and primary the current surfaces were made for.
    layout: (Vec<Monitor>, Option<String>),
    /// KDE's output priority list; the first entry is the primary monitor.
    output_order: Vec<String>,
    incoming_order: Vec<String>,
    /// Surfaces must be recreated (choice or monitors changed, or one was closed).
    pub rebuild: bool,
    pub visible: bool,
    /// The overlay asked for the keyboard since it was last shown.
    took_focus: bool,
    /// Surfaces must be recreated to hand the keyboard back to the previous window.
    pub release_focus: bool,
    pointer_surface: usize,

    pointers: HashMap<wl_seat::WlSeat, ThemedPointer>,
    keyboards: HashMap<wl_seat::WlSeat, wl_keyboard::WlKeyboard>,
    cursor: Option<CursorIcon>,
    held_keys: HashMap<u32, Key>,
    repeat: Option<Repeat>,
    repeat_rate: Option<(Duration, Duration)>, // (delay, interval)

    pub imgui: imgui::Context,
    pub toplevels: Toplevels,
}

impl Overlay {
    pub fn new(
        conn: &Connection,
        globals: &GlobalList,
        qh: &QueueHandle<Self>,
        imgui: imgui::Context,
        choice: Choice,
    ) -> Result<Self> {
        let layer_shell = LayerShell::bind(globals, qh).map_err(|_| {
            anyhow!("this compositor has no wlr-layer-shell (GNOME, for example, does not)")
        })?;
        let on_demand_focus = globals.contents().with_list(|list| {
            list.iter()
                .any(|g| g.interface == "zwlr_layer_shell_v1" && g.version >= 4)
        });
        let viewporter: Option<WpViewporter> = globals.bind(qh, 1..=1, ()).ok();
        // Fractional scaling needs both protocols.
        let fractional_manager = viewporter
            .as_ref()
            .and_then(|_| globals.bind(qh, 1..=1, ()).ok());
        Toplevels::bind(globals, qh);
        // Only KDE has a notion of a primary monitor.
        let _: Result<KdeOutputOrderV1, _> = globals.bind(qh, 1..=1, ());

        Ok(Self {
            conn: conn.clone(),
            qh: qh.clone(),
            registry: RegistryState::new(globals),
            seats: SeatState::new(globals, qh),
            outputs: OutputState::new(globals, qh),
            compositor: CompositorState::bind(globals, qh).context("wl_compositor")?,
            layer_shell,
            on_demand_focus,
            shm: Shm::bind(globals, qh).context("wl_shm")?,
            viewporter,
            fractional_manager,
            surfaces: Vec::new(),
            canvas: (0, 0),
            home: (0, 0),
            choice,
            layout: (Vec::new(), None),
            output_order: Vec::new(),
            incoming_order: Vec::new(),
            rebuild: false,
            visible: true,
            took_focus: false,
            release_focus: false,
            pointer_surface: 0,
            pointers: HashMap::new(),
            keyboards: HashMap::new(),
            cursor: None,
            held_keys: HashMap::new(),
            repeat: None,
            repeat_rate: Some((Duration::from_millis(600), Duration::from_millis(40))),
            imgui,
            toplevels: Toplevels::default(),
        })
    }

    /// Connected monitors, left to right.
    pub fn monitors(&self) -> Vec<Monitor> {
        let mut list: Vec<Monitor> = self
            .outputs
            .outputs()
            .filter_map(|o| {
                let info = self.outputs.info(&o)?;
                let name = info.name.clone()?;
                let size = info.logical_size?;
                Some(Monitor {
                    label: format!("{name}  {} {}x{}", info.model, size.0, size.1),
                    name,
                    position: info.logical_position?,
                    size,
                })
            })
            .collect();
        list.sort_by_key(|m| m.position);
        list
    }

    /// The connected monitor KDE lists first, if the compositor tells.
    pub fn primary(&self) -> Option<String> {
        let monitors = self.monitors();
        self.output_order
            .iter()
            .find(|name| monitors.iter().any(|m| &m.name == *name))
            .cloned()
    }

    /// Have the monitors changed since the surfaces were created?
    pub fn layout_changed(&self) -> bool {
        (self.monitors(), self.primary()) != self.layout
    }

    fn output_named(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.outputs.outputs().find(|o| {
            self.outputs
                .info(o)
                .is_some_and(|i| i.name.as_deref() == Some(name))
        })
    }

    /// (Re)create the layer surfaces for the current choice. Drop their renderers first.
    pub fn create_surfaces(&mut self) {
        self.surfaces.clear();
        self.release_input();
        self.layout = (self.monitors(), self.primary());
        self.rebuild = false;
        self.release_focus = false;
        self.took_focus = false;
        self.canvas = (0, 0);
        self.home = (0, 0);

        match self.choice.clone() {
            Choice::All if !self.layout.0.is_empty() => {
                let (monitors, primary) = self.layout.clone();
                let left = monitors.iter().map(|m| m.position.0).min().unwrap_or(0);
                let top = monitors.iter().map(|m| m.position.1).min().unwrap_or(0);
                for (i, m) in monitors.iter().enumerate() {
                    let origin = (m.position.0 - left, m.position.1 - top);
                    // Default window positions are on the primary monitor.
                    if i == 0 || primary.as_ref() == Some(&m.name) {
                        self.home = origin;
                    }
                    self.canvas.0 = self.canvas.0.max(origin.0 + m.size.0);
                    self.canvas.1 = self.canvas.1.max(origin.1 + m.size.1);
                    let output = self.output_named(&m.name);
                    self.add_surface(output.as_ref(), origin);
                }
            }
            choice => {
                // An unplugged monitor falls back without forgetting the choice.
                let named = match choice {
                    Choice::Output(name) => self.output_named(&name),
                    _ => None,
                };
                let output = named.or_else(|| {
                    self.primary()
                        .and_then(|name| self.output_named(&name))
                });
                self.add_surface(output.as_ref(), (0, 0));
            }
        }
    }

    fn add_surface(&mut self, output: Option<&wl_output::WlOutput>, origin: (i32, i32)) {
        let wl_surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            wl_surface,
            Layer::Overlay,
            Some("imgui-overlay"),
            output,
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1); // cover panels too
        let wl = layer.wl_surface().clone();
        self.surfaces.push(Surface {
            fractional: self
                .fractional_manager
                .as_ref()
                .map(|m| m.get_fractional_scale(&wl, &self.qh, wl.clone())),
            viewport: self
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&wl, &self.qh, ())),
            layer,
            origin,
            size: (0, 0),
            scale: 1.0,
            redraw: false,
            frame_pending: false,
            input_rects: None,
        });
        let index = self.surfaces.len() - 1;
        self.set_input_rects(index, Vec::new()); // click-through until the first frame
        self.apply_interactivity();
        self.surfaces[index].layer.commit();
    }

    /// The size ImGui works in, once every surface is configured.
    pub fn canvas_size(&self, index: usize) -> (u32, u32) {
        if self.canvas == (0, 0) {
            self.surfaces[index].size
        } else {
            (self.canvas.0 as u32, self.canvas.1 as u32)
        }
    }

    /// Buffer size in physical pixels.
    pub fn buffer_size(&self, index: usize) -> (u32, u32) {
        let s = &self.surfaces[index];
        let px = |v: u32| (v as f64 * s.scale).round() as u32;
        (px(s.size.0), px(s.size.1))
    }

    /// Tell the compositor how the buffer maps to logical pixels (before presenting).
    pub fn apply_scale(&self, index: usize) {
        let s = &self.surfaces[index];
        match &s.viewport {
            Some(v) if s.fractional.is_some() => {
                v.set_destination(s.size.0 as i32, s.size.1 as i32)
            }
            _ => s.layer.wl_surface().set_buffer_scale(s.scale as i32),
        }
    }

    /// `rects` are `[x, y, w, h]` in surface pixels. Takes effect with the next commit.
    pub fn set_input_rects(&mut self, index: usize, rects: Vec<[i32; 4]>) {
        let s = &mut self.surfaces[index];
        if s.input_rects.as_ref() == Some(&rects) {
            return;
        }
        match Region::new(&self.compositor) {
            Ok(region) => {
                for r in &rects {
                    region.add(r[0], r[1], r[2], r[3]);
                }
                s.layer
                    .wl_surface()
                    .set_input_region(Some(region.wl_region()));
                s.input_rects = Some(rects);
            }
            Err(e) => eprintln!("warning: cannot create input region: {e}"),
        }
    }

    fn apply_interactivity(&self) {
        // Asking for the keyboard makes KWin activate the overlay, which unfocuses a
        // fullscreen game and brings up the panel. So don't, until something needs typing.
        for s in &self.surfaces {
            s.layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
        }
    }

    /// A text field is active: now the keyboard is needed. Applied by the next commit.
    pub fn take_keyboard(&mut self) {
        if self.took_focus || !self.visible || !self.on_demand_focus {
            return;
        }
        if let Some(s) = self.surfaces.get(self.pointer_surface) {
            s.layer
                .set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
            self.took_focus = true;
        }
    }

    pub fn toggle_menu(&mut self) {
        self.visible = !self.visible;
        // Only closing the focused surface makes the compositor return to the game.
        if !self.visible && self.took_focus {
            self.took_focus = false;
            self.release_focus = true;
        }
        self.apply_interactivity();
        if !self.visible {
            for i in 0..self.surfaces.len() {
                self.set_input_rects(i, Vec::new());
            }
            self.release_input();
        }
        for s in &mut self.surfaces {
            s.redraw = true;
        }
    }

    /// Let go of everything so nothing stays stuck down in ImGui.
    fn release_input(&mut self) {
        let io = self.imgui.io_mut();
        for b in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            io.add_mouse_button_event(b, false);
        }
        io.add_mouse_pos_event([-f32::MAX, -f32::MAX]);
        for (_, key) in self.held_keys.drain() {
            io.add_key_event(key, false);
        }
        self.repeat = None;
    }

    /// Character auto-repeat (the compositor leaves that to the client).
    pub fn repeat_keys(&mut self) {
        let (Some(r), Some((_, interval))) = (&mut self.repeat, self.repeat_rate) else {
            return;
        };
        if Instant::now() >= r.next {
            r.next = Instant::now() + interval;
            self.imgui.io_mut().add_input_character(r.ch);
        }
    }

    /// Show the cursor shape ImGui asks for (text beam, resize arrows, ...).
    pub fn set_cursor(&mut self, cursor: CursorIcon) {
        if self.cursor == Some(cursor) {
            return;
        }
        for pointer in self.pointers.values() {
            if pointer.set_cursor(&self.conn, cursor).is_ok() {
                self.cursor = Some(cursor);
            }
        }
    }

    fn index_of(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces
            .iter()
            .position(|s| s.layer.wl_surface() == surface)
    }

    fn set_scale(&mut self, surface: &wl_surface::WlSurface, scale: f64) {
        if let Some(i) = self.index_of(surface) {
            let s = &mut self.surfaces[i];
            if scale > 0.0 && scale != s.scale {
                s.scale = scale;
                s.redraw = true;
            }
        }
    }
}

// ---- surface --------------------------------------------------------------------------

impl CompositorHandler for Overlay {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.fractional_manager.is_none() {
            self.set_scale(surface, factor as f64);
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(i) = self.index_of(surface) {
            let visible = self.visible;
            let s = &mut self.surfaces[i];
            s.frame_pending = false;
            s.redraw |= visible;
        }
    }
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.rebuild = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = configure.new_size;
        if let Some(i) = self.index_of(layer.wl_surface()).filter(|_| w > 0 && h > 0) {
            self.surfaces[i].size = (w, h);
            self.surfaces[i].redraw = true;
        }
    }
}

impl Dispatch<WpFractionalScaleV1, wl_surface::WlSurface> for Overlay {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &wl_surface::WlSurface,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.set_scale(surface, scale as f64 / 120.0);
        }
    }
}

impl Dispatch<KdeOutputOrderV1, ()> for Overlay {
    fn event(
        state: &mut Self,
        _: &KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            kde_output_order_v1::Event::Output { output_name } => {
                state.incoming_order.push(output_name)
            }
            kde_output_order_v1::Event::Done => {
                state.output_order = std::mem::take(&mut state.incoming_order)
            }
            _ => {}
        }
    }
}

delegate_noop!(Overlay: ignore WpViewporter);
delegate_noop!(Overlay: ignore WpViewport);
delegate_noop!(Overlay: ignore WpFractionalScaleManagerV1);

// ---- seats ----------------------------------------------------------------------------

impl SeatHandler for Overlay {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && !self.keyboards.contains_key(&seat) {
            match self.seats.get_keyboard(qh, &seat, None) {
                Ok(k) => {
                    self.keyboards.insert(seat.clone(), k);
                }
                Err(e) => eprintln!("warning: no keyboard: {e}"),
            }
        }
        if capability == Capability::Pointer && !self.pointers.contains_key(&seat) {
            let cursor_surface = self.compositor.create_surface(qh);
            match self.seats.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                cursor_surface,
                ThemeSpec::System,
            ) {
                Ok(p) => {
                    self.pointers.insert(seat, p);
                }
                Err(e) => eprintln!("warning: no pointer: {e}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboards.remove(&seat) {
                k.release();
                self.release_input();
            }
        }
        if capability == Capability::Pointer {
            self.pointers.remove(&seat);
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for Overlay {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let Some(i) = self.index_of(&event.surface).filter(|_| self.visible) else {
                continue;
            };
            // Surface to canvas coordinates. During a drag they may lie outside the
            // surface, which is what lets a window move onto the next monitor.
            self.pointer_surface = i;
            let origin = self.surfaces[i].origin;
            let pos = [
                event.position.0 as f32 + origin.0 as f32,
                event.position.1 as f32 + origin.1 as f32,
            ];
            let io = self.imgui.io_mut();
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    self.cursor = None; // must be set again after every enter
                    io.add_mouse_pos_event(pos);
                }
                PointerEventKind::Motion { .. } => io.add_mouse_pos_event(pos),
                PointerEventKind::Leave { .. } => {
                    io.add_mouse_pos_event([-f32::MAX, -f32::MAX])
                }
                PointerEventKind::Press { button, .. }
                | PointerEventKind::Release { button, .. } => {
                    let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                    let button = match button {
                        0x110 => MouseButton::Left,
                        0x111 => MouseButton::Right,
                        0x112 => MouseButton::Middle,
                        0x113 | 0x116 => MouseButton::Extra1,
                        0x114 | 0x115 => MouseButton::Extra2,
                        _ => continue,
                    };
                    io.add_mouse_pos_event(pos);
                    io.add_mouse_button_event(button, pressed);
                }
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => {
                    // ImGui counts notches, positive = up / left. A notch is ~15 units.
                    let notches = |discrete: i32, absolute: f64| {
                        if discrete != 0 {
                            -discrete as f32
                        } else {
                            -absolute as f32 / 15.0
                        }
                    };
                    io.add_mouse_wheel_event([
                        notches(horizontal.discrete, horizontal.absolute),
                        notches(vertical.discrete, vertical.absolute),
                    ]);
                }
            }
        }
    }
}

// ---- keyboard -------------------------------------------------------------------------

impl KeyboardHandler for Overlay {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        for (_, key) in self.held_keys.drain() {
            self.imgui.io_mut().add_key_event(key, false);
        }
        self.repeat = None;
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if let Some(key) = imgui_key(event.keysym) {
            self.held_keys.insert(event.raw_code, key);
            self.imgui.io_mut().add_key_event(key, true);
        }
        self.repeat = None;
        for ch in event.utf8.iter().flat_map(|s| s.chars()) {
            if ch.is_control() {
                continue;
            }
            self.imgui.io_mut().add_input_character(ch);
            if let Some((delay, _)) = self.repeat_rate {
                self.repeat = Some(Repeat {
                    raw_code: event.raw_code,
                    ch,
                    next: Instant::now() + delay,
                });
            }
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        // By physical key: the keysym may differ if Shift changed in between.
        if let Some(key) = self.held_keys.remove(&event.raw_code) {
            self.imgui.io_mut().add_key_event(key, false);
        }
        if self
            .repeat
            .as_ref()
            .is_some_and(|r| r.raw_code == event.raw_code)
        {
            self.repeat = None;
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        m: Modifiers,
        _: u32,
    ) {
        let io = self.imgui.io_mut();
        io.add_key_event(Key::ModCtrl, m.ctrl);
        io.add_key_event(Key::ModShift, m.shift);
        io.add_key_event(Key::ModAlt, m.alt);
        io.add_key_event(Key::ModSuper, m.logo);
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        self.repeat_rate = match info {
            RepeatInfo::Repeat { rate, delay } => Some((
                Duration::from_millis(delay as u64),
                Duration::from_secs(1) / rate.get(),
            )),
            RepeatInfo::Disable => None,
        };
    }
}

fn imgui_key(sym: Keysym) -> Option<Key> {
    use Key as K;
    const LETTERS: [Key; 26] = [
        K::A, K::B, K::C, K::D, K::E, K::F, K::G, K::H, K::I, K::J, K::K, K::L, K::M, K::N, K::O,
        K::P, K::Q, K::R, K::S, K::T, K::U, K::V, K::W, K::X, K::Y, K::Z,
    ];
    let raw = sym.raw();
    if let 0x41..=0x5a | 0x61..=0x7a = raw {
        return Some(LETTERS[((raw | 0x20) - 0x61) as usize]);
    }
    Some(match sym {
        Keysym::Tab | Keysym::ISO_Left_Tab => K::Tab,
        Keysym::Left => K::LeftArrow,
        Keysym::Right => K::RightArrow,
        Keysym::Up => K::UpArrow,
        Keysym::Down => K::DownArrow,
        Keysym::Page_Up => K::PageUp,
        Keysym::Page_Down => K::PageDown,
        Keysym::Home => K::Home,
        Keysym::End => K::End,
        Keysym::Insert => K::Insert,
        Keysym::Delete => K::Delete,
        Keysym::BackSpace => K::Backspace,
        Keysym::space => K::Space,
        Keysym::Return => K::Enter,
        Keysym::KP_Enter => K::KeypadEnter,
        Keysym::Escape => K::Escape,
        Keysym::Control_L => K::LeftCtrl,
        Keysym::Control_R => K::RightCtrl,
        Keysym::Shift_L => K::LeftShift,
        Keysym::Shift_R => K::RightShift,
        Keysym::Alt_L => K::LeftAlt,
        Keysym::Alt_R => K::RightAlt,
        Keysym::Super_L => K::LeftSuper,
        Keysym::Super_R => K::RightSuper,
        _ => return None,
    })
}

// ---- boilerplate ----------------------------------------------------------------------

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Overlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(Overlay);
delegate_output!(Overlay);
delegate_shm!(Overlay);
delegate_seat!(Overlay);
delegate_keyboard!(Overlay);
delegate_pointer!(Overlay);
delegate_layer!(Overlay);
delegate_registry!(Overlay);
