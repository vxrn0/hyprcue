use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use memmap2::MmapMut;
use serde_json::Value;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::wayland::MouseButton;

const BOX_SIZE: u32 = 96;
const TIP_X: f32 = 48.0;
const TIP_Y: f32 = 48.0;
const FRAME_MS: u64 = 12;
const CLICK_ANIM_MS: f32 = 340.0;
const IDLE_HOLD_MS: f32 = 1800.0;
const IDLE_FADE_MS: f32 = 450.0;

#[derive(Debug, Clone, Copy)]
enum OverlayCmd {
    Move {
        x: f64,
        y: f64,
        mon_x: i32,
        mon_y: i32,
        mon_w: i32,
        mon_h: i32,
    },
    Click {
        x: f64,
        y: f64,
        mon_x: i32,
        mon_y: i32,
        mon_w: i32,
        mon_h: i32,
        button: MouseButton,
    },
}

#[derive(Clone)]
pub struct AgentCursor {
    tx: Option<mpsc::Sender<OverlayCmd>>,
}

impl AgentCursor {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<OverlayCmd>();
        let spawned = std::thread::Builder::new()
            .name("hyprcue-agent-cursor".into())
            .spawn(move || {
                if let Ok(mut worker) = CursorWorker::connect() {
                    worker.run(rx);
                }
            });
        match spawned {
            Ok(_) => Self { tx: Some(tx) },
            Err(_) => Self { tx: None },
        }
    }

    pub fn move_to(&self, x: f64, y: f64, monitor_bounds: Option<(i32, i32, i32, i32)>) {
        let Some(tx) = &self.tx else { return };
        let (mon_x, mon_y, mon_w, mon_h) = monitor_bounds.unwrap_or((0, 0, 1920, 1080));
        let _ = tx.send(OverlayCmd::Move {
            x,
            y,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
        });
    }

    pub fn click(
        &self,
        x: f64,
        y: f64,
        monitor_bounds: Option<(i32, i32, i32, i32)>,
        button: MouseButton,
    ) {
        let Some(tx) = &self.tx else { return };
        let (mon_x, mon_y, mon_w, mon_h) = monitor_bounds.unwrap_or((0, 0, 1920, 1080));
        let _ = tx.send(OverlayCmd::Click {
            x,
            y,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            button,
        });
    }
}

struct CursorState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    configured_serial: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CursorState {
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
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                _ => {}
            }
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl Dispatch<$ty, ()> for CursorState {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as wayland_client::Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )+
    };
}

noop_dispatch!(
    wl_compositor::WlCompositor,
    wl_surface::WlSurface,
    wl_region::WlRegion,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_output::WlOutput,
    ZwlrLayerShellV1,
);

impl Dispatch<ZwlrLayerSurfaceV1, ()> for CursorState {
    fn event(
        state: &mut Self,
        surface: &ZwlrLayerSurfaceV1,
        event: <ZwlrLayerSurfaceV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Event::Configure {
            serial,
            ..
        } = event
        {
            surface.ack_configure(serial);
            state.configured_serial = Some(serial);
        }
    }
}

struct LiveSurface {
    surface: wl_surface::WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; 2],
    mmap: MmapMut,
    _file: File,
    frame_idx: usize,
    pos_x: f64,
    pos_y: f64,
    vel_x: f32,
    last_activity: Instant,
    click_started: Option<Instant>,
    click_rgb: [u8; 3],
    theme_primary: [u8; 3],
    theme_secondary: [u8; 3],
    theme_loaded_at: Instant,
}

impl LiveSurface {
    fn reposition(&mut self, x: f64, y: f64, mon_x: i32, mon_y: i32, mon_w: i32, mon_h: i32) {
        let dt_dx = (x - self.pos_x) as f32;
        // Blend horizontal velocity for subtle dynamic tilt during glides.
        self.vel_x = (self.vel_x * 0.65 + dt_dx * 0.35).clamp(-35.0, 35.0);
        self.pos_x = x;
        self.pos_y = y;

        let lx = (x - mon_x as f64) as f32;
        let ly = (y - mon_y as f64) as f32;
        let margin_left = (lx - TIP_X).round().clamp(-(BOX_SIZE as f32), mon_w as f32) as i32;
        let margin_top = (ly - TIP_Y).round().clamp(-(BOX_SIZE as f32), mon_h as f32) as i32;
        self.layer_surface.set_margin(margin_top, 0, 0, margin_left);
    }

