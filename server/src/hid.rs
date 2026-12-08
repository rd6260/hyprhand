//! Virtual HID device via evdev/uinput.
//!
//! Creates a virtual keyboard + mouse at startup. Requires `/dev/uinput` access;
//! add a udev rule like:
//!   KERNEL=="uinput", GROUP="input", MODE="0660"
//! and add your user to the `input` group.

use std::sync::{Mutex, OnceLock};

use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, EventType, InputEvent, Key, RelativeAxisType,
};
use protocol::MouseButton;

// ── Global device ─────────────────────────────────────────────────────────────

static DEVICE: OnceLock<Mutex<Option<VirtualDevice>>> = OnceLock::new();

fn device() -> &'static Mutex<Option<VirtualDevice>> {
    DEVICE.get_or_init(|| Mutex::new(create_device()))
}

fn create_device() -> Option<VirtualDevice> {
    let mut keys = AttributeSet::<Key>::new();
    // All standard keys (evdev Key is a newtype wrapping u16, constructed via Key::new)
    for k in 0u16..256 {
        keys.insert(Key::new(k));
    }
    // Mouse buttons
    keys.insert(Key::BTN_LEFT);
    keys.insert(Key::BTN_RIGHT);
    keys.insert(Key::BTN_MIDDLE);

    let mut axes = AttributeSet::<RelativeAxisType>::new();
    axes.insert(RelativeAxisType::REL_X);
    axes.insert(RelativeAxisType::REL_Y);
    axes.insert(RelativeAxisType::REL_WHEEL);
    axes.insert(RelativeAxisType::REL_HWHEEL);

    let result = VirtualDeviceBuilder::new()
        .and_then(|b| b.name("hyprhand-input").with_keys(&keys))
        .and_then(|b| b.with_relative_axes(&axes))
        .and_then(|b| b.build());

    match result {
        Ok(dev) => {
            tracing::info!("Created virtual HID device (hyprhand-input)");
            Some(dev)
        }
        Err(e) => {
            tracing::warn!("Cannot create virtual HID device: {e} — /dev/uinput access required");
            None
        }
    }
}

pub fn available() -> bool {
    device().lock().unwrap().is_some()
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn emit(events: &[InputEvent]) -> anyhow::Result<()> {
    let mut guard = device().lock().unwrap();
    let dev = guard.as_mut().ok_or_else(|| anyhow::anyhow!("uinput unavailable"))?;
    dev.emit(events)?;
    Ok(())
}

fn syn() -> InputEvent {
    InputEvent::new(EventType::SYNCHRONIZATION, 0, 0)
}

fn key_ev(key: Key, down: bool) -> InputEvent {
    InputEvent::new(EventType::KEY, key.code(), if down { 1 } else { 0 })
}

fn rel_ev(axis: RelativeAxisType, value: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE, axis.0, value)
}

// ── Mouse ─────────────────────────────────────────────────────────────────────

pub fn mouse_move(dx: i32, dy: i32) -> anyhow::Result<()> {
    emit(&[
        rel_ev(RelativeAxisType::REL_X, dx),
        rel_ev(RelativeAxisType::REL_Y, dy),
        syn(),
    ])
}

pub fn mouse_scroll(dy: i32, dx: i32) -> anyhow::Result<()> {
    let mut evs = vec![];
    if dy != 0 { evs.push(rel_ev(RelativeAxisType::REL_WHEEL, dy)); }
    if dx != 0 { evs.push(rel_ev(RelativeAxisType::REL_HWHEEL, dx)); }
    evs.push(syn());
    emit(&evs)
}

// ── Virtual multitouch touchpad (so libinput sees real pinch gestures) ────────

const PAD_W: i32 = 4000;
const PAD_H: i32 = 2400;
const PAD_RES: i32 = 40; // units/mm → a 100 x 60 mm pad

struct Pad {
    dev: VirtualDevice,
    fingers: usize,
    next_id: i32,
}

static PAD: OnceLock<Mutex<Option<Pad>>> = OnceLock::new();

