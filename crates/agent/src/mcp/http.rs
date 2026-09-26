use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, MAX_MCP_RESPONSE_BYTES,
    response_matches_id, unwrap_rpc_response,
};

pub(super) struct HttpMcpClient {
    client: reqwest::Client,
    url: String,
    extra_headers: HeaderMap,
    session_id: Option<String>,
}

impl HttpMcpClient {
    pub(super) fn new(
        url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let mut extra_headers = HeaderMap::new();
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|err| format!("invalid MCP HTTP header name `{k}`: {err}"))?;
            let val = HeaderValue::from_str(v)
                .map_err(|err| format!("invalid MCP HTTP header value for `{k}`: {err}"))?;
            extra_headers.insert(name, val);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|err| format!("failed to build MCP HTTP client: {err}"))?;
        Ok(Self {
            client,
            url: url.trim().to_string(),
            extra_headers,
            session_id: None,
        })
    }

    pub(super) async fn send_request(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, String> {
        let req = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        let body = serde_json::to_vec(&req).map_err(|e| format!("encode HTTP MCP request: {e}"))?;
        let resp = self.post_json(body, timeout, cancel.clone()).await?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(sid.to_string());
        }

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let raw_bytes = read_bounded_body(resp, cancel).await?;
        let text = String::from_utf8_lossy(&raw_bytes);

        if !status.is_success() {
            return Err(format!(
                "MCP HTTP status {}: {}",
                status.as_u16(),
                text.trim().chars().take(240).collect::<String>()
            ));
        }

        if content_type.contains("text/event-stream") {
            return parse_sse_json_rpc(&text, id);
        }

        let parsed: JsonRpcResponse = serde_json::from_str(text.trim())
            .map_err(|err| format!("invalid JSON-RPC response from MCP HTTP server: {err}"))?;
        unwrap_rpc_response(parsed)
    }

    pub(super) async fn send_notification(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params,
        };
        let body = serde_json::to_vec(&notif).map_err(|e| format!("encode HTTP notify: {e}"))?;
        let _ = self.post_json(body, timeout, cancel).await?;
        Ok(())
    }

    async fn post_json(
        &self,
        body: Vec<u8>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<reqwest::Response, String> {
        let mut req = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .headers(self.extra_headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(body);
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        tokio::select! {
            () = cancel.cancelled() => Err("MCP HTTP request cancelled".to_string()),
            res = req.send() => res.map_err(|err| format!("MCP HTTP request failed: {err}")),
        }
    }
}

async fn read_bounded_body(
    resp: reqwest::Response,
    cancel: CancellationToken,
) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => return Err("MCP HTTP read cancelled".to_string()),
            item = stream.next() => item,
        };
        match next {
            None => break,
            Some(Err(err)) => return Err(format!("MCP HTTP body read failed: {err}")),
            Some(Ok(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > MAX_MCP_RESPONSE_BYTES {
                    return Err(format!(
                        "MCP HTTP response exceeded maximum size ({MAX_MCP_RESPONSE_BYTES} bytes)"
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
        }
    }
    Ok(buf)
}

fn parse_sse_json_rpc(body: &str, expected_id: u64) -> Result<Value, String> {
    let mut data_lines: Vec<&str> = Vec::new();

    for raw_line in body.lines().chain(std::iter::once("")) {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(joined.trim())
                    && response_matches_id(&resp, expected_id)
                {
                    return unwrap_rpc_response(resp);
                }
            }
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }

    Err("MCP SSE stream ended without a matching JSON-RPC response".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sse_json_rpc_rejects_mismatched_response_id() {
        let sse = "data: {\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"wrong\":true}}\n\n";
        let err = parse_sse_json_rpc(sse, 1).expect_err("mismatched id must fail");
        assert!(err.contains("without a matching JSON-RPC response"));
    }
}
