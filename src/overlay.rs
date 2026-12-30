use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use memmap2::MmapMut;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::wayland::MouseButton;

const BOX_SIZE: u32 = 88;
const DURATION_MS: f32 = 280.0;
const FRAME_MS: u64 = 16;

#[derive(Debug, Clone, Copy)]
struct RippleRequest {
    x: f64,
    y: f64,
    mon_x: i32,
    mon_y: i32,
    mon_w: i32,
    mon_h: i32,
    rgb: [u8; 3],
}

#[derive(Clone)]
pub struct ClickOverlay {
    tx: Option<mpsc::Sender<RippleRequest>>,
}

impl ClickOverlay {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<RippleRequest>();
        let spawned = std::thread::Builder::new()
            .name("hyprcue-overlay".into())
            .spawn(move || {
                if let Ok(mut worker) = OverlayWorker::connect() {
                    worker.run(rx);
                }
            });
        match spawned {
            Ok(_) => Self { tx: Some(tx) },
            Err(_) => Self { tx: None },
        }
    }

    pub fn ripple(
        &self,
        x: f64,
        y: f64,
        monitor_bounds: Option<(i32, i32, i32, i32)>,
        button: MouseButton,
    ) {
        let Some(tx) = &self.tx else { return };
        let (mon_x, mon_y, mon_w, mon_h) = monitor_bounds.unwrap_or((0, 0, 10000, 10000));
        let rgb = match button {
            MouseButton::Left => [96, 175, 255],
            MouseButton::Right => [255, 176, 72],
            MouseButton::Middle => [192, 132, 252],
        };
        let _ = tx.send(RippleRequest {
            x,
            y,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            rgb,
        });
    }
}