fn create_pad() -> Option<Pad> {
    use evdev::{AbsInfo, AbsoluteAxisType as A, PropType, UinputAbsSetup};
    let build = || -> std::io::Result<VirtualDevice> {
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_TOUCH);
        keys.insert(Key::BTN_TOOL_FINGER);
        keys.insert(Key::BTN_TOOL_DOUBLETAP);
        let mut props = AttributeSet::<PropType>::new();
        props.insert(PropType::POINTER);
        props.insert(PropType::BUTTONPAD);
        let xi = AbsInfo::new(0, 0, PAD_W, 0, 0, PAD_RES);
        let yi = AbsInfo::new(0, 0, PAD_H, 0, 0, PAD_RES);
        VirtualDeviceBuilder::new()?
            .name("hyprhand-touchpad")
            .with_keys(&keys)?
            .with_properties(&props)?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_X, xi))?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_Y, yi))?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_MT_SLOT, AbsInfo::new(0, 0, 1, 0, 0, 0)))?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_MT_TRACKING_ID, AbsInfo::new(0, -1, 65535, 0, 0, 0)))?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_MT_POSITION_X, xi))?
            .with_absolute_axis(&UinputAbsSetup::new(A::ABS_MT_POSITION_Y, yi))?
            .build()
    };
    match build() {
        Ok(dev) => {
            tracing::info!("Created virtual touchpad (hyprhand-touchpad)");
            Some(Pad { dev, fingers: 0, next_id: 1 })
        }
        Err(e) => {
            tracing::warn!("Cannot create virtual touchpad: {e}");
            None
        }
    }
}

/// One touchpad frame: `f` holds 0..=2 contacts, normalised 0..1. Empty = lift.
pub fn touch_frame(f: &[[f32; 2]]) -> anyhow::Result<()> {
    use evdev::AbsoluteAxisType as A;
    let mut guard = PAD.get_or_init(|| Mutex::new(create_pad())).lock().unwrap();
    let pad = guard.as_mut().ok_or_else(|| anyhow::anyhow!("virtual touchpad unavailable"))?;
    let n = f.len().min(2);
    let abs = |a: A, v: i32| InputEvent::new(EventType::ABSOLUTE, a.0, v);
    let mut evs = vec![];
    for i in 0..2usize {
        if i < n {
            evs.push(abs(A::ABS_MT_SLOT, i as i32));
            if i >= pad.fingers {
                evs.push(abs(A::ABS_MT_TRACKING_ID, pad.next_id));
                pad.next_id = (pad.next_id + 1) % 65535;
            }
            let x = (f[i][0].clamp(0.0, 1.0) * PAD_W as f32) as i32;
            let y = (f[i][1].clamp(0.0, 1.0) * PAD_H as f32) as i32;
            evs.push(abs(A::ABS_MT_POSITION_X, x));
            evs.push(abs(A::ABS_MT_POSITION_Y, y));
            if i == 0 {
                evs.push(abs(A::ABS_X, x));
                evs.push(abs(A::ABS_Y, y));
            }
        } else if i < pad.fingers {
            evs.push(abs(A::ABS_MT_SLOT, i as i32));
            evs.push(abs(A::ABS_MT_TRACKING_ID, -1));
        }
    }
    evs.push(key_ev(Key::BTN_TOUCH, n > 0));
    evs.push(key_ev(Key::BTN_TOOL_FINGER, n == 1));
    evs.push(key_ev(Key::BTN_TOOL_DOUBLETAP, n == 2));
    evs.push(syn());
    pad.fingers = n;
    pad.dev.emit(&evs)?;
    Ok(())
}

pub fn mouse_click(button: MouseButton) -> anyhow::Result<()> {
    let key = mouse_button_key(button);
    emit(&[key_ev(key, true), syn(), key_ev(key, false), syn()])
}

pub fn mouse_button_raw(button: MouseButton, down: bool) -> anyhow::Result<()> {
    let key = mouse_button_key(button);
    emit(&[key_ev(key, down), syn()])
}

fn mouse_button_key(button: MouseButton) -> Key {
    match button {
        MouseButton::Left => Key::BTN_LEFT,
        MouseButton::Right => Key::BTN_RIGHT,
        MouseButton::Middle => Key::BTN_MIDDLE,
    }
}

// ── Virtual gamepad (Xbox 360) ───────────────────────────────────────────────

/// One virtual Xbox 360 pad. It claims the real pad's USB ids so SDL, Steam
/// and games map it with no setup. The device exists only as long as this
/// value: while it does, games consider a controller plugged in.
pub struct Gamepad {
    dev: VirtualDevice,
    last: protocol::PadState,
    /// Rumble effects games have uploaded, by id: (strong, weak, length ms).
    effects: std::collections::HashMap<i16, (u16, u16, u16)>,
    /// Effects playing now, and when they started.
    playing: std::collections::HashMap<i16, std::time::Instant>,
    rumble_sent: Option<Rumble>,
}

