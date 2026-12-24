//! gecis — the phone as a screen beside the laptop's.
//!
//!     sudo gecis                      # the phone sits right of the screen until it says otherwise; Ctrl+C quits
//!     sudo gecis --edge top           # … or above it (left, right, top, bottom)
//!     sudo gecis 100.64.0.7:5555      # a particular phone (adb serial); without one, an ip:port entry of
//!                                     # `adb devices` is preferred (Tailscale), else the first
//!
//! Push the pointer into the screen's edge and keep pushing: the edge gives like a film, and past the resistance the
//! pointer breaks through onto the phone, entering at the matching point of the phone's facing edge. Push into that
//! edge to come back: the phone measures that push itself, from the movement it applied to its own pointer, so a
//! laggy link can delay coming back but never bring the pointer back while the phone shows it elsewhere. The keyboard follows the pointer. Tapping Right Ctrl alone still switches outright.
//!
//! Which edge: the phone says, and remembers. Touching it to one of the NFC stickers on the back of the laptop's lid
//! (`gecis://side/top`, `…/left`, `…/right`) tells the Gecis app (android/) where it now is; it tells gecis, live.
//!
//! On the phone the computer is a real USB keyboard, precision touchpad and mouse (Android's `hid` shell tool, as in
//! immergreen-launcher's tools/pc-input.py), so shortcuts and touchpad gestures are Android's own. The Gecis app's
//! accessibility service ("Gecis edge") draws the phone's side of the film and reports when the pointer reaches the
//! phone's edge; without it input still crosses (Right Ctrl), just not by pushing back.
//!
//! Reading keyboards needs root or the `input` group. Under sudo, gecis opens the devices and then drops back to the
//! invoking user, so Wayland, Niri/Hyprland and adb run as you (start adb first with a plain `adb devices`).

mod compositor;
mod hid;
mod hypr;
mod input;
mod membrane;
mod niri;
mod overlay;
mod phone;

use std::ffi::CStr;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use evdev::{EventType, KeyCode};
use serde_json::json;

use compositor::{Compositor, Edge, Monitor};
use input::{Device, Kind, Touchpad};
use phone::Phone;

/// Finger travel into the edge, past where the pointer stops, that breaks through.
const RESIST_MM: f64 = 14.0;
/// Pressure leaks away once the push stops for this long.
const HOLD: Duration = Duration::from_millis(90);
const LEAK_S: f64 = 0.2;
/// After coming back, the edge ignores pushes this long (no bouncing straight back through).
const COOLDOWN: Duration = Duration::from_millis(400);
/// A touch carried through the edge reaches the phone once it has moved this far beyond it: a finger lifted right
/// after crossing would otherwise be a tap, i.e. a click.
const CARRY_MM: f64 = 4.0;
/// How long to wait for the phone to report its pointer on the edge, per placement try.
const PLACE_WAIT: Duration = Duration::from_millis(220);
/// Minimum time for the phone's `hid` 90 ms corner→step placement before user input can take over.
const PLACE_SETTLE: Duration = Duration::from_millis(120);
/// Phone px per mouse count for an unaccelerated report until measured (2.04 at the default pointer speed).
const PLACE_GAIN: f64 = 2.04;
const TOGGLE: KeyCode = KeyCode::KEY_RIGHTCTRL; // tapped alone: switch outright

static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static QUIT: AtomicBool = AtomicBool::new(false);

fn wake() {
    let fd = WAKE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        unsafe { libc::write(fd, b".".as_ptr().cast(), 1) };
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
    wake();
}

