use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::sync::{mpsc, oneshot};
use wayland_client::protocol::wl_pointer::{Axis, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::hypr;
use crate::overlay::AgentCursor;

// Linux evdev button codes
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

// XKB modifier mask bits
const MOD_SHIFT: u32 = 1 << 0;
const MOD_CTRL: u32 = 1 << 2;
const MOD_ALT: u32 = 1 << 3;
const MOD_SUPER: u32 = 1 << 6;

#[derive(Debug, Clone, Copy)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "left" | "" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            other => Err(anyhow!("unknown mouse button `{other}` (use left/right/middle)")),
        }
    }

    fn evdev(self) -> u32 {
        match self {
            Self::Left => BTN_LEFT,
            Self::Right => BTN_RIGHT,
            Self::Middle => BTN_MIDDLE,
        }
    }
}

enum InputCmd {
    MotionAbs {
        x: u32,
        y: u32,
        extent_w: u32,
        extent_h: u32,
    },
    Nudge,
    Button {
        button: u32,
        pressed: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    TypeText {
        text: String,
    },
    KeyCombo {
        combo: String,
    },
}

struct InputRequest {
    cmd: InputCmd,
    reply: oneshot::Sender<Result<()>>,
}

#[derive(Clone)]
pub struct WaylandInput {
    tx: mpsc::UnboundedSender<InputRequest>,
    overlay: AgentCursor,
    agent_pos: std::sync::Arc<std::sync::Mutex<Option<(f64, f64)>>>,
}

impl WaylandInput {
    pub fn start() -> Result<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<InputRequest>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        std::thread::Builder::new()
            .name("hyprcue-wl-input".into())
            .spawn(move || {
                let mut worker = match WaylandWorker::connect() {
                    Ok(w) => {
                        let _ = ready_tx.send(Ok(()));
                        w
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while let Some(req) = rx.blocking_recv() {
                    let res = worker.handle(req.cmd);
                    let _ = req.reply.send(res);
                }
            })
            .context("spawn wayland input thread")?;

        ready_rx
            .recv()
            .context("wayland input thread exited during init")??;
        let overlay = AgentCursor::start();
        Ok(Self {
            tx,
            overlay,
            agent_pos: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    async fn send(&self, cmd: InputCmd) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(InputRequest {
                cmd,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("wayland input thread is gone"))?;
        reply_rx.await.context("wayland input reply dropped")?
    }

    /// Move the agent's own overlay cursor smoothly along a cubic Bezier curve with ease-in-out timing.
    /// Leaves the user's real hardware cursor untouched so the agent has a separate visible cursor.
    pub async fn move_to(&self, target_x: f64, target_y: f64, smooth: bool) -> Result<()> {
        let (x0, y0) = {
            let saved = *self.agent_pos.lock().unwrap();
            match saved {
                Some(p) => p,
                None => {
                    let [sx, sy] = hypr::cursor_pos().await.unwrap_or([target_x as i32, target_y as i32]);
                    (sx as f64, sy as f64)
                }
            }
        };
        let mon_bounds = monitor_bounds_at(target_x, target_y).await;
        let dx = target_x - x0;
        let dy = target_y - y0;
        let dist = dx.hypot(dy);

        if !smooth || dist < 3.0 {
            self.overlay.move_to(target_x, target_y, mon_bounds);
            *self.agent_pos.lock().unwrap() = Some((target_x, target_y));
            return Ok(());
        }

        // Fast, human-like duration: 90ms for short moves up to 280ms for cross-screen moves.
        let duration_ms = (80.0 + dist * 0.14).clamp(90.0, 280.0);
        let steps = ((duration_ms / 10.0).round() as usize).clamp(10, 34);
        let step_dt = Duration::from_secs_f64(duration_ms / 1000.0 / steps as f64);

        // Slight perpendicular bow for a natural arc (capped at 28px).
        let bow = (dist * 0.08).min(28.0);
        let nx = -dy / dist;
        let ny = dx / dist;
        let cx1 = x0 + dx * 0.30 + nx * bow * 0.6;
        let cy1 = y0 + dy * 0.30 + ny * bow * 0.6;
        let cx2 = x0 + dx * 0.72 + nx * bow * 0.3;
        let cy2 = y0 + dy * 0.72 + ny * bow * 0.3;

        for i in 1..=steps {
            let t_lin = i as f64 / steps as f64;
            let t = if t_lin < 0.5 {
                4.0 * t_lin * t_lin * t_lin
            } else {
                1.0 - (-2.0 * t_lin + 2.0).powi(3) / 2.0
            };
            let u = 1.0 - t;
            let px = u * u * u * x0
                + 3.0 * u * u * t * cx1
                + 3.0 * u * t * t * cx2
                + t * t * t * target_x;
            let py = u * u * u * y0
                + 3.0 * u * u * t * cy1
                + 3.0 * u * t * t * cy2
                + t * t * t * target_y;

            let step_start = Instant::now();
            self.overlay.move_to(px, py, mon_bounds);
            *self.agent_pos.lock().unwrap() = Some((px, py));

            if i < steps {
                let elapsed = step_start.elapsed();
                if elapsed < step_dt {
                    tokio::time::sleep(step_dt - elapsed).await;
                }
            }
        }
        Ok(())
    }

    async fn warp_real(&self, x: f64, y: f64) -> Result<()> {
        let snap = hypr::desktop_snapshot().await?;
        if snap.monitors.len() == 1
            && snap.monitors[0].x == 0
            && snap.monitors[0].y == 0
            && snap.monitors[0].width > 0
            && snap.monitors[0].height > 0
        {
            let m = &snap.monitors[0];
            let lw = (m.width as f64 / m.scale).round().max(1.0) as u32;
            let lh = (m.height as f64 / m.scale).round().max(1.0) as u32;
            let xi = (x.round() as i64).clamp(0, lw as i64) as u32;
            let yi = (y.round() as i64).clamp(0, lh as i64) as u32;
            self.send(InputCmd::MotionAbs {
                x: xi,
                y: yi,
                extent_w: lw,
                extent_h: lh,
            })
            .await
        } else {
            let xi = x.round() as i32;
            let yi = y.round() as i32;
            hypr::dispatch("movecursor", &format!("{xi} {yi}")).await?;
            let _ = self.send(InputCmd::Nudge).await;
            Ok(())
        }
    }

    pub async fn click(
        &self,
        x: Option<f64>,
        y: Option<f64>,
        button: MouseButton,
        count: u8,
        smooth: bool,
    ) -> Result<()> {
        let saved_human = hypr::cursor_pos().await.ok();
        let (rx, ry) = if let (Some(tx), Some(ty)) = (x, y) {
            self.move_to(tx, ty, smooth).await?;
            (tx, ty)
        } else if let Some(p) = *self.agent_pos.lock().unwrap() {
            p
        } else {
            let [cx, cy] = saved_human.unwrap_or([0, 0]);
            (cx as f64, cy as f64)
        };
        let mon_bounds = monitor_bounds_at(rx, ry).await;
        let code = button.evdev();

        // Briefly place the real pointer to deliver the click, then restore it
        // so the user's cursor stays separate from the agent's tilted overlay cursor.
        self.warp_real(rx, ry).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;

        for i in 0..count.max(1) {
            self.overlay.click(rx, ry, mon_bounds, button);
            self.send(InputCmd::Button {
                button: code,
                pressed: true,
            })
            .await?;
            tokio::time::sleep(Duration::from_millis(16)).await;
            self.send(InputCmd::Button {
                button: code,
                pressed: false,
            })
            .await?;
            if i + 1 < count {
                tokio::time::sleep(Duration::from_millis(45)).await;
            }
        }

        if let Some([hx, hy]) = saved_human {
            let dist = (hx as f64 - rx).hypot(hy as f64 - ry);
            if dist > 6.0 {
                let _ = self.warp_real(hx as f64, hy as f64).await;
            }
        }
        Ok(())
    }

    pub async fn drag(
        &self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        button: MouseButton,
    ) -> Result<()> {
        self.move_to(x1, y1, true).await?;
        self.warp_real(x1, y1).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let start_mon = monitor_bounds_at(x1, y1).await;
        self.overlay.click(x1, y1, start_mon, button);
        let code = button.evdev();
        self.send(InputCmd::Button {
            button: code,
            pressed: true,
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(45)).await;
        let move_res = self.move_to(x2, y2, true).await;
        let warp_res = self.warp_real(x2, y2).await;
        tokio::time::sleep(Duration::from_millis(45)).await;
        let end_mon = monitor_bounds_at(x2, y2).await;
        self.overlay.click(x2, y2, end_mon, button);
        let up_res = self
            .send(InputCmd::Button {
                button: code,
                pressed: false,
            })
            .await;
        move_res?;
        warp_res?;
        up_res
    }

    pub async fn scroll(&self, x: Option<f64>, y: Option<f64>, dx: f64, dy: f64) -> Result<()> {
        let saved_human = hypr::cursor_pos().await.ok();
        let target = if let (Some(tx), Some(ty)) = (x, y) {
            self.move_to(tx, ty, true).await?;
            Some((tx, ty))
        } else {
            *self.agent_pos.lock().unwrap()
        };
        if let Some((tx, ty)) = target {
            self.warp_real(tx, ty).await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        let res = self.send(InputCmd::Scroll { dx, dy }).await;
        if let (Some((tx, ty)), Some([hx, hy])) = (target, saved_human)
            && (hx as f64 - tx).hypot(hy as f64 - ty) > 6.0
        {
            let _ = self.warp_real(hx as f64, hy as f64).await;
        }
        res
    }

    pub async fn type_text(&self, text: &str) -> Result<()> {
        self.send(InputCmd::TypeText {
            text: text.to_string(),
        })
        .await
    }

    pub async fn key_combo(&self, combo: &str) -> Result<()> {
        self.send(InputCmd::KeyCombo {
            combo: combo.to_string(),
        })
        .await
    }
}

struct WlState {
    seat: Option<wl_seat::WlSeat>,
    vp_mgr: Option<ZwlrVirtualPointerManagerV1>,
    vk_mgr: Option<ZwpVirtualKeyboardManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" if state.vp_mgr.is_none() => {
                    state.vp_mgr = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" if state.vk_mgr.is_none() => {
                    state.vk_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for WlState {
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

impl Dispatch<ZwlrVirtualPointerV1, ()> for WlState {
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

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for WlState {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

struct WaylandWorker {
    conn: Connection,
    queue: wayland_client::EventQueue<WlState>,
    state: WlState,
    vp: ZwlrVirtualPointerV1,
    vk: ZwpVirtualKeyboardV1,
    epoch: Instant,
}

impl WaylandWorker {
    fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env().context("connect to Wayland display")?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<WlState>();
        let qh = queue.handle();
        let mut state = WlState {
            seat: None,
            vp_mgr: None,
            vk_mgr: None,
        };
        let _registry = display.get_registry(&qh, ());
        queue.roundtrip(&mut state).context("wayland roundtrip")?;

        let seat = state
            .seat
            .clone()
            .ok_or_else(|| anyhow!("Wayland compositor exposes no wl_seat"))?;
        let vp_mgr = state
            .vp_mgr
            .clone()
            .ok_or_else(|| anyhow!("Wayland compositor exposes no zwlr_virtual_pointer_manager_v1"))?;
        let vk_mgr = state
            .vk_mgr
            .clone()
            .ok_or_else(|| anyhow!("Wayland compositor exposes no zwp_virtual_keyboard_manager_v1"))?;

        let vp = vp_mgr.create_virtual_pointer(Some(&seat), &qh, ());
        let vk = vk_mgr.create_virtual_keyboard(&seat, &qh, ());
        queue.roundtrip(&mut state)?;

        Ok(Self {
            conn,
            queue,
            state,
            vp,
            vk,
            epoch: Instant::now(),
        })
    }

    fn ts(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn flush(&mut self) -> Result<()> {
        self.conn.flush()?;
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    fn handle(&mut self, cmd: InputCmd) -> Result<()> {
        match cmd {
            InputCmd::MotionAbs {
                x,
                y,
                extent_w,
                extent_h,
            } => {
                self.vp.motion_absolute(self.ts(), x, y, extent_w, extent_h);
                self.vp.frame();
                self.conn.flush()?;
                Ok(())
            }
            InputCmd::Nudge => {
                let t = self.ts();
                self.vp.motion(t, 1.0, 0.0);
                self.vp.frame();
                self.vp.motion(t + 1, -1.0, 0.0);
                self.vp.frame();
                self.conn.flush()?;
                Ok(())
            }
            InputCmd::Button { button, pressed } => {
                let st = if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                self.vp.button(self.ts(), button, st);
                self.vp.frame();
                self.flush()
            }
            InputCmd::Scroll { dx, dy } => {
                let t = self.ts();
                if dy.abs() > f64::EPSILON {
                    let steps = (dy.abs().round() as i32).max(1);
                    let sign = if dy > 0.0 { 1.0 } else { -1.0 };
                    for _ in 0..steps {
                        self.vp.axis_discrete(
                            t,
                            Axis::VerticalScroll,
                            sign * 15.0,
                            sign as i32,
                        );
                        self.vp.frame();
                    }
                }
                if dx.abs() > f64::EPSILON {
                    let steps = (dx.abs().round() as i32).max(1);
                    let sign = if dx > 0.0 { 1.0 } else { -1.0 };
                    for _ in 0..steps {
                        self.vp.axis_discrete(
                            t,
                            Axis::HorizontalScroll,
                            sign * 15.0,
                            sign as i32,
                        );
                        self.vp.frame();
                    }
                }
                self.flush()
            }
            InputCmd::TypeText { text } => self.type_text(&text),
            InputCmd::KeyCombo { combo } => self.key_combo(&combo),
        }
    }

    fn upload_keymap(&mut self, syms: &[String]) -> Result<()> {
        let mut km = String::with_capacity(1024 + syms.len() * 40);
        km.push_str(
            "xkb_keymap {\n\
             xkb_keycodes \"evdev\" {\n\
             \tminimum = 8;\n\
             \tmaximum = 255;\n",
        );
        for i in 0..syms.len() {
            let code = 9 + i;
            km.push_str(&format!("\t<K{i}> = {code};\n"));
        }
        km.push_str(
            "};\n\
             xkb_types \"complete\" { include \"complete\" };\n\
             xkb_compatibility \"complete\" { include \"complete\" };\n\
             xkb_symbols \"custom\" {\n",
        );
        for (i, sym) in syms.iter().enumerate() {
            km.push_str(&format!("\tkey <K{i}> {{ [ {sym} ] }};\n"));
        }
        km.push_str("};\n};\n");

        let bytes = km.as_bytes();
        let fd = create_memfd("hyprcue-keymap", bytes)?;
        self.vk.keymap(1, fd.as_fd(), bytes.len() as u32);
        self.flush()
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        // Build a compact per-call keymap (max 240 unique chars per chunk).
        let chars: Vec<char> = text.chars().collect();
        let mut idx = 0;
        while idx < chars.len() {
            let mut syms: Vec<String> = Vec::new();
            let mut map: HashMap<char, u32> = HashMap::new();
            let mut chunk_codes: Vec<u32> = Vec::new();

            while idx < chars.len() {
                let ch = chars[idx];
                let code = if let Some(&c) = map.get(&ch) {
                    c
                } else {
                    if syms.len() >= 200 {
                        break;
                    }
                    let c = (syms.len() as u32) + 1; // evdev keycode (XKB = evdev + 8)
                    syms.push(char_to_keysym(ch));
                    map.insert(ch, c);
                    c
                };
                chunk_codes.push(code);
                idx += 1;
            }

            self.upload_keymap(&syms)?;
            self.vk.modifiers(0, 0, 0, 0);
            for code in chunk_codes {
                self.vk.key(self.ts(), code, 1);
                self.vk.key(self.ts(), code, 0);
            }
            self.flush()?;
        }
        Ok(())
    }

    fn key_combo(&mut self, combo: &str) -> Result<()> {
        let mut mods: u32 = 0;
        let mut key_sym: Option<String> = None;

        for raw in combo.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match raw.to_lowercase().as_str() {
                "ctrl" | "control" => mods |= MOD_CTRL,
                "shift" => mods |= MOD_SHIFT,
                "alt" => mods |= MOD_ALT,
                "super" | "meta" | "win" | "cmd" => mods |= MOD_SUPER,
                _ => {
                    key_sym = Some(named_to_keysym(raw));
                }
            }
        }

        let sym = key_sym.ok_or_else(|| anyhow!("key combo `{combo}` has no key"))?;
        self.upload_keymap(&[sym])?;
        self.vk.modifiers(mods, 0, 0, 0);
        self.vk.key(self.ts(), 1, 1);
        std::thread::sleep(Duration::from_millis(12));
        self.vk.key(self.ts(), 1, 0);
        self.vk.modifiers(0, 0, 0, 0);
        self.flush()
    }
}

fn char_to_keysym(ch: char) -> String {
    match ch {
        '\n' | '\r' => "Return".to_string(),
        '\t' => "Tab".to_string(),
        ' ' => "space".to_string(),
        c => format!("U{:04X}", c as u32),
    }
}

fn named_to_keysym(name: &str) -> String {
    match name.to_lowercase().as_str() {
        "enter" | "return" => "Return".to_string(),
        "esc" | "escape" => "Escape".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "space".to_string(),
        "backspace" => "BackSpace".to_string(),
        "delete" | "del" => "Delete".to_string(),
        "insert" => "Insert".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "pgup" | "pageup" => "Page_Up".to_string(),
        "pgdn" | "pagedown" => "Page_Down".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        other if other.starts_with('f') && other[1..].parse::<u8>().is_ok() => {
            other.to_uppercase()
        }
        _ if name.chars().count() == 1 => {
            let ch = name.chars().next().unwrap();
            char_to_keysym(ch)
        }
        _ => name.to_string(),
    }
}

async fn monitor_bounds_at(x: f64, y: f64) -> Option<(i32, i32, i32, i32)> {
    let snap = hypr::desktop_snapshot().await.ok()?;
    let pick = snap
        .monitors
        .iter()
        .find(|m| {
            let lw = (m.width as f64 / m.scale.max(0.1)).round();
            let lh = (m.height as f64 / m.scale.max(0.1)).round();
            x >= m.x as f64 && x < m.x as f64 + lw && y >= m.y as f64 && y < m.y as f64 + lh
        })
        .or_else(|| snap.monitors.iter().find(|m| m.focused))
        .or_else(|| snap.monitors.first())?;
    let lw = (pick.width as f64 / pick.scale.max(0.1)).round() as i32;
    let lh = (pick.height as f64 / pick.scale.max(0.1)).round() as i32;
    Some((pick.x, pick.y, lw.max(1), lh.max(1)))
}

fn create_memfd(name: &str, data: &[u8]) -> Result<OwnedFd> {
    let cname = std::ffi::CString::new(name)?;
    let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(anyhow!("memfd_create failed: {}", std::io::Error::last_os_error()));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut file = std::fs::File::from(fd);
    file.write_all(data)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(OwnedFd::from(file))
}
