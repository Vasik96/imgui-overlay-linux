//! Dear ImGui overlay for Wayland, rendered with Vulkan.
//!
//! - transparent `wlr-layer-shell` surface on the overlay layer, covering one output
//! - real pointer and keyboard events from the compositor on the interactive windows,
//!   click-through everywhere else (`wayland.rs`)
//! - runs as root (`elevate.rs`); global hotkeys from `/dev/input`, rebindable in the UI
//! - shows the focused window (`toplevel.rs`)
//! - by default Insert toggles the menu and End quits
//!
//! Env vars:
//!   OVERLAY_SCALE=1.5       extra UI text scale

mod elevate;
mod fonts;
mod hotkeys;
mod monitors;
mod theme;
mod toplevel;
mod vulkan;
mod wayland;

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use imgui::{sys, Condition, Context, MouseCursor, StyleColor, Ui, WindowFlags};
use imgui_rs_vulkan_renderer::{Options, Renderer};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::{
    reexports::{
        calloop::{
            channel::{self, Event as ChannelEvent},
            EventLoop,
        },
        calloop_wayland_source::WaylandSource,
    },
    seat::pointer::CursorIcon,
    shell::WaylandSurface,
};
use wayland_client::{globals::registry_queue_init, Connection, Proxy};

use hotkeys::{Action, Hotkeys, ACTIONS};
use toplevel::FocusInfo;
use monitors::Choice;
use vulkan::Vulkan;
use wayland::{Monitor, Overlay};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// State shared with the UI code.
struct UiState {
    fonts: fonts::Fonts,
    panel_alpha: f32,
    hotkeys: Hotkeys,
    monitors: Vec<Monitor>,
    choice: Choice,
    primary: Option<String>,
    /// Put the windows back at their default positions on the next frame.
    reset_positions: bool,
    quit: bool,
}

/// Vulkan objects for one surface.
struct Gfx {
    vk: Vulkan,
    renderer: Option<Renderer>,
    size: (u32, u32),
    out_of_date: bool,
}

impl Drop for Gfx {
    fn drop(&mut self) {
        unsafe {
            self.vk.wait_idle();
            // The renderer owns Vulkan objects; drop it before the device goes away.
            drop(self.renderer.take());
            self.vk.destroy();
        }
    }
}

struct Painter {
    /// Indexed like `Overlay::surfaces`. Must be cleared before the surfaces are.
    gfx: Vec<Option<Gfx>>,
    ui: UiState,
    text_scale: f32,
    /// Scale the font atlas was built for (the largest of all monitors).
    atlas_scale: f64,
    last_frame: Instant,
    /// Smoothed frame time of the first surface, for the FPS counter.
    frame_time: f32,
    last_first: Instant,
}

/// Rasterize the fonts at physical resolution while the UI keeps working in logical pixels.
fn load_fonts(imgui: &mut Context, scale: f64, text_scale: f32) -> fonts::Fonts {
    imgui.fonts().clear();
    let loaded = fonts::load(imgui, scale as f32);
    imgui.io_mut().font_global_scale = text_scale / scale as f32;
    loaded
}

fn new_renderer(vk: &Vulkan, imgui: &mut Context) -> Result<Renderer> {
    Renderer::with_default_allocator(
        &vk.instance,
        vk.physical_device,
        vk.device.clone(),
        vk.queue,
        vk.command_pool,
        vk.render_pass,
        imgui,
        Some(Options {
            in_flight_frames: 1,
            ..Default::default()
        }),
    )
    .map_err(|e| anyhow!("failed to create imgui renderer: {e:?}"))
}

