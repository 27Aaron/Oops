mod http;
mod stdio;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use oops_proto::McpServerConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::tools::{DynamicToolDefinition, ToolOutcome};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const DEFAULT_MCP_TIMEOUT_SECS: u64 = 30;
pub const MAX_MCP_TIMEOUT_SECS: u64 = 120;
pub const MAX_MCP_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolInfo {
    pub server: String,
    pub remote_name: String,
    pub full_name: String,
    pub description: String,
    pub parameters_schema: String,
}

impl McpToolInfo {
    #[must_use]
    pub fn to_dynamic_tool(&self) -> DynamicToolDefinition {
        DynamicToolDefinition {
            name: self.full_name.clone(),
            description: self.description.clone(),
            parameters_schema: self.parameters_schema.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: &'static str,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
pub(super) struct JsonRpcNotification<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct JsonRpcResponse {
    #[serde(default)]
    pub(super) id: Option<Value>,
    #[serde(default)]
    pub(super) result: Option<Value>,
    #[serde(default)]
    pub(super) error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
pub(super) struct JsonRpcError {
    pub(super) code: i64,
    pub(super) message: String,
}

enum McpClient {
    Stdio(Box<stdio::StdioMcpClient>),
    Http(http::HttpMcpClient),
}

impl McpClient {
    async fn send_request(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, String> {
        match self {
            Self::Stdio(client) => {
                client
                    .send_request(id, method, params, timeout, cancel)
                    .await
            }
            Self::Http(client) => {
                client
                    .send_request(id, method, params, timeout, cancel)
                    .await
            }
        }
    }

    async fn send_notification(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        match self {
            Self::Stdio(client) => {
                client
                    .send_notification(method, params, timeout, cancel)
                    .await
            }
            Self::Http(client) => {
                client
                    .send_notification(method, params, timeout, cancel)
                    .await
            }
        }
    }

    async fn shutdown(&mut self) {
        if let Self::Stdio(client) = self {
            client.shutdown().await;
        }
    }
}

/// Manages session-owned MCP server connections and deterministically ordered tool discovery.
pub struct McpManager {
    workspace_root: PathBuf,
    configs: BTreeMap<String, McpServerConfig>,
    clients: BTreeMap<String, McpClient>,
    statuses: BTreeMap<String, McpServerStatus>,
    tools: Vec<McpToolInfo>,
    next_request_id: u64,
}

impl McpManager {
    #[must_use]
    pub fn new(workspace_root: PathBuf, configs: BTreeMap<String, McpServerConfig>) -> Self {
        Self {
            workspace_root,
            configs,
            clients: BTreeMap::new(),
            statuses: BTreeMap::new(),
            tools: Vec::new(),
            next_request_id: 1,
        }
    }

    #[must_use]
    pub fn has_servers(&self) -> bool {
        !self.configs.is_empty()
    }

    #[must_use]
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.statuses.values().cloned().collect()
    }

    #[must_use]
    pub fn dynamic_tool_definitions(&self) -> Vec<DynamicToolDefinition> {
        self.tools
            .iter()
            .map(McpToolInfo::to_dynamic_tool)
            .collect()
    }

    #[must_use]
    pub fn lookup_tool(&self, full_name: &str) -> Option<&McpToolInfo> {
        self.tools.iter().find(|t| t.full_name == full_name)
    }

    /// Connects to all configured MCP servers, performs handshake & tool discovery, and freezes
    /// the deterministically sorted tool list. Returns any per-server connection error messages.
    pub async fn connect_all(&mut self, cancel: CancellationToken) -> Vec<String> {
        self.shutdown_all().await;
        let mut errors = Vec::new();
        let mut discovered: Vec<McpToolInfo> = Vec::new();
        let server_entries: Vec<(String, McpServerConfig)> = self
            .configs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        for (name, cfg) in server_entries {
            if cancel.is_cancelled() {
                break;
            }
            let transport = if cfg.command.is_some() {
                "stdio"
            } else {
                "http"
            };
            let timeout = server_timeout(&cfg);
            match self
                .connect_single(&name, &cfg, timeout, cancel.clone())
                .await
            {
                Ok((client, server_tools)) => {
                    let count = server_tools.len();
                    discovered.extend(server_tools);
                    self.clients.insert(name.clone(), client);
                    self.statuses.insert(
                        name.clone(),
                        McpServerStatus {
                            name,
                            transport,
                            connected: true,
                            tool_count: count,
                            error: None,
                        },
                    );
                }
                Err(err) => {
                    errors.push(format!("MCP server `{name}` ({transport}) failed: {err}"));
                    self.statuses.insert(
                        name.clone(),
                        McpServerStatus {
                            name,
                            transport,
                            connected: false,
                            tool_count: 0,
                            error: Some(err),
                        },
                    );
                }
            }
        }

        // Deterministic sort by namespaced tool name (`mcp__<server>__<tool>`) for prompt-cache stability.
        discovered.sort_by(|a, b| a.full_name.cmp(&b.full_name));
        discovered.dedup_by(|a, b| a.full_name == b.full_name);
        self.tools = discovered;
        errors
    }

    /// Explicitly shuts down existing connections, reconnects all configured servers, and returns
    /// a formatted status summary.
    pub async fn reload(&mut self, cancel: CancellationToken) -> String {
        let errors = self.connect_all(cancel).await;
        let mut out = self.format_status();
        if !errors.is_empty() {
            out.push_str("\nErrors:\n");
            for err in errors {
                out.push_str("  - ");
                out.push_str(&err);
                out.push('\n');
            }
            out.truncate(out.trim_end().len());
        }
        out
    }

    /// Invokes a discovered MCP tool (`mcp__<server>__<tool>`) on its owning server.
    pub(crate) async fn call_tool(
        &mut self,
        full_name: &str,
        arguments_json: &str,
        cancel: CancellationToken,
    ) -> ToolOutcome {
        let Some(info) = self.lookup_tool(full_name).cloned() else {
            return ToolOutcome {
                ok: false,
                output: format!("MCP tool `{full_name}` is not mounted"),
            };
        };
        let timeout = self
            .configs
            .get(&info.server)
            .map(server_timeout)
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_MCP_TIMEOUT_SECS));

        let args_value: Value = if arguments_json.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(arguments_json) {
                Ok(v @ Value::Object(_)) => v,
                Ok(_) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!(
                            "invalid arguments for `{full_name}`: expected JSON object"
                        ),
                    };
                }
                Err(err) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!("invalid arguments for `{full_name}`: {err}"),
                    };
                }
            }
        };

        let req_id = self.alloc_id();
        let Some(client) = self.clients.get_mut(&info.server) else {
            return ToolOutcome {
                ok: false,
                output: format!(
                    "MCP server `{}` is disconnected; run `/mcp reload` to reconnect",
                    info.server
                ),
            };
        };

        let params = json!({
            "name": info.remote_name,
            "arguments": args_value,
        });

        match client
            .send_request(req_id, "tools/call", Some(params), timeout, cancel)
            .await
        {
            Ok(result) => parse_tool_call_result(&result),
            Err(err) => ToolOutcome {
                ok: false,
                output: format!("MCP call `{full_name}` failed: {err}"),
            },
        }
    }

    /// Formats a concise status summary for `/mcp`.
    #[must_use]
    pub fn format_status(&self) -> String {
        if self.configs.is_empty() {
            return "No MCP servers configured. Add `[mcp_servers.<name>]` in `config.toml` and run `/mcp reload`.".to_string();
        }
        let mut out = format!(
            "MCP servers ({} configured, {} tools mounted):\n",
            self.configs.len(),
            self.tools.len()
        );
        for (name, cfg) in &self.configs {
            let transport = if cfg.command.is_some() {
                "stdio"
            } else {
                "http"
            };
            match self.statuses.get(name) {
                Some(st) if st.connected => {
                    out.push_str(&format!(
                        "  - {name} [{transport}]: connected ({} tools)\n",
                        st.tool_count
                    ));
                }
                Some(st) => {
                    let err = st.error.as_deref().unwrap_or("disconnected");
                    out.push_str(&format!("  - {name} [{transport}]: error ({err})\n"));
                }
                None => {
                    out.push_str(&format!("  - {name} [{transport}]: not connected\n"));
                }
            }
        }
        if !self.tools.is_empty() {
            out.push_str("Mounted tools:\n");
            for tool in &self.tools {
                out.push_str(&format!("  - {}\n", tool.full_name));
            }
        }
        out.push_str("Use `/mcp reload` to reconnect servers and refresh tool definitions.");
        out
    }

    /// Terminates all active stdio child processes and clears client state.
    pub async fn shutdown_all(&mut self) {
        let mut clients = std::mem::take(&mut self.clients);
        for client in clients.values_mut() {
            client.shutdown().await;
        }
    }

    async fn connect_single(
        &mut self,
        server_name: &str,
        cfg: &McpServerConfig,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(McpClient, Vec<McpToolInfo>), String> {
        let mut client = if let Some(cmd) = cfg.command.as_deref() {
            McpClient::Stdio(Box::new(stdio::StdioMcpClient::spawn(
                &self.workspace_root,
                cmd,
                &cfg.args,
                &cfg.env,
            )?))
        } else if let Some(url) = cfg.url.as_deref() {
            McpClient::Http(http::HttpMcpClient::new(url, &cfg.headers, timeout)?)
        } else {
            return Err("missing command or url".to_string());
        };

        let init_id = self.alloc_id();
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "oops",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });

        let init_res = client
            .send_request(
                init_id,
                "initialize",
                Some(init_params),
                timeout,
                cancel.clone(),
            )
            .await;
        if let Err(err) = init_res {
            client.shutdown().await;
            return Err(format!("initialize failed: {err}"));
        }

        // Best-effort initialized notification per MCP spec.
        let _ = client
            .send_notification("notifications/initialized", None, timeout, cancel.clone())
            .await;

        let list_id = self.alloc_id();
        let list_res = client
            .send_request(list_id, "tools/list", Some(json!({})), timeout, cancel)
            .await;
        let list_val = match list_res {
            Ok(v) => v,
            Err(err) => {
                client.shutdown().await;
                return Err(format!("tools/list failed: {err}"));
            }
        };

        let tools = parse_tools_list(server_name, &list_val);
        Ok((client, tools))
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }
}