/// Under sudo: the devices are open, so become the invoking user again, with the session's environment back.
fn drop_privileges() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let (Some(uid), Some(gid)) = (
        std::env::var("SUDO_UID").ok().and_then(|v| v.parse::<u32>().ok()),
        std::env::var("SUDO_GID").ok().and_then(|v| v.parse::<u32>().ok()),
    ) else {
        return Ok(()); // really root
    };
    let runtime = format!("/run/user/{uid}");
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        bail!("no passwd entry for uid {uid}");
    }
    let home = unsafe { CStr::from_ptr((*pw).pw_dir) }.to_string_lossy().into_owned();
    let user = unsafe { CStr::from_ptr((*pw).pw_name) }.to_string_lossy().into_owned();
    let unset = |k: &str| std::env::var_os(k).is_none();
    let wayland = unset("WAYLAND_DISPLAY")
        .then(|| {
            // a compositor's socket is `wayland-N` beside its `wayland-N.lock`; other daemons put their own sockets
            // here too (awww's `wayland-1-awww-daemon.sock`), which crash on Wayland traffic
            let mut names: Vec<String> = std::fs::read_dir(&runtime)
                .ok()?
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    n.strip_prefix("wayland-")
                        .is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))
                })
                .filter(|n| std::path::Path::new(&format!("{runtime}/{n}.lock")).exists())
                .collect();
            names.sort();
            names.into_iter().next()
        })
        .flatten();
    let hyprland = unset("HYPRLAND_INSTANCE_SIGNATURE")
        .then(|| {
            std::fs::read_dir(format!("{runtime}/hypr"))
                .ok()?
                .flatten()
                .filter(|e| e.path().join(".socket.sock").exists())
                .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
        })
        .flatten();
    let niri = unset("NIRI_SOCKET")
        .then(|| {
            let prefix = std::env::var("WAYLAND_DISPLAY")
                .ok()
                .or_else(|| wayland.clone())
                .map(|w| format!("niri.{w}."));
            let mut candidates: Vec<_> = std::fs::read_dir(&runtime)
                .ok()?
                .flatten()
                .filter(|e| {
                    let n = e.file_name();
                    let s = n.to_string_lossy();
                    s.starts_with("niri.") && s.ends_with(".sock")
                })
                .filter(|e| UnixStream::connect(e.path()).is_ok())
                .collect();
            candidates.sort_by_key(|e| {
                let matches_wayland = prefix
                    .as_deref()
                    .is_some_and(|p| e.file_name().to_string_lossy().starts_with(p));
                let mtime = e.metadata().and_then(|m| m.modified()).ok();
                (matches_wayland, mtime)
            });
            candidates.pop().map(|e| e.path())
        })
        .flatten();
    // SAFETY: still single-threaded
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::set_var("USER", &user);
        if unset("XDG_RUNTIME_DIR") {
            std::env::set_var("XDG_RUNTIME_DIR", &runtime);
        }
        if let Some(w) = wayland {
            std::env::set_var("WAYLAND_DISPLAY", w);
        }
        if let Some(h) = hyprland {
            std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", h);
        }
        if let Some(n) = niri {
            std::env::set_var("NIRI_SOCKET", n);
        }
        if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
            bail!("couldn't drop root: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Bringing the phone's pointer to the arrival point: into the edge's top corner, then one unaccelerated move down
/// it ([Phone::place]); the Gecis app's edge strip says where it landed, and a miss corrects the gain and tries again.
struct Placing {
    target: f64,
    dy: i32,
    started: Instant,
    deadline: Instant,
    tries: u32,
}

/// A touchpad's fingers: slot, x, y (mm).
type Fingers = Vec<(usize, f64, f64)>;

struct App {
    devices: Vec<Device>,
    comp: Compositor,
    mon: Monitor,
    mon_checked: Instant,
    edge: Edge, // where the phone is, seen from the screen: the screen's crossing edge (the phone's is the opposite)
    overlay: overlay::Sender,
    phone: Arc<Phone>,
    events: mpsc::Receiver<phone::Event>,

    on_phone: bool,
    pressure: f64,
    shown: f64,
    push_y: f64, // where along the pushed edge: computer, monitor-local; phone, phone px
    last_push: Instant,
    last_tick: Instant,
    cooldown: Instant,
    cursor: (Instant, (f64, f64)),
    screen: (f64, f64), // the phone's, px
    phone_edge: Option<f64>,
    placing: Option<Placing>,
    gain: f64,                    // phone px per mouse count, learned from each placement
    carry: Vec<(usize, Fingers)>, // touchpad → its fingers at the crossing
    toggle_alone: bool,
    warned_strip: bool,
    /// a switch decided while reading devices (to the phone?, through the edge?), made once they're back in place
    cross: Option<(bool, bool)>,
}

fn main() -> Result<()> {
    let mut serial = std::env::var("ANDROID_SERIAL").ok();
    let mut edge = Edge::Right;
    let mut demo_only = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--edge" => {
                edge = match args.next().as_deref().and_then(Edge::parse) {
                    Some(e) => e,
                    _ => bail!("--edge takes left, right, top or bottom"),
                }
            }
            "--demo" => demo_only = true,
            "-h" | "--help" => {
                println!("usage: sudo gecis [--edge left|right|top|bottom] [adb serial]");
                return Ok(());
            }
            s => serial = Some(s.to_string()),
        }
    }

    if demo_only {
        return demo(edge);
    }

    let devices = input::find();
    if !devices.iter().any(|d| matches!(d.kind, Kind::Keyboard)) {
        bail!("no readable keyboard: run with sudo (or join the `input` group)");
    }
    drop_privileges()?;

    let comp = Compositor::new()?;
    let mon = comp.edge_monitor(edge).context("reading monitors from compositor")?;
    let overlay = overlay::spawn(edge, mon.name.clone());

    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        bail!("pipe: {}", std::io::Error::last_os_error());
    }
    WAKE_FD.store(fds[1], Ordering::SeqCst);
    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, on_signal as *const () as libc::sighandler_t);
        }
    }
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{info}");
        if let Ok(c) = Compositor::new() {
            c.set_cursor_hidden(false, None);
        }
    }));

    let touchpad = devices.iter().find_map(|d| match &d.kind {
        Kind::Touchpad(t) => Some(t.descriptor()),
        _ => None,
    });
    let (tx, rx) = mpsc::channel();
    let phone = Phone::start(serial, touchpad, edge, tx, wake);

    for (kind, label) in [("keyboard", "keyboards"), ("touchpad", "touchpads"), ("mouse", "mice")] {
        let names: Vec<&str> = devices
            .iter()
            .filter(|d| match d.kind {
                Kind::Keyboard => kind == "keyboard",
                Kind::Touchpad(_) => kind == "touchpad",
                Kind::Mouse(_) => kind == "mouse",
            })
            .map(|d| d.dev.name().unwrap_or("?"))
            .collect();
        println!(
            "{label}: {}",
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            }
        );
    }
    println!(
        "the phone is {} {} (until it says otherwise): push through that edge; Right Ctrl switches outright",
        where_(edge),
        mon.name
    );

    let now = Instant::now();
    let mut app = App {
        devices,
        comp,
        mon,
        mon_checked: now,
        edge,
        overlay,
        phone: phone.clone(),
        events: rx,
        on_phone: false,
        pressure: 0.0,
        shown: 0.0,
        push_y: 0.0,
        last_push: now,
        last_tick: now,
        cooldown: now,
        cursor: (now - Duration::from_secs(1), (0.0, 0.0)),
        screen: (1080.0, 2400.0),
        phone_edge: None,
        placing: None,
        gain: PLACE_GAIN,
        carry: vec![],
        toggle_alone: false,
        warned_strip: false,
        cross: None,
    };
    let result = app.run(fds[0]);
    app.grab(false);
    app.comp.set_cursor_hidden(false, Some(&app.overlay));
    phone.close();
    result
}