struct OverlayState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    configured_serial: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for OverlayState {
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
                    state.compositor = Some(registry.bind(name, version.min(5), qh, ()));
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
    ($($ty:ty),* $(,)?) => {
        $(
            impl Dispatch<$ty, ()> for OverlayState {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as wayland_client::Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )*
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

impl Dispatch<ZwlrLayerSurfaceV1, ()> for OverlayState {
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

struct ActiveRipple {
    surface: wl_surface::WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; 2],
    mmap: MmapMut,
    _file: File,
    frame_idx: usize,
    cx: f32,
    cy: f32,
    rgb: [u8; 3],
    started: Instant,
}

impl ActiveRipple {
    fn draw(&mut self, progress: f32) {
        let idx = self.frame_idx & 1;
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let stride = (BOX_SIZE * 4) as usize;
        let buf_bytes = stride * BOX_SIZE as usize;
        let offset = idx * buf_bytes;
        let pixels = &mut self.mmap[offset..offset + buf_bytes];

        render_ripple_frame(pixels, BOX_SIZE, self.cx, self.cy, progress, self.rgb);

        self.surface.attach(Some(&self.buffers[idx]), 0, 0);
        self.surface
            .damage_buffer(0, 0, BOX_SIZE as i32, BOX_SIZE as i32);
        self.surface.commit();
    }

    fn destroy(self) {
        self.buffers[0].destroy();
        self.buffers[1].destroy();
        self.pool.destroy();
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

struct OverlayWorker {
    conn: Connection,
    queue: wayland_client::EventQueue<OverlayState>,
    qh: QueueHandle<OverlayState>,
    state: OverlayState,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: ZwlrLayerShellV1,
}

impl OverlayWorker {
    fn connect() -> Result<Self, ()> {
        let conn = Connection::connect_to_env().map_err(|_| ())?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<OverlayState>();
        let qh = queue.handle();
        let mut state = OverlayState {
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

    fn spawn_ripple(&mut self, req: RippleRequest) -> Option<ActiveRipple> {
        let lx = (req.x - req.mon_x as f64) as f32;
        let ly = (req.y - req.mon_y as f64) as f32;
        let half = (BOX_SIZE as f32) * 0.5;
        let max_left = (req.mon_w - BOX_SIZE as i32).max(0);
        let max_top = (req.mon_h - BOX_SIZE as i32).max(0);
        let margin_left = ((lx - half).round() as i32).clamp(0, max_left);
        let margin_top = ((ly - half).round() as i32).clamp(0, max_top);
        let cx = lx - margin_left as f32;
        let cy = ly - margin_top as f32;

        let surface = self.compositor.create_surface(&self.qh, ());
        let empty_region = self.compositor.create_region(&self.qh, ());
        surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        let layer_surface = self.layer_shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "hyprcue-ripple".into(),
            &self.qh,
            (),
        );
        layer_surface.set_size(BOX_SIZE, BOX_SIZE);
        layer_surface.set_anchor(Anchor::Top | Anchor::Left);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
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

        Some(ActiveRipple {
            surface,
            layer_surface,
            pool,
            buffers: [b0, b1],
            mmap,
            _file: file,
            frame_idx: 0,
            cx,
            cy,
            rgb: req.rgb,
            started: Instant::now(),
        })
    }

    fn run(&mut self, rx: mpsc::Receiver<RippleRequest>) {
        let mut active: Vec<ActiveRipple> = Vec::new();
        loop {
            if active.is_empty() {
                match rx.recv() {
                    Ok(req) => {
                        if let Some(r) = self.spawn_ripple(req) {
                            active.push(r);
                        }
                    }
                    Err(_) => break,
                }
            } else {
                while let Ok(req) = rx.try_recv() {
                    if active.len() >= 6 {
                        active.remove(0).destroy();
                    }
                    if let Some(r) = self.spawn_ripple(req) {
                        active.push(r);
                    }
                }
            }

            let now = Instant::now();
            let mut i = 0;
            while i < active.len() {
                let elapsed_ms = now.duration_since(active[i].started).as_secs_f32() * 1000.0;
                let progress = elapsed_ms / DURATION_MS;
                if progress >= 1.0 {
                    active.remove(i).destroy();
                } else {
                    active[i].draw(progress);
                    i += 1;
                }
            }

            let _ = self.conn.flush();
            let _ = self.queue.dispatch_pending(&mut self.state);

            if !active.is_empty() {
                std::thread::sleep(Duration::from_millis(FRAME_MS));
            }
        }

        for r in active {
            r.destroy();
        }
        let _ = self.conn.flush();
    }
}

fn create_shm_file(size: usize) -> Option<(File, MmapMut)> {
    let name = std::ffi::CString::new("hyprcue-ripple-shm").ok()?;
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

/// Renders an antialiased expanding click ring + subtle center flash into premultiplied ARGB8888.
fn render_ripple_frame(
    buf: &mut [u8],
    size: u32,
    cx: f32,
    cy: f32,
    t: f32,
    rgb: [u8; 3],
) {
    buf.fill(0);

    let t = t.clamp(0.0, 1.0);
    // Cubic ease-out for expansion
    let ease = 1.0 - (1.0 - t).powi(3);
    let radius = 4.5 + ease * 27.5;
    let half_stroke = 1.35 - 0.55 * t;
    let fade_in = (t / 0.10).min(1.0);
    let fade_out = (1.0 - t).powf(1.55);
    let ring_alpha_max = fade_in * fade_out * 0.88;

    // Brief center dot flash for first 45% of animation
    let dot_t = (t / 0.45).min(1.0);
    let dot_radius = 4.2 * (1.0 - 0.45 * dot_t);
    let dot_alpha_max = if t < 0.45 {
        (1.0 - dot_t).powi(2) * 0.55
    } else {
        0.0
    };

    let cr = rgb[0] as f32;
    let cg = rgb[1] as f32;
    let cb = rgb[2] as f32;

    for y in 0..size {
        let dy = y as f32 + 0.5 - cy;
        let row_off = (y * size * 4) as usize;
        for x in 0..size {
            let dx = x as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();

            // Main colored ring with 1.1px AA feather
            let ring_dist = (dist - radius).abs();
            let ring_cov = ((half_stroke + 0.7 - ring_dist) / 1.1).clamp(0.0, 1.0);
            let ring_a = ring_cov * ring_alpha_max;

            // Subtle dark halo behind ring so it stays visible on bright white backgrounds
            let halo_cov = ((half_stroke + 1.8 - ring_dist) / 1.4).clamp(0.0, 1.0);
            let halo_a = halo_cov * ring_alpha_max * 0.30;

            // Center dot
            let dot_cov = if dot_alpha_max > 0.001 {
                ((dot_radius + 0.6 - dist) / 1.1).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dot_a = dot_cov * dot_alpha_max;

            // Composite: colored ring+dot over dark halo (premultiplied alpha)
            let fg_a = (ring_a + dot_a * (1.0 - ring_a)).clamp(0.0, 1.0);
            let out_a = (fg_a + halo_a * (1.0 - fg_a)).clamp(0.0, 1.0);
            if out_a <= 0.002 {
                continue;
            }

            let out_r = (cr * fg_a).round().clamp(0.0, 255.0) as u8;
            let out_g = (cg * fg_a).round().clamp(0.0, 255.0) as u8;
            let out_b = (cb * fg_a).round().clamp(0.0, 255.0) as u8;
            let out_a_u8 = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;

            let off = row_off + (x * 4) as usize;
            // Wayland ARGB8888 on little-endian is [B, G, R, A]
            buf[off] = out_b;
            buf[off + 1] = out_g;
            buf[off + 2] = out_r;
            buf[off + 3] = out_a_u8;
        }
    }
}
