use oops_proto::OopsError;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
const DEFAULT_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// 按字节缓存行，避免跨 TCP 分片截断 UTF-8 字符并约束单行/单帧内存上限。
#[derive(Debug)]
pub(crate) struct SseParser {
    line_buf: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
    frame_data_bytes: usize,
    bom_checked: bool,
    bom_buf: [u8; 3],
    bom_len: usize,
    pending_cr: bool,
    max_line_bytes: usize,
    max_frame_bytes: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::with_limits(DEFAULT_MAX_LINE_BYTES, DEFAULT_MAX_FRAME_BYTES)
    }
}

impl SseParser {
    pub(crate) fn with_limits(max_line_bytes: usize, max_frame_bytes: usize) -> Self {
        Self {
            line_buf: Vec::new(),
            event: None,
            data_lines: Vec::new(),
            frame_data_bytes: 0,
            bom_checked: false,
            bom_buf: [0; 3],
            bom_len: 0,
            pending_cr: false,
            max_line_bytes,
            max_frame_bytes,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, OopsError> {
        let mut frames = Vec::new();
        for &byte in chunk {
            if !self.bom_checked {
                if byte == UTF8_BOM[self.bom_len] {
                    self.bom_buf[self.bom_len] = byte;
                    self.bom_len += 1;
                    if self.bom_len == UTF8_BOM.len() {
                        self.bom_checked = true;
                        self.bom_len = 0;
                    }
                    continue;
                }
                self.bom_checked = true;
                let replay_len = self.bom_len;
                self.bom_len = 0;
                let replay = self.bom_buf;
                for &b in &replay[..replay_len] {
                    self.push_byte(b, &mut frames)?;
                }
            }
            self.push_byte(byte, &mut frames)?;
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<Vec<SseFrame>, OopsError> {
        let mut frames = Vec::new();
        if !self.bom_checked {
            self.bom_checked = true;
            let replay_len = self.bom_len;
            self.bom_len = 0;
            let replay = self.bom_buf;
            for &b in &replay[..replay_len] {
                self.push_byte(b, &mut frames)?;
            }
        }
        self.pending_cr = false;
        if !self.line_buf.is_empty()
            && let Some(frame) = self.commit_line()?
        {
            frames.push(frame);
        }
        if let Some(frame) = self.flush_frame() {
            frames.push(frame);
        }
        Ok(frames)
    }

    fn push_byte(&mut self, byte: u8, frames: &mut Vec<SseFrame>) -> Result<(), OopsError> {
        if self.pending_cr {
            self.pending_cr = false;
            if byte == b'\n' {
                return Ok(());
            }
        }

        match byte {
            b'\n' => {
                if let Some(frame) = self.commit_line()? {
                    frames.push(frame);
                }
            }
            b'\r' => {
                if let Some(frame) = self.commit_line()? {
                    frames.push(frame);
                }
                self.pending_cr = true;
            }
            other => {
                if self.line_buf.len() >= self.max_line_bytes {
                    return Err(OopsError::Protocol(format!(
                        "SSE line exceeds limit of {} bytes",
                        self.max_line_bytes
                    )));
                }
                self.line_buf.push(other);
            }
        }
        Ok(())
    }

    fn commit_line(&mut self) -> Result<Option<SseFrame>, OopsError> {
        let line = String::from_utf8_lossy(&self.line_buf).into_owned();
        self.line_buf.clear();
        self.process_line(&line)
    }

    fn process_line(&mut self, line: &str) -> Result<Option<SseFrame>, OopsError> {
        if line.is_empty() {
            return Ok(self.flush_frame());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = match line.split_once(':') {
            Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                let total = self.frame_data_bytes.saturating_add(value.len());
                if total > self.max_frame_bytes {
                    return Err(OopsError::Protocol(format!(
                        "SSE frame exceeds limit of {} bytes",
                        self.max_frame_bytes
                    )));
                }
                self.event = Some(value.to_owned());
            }
            "data" => {
                let sep = usize::from(!self.data_lines.is_empty());
                let next_data_bytes = self
                    .frame_data_bytes
                    .saturating_add(sep)
                    .saturating_add(value.len());
                let event_bytes = self.event.as_ref().map_or(0, String::len);
                if next_data_bytes.saturating_add(event_bytes) > self.max_frame_bytes {
                    return Err(OopsError::Protocol(format!(
                        "SSE frame exceeds limit of {} bytes",
                        self.max_frame_bytes
                    )));
                }
                self.frame_data_bytes = next_data_bytes;
                self.data_lines.push(value.to_owned());
            }
            _ => {}
        }
        Ok(None)
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        self.frame_data_bytes = 0;
        if self.data_lines.is_empty() {
            self.event = None;
            return None;
        }
        let frame = SseFrame {
            event: self.event.take(),
            data: self.data_lines.join("\n"),
        };
        self.data_lines.clear();
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_utf8_crlf_and_multiline_data() {
        let mut parser = SseParser::default();
        let raw = b": keepalive\r\nevent: content_block_delta\r\ndata: \xe4\xbd\xa0\xe5\xa5\xbd\r\ndata: world\r\n\r\n";

        let mut frames = Vec::new();
        for chunk in raw.chunks(5) {
            frames.extend(parser.push(chunk).unwrap());
        }
        frames.extend(parser.finish().unwrap());

        assert_eq!(
            frames,
            vec![SseFrame {
                event: Some("content_block_delta".into()),
                data: "你好\nworld".into(),
            }]
        );
    }

    #[test]
    fn strips_single_leading_utf8_bom_across_chunks() {
        let mut parser = SseParser::default();
        let raw = b"\xEF\xBB\xBFevent: ping\ndata: ok\n\n";

        let mut frames = Vec::new();
        for chunk in raw.chunks(1) {
            frames.extend(parser.push(chunk).unwrap());
        }
        frames.extend(parser.finish().unwrap());

        assert_eq!(
            frames,
            vec![SseFrame {
                event: Some("ping".into()),
                data: "ok".into(),
            }]
        );
    }

    #[test]
    fn preserves_second_bom_after_stripping_first() {
        let mut parser = SseParser::default();
        let raw = b"\xEF\xBB\xBFdata: \xEF\xBB\xBFhello\n\n";
        let mut frames = parser.push(raw).unwrap();
        frames.extend(parser.finish().unwrap());

        assert_eq!(
            frames,
            vec![SseFrame {
                event: None,
                data: "\u{FEFF}hello".into(),
            }]
        );
    }

    #[test]
    fn supports_standalone_cr_and_split_crlf() {
        let mut parser = SseParser::default();
        let mut frames = Vec::new();
        frames.extend(parser.push(b"event: a\rdata: 1\rdata: 2\r\r").unwrap());
        // \r\n 跨分片不应产生多余空行。
        frames.extend(parser.push(b"data: part1\r").unwrap());
        frames.extend(parser.push(b"\ndata: part2\r\n\r\n").unwrap());
        frames.extend(parser.finish().unwrap());

        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: Some("a".into()),
                    data: "1\n2".into(),
                },
                SseFrame {
                    event: None,
                    data: "part1\npart2".into(),
                },
            ]
        );
    }

    #[test]
    fn handles_colonless_data_field_and_event_reset_without_data() {
        let mut parser = SseParser::default();
        let mut frames = parser
            .push(b"event: orphan\n\ndata\n\ndata: after\n\n")
            .unwrap();
        frames.extend(parser.finish().unwrap());

        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: None,
                    data: String::new(),
                },
                SseFrame {
                    event: None,
                    data: "after".into(),
                },
            ]
        );
    }

    #[test]
    fn rejects_line_exceeding_limit() {
        let mut parser = SseParser::with_limits(16, 64);
        let err = parser.push(b"data: 0123456789abcdef\n\n").unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
    }

    #[test]
    fn rejects_frame_exceeding_limit() {
        let mut parser = SseParser::with_limits(32, 16);
        assert!(parser.push(b"data: 1234567890\n").unwrap().is_empty());
        let err = parser.push(b"data: 1234567890\n\n").unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
    }
}
