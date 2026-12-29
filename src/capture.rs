use std::io::Cursor;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageFormat, Rgb, RgbImage};
use memmap2::MmapMut;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use crate::hypr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureMeta {
    pub origin: [i32; 2],
    pub logical_size: [u32; 2],
    pub image_size: [u32; 2],
    pub scale: f64,
    pub bytes: usize,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureOutput {
    pub changed: bool,
    pub meta: CaptureMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpeg_base64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub cx: i32,
    pub cy: i32,
    pub conf: i32,
}

struct LastFrame {
    output_name: String,
    origin: [i32; 2],
    scale: f64,
    rgb: RgbImage,
}

pub struct CaptureEngine {
    last: Mutex<Option<LastFrame>>,
}

impl CaptureEngine {
    pub fn new() -> Self {
        Self {
            last: Mutex::new(None),
        }
    }

    pub async fn capture(
        &self,
        diff_only: bool,
        region: Option<[i32; 4]>,
        quality: u8,
        max_width: u32,
    ) -> Result<CaptureOutput> {
        let snap = hypr::desktop_snapshot().await?;
        let mon = snap
            .monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| snap.monitors.first())
            .ok_or_else(|| anyhow!("no monitors reported by Hyprland"))?
            .clone();

        let mon_name = mon.name.clone();
        let rgb = tokio::task::spawn_blocking(move || grab_output_rgb(&mon_name))
            .await
            .context("screencopy task panicked")??;

        let full_w = rgb.width();
        let full_h = rgb.height();
        let mon_scale = mon.scale.max(0.1);

        // Explicit region crop (logical coords -> output pixel coords)
        if let Some([rx, ry, rw, rh]) = region {
            let px = (((rx - mon.x) as f64) * mon_scale).round().max(0.0) as u32;
            let py = (((ry - mon.y) as f64) * mon_scale).round().max(0.0) as u32;
            let pw = ((rw as f64) * mon_scale).round().max(1.0) as u32;
            let ph = ((rh as f64) * mon_scale).round().max(1.0) as u32;
            let cx = px.min(full_w.saturating_sub(1));
            let cy = py.min(full_h.saturating_sub(1));
            let cw = pw.min(full_w.saturating_sub(cx)).max(1);
            let ch = ph.min(full_h.saturating_sub(cy)).max(1);
            let cropped = image::imageops::crop_imm(&rgb, cx, cy, cw, ch).to_image();
            let (encoded, iw, ih, scale) = encode_jpeg(&cropped, quality, max_width, mon_scale)?;
            return Ok(CaptureOutput {
                changed: true,
                meta: CaptureMeta {
                    origin: [
                        mon.x + (cx as f64 / mon_scale).round() as i32,
                        mon.y + (cy as f64 / mon_scale).round() as i32,
                    ],
                    logical_size: [
                        (cw as f64 / mon_scale).round() as u32,
                        (ch as f64 / mon_scale).round() as u32,
                    ],
                    image_size: [iw, ih],
                    scale,
                    bytes: encoded.len(),
                    mode: "region".to_string(),
                    changed_pct: None,
                },
                jpeg_base64: Some(B64.encode(&encoded)),
            });
        }

        // Diff mode: compare against cached frame in RAM to avoid sending redundant images.
        let mut guard = self.last.lock().unwrap();
        if diff_only {
            if let Some(prev) = guard.as_ref() {
                if prev.output_name == mon.name
                    && prev.rgb.width() == full_w
                    && prev.rgb.height() == full_h
                {
                    let (changed_px, rect) = diff_frames(&prev.rgb, &rgb);
                    let total_px = (full_w as usize * full_h as usize).max(1);
                    let pct = (changed_px as f64 / total_px as f64) * 100.0;

                    if changed_px < 16 {
                        return Ok(CaptureOutput {
                            changed: false,
                            meta: CaptureMeta {
                                origin: [mon.x, mon.y],
                                logical_size: [
                                    (full_w as f64 / mon_scale).round() as u32,
                                    (full_h as f64 / mon_scale).round() as u32,
                                ],
                                image_size: [0, 0],
                                scale: mon_scale,
                                bytes: 0,
                                mode: "unchanged".to_string(),
                                changed_pct: Some(0.0),
                            },
                            jpeg_base64: None,
                        });
                    }

                    if let Some((min_x, min_y, max_x, max_y)) = rect {
                        let pad = 16u32;
                        let x0 = min_x.saturating_sub(pad);
                        let y0 = min_y.saturating_sub(pad);
                        let x1 = (max_x + pad).min(full_w - 1);
                        let y1 = (max_y + pad).min(full_h - 1);
                        let cw = x1 - x0 + 1;
                        let ch = y1 - y0 + 1;
                        let rect_area = cw as usize * ch as usize;

                        // Update cached frame before returning.
                        *guard = Some(LastFrame {
                            output_name: mon.name.clone(),
                            origin: [mon.x, mon.y],
                            scale: mon_scale,
                            rgb: rgb.clone(),
                        });

                        if (rect_area as f64) < (total_px as f64 * 0.45) {
                            let cropped =
                                image::imageops::crop_imm(&rgb, x0, y0, cw, ch).to_image();
                            let (encoded, iw, ih, scale) =
                                encode_jpeg(&cropped, quality, max_width, mon_scale)?;
                            return Ok(CaptureOutput {
                                changed: true,
                                meta: CaptureMeta {
                                    origin: [
                                        mon.x + (x0 as f64 / mon_scale).round() as i32,
                                        mon.y + (y0 as f64 / mon_scale).round() as i32,
                                    ],
                                    logical_size: [
                                        (cw as f64 / mon_scale).round() as u32,
                                        (ch as f64 / mon_scale).round() as u32,
                                    ],
                                    image_size: [iw, ih],
                                    scale,
                                    bytes: encoded.len(),
                                    mode: "diff".to_string(),
                                    changed_pct: Some((pct * 100.0).round() / 100.0),
                                },
                                jpeg_base64: Some(B64.encode(&encoded)),
                            });
                        }
                    }
                }
            }
        }

        let (encoded, iw, ih, scale) = encode_jpeg(&rgb, quality, max_width, mon_scale)?;
        *guard = Some(LastFrame {
            output_name: mon.name.clone(),
            origin: [mon.x, mon.y],
            scale: mon_scale,
            rgb,
        });

        Ok(CaptureOutput {
            changed: true,
            meta: CaptureMeta {
                origin: [mon.x, mon.y],
                logical_size: [
                    (full_w as f64 / mon_scale).round() as u32,
                    (full_h as f64 / mon_scale).round() as u32,
                ],
                image_size: [iw, ih],
                scale,
                bytes: encoded.len(),
                mode: "full".to_string(),
                changed_pct: None,
            },
            jpeg_base64: Some(B64.encode(&encoded)),
        })
    }

    /// Run local OCR over the current screen (or region) via tesseract TSV, returning clickable
    /// text coordinates with zero vision tokens sent to the LLM.
    pub async fn ocr(&self, region: Option<[i32; 4]>, lang: &str) -> Result<Vec<OcrBox>> {
        let snap = hypr::desktop_snapshot().await?;
        let mon = snap
            .monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| snap.monitors.first())
            .ok_or_else(|| anyhow!("no monitors reported by Hyprland"))?
            .clone();
        let mon_name = mon.name.clone();
        let mon_scale = mon.scale.max(0.1);

        let rgb = tokio::task::spawn_blocking(move || grab_output_rgb(&mon_name))
            .await
            .context("screencopy task panicked")??;

        let (crop_img, origin_x, origin_y) = if let Some([rx, ry, rw, rh]) = region {
            let px = (((rx - mon.x) as f64) * mon_scale).round().max(0.0) as u32;
            let py = (((ry - mon.y) as f64) * mon_scale).round().max(0.0) as u32;
            let pw = ((rw as f64) * mon_scale).round().max(1.0) as u32;
            let ph = ((rh as f64) * mon_scale).round().max(1.0) as u32;
            let cx = px.min(rgb.width().saturating_sub(1));
            let cy = py.min(rgb.height().saturating_sub(1));
            let cw = pw.min(rgb.width().saturating_sub(cx)).max(1);
            let ch = ph.min(rgb.height().saturating_sub(cy)).max(1);
            let img = image::imageops::crop_imm(&rgb, cx, cy, cw, ch).to_image();
            (
                img,
                mon.x + (cx as f64 / mon_scale).round() as i32,
                mon.y + (cy as f64 / mon_scale).round() as i32,
            )
        } else {
            (rgb, mon.x, mon.y)
        };

        let mut png_bytes = Vec::with_capacity(256 * 1024);
        crop_img
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .context("encode PNG for OCR")?;

        let mut child = Command::new("tesseract")
            .args(["stdin", "stdout", "--psm", "11", "-l", lang, "tsv"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn tesseract (is tesseract installed?)")?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&png_bytes).await?;
            stdin.shutdown().await?;
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("tesseract failed: {}", err.trim()));
        }

        let tsv = String::from_utf8_lossy(&out.stdout);
        let mut boxes = Vec::new();
        for line in tsv.lines().skip(1) {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 12 {
                continue;
            }
            let text = cols[11].trim();
            if text.is_empty() {
                continue;
            }
            let conf: f64 = cols[10].parse().unwrap_or(-1.0);
            if conf < 40.0 {
                continue;
            }
            let left: f64 = cols[6].parse().unwrap_or(0.0);
            let top: f64 = cols[7].parse().unwrap_or(0.0);
            let width: f64 = cols[8].parse().unwrap_or(0.0);
            let height: f64 = cols[9].parse().unwrap_or(0.0);
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let x = origin_x + (left / mon_scale).round() as i32;
            let y = origin_y + (top / mon_scale).round() as i32;
            let w = (width / mon_scale).round() as i32;
            let h = (height / mon_scale).round() as i32;
            boxes.push(OcrBox {
                text: text.to_string(),
                x,
                y,
                w,
                h,
                cx: x + w / 2,
                cy: y + h / 2,
                conf: conf.round() as i32,
            });
        }
        Ok(boxes)
    }
}

