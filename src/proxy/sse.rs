//! Incremental Server-Sent Events parser.
//!
//! Handles LF, CRLF and CR line endings, multi-line `data:` fields, comments and
//! arbitrary chunk boundaries. It performs no I/O and knows nothing about OpenAI.

/// One dispatched SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

impl SseEvent {
    /// Legacy-compatible single-line block consumed by the existing stream loop.
    /// Embedded newlines are collapsed because a multi-line data field is one JSON
    /// payload, not several events.
    pub(crate) fn to_legacy_block(&self) -> String {
        format!("data: {}\n", self.data.replace(['\n', '\r'], " "))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseError {
    BufferOverflow { limit: usize },
}

/// Incremental SSE parser. Push bytes, then drain complete events.
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    event_name: Option<String>,
    data_lines: Vec<String>,
    limit: usize,
}

impl SseParser {
    pub(crate) fn new(limit: usize) -> Self {
        Self { buffer: Vec::new(), event_name: None, data_lines: Vec::new(), limit }
    }

    #[allow(dead_code)] // Used by tests and available for diagnostics
    pub(crate) fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Append a network chunk, rejecting unbounded growth before allocating more.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<(), SseError> {
        if self.buffer.len().saturating_add(chunk.len()) > self.limit {
            return Err(SseError::BufferOverflow { limit: self.limit });
        }
        self.buffer.extend_from_slice(chunk);
        Ok(())
    }

    /// Take the next complete event, if any.
    pub(crate) fn next_event(&mut self) -> Option<SseEvent> {
        loop {
            let (line_end, terminator_len) = self.find_line_end()?;
            let line: Vec<u8> = self.buffer.drain(..line_end).collect();
            self.buffer.drain(..terminator_len);
            let line = String::from_utf8_lossy(&line);

            if line.is_empty() {
                if let Some(event) = self.dispatch() {
                    return Some(event);
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_ref(), ""),
            };
            match field {
                "event" => self.event_name = Some(value.to_string()),
                "data" => self.data_lines.push(value.to_string()),
                _ => {}
            }
        }
    }

    /// Flush a final unterminated event at EOF (no blank line was received).
    /// A trailing CR is a complete CR-only line ending at EOF, so resolve it first.
    #[allow(dead_code)] // Streaming discards incomplete events at EOF; exposed for tests
    pub(crate) fn finish(&mut self) -> Option<SseEvent> {
        if self.buffer.last() == Some(&b'\r') {
            self.buffer.push(b'\n');
        }
        let mut last = None;
        while let Some(event) = self.next_event() {
            last = Some(event);
        }
        if !self.buffer.is_empty() {
            let line = String::from_utf8_lossy(&self.buffer).to_string();
            self.buffer.clear();
            if let Some((field, value)) = line.split_once(':') {
                if field == "data" {
                    self.data_lines.push(value.strip_prefix(' ').unwrap_or(value).to_string());
                }
            }
        }
        last.or_else(|| self.dispatch())
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = if self.data_lines.is_empty() {
            None
        } else {
            Some(SseEvent { event: self.event_name.take(), data: self.data_lines.join("\n") })
        };
        if event.is_none() {
            self.event_name = None;
            self.data_lines.clear();
        } else {
            self.data_lines.clear();
        }
        event
    }

    /// Byte offset of the line terminator and its length (LF=1, CRLF=2, CR=1).
    /// A trailing CR waits for the next chunk so CRLF is never split incorrectly.
    fn find_line_end(&self) -> Option<(usize, usize)> {
        for (index, byte) in self.buffer.iter().enumerate() {
            match byte {
                b'\n' => return Some((index, 1)),
                b'\r' => {
                    return match self.buffer.get(index + 1) {
                        Some(b'\n') => Some((index, 2)),
                        Some(_) => Some((index, 1)),
                        None => None,
                    }
                }
                _ => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut parser = SseParser::new(1024);
        let mut events = Vec::new();
        for chunk in chunks {
            parser.push(chunk).expect("within limit");
            while let Some(event) = parser.next_event() {
                events.push(event);
            }
        }
        if let Some(event) = parser.finish() {
            events.push(event);
        }
        events
    }

    #[test]
    fn lf_crlf_and_cr_are_equivalent() {
        let expected = vec![SseEvent { event: None, data: "{\"a\":1}".into() }];
        assert_eq!(parsed(&[b"data: {\"a\":1}\n\n"]), expected);
        assert_eq!(parsed(&[b"data: {\"a\":1}\r\n\r\n"]), expected);
        assert_eq!(parsed(&[b"data: {\"a\":1}\r\r"]), expected);
    }

    #[test]
    fn arbitrary_chunk_splits_preserve_events() {
        let wire = b"event: message\ndata: first\ndata: second\n\n: comment\ndata: [DONE]\n\n";
        let mut expected = Vec::new();
        {
            let mut parser = SseParser::new(1024);
            parser.push(wire).unwrap();
            while let Some(event) = parser.next_event() {
                expected.push(event);
            }
        }
        assert_eq!(expected.len(), 2);
        for split in 0..wire.len() {
            let events = parsed(&[&wire[..split], &wire[split..]]);
            assert_eq!(events, expected, "split at {split}");
        }
        assert_eq!(expected[0].data, "first\nsecond");
        assert_eq!(expected[0].event.as_deref(), Some("message"));
        assert_eq!(expected[1].data, "[DONE]");
    }

    #[test]
    fn comments_and_empty_data_do_not_dispatch() {
        assert!(parsed(&[b": keep-alive\n\n"]).is_empty());
        assert!(parsed(&[b"event: ping\n\n"]).is_empty());
    }

    #[test]
    fn push_rejects_overflow_without_growing() {
        let mut parser = SseParser::new(8);
        parser.push(b"1234").unwrap();
        assert_eq!(parser.push(b"56789"), Err(SseError::BufferOverflow { limit: 8 }));
        assert_eq!(parser.buffered_len(), 4);
    }

    #[test]
    fn finish_flushes_unterminated_event() {
        let mut parser = SseParser::new(64);
        parser.push(b"data: tail").unwrap();
        assert_eq!(parser.next_event(), None);
        assert_eq!(parser.finish(), Some(SseEvent { event: None, data: "tail".into() }));
        assert_eq!(parser.finish(), None);
    }

    #[test]
    fn legacy_block_is_single_line() {
        let event = SseEvent { event: None, data: "{\n\"a\": 1\n}".into() };
        assert_eq!(event.to_legacy_block(), "data: { \"a\": 1 }\n");
    }
}
