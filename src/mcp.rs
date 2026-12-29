use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::daemon;

const INSTRUCTIONS: &str = "\
hyprcue: low-latency Rust computer-use engine for Hyprland.
Minimize screenshots to avoid vision TTFT and thinking overhead:
1. Start with `desktop` (instant Hyprland IPC) and `ui` / `click_ui` (AT-SPI D-Bus) — zero vision tokens.
2. For apps without AT-SPI (terminals, canvas, Electron), use `ocr` to get clickable text coordinates as JSON before falling back to `screenshot`.
3. Use `sequence` to batch multi-step workflows (click -> wait_for -> type -> Enter) in one tool call.
4. Default `screenshot` and `then=\"diff\"` return text `unchanged` (0 image tokens) or only the cropped dirty region.";

pub async fn run_mcp_stdio() -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                write_msg(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications (no id) must not receive a response.
        let Some(req_id) = id else {
            continue;
        };

        let reply = match method {
            "initialize" => {
                let ver = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": ver,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "hyprcue",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": INSTRUCTIONS
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match daemon::call_daemon(name, args).await {
                    Ok(resp) => {
                        let mut content = vec![json!({ "type": "text", "text": resp.text })];
                        if let Some(b64) = resp.image_jpeg_b64 {
                            content.push(json!({
                                "type": "image",
                                "data": b64,
                                "mimeType": "image/jpeg"
                            }));
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "content": content, "isError": false }
                        })
                    }
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("error: {e:#}") }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            }),
        };

        write_msg(&mut stdout, &reply).await?;
    }
    Ok(())
}

async fn write_msg(stdout: &mut tokio::io::Stdout, msg: &Value) -> Result<()> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    stdout.write_all(s.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop",
            "description": "Instant Hyprland IPC snapshot: monitors, windows, active window, and cursor position (0 vision tokens).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "ui",
            "description": "Text-first AT-SPI interactive UI tree for the focused (or specified) window with numeric IDs and screen bounds (0 vision tokens).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Optional Hyprland window address (defaults to focused)." },
                    "max_nodes": { "type": "integer", "default": 140 }
                }
            }
        },
        {
            "name": "click_ui",
            "description": "Click an AT-SPI control by numeric `id` (from `ui`) or `name` substring via D-Bus DoAction, falling back to smooth pointer click.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "name": { "type": "string" },
                    "then": { "type": "string", "enum": ["none", "desktop", "ui", "diff", "screenshot"], "default": "none" }
                }
            }
        },
        {
            "name": "ocr",
            "description": "Run local Tesseract OCR over the focused monitor or [x,y,w,h] region and return clickable text boxes as JSON (0 vision tokens).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4 },
                    "lang": { "type": "string", "default": "eng" }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "In-memory wlr-screencopy capture. mode='diff' (default) returns text 'unchanged' or only the cropped dirty rect to save vision tokens.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["diff", "full", "region"], "default": "diff" },
                    "region": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4 },
                    "quality": { "type": "integer", "default": 75 },
                    "max_width": { "type": "integer", "default": 1440 }
                }
            }
        },
        {
            "name": "pointer",
            "description": "Smooth Bezier Wayland pointer control (move, click, drag, scroll) with automatic human-takeover abort.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["move", "click", "drag", "scroll"] },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" },
                    "dx": { "type": "number" },
                    "dy": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "double": { "type": "boolean", "default": false },
                    "triple": { "type": "boolean", "default": false },
                    "smooth": { "type": "boolean", "default": true },
                    "then": { "type": "string", "enum": ["none", "desktop", "ui", "diff", "screenshot"], "default": "none" }
                }
            }
        },
        {
            "name": "keyboard",
            "description": "Native Wayland virtual keyboard: layout-independent Unicode `text` typing or key `combo` (e.g. 'ctrl+s', 'Return').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "combo": { "type": "string" },
                    "then": { "type": "string", "enum": ["none", "desktop", "ui", "diff", "screenshot"], "default": "none" }
                }
            }
        },
        {
            "name": "hypr",
            "description": "Direct Hyprland IPC dispatcher (e.g. focuswindow, workspace, exec, closewindow).",
            "inputSchema": {
                "type": "object",
                "required": ["dispatcher"],
                "properties": {
                    "dispatcher": { "type": "string" },
                    "args": { "type": "string", "default": "" },
                    "then": { "type": "string", "enum": ["none", "desktop", "ui", "diff", "screenshot"], "default": "none" }
                }
            }
        },
        {
            "name": "wait_for",
            "description": "Block on Hyprland's live event stream (.socket2.sock) for an event (e.g. activewindow, openwindow, workspace) without polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "event": { "type": "string" },
                    "contains": { "type": "string" },
                    "since_seq": { "type": "integer" },
                    "timeout_ms": { "type": "integer", "default": 3000 }
                }
            }
        },
        {
            "name": "sequence",
            "description": "Execute multiple steps (pointer, keyboard, click_ui, hypr, wait_for, or {sleep_ms}) locally in one LLM turn and return final diff/ui/desktop.",
            "inputSchema": {
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": { "type": "string" },
                                "args": { "type": "object" },
                                "sleep_ms": { "type": "integer" }
                            }
                        }
                    },
                    "stop_on_focus_change": { "type": "boolean", "default": false },
                    "then": { "type": "string", "enum": ["none", "desktop", "ui", "diff", "screenshot"], "default": "diff" }
                }
            }
        }
    ])
}
