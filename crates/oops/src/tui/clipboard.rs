/// Maximum raw payload bytes copied via OSC 52 to stay within common terminal buffer limits.
pub(super) const MAX_OSC52_BYTES: usize = 100 * 1024;

/// Builds a standard OSC 52 clipboard write escape sequence (`ESC ] 52 ; c ; <base64> BEL`).
/// Returns `Err` when `text` is empty or exceeds [`MAX_OSC52_BYTES`].
pub(super) fn build_osc52_sequence(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("nothing to copy (empty content)".to_string());
    }
    if text.len() > MAX_OSC52_BYTES {
        return Err(format!(
            "content ({} bytes) exceeds OSC 52 clipboard limit ({MAX_OSC52_BYTES} bytes)",
            text.len()
        ));
    }
    let encoded = base64_encode(text.as_bytes());
    Ok(format!("\x1b]52;c;{encoded}\x07"))
}

pub(super) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);

    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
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
