use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use oops_proto::{ToolKind, WebSearchConfig, WebSearchProvider};
use reqwest::redirect::Policy;
use serde::Deserialize;
use tokio::net::lookup_host;
use tokio_util::sync::CancellationToken;

use crate::tools::{PendingAction, PreparedCall, ToolOutcome};

const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 5;
const MAX_RAW_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_FORMATTED_OUTPUT_BYTES: usize = 48 * 1024;
const DEFAULT_SEARCH_LIMIT: usize = 5;
const MAX_SEARCH_LIMIT: usize = 10;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebFetchInput {
    url: String,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSearchInput {
    query: String,
    limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) enum PreparedWeb {
    Fetch {
        summary: String,
        url: String,
        max_bytes: usize,
    },
    Search {
        summary: String,
        query: String,
        limit: usize,
        config: Option<WebSearchConfig>,
    },
}

impl PreparedWeb {
    #[must_use]
    pub(crate) fn tool(&self) -> ToolKind {
        match self {
            Self::Fetch { .. } => ToolKind::WebFetch,
            Self::Search { .. } => ToolKind::WebSearch,
        }
    }

    #[must_use]
    pub(crate) fn summary(&self) -> &str {
        match self {
            Self::Fetch { summary, .. } | Self::Search { summary, .. } => summary,
        }
    }

    #[must_use]
    pub(crate) fn target(&self) -> &str {
        match self {
            Self::Fetch { url, .. } => url,
            Self::Search { query, .. } => query,
        }
    }
}

pub(crate) fn prepare_fetch(arguments_json: &str) -> PreparedCall {
    let input = match serde_json::from_str::<WebFetchInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::WebFetch,
                summary: "web_fetch (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `web_fetch`: {err}"),
                },
            };
        }
    };
    let url = input.url.trim().to_string();
    if url.is_empty() {
        return PreparedCall::Immediate {
            tool: ToolKind::WebFetch,
            summary: "web_fetch (empty url)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`url` must not be empty".to_string(),
            },
        };
    }
    let max_bytes = input
        .max_bytes
        .unwrap_or(MAX_FORMATTED_OUTPUT_BYTES)
        .clamp(256, MAX_FORMATTED_OUTPUT_BYTES);
    PreparedCall::Action(PendingAction::Web(PreparedWeb::Fetch {
        summary: format!("web_fetch {url}"),
        url,
        max_bytes,
    }))
}

pub(crate) fn prepare_search(
    arguments_json: &str,
    config: Option<WebSearchConfig>,
) -> PreparedCall {
    let input = match serde_json::from_str::<WebSearchInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::WebSearch,
                summary: "web_search (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `web_search`: {err}"),
                },
            };
        }
    };
    let query = input.query.trim().to_string();
    if query.is_empty() {
        return PreparedCall::Immediate {
            tool: ToolKind::WebSearch,
            summary: "web_search (empty query)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`query` must not be empty".to_string(),
            },
        };
    }
    let limit = input
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    PreparedCall::Action(PendingAction::Web(PreparedWeb::Search {
        summary: format!("web_search {query}"),
        query,
        limit,
        config,
    }))
}

pub(crate) async fn execute(task: PreparedWeb, cancel: CancellationToken) -> ToolOutcome {
    match task {
        PreparedWeb::Fetch { url, max_bytes, .. } => {
            execute_fetch_with_policy(&url, max_bytes, 0, cancel).await
        }
        PreparedWeb::Search {
            query,
            limit,
            config,
            ..
        } => execute_search(&query, limit, config.as_ref(), cancel).await,
    }
}

/// Returns `true` when `ip` belongs to loopback, private, link-local, metadata, CGNAT,
/// unspecified, or otherwise non-public address ranges blocked for SSRF defense.
#[must_use]
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 100.64.0.0/10 (Carrier-grade NAT / shared address space)
        || (oct[0] == 100 && (oct[1] & 0xc0) == 64)
        // 0.0.0.0/8 ("this host on this network")
        || oct[0] == 0
        // 192.0.0.0/24 (IETF protocol assignments) & 198.18.0.0/15 (benchmarking)
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
        || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
        // 240.0.0.0/4 (reserved)
        || oct[0] >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
        // Deprecated site-local (fec0::/10)
        || (seg0 & 0xffc0) == 0xfec0
}

