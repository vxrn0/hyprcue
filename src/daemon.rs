use std::env;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::engine::{Engine, ToolResponse};

#[derive(Debug, Serialize, Deserialize)]
struct DaemonReq {
    tool: String,
    args: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonResp {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<ToolResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn socket_path() -> PathBuf {
    let dir = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("hyprcue.sock")
}

pub async fn run_daemon() -> Result<()> {
    let path = socket_path();
    if path.exists() {
        // If an existing daemon responds, don't clobber it.
        if UnixStream::connect(&path).await.is_ok() {
            return Err(anyhow!("hyprcue daemon is already running at {}", path.display()));
        }
        let _ = std::fs::remove_file(&path);
    }

    let engine = Arc::new(Engine::new()?);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("bind daemon socket {}", path.display()))?;

    let sock_cleanup = path.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = std::fs::remove_file(&sock_cleanup);
        std::process::exit(0);
    });

    loop {
        let (stream, _) = listener.accept().await?;
        let eng = Arc::clone(&engine);
        tokio::spawn(async move {
            let (read_half, mut write_half) = stream.into_split();
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<DaemonReq>(&line) {
                    Ok(req) => match eng.execute(&req.tool, req.args).await {
                        Ok(r) => DaemonResp {
                            ok: true,
                            response: Some(r),
                            error: None,
                        },
                        Err(e) => DaemonResp {
                            ok: false,
                            response: None,
                            error: Some(format!("{e:#}")),
                        },
                    },
                    Err(e) => DaemonResp {
                        ok: false,
                        response: None,
                        error: Some(format!("bad daemon request: {e}")),
                    },
                };
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    if write_half.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
    }
}

pub async fn ensure_connected() -> Result<UnixStream> {
    let path = socket_path();
    if let Ok(stream) = UnixStream::connect(&path).await {
        return Ok(stream);
    }

    // Auto-start detached daemon from the same binary.
    let exe = env::current_exe().context("resolve current executable path")?;
    std::process::Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("auto-spawn hyprcue daemon")?;

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(stream) = UnixStream::connect(&path).await {
            return Ok(stream);
        }
    }
    Err(anyhow!("timed out waiting for hyprcue daemon at {}", path.display()))
}

pub async fn call_daemon(tool: &str, args: Value) -> Result<ToolResponse> {
    let stream = ensure_connected().await?;
    let (read_half, mut write_half) = stream.into_split();
    let req = DaemonReq {
        tool: tool.to_string(),
        args,
    };
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    write_half.write_all(line.as_bytes()).await?;
    write_half.flush().await?;

    let mut reader = BufReader::new(read_half);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await?;
    if resp_line.is_empty() {
        return Err(anyhow!("hyprcue daemon closed connection unexpectedly"));
    }
    let resp: DaemonResp = serde_json::from_str(&resp_line)?;
    if resp.ok {
        resp.response
            .ok_or_else(|| anyhow!("daemon returned ok without payload"))
    } else {
        Err(anyhow!(
            "{}",
            resp.error.unwrap_or_else(|| "unknown daemon error".into())
        ))
    }
}