    fn draw(&mut self, now: Instant) -> bool {
        let idle_ms = now.duration_since(self.last_activity).as_secs_f32() * 1000.0;
        let fade_alpha = if idle_ms <= IDLE_HOLD_MS {
            1.0
        } else {
            (1.0 - (idle_ms - IDLE_HOLD_MS) / IDLE_FADE_MS).clamp(0.0, 1.0)
        };
        if fade_alpha <= 0.005 {
            return false;
        }

        // Decay glide velocity gently toward 0.
        self.vel_x *= 0.82;

        // Click left-tilt (-34 deg CCW) + spring back to 0 deg + press scale dip.
        let (click_angle, click_scale, click_t) = if let Some(cs) = self.click_started {
            let ct = (now.duration_since(cs).as_secs_f32() * 1000.0) / CLICK_ANIM_MS;
            if ct >= 1.0 {
                self.click_started = None;
                (0.0, 1.0, None)
            } else {
                // Fast snap left to -34 deg (-0.60 rad), damped spring return to 0 deg.
                let snap = (ct / 0.10).min(1.0);
                let decay = (1.0 - ct).powf(1.85);
                let wobble = (ct * std::f32::consts::PI * 2.2).cos();
                let ang = -0.60_f32 * snap * decay * (0.72 + 0.28 * wobble);
                let scale = 1.0 - 0.16 * snap * (1.0 - ct).powi(2);
                (ang, scale, Some(ct))
            }
        } else {
            (0.0, 1.0, None)
        };

        let glide_angle = (self.vel_x * 0.011).clamp(-0.32, 0.32);
        let total_angle = glide_angle + click_angle;

        let idx = self.frame_idx & 1;
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let stride = (BOX_SIZE * 4) as usize;
        let buf_bytes = stride * BOX_SIZE as usize;
        let offset = idx * buf_bytes;
        let pixels = &mut self.mmap[offset..offset + buf_bytes];

        // Refresh matugen palette lazily every 2s so wallpaper changes apply live.
        if now.duration_since(self.theme_loaded_at) > Duration::from_secs(2) {
            let (p, s) = load_matugen_colors();
            self.theme_primary = p;
            self.theme_secondary = s;
            self.theme_loaded_at = now;
        }

        render_agent_cursor(
            pixels,
            BOX_SIZE,
            TIP_X,
            TIP_Y,
            total_angle,
            click_scale,
            fade_alpha,
            click_t,
            self.click_rgb,
            self.theme_primary,
            self.theme_secondary,
        );

        self.surface.attach(Some(&self.buffers[idx]), 0, 0);
        self.surface
            .damage_buffer(0, 0, BOX_SIZE as i32, BOX_SIZE as i32);
        self.surface.commit();
        true
    }

