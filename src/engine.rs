use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::a11y::{A11yEngine, ClickOutcome};
use crate::capture::CaptureEngine;
use crate::hypr::{self, EventBus};
use crate::wayland::{MouseButton, WaylandInput};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResponse {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_jpeg_b64: Option<String>,
}

impl ToolResponse {
    pub fn json(v: Value) -> Self {
        Self {
            text: serde_json::to_string(&v).unwrap_or_else(|_| "{}".into()),
            image_jpeg_b64: None,
        }
    }
}

pub struct Engine {
    events: EventBus,
    input: WaylandInput,
    capture: CaptureEngine,
    a11y: A11yEngine,
}

impl Engine {
    pub fn new() -> Result<Self> {
        let events = EventBus::start();
        let input = WaylandInput::start()?;
        let capture = CaptureEngine::new();
        let a11y = A11yEngine::new();
        Ok(Self {
            events,
            input,
            capture,
            a11y,
        })
    }

    pub async fn execute(&self, tool: &str, args: Value) -> Result<ToolResponse> {
        match tool {
            "desktop" => {
                let snap = hypr::desktop_snapshot().await?;
                Ok(ToolResponse::json(serde_json::to_value(snap)?))
            }
            "ui" => {
                let window = args.get("window").and_then(Value::as_str);
                let max_nodes = args
                    .get("max_nodes")
                    .and_then(Value::as_u64)
                    .unwrap_or(140) as usize;
                let tree = self.a11y.get_ui(window, max_nodes).await?;
                Ok(ToolResponse::json(serde_json::to_value(tree)?))
            }
            "click_ui" => {
                let id = args.get("id").and_then(Value::as_u64).map(|v| v as usize);
                let name = args.get("name").and_then(Value::as_str);
                let then = args.get("then").and_then(Value::as_str).unwrap_or("none");
                let out = self.a11y.click_node(id, name).await?;
                let info = match out {
                    ClickOutcome::DoneViaA11y { id, name } => {
                        json!({ "ok": true, "method": "atspi", "id": id, "name": name })
                    }
                    ClickOutcome::FallbackCoords { id, name, cx, cy } => {
                        self.input
                            .click(Some(cx), Some(cy), MouseButton::Left, 1, true)
                            .await?;
                        json!({
                            "ok": true,
                            "method": "pointer_fallback",
                            "id": id,
                            "name": name,
                            "at": [cx.round() as i32, cy.round() as i32]
                        })
                    }
                };
                self.attach_then(info, then).await
            }
            "ocr" => {
                let region = parse_region(&args);
                let lang = args.get("lang").and_then(Value::as_str).unwrap_or("eng");
                let boxes = self.capture.ocr(region, lang).await?;
                Ok(ToolResponse::json(json!({ "count": boxes.len(), "boxes": boxes })))
            }
            "screenshot" => {
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("diff");
                let region = parse_region(&args);
                let quality = args.get("quality").and_then(Value::as_u64).unwrap_or(75) as u8;
                let max_width = args
                    .get("max_width")
                    .and_then(Value::as_u64)
                    .unwrap_or(1440) as u32;
                let diff_only = mode == "diff" && region.is_none();
                let cap = self
                    .capture
                    .capture(diff_only, region, quality, max_width)
                    .await?;
                Ok(ToolResponse {
                    text: serde_json::to_string(&json!({
                        "changed": cap.changed,
                        "meta": cap.meta
                    }))?,
                    image_jpeg_b64: cap.jpeg_base64,
                })
            }
            "pointer" => {
                let then = args.get("then").and_then(Value::as_str).unwrap_or("none");
                let info = self.run_pointer(&args).await?;
                self.attach_then(info, then).await
            }
            "keyboard" => {
                let then = args.get("then").and_then(Value::as_str).unwrap_or("none");
                let info = self.run_keyboard(&args).await?;
                self.attach_then(info, then).await
            }
            "hypr" => {
                let dispatcher = args
                    .get("dispatcher")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("missing `dispatcher`"))?;
                let dargs = args.get("args").and_then(Value::as_str).unwrap_or("");
                let then = args.get("then").and_then(Value::as_str).unwrap_or("none");
                let reply = hypr::dispatch(dispatcher, dargs).await?;
                self.attach_then(json!({ "ok": true, "reply": reply }), then)
                    .await
            }
            "wait_for" => {
                let event = args.get("event").and_then(Value::as_str);
                let contains = args.get("contains").and_then(Value::as_str);
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(3000)
                    .min(30_000);
                let since = args
                    .get("since_seq")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| self.events.current_seq());
                let ev = self
                    .events
                    .wait_for(event, contains, since, Duration::from_millis(timeout_ms))
                    .await?;
                Ok(ToolResponse::json(json!({
                    "matched": ev.is_some(),
                    "event": ev,
                    "seq": self.events.current_seq()
                })))
            }
            "sequence" => self.run_sequence(&args).await,
            other => Err(anyhow!("unknown tool `{other}`")),
        }
    }

    async fn run_pointer(&self, args: &Value) -> Result<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("pointer missing `action`"))?;
        let x = args.get("x").and_then(Value::as_f64);
        let y = args.get("y").and_then(Value::as_f64);
        let smooth = args.get("smooth").and_then(Value::as_bool).unwrap_or(true);
        let button = MouseButton::parse(
            args.get("button").and_then(Value::as_str).unwrap_or("left"),
        )?;

        match action {
            "move" => {
                let (tx, ty) = (
                    x.ok_or_else(|| anyhow!("move requires x"))?,
                    y.ok_or_else(|| anyhow!("move requires y"))?,
                );
                self.input.move_to(tx, ty, smooth).await?;
                Ok(json!({ "ok": true, "action": "move", "at": [tx, ty] }))
            }
            "click" => {
                let count = if args.get("triple").and_then(Value::as_bool).unwrap_or(false) {
                    3
                } else if args.get("double").and_then(Value::as_bool).unwrap_or(false) {
                    2
                } else {
                    1
                };
                self.input.click(x, y, button, count, smooth).await?;
                Ok(json!({ "ok": true, "action": "click", "count": count }))
            }
            "drag" => {
                let (x1, y1) = (
                    x.ok_or_else(|| anyhow!("drag requires x"))?,
                    y.ok_or_else(|| anyhow!("drag requires y"))?,
                );
                let (x2, y2) = (
                    args.get("to_x")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| anyhow!("drag requires to_x"))?,
                    args.get("to_y")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| anyhow!("drag requires to_y"))?,
                );
                self.input.drag(x1, y1, x2, y2, button).await?;
                Ok(json!({ "ok": true, "action": "drag" }))
            }
            "scroll" => {
                let dx = args.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let dy = args.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                self.input.scroll(x, y, dx, dy).await?;
                Ok(json!({ "ok": true, "action": "scroll", "dx": dx, "dy": dy }))
            }
            other => Err(anyhow!("unknown pointer action `{other}`")),
        }
    }

    async fn run_keyboard(&self, args: &Value) -> Result<Value> {
        if let Some(text) = args.get("text").and_then(Value::as_str) {
            self.input.type_text(text).await?;
            return Ok(json!({ "ok": true, "typed_chars": text.chars().count() }));
        }
        if let Some(combo) = args.get("combo").and_then(Value::as_str) {
            self.input.key_combo(combo).await?;
            return Ok(json!({ "ok": true, "combo": combo }));
        }
        Err(anyhow!("keyboard requires `text` or `combo`"))
    }

    async fn run_sequence(&self, args: &Value) -> Result<ToolResponse> {
        let steps = args
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("sequence requires `steps` array"))?;
        let stop_on_focus_change = args
            .get("stop_on_focus_change")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let then = args.get("then").and_then(Value::as_str).unwrap_or("diff");

        let initial_focus = if stop_on_focus_change {
            hypr::desktop_snapshot().await.ok().and_then(|s| s.active_window)
        } else {
            None
        };

        let mut completed = 0usize;
        let mut results = Vec::with_capacity(steps.len());
        let mut stopped_reason: Option<String> = None;

        for (idx, step) in steps.iter().enumerate() {
            if stop_on_focus_change && idx > 0 {
                let cur = hypr::desktop_snapshot().await.ok().and_then(|s| s.active_window);
                if cur != initial_focus {
                    stopped_reason = Some(format!(
                        "active window changed from {:?} to {:?}",
                        initial_focus, cur
                    ));
                    break;
                }
            }

            if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
                tokio::time::sleep(Duration::from_millis(ms.min(5000))).await;
                completed += 1;
                results.push(json!({ "step": idx, "sleep_ms": ms }));
                continue;
            }

            let tool = step
                .get("tool")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("sequence step {idx} missing `tool`"))?;
            let step_args = step.get("args").cloned().unwrap_or_else(|| json!({}));

            match Box::pin(self.execute(tool, step_args)).await {
                Ok(resp) => {
                    completed += 1;
                    results.push(json!({ "step": idx, "tool": tool, "ok": true, "out": resp.text }));
                }
                Err(e) => {
                    stopped_reason = Some(format!("step {idx} ({tool}) failed: {e}"));
                    break;
                }
            }
        }

        let summary = json!({
            "completed": completed,
            "total": steps.len(),
            "stopped_reason": stopped_reason,
            "results": results,
        });
        self.attach_then(summary, then).await
    }

    async fn attach_then(&self, mut info: Value, then: &str) -> Result<ToolResponse> {
        match then {
            "none" | "" => Ok(ToolResponse::json(info)),
            "desktop" => {
                let snap = hypr::desktop_snapshot().await?;
                info["desktop"] = serde_json::to_value(snap)?;
                Ok(ToolResponse::json(info))
            }
            "ui" => {
                let tree = self.a11y.get_ui(None, 140).await?;
                info["ui"] = serde_json::to_value(tree)?;
                Ok(ToolResponse::json(info))
            }
            "diff" | "screenshot" => {
                let diff_only = then == "diff";
                let cap = self.capture.capture(diff_only, None, 75, 1440).await?;
                info["capture"] = json!({
                    "changed": cap.changed,
                    "meta": cap.meta,
                });
                Ok(ToolResponse {
                    text: serde_json::to_string(&info)?,
                    image_jpeg_b64: cap.jpeg_base64,
                })
            }
            other => Err(anyhow!("unknown `then` value `{other}` (use none/desktop/ui/diff/screenshot)")),
        }
    }
}

fn parse_region(args: &Value) -> Option<[i32; 4]> {
    let arr = args.get("region")?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    Some([
        arr[0].as_i64()? as i32,
        arr[1].as_i64()? as i32,
        arr[2].as_i64()? as i32,
        arr[3].as_i64()? as i32,
    ])
}