async fn execute_fetch_with_policy(
    initial_url: &str,
    max_output_bytes: usize,
    allow_private_hops: usize,
    cancel: CancellationToken,
) -> ToolOutcome {
    let mut current_url = match reqwest::Url::parse(initial_url) {
        Ok(u) => u,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("invalid URL `{initial_url}`: {err}"),
            };
        }
    };

    for hop in 0..=MAX_REDIRECTS {
        if cancel.is_cancelled() {
            return ToolOutcome {
                ok: false,
                output: "web_fetch cancelled".to_string(),
            };
        }

        if !matches!(current_url.scheme(), "http" | "https") {
            return ToolOutcome {
                ok: false,
                output: format!(
                    "blocked URL scheme `{}`: only `http` and `https` are allowed",
                    current_url.scheme()
                ),
            };
        }

        let Some(host) = current_url.host_str() else {
            return ToolOutcome {
                ok: false,
                output: "URL is missing a host".to_string(),
            };
        };
        let port = current_url.port_or_known_default().unwrap_or(80);
        let safe_addrs =
            match resolve_and_validate_host(host, port, hop < allow_private_hops, &cancel).await {
                Ok(addrs) => addrs,
                Err(reason) => {
                    return ToolOutcome {
                        ok: false,
                        output: reason,
                    };
                }
            };

        let client = match reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(Policy::none())
            .user_agent("oops-agent/0.1")
            .resolve_to_addrs(host, &safe_addrs)
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                return ToolOutcome {
                    ok: false,
                    output: format!("failed to build HTTP client: {err}"),
                };
            }
        };

        let response = tokio::select! {
            () = cancel.cancelled() => {
                return ToolOutcome {
                    ok: false,
                    output: "web_fetch cancelled".to_string(),
                };
            }
            res = client.get(current_url.clone()).send() => match res {
                Ok(resp) => resp,
                Err(err) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!("web_fetch request failed for `{current_url}`: {err}"),
                    };
                }
            }
        };

        let status = response.status();
        if status.is_redirection() {
            if hop >= MAX_REDIRECTS {
                return ToolOutcome {
                    ok: false,
                    output: format!("web_fetch exceeded maximum redirect limit ({MAX_REDIRECTS})"),
                };
            }
            let Some(loc) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return ToolOutcome {
                    ok: false,
                    output: format!("redirect response ({status}) missing Location header"),
                };
            };
            current_url = match current_url.join(loc) {
                Ok(next) => next,
                Err(err) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!("invalid redirect Location `{loc}`: {err}"),
                    };
                }
            };
            continue;
        }

        if !status.is_success() {
            return ToolOutcome {
                ok: false,
                output: format!("web_fetch HTTP {} for `{current_url}`", status.as_u16()),
            };
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let (raw_bytes, raw_truncated) =
            match read_response_bounded(response, MAX_RAW_RESPONSE_BYTES, &cancel).await {
                Ok(pair) => pair,
                Err(msg) => {
                    return ToolOutcome {
                        ok: false,
                        output: msg,
                    };
                }
            };

        let raw_text = String::from_utf8_lossy(&raw_bytes);
        let cleaned = if content_type.contains("text/html") || raw_text.contains("<html") {
            html_to_markdown(&raw_text)
        } else {
            raw_text.into_owned()
        };

        let (mut output, out_truncated) = truncate_utf8(&cleaned, max_output_bytes);
        if raw_truncated || out_truncated {
            output.push_str("\n\n[web_fetch output truncated at byte limit]");
        }
        return ToolOutcome {
            ok: true,
            output: format!("URL: {current_url}\n\n{output}"),
        };
    }

    ToolOutcome {
        ok: false,
        output: format!("web_fetch exceeded maximum redirect limit ({MAX_REDIRECTS})"),
    }
}

async fn resolve_and_validate_host(
    host: &str,
    port: u16,
    allow_private_for_test: bool,
    cancel: &CancellationToken,
) -> Result<Vec<SocketAddr>, String> {
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if !allow_private_for_test && is_blocked_ip(ip) {
            return Err(format!(
                "blocked SSRF request to non-public IP address `{ip}`"
            ));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolved: Vec<SocketAddr> = tokio::select! {
        () = cancel.cancelled() => return Err("web_fetch cancelled".to_string()),
        () = tokio::time::sleep(FETCH_TIMEOUT) => {
            return Err(format!("DNS lookup timed out for host `{host}`"));
        }
        res = lookup_host((bare_host, port)) => {
            res.map_err(|err| format!("failed to resolve host `{host}`: {err}"))?
                .collect()
        }
    };
    if resolved.is_empty() {
        return Err(format!("DNS lookup returned no addresses for `{host}`"));
    }
    if !allow_private_for_test {
        for addr in &resolved {
            if is_blocked_ip(addr.ip()) {
                return Err(format!(
                    "blocked SSRF request: host `{host}` resolved to non-public IP `{}`",
                    addr.ip()
                ));
            }
        }
    }
    Ok(resolved)
}

async fn read_response_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, bool), String> {
    let mut out = Vec::new();
    let mut truncated = false;
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => return Err("web_fetch cancelled".to_string()),
            chunk = response.chunk() => chunk,
        };
        match next {
            Ok(Some(bytes)) => {
                if out.len().saturating_add(bytes.len()) > max_bytes {
                    let take = max_bytes.saturating_sub(out.len());
                    out.extend_from_slice(&bytes[..take]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&bytes);
            }
            Ok(None) => break,
            Err(err) => return Err(format!("failed reading HTTP response body: {err}")),
        }
    }
    Ok((out, truncated))
}