fn where_(side: Edge) -> &'static str {
    match side {
        Edge::Left => "left of",
        Edge::Right => "right of",
        Edge::Top => "above",
        Edge::Bottom => "below",
    }
}

/// Plays the laptop's film without devices or a phone: push, break through, come back.
fn demo(edge: Edge) -> Result<()> {
    let comp = Compositor::new()?;
    let mon = comp.edge_monitor(edge)?;
    let overlay = overlay::spawn(edge, mon.name.clone());
    let y = (mon.length(edge) / 2.0) as f32;
    std::thread::sleep(Duration::from_millis(500));
    for i in 0..=60 {
        let p = i as f32 / 60.0;
        let _ = overlay.send(overlay::Msg::Push {
            y,
            p: 1.0 - (1.0 - p).powf(1.7),
            blocked: false,
        });
        std::thread::sleep(Duration::from_millis(16));
    }
    let _ = overlay.send(overlay::Msg::Burst { y });
    std::thread::sleep(Duration::from_millis(1500));
    let _ = overlay.send(overlay::Msg::Arrive { y });
    std::thread::sleep(Duration::from_millis(1500));
    Ok(())
}

impl App {
    fn run(&mut self, wake_r: i32) -> Result<()> {
        while !QUIT.load(Ordering::SeqCst) {
            let mut pfds = vec![libc::pollfd {
                fd: wake_r,
                events: libc::POLLIN,
                revents: 0,
            }];
            let live: Vec<usize> = (0..self.devices.len()).filter(|&i| !self.devices[i].dead).collect();
            pfds.extend(live.iter().map(|&i| libc::pollfd {
                fd: self.devices[i].dev.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }));
            let busy = self.pressure > 0.0 || self.placing.is_some();
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, if busy { 8 } else { -1 }) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                bail!("poll: {err}");
            }
            if pfds[0].revents != 0 {
                let mut buf = [0u8; 64];
                while unsafe { libc::read(wake_r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
                while let Ok(e) = self.events.try_recv() {
                    self.phone_event(e);
                }
            }
            let mut devices = std::mem::take(&mut self.devices);
            for (k, &i) in live.iter().enumerate() {
                if pfds[k + 1].revents != 0 {
                    self.read(&mut devices, i);
                }
            }
            self.devices = devices;
            match self.cross.take() {
                Some((true, through_edge)) => self.enter_phone(through_edge),
                Some((false, through_edge)) => self.enter_computer(through_edge),
                None => {}
            }
            self.tick();
        }
        Ok(())
    }

