use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

use crate::hypr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiNode {
    pub id: usize,
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<[i32; 4]>,
    #[serde(skip_serializing)]
    pub bus: String,
    #[serde(skip_serializing)]
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiTree {
    pub window: String,
    pub pid: i64,
    pub nodes: Vec<UiNode>,
}

pub enum ClickOutcome {
    DoneViaA11y { id: usize, name: String },
    FallbackCoords { id: usize, name: String, cx: f64, cy: f64 },
}

pub struct A11yEngine {
    last_nodes: Mutex<Vec<UiNode>>,
}

impl A11yEngine {
    pub fn new() -> Self {
        Self {
            last_nodes: Mutex::new(Vec::new()),
        }
    }

    pub async fn get_ui(&self, window_addr: Option<&str>, max_nodes: usize) -> Result<UiTree> {
        let snap = hypr::desktop_snapshot().await?;
        let win = if let Some(addr) = window_addr {
            snap.windows.iter().find(|w| w.address == addr)
        } else {
            snap.windows.iter().find(|w| w.focused)
        }
        .ok_or_else(|| anyhow!("no matching window found for AT-SPI query"))?;

        let conn = connect_atspi().await?;
        let apps = get_children(&conn, "org.a11y.atspi.Registry", "/org/a11y/atspi/accessible/root")
            .await
            .context("query AT-SPI root applications")?;

        let mut matched_app: Option<(String, String)> = None;
        for (bus, path) in apps {
            if let Ok(pid) = get_bus_pid(&conn, &bus).await {
                if pid as i64 == win.pid {
                    matched_app = Some((bus, path));
                    break;
                }
            }
        }

        // Fallback: match by window class substring against app accessible name.
        if matched_app.is_none() {
            let class_low = win.class.to_lowercase();
            let apps2 = get_children(
                &conn,
                "org.a11y.atspi.Registry",
                "/org/a11y/atspi/accessible/root",
            )
            .await
            .unwrap_or_default();
            for (bus, path) in apps2 {
                if let Ok(name) = get_name(&conn, &bus, &path).await {
                    let nl = name.to_lowercase();
                    if !nl.is_empty() && (class_low.contains(&nl) || nl.contains(&class_low)) {
                        matched_app = Some((bus, path));
                        break;
                    }
                }
            }
        }

        let Some((app_bus, app_path)) = matched_app else {
            return Ok(UiTree {
                window: format!("{} ({})", win.class, win.address),
                pid: win.pid,
                nodes: Vec::new(),
            });
        };

        let limit = max_nodes.clamp(10, 250);
        let mut nodes = Vec::new();
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        queue.push_back((app_bus, app_path, 0));

        let mut visited = 0usize;
        while let Some((bus, path, depth)) = queue.pop_front() {
            if nodes.len() >= limit || visited >= 900 {
                break;
            }
            visited += 1;

            let role = get_role_name(&conn, &bus, &path).await.unwrap_or_default();
            let name = get_name(&conn, &bus, &path).await.unwrap_or_default();
            let name_trimmed = name.trim().to_string();

            if depth > 0 && is_interesting_role(&role, !name_trimmed.is_empty()) {
                let bounds = get_extents(&conn, &bus, &path).await.ok().filter(|b| b[2] > 0 && b[3] > 0);
                nodes.push(UiNode {
                    id: nodes.len() + 1,
                    role: role.clone(),
                    name: name_trimmed,
                    bounds,
                    bus: bus.clone(),
                    path: path.clone(),
                });
            }

            if depth < 9 {
                if let Ok(children) = get_children(&conn, &bus, &path).await {
                    for (cbus, cpath) in children.into_iter().take(64) {
                        queue.push_back((cbus, cpath, depth + 1));
                    }
                }
            }
        }

        *self.last_nodes.lock().unwrap() = nodes.clone();
        Ok(UiTree {
            window: format!("{} ({})", win.class, win.address),
            pid: win.pid,
            nodes,
        })
    }

    pub async fn click_node(&self, id: Option<usize>, name: Option<&str>) -> Result<ClickOutcome> {
        let node = {
            let guard = self.last_nodes.lock().unwrap();
            if let Some(target_id) = id {
                guard.iter().find(|n| n.id == target_id).cloned()
            } else if let Some(q) = name {
                let ql = q.to_lowercase();
                guard
                    .iter()
                    .find(|n| n.name.to_lowercase() == ql)
                    .or_else(|| guard.iter().find(|n| n.name.to_lowercase().contains(&ql)))
                    .cloned()
            } else {
                None
            }
        };

        // If searching by name and cache missed, refresh UI tree once automatically.
        let node = match node {
            Some(n) => n,
            None if name.is_some() => {
                let tree = self.get_ui(None, 160).await?;
                let ql = name.unwrap().to_lowercase();
                tree.nodes
                    .iter()
                    .find(|n| n.name.to_lowercase() == ql)
                    .or_else(|| tree.nodes.iter().find(|n| n.name.to_lowercase().contains(&ql)))
                    .cloned()
                    .ok_or_else(|| anyhow!("no UI control matching `{}`", name.unwrap()))?
            }
            None => return Err(anyhow!("UI node not found (call `ui` first or pass `name`)")),
        };

        let conn = connect_atspi().await?;
        let action_proxy = Proxy::new(
            &conn,
            node.bus.as_str(),
            node.path.as_str(),
            "org.a11y.atspi.Action",
        )
        .await;

        if let Ok(proxy) = action_proxy {
            let ok: zbus::Result<bool> = proxy.call("DoAction", &(0i32,)).await;
            if matches!(ok, Ok(true)) {
                return Ok(ClickOutcome::DoneViaA11y {
                    id: node.id,
                    name: node.name,
                });
            }
        }

        if let Some([x, y, w, h]) = node.bounds {
            return Ok(ClickOutcome::FallbackCoords {
                id: node.id,
                name: node.name,
                cx: x as f64 + w as f64 / 2.0,
                cy: y as f64 + h as f64 / 2.0,
            });
        }

        Err(anyhow!(
            "control #{} ({}) has neither AT-SPI Action nor screen bounds",
            node.id,
            node.name
        ))
    }
}

fn is_interesting_role(role: &str, has_name: bool) -> bool {
    match role {
        "push button"
        | "toggle button"
        | "check box"
        | "radio button"
        | "menu item"
        | "check menu item"
        | "radio menu item"
        | "page tab"
        | "text"
        | "entry"
        | "password text"
        | "combo box"
        | "link"
        | "spin button"
        | "slider" => true,
        "list item" | "tree item" | "menu" | "tool bar" => has_name,
        _ => false,
    }
}

async fn connect_atspi() -> Result<Connection> {
    let session = Connection::session()
        .await
        .context("connect to session D-Bus")?;
    let proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").await?;
    let addr: String = proxy
        .call("GetAddress", &())
        .await
        .context("org.a11y.Bus.GetAddress failed")?;
    zbus::connection::Builder::address(addr.as_str())?
        .build()
        .await
        .with_context(|| format!("connect to AT-SPI bus at {addr}"))
}

async fn get_bus_pid(conn: &Connection, bus_name: &str) -> Result<u32> {
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    let pid: u32 = proxy.call("GetConnectionUnixProcessID", &(bus_name,)).await?;
    Ok(pid)
}

async fn get_children(conn: &Connection, bus: &str, path: &str) -> Result<Vec<(String, String)>> {
    let proxy = Proxy::new(conn, bus, path, "org.a11y.atspi.Accessible").await?;
    let raw: Vec<(String, OwnedObjectPath)> = proxy.call("GetChildren", &()).await?;
    Ok(raw
        .into_iter()
        .map(|(b, p)| (b, p.as_str().to_string()))
        .collect())
}

async fn get_name(conn: &Connection, bus: &str, path: &str) -> Result<String> {
    let proxy = Proxy::new(conn, bus, path, "org.a11y.atspi.Accessible").await?;
    let name: String = proxy.get_property("Name").await?;
    Ok(name)
}

async fn get_role_name(conn: &Connection, bus: &str, path: &str) -> Result<String> {
    let proxy = Proxy::new(conn, bus, path, "org.a11y.atspi.Accessible").await?;
    let role: String = proxy.call("GetRoleName", &()).await?;
    Ok(role)
}

async fn get_extents(conn: &Connection, bus: &str, path: &str) -> Result<[i32; 4]> {
    let proxy = Proxy::new(conn, bus, path, "org.a11y.atspi.Component").await?;
    // 0 = ATSPI_COORD_TYPE_SCREEN
    let (x, y, w, h): (i32, i32, i32, i32) = proxy.call("GetExtents", &(0u32,)).await?;
    Ok([x, y, w, h])
}