async fn execute_search(
    query: &str,
    limit: usize,
    config: Option<&WebSearchConfig>,
    cancel: CancellationToken,
) -> ToolOutcome {
    let Some(cfg) = config else {
        return ToolOutcome {
            ok: false,
            output: "web_search is not configured; add `[web_search]` with `provider = \"brave\" | \"tavily\" | \"searxng\"` to config.toml".to_string(),
        };
    };

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(SEARCH_TIMEOUT)
        .user_agent("oops-agent/0.1")
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("failed to build search HTTP client: {err}"),
            };
        }
    };

    let req = match cfg.provider {
        WebSearchProvider::Brave => {
            let Some(key) = &cfg.api_key else {
                return ToolOutcome {
                    ok: false,
                    output: "web_search (brave) requires `api_key` in `[web_search]`".to_string(),
                };
            };
            let limit_str = limit.to_string();
            let url = match reqwest::Url::parse_with_params(
                &cfg.endpoint,
                &[("q", query), ("count", limit_str.as_str())],
            ) {
                Ok(u) => u,
                Err(err) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!("invalid web_search endpoint URL: {err}"),
                    };
                }
            };
            client
                .get(url)
                .header("Accept", "application/json")
                .header("X-Subscription-Token", key.expose())
        }
        WebSearchProvider::Tavily => {
            let Some(key) = &cfg.api_key else {
                return ToolOutcome {
                    ok: false,
                    output: "web_search (tavily) requires `api_key` in `[web_search]`".to_string(),
                };
            };
            let payload = serde_json::json!({
                "api_key": key.expose(),
                "query": query,
                "max_results": limit,
            });
            let body = serde_json::to_vec(&payload).unwrap_or_default();
            client
                .post(&cfg.endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
        }
        WebSearchProvider::Searxng => {
            let url = match reqwest::Url::parse_with_params(
                &cfg.endpoint,
                &[("q", query), ("format", "json")],
            ) {
                Ok(u) => u,
                Err(err) => {
                    return ToolOutcome {
                        ok: false,
                        output: format!("invalid web_search endpoint URL: {err}"),
                    };
                }
            };
            let mut r = client.get(url).header("Accept", "application/json");
            if let Some(key) = &cfg.api_key {
                r = r.bearer_auth(key.expose());
            }
            r
        }
    };

    let response = tokio::select! {
        () = cancel.cancelled() => {
            return ToolOutcome {
                ok: false,
                output: "web_search cancelled".to_string(),
            };
        }
        res = req.send() => match res {
            Ok(resp) => resp,
            Err(err) => {
                return ToolOutcome {
                    ok: false,
                    output: format!("web_search request failed: {err}"),
                };
            }
        }
    };

    if !response.status().is_success() {
        return ToolOutcome {
            ok: false,
            output: format!(
                "web_search backend returned HTTP {}",
                response.status().as_u16()
            ),
        };
    }

    let (bytes, _) = match read_response_bounded(response, MAX_RAW_RESPONSE_BYTES, &cancel).await {
        Ok(b) => b,
        Err(msg) => {
            return ToolOutcome {
                ok: false,
                output: msg,
            };
        }
    };

    let parsed: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(val) => val,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("failed to parse web_search JSON response: {err}"),
            };
        }
    };

    let hits = extract_search_hits(cfg.provider, &parsed, limit);
    if hits.is_empty() {
        return ToolOutcome {
            ok: true,
            output: format!("No search results found for `{query}`."),
        };
    }

    let mut out = format!("Search results for `{query}`:\n");
    for (idx, (title, url, snippet)) in hits.into_iter().enumerate() {
        out.push_str(&format!("\n{}. **{}**\n   {}\n", idx + 1, title, url));
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
    }
    ToolOutcome {
        ok: true,
        output: out,
    }
}

