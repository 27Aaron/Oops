use std::collections::HashSet;
use std::path::Path;

use oops_proto::ToolCallId;

use crate::llm::Message;

/// Hard maximum image size accepted for multimodal attachments (5 MiB).
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

const IMAGE_ATTACHED_HEADER: &str = "[image attached: ";
const IMAGE_OPEN_PREFIX: &str = "<oops_image ";
const IMAGE_CLOSE_TAG: &str = "</oops_image>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageAttachment {
    pub(crate) media_type: String,
    pub(crate) display_path: String,
    pub(crate) byte_len: usize,
    pub(crate) data_base64: String,
}

impl ImageAttachment {
    #[must_use]
    pub(crate) fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

/// Returns true if `path` has a supported image file extension (PNG, JPEG, WebP, or GIF).
#[must_use]
pub(crate) fn is_supported_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .is_some_and(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif"))
}

/// Detects PNG, JPEG, WebP, or GIF media type from magic bytes (verified against header).
#[must_use]
pub fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    None
}

/// Encodes an image attachment into the normalized text+image envelope transported inside
/// `Message::User` / `Message::Tool` and decoded by every provider adapter.
#[must_use]
pub(crate) fn format_image_block(display_path: &str, media_type: &str, bytes: &[u8]) -> String {
    let safe_path = display_path.replace(['"', '<', '>', '\n', '\r'], "_");
    let b64 = encode_base64(bytes);
    format!(
        "{IMAGE_ATTACHED_HEADER}{safe_path} ({media_type}, {} bytes)]\n<oops_image media_type=\"{media_type}\" path=\"{safe_path}\" bytes=\"{}\">{b64}</oops_image>",
        bytes.len(),
        bytes.len()
    )
}

/// Splits a message body into plain text (with validated image envelopes stripped) and decoded
/// [`ImageAttachment`]s.
///
/// Only strictly validated `<oops_image ...>...</oops_image>` envelopes with a supported MIME
/// type, exact byte length, valid RFC 4648 base64 payload, and matching image magic bytes are
/// extracted; literal source code or malformed tags remain verbatim text.
#[must_use]
pub(crate) fn split_text_and_images(content: &str) -> (String, Vec<ImageAttachment>) {
    if !content.contains(IMAGE_OPEN_PREFIX) {
        return (content.to_string(), Vec::new());
    }

    let mut text_out = String::with_capacity(content.len());
    let mut images = Vec::new();
    let mut rest = content;

    while let Some(open_idx) = rest.find(IMAGE_OPEN_PREFIX) {
        text_out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + IMAGE_OPEN_PREFIX.len()..];
        let Some(gt_idx) = after_open.find('>') else {
            text_out.push_str(&rest[open_idx..]);
            return (text_out, images);
        };
        let attrs = &after_open[..gt_idx];
        let body_start = &after_open[gt_idx + 1..];
        let Some(close_idx) = body_start.find(IMAGE_CLOSE_TAG) else {
            text_out.push_str(&rest[open_idx..]);
            return (text_out, images);
        };

        let b64 = &body_start[..close_idx];
        if let Some(attachment) = parse_validated_image_envelope(attrs, b64) {
            images.push(attachment);
            rest = &body_start[close_idx + IMAGE_CLOSE_TAG.len()..];
        } else {
            // Not a genuine image envelope (e.g. Rust source code or prose discussing the tag):
            // keep it untouched as literal text and continue scanning after the prefix.
            text_out.push_str(IMAGE_OPEN_PREFIX);
            rest = after_open;
        }
    }

    text_out.push_str(rest);
    if images.is_empty() {
        (content.to_string(), images)
    } else {
        (text_out.trim().to_string(), images)
    }
}

/// Collects tool-call IDs that originated from the built-in `read` tool, which is the only
/// tool permitted to produce multimodal image attachments.
#[must_use]
pub(crate) fn image_capable_tool_calls(messages: &[Message]) -> HashSet<&ToolCallId> {
    let mut ids = HashSet::new();
    for msg in messages {
        if let Message::Assistant { tool_calls, .. } = msg {
            for tc in tool_calls {
                if tc.name == "read" {
                    ids.insert(&tc.id);
                }
            }
        }
    }
    ids
}

/// Splits a `Message::Tool` body into text and images only when the tool call originated from
/// `read` (and begins with the trusted image header emitted for binary images, never numbered
/// UTF-8 source lines like `"1| ..."`).
#[must_use]
pub(crate) fn split_tool_text_and_images(
    content: &str,
    allow_tool_images: bool,
) -> (String, Vec<ImageAttachment>) {
    if !allow_tool_images || !content.starts_with(IMAGE_ATTACHED_HEADER) {
        return (content.to_string(), Vec::new());
    }
    split_text_and_images(content)
}