fn server_timeout(cfg: &McpServerConfig) -> Duration {
    let secs = cfg
        .timeout_secs
        .unwrap_or(DEFAULT_MCP_TIMEOUT_SECS)
        .clamp(1, MAX_MCP_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn sanitize_ident(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn parse_tools_list(server_name: &str, result: &Value) -> Vec<McpToolInfo> {
    let Some(items) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let server_slug = sanitize_ident(server_name);
    let mut out = Vec::new();
    for item in items {
        let Some(remote_name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("MCP tool")
            .to_string();
        let schema_val = item
            .get("inputSchema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        let parameters_schema =
            serde_json::to_string(&schema_val).unwrap_or_else(|_| r#"{"type":"object"}"#.into());
        let full_name = format!("mcp__{server_slug}__{}", sanitize_ident(remote_name));
        out.push(McpToolInfo {
            server: server_name.to_string(),
            remote_name: remote_name.to_string(),
            full_name,
            description,
            parameters_schema,
        });
    }
    out
}

fn parse_tool_call_result(result: &Value) -> ToolOutcome {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            } else if let Ok(raw) = serde_json::to_string(block) {
                parts.push(raw);
            }
        }
    } else if let Ok(raw) = serde_json::to_string(result) {
        parts.push(raw);
    }

    let mut output = parts.join("\n");
    if output.len() > MAX_TOOL_OUTPUT_BYTES {
        let mut cut = MAX_TOOL_OUTPUT_BYTES;
        while cut > 0 && !output.is_char_boundary(cut) {
            cut -= 1;
        }
        output.truncate(cut);
        output.push_str("\n... [MCP output truncated]");
    }
    ToolOutcome {
        ok: !is_error,
        output,
    }
}

pub(super) fn response_matches_id(resp: &JsonRpcResponse, expected_id: u64) -> bool {
    match &resp.id {
        Some(Value::Number(n)) => n.as_u64() == Some(expected_id),
        Some(Value::String(s)) => s.parse::<u64>().ok() == Some(expected_id),
        _ => false,
    }
}

pub(super) fn unwrap_rpc_response(resp: JsonRpcResponse) -> Result<Value, String> {
    if let Some(err) = resp.error {
        return Err(format!("JSON-RPC error {}: {}", err.code, err.message));
    }
    Ok(resp.result.unwrap_or(Value::Null))
}