fn extract_search_hits(
    provider: WebSearchProvider,
    val: &serde_json::Value,
    limit: usize,
) -> Vec<(String, String, String)> {
    let arr_opt = match provider {
        WebSearchProvider::Brave => val.pointer("/web/results").and_then(|v| v.as_array()),
        WebSearchProvider::Tavily | WebSearchProvider::Searxng => {
            val.get("results").and_then(|v| v.as_array())
        }
    };
    let Some(arr) = arr_opt else {
        return Vec::new();
    };
    arr.iter()
        .take(limit)
        .filter_map(|item| {
            let title = item.get("title")?.as_str()?.trim().to_string();
            let url = item.get("url")?.as_str()?.trim().to_string();
            let snippet = item
                .get("description")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("snippet"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            Some((title, url, snippet))
        })
        .collect()
}

/// Converts HTML into concise, readable Markdown by stripping scripts/styles and
/// preserving headings, paragraphs, list items, code blocks, and links.
#[must_use]
pub(crate) fn html_to_markdown(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut skip_tag: Option<&'static str> = None;
    let mut active_link_href: Option<String> = None;
    let mut active_link_text = String::new();

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = html[i..].find('>')
        {
            let tag_raw = &html[i + 1..i + rel_end];
            i += rel_end + 1;

            let trimmed = tag_raw.trim();
            let is_close = trimmed.starts_with('/');
            let name_part = trimmed
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            if let Some(skip) = skip_tag {
                if is_close && name_part == skip {
                    skip_tag = None;
                }
                continue;
            }

            if !is_close && matches!(name_part.as_str(), "script" | "style" | "noscript" | "svg") {
                skip_tag = Some(match name_part.as_str() {
                    "script" => "script",
                    "style" => "style",
                    "noscript" => "noscript",
                    _ => "svg",
                });
                continue;
            }

            match (is_close, name_part.as_str()) {
                (false, "h1") => out.push_str("\n\n# "),
                (false, "h2") => out.push_str("\n\n## "),
                (false, "h3") => out.push_str("\n\n### "),
                (false, "h4") => out.push_str("\n\n#### "),
                (false, "h5") => out.push_str("\n\n##### "),
                (false, "h6") => out.push_str("\n\n###### "),
                (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section") => {
                    out.push_str("\n\n");
                }
                (false, "br") => out.push('\n'),
                (false, "li") => out.push_str("\n- "),
                (false, "pre") => out.push_str("\n```\n"),
                (true, "pre") => out.push_str("\n```\n"),
                (false, "code") | (true, "code") => {
                    if active_link_href.is_some() {
                        active_link_text.push('`');
                    } else {
                        out.push('`');
                    }
                }
                (false, "a") => {
                    if let Some(href) = extract_href_attr(tag_raw) {
                        active_link_href = Some(href);
                        active_link_text.clear();
                    }
                }
                (true, "a") => {
                    if let Some(href) = active_link_href.take() {
                        let label = active_link_text.trim();
                        if label.is_empty() {
                            out.push_str(&href);
                        } else {
                            out.push_str(&format!("[{label}]({href})"));
                        }
                        active_link_text.clear();
                    }
                }
                _ => {}
            }
            continue;
        }

        if skip_tag.is_some() {
            let step = html[i..].chars().next().map_or(1, char::len_utf8);
            i = html[i + step..]
                .find('<')
                .map(|rel| i + step + rel)
                .unwrap_or(html.len());
            continue;
        }

        if bytes[i] == b'<' {
            // Unclosed `<` with no matching `>` left in the document (e.g. a bare `<` or a
            // >256 KiB response truncated mid-tag); advance past it to guarantee termination.
            if active_link_href.is_some() {
                active_link_text.push('<');
            } else {
                out.push('<');
            }
            i += 1;
            continue;
        }

        let next_lt = html[i..].find('<').map(|rel| i + rel).unwrap_or(html.len());
        let decoded = decode_html_entities(&html[i..next_lt]);
        if active_link_href.is_some() {
            active_link_text.push_str(&decoded);
        } else {
            out.push_str(&decoded);
        }
        i = next_lt;
    }

    collapse_blank_lines(&out)
}

