//! The phone, over adb (USB or wireless). Two channels:
//!
//! - `adb shell hid -`: the virtual keyboard, media keys, touchpad and mouse (Android's uhid shell tool), as in
//!   immergreen-launcher's tools/pc-input.py.
//! - the Gecis app's socket (`adb forward` → `localabstract:gecis`, served by its accessibility service): the
//!   phone's side of the film, and where the phone's pointer touches its edge.
//!
//! A background thread keeps both open: when the stream dies or stalls (wireless adb on a roaming network), it waits
//! for the phone and reopens it, registering the devices afresh.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::compositor::Edge;
use crate::hid::{self, CONTACTS, KEYBOARD, MEDIA, MOUSE, TOUCHPAD};

/// The phone's touchpad driver sets the device's input mode at setup and waits for an answer before it takes touches;
/// the `hid` tool can't answer cleanly, so the request times out: the touchpad works this long after registering.
pub const TOUCHPAD_SETUP: Duration = Duration::from_millis(6500);
const KB_SETTLE_WARM_MS: u64 = 150;
const KB_SETTLE_COLD_MS: u64 = 450;
const RETRY: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_secs(5);
const PROBE: Duration = Duration::from_secs(4); // a round trip slower than this counts as a stalled connection
const PING: Duration = Duration::from_secs(1); // the Gecis app is pinged this often…
const CLIP_MAX: usize = 32 * 1024; // bytes of clipboard text sent to the phone
const SILENT: Duration = Duration::from_millis(3500); // …and counts as gone after this long without a word

pub enum Event {
    /// the input stream came up or went down
    Up(bool),
    /// the Gecis app: the phone's screen size (px, current orientation)
    Screen { w: f64, h: f64 },
    /// the phone's pointer is on its facing edge at this point along it (px), or left it
    Edge(Option<f64>),
    /// where the phone is, seen from the computer's screen (its NFC sticker was touched, or it remembers)
    Side(Edge),
    /// the Gecis app started or stopped answering
    Answering(bool),
    /// the pointer broke back through the phone's edge here (the phone measures that push itself)
    Cross(f64),
}

/// An ip:port serial, which `adb connect` can always reach again (unlike a phone adb found over mDNS).
fn is_address(serial: &str) -> bool {
    serial.contains(':') && !serial.contains("._adb")
}

/// Runs a command, giving up after `timeout`; its stdout.
fn run(cmd: &mut Command, timeout: Duration) -> String {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < timeout => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
        }
    }
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut s, &mut out);
    }
    out
}

struct Stream {
    epoch: u64,
    child: Child,
    stdin: ChildStdin,
    born: Instant,
}

#[derive(Default)]
struct KbState {
    active: Option<Stream>,
    warm: Option<Stream>,
    warming: bool,
}

#[derive(Default)]
struct Keys {
    modifiers: u8,
    keys: Vec<u8>, // at most six, in press order
    media: u8,
    buttons: u8,
}