/// What the phone's motor should do: both motors' strength (0..=65535) and
/// for how long, where 0 means until told otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rumble {
    pub strong: u16,
    pub weak: u16,
    pub ms: u32,
}

const PAD_KEYS: [(u16, Key); 11] = [
    (protocol::PAD_A, Key::BTN_SOUTH),
    (protocol::PAD_B, Key::BTN_EAST),
    // xpad reports X and Y on these two codes (BTN_X, BTN_Y).
    (protocol::PAD_X, Key::BTN_NORTH),
    (protocol::PAD_Y, Key::BTN_WEST),
    (protocol::PAD_LB, Key::BTN_TL),
    (protocol::PAD_RB, Key::BTN_TR),
    (protocol::PAD_BACK, Key::BTN_SELECT),
    (protocol::PAD_START, Key::BTN_START),
    (protocol::PAD_GUIDE, Key::BTN_MODE),
    (protocol::PAD_LS, Key::BTN_THUMBL),
    (protocol::PAD_RS, Key::BTN_THUMBR),
];

impl Gamepad {
    pub fn new() -> anyhow::Result<Self> {
        use evdev::{AbsInfo, AbsoluteAxisType as A, BusType, InputId, UinputAbsSetup};
        let mut keys = AttributeSet::<Key>::new();
        for (_, k) in PAD_KEYS {
            keys.insert(k);
        }
        let stick = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
        let trigger = AbsInfo::new(0, 0, 255, 0, 0, 0);
        let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
        let mut ff = AttributeSet::<evdev::FFEffectType>::new();
        ff.insert(evdev::FFEffectType::FF_RUMBLE);
        let mut b = VirtualDeviceBuilder::new()?
            .name("hyprhand-gamepad")
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0114))
            .with_keys(&keys)?
            .with_ff(&ff)?
            .with_ff_effects_max(16);
        for (axis, info) in [
            (A::ABS_X, stick),
            (A::ABS_Y, stick),
            (A::ABS_RX, stick),
            (A::ABS_RY, stick),
            (A::ABS_Z, trigger),
            (A::ABS_RZ, trigger),
            (A::ABS_HAT0X, hat),
            (A::ABS_HAT0Y, hat),
        ] {
            b = b.with_absolute_axis(&UinputAbsSetup::new(axis, info))?;
        }
        let dev = b.build()?;
        // Rumble requests are polled; a read must never block the socket loop.
        // SAFETY: fcntl on the device's own descriptor.
        unsafe {
            use std::os::unix::io::AsRawFd;
            let fd = dev.as_raw_fd();
            libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
        }
        tracing::info!("Created virtual gamepad (hyprhand-gamepad)");
        Ok(Self {
            dev,
            last: protocol::PadState::default(),
            effects: Default::default(),
            playing: Default::default(),
            rumble_sent: None,
        })
    }

    /// Answers the kernel's rumble requests from games and returns what the
    /// phone should now do, when that changed. Call it often (every ~10 ms):
    /// a game uploading an effect waits for the answer.
    pub fn poll_rumble(&mut self) -> Option<Rumble> {
        use evdev::{FFEffectKind, InputEventKind};
        const UI_FF_UPLOAD: u16 = 1;
        const UI_FF_ERASE: u16 = 2;
        let events: Vec<_> = match self.dev.fetch_events() {
            Ok(evs) => evs.collect(),
            Err(_) => vec![], // WouldBlock: nothing pending
        };
        // The countdown alone isn't news: send only when something started,
        // stopped or changed strength.
        let mut changed = false;
        for ev in events {
            match ev.kind() {
                InputEventKind::UInput(UI_FF_UPLOAD) => {
                    if let Ok(up) = self.dev.process_ff_upload(ev) {
                        let e = up.effect();
                        let (strong, weak) = match e.kind {
                            FFEffectKind::Rumble { strong_magnitude, weak_magnitude } => {
                                (strong_magnitude, weak_magnitude)
                            }
                            _ => (0, 0),
                        };
                        let id = up.effect_id();
                        self.effects.insert(id, (strong, weak, e.replay.length));
                        changed |= self.playing.contains_key(&id);
                        // Dropping `up` completes the upload.
                    }
                }
                InputEventKind::UInput(UI_FF_ERASE) => {
                    if let Ok(er) = self.dev.process_ff_erase(ev) {
                        let id = er.effect_id() as i16;
                        self.effects.remove(&id);
                        changed |= self.playing.remove(&id).is_some();
                    }
                }
                InputEventKind::ForceFeedback(code) => {
                    let id = code as i16;
                    if ev.value() > 0 && self.effects.contains_key(&id) {
                        self.playing.insert(id, std::time::Instant::now());
                        changed = true;
                    } else {
                        changed |= self.playing.remove(&id).is_some();
                    }
                }
                _ => {}
            }
        }
        let now = self.rumble_now();
        let same = |a: Option<Rumble>, b: Option<Rumble>| match (a, b) {
            (Some(a), Some(b)) => (a.strong, a.weak) == (b.strong, b.weak),
            (a, b) => a.is_none() && b.is_none(),
        };
        if !changed && same(now, self.rumble_sent) {
            return None;
        }
        self.rumble_sent = now;
        Some(now.unwrap_or(Rumble { strong: 0, weak: 0, ms: 0 }))
    }

    /// Every playing effect combined: the strongest of each motor, for as
    /// long as the longest still has to run. None when nothing is playing.
    fn rumble_now(&mut self) -> Option<Rumble> {
        let effects = &self.effects;
        self.playing.retain(|id, at| match effects.get(id) {
            Some(&(_, _, len)) => len == 0 || at.elapsed().as_millis() < len as u128,
            None => false,
        });
        let mut r = Rumble { strong: 0, weak: 0, ms: 0 };
        let mut forever = false;
        for (id, at) in &self.playing {
            let (strong, weak, len) = self.effects[id];
            r.strong = r.strong.max(strong);
            r.weak = r.weak.max(weak);
            if len == 0 {
                forever = true;
            } else {
                let left = (len as u128).saturating_sub(at.elapsed().as_millis()) as u32;
                r.ms = r.ms.max(left);
            }
        }
        if forever {
            r.ms = 0;
        }
        (r.strong > 0 || r.weak > 0).then_some(r)
    }

    /// Moves the pad to `s`, sending only what changed.
    pub fn set(&mut self, s: protocol::PadState) -> anyhow::Result<()> {
        use evdev::AbsoluteAxisType as A;
        let o = self.last;
        if s == o {
            return Ok(());
        }
        let abs = |a: A, v: i32| InputEvent::new(EventType::ABSOLUTE, a.0, v);
        let mut evs = vec![];
        for (bit, key) in PAD_KEYS {
            if (s.b ^ o.b) & bit != 0 {
                evs.push(key_ev(key, s.b & bit != 0));
            }
        }
        let hat = |b: u16, neg: u16, pos: u16| {
            (b & pos != 0) as i32 - (b & neg != 0) as i32
        };
        let (hx, hy) = (
            hat(s.b, protocol::PAD_LEFT, protocol::PAD_RIGHT),
            hat(s.b, protocol::PAD_UP, protocol::PAD_DOWN),
        );
        if hx != hat(o.b, protocol::PAD_LEFT, protocol::PAD_RIGHT) {
            evs.push(abs(A::ABS_HAT0X, hx));
        }
        if hy != hat(o.b, protocol::PAD_UP, protocol::PAD_DOWN) {
            evs.push(abs(A::ABS_HAT0Y, hy));
        }
        for (a, new, old) in [
            (A::ABS_X, s.lx as i32, o.lx as i32),
            (A::ABS_Y, s.ly as i32, o.ly as i32),
            (A::ABS_RX, s.rx as i32, o.rx as i32),
            (A::ABS_RY, s.ry as i32, o.ry as i32),
            (A::ABS_Z, s.lt as i32, o.lt as i32),
            (A::ABS_RZ, s.rt as i32, o.rt as i32),
        ] {
            if new != old {
                evs.push(abs(a, new));
            }
        }
        evs.push(syn());
        self.dev.emit(&evs)?;
        self.last = s;
        Ok(())
    }

    /// Lets go of everything.
    pub fn neutral(&mut self) -> anyhow::Result<()> {
        self.set(protocol::PadState::default())
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        // Games keep the last state they saw; never leave a stick pushed.
        let _ = self.neutral();
        tracing::info!("Removed virtual gamepad");
    }
}