impl Painter {
    /// Create or update the Vulkan side so it matches surface `index`.
    fn sync(&mut self, app: &mut Overlay, index: usize) -> Result<()> {
        let scale = app.surfaces.iter().map(|s| s.scale).fold(1.0, f64::max);
        if scale != self.atlas_scale {
            // Renderers hold a copy of the font texture: all of them must be rebuilt.
            for gfx in self.gfx.iter_mut().flatten() {
                unsafe { gfx.vk.wait_idle() };
                drop(gfx.renderer.take());
            }
            self.ui.fonts = load_fonts(&mut app.imgui, scale, self.text_scale);
            self.atlas_scale = scale;
        }

        let size = app.buffer_size(index);
        self.gfx.resize_with(app.surfaces.len(), || None);
        let slot = &mut self.gfx[index];
        if slot.is_none() {
            let mut display = WaylandDisplayHandle::empty();
            display.display = app.conn.backend().display_ptr().cast();
            let mut window = WaylandWindowHandle::empty();
            window.surface = app.surfaces[index].layer.wl_surface().id().as_ptr().cast();
            let vk = unsafe {
                Vulkan::new(
                    RawDisplayHandle::Wayland(display),
                    RawWindowHandle::Wayland(window),
                    size,
                )?
            };
            *slot = Some(Gfx {
                vk,
                renderer: None,
                size,
                out_of_date: false,
            });
        }
        let gfx = slot.as_mut().context("no Vulkan")?;
        if gfx.size != size || gfx.out_of_date {
            unsafe { gfx.vk.recreate_swapchain(size)? };
            gfx.size = size;
            gfx.out_of_date = false;
        }
        if gfx.renderer.is_none() {
            gfx.renderer = Some(new_renderer(&gfx.vk, &mut app.imgui)?);
        }
        Ok(())
    }

    /// Build one UI frame and render the part of it that surface `index` shows.
    fn draw(&mut self, app: &mut Overlay, index: usize) -> Result<()> {
        app.surfaces[index].redraw = false;
        self.sync(app, index)?;
        app.apply_scale(index);
        app.repeat_keys();

        let (width, height) = app.canvas_size(index);
        let buffer = app.buffer_size(index);
        let (surface_size, origin) = {
            let s = &app.surfaces[index];
            (s.size, s.origin)
        };
        let fb_scale = [
            buffer.0 as f32 / surface_size.0 as f32,
            buffer.1 as f32 / surface_size.1 as f32,
        ];
        let visible = app.visible;
        let now = Instant::now();
        let io = app.imgui.io_mut();
        io.update_delta_time((now - self.last_frame).max(Duration::from_micros(100)));
        io.display_size = [width as f32, height as f32];
        io.display_framebuffer_scale = fb_scale;
        self.last_frame = now;
        if index == 0 {
            let dt = (now - self.last_first).as_secs_f32().min(1.0);
            self.frame_time += (dt - self.frame_time) * 0.05;
            self.last_first = now;
        }
        let fps = 1.0 / self.frame_time.max(0.0001);
        self.ui.monitors = app.monitors();
        self.ui.primary = app.primary();

        // Ask to be told when to draw the next frame. Committed by the present below.
        let surface = &mut app.surfaces[index];
        if visible && !surface.frame_pending {
            let wl = surface.layer.wl_surface();
            wl.frame(&app.qh, wl.clone());
            surface.frame_pending = true;
        }

        let gfx = self.gfx[index].as_mut().context("no Vulkan")?;
        let renderer = gfx.renderer.as_mut().context("no renderer")?;
        let ui_state = &mut self.ui;
        let mut drawn = false;
        let out_of_date = unsafe {
            gfx.vk.render(|cmd| {
                drawn = true;
                let focus = app.toplevels.focused.clone();
                let home = app.home;
                let mut rects = Vec::new();
                let mut cursor = None;
                let ui = app.imgui.new_frame();
                if visible {
                    build_ui(ui, ui_state, focus.as_ref(), fps, home, &mut rects);
                    // Take the mouse on the whole screen while open: that is what makes a
                    // game that captured the pointer let go of it, without losing focus.
                    rects = vec![[0, 0, surface_size.0 as i32, surface_size.1 as i32]];
                    cursor = ui.mouse_cursor();
                }
                app.imgui.render();
                let view = view_of_draw_data(origin, surface_size, fb_scale);
                renderer
                    .cmd_draw(cmd, view)
                    .map_err(|e| anyhow!("imgui draw failed: {e:?}"))?;
                // Both are applied by the commit that presenting does.
                app.set_input_rects(index, rects);
                app.set_cursor(cursor_icon(cursor));
                if app.imgui.io().want_text_input {
                    app.take_keyboard();
                }
                Ok(())
            })?
        };
        gfx.out_of_date = out_of_date;
        if !drawn {
            // Nothing was committed: try again with a fresh swapchain.
            app.surfaces[index].frame_pending = false;
            app.surfaces[index].redraw = true;
        }
        Ok(())
    }
}

