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

/// Attempts to read an image from the system clipboard (`wl-paste`, `xclip`, or `pngpaste`),
/// validates magic bytes and size cap, and saves it into `<workspace>/.oops/clipboard/` returning
/// the workspace-relative `@` mention path.
pub(super) fn save_clipboard_image(workspace_root: &std::path::Path) -> Result<String, String> {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
        ("pngpaste", &["-"]),
    ];

    let mut image_bytes: Option<Vec<u8>> = None;
    for (bin, args) in candidates {
        let Ok(out) = std::process::Command::new(bin).args(*args).output() else {
            continue;
        };
        if out.status.success() && !out.stdout.is_empty() {
            image_bytes = Some(out.stdout);
            break;
        }
    }

    let bytes = image_bytes.ok_or_else(|| {
        "no PNG image found on system clipboard (tried wl-paste, xclip, pngpaste)".to_string()
    })?;
    if bytes.len() as u64 > oops_agent::media::MAX_IMAGE_BYTES {
        return Err(format!(
            "clipboard image ({} bytes) exceeds {} byte limit",
            bytes.len(),
            oops_agent::media::MAX_IMAGE_BYTES
        ));
    }
    let Some(mime) = oops_agent::media::detect_image_media_type(&bytes) else {
        return Err("clipboard content is not a valid PNG, JPEG, WebP, or GIF image".to_string());
    };
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };

    let dir = oops_agent::ensure_contained_subdir(workspace_root, &[".oops", "clipboard"], true)
        .map_err(|err| format!("failed to resolve clipboard image directory: {err}"))?;
    let name = format!("clip-{}.{ext}", oops_proto::EntryId::generate());
    let dest = dir.join(&name);
    std::fs::write(&dest, &bytes)
        .map_err(|err| format!("failed to save clipboard image: {err}"))?;
    Ok(format!(".oops/clipboard/{name}"))
}
