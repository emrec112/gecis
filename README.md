<p align="right">
  <a href="https://0rwx.com" title="AI:X — AI made">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset=".github/AI-X-dark.svg">
      <img src=".github/AI-X-light.svg" alt="AI:X — AI made" width="64">
    </picture>
  </a>
</p>

# gecis

[![CI](https://github.com/creeperkafasi/gecis/actions/workflows/ci.yml/badge.svg)](https://github.com/creeperkafasi/gecis/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)

Your Android phone as a screen beside your laptop's. Push the pointer into the edge of the laptop screen and keep
pushing: the edge gives like an elastic film, and past the resistance the pointer breaks through onto the phone,
arriving at the matching point of the phone's facing edge. Push into that edge to come back. The keyboard follows
the pointer.

*Geçiş* is Turkish for "crossing".

- **Real input on the phone.** The laptop's keyboard, touchpad and mouse appear on the phone as a USB keyboard,
  a precision touchpad and a mouse, so shortcuts, media keys and Android's own touchpad gestures all work.
- **Resistance you can feel.** The crossing takes about 14 mm of finger travel past the edge; ease off and the film
  springs back. Both screens draw it: a funnel that stiffens and heats up as you push, a shockwave as you break
  through, a wobbling bulge where the pointer arrives.
- **Any side.** Left, right, above or below the laptop. Tap the phone on an NFC sticker on the back of the lid and
  it remembers where it is.
- **Robust over Wi-Fi.** Works over USB, wireless debugging or Tailscale, and reconnects by itself. The push back
  is measured on the phone, so lag can delay a crossing but never send the pointer back while the phone shows it
  elsewhere.

## Requirements

| | |
|---|---|
| Laptop | Linux with [Hyprland](https://hypr.land) or [Niri](https://github.com/YaLTeR/niri) (with `CursorPosition` IPC; cursor hiding and warping use Wayland layer-shell + `zwlr_virtual_pointer_v1`), Rust 1.88+, `adb` |
| Phone | Android 11+ reachable over adb (USB, wireless debugging, or `adb tcpip` over e.g. Tailscale) |

## Install

**Laptop**

```sh
cargo install --git https://github.com/creeperkafasi/gecis
```

or from a checkout, `cargo install --path .`. CI also builds a binary (`gecis-linux-x86_64` artifact).

**Phone**

```sh
cd android && ./gradlew assembleRelease
adb install -r app/build/outputs/apk/release/app-release.apk
```

or install the `gecis-android` APK artifact from CI. Then turn on **Settings → Accessibility → Installed apps
(Downloaded apps) → Gecis edge**. Open the Gecis app to see whether the service is on and the laptop connected.

## Use

```sh
adb devices                        # start your adb server as yourself first
sudo ~/.cargo/bin/gecis            # phone right of the screen, until it says otherwise
sudo ~/.cargo/bin/gecis --edge top # … or above it (left, right, top, bottom)
sudo ~/.cargo/bin/gecis 100.64.0.7:5555   # a particular phone (adb serial)
gecis --demo                       # just play the laptop's film: no sudo, no phone
```

- Push through the edge to go to the phone, and through the phone's facing edge to come back.
- **Tap Right Ctrl** (on its own) to switch outright, either way. It always brings input back to the laptop.
- `Ctrl+C` quits.

Reading keyboards needs root (or the `input` group). Under `sudo`, gecis opens the input devices and then drops back
to the invoking user, so Wayland, Hyprland/Niri and adb all run as you. While input is on the phone, the laptop's
keyboards and touchpad are grabbed, so nothing reaches the desktop.

Without a serial, gecis prefers an `ip:port` entry of `adb devices` (it can reconnect those itself), else the first.
For a link that survives roaming between networks, run `adb tcpip 5555` once per phone boot and pass the phone's
Tailscale address.

## Which side: NFC stickers

Put NFC stickers on the back of the lid and write one NDEF **URI** record on each (with e.g. NFC Tools: Write → Add a
record → Custom URL / URI):

| sticker (on the back of the lid) | record | the phone is… |
|---|---|---|
| top middle | `gecis://side/top` | above the screen |
| behind the screen's **right** edge | `gecis://side/right` | right of it |
| behind the screen's **left** edge | `gecis://side/left` | left of it |

Seen from behind, left and right swap: the `right` sticker is on your *left* as you face the back of the lid. On a
metal lid, use on-metal (ferrite-backed) tags. `gecis://side/bottom` works too.

Touch the unlocked phone to a sticker: it remembers the side and tells gecis, which moves its edge right away. You can
also pick the side in the Gecis app. Without a sticker:
`adb shell am start -a android.nfc.action.NDEF_DISCOVERED -d gecis://side/top`.

## How it works

```
 laptop (gecis, Rust)                                   phone (Gecis app, Kotlin)
 ─────────────────────                                  ──────────────────────────
 evdev: keyboards, touchpad, mice ──┐
 Hyprland IPC: cursor, hide, warp   │   adb shell hid -          /dev/uhid
 layer-shell overlay: the film      ├──────────────────────────▶ virtual keyboard, touchpad, mouse
                                    │
 pressure from finger travel        │   adb forward → localabstract:gecis
 into the screen edge               └◀────────────────────────▶ accessibility service "Gecis edge":
                                         JSON lines              · 2 px hover strip on the facing edge
                                                                 · the film overlay
                                                                 · push measured from pointer motion
```

- **Into the phone.** gecis reads the touchpad and mice with evdev (without grabbing them) and asks Hyprland where the
  cursor is. Finger travel into the screen edge while the cursor sits on it builds pressure; at 1 the devices are
  grabbed, the cursor hidden, and input forwarded through Android's `hid` shell tool, which registers real HID
  devices over `/dev/uhid`.
- **Arriving at the right point.** The phone's pointer is put on the top or left end of its facing edge, then moved
  along it with a single mouse report. Android accelerates a report that follows another within ~60 ms but moves an
  isolated one by a fixed gain, so the phone itself pauses in between (the `hid` tool's `delay`). The edge strip
  reports where the pointer landed, and a miss corrects the gain and tries again.
- **Coming back.** The pointer can't leave the phone's screen, so on the edge it hovers over the strip. Pinned there,
  it doesn't move, but its hover events still carry the motion Android was asked to apply (`AXIS_RELATIVE_X/Y`).
  The phone adds that up into pressure, draws the film itself, and tells gecis when it breaks through.
- **Staying safe.** gecis pings the app every second. It won't let the pointer through unless the app answers, and
  brings input back to the laptop if the app stops answering or the phone drops off.

## Tuning

The feel is in `src/main.rs` (`RESIST_MM`, `HOLD`, `LEAK_S`, `COOLDOWN`) and in the app's `Gecis.kt` (`RESIST_DP`).
The look is in `src/membrane.rs`; `Gecis.kt` draws the same film, so keep the two in step.
`PREVIEW=/some/dir cargo test --release -- --ignored` renders film frames as PPM images.

## Layout

```
src/
  main.rs       state machine: devices, pressure, crossing, placement
  phone.rs      adb: the hid stream and the app's control socket, reconnects and pings
  compositor.rs compositor abstraction (Hyprland and Niri)
  hypr.rs       Hyprland IPC, monitors, cursor hide and warp
  niri.rs       Niri IPC (`Outputs`, `CursorPosition`) and output bounds
  input.rs      evdev: finding devices, following touchpads and mice
  hid.rs        HID descriptors and key tables
  overlay.rs    the layer-shell surface (and Niri cursor hide/warp)
  membrane.rs   the film: a damped spring, rendered in software
android/        the Gecis app (no dependencies beyond the Android framework)
```

## License

[GPL-3.0](LICENSE). The AI:X mark is from [0rwx.com](https://0rwx.com) and is in the public domain: this project was
made with AI.
