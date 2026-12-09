//! `factory` CLI (spec §2, §3, §11): human adapter over the REST API.
//!
//! - `factory serve` — run the orchestrator → http://127.0.0.1:<port>
//! - `factory ticket create|list` — ticket intake over REST
//! - `factory project create` — project onboarding over REST
//! - `factory mcp` — MCP server (stdio, JSON-RPC) exposing the same API
//!
//! CLI and MCP are adapters over the same API as the HTMX UI (spec §3).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

const DEFAULT_API: &str = "http://127.0.0.1:4319";

fn usage() -> &'static str {
    "factory — agent-factory human CLI

USAGE:
  factory serve [--bind ADDR] [--db PATH] [--keys PATH]
  factory ticket create --title T --project ID [--description D] [--size S|M|L]
                        [--priority Low|Normal|High|Urgent] [--criteria \"a;b;c\"]
                        [--constraints C] [--api URL] [--token T]
  factory ticket list [--api URL] [--token T]
  factory project create --name N --path P [--image IMG] [--test CMD] [--lint CMD]
                         [--api URL] [--token T]
  factory mcp [--api URL] [--token T]
  factory --help

Env: FACTORY_BIND, FACTORY_DB, FACTORY_ROUTER_KEYS, FACTORY_ACCESS_TOKEN,
     FACTORY_CONTAINER_MODE (auto|podman|local), FACTORY_API (default URL)."
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn api_base(args: &[String]) -> String {
    flag(args, "--api")
        .or_else(|| std::env::var("FACTORY_API").ok())
        .unwrap_or_else(|| DEFAULT_API.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn access_token(args: &[String]) -> Option<String> {
    flag(args, "--token")
        .or_else(|| std::env::var("FACTORY_ACCESS_TOKEN").ok())
        .filter(|v| !v.is_empty())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("http client")
}

async fn request(method: reqwest::Method, url: &str, token: Option<&str>, body: Option<Value>) -> Result<Value, String> {
    let mut rb = client().request(method, url);
    if let Some(t) = token {
        rb = rb.bearer_auth(t);
    }
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let resp = rb.send().await.map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {status}: {text}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("bad JSON response: {e}: {text}"))
}

async fn serve_cmd(args: &[String]) -> Result<(), String> {
    let mut config = factory_orchestrator::Config::from_env();
    if let Some(b) = flag(args, "--bind") {
        config.bind = b.parse().map_err(|_| format!("invalid --bind address: {b}"))?;
    }
    if let Some(p) = flag(args, "--db") {
        config.db_path = PathBuf::from(p);
    }
    if let Some(p) = flag(args, "--keys") {
        config.keys_path = PathBuf::from(p);
    }
    eprintln!("agent-factory listening on http://{}", config.bind);
    factory_orchestrator::run(config).await.map_err(|e| e.to_string())
}

async fn ticket_create(args: &[String]) -> Result<(), String> {
    let title = flag(args, "--title").ok_or("--title is required")?;
    let project_id = flag(args, "--project").ok_or("--project is required")?;
    let criteria: Vec<String> = flag(args, "--criteria")
        .map(|c| c.split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let mut body = json!({
        "title": title,
        "project_id": project_id,
        "acceptance_criteria": criteria,
    });
    if let Some(v) = flag(args, "--description") { body["description"] = json!(v); }
    if let Some(v) = flag(args, "--size") { body["size"] = json!(v); }
    if let Some(v) = flag(args, "--priority") { body["priority"] = json!(v); }
    if let Some(v) = flag(args, "--constraints") { body["constraints"] = json!(v); }
    let url = format!("{}/api/tickets", api_base(args));
    let created = request(reqwest::Method::POST, &url, access_token(args).as_deref(), Some(body)).await?;
    println!("{}", serde_json::to_string_pretty(&created).unwrap_or_default());
    Ok(())
}

/// Onboard a project (POST /api/projects). Any of --image/--test/--lint left
/// out fall back to the repo's `.factory/profile.toml` (if present), then to
/// the built-in defaults — so the factory can onboard itself with just
/// `--name agent-factory --path <clone>` (see scripts/onboard-self.sh).
async fn project_create(args: &[String]) -> Result<(), String> {
    let name = flag(args, "--name").ok_or("--name is required")?;
    let path = flag(args, "--path").ok_or("--path is required")?;
    let mut body = json!({ "name": name, "path": path });
    if let Some(v) = flag(args, "--image") { body["image"] = json!(v); }
    if let Some(v) = flag(args, "--test") { body["test_command"] = json!(v); }
    if let Some(v) = flag(args, "--lint") { body["lint_command"] = json!(v); }
    let url = format!("{}/api/projects", api_base(args));
    let created = request(reqwest::Method::POST, &url, access_token(args).as_deref(), Some(body)).await?;
    println!("{}", serde_json::to_string_pretty(&created).unwrap_or_default());
    Ok(())
}

async fn ticket_list(args: &[String]) -> Result<(), String> {
    let url = format!("{}/api/tickets", api_base(args));
    let tickets = request(reqwest::Method::GET, &url, access_token(args).as_deref(), None).await?;
    match tickets.as_array() {
        Some(rows) => {
            for t in rows {
                println!(
                    "{}  [{}]  {}  (project {}, size {})",
                    t.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
                    t.get("stage").and_then(|v| v.as_str()).unwrap_or("?"),
                    t.get("title").and_then(|v| v.as_str()).unwrap_or("?"),
                    t.get("project_id").and_then(|v| v.as_str()).unwrap_or("?"),
                    t.get("size").and_then(|v| v.as_str()).unwrap_or("?"),
                );
            }
        }
        None => println!("{tickets}"),
    }
    Ok(())
}

// ─────────────────────── MCP (stdio JSON-RPC adapter) ───────────────────────

fn mcp_tools() -> Value {
    json!([
        {
            "name": "ticket_create",
            "description": "Create a ticket (goes to Intake; PM grilling follows).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "project_id": {"type": "string"},
                    "description": {"type": "string"},
                    "size": {"type": "string", "enum": ["S", "M", "L"]},
                    "priority": {"type": "string", "enum": ["Low", "Normal", "High", "Urgent"]},
                    "constraints": {"type": "string"},
                    "acceptance_criteria": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["title", "project_id"]
            }
        },
        {
            "name": "ticket_list",
            "description": "List tickets.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "ticket_get",
            "description": "Get one ticket by id.",
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }
    ])
}

async fn mcp_call_tool(api: &str, token: Option<&str>, name: &str, arguments: Value) -> Result<Value, String> {
    match name {
        "ticket_create" => {
            request(reqwest::Method::POST, &format!("{api}/api/tickets"), token, Some(arguments)).await
        }
        "ticket_list" => {
            request(reqwest::Method::GET, &format!("{api}/api/tickets"), token, None).await
        }
        "ticket_get" => {
            let id = arguments.get("id").and_then(|v| v.as_str()).ok_or("id is required")?;
            request(reqwest::Method::GET, &format!("{api}/api/tickets/{id}"), token, None).await
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

async fn mcp_serve(args: &[String]) -> Result<(), String> {
    let api = api_base(args);
    let token = access_token(args);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));
        let response: Value = match method {
            "initialize" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "agent-factory", "version": "0.1.0"}
                }
            }),
            "notifications/initialized" => continue,
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": mcp_tools()}}),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                match mcp_call_tool(&api, token.as_deref(), name, arguments).await {
                    Ok(v) => json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": serde_json::to_string(&v).unwrap_or_default()}]}
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": format!("error: {e}")}], "isError": true}
                    }),
                }
            }
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            _ => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("method not found: {method}")}
            }),
        };
        writeln!(stdout, "{}", serde_json::to_string(&response).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        let _ = stdout.flush();
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: HashMap<String, String> = HashMap::new();
    let _ = rest;
    let result: Result<(), String> = match args.first().map(|s| s.as_str()) {
        Some("serve") => serve_cmd(&args[1..]).await,
        Some("ticket") => match args.get(1).map(|s| s.as_str()) {
            Some("create") => ticket_create(&args[2..]).await,
            Some("list") => ticket_list(&args[2..]).await,
            _ => Err(format!("unknown ticket subcommand\n\n{}", usage())),
        },
        Some("project") => match args.get(1).map(|s| s.as_str()) {
            Some("create") => project_create(&args[2..]).await,
            _ => Err(format!("unknown project subcommand\n\n{}", usage())),
        },
        Some("mcp") => mcp_serve(&args[1..]).await,
        Some("--help") | Some("-h") | Some("help") | None => {
            println!("{}", usage());
            Ok(())
        }
        Some(other) => Err(format!("unknown command '{other}'\n\n{}", usage())),
    };
    if let Err(e) = result {
        eprintln!("factory: {e}");
        std::process::exit(1);
    }
}