// ── Keyboard ──────────────────────────────────────────────────────────────────

pub fn key_event(key_name: &str, down: bool) -> anyhow::Result<()> {
    let key = name_to_key(key_name).ok_or_else(|| anyhow::anyhow!("unknown key: {key_name}"))?;
    emit(&[key_ev(key, down), syn()])
}

pub fn key_combo(keys: &[String]) -> anyhow::Result<()> {
    let mut resolved: Vec<Key> = vec![];
    let mut needs_shift = false;
    for k in keys {
        // Single printable chars go through the US-layout map so shifted chars
        // ("O", "!", ...) imply shift instead of silently losing it.
        let mut c = k.chars();
        let key = match (c.next(), c.next()) {
            (Some(ch), None) => char_to_key(ch).map(|(key, shift)| {
                needs_shift |= shift;
                key
            }),
            _ => None,
        }
        .or_else(|| name_to_key(k))
        .ok_or_else(|| anyhow::anyhow!("unknown key: {k}"))?;
        resolved.push(key);
    }
    if needs_shift && !resolved.contains(&Key::KEY_LEFTSHIFT) {
        // press shift alongside the other modifiers (before the final key)
        let at = resolved.len().saturating_sub(1);
        resolved.insert(at, Key::KEY_LEFTSHIFT);
    }
    let mut events: Vec<InputEvent> = resolved.iter().map(|&k| key_ev(k, true)).collect();
    events.push(syn());
    for &k in resolved.iter().rev() {
        events.push(key_ev(k, false));
    }
    events.push(syn());
    emit(&events)
}

