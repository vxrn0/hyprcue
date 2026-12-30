use std::collections::VecDeque;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, broadcast};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HyprEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub name: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub focused: bool,
    pub active_workspace: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub address: String,
    pub workspace: i64,
    pub class: String,
    pub title: String,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub pid: i64,
    pub floating: bool,
    pub fullscreen: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopSnapshot {
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<String>,
    pub cursor: [i32; 2],
    pub windows: Vec<WindowInfo>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn hypr_socket_path(sock: &str) -> Result<PathBuf> {
    let runtime = env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("HYPRLAND_INSTANCE_SIGNATURE not set (not running under Hyprland?)")?;
    Ok(PathBuf::from(runtime).join("hypr").join(sig).join(sock))
}

pub async fn raw_command(cmd: &str) -> Result<String> {
    let path = hypr_socket_path(".socket.sock")?;
    let mut stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("connect {}", path.display()))?;
    stream.write_all(cmd.as_bytes()).await?;
    stream.shutdown().await?;
    let mut buf = Vec::with_capacity(8192);
    stream.read_to_end(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub async fn query_json(cmd: &str) -> Result<Value> {
    let raw = raw_command(&format!("j/{cmd}")).await?;
    serde_json::from_str(&raw).with_context(|| format!("parse Hyprland JSON for `{cmd}`"))
}

fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn translate_lua_dispatch(dispatcher: &str, args: &str) -> Option<String> {
    if dispatcher.starts_with("hl.") {
        return Some(if args.is_empty() {
            dispatcher.to_string()
        } else {
            format!("{dispatcher}({args})")
        });
    }
    match dispatcher {
        "workspace" => Some(format!("hl.dsp.focus({{ workspace = {} }})", lua_str(args))),
        "focuswindow" => Some(format!("hl.dsp.focus({{ window = {} }})", lua_str(args))),
        "exec" => Some(format!("hl.dsp.exec_cmd({})", lua_str(args))),
        "closewindow" => Some(format!("hl.dsp.window.close({{ window = {} }})", lua_str(args))),
        "movecursor" => {
            let mut it = args.split_whitespace();
            let x: i32 = it.next()?.parse().ok()?;
            let y: i32 = it.next()?.parse().ok()?;
            Some(format!("hl.dsp.cursor.move({{ x = {x}, y = {y} }})"))
        }
        "movetoworkspacesilent" => {
            let (ws, win) = args.split_once(',').unwrap_or((args, ""));
            let target = if win.is_empty() {
                String::new()
            } else {
                format!(", window = {}", lua_str(win.trim()))
            };
            Some(format!(
                "hl.dsp.window.move({{ workspace = {}{target}, follow = false }})",
                lua_str(ws.trim())
            ))
        }
        "togglefloating" => {
            let target = if args.is_empty() {
                String::new()
            } else {
                format!(", window = {}", lua_str(args))
            };
            Some(format!("hl.dsp.window.float({{ action = \"toggle\"{target} }})"))
        }
        "fullscreen" => {
            let mode = if args.trim() == "1" {
                "maximized"
            } else {
                "fullscreen"
            };
            Some(format!(
                "hl.dsp.window.fullscreen({{ mode = \"{mode}\", action = \"toggle\" }})"
            ))
        }
        "togglespecialworkspace" => {
            let name = if args.is_empty() { "special" } else { args };
            Some(format!("hl.dsp.workspace.toggle_special({})", lua_str(name)))
        }
        _ => None,
    }
}

pub async fn dispatch(dispatcher: &str, args: &str) -> Result<String> {
    let legacy_cmd = if args.is_empty() {
        format!("dispatch {dispatcher}")
    } else {
        format!("dispatch {dispatcher} {args}")
    };

    // Hyprland 0.57+ with Lua config evaluates `dispatch <expr>` as `hl.dispatch(<expr>)`.
    if let Some(lua_expr) = translate_lua_dispatch(dispatcher, args) {
        let lua_cmd = format!("dispatch {lua_expr}");
        let reply = raw_command(&lua_cmd).await?;
        let trimmed = reply.trim();
        if trimmed == "ok" || trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
        // On legacy Hyprland (<=0.56), fall back to legacy syntax if Lua expression is rejected.
        let legacy_reply = raw_command(&legacy_cmd).await?;
        let legacy_trimmed = legacy_reply.trim();
        if legacy_trimmed == "ok" || legacy_trimmed.is_empty() {
            return Ok(legacy_trimmed.to_string());
        }
        return Err(anyhow!("hypr dispatch `{lua_cmd}` failed: {trimmed}"));
    }

    let reply = raw_command(&legacy_cmd).await?;
    let trimmed = reply.trim();
    if trimmed != "ok" && !trimmed.is_empty() {
        return Err(anyhow!("hypr dispatch `{legacy_cmd}` failed: {trimmed}"));
    }
    Ok(trimmed.to_string())
}

pub async fn cursor_pos() -> Result<[i32; 2]> {
    let v = query_json("cursorpos").await?;
    let x = v["x"].as_i64().unwrap_or(0) as i32;
    let y = v["y"].as_i64().unwrap_or(0) as i32;
    Ok([x, y])
}

pub async fn desktop_snapshot() -> Result<DesktopSnapshot> {
    let (monitors_v, clients_v, active_v, cursor) = tokio::try_join!(
        query_json("monitors"),
        query_json("clients"),
        query_json("activewindow"),
        cursor_pos(),
    )?;

    let active_addr = active_v["address"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "0x0")
        .map(ToOwned::to_owned);

    let monitors = monitors_v
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|m| MonitorInfo {
            name: m["name"].as_str().unwrap_or_default().to_string(),
            x: m["x"].as_i64().unwrap_or(0) as i32,
            y: m["y"].as_i64().unwrap_or(0) as i32,
            width: m["width"].as_i64().unwrap_or(0) as i32,
            height: m["height"].as_i64().unwrap_or(0) as i32,
            scale: m["scale"].as_f64().unwrap_or(1.0),
            focused: m["focused"].as_bool().unwrap_or(false),
            active_workspace: m["activeWorkspace"]["id"].as_i64().unwrap_or(0),
        })
        .collect();

    let windows = clients_v
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c["mapped"].as_bool().unwrap_or(true))
        .map(|c| {
            let address = c["address"].as_str().unwrap_or_default().to_string();
            let focused = active_addr.as_deref() == Some(address.as_str());
            WindowInfo {
                address,
                workspace: c["workspace"]["id"].as_i64().unwrap_or(0),
                class: c["class"].as_str().unwrap_or_default().to_string(),
                title: c["title"].as_str().unwrap_or_default().to_string(),
                at: [
                    c["at"][0].as_i64().unwrap_or(0) as i32,
                    c["at"][1].as_i64().unwrap_or(0) as i32,
                ],
                size: [
                    c["size"][0].as_i64().unwrap_or(0) as i32,
                    c["size"][1].as_i64().unwrap_or(0) as i32,
                ],
                pid: c["pid"].as_i64().unwrap_or(0),
                floating: c["floating"].as_bool().unwrap_or(false),
                fullscreen: c["fullscreen"].as_i64().unwrap_or(0) != 0
                    || c["fullscreen"].as_bool().unwrap_or(false),
                focused,
            }
        })
        .collect();

    Ok(DesktopSnapshot {
        monitors,
        active_window: active_addr,
        cursor,
        windows,
    })
}