fn extract_href_attr(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let idx = lower.find("href=")?;
    let rest = &tag[idx + 5..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        Some(quoted[..end].trim().to_string())
    } else if let Some(quoted) = rest.strip_prefix('\'') {
        let end = quoted.find('\'')?;
        Some(quoted[..end].trim().to_string())
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn collapse_blank_lines(input: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = true;
    for raw in input.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn web_fetch_blocks_ssrf_loopback_metadata_private_and_redirects() {
        let blocked_urls = [
            "http://127.0.0.1:8080/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/admin",
            "http://192.168.1.1/",
            "http://172.16.0.5/",
            "http://[::1]:8080/",
            "file:///etc/passwd",
        ];
        for url in blocked_urls {
            let outcome = execute_fetch_with_policy(url, 8192, 0, CancellationToken::new()).await;
            assert!(!outcome.ok, "URL `{url}` must be blocked");
            assert!(
                outcome.output.contains("blocked SSRF")
                    || outcome.output.contains("blocked URL scheme"),
                "unexpected error for `{url}`: {}",
                outcome.output
            );
        }

        // Redirect from hop 0 to metadata IP 169.254.169.254 must be blocked on hop 1!
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let redir_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await;
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
        });
        let redir_url = format!("http://{addr}/redir");
        let redir_outcome =
            execute_fetch_with_policy(&redir_url, 8192, 1, CancellationToken::new()).await;
        redir_server.await.expect("redir server");
        assert!(!redir_outcome.ok, "redirect to metadata IP must be blocked");
        assert!(
            redir_outcome.output.contains("blocked SSRF"),
            "got: {}",
            redir_outcome.output
        );

        assert!(is_blocked_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().expect("v6 mapped")
        )));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
    }

    #[tokio::test]
    async fn web_fetch_cleans_html_to_markdown_and_enforces_byte_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = concat!(
            "<html><head><style>body{color:red}</style><script>alert(1)</script></head>",
            "<body><h1>Guide</h1><p>Read <a href=\"https://example.com/docs\">the docs</a> &amp; test.</p>",
            "<ul><li>Item A</li><li>Item B</li></ul></body></html>"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await;
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
        });

        let url = format!("http://{addr}/page");
        let outcome = execute_fetch_with_policy(&url, 4096, 1, CancellationToken::new()).await;
        server.await.expect("server");

        assert!(outcome.ok, "got error: {}", outcome.output);
        assert!(outcome.output.contains("# Guide"));
        assert!(
            outcome
                .output
                .contains("[the docs](https://example.com/docs) & test.")
        );
        assert!(outcome.output.contains("- Item A"));
        assert!(!outcome.output.contains("alert(1)"));
        assert!(!outcome.output.contains("color:red"));
    }

    #[test]
    fn html_to_markdown_terminates_on_unclosed_tags_and_utf8_scripts() {
        let truncated = "<html><body><h1>Title</h1><p>Hello</p><div class=\"cut";
        let md = html_to_markdown(truncated);
        assert!(md.contains("# Title"));
        assert!(md.contains("Hello"));

        let bare_lt = "a < b < c";
        assert_eq!(html_to_markdown(bare_lt), "a < b < c");

        let utf8_script = "<script>const s = '你好世界';</script><p>ok</p>";
        assert_eq!(html_to_markdown(utf8_script), "ok");
    }

    #[tokio::test]
    async fn web_search_handles_unconfigured_and_configured_searxng_backend() {
        let unconf = execute_search("rust async", 3, None, CancellationToken::new()).await;
        assert!(!unconf.ok);
        assert!(unconf.output.contains("web_search is not configured"));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let json_body = r#"{"results":[{"title":"Rust Docs","url":"https://doc.rust-lang.org","content":"Official Rust documentation"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            json_body.len(),
            json_body
        );
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await;
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
        });

        let cfg = WebSearchConfig {
            provider: WebSearchProvider::Searxng,
            endpoint: format!("http://{addr}/search"),
            api_key: None,
        };
        let res = execute_search("rust docs", 3, Some(&cfg), CancellationToken::new()).await;
        server.await.expect("server");

        assert!(res.ok, "got error: {}", res.output);
        assert!(res.output.contains("Rust Docs"));
        assert!(res.output.contains("https://doc.rust-lang.org"));
        assert!(res.output.contains("Official Rust documentation"));

        // Redirects must not be followed so search API keys cannot leak across hosts/schemes.
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let redir_addr = redir_listener.local_addr().expect("addr");
        let redir_srv = tokio::spawn(async move {
            let (mut sock, _) = redir_listener.accept().await.expect("accept");
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await;
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let brave_cfg = WebSearchConfig {
            provider: WebSearchProvider::Brave,
            endpoint: format!("http://{redir_addr}/search"),
            api_key: Some(oops_proto::SecretString::new("BSA-SECRET-KEY").expect("key")),
        };
        let redir_res = execute_search("test", 3, Some(&brave_cfg), CancellationToken::new()).await;
        redir_srv.await.expect("redir server");
        assert!(!redir_res.ok, "302 redirect must be rejected");
        assert!(redir_res.output.contains("HTTP 302"));
    }
}