pub fn type_text(text: &str) -> anyhow::Result<()> {
    for ch in text.chars() {
        if let Some((key, shift)) = char_to_key(ch) {
            let mut events = vec![];
            if shift {
                events.push(key_ev(Key::KEY_LEFTSHIFT, true));
            }
            events.push(key_ev(key, true));
            events.push(syn());
            events.push(key_ev(key, false));
            if shift {
                events.push(key_ev(Key::KEY_LEFTSHIFT, false));
            }
            events.push(syn());
            emit(&events)?;
        }
    }
    Ok(())
}

// ── Key name map ──────────────────────────────────────────────────────────────

fn name_to_key(name: &str) -> Option<Key> {
    match name.to_lowercase().as_str() {
        "ctrl" | "control" => Some(Key::KEY_LEFTCTRL),
        "alt" => Some(Key::KEY_LEFTALT),
        "shift" => Some(Key::KEY_LEFTSHIFT),
        "super" | "meta" | "win" => Some(Key::KEY_LEFTMETA),
        "enter" | "return" => Some(Key::KEY_ENTER),
        "esc" | "escape" => Some(Key::KEY_ESC),
        "tab" => Some(Key::KEY_TAB),
        "backspace" => Some(Key::KEY_BACKSPACE),
        "delete" | "del" => Some(Key::KEY_DELETE),
        "up" => Some(Key::KEY_UP),
        "down" => Some(Key::KEY_DOWN),
        "left" => Some(Key::KEY_LEFT),
        "right" => Some(Key::KEY_RIGHT),
        "home" => Some(Key::KEY_HOME),
        "end" => Some(Key::KEY_END),
        "pageup" => Some(Key::KEY_PAGEUP),
        "pagedown" => Some(Key::KEY_PAGEDOWN),
        "space" => Some(Key::KEY_SPACE),
        "capslock" | "caps" => Some(Key::KEY_CAPSLOCK),
        "f1" => Some(Key::KEY_F1),
        "f2" => Some(Key::KEY_F2),
        "f3" => Some(Key::KEY_F3),
        "f4" => Some(Key::KEY_F4),
        "f5" => Some(Key::KEY_F5),
        "f6" => Some(Key::KEY_F6),
        "f7" => Some(Key::KEY_F7),
        "f8" => Some(Key::KEY_F8),
        "f9" => Some(Key::KEY_F9),
        "f10" => Some(Key::KEY_F10),
        "f11" => Some(Key::KEY_F11),
        "f12" => Some(Key::KEY_F12),
        "a" => Some(Key::KEY_A), "b" => Some(Key::KEY_B),
        "c" => Some(Key::KEY_C), "d" => Some(Key::KEY_D),
        "e" => Some(Key::KEY_E), "f" => Some(Key::KEY_F),
        "g" => Some(Key::KEY_G), "h" => Some(Key::KEY_H),
        "i" => Some(Key::KEY_I), "j" => Some(Key::KEY_J),
        "k" => Some(Key::KEY_K), "l" => Some(Key::KEY_L),
        "m" => Some(Key::KEY_M), "n" => Some(Key::KEY_N),
        "o" => Some(Key::KEY_O), "p" => Some(Key::KEY_P),
        "q" => Some(Key::KEY_Q), "r" => Some(Key::KEY_R),
        "s" => Some(Key::KEY_S), "t" => Some(Key::KEY_T),
        "u" => Some(Key::KEY_U), "v" => Some(Key::KEY_V),
        "w" => Some(Key::KEY_W), "x" => Some(Key::KEY_X),
        "y" => Some(Key::KEY_Y), "z" => Some(Key::KEY_Z),
        "0" => Some(Key::KEY_0), "1" => Some(Key::KEY_1),
        "2" => Some(Key::KEY_2), "3" => Some(Key::KEY_3),
        "4" => Some(Key::KEY_4), "5" => Some(Key::KEY_5),
        "6" => Some(Key::KEY_6), "7" => Some(Key::KEY_7),
        "8" => Some(Key::KEY_8), "9" => Some(Key::KEY_9),
        "comma" => Some(Key::KEY_COMMA),
        "period" => Some(Key::KEY_DOT),
        "slash" => Some(Key::KEY_SLASH),
        "semicolon" => Some(Key::KEY_SEMICOLON),
        "apostrophe" | "quote" => Some(Key::KEY_APOSTROPHE),
        "minus" => Some(Key::KEY_MINUS),
        "equal" => Some(Key::KEY_EQUAL),
        "leftbrace" => Some(Key::KEY_LEFTBRACE),
        "rightbrace" => Some(Key::KEY_RIGHTBRACE),
        "backslash" => Some(Key::KEY_BACKSLASH),
        "grave" | "backtick" => Some(Key::KEY_GRAVE),
        _ => None,
    }
}

