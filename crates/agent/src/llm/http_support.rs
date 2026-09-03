use std::time::Duration;

use futures_util::StreamExt;
use reqwest::StatusCode;
use serde::Deserialize;

use crate::AgentError;

const MAX_ERROR_BODY_BYTES: usize = 4096;

pub(crate) fn build_http_client(timeout: Duration) -> Result<reqwest::Client, AgentError> {
    reqwest::Client::builder()
        .connect_timeout(timeout)
        .build()
        .map_err(|err| AgentError::Provider {
            message: format!("failed to construct HTTP client: {err}"),
        })
}

pub(crate) async fn read_sanitized_error_body(
    response: reqwest::Response,
    status: StatusCode,
) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
    }

    if let Ok(parsed) = serde_json::from_slice::<WireErrorEnvelope>(&body) {
        return format!("HTTP {status}: {}", parsed.error.message);
    }

    let text = String::from_utf8_lossy(&body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {trimmed}")
    }
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    error: WireErrorDetail,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    pub(crate) async fn spawn_single_response_server(
        path: &str,
        chunks: Vec<Vec<u8>>,
        stall_after_chunks: bool,
        hold_open: Option<Arc<Notify>>,
    ) -> (String, Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock server");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured);

        let task = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };

            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_length: usize = 0;
            let mut header_end: Option<usize> = None;

            while let Ok(n) = socket.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req_buf.len() >= end + content_length
                {
                    break;
                }
            }

            *captured_clone.lock().expect("lock captured") =
                String::from_utf8_lossy(&req_buf).into_owned();

            for chunk in chunks {
                if socket.write_all(&chunk).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
            }

            if stall_after_chunks && let Some(notify) = hold_open {
                notify.notified().await;
            }
        });

        (format!("http://{addr}{path}"), captured, task)
    }
}
