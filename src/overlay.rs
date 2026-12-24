//! The laptop's side of the film: a click-through layer-shell surface over the whole crossing monitor (the shockwave
//! crosses it), drawn only while the film moves (a frame callback per frame then, nothing at rest).
//! On Niri, it also hides the cursor (by accepting pointer input on the overlay and setting an empty cursor) and
//! warps it back on return via `zwlr_virtual_pointer_v1`.

use std::time::Instant;

use anyhow::{Context, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry, delegate_seat,
    delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::calloop::{EventLoop, channel},
    reexports::calloop_wayland_source::WaylandSource,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::compositor::Edge;
use crate::membrane::Membrane;

pub enum Msg {
    /// pressure `p` at `y` along the edge (output-local); p = 0 lets go
    Push { y: f32, p: f32, blocked: bool },
    /// the cursor broke through here, to the phone
    Burst { y: f32 },
    /// the cursor came back through here
    Arrive { y: f32 },
    /// the phone moved: draw along this edge of this output from now on
    Retarget { edge: Edge, output: String },
    /// capture pointer on the overlay and set a blank cursor (Niri)
    HideCursor(bool),
    /// warp cursor to global `(x, y)` within global bounding box `[bx, by, bw, bh]` (Niri)
    WarpCursor { x: f64, y: f64, bounds: [f64; 4] },
}

pub type Sender = channel::Sender<Msg>;

/// Starts the overlay on its own thread, on the output named `output` (any output if it isn't found).
pub fn spawn(edge: Edge, output: String) -> Sender {
    let (tx, rx) = channel::channel();
    std::thread::spawn(move || {
        if let Err(e) = run(edge, output, rx) {
            eprintln!("overlay: {e:#} (crossing still works, without the effect)");
        }
    });
    tx
}

fn run(edge: Edge, output_name: String, rx: channel::Channel<Msg>) -> Result<()> {
    let conn = Connection::connect_to_env().context("no Wayland display")?;
    let (globals, mut queue) = registry_queue_init::<Overlay>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("layer shell")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
    let vpm = globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(&qh, 1..=2, ()).ok();
    let mut state = Overlay {
        conn: conn.clone(),
        compositor,
        layer_shell,
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        shm,
        pool: None,
        layer: None,
        seat: None,
        pointer: None,
        vpm,
        vpointer: None,
        cursor_hidden: false,
        width: 0,
        height: 0,
        edge,
        film: Membrane::default(),
        animating: false,
        last: Instant::now(),
        start: Instant::now(),
    };
    queue.roundtrip(&mut state)?; // output names & seat capabilities
    state.place(&qh, &output_name);
    state.pool = Some(SlotPool::new(1920 * 1080 * 4, &state.shm)?);

    let mut event_loop: EventLoop<Overlay> = EventLoop::try_new()?;
    WaylandSource::new(conn, queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let handle = qh.clone();
    event_loop
        .handle()
        .insert_source(rx, move |event, _, state: &mut Overlay| {
            if let channel::Event::Msg(msg) = event {
                match msg {
                    Msg::Push { y, p, blocked } => state.film.push(y, p, blocked),
                    Msg::Burst { y } => state.film.burst(y),
                    Msg::Arrive { y } => state.film.arrive(y),
                    Msg::Retarget { edge, output } => {
                        state.edge = edge;
                        state.film = Membrane::default();
                        state.place(&handle, &output);
                        return;
                    }
                    Msg::HideCursor(hidden) => {
                        state.set_cursor_hidden(&handle, hidden);
                        return;
                    }
                    Msg::WarpCursor { x, y, bounds } => {
                        state.warp_cursor(&handle, x, y, bounds);
                        return;
                    }
                }
                state.wake(&handle);
            }
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    loop {
        event_loop.dispatch(None, &mut state)?;
    }
}

struct Overlay {
    conn: Connection,
    compositor: CompositorState,
    layer_shell: LayerShell,
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    shm: Shm,
    pool: Option<SlotPool>,
    layer: Option<LayerSurface>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    vpm: Option<ZwlrVirtualPointerManagerV1>,
    vpointer: Option<ZwlrVirtualPointerV1>,
    cursor_hidden: bool,
    width: u32,
    height: u32,
    edge: Edge,
    film: Membrane,
    animating: bool,
    last: Instant,
    start: Instant,
}

impl Overlay {
    /// (Re)creates the surface over the whole of the output named `output_name` (any output if it isn't found).
    fn place(&mut self, qh: &QueueHandle<Self>, output_name: &str) {
        self.layer = None; // dropping it destroys the old surface
        self.width = 0;
        self.height = 0;
        self.animating = false;
        let output = self
            .outputs
            .outputs()
            .find(|o| self.outputs.info(o).and_then(|i| i.name).as_deref() == Some(output_name));
        let surface = self.compositor.create_surface(qh);
        let layer = self
            .layer_shell
            .create_layer_surface(qh, surface, Layer::Overlay, Some("gecis"), output.as_ref());
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1); // over bars too
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        if !self.cursor_hidden
            && let Ok(nothing) = Region::new(&self.compositor)
        {
            layer.wl_surface().set_input_region(Some(nothing.wl_region())); // clicks go through
        }
        layer.commit();
        self.layer = Some(layer);
    }

    fn virtual_pointer(&mut self, qh: &QueueHandle<Self>) -> Option<&ZwlrVirtualPointerV1> {
        if self.vpointer.is_none()
            && let (Some(vpm), Some(seat)) = (&self.vpm, &self.seat)
        {
            self.vpointer = Some(vpm.create_virtual_pointer(Some(seat), qh, ()));
        }
        self.vpointer.as_ref()
    }

    fn set_cursor_hidden(&mut self, qh: &QueueHandle<Self>, hidden: bool) {
        self.cursor_hidden = hidden;
        if let Some(layer) = &self.layer {
            let surface = layer.wl_surface();
            if hidden {
                surface.set_input_region(None);
            } else if let Ok(nothing) = Region::new(&self.compositor) {
                surface.set_input_region(Some(nothing.wl_region()));
            }
            layer.commit();
        }
        if !hidden {
            let t = self.start.elapsed().as_millis() as u32;
            if let Some(vp) = self.virtual_pointer(qh) {
                // 0-delta motion brings Niri's pointer_visibility back to Visible even if hide-when-typing triggered.
                vp.motion(t, 0.0, 0.0);
                vp.frame();
            }
        }
        let _ = self.conn.flush();
    }

    fn warp_cursor(&mut self, qh: &QueueHandle<Self>, x: f64, y: f64, [bx, by, bw, bh]: [f64; 4]) {
        const EXTENT: u32 = 65535;
        let t = self.start.elapsed().as_millis() as u32;
        if let Some(vp) = self.virtual_pointer(qh) {
            let ax = (((x - bx) / bw.max(1.0)).clamp(0.0, 1.0) * EXTENT as f64).round() as u32;
            let ay = (((y - by) / bh.max(1.0)).clamp(0.0, 1.0) * EXTENT as f64).round() as u32;
            vp.motion_absolute(t, ax, ay, EXTENT, EXTENT);
            vp.frame();
            let _ = self.conn.flush();
        }
    }

    fn wake(&mut self, qh: &QueueHandle<Self>) {
        if !self.animating && self.height > 0 {
            self.animating = true;
            self.last = Instant::now();
            self.draw(qh);
        }
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let (Some(layer), Some(pool)) = (&self.layer, &mut self.pool) else {
            return;
        };
        let now = Instant::now();
        self.film.step((now - self.last).as_secs_f32());
        self.last = now;
        let (w, h) = (self.width as i32, self.height as i32);
        let Ok((buffer, canvas)) = pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else {
            return;
        };
        self.film.render(canvas, self.width, self.height, self.edge);
        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w, h);
        // at rest the cleared frame above is the last one
        self.animating = !self.film.idle();
        if self.animating {
            surface.frame(qh, surface.clone());
        }
        let _ = buffer.attach_to(surface);
        layer.commit();
    }
}

impl CompositorHandler for Overlay {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        if self.animating {
            self.draw(qh);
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
}

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.layer = None;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &LayerSurface,
        cfg: LayerSurfaceConfigure,
        _: u32,
    ) {
        let first = self.height == 0;
        self.width = cfg.new_size.0.max(1);
        self.height = cfg.new_size.1.max(1);
        if first {
            // map it with one clear frame
            self.animating = true;
            self.draw(qh);
        }
    }
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for Overlay {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.is_none() {
            self.seat = Some(seat);
        }
    }
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            if self.seat.is_none() {
                self.seat = Some(seat.clone());
            }
            self.pointer = self.seats.get_pointer(qh, &seat).ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Pointer
            && let Some(p) = self.pointer.take()
        {
            p.release();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.as_ref() == Some(&seat) {
            self.seat = None;
            self.vpointer = None;
        }
    }
}

impl PointerHandler for Overlay {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        if self.cursor_hidden {
            for ev in events {
                if let PointerEventKind::Enter { serial } = ev.kind {
                    pointer.set_cursor(serial, None, 0, 0);
                    let _ = conn.flush();
                }
            }
        }
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for Overlay {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for Overlay {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
delegate_layer!(Overlay);
delegate_seat!(Overlay);
delegate_pointer!(Overlay);
delegate_registry!(Overlay);