/// Replaces validated `<oops_image ...>base64</oops_image>` tags with compact human-readable labels for UI display.
#[must_use]
pub fn redact_image_blocks_for_display(content: &str) -> String {
    if !content.contains(IMAGE_OPEN_PREFIX) {
        return content.to_string();
    }
    let (text, _images) = split_text_and_images(content);
    text
}

/// Returns true if any message in the request carries a verified multimodal image attachment.
#[must_use]
pub(crate) fn request_contains_images(messages: &[Message]) -> bool {
    let read_ids = image_capable_tool_calls(messages);
    messages.iter().any(|msg| match msg {
        Message::User { content } => !split_text_and_images(content).1.is_empty(),
        Message::Tool {
            tool_call_id,
            content,
            ..
        } => !split_tool_text_and_images(content, read_ids.contains(tool_call_id))
            .1
            .is_empty(),
        Message::Assistant { .. } => false,
    })
}

fn parse_validated_image_envelope(attrs: &str, b64: &str) -> Option<ImageAttachment> {
    let media_type = extract_attr(attrs, "media_type")?;
    if !matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return None;
    }
    let display_path = extract_attr(attrs, "path")?;
    if display_path.is_empty() {
        return None;
    }
    let byte_len = extract_attr(attrs, "bytes")?.parse::<usize>().ok()?;
    if byte_len == 0 || (byte_len as u64) > MAX_IMAGE_BYTES {
        return None;
    }
    let decoded = decode_base64_strict(b64, byte_len)?;
    if decoded.len() != byte_len {
        return None;
    }
    if detect_image_media_type(&decoded) != Some(media_type) {
        return None;
    }
    Some(ImageAttachment {
        media_type: media_type.to_string(),
        display_path: display_path.to_string(),
        byte_len,
        data_base64: b64.to_string(),
    })
}

/// Strict RFC 4648 Base64 decoder rejecting non-alphabet bytes, invalid padding, or unexpected lengths.
fn decode_base64_strict(input: &str, expected_len: usize) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let expected_b64_len = expected_len.div_ceil(3).checked_mul(4)?;
    if bytes.len() != expected_b64_len {
        return None;
    }

    let mut out = Vec::with_capacity(expected_len);
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let is_last = (chunk_idx + 1) * 4 == bytes.len();
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';

        if pad_c && (!pad_d || !is_last) {
            return None;
        }
        if pad_d && !is_last {
            return None;
        }

        out.push((a << 2) | (b >> 4));
        if pad_c {
            if (b & 0x0f) != 0 {
                return None;
            }
        } else {
            let c = b64_val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if pad_d {
                if (c & 0x03) != 0 {
                    return None;
                }
            } else {
                let d = b64_val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Returns `false` for known text-only models so callers get an immediate, actionable error
/// instead of an opaque upstream 400 response.
#[must_use]
pub(crate) fn model_supports_vision(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    let text_only_prefixes = [
        "o1-mini",
        "o1-preview",
        "gpt-3.5",
        "text-",
        "deepseek-chat",
        "deepseek-reasoner",
        "deepseek-r1",
        "deepseek-v3",
        "codellama",
        "qwen2.5-coder",
        "qwen-coder",
        "starcoder",
    ];
    !(text_only_prefixes.iter().any(|p| lower.starts_with(p))
        || lower.contains("text-only")
        || lower.contains("no-vision"))
}

/// RFC 4648 standard Base64 encoder.
#[must_use]
pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn extract_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let start = attrs.find(&needle)? + needle.len();
    let rest = &attrs[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_magic_bytes_round_trips_image_blocks_and_checks_vision_models() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        assert_eq!(detect_image_media_type(&png), Some("image/png"));
        assert_eq!(
            detect_image_media_type(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_media_type(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(
            detect_image_media_type(b"GIF89a\x01\x00"),
            Some("image/gif")
        );
        assert_eq!(detect_image_media_type(b"plain text"), None);

        let block = format_image_block("ui/shot.png", "image/png", &png);
        let (text, imgs) = split_text_and_images(&block);
        assert!(text.contains("[image attached: ui/shot.png (image/png, 11 bytes)]"));
        assert!(!text.contains("<oops_image"));
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].media_type, "image/png");
        assert_eq!(imgs[0].display_path, "ui/shot.png");
        assert_eq!(imgs[0].data_base64, encode_base64(&png));

        assert!(model_supports_vision("claude-sonnet-4-20250514"));
        assert!(model_supports_vision("gpt-4o-mini"));
        assert!(model_supports_vision("gpt-5"));
        assert!(!model_supports_vision("deepseek-reasoner"));
        assert!(!model_supports_vision("o1-mini"));
        assert!(!model_supports_vision("local-text-only-7b"));
    }
}