/// Move the finished frame so that canvas position `origin` is at the surface's top left.
/// The renderer ignores `DisplayPos` in its projection, so the vertices are shifted instead.
///
/// # Safety
/// Call only between `render()` and the next `new_frame()`.
unsafe fn view_of_draw_data<'a>(
    origin: (i32, i32),
    size: (u32, u32),
    fb_scale: [f32; 2],
) -> &'a imgui::DrawData {
    let data = sys::igGetDrawData();
    (*data).DisplaySize = sys::ImVec2 {
        x: size.0 as f32,
        y: size.1 as f32,
    };
    (*data).FramebufferScale = sys::ImVec2 {
        x: fb_scale[0],
        y: fb_scale[1],
    };
    let (dx, dy) = (origin.0 as f32, origin.1 as f32);
    if (dx, dy) != (0.0, 0.0) {
        for i in 0..(*data).CmdListsCount as usize {
            let list = *(*data).CmdLists.add(i);
            for v in 0..(*list).VtxBuffer.Size as usize {
                let vertex = &mut *(*list).VtxBuffer.Data.add(v);
                vertex.pos.x -= dx;
                vertex.pos.y -= dy;
            }
            for c in 0..(*list).CmdBuffer.Size as usize {
                let command = &mut *(*list).CmdBuffer.Data.add(c);
                command.ClipRect.x -= dx;
                command.ClipRect.y -= dy;
                command.ClipRect.z -= dx;
                command.ClipRect.w -= dy;
            }
        }
    }
    &*(data as *const imgui::DrawData)
}

fn cursor_icon(cursor: Option<MouseCursor>) -> CursorIcon {
    match cursor {
        Some(MouseCursor::TextInput) => CursorIcon::Text,
        Some(MouseCursor::ResizeAll) => CursorIcon::AllScroll,
        Some(MouseCursor::ResizeNS) => CursorIcon::NsResize,
        Some(MouseCursor::ResizeEW) => CursorIcon::EwResize,
        Some(MouseCursor::ResizeNESW) => CursorIcon::NeswResize,
        Some(MouseCursor::ResizeNWSE) => CursorIcon::NwseResize,
        Some(MouseCursor::Hand) => CursorIcon::Pointer,
        Some(MouseCursor::NotAllowed) => CursorIcon::NotAllowed,
        _ => CursorIcon::Default,
    }
}

/// Window helper: like `ui.window(name).build(body)` with raw flags (needed for NO_INPUTS).
fn overlay_window(name: &str, pos: [f32; 2], bg_alpha: f32, flags: WindowFlags, body: impl FnOnce()) {
    let name = CString::new(name).expect("window name must not contain NUL");
    unsafe {
        sys::igSetNextWindowPos(
            sys::ImVec2 { x: pos[0], y: pos[1] },
            Condition::Always as sys::ImGuiCond,
            sys::ImVec2 { x: 0.0, y: 0.0 },
        );
        sys::igSetNextWindowBgAlpha(bg_alpha);
        if sys::igBegin(
            name.as_ptr(),
            std::ptr::null_mut(),
            flags.bits() as sys::ImGuiWindowFlags,
        ) {
            body();
        }
        sys::igEnd();
    }
}

/// Position and size of the window being built, rounded outwards.
fn current_window_rect() -> [i32; 4] {
    let mut pos = sys::ImVec2 { x: 0.0, y: 0.0 };
    let mut size = sys::ImVec2 { x: 0.0, y: 0.0 };
    unsafe {
        sys::igGetWindowPos(&mut pos);
        sys::igGetWindowSize(&mut size);
    }
    let (x, y) = (pos.x.floor(), pos.y.floor());
    [
        x as i32,
        y as i32,
        (pos.x + size.x - x).ceil() as i32,
        (pos.y + size.y - y).ceil() as i32,
    ]
}