    fn read(&mut self, devices: &mut [Device], i: usize) {
        let events: Vec<evdev::InputEvent> = match devices[i].dev.fetch_events() {
            Ok(evs) => evs.collect(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(_) => vec![],
        };
        if events.is_empty() {
            println!("{} went away", devices[i].dev.name().unwrap_or("a device"));
            devices[i].dead = true;
            return;
        }
        let device = &mut devices[i];
        for ev in events {
            let (ty, code, value) = (ev.event_type(), ev.code(), ev.value());
            match &mut device.kind {
                Kind::Keyboard => self.key(ty, code, value),
                Kind::Touchpad(t) => {
                    if let Some((report, frame)) = t.event(ty, code, value, ev.timestamp()) {
                        self.touch(i, t, report);
                        self.motion(frame.dx_mm, frame.dy_mm);
                    }
                }
                Kind::Mouse(m) => {
                    if let Some(((buttons, dx, dy, wheel, pan), frame)) = m.event(ty, code, value) {
                        if self.on_phone {
                            if buttons != 0 || dx != 0 || dy != 0 || wheel != 0 || pan != 0 {
                                self.finish_placing_if_settled();
                            }
                            if self.placing.is_none() {
                                self.phone.mouse(Some(buttons), dx, dy, wheel, pan);
                            }
                        }
                        self.motion(frame.dx_mm, frame.dy_mm);
                    }
                }
            }
        }
    }

    fn key(&mut self, ty: EventType, code: u16, value: i32) {
        if ty != EventType::KEY || value == 2 {
            return; // the phone repeats held keys itself
        }
        let down = value == 1;
        if code == TOGGLE.0 {
            if down {
                self.toggle_alone = true;
            } else if self.toggle_alone {
                if self.on_phone {
                    self.phone.key(code, false);
                }
                self.cross = Some((!self.on_phone, false));
                return;
            }
        } else if down {
            self.toggle_alone = false;
        }
        if self.on_phone {
            self.phone.key(code, down);
        }
    }

    fn touch(&mut self, i: usize, t: &Touchpad, report: Vec<u8>) {
        if !self.on_phone {
            return;
        }
        if let Some(k) = self.carry.iter().position(|(d, _)| *d == i) {
            if t.fingers_down() == 0 {
                self.carry.remove(k); // lifted before going anywhere: the phone never saw it
                return;
            }
            let start = &self.carry[k].1;
            let moved = t.positions_mm().iter().any(|(s, x, y)| {
                start
                    .iter()
                    .find(|(s0, ..)| s0 == s)
                    .is_none_or(|(_, x0, y0)| (x - x0).hypot(y - y0) >= CARRY_MM)
            });
            if !moved {
                return;
            }
            self.carry.remove(k);
        }
        self.finish_placing_if_settled();
        if self.placing.is_some() {
            return;
        }
        self.phone.touch(report);
    }

    fn finish_placing_if_settled(&mut self) {
        if let Some(p) = &self.placing
            && p.started.elapsed() >= PLACE_SETTLE
        {
            self.placing = None;
            self.arm();
        }
    }

    /// Movement (mm, + = right / down) of a lone finger or the mouse: pushing into, or easing off, the screen's edge.
    /// On the phone, the phone measures pushes into its own edge ([phone::Event::Cross]).
    fn motion(&mut self, dx_mm: f64, dy_mm: f64) {
        let now = Instant::now();
        let into = self.edge.into(dx_mm, dy_mm);
        if self.on_phone || into == 0.0 || now < self.cooldown || self.cross.is_some() {
            return;
        }
        let at_edge = if into > 0.0 {
            let (x, y) = self.cursor_pos();
            self.mon.on_edge(self.edge, x, y)
        } else {
            Some(self.push_y) // easing off: wherever it was
        };
        match at_edge {
            None => {
                if self.pressure > 0.0 {
                    self.pressure = 0.0;
                    self.publish();
                }
                return;
            }
            Some(y) if into > 0.0 => {
                self.push_y = y;
                self.pressure += into / RESIST_MM;
                self.last_push = now;
            }
            Some(_) => {
                if self.pressure == 0.0 {
                    return;
                }
                self.pressure = (self.pressure + 2.0 * into / RESIST_MM).max(0.0);
            }
        }
        // no way back by the phone's edge unless its app answers: don't let the pointer through then
        let blocked = !(self.phone.is_up() && self.phone.has_control());
        if blocked {
            self.pressure = self.pressure.min(0.45);
        } else if self.pressure >= 1.0 {
            self.cross = Some((true, true));
            return;
        }
        self.publish();
    }

    fn cursor_pos(&mut self) -> (f64, f64) {
        let now = Instant::now();
        if now - self.mon_checked > Duration::from_secs(3) {
            self.mon_checked = now;
            if let Ok(m) = self.comp.edge_monitor(self.edge) {
                self.mon = m;
            }
        }
        if now - self.cursor.0 > Duration::from_millis(4)
            && let Ok(p) = self.comp.cursor()
        {
            self.cursor = (now, p);
        }
        self.cursor.1
    }

    /// Shows the pressure on the edge being pushed.
    fn publish(&mut self) {
        let p = self.pressure.min(1.0);
        if (p - self.shown).abs() < 0.004 && !(p == 0.0 && self.shown != 0.0) {
            return;
        }
        self.shown = p;
        // gives easily at first, then stiffens
        let shown = (1.0 - (1.0 - p).powf(1.7)) as f32;
        let blocked = !(self.phone.is_up() && self.phone.has_control());
        let _ = self.overlay.send(overlay::Msg::Push {
            y: self.push_y as f32,
            p: shown,
            blocked,
        });
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f64();
        self.last_tick = now;
        if self.pressure > 0.0 && now - self.last_push > HOLD {
            self.pressure *= (-dt / LEAK_S).exp();
            if self.pressure < 0.02 {
                self.pressure = 0.0;
            }
            self.publish();
        }
        if let Some(p) = &self.placing
            && now > p.deadline
        {
            if p.tries == 0 && !self.warned_strip {
                self.warned_strip = true;
                println!(
                    "the phone didn't report its pointer on the edge: is the Gecis app's \"Gecis edge\" accessibility service on? \
                     (input still crosses; Right Ctrl comes back)"
                );
            }
            self.placing = None;
            self.arm();
        }
    }

    /// Placed (or given up placing): the phone's edge may count pushes from now on.
    fn arm(&self) {
        if self.on_phone {
            self.phone.control(json!({"t": "active", "on": true}));
        }
    }

    fn phone_event(&mut self, e: phone::Event) {
        match e {
            phone::Event::Up(up) => {
                if !up {
                    self.phone_edge = None;
                    if self.on_phone {
                        self.enter_computer(false); // never keep the keyboard grabbed with nowhere to send it
                    }
                }
            }
            phone::Event::Screen { w, h } => self.screen = (w, h),
            phone::Event::Side(side) => self.set_side(side),
            phone::Event::Answering(false) if self.on_phone => {
                println!("lost the phone's edge, so the pointer couldn't come back by it: back on the computer");
                self.enter_computer(false);
            }
            phone::Event::Answering(_) => {}
            phone::Event::Edge(y) => {
                self.phone_edge = y;
                if let Some(y) = y {
                    self.place(y);
                }
            }
            phone::Event::Cross(y) => {
                if self.on_phone && self.placing.is_none() {
                    self.push_y = y;
                    self.enter_computer(true);
                }
            }
        }
    }

    /// The phone moved to another side of the screen.
    fn set_side(&mut self, side: Edge) {
        if side == self.edge {
            return;
        }
        self.edge = side;
        self.phone_edge = None;
        self.placing = None;
        self.pressure = 0.0;
        self.shown = 0.0;
        if let Ok(m) = self.comp.edge_monitor(side) {
            self.mon = m;
        }
        let _ = self.overlay.send(overlay::Msg::Retarget {
            edge: side,
            output: self.mon.name.clone(),
        });
        println!("the phone is now {} {}", where_(side), self.mon.name);
    }

    /// How long the phone's facing edge is, px.
    fn phone_length(&self) -> f64 {
        if self.edge.sideways() {
            self.screen.1
        } else {
            self.screen.0
        }
    }

    /// Starts a placement try: corner, then one move along the edge.
    fn place_try(&mut self, target: f64, tries: u32) {
        let now = Instant::now();
        let dy = (target / self.gain).round().clamp(0.0, 30000.0) as i32;
        self.placing = Some(Placing {
            target,
            dy,
            started: now,
            deadline: now + PLACE_WAIT,
            tries,
        });
        self.phone.place(self.edge.opposite(), dy);
    }

    /// The phone's pointer is on the edge at `y`: where a placement try landed?
    fn place(&mut self, y: f64) {
        let Some(p) = &self.placing else { return };
        if y < 0.5 && p.dy > 0 {
            return; // the stop in the corner on the way
        }
        let (target, dy, tries) = (p.target, p.dy, p.tries);
        if (target - y).abs() <= 3.0 || tries >= 2 || dy == 0 {
            self.placing = None;
            self.arm();
            return;
        }
        if y < self.phone_length() - 1.5 {
            self.gain = (y / dy as f64).clamp(0.2, 20.0); // not stopped by the far end: a true measure
        } else {
            self.gain *= 2.0;
        }
        self.place_try(target, tries + 1);
    }

    fn grab(&mut self, on: bool) {
        for d in &mut self.devices {
            if !d.dead {
                let _ = if on { d.dev.grab() } else { d.dev.ungrab() };
            }
        }
    }

    fn enter_phone(&mut self, through_edge: bool) {
        if !self.phone.is_up() {
            println!("phone not connected yet");
            return;
        }
        self.on_phone = true;
        self.pressure = 0.0;
        self.shown = 0.0;
        self.grab(true);
        self.comp.set_cursor_hidden(true, Some(&self.overlay));
        self.phone.send_clipboard();
        if through_edge {
            let _ = self.overlay.send(overlay::Msg::Burst { y: self.push_y as f32 });
            let target = (self.push_y / self.mon.length(self.edge)).clamp(0.0, 1.0) * self.phone_length();
            self.phone.control(json!({"t": "arrive", "y": target}));
            self.carry = self
                .devices
                .iter()
                .enumerate()
                .filter_map(|(i, d)| match &d.kind {
                    Kind::Touchpad(t) if t.fingers_down() > 0 => Some((i, t.positions_mm())),
                    _ => None,
                })
                .collect();
            self.place_try(target, 0);
        } else {
            self.arm();
        }
        if self.phone.has_control() {
            println!("input → phone (push back through its edge, or tap Right Ctrl)");
        } else {
            println!("input → phone (tap Right Ctrl to come back)");
        }
    }

    fn enter_computer(&mut self, through_edge: bool) {
        self.on_phone = false;
        self.placing = None;
        self.carry.clear();
        self.phone.control(json!({"t": "active", "on": false}));
        self.phone.release_keys();
        self.phone.set_keyboard(false);
        let releases: Vec<Vec<u8>> = self
            .devices
            .iter_mut()
            .filter_map(|d| match &mut d.kind {
                Kind::Touchpad(t) => Some(t.release()),
                _ => None,
            })
            .collect();
        for r in releases {
            self.phone.touch(r);
        }
        self.grab(false);
        self.comp.set_cursor_hidden(false, Some(&self.overlay));
        if through_edge {
            let m = &self.mon;
            let along = (self.push_y / self.phone_length()).clamp(0.0, 1.0) * (m.length(self.edge) - 1.0);
            let (x, y) = m.just_inside(self.edge, along);
            self.comp.move_cursor(x, y, &self.overlay);
            let _ = self.overlay.send(overlay::Msg::Arrive { y: along as f32 });
            self.cooldown = Instant::now() + COOLDOWN;
        }
        self.pressure = 0.0;
        self.shown = 0.0;
        println!("input → computer");
    }
}
