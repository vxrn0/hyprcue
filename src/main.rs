mod a11y;
mod capture;
mod daemon;
mod engine;
mod hypr;
mod mcp;
mod overlay;
mod wayland;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "hyprcue",
    version,
    about = "Fast, low-latency Rust computer-use engine and MCP server for Hyprland"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run MCP JSON-RPC server over stdio (default; auto-starts daemon).
    Mcp,
    /// Run the persistent background Unix-socket daemon.
    Daemon,
    /// Invoke a single tool against the daemon from the CLI.
    Call {
        /// Tool name: desktop, ui, click_ui, ocr, screenshot, pointer, keyboard, hypr, wait_for, sequence
        tool: String,
        /// Optional JSON object with tool arguments
        #[arg(default_value = "{}")]
        args: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Mcp) {
        Cmd::Mcp => mcp::run_mcp_stdio().await,
        Cmd::Daemon => daemon::run_daemon().await,
        Cmd::Call { tool, args } => {
            let parsed: Value =
                serde_json::from_str(&args).with_context(|| format!("parse JSON args: {args}"))?;
            let resp = daemon::call_daemon(&tool, parsed).await?;
            if let Some(b64) = resp.image_jpeg_b64 {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "text": serde_json::from_str::<Value>(&resp.text).unwrap_or(Value::String(resp.text)),
                        "image_jpeg_b64_len": b64.len()
                    }))?
                );
            } else if let Ok(v) = serde_json::from_str::<Value>(&resp.text) {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                println!("{}", resp.text);
            }
            Ok(())
        }
    }
}