/// US layout char → (key, needs_shift).
fn char_to_key(ch: char) -> Option<(Key, bool)> {
    match ch {
        'a'..='z' => name_to_key(&ch.to_string()).map(|k| (k, false)),
        'A'..='Z' => name_to_key(&ch.to_lowercase().to_string()).map(|k| (k, true)),
        '0'..='9' => name_to_key(&ch.to_string()).map(|k| (k, false)),
        ' ' => Some((Key::KEY_SPACE, false)),
        '\n' | '\r' => Some((Key::KEY_ENTER, false)),
        '\t' => Some((Key::KEY_TAB, false)),
        '!' => Some((Key::KEY_1, true)),
        '@' => Some((Key::KEY_2, true)),
        '#' => Some((Key::KEY_3, true)),
        '$' => Some((Key::KEY_4, true)),
        '%' => Some((Key::KEY_5, true)),
        '^' => Some((Key::KEY_6, true)),
        '&' => Some((Key::KEY_7, true)),
        '*' => Some((Key::KEY_8, true)),
        '(' => Some((Key::KEY_9, true)),
        ')' => Some((Key::KEY_0, true)),
        '-' => Some((Key::KEY_MINUS, false)),
        '_' => Some((Key::KEY_MINUS, true)),
        '=' => Some((Key::KEY_EQUAL, false)),
        '+' => Some((Key::KEY_EQUAL, true)),
        '[' => Some((Key::KEY_LEFTBRACE, false)),
        '{' => Some((Key::KEY_LEFTBRACE, true)),
        ']' => Some((Key::KEY_RIGHTBRACE, false)),
        '}' => Some((Key::KEY_RIGHTBRACE, true)),
        '\\' => Some((Key::KEY_BACKSLASH, false)),
        '|' => Some((Key::KEY_BACKSLASH, true)),
        ';' => Some((Key::KEY_SEMICOLON, false)),
        ':' => Some((Key::KEY_SEMICOLON, true)),
        '\'' => Some((Key::KEY_APOSTROPHE, false)),
        '"' => Some((Key::KEY_APOSTROPHE, true)),
        ',' => Some((Key::KEY_COMMA, false)),
        '<' => Some((Key::KEY_COMMA, true)),
        '.' => Some((Key::KEY_DOT, false)),
        '>' => Some((Key::KEY_DOT, true)),
        '/' => Some((Key::KEY_SLASH, false)),
        '?' => Some((Key::KEY_SLASH, true)),
        '`' => Some((Key::KEY_GRAVE, false)),
        '~' => Some((Key::KEY_GRAVE, true)),
        _ => None,
    }
}