fn diff_frames(a: &RgbImage, b: &RgbImage) -> (usize, Option<(u32, u32, u32, u32)>) {
    let w = a.width();
    let h = a.height();
    let raw_a = a.as_raw();
    let raw_b = b.as_raw();
    let mut changed = 0usize;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    // Stride-2 scan is 4x faster (~1-2 ms at 1080p) and still catches any UI element >= 2px.
    for y in (0..h).step_by(2) {
        let row = (y as usize) * (w as usize) * 3;
        for x in (0..w).step_by(2) {
            let idx = row + (x as usize) * 3;
            let dr = raw_a[idx].abs_diff(raw_b[idx]) as u16;
            let dg = raw_a[idx + 1].abs_diff(raw_b[idx + 1]) as u16;
            let db = raw_a[idx + 2].abs_diff(raw_b[idx + 2]) as u16;
            if dr + dg + db > 20 {
                changed += 4;
                if x < min_x {
                    min_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if changed == 0 {
        (0, None)
    } else {
        (changed, Some((min_x, min_y, max_x, max_y)))
    }
}

fn encode_jpeg(
    img: &RgbImage,
    quality: u8,
    max_width: u32,
    mon_scale: f64,
) -> Result<(Vec<u8>, u32, u32, f64)> {
    let (resized, scale_factor) = if max_width > 0 && img.width() > max_width {
        let ratio = max_width as f64 / img.width() as f64;
        let nh = ((img.height() as f64) * ratio).round().max(1.0) as u32;
        (
            image::imageops::resize(img, max_width, nh, FilterType::Triangle),
            ratio,
        )
    } else {
        (img.clone(), 1.0)
    };
    let iw = resized.width();
    let ih = resized.height();
    let mut out = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality.clamp(30, 95));
    enc.encode(resized.as_raw(), iw, ih, image::ExtendedColorType::Rgb8)
        .context("encode JPEG")?;
    Ok((out, iw, ih, mon_scale * scale_factor))
}

// --- Native wlr-screencopy SHM capture ---

struct OutputEntry {
    output: wl_output::WlOutput,
    name: Option<String>,
}

struct CopyState {
    shm: Option<wl_shm::WlShm>,
    mgr: Option<ZwlrScreencopyManagerV1>,
    outputs: Vec<OutputEntry>,
    buffer_info: Option<(wl_shm::Format, u32, u32, u32)>,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CopyState {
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
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_screencopy_manager_v1" if state.mgr.is_none() => {
                    state.mgr = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "wl_output" => {
                    let output = registry.bind(name, version.min(4), qh, ());
                    state.outputs.push(OutputEntry { output, name: None });
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CopyState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CopyState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for CopyState {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for CopyState {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(ent) = state.outputs.iter_mut().find(|o| o.output.id() == proxy.id()) {
                ent.name = Some(name);
            }
        }
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for CopyState {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyManagerV1,
        _: <ZwlrScreencopyManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for CopyState {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(fmt) = format {
                    state.buffer_info = Some((fmt, width, height, stride));
                }
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                if let WEnum::Value(f) = flags {
                    state.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => state.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

fn grab_output_rgb(target_name: &str) -> Result<RgbImage> {
    let conn = Connection::connect_to_env().context("connect to Wayland for screencopy")?;
    let mut queue = conn.new_event_queue::<CopyState>();
    let qh = queue.handle();
    let mut state = CopyState {
        shm: None,
        mgr: None,
        outputs: Vec::new(),
        buffer_info: None,
        y_invert: false,
        ready: false,
        failed: false,
    };

    let _reg = conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?; // receive wl_output.name events

    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow!("compositor exposes no wl_shm"))?;
    let mgr = state
        .mgr
        .clone()
        .ok_or_else(|| anyhow!("compositor exposes no zwlr_screencopy_manager_v1"))?;
    let output = state
        .outputs
        .iter()
        .find(|o| o.name.as_deref() == Some(target_name))
        .or_else(|| state.outputs.first())
        .ok_or_else(|| anyhow!("no Wayland wl_output found"))?
        .output
        .clone();

    let frame = mgr.capture_output(0, &output, &qh, ());
    while state.buffer_info.is_none() && !state.failed {
        queue.blocking_dispatch(&mut state)?;
    }
    if state.failed {
        return Err(anyhow!("wlr-screencopy failed before buffer info"));
    }
    let (format, width, height, stride) = state
        .buffer_info
        .ok_or_else(|| anyhow!("wlr-screencopy sent no buffer format"))?;

    let size = (stride as usize) * (height as usize);
    let fd = create_shm_fd(size)?;
    let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
    let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, &qh, ());

    frame.copy(&buffer);
    while !state.ready && !state.failed {
        queue.blocking_dispatch(&mut state)?;
    }
    buffer.destroy();
    pool.destroy();
    frame.destroy();

    if state.failed {
        return Err(anyhow!("wlr-screencopy frame copy failed"));
    }

    let file = std::fs::File::from(fd);
    let mmap = unsafe { MmapMut::map_mut(&file)? };

    let mut img = RgbImage::new(width, height);
    let is_bgr = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
    let is_rgb = matches!(format, wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888);
    if !is_bgr && !is_rgb {
        return Err(anyhow!("unsupported wl_shm format: {format:?}"));
    }

    for y in 0..height {
        let src_y = if state.y_invert { height - 1 - y } else { y };
        let row_off = (src_y as usize) * (stride as usize);
        for x in 0..width {
            let p = row_off + (x as usize) * 4;
            let (r, g, b) = if is_bgr {
                (mmap[p + 2], mmap[p + 1], mmap[p])
            } else {
                (mmap[p], mmap[p + 1], mmap[p + 2])
            };
            img.put_pixel(x, y, Rgb([r, g, b]));
        }
    }

    Ok(img)
}

fn create_shm_fd(size: usize) -> Result<OwnedFd> {
    let cname = std::ffi::CString::new("hyprcue-shm")?;
    let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(anyhow!("memfd_create failed: {}", std::io::Error::last_os_error()));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let rc = unsafe { libc::ftruncate(raw, size as libc::off_t) };
    if rc != 0 {
        return Err(anyhow!("ftruncate failed: {}", std::io::Error::last_os_error()));
    }
    Ok(fd)
}