    fn destroy(self) {
        self.buffers[0].destroy();
        self.buffers[1].destroy();
        self.pool.destroy();
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

struct CursorWorker {
    conn: Connection,
    queue: wayland_client::EventQueue<CursorState>,
    qh: QueueHandle<CursorState>,
    state: CursorState,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: ZwlrLayerShellV1,
}

impl CursorWorker {
    fn connect() -> Result<Self, ()> {
        let conn = Connection::connect_to_env().map_err(|_| ())?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<CursorState>();
        let qh = queue.handle();
        let mut state = CursorState {
            compositor: None,
            shm: None,
            layer_shell: None,
            configured_serial: None,
        };
        let _registry = display.get_registry(&qh, ());
        queue.roundtrip(&mut state).map_err(|_| ())?;

        let compositor = state.compositor.clone().ok_or(())?;
        let shm = state.shm.clone().ok_or(())?;
        let layer_shell = state.layer_shell.clone().ok_or(())?;

        Ok(Self {
            conn,
            queue,
            qh,
            state,
            compositor,
            shm,
            layer_shell,
        })
    }

    fn spawn(&mut self, x: f64, y: f64, mon_x: i32, mon_y: i32, mon_w: i32, mon_h: i32) -> Option<LiveSurface> {
        let surface = self.compositor.create_surface(&self.qh, ());
        let empty_region = self.compositor.create_region(&self.qh, ());
        surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        let layer_surface = self.layer_shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "hyprcue-agent-cursor".into(),
            &self.qh,
            (),
        );
        layer_surface.set_size(BOX_SIZE, BOX_SIZE);
        layer_surface.set_anchor(Anchor::Top | Anchor::Left);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);

        let lx = (x - mon_x as f64) as f32;
        let ly = (y - mon_y as f64) as f32;
        let margin_left = (lx - TIP_X).round().clamp(-(BOX_SIZE as f32), mon_w as f32) as i32;
        let margin_top = (ly - TIP_Y).round().clamp(-(BOX_SIZE as f32), mon_h as f32) as i32;
        layer_surface.set_margin(margin_top, 0, 0, margin_left);

        self.state.configured_serial = None;
        surface.commit();
        if self.queue.roundtrip(&mut self.state).is_err() {
            layer_surface.destroy();
            surface.destroy();
            return None;
        }

        let stride = (BOX_SIZE * 4) as i32;
        let buf_size = (stride * BOX_SIZE as i32) as usize;
        let total_size = buf_size * 2;
        let (file, mmap) = create_shm_file(total_size)?;
        let pool = self
            .shm
            .create_pool(file.as_fd(), total_size as i32, &self.qh, ());
        let b0 = pool.create_buffer(
            0,
            BOX_SIZE as i32,
            BOX_SIZE as i32,
            stride,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        let b1 = pool.create_buffer(
            buf_size as i32,
            BOX_SIZE as i32,
            BOX_SIZE as i32,
            stride,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );

        let (theme_primary, theme_secondary) = load_matugen_colors();
        let now = Instant::now();
        Some(LiveSurface {
            surface,
            layer_surface,
            pool,
            buffers: [b0, b1],
            mmap,
            _file: file,
            frame_idx: 0,
            pos_x: x,
            pos_y: y,
            vel_x: 0.0,
            last_activity: now,
            click_started: None,
            click_rgb: theme_primary,
            theme_primary,
            theme_secondary,
            theme_loaded_at: now,
        })
    }

    fn apply(&mut self, live: &mut Option<LiveSurface>, cmd: OverlayCmd) {
        let now = Instant::now();
        match cmd {
            OverlayCmd::Move {
                x,
                y,
                mon_x,
                mon_y,
                mon_w,
                mon_h,
            } => {
                if let Some(s) = live.as_mut() {
                    s.reposition(x, y, mon_x, mon_y, mon_w, mon_h);
                    s.last_activity = now;
                } else {
                    *live = self.spawn(x, y, mon_x, mon_y, mon_w, mon_h);
                }
            }
            OverlayCmd::Click {
                x,
                y,
                mon_x,
                mon_y,
                mon_w,
                mon_h,
                button,
            } => {
                let (p, s) = load_matugen_colors();
                let rgb = match button {
                    MouseButton::Left => p,
                    MouseButton::Right => s,
                    MouseButton::Middle => [
                        ((p[0] as u16 + s[0] as u16) / 2) as u8,
                        ((p[1] as u16 + s[1] as u16) / 2) as u8,
                        ((p[2] as u16 + s[2] as u16) / 2) as u8,
                    ],
                };
                if live.is_none() {
                    *live = self.spawn(x, y, mon_x, mon_y, mon_w, mon_h);
                }
                if let Some(s_live) = live.as_mut() {
                    s_live.reposition(x, y, mon_x, mon_y, mon_w, mon_h);
                    s_live.last_activity = now;
                    s_live.click_started = Some(now);
                    s_live.click_rgb = rgb;
                    s_live.theme_primary = p;
                    s_live.theme_secondary = s;
                    s_live.theme_loaded_at = now;
                }
            }
        }
    }

    fn run(&mut self, rx: mpsc::Receiver<OverlayCmd>) {
        let mut live: Option<LiveSurface> = None;
        loop {
            if live.is_none() {
                match rx.recv() {
                    Ok(cmd) => self.apply(&mut live, cmd),
                    Err(_) => break,
                }
            } else {
                while let Ok(cmd) = rx.try_recv() {
                    self.apply(&mut live, cmd);
                }
            }

            if let Some(s) = live.as_mut()
                && !s.draw(Instant::now())
                && let Some(old) = live.take()
            {
                old.destroy();
            }

            let _ = self.conn.flush();
            let _ = self.queue.dispatch_pending(&mut self.state);

            if live.is_some() {
                std::thread::sleep(Duration::from_millis(FRAME_MS));
            }
        }

        if let Some(old) = live.take() {
            old.destroy();
        }
        let _ = self.conn.flush();
    }
}

fn create_shm_file(size: usize) -> Option<(File, MmapMut)> {
    let name = std::ffi::CString::new("hyprcue-cursor-shm").ok()?;
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut file = File::from(fd);
    file.set_len(size as u64).ok()?;
    let _ = file.flush();
    let mmap = unsafe { MmapMut::map_mut(&file).ok()? };
    Some((file, mmap))
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some([r, g, b])
}

fn load_matugen_colors() -> ([u8; 3], [u8; 3]) {
    let fallback = ([186, 207, 131], [160, 208, 199]);
    let Some(home) = std::env::var_os("HOME") else {
        return fallback;
    };
    let path = PathBuf::from(home).join(".local/state/quickshell/user/generated/colors.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return fallback;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return fallback;
    };
    let primary = v["primary"]
        .as_str()
        .and_then(parse_hex_rgb)
        .unwrap_or(fallback.0);
    let tertiary = v["tertiary"]
        .as_str()
        .and_then(parse_hex_rgb)
        .or_else(|| v["secondary"].as_str().and_then(parse_hex_rgb))
        .unwrap_or(fallback.1);
    (primary, tertiary)
}

#[allow(clippy::too_many_arguments)]
fn render_agent_cursor(
    buf: &mut [u8],
    size: u32,
    cx: f32,
    cy: f32,
    angle: f32,
    scale: f32,
    alpha: f32,
    click_t: Option<f32>,
    click_rgb: [u8; 3],
    theme_primary: [u8; 3],
    theme_secondary: [u8; 3],
) {
    buf.fill(0);

    // Subtle matugen click pulse ring around agent cursor tip.
    let (ring_radius, ring_half, ring_alpha_max) = if let Some(ct) = click_t {
        let ease = 1.0 - (1.0 - ct).powi(3);
        let r = 5.0 + ease * 25.0;
        let hs = 1.4 - 0.5 * ct;
        let a = (ct / 0.10).min(1.0) * (1.0 - ct).powf(1.45) * 0.88 * alpha;
        (r, hs, a)
    } else {
        (0.0, 0.0, 0.0)
    };

    // Bibata-Modern-Classic size-24 inspired rounded silhouette with tip near (0, 0).
    let p0 = (1.6_f32, 1.6_f32);
    let p1 = (1.6_f32, 20.6_f32);
    let p2 = (6.8_f32, 15.8_f32);
    let p3 = (14.4_f32, 15.2_f32);
    let corner_r = 2.0_f32;

    let (sin_a, cos_a) = (-angle).sin_cos();
    let inv_scale = 1.0 / scale.max(0.2);

    let cr = click_rgb[0] as f32;
    let cg = click_rgb[1] as f32;
    let cb = click_rgb[2] as f32;

    let pr = theme_primary[0] as f32;
    let pg = theme_primary[1] as f32;
    let pb = theme_primary[2] as f32;
    let sr = theme_secondary[0] as f32;
    let sg = theme_secondary[1] as f32;
    let sb = theme_secondary[2] as f32;

    // Deep Bibata-style black fill
    let fill_r = 12.0_f32;
    let fill_g = 12.0_f32;
    let fill_b = 14.0_f32;

    for y in 0..size {
        let dy = y as f32 + 0.5 - cy;
        let row_off = (y * size * 4) as usize;
        for x in 0..size {
            let dx = x as f32 + 0.5 - cx;
            let mut out_r = 0.0_f32;
            let mut out_g = 0.0_f32;
            let mut out_b = 0.0_f32;
            let mut out_a = 0.0_f32;

            // Expanding matugen click ring
            if ring_alpha_max > 0.002 {
                let dist = (dx * dx + dy * dy).sqrt();
                let ring_dist = (dist - ring_radius).abs();
                let cov = ((ring_half + 0.45 - ring_dist) / 1.2).clamp(0.0, 1.0);
                let a = cov * ring_alpha_max * 0.78;
                if a > 0.001 {
                    out_r = cr * a;
                    out_g = cg * a;
                    out_b = cb * a;
                    out_a = a;
                }
            }

            // Bibata-Modern-Classic body + crisp white rim + soft matugen gradient glow
            if dx.abs() < 36.0 && dy.abs() < 36.0 {
                let lx = (dx * cos_a - dy * sin_a) * inv_scale;
                let ly = (dx * sin_a + dy * cos_a) * inv_scale;
                let sd = arrow_sdf(lx, ly, p0, p1, p2, p3) - corner_r;

                // Soft outer matugen gradient aura (primary -> tertiary diagonally)
                let glow_t = ((lx + ly) / 28.0).clamp(0.0, 1.0);
                let gr = pr * (1.0 - glow_t) + sr * glow_t;
                let gg = pg * (1.0 - glow_t) + sg * glow_t;
                let gb = pb * (1.0 - glow_t) + sb * glow_t;
                let glow_a = ((7.5 - sd) / 7.5).clamp(0.0, 1.0).powi(2) * 0.62 * alpha;
                if glow_a > 0.001 {
                    let inv = 1.0 - glow_a;
                    out_r = gr * glow_a + out_r * inv;
                    out_g = gg * glow_a + out_g * inv;
                    out_b = gb * glow_a + out_b * inv;
                    out_a = glow_a + out_a * inv;
                }

                // Thin crisp matugen accent ring right outside the white border
                let rim_a = ((2.25 - sd) / 0.8).clamp(0.0, 1.0) * 0.92 * alpha;
                if rim_a > 0.001 {
                    let inv = 1.0 - rim_a;
                    out_r = gr * rim_a + out_r * inv;
                    out_g = gg * rim_a + out_g * inv;
                    out_b = gb * rim_a + out_b * inv;
                    out_a = rim_a + out_a * inv;
                }

                // Classic Bibata crisp white border
                let border_a = ((1.25 - sd) / 0.8).clamp(0.0, 1.0) * alpha;
                if border_a > 0.001 {
                    let inv = 1.0 - border_a;
                    out_r = 255.0 * border_a + out_r * inv;
                    out_g = 255.0 * border_a + out_g * inv;
                    out_b = 255.0 * border_a + out_b * inv;
                    out_a = border_a + out_a * inv;
                }

                // Classic Bibata black fill
                let fill_a = ((0.0 - sd) / 0.8).clamp(0.0, 1.0) * alpha;
                if fill_a > 0.001 {
                    let inv = 1.0 - fill_a;
                    out_r = fill_r * fill_a + out_r * inv;
                    out_g = fill_g * fill_a + out_g * inv;
                    out_b = fill_b * fill_a + out_b * inv;
                    out_a = fill_a + out_a * inv;
                }
            }

            if out_a <= 0.002 {
                continue;
            }
            let off = row_off + (x * 4) as usize;
            buf[off] = out_b.round().clamp(0.0, 255.0) as u8;
            buf[off + 1] = out_g.round().clamp(0.0, 255.0) as u8;
            buf[off + 2] = out_r.round().clamp(0.0, 255.0) as u8;
            buf[off + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let abx = b.0 - a.0;
    let aby = b.1 - a.1;
    let apx = px - a.0;
    let apy = py - a.1;
    let len2 = abx * abx + aby * aby;
    let t = if len2 > 0.0 {
        ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = apx - abx * t;
    let dy = apy - aby * t;
    (dx * dx + dy * dy).sqrt()
}

fn point_in_tri(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let cross = |u: (f32, f32), v: (f32, f32)| (u.0 - px) * (v.1 - py) - (u.1 - py) * (v.0 - px);
    let d1 = cross(a, b);
    let d2 = cross(b, c);
    let d3 = cross(c, a);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

fn arrow_sdf(
    px: f32,
    py: f32,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
) -> f32 {
    let d = seg_dist(px, py, p0, p1)
        .min(seg_dist(px, py, p1, p2))
        .min(seg_dist(px, py, p2, p3))
        .min(seg_dist(px, py, p3, p0));
    let inside = point_in_tri(px, py, p0, p1, p2) || point_in_tri(px, py, p0, p2, p3);
    if inside { -d } else { d }
}