/// `rects` collects the areas that must receive pointer input.
fn build_ui(
    ui: &Ui,
    state: &mut UiState,
    focus: Option<&FocusInfo>,
    fps: f32,
    home: (i32, i32),
    rects: &mut Vec<[i32; 4]>,
) {
    // --- Info panel: display only, clicks go through it ------------------------------------
    overlay_window(
        "##overlay",
        [home.0 as f32 + 20.0, home.1 as f32 + 20.0],
        state.panel_alpha,
        WindowFlags::NO_INPUTS
            | WindowFlags::NO_TITLE_BAR
            | WindowFlags::NO_RESIZE
            | WindowFlags::NO_MOVE
            | WindowFlags::NO_COLLAPSE
            | WindowFlags::ALWAYS_AUTO_RESIZE
            | WindowFlags::NO_SAVED_SETTINGS
            | WindowFlags::NO_FOCUS_ON_APPEARING,
        || {
            {
                let _bold = ui.push_font(state.fonts.bold);
                ui.text_colored(theme::ACCENT, "ImGui Overlay (Vulkan, Wayland)");
            }
            ui.text_disabled(format!("{fps:.0} FPS"));
            ui.separator();

            match focus {
                Some(f) => {
                    {
                        let _bold = ui.push_font(state.fonts.bold);
                        ui.text_colored(theme::ACCENT_BRIGHT, "Focused window");
                    }
                    let _mono = ui.push_font(state.fonts.mono);
                    ui.text(format!("Title:    {}", truncate(&f.title, 80)));
                    ui.text(format!("App ID:   {}", f.app_id));
                    match (f.pid, f.process.as_deref()) {
                        (Some(pid), Some(name)) => ui.text(format!("Process:  {name} ({pid})")),
                        (Some(pid), None) => ui.text(format!("PID:      {pid}")),
                        _ => {}
                    }
                    if let Some((x, y, w, h)) = f.geometry {
                        ui.text(format!("Geometry: {w}x{h} @ {x},{y}"));
                    }
                }
                None => ui.text("No focused window"),
            }
            ui.separator();
            ui.text_disabled(format!(
                "{}: hide menu    {}: quit",
                state.hotkeys.binding(0).name(),
                state.hotkeys.binding(1).name()
            ));
        },
    );

    // --- Example interactive window: draggable and collapsible ------------------------------
    // Raw begin/end so the rect is also known while the window is collapsed to its title bar.
    unsafe {
        sys::igSetNextWindowPos(
            sys::ImVec2 {
                x: home.0 as f32 + 20.0,
                y: home.1 as f32 + 280.0,
            },
            if std::mem::take(&mut state.reset_positions) {
                Condition::Always
            } else {
                Condition::FirstUseEver
            } as sys::ImGuiCond,
            sys::ImVec2 { x: 0.0, y: 0.0 },
        );
        sys::igSetNextWindowBgAlpha(0.90);
    }
    let flags = WindowFlags::ALWAYS_AUTO_RESIZE
        | WindowFlags::NO_SAVED_SETTINGS
        | WindowFlags::NO_FOCUS_ON_APPEARING;
    let open = unsafe {
        sys::igBegin(
            b"Controls\0".as_ptr().cast(),
            std::ptr::null_mut(),
            flags.bits() as sys::ImGuiWindowFlags,
        )
    };
    if open {
        ui.slider("Panel opacity", 0.1, 1.0, &mut state.panel_alpha);
        ui.separator();
        ui.text("Hotkeys");
        let capturing = state.hotkeys.capturing();
        for (index, (_, id, label)) in ACTIONS.iter().enumerate() {
            let key = if capturing == Some(index) {
                "Press a key (Esc cancels)".to_string()
            } else {
                state.hotkeys.binding(index).name()
            };
            ui.align_text_to_frame_padding();
            ui.text(label);
            ui.same_line_with_pos(100.0);
            if ui.button(format!("{key}##{id}")) {
                state.hotkeys.capture(Some(index));
            }
        }
        if ui.button("Reset hotkeys") {
            state.hotkeys.reset();
        }
        ui.separator();
        ui.text("Monitor");
        let automatic = match &state.primary {
            Some(name) => format!("Primary ({name})"),
            None => "Automatic".to_string(),
        };
        let mut options = vec![(Choice::Auto, automatic)];
        for m in &state.monitors {
            options.push((Choice::Output(m.name.clone()), m.label.clone()));
        }
        options.push((Choice::All, "All monitors".to_string()));
        // Something is always selected: an unplugged saved monitor shows as the fallback.
        let shown = match &state.choice {
            Choice::Output(name) if !state.monitors.iter().any(|m| &m.name == name) => Choice::Auto,
            other => other.clone(),
        };
        for (choice, label) in options {
            if ui.radio_button_bool(&label, shown == choice) {
                state.choice = choice;
            }
        }
        ui.separator();
        // red "danger" button, like the delete buttons in the reference theme
        let _b = ui.push_style_color(StyleColor::Button, [0.45, 0.14, 0.14, 1.0]);
        let _bh = ui.push_style_color(StyleColor::ButtonHovered, [0.60, 0.20, 0.20, 1.0]);
        let _ba = ui.push_style_color(StyleColor::ButtonActive, [0.72, 0.26, 0.26, 1.0]);
        if ui.button("Quit overlay") {
            state.quit = true;
        }
    }
    rects.push(current_window_rect());
    unsafe { sys::igEnd() };
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn run() -> Result<()> {
    let mut event_loop: EventLoop<Overlay> = EventLoop::try_new()?;

    let uid = elevate::user_id();
    let _lock = hotkeys::single_instance(uid)?;
    let (tx, rx) = channel::channel();
    let hotkeys = hotkeys::setup(uid, tx)?;

    let conn = Connection::connect_to_env()
        .context("cannot connect to Wayland (is WAYLAND_DISPLAY set?)")?;
    let (globals, queue) = registry_queue_init::<Overlay>(&conn)?;
    let qh = queue.handle();

    let mut imgui = Context::create();
    imgui.set_ini_filename(None);
    imgui.set_log_filename(None);
    theme::apply_forest_green(imgui.style_mut());
    let text_scale = std::env::var("OVERLAY_SCALE")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(1.0);
    let fonts = load_fonts(&mut imgui, 1.0, text_scale);

    let choice = monitors::load(uid);
    let mut app = Overlay::new(&conn, &globals, &qh, imgui, choice.clone())?;
    let handle = event_loop.handle();
    WaylandSource::new(conn.clone(), queue)
        .insert(handle.clone())
        .map_err(|e| anyhow!("event loop: {e}"))?;
    handle
        .insert_source(rx, |event, _, app: &mut Overlay| match event {
            ChannelEvent::Msg(Action::ToggleMenu) => app.toggle_menu(),
            ChannelEvent::Msg(Action::Quit) => STOP.store(true, Ordering::Relaxed),
            ChannelEvent::Closed => {}
        })
        .map_err(|e| anyhow!("event loop: {e}"))?;

    // Learn about outputs before picking one.
    event_loop.dispatch(Duration::from_millis(100), &mut app)?;
    app.create_surfaces();

    let mut painter = Painter {
        gfx: Vec::new(),
        ui: UiState {
            fonts,
            panel_alpha: 0.88,
            hotkeys: hotkeys.clone(),
            monitors: Vec::new(),
            choice,
            primary: None,
            reset_positions: false,
            quit: false,
        },
        text_scale,
        atlas_scale: 1.0,
        last_frame: Instant::now(),
        frame_time: 1.0 / 60.0,
        last_first: Instant::now(),
    };

    let result = loop {
        // The timeout only bounds how late a SIGINT/SIGTERM is noticed.
        if let Err(e) = event_loop.dispatch(Duration::from_millis(200), &mut app) {
            break Err(e.into());
        }
        if STOP.load(Ordering::Relaxed) || painter.ui.quit {
            break Ok(());
        }
        if painter.ui.choice != app.choice {
            app.choice = painter.ui.choice.clone();
            monitors::save(uid, &app.choice);
            app.rebuild = true;
        }
        let moved = app.rebuild || app.layout_changed();
        if moved || app.release_focus {
            painter.gfx.clear(); // before the surfaces they draw to
            app.surfaces.clear();
            // Don't spin if the compositor keeps closing them.
            std::thread::sleep(Duration::from_millis(200));
            app.create_surfaces();
            painter.ui.reset_positions = moved;
            continue;
        }
        if !app.visible {
            painter.ui.hotkeys.capture(None);
        }
        // A canvas over several monitors is only complete once all are configured.
        if app.surfaces.iter().any(|s| s.size.0 == 0) {
            continue;
        }
        let mut failed = None;
        for i in 0..app.surfaces.len() {
            let s = &app.surfaces[i];
            // While hidden, draw once (to clear the screen) without waiting for a callback.
            if s.redraw && (!s.frame_pending || !app.visible) {
                if let Err(e) = painter.draw(&mut app, i) {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            break Err(e);
        }
    };

    // Vulkan must go before the surfaces it draws to.
    painter.gfx.clear();
    app.surfaces.clear();
    result
}

fn main() -> Result<()> {
    elevate::import_env();
    // No terminal (double-clicked)? Keep messages in /tmp/imgui-overlay-<uid>.log.
    elevate::redirect_output_if_no_tty();
    elevate::ensure_root()?; // replaces the process when not root
    let handler: extern "C" fn(libc::c_int) = on_signal;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
    run()
}