pub struct Phone {
    serial: Mutex<Option<String>>,
    chosen: bool, // else picked from `adb devices` on each attempt
    touchpad: Option<Vec<u8>>,
    side: Edge, // where the phone is until it says otherwise
    stream: Mutex<Option<Stream>>,
    /// Virtual keyboard HID device lives on its own `hid` stream only while typing on the phone,
    /// so Android keeps showing its on-screen keyboard whenever the pointer is back on the laptop.
    /// `warm` holds a pre-spawned `adb shell hid -` process so activation avoids adb startup latency.
    kb: Mutex<KbState>,
    control: Mutex<Option<(TcpStream, u16)>>,
    answering: AtomicBool, // the Gecis app on `control` is talking
    heard: Mutex<Instant>, // when it last did
    keys: Mutex<Keys>,
    clip: Mutex<String>, // the clipboard text the phone last got
    epoch: AtomicU64,
    kb_epoch: AtomicU64,
    up: AtomicBool,
    lost: (Mutex<bool>, Condvar),
    stopping: AtomicBool,
    events: Mutex<mpsc::Sender<Event>>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Phone {
    /// `touchpad`: the touchpad descriptor, if the computer has one. `side`: where the phone is until it says
    /// otherwise. `wake` pokes the main loop after each event.
    pub fn start(
        serial: Option<String>,
        touchpad: Option<Vec<u8>>,
        side: Edge,
        events: mpsc::Sender<Event>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Phone> {
        let phone = Arc::new(Phone {
            chosen: serial.is_some(),
            serial: Mutex::new(serial),
            touchpad,
            side,
            stream: Mutex::new(None),
            kb: Mutex::new(KbState::default()),
            control: Mutex::new(None),
            answering: AtomicBool::new(false),
            heard: Mutex::new(Instant::now()),
            keys: Mutex::new(Keys::default()),
            clip: Mutex::new(String::new()),
            epoch: AtomicU64::new(0),
            kb_epoch: AtomicU64::new(0),
            up: AtomicBool::new(false),
            lost: (Mutex::new(false), Condvar::new()),
            stopping: AtomicBool::new(false),
            events: Mutex::new(events),
            wake: Box::new(wake),
        });
        let p = phone.clone();
        thread::spawn(move || p.keep_connected());
        phone
    }

    pub fn is_up(&self) -> bool {
        self.up.load(Ordering::SeqCst)
    }

    /// The Gecis app is connected and answering: the phone's edge works, so the pointer can come back by it.
    pub fn has_control(&self) -> bool {
        self.answering.load(Ordering::SeqCst)
    }

    fn emit(&self, e: Event) {
        let _ = self.events.lock().unwrap().send(e);
        (self.wake)();
    }

    fn serial(&self) -> Option<String> {
        self.serial.lock().unwrap().clone()
    }

    fn adb(&self, args: &[&str], timeout: Duration) -> String {
        let mut cmd = Command::new("adb");
        if let Some(s) = self.serial()
            && !matches!(args[0], "connect" | "disconnect" | "devices")
        {
            cmd.args(["-s", &s]);
        }
        run(cmd.args(args), timeout)
    }

    fn keep_connected(self: Arc<Self>) {
        while !self.stopping.load(Ordering::SeqCst) {
            if self.reachable() {
                self.open();
                loop {
                    let (lock, cv) = &self.lost;
                    let guard = lock.lock().unwrap();
                    let (mut lost, _) = cv.wait_timeout_while(guard, HEARTBEAT, |l| !*l).unwrap();
                    if *lost {
                        *lost = false;
                        break;
                    }
                    drop(lost);
                    if !self.reachable() {
                        // the stream can't tell: writes still fit the pipe on a dead link
                        println!("phone connection stalled");
                        self.lose(self.epoch.load(Ordering::SeqCst));
                        if let Some(s) = self.serial().filter(|s| is_address(s)) {
                            self.adb(&["disconnect", &s], PROBE); // the next attempt connects afresh
                        }
                    } else if self.control.lock().unwrap().is_none() {
                        self.connect_control();
                    }
                }
            }
            if !self.stopping.load(Ordering::SeqCst) {
                thread::sleep(RETRY);
            }
        }
    }

    /// A round trip to the phone (not `adb get-state`: on a stalled Wi-Fi link adb still lists the phone).
    fn reachable(&self) -> bool {
        if let Some(s) = self.serial().filter(|s| is_address(s)) {
            self.adb(&["connect", &s], Duration::from_secs(10)); // a no-op when already connected
        }
        if !self.chosen {
            // several entries are usually one phone reached two ways: prefer the address, which survives roaming
            let out = self.adb(&["devices"], PROBE);
            let listed: Vec<&str> = out
                .lines()
                .skip(1)
                .filter(|l| l.ends_with("\tdevice"))
                .filter_map(|l| l.split('\t').next())
                .collect();
            if let Some(pick) = listed.iter().find(|s| is_address(s)).or(listed.first()) {
                *self.serial.lock().unwrap() = Some(pick.to_string());
            }
        }
        self.adb(&["shell", "echo", "ok"], PROBE).trim() == "ok"
    }

    fn spawn_hid(&self) -> Option<(Child, ChildStdin, std::process::ChildStdout)> {
        let mut cmd = Command::new("adb");
        if let Some(s) = self.serial() {
            cmd.args(["-s", &s]);
        }
        let mut child = cmd
            .args(["shell", "hid", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        // Never block on the phone: a write that doesn't fit the pipe means adb stopped moving data, and blocking
        // there would freeze the grabbed keyboard. Each message is under PIPE_BUF, so it goes whole or not at all.
        unsafe {
            let fd = stdin.as_raw_fd();
            libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
        }
        Some((child, stdin, stdout))
    }

    fn dev_reg(name: &str, pid: u16, descriptor: Value) -> Value {
        json!({"command": "register", "name": name, "vid": 0x18D1, "pid": pid, "bus": "usb", "descriptor": descriptor})
    }

    fn write_cmd(stdin: &ChildStdin, device: u8, mut cmd: Value) -> bool {
        cmd["id"] = json!(device);
        let mut data = serde_json::to_vec(&cmd).unwrap();
        data.push(b'\n');
        let n = unsafe { libc::write(stdin.as_raw_fd(), data.as_ptr().cast(), data.len()) };
        n == data.len() as isize
    }

    fn reap(mut s: Stream, wait: Duration) {
        drop(s.stdin);
        let start = Instant::now();
        while start.elapsed() < wait {
            if let Ok(Some(_)) = s.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = s.child.kill();
        let _ = s.child.wait();
    }

    fn open(self: &Arc<Self>) {
        let Some((child, stdin, stdout)) = self.spawn_hid() else {
            return;
        };
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        *self.stream.lock().unwrap() = Some(Stream {
            epoch,
            child,
            stdin,
            born: Instant::now(),
        });
        *self.keys.lock().unwrap() = Keys::default();
        // the tool reports the touchpad driver's SET_REPORT on stdout; keep the pipe drained (see TOUCHPAD_SETUP)
        let p = self.clone();
        thread::spawn(move || {
            let mut r = stdout;
            let mut buf = [0u8; 4096];
            while matches!(std::io::Read::read(&mut r, &mut buf), Ok(n) if n > 0) {}
            p.lose(epoch);
        });
        self.send(
            MEDIA,
            Self::dev_reg("Computer media keys (gecis)", 0x4EF1, json!(hid::media_descriptor())),
        );
        self.send(
            MOUSE,
            Self::dev_reg("Computer mouse (gecis)", 0x4EF2, json!(hid::MOUSE_DESCRIPTOR)),
        );
        if let Some(desc) = &self.touchpad {
            let mut reg = Self::dev_reg("Computer touchpad (gecis)", 0x4EF3, json!(desc));
            // feature 2: up to CONTACTS contacts, pad type 0; feature 3: input mode (touchpad)
            reg["feature_reports"] = json!([{"id": 2, "data": [2, CONTACTS]}, {"id": 3, "data": [3, 3]}]);
            self.send(TOUCHPAD, reg);
        }
        if self.stream.lock().unwrap().as_ref().map(|s| s.epoch) != Some(epoch) {
            return; // died while registering
        }
        self.up.store(true, Ordering::SeqCst);
        self.warm_keyboard();
        let ready = if self.touchpad.is_some() {
            format!(", touchpad ready in ~{:.0}s", TOUCHPAD_SETUP.as_secs_f32())
        } else {
            String::new()
        };
        println!(
            "phone connected ({}){ready}",
            self.serial().unwrap_or("adb default".into())
        );
        self.emit(Event::Up(true));
        self.connect_control();
    }

    fn spawn_kb_stream(self: &Arc<Self>) -> Option<Stream> {
        let (child, stdin, stdout) = self.spawn_hid()?;
        let epoch = self.kb_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let p = self.clone();
        thread::spawn(move || {
            let mut r = stdout;
            let mut buf = [0u8; 1024];
            while matches!(std::io::Read::read(&mut r, &mut buf), Ok(n) if n > 0) {}
            let expired = {
                let mut kb = p.kb.lock().unwrap();
                if kb.active.as_ref().map(|s| s.epoch) == Some(epoch) {
                    kb.active.take()
                } else if kb.warm.as_ref().map(|s| s.epoch) == Some(epoch) {
                    kb.warm.take()
                } else {
                    None
                }
            };
            if let Some(s) = expired {
                Self::reap(s, Duration::from_millis(500));
            }
        });
        Some(Stream {
            epoch,
            child,
            stdin,
            born: Instant::now(),
        })
    }

    /// Pre-spawns an idle `adb shell hid -` process in the background so typing on the phone
    /// doesn't pay adb startup latency when the virtual keyboard is registered.
    fn warm_keyboard(self: &Arc<Self>) {
        if !self.is_up() || self.stopping.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut kb = self.kb.lock().unwrap();
            if kb.warm.is_some() || kb.warming {
                return;
            }
            kb.warming = true;
        }
        let p = self.clone();
        thread::spawn(move || {
            let stream = if p.is_up() && !p.stopping.load(Ordering::SeqCst) {
                p.spawn_kb_stream()
            } else {
                None
            };
            let extra = {
                let mut kb = p.kb.lock().unwrap();
                kb.warming = false;
                match stream {
                    Some(s) if p.is_up() && !p.stopping.load(Ordering::SeqCst) && kb.warm.is_none() => {
                        kb.warm = Some(s);
                        None
                    }
                    other => other,
                }
            };
            if let Some(s) = extra {
                Self::reap(s, Duration::from_millis(500));
            }
        });
    }

    /// Registers or unregisters the virtual keyboard so Android's soft keyboard works while on the laptop.
    pub fn set_keyboard(self: &Arc<Self>, on: bool) {
        if !on {
            let prev = self.kb.lock().unwrap().active.take();
            if let Some(s) = prev {
                thread::spawn(move || Self::reap(s, Duration::from_millis(500)));
            }
            self.warm_keyboard();
            return;
        }
        if !self.is_up() || self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let mut kb = self.kb.lock().unwrap();
        if kb.active.is_some() {
            return;
        }
        let stream = if let Some(s) = kb.warm.take() {
            s
        } else {
            drop(kb);
            let Some(s) = self.spawn_kb_stream() else {
                return;
            };
            kb = self.kb.lock().unwrap();
            if kb.active.is_some() {
                drop(kb);
                thread::spawn(move || Self::reap(s, Duration::from_millis(500)));
                return;
            }
            s
        };
        let age_ms = stream.born.elapsed().as_millis() as u64;
        let settle_ms = KB_SETTLE_COLD_MS.saturating_sub(age_ms).max(KB_SETTLE_WARM_MS);
        let ok = Self::write_cmd(
            &stream.stdin,
            KEYBOARD,
            Self::dev_reg("Computer keyboard (gecis)", 0x4EF0, json!(hid::KEYBOARD_DESCRIPTOR)),
        ) && Self::write_cmd(
            &stream.stdin,
            KEYBOARD,
            json!({"command": "delay", "duration": settle_ms}),
        );
        if !ok {
            drop(kb);
            thread::spawn(move || Self::reap(stream, Duration::from_millis(500)));
            self.warm_keyboard();
            return;
        }
        kb.active = Some(stream);
    }

    fn lose(&self, epoch: u64) {
        let stream = {
            let mut s = self.stream.lock().unwrap();
            if s.as_ref().map(|s| s.epoch) != Some(epoch) {
                return;
            }
            s.take()
        };
        self.up.store(false, Ordering::SeqCst);
        let (active, warm) = {
            let mut kb = self.kb.lock().unwrap();
            (kb.active.take(), kb.warm.take())
        };
        for s in [active, warm].into_iter().flatten() {
            thread::spawn(move || Self::reap(s, Duration::from_millis(500)));
        }
        if let Some(mut s) = stream {
            let _ = s.child.kill(); // the phone's `hid` goes with it, and its devices with that
            let _ = s.child.wait();
        }
        self.drop_control();
        if !self.stopping.load(Ordering::SeqCst) {
            println!("phone connection lost; reconnecting…");
            self.emit(Event::Up(false));
        }
        let (lock, cv) = &self.lost;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    fn send(&self, device: u8, cmd: Value) {
        let epoch = {
            let s = self.stream.lock().unwrap();
            let Some(stream) = s.as_ref() else { return };
            if Self::write_cmd(&stream.stdin, device, cmd) {
                return;
            }
            stream.epoch
        };
        self.lose(epoch);
    }

    fn send_kb(&self, device: u8, cmd: Value) {
        let mut kb = self.kb.lock().unwrap();
        let Some(stream) = kb.active.as_ref() else { return };
        if !Self::write_cmd(&stream.stdin, device, cmd)
            && let Some(s) = kb.active.take()
        {
            thread::spawn(move || Self::reap(s, Duration::from_millis(500)));
        }
    }

    // ───── the Gecis app's socket ─────

    fn connect_control(self: &Arc<Self>) {
        let out = self.adb(&["forward", "tcp:0", "localabstract:gecis"], PROBE);
        let Ok(port) = out.trim().parse::<u16>() else { return };
        let stream = TcpStream::connect(("127.0.0.1", port)).ok().and_then(|s| {
            s.set_nodelay(true).ok()?;
            s.set_write_timeout(Some(Duration::from_millis(100))).ok()?;
            let mut hello = serde_json::to_vec(&json!({"t": "hello", "side": self.side.name()})).ok()?;
            hello.push(b'\n');
            (&s).write_all(&hello).ok()?;
            Some(s)
        });
        let Some(stream) = stream else {
            self.adb(&["forward", "--remove", &format!("tcp:{port}")], PROBE);
            return;
        };
        let reader = stream.try_clone().unwrap();
        *self.control.lock().unwrap() = Some((stream, port));
        *self.heard.lock().unwrap() = Instant::now();
        // A connection that accepts but never answers (the app wedged) must not count: everything waits for its
        // first word, and it's pinged; silent for SILENT, it's dropped and connected afresh on the heartbeat.
        let p = self.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(PING);
                if p.control.lock().unwrap().as_ref().map(|c| c.1) != Some(port) {
                    return;
                }
                if p.heard.lock().unwrap().elapsed() > SILENT {
                    println!("the Gecis app stopped answering; reconnecting");
                    p.drop_control_if(port);
                    return;
                }
                p.control(json!({"t": "ping"}));
            }
        });
        let p = self.clone();
        thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                *p.heard.lock().unwrap() = Instant::now();
                if !p.answering.swap(true, Ordering::SeqCst) {
                    println!("Gecis app connected: the phone's side of the edge is live");
                    p.emit(Event::Answering(true));
                }
                match v["t"].as_str() {
                    Some("screen") => p.emit(Event::Screen {
                        w: v["w"].as_f64().unwrap_or(1080.0),
                        h: v["h"].as_f64().unwrap_or(2400.0),
                    }),
                    Some("edge") => p.emit(Event::Edge(v["y"].as_f64())),
                    Some("cross") => p.emit(Event::Cross(v["y"].as_f64().unwrap_or(0.0))),
                    Some("side") => {
                        if let Some(side) = v["side"].as_str().and_then(Edge::parse) {
                            p.emit(Event::Side(side));
                        }
                    }
                    _ => {}
                }
            }
            // the Gecis app's service isn't running (accessibility service off?) or went away: retried on the heartbeat
            p.drop_control_if(port);
        });
    }

    /// Drops the connection to the Gecis app if it is still the one on `port`.
    fn drop_control_if(&self, port: u16) {
        if self.control.lock().unwrap().as_ref().map(|c| c.1) == Some(port) {
            self.drop_control();
        }
    }

    fn drop_control(&self) {
        if self.answering.swap(false, Ordering::SeqCst) {
            println!("Gecis app disconnected");
            self.emit(Event::Answering(false));
            self.emit(Event::Edge(None));
        }
        if let Some((s, port)) = self.control.lock().unwrap().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
            let serial = self.serial();
            thread::spawn(move || {
                let mut cmd = Command::new("adb");
                if let Some(s) = serial {
                    cmd.args(["-s", &s]);
                }
                run(cmd.args(["forward", "--remove", &format!("tcp:{port}")]), PROBE);
            });
        }
    }

    /// A message for the Gecis app's side of the film.
    pub fn control(&self, msg: Value) {
        let mut c = self.control.lock().unwrap();
        if let Some((s, _)) = c.as_mut() {
            let mut data = serde_json::to_vec(&msg).unwrap();
            data.push(b'\n');
            if s.write_all(&data).is_err() {
                let _ = s.shutdown(std::net::Shutdown::Both); // the reader notices and cleans up
            }
        }
    }

    /// The computer's clipboard text, for pasting on the phone: sent as input goes over, when it changed.
    pub fn send_clipboard(self: &Arc<Self>) {
        let p = self.clone();
        thread::spawn(move || {
            // nothing for an empty clipboard, an image, or one too long for the link to carry in good time
            let text = run(
                Command::new("wl-paste").args(["--no-newline", "--type", "text"]),
                Duration::from_secs(1),
            );
            if text.is_empty() || text.len() > CLIP_MAX || !p.has_control() {
                return;
            }
            let mut last = p.clip.lock().unwrap();
            if *last != text {
                p.control(json!({"t": "clip", "text": text}));
                *last = text;
            }
        });
    }

    // ───── input ─────

    pub fn key(self: &Arc<Self>, code: u16, down: bool) {
        let mut k = self.keys.lock().unwrap();
        if let Some(bit) = hid::consumer_bit(code) {
            k.media = if down { k.media | bit } else { k.media & !bit };
            let r = k.media;
            drop(k);
            self.send(MEDIA, json!({"command": "report", "report": [r]}));
            return;
        }
        if let Some(bit) = hid::modifier_bit(code) {
            k.modifiers = if down { k.modifiers | bit } else { k.modifiers & !bit };
        } else if let Some(usage) = hid::usage(code) {
            if down && !k.keys.contains(&usage) {
                k.keys.push(usage);
            } else if !down {
                k.keys.retain(|&u| u != usage);
            }
        } else {
            return;
        }
        let mut report = vec![k.modifiers, 0];
        report.extend(k.keys.iter().take(6));
        report.resize(8, 0);
        drop(k);
        if down {
            self.set_keyboard(true);
        }
        self.send_kb(KEYBOARD, json!({"command": "report", "report": report}));
    }

    pub fn touch(&self, report: Vec<u8>) {
        self.send(TOUCHPAD, json!({"command": "report", "report": report}));
    }

    pub fn mouse(&self, buttons: Option<u8>, dx: i32, dy: i32, wheel: i32, pan: i32) {
        let b = {
            let mut k = self.keys.lock().unwrap();
            if let Some(b) = buttons {
                k.buttons = b;
            }
            k.buttons
        };
        self.send(
            MOUSE,
            json!({"command": "report", "report": hid::mouse_report(b, dx, dy, wheel, pan)}),
        );
    }

    /// Puts the pointer at the start (top or left end) of the phone's `facing` edge, then `steps` mouse counts along
    /// it. Android accelerates a report that comes within ~60 ms of the last one and moves an isolated one by a fixed
    /// gain, so the phone itself waits between the two (the `hid` tool's delay: no Wi-Fi jitter).
    pub fn place(&self, facing: Edge, steps: i32) {
        let out = facing.sign() as i32; // towards the edge, along its axis
        let (corner, step) = if facing.sideways() {
            ((out * 30000, -30000), (out * 400, steps))
        } else {
            ((-30000, out * 30000), (steps, out * 400))
        };
        self.mouse(Some(0), corner.0, corner.1, 0, 0);
        self.send(MOUSE, json!({"command": "delay", "duration": 90}));
        self.mouse(None, step.0, step.1, 0, 0);
    }

    pub fn release_keys(&self) {
        *self.keys.lock().unwrap() = Keys::default();
        self.send_kb(
            KEYBOARD,
            json!({"command": "report", "report": [0, 0, 0, 0, 0, 0, 0, 0]}),
        );
        self.send(MEDIA, json!({"command": "report", "report": [0]}));
        self.send(
            MOUSE,
            json!({"command": "report", "report": hid::mouse_report(0, 0, 0, 0, 0)}),
        );
    }

    pub fn close(self: &Arc<Self>) {
        self.stopping.store(true, Ordering::SeqCst);
        self.release_keys();
        self.set_keyboard(false);
        self.drop_control();
        let (active, warm) = {
            let mut kb = self.kb.lock().unwrap();
            (kb.active.take(), kb.warm.take())
        };
        for s in [active, warm].into_iter().flatten() {
            Self::reap(s, Duration::from_millis(500));
        }
        if let Some(s) = self.stream.lock().unwrap().take() {
            Self::reap(s, Duration::from_secs(3));
        }
        let (lock, cv) = &self.lost;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
}
