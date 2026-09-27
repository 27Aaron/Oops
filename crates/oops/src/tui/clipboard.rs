use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Maximum raw payload bytes copied via OSC 52 to stay within common terminal buffer limits.
pub(super) const MAX_OSC52_BYTES: usize = 100 * 1024;
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(15);

#[derive(Debug, PartialEq, Eq)]
enum ClipboardReadError {
    Unavailable,
    TooLarge,
    TimedOut,
}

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

fn run_clipboard_command_bounded(
    bin: &str,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, ClipboardReadError> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ClipboardReadError::Unavailable)?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ClipboardReadError::Unavailable);
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        let res = stdout.take(limit).read_to_end(&mut buf);
        let _ = tx.send(res.map(|_| buf));
    });

    let deadline = Instant::now() + timeout;
    let bytes = loop {
        match rx.try_recv() {
            Ok(Ok(data)) => {
                if data.len() > max_bytes {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    return Err(ClipboardReadError::TooLarge);
                }
                break data;
            }
            Ok(Err(_)) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return Err(ClipboardReadError::Unavailable);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return Err(ClipboardReadError::Unavailable);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    return Err(ClipboardReadError::TimedOut);
                }
                std::thread::sleep(CLIPBOARD_POLL_INTERVAL);
            }
        }
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    return Err(ClipboardReadError::TimedOut);
                }
                std::thread::sleep(CLIPBOARD_POLL_INTERVAL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return Err(ClipboardReadError::Unavailable);
            }
        }
    };
    let _ = reader_handle.join();

    if status.success() && !bytes.is_empty() {
        Ok(bytes)
    } else {
        Err(ClipboardReadError::Unavailable)
    }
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

    let max_bytes = usize::try_from(oops_agent::media::MAX_IMAGE_BYTES).unwrap_or(5 * 1024 * 1024);
    let mut image_bytes: Option<Vec<u8>> = None;
    for (bin, args) in candidates {
        match run_clipboard_command_bounded(bin, args, max_bytes, CLIPBOARD_CMD_TIMEOUT) {
            Ok(bytes) => {
                image_bytes = Some(bytes);
                break;
            }
            Err(ClipboardReadError::TooLarge) => {
                return Err(format!(
                    "clipboard image exceeds {} byte limit",
                    oops_agent::media::MAX_IMAGE_BYTES
                ));
            }
            Err(ClipboardReadError::TimedOut) => {
                return Err(format!(
                    "clipboard command `{bin}` timed out after {}s",
                    CLIPBOARD_CMD_TIMEOUT.as_secs()
                ));
            }
            Err(ClipboardReadError::Unavailable) => continue,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn bounded_clipboard_reader_enforces_byte_limit_and_timeout() {
        let ok = run_clipboard_command_bounded(
            "sh",
            &["-c", "printf 'hello'"],
            64,
            Duration::from_secs(2),
        )
        .expect("within limit");
        assert_eq!(ok, b"hello");

        let too_large = run_clipboard_command_bounded(
            "sh",
            &["-c", "dd if=/dev/zero bs=1024 count=4 2>/dev/null"],
            512,
            Duration::from_secs(2),
        )
        .expect_err("oversized output must fail");
        assert_eq!(too_large, ClipboardReadError::TooLarge);

        let timed_out = run_clipboard_command_bounded(
            "sh",
            &["-c", "sleep 30"],
            64,
            Duration::from_millis(120),
        )
        .expect_err("stalled command must time out");
        assert_eq!(timed_out, ClipboardReadError::TimedOut);
    }
}