pub struct EventBus {
    seq: Arc<AtomicU64>,
    recent: Arc<Mutex<VecDeque<HyprEvent>>>,
    tx: broadcast::Sender<HyprEvent>,
}

impl EventBus {
    pub fn start() -> Self {
        let seq = Arc::new(AtomicU64::new(0));
        let recent = Arc::new(Mutex::new(VecDeque::with_capacity(128)));
        let (tx, _) = broadcast::channel(256);

        let seq_bg = Arc::clone(&seq);
        let recent_bg = Arc::clone(&recent);
        let tx_bg = tx.clone();

        tokio::spawn(async move {
            loop {
                let Ok(path) = hypr_socket_path(".socket2.sock") else {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                };
                let Ok(stream) = UnixStream::connect(&path).await else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                };
                let mut reader = BufReader::new(stream).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Some((name, data)) = line.split_once(">>") {
                        let ev = HyprEvent {
                            seq: seq_bg.fetch_add(1, Ordering::Relaxed) + 1,
                            ts_ms: now_ms(),
                            name: name.to_string(),
                            data: data.to_string(),
                        };
                        {
                            let mut ring = recent_bg.lock().await;
                            if ring.len() >= 128 {
                                ring.pop_front();
                            }
                            ring.push_back(ev.clone());
                        }
                        let _ = tx_bg.send(ev);
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        Self { seq, recent, tx }
    }

    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    pub async fn wait_for(
        &self,
        event_name: Option<&str>,
        contains: Option<&str>,
        since_seq: u64,
        timeout: Duration,
    ) -> Result<Option<HyprEvent>> {
        let matches = |ev: &HyprEvent| {
            let name_ok = event_name.is_none_or(|n| ev.name == n);
            let data_ok = contains.is_none_or(|c| ev.data.contains(c));
            name_ok && data_ok
        };

        // Check events that already arrived after `since_seq` first.
        {
            let ring = self.recent.lock().await;
            if let Some(ev) = ring.iter().find(|e| e.seq > since_seq && matches(e)) {
                return Ok(Some(ev.clone()));
            }
        }

        let mut rx = self.tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) if ev.seq > since_seq && matches(&ev) => return Ok(Some(ev)),
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => return Ok(None),
                Err(_) => return Ok(None),
            }
        }
    }
}
