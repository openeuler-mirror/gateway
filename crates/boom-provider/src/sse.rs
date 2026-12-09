//! Spec-compliant Server-Sent Events line parser (WHATWG HTML §9.2).
//!
//! Replaces per-provider hand-rolled `buffer.find("\n\n")` splitting, which
//! only understood LF framing and silently hung on CRLF upstreams. This
//! parser implements the framing rules the spec actually defines:
//!
//! - Lines end with `\r\n`, `\r`, or `\n` — any mixture thereof.
//! - An empty line dispatches the pending event.
//! - Field syntax is `field: value`; one optional leading space after the
//!   colon is stripped (`data:x` ≡ `data: x`). Beyond that single space the
//!   value is kept verbatim — callers trim if they want more.
//! - Multiple `data` lines within one event join with `\n` (multi-line
//!   JSON split across data lines is spec-legal and used to be dropped).
//! - `:` prefix = comment line, ignored. `id`/`retry`/unknown fields are
//!   ignored (the gateway has no use for them).
//!
//! Robustness details the old splitters got wrong:
//!
//! - The buffer is **bytes**, not a lossy String: a TCP segment splitting a
//!   multi-byte UTF-8 character no longer corrupts it. Line terminators are
//!   pure ASCII and UTF-8 continuation bytes can never be 0x0A/0x0D, so a
//!   line boundary is always a safe conversion point.
//! - A trailing `\r` at the end of the buffer is **not** consumed until the
//!   next byte arrives — guessing `\r` vs `\r\n` early would fabricate a
//!   line break inside a `\r\n` pair and split one event into two.
//! - A leading BOM is tolerated once at stream start.
//! - `finish()` dispatches a pending event at end-of-stream, per the spec's
//!   "once the end of the file is reached, any pending event must be
//!   dispatched" — upstreams that omit the final blank line still deliver.
//!
//! Throughput details (hot path — every upstream chunk goes through here):
//!
//! - Line boundaries are found in a single scan (first `\n` or `\r`),
//!   not two passes (one per terminator byte).
//! - Consumed bytes are tracked by a cursor and compacted once per
//!   `push`, instead of a per-line `drain` memmove of the remaining
//!   buffer — a TCP chunk carrying many events used to be quadratic.
//! - Lines are matched at the byte level; only `data`/`event` values are
//!   ever converted to String, once, at parse time. Comment, empty, and
//!   unknown-field lines allocate nothing.
//! - `raw_frame` accumulation (a full copy of every frame) is gated on
//!   `capture_raw` — only wire-capture consumers pay it.
//!
//! `SseEvent::raw` preserves the original frame bytes (line endings exactly
//! as sent) for wire-level capture; `take_pending_raw` exposes bytes that
//! never completed an event when the stream dies mid-frame. Both are empty
//! unless the parser was constructed with raw capture enabled.

/// One dispatched SSE event: the (possibly absent) `event:` field value,
/// the joined `data` payload, and the original frame text.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event_type: String,
    pub data: String,
    /// Original frame text with line endings exactly as received. Empty
    /// unless the parser was constructed with raw capture enabled — the
    /// only consumer is wire capture, and accumulating it costs a copy of
    /// every frame.
    pub raw: String,
}

pub struct SseParser {
    /// Consumed bytes live at `[0, cursor)`; the unconsumed tail is
    /// `[cursor, buffer.len())`. The consumed prefix is compacted (drained)
    /// once per `push` — never per line, so draining N lines costs one
    /// memmove instead of N quadratic ones.
    buffer: Vec<u8>,
    cursor: usize,
    data_lines: Vec<String>,
    event_type: Option<String>,
    /// Raw text of the event currently being accumulated (for capture).
    /// Only written when `capture_raw` is set.
    raw_frame: String,
    capture_raw: bool,
    bom_seen: bool,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self::with_raw_capture(true)
    }

    /// Construct without raw-frame accumulation — `SseEvent::raw` (and
    /// `take_pending_raw`) will be empty. Providers that only dispatch
    /// events (no wire capture) should use this: raw accumulation copies
    /// every frame's bytes for nobody.
    pub fn without_raw_capture() -> Self {
        Self::with_raw_capture(false)
    }

    pub fn with_raw_capture(capture: bool) -> Self {
        Self {
            buffer: Vec::new(),
            cursor: 0,
            data_lines: Vec::new(),
            event_type: None,
            raw_frame: String::new(),
            capture_raw: capture,
            bom_seen: false,
        }
    }

    /// Feed raw stream bytes; returns events completed by this input.
    pub fn push(&mut self, mut bytes: &[u8]) -> Vec<SseEvent> {
        if !self.bom_seen {
            self.bom_seen = true;
            if bytes.starts_with(b"\xEF\xBB\xBF") {
                bytes = &bytes[3..];
            }
        }
        if self.cursor > 0 {
            let drained = self.cursor;
            self.buffer.drain(..drained);
            self.cursor = 0;
        }
        self.buffer.extend_from_slice(bytes);

        let mut events = Vec::new();
        while let Some((start, end, terminator)) = self.next_line() {
            if self.capture_raw {
                let line = String::from_utf8_lossy(&self.buffer[start..end]);
                self.raw_frame.push_str(&line);
                self.raw_frame.push_str(terminator);
            }
            self.process_line(start, end, &mut events);
        }
        events
    }

    /// End of stream: the final line counts as terminated by EOF, then any
    /// pending event is dispatched (spec end-of-file rule). Returns events
    /// plus any leftover raw bytes for wire capture.
    pub fn finish(&mut self) -> (Vec<SseEvent>, String) {
        let mut events = Vec::new();
        if self.cursor < self.buffer.len() {
            if self.capture_raw {
                // Verbatim tail — including a lone `\r` that EOF promotes
                // to a terminator below (raw keeps what was received).
                let tail = String::from_utf8_lossy(&self.buffer[self.cursor..]);
                self.raw_frame.push_str(&tail);
            }
            // A lone trailing \r was held by next_line awaiting a possible
            // \n; at EOF it *is* the terminator — strip it from the line.
            let mut line_end = self.buffer.len();
            if self.buffer[line_end - 1] == b'\r' {
                line_end -= 1;
            }
            let start = self.cursor;
            self.process_line(start, line_end, &mut events);
            // The tail is consumed (EOF terminated it) — clear before
            // take_pending_raw appends it a second time.
            self.buffer.clear();
            self.cursor = 0;
        }
        if !self.data_lines.is_empty() {
            self.dispatch(&mut events);
        }
        self.event_type = None;
        let leftover = self.take_pending_raw();
        (events, leftover)
    }

    /// Raw bytes accumulated for an event that never completed (stream died
    /// mid-frame, or an `event:`-only frame with no data was skipped).
    /// Used by wire capture on abnormal stream end. Empty when the parser
    /// runs without raw capture.
    pub fn take_pending_raw(&mut self) -> String {
        if self.cursor < self.buffer.len() {
            if self.capture_raw {
                let rest = String::from_utf8_lossy(&self.buffer[self.cursor..]);
                self.raw_frame.push_str(&rest);
            }
            self.buffer.clear();
            self.cursor = 0;
        }
        std::mem::take(&mut self.raw_frame)
    }

    /// Bounds of the next complete line (buffer coordinates, exclusive
    /// `end`) and its terminator. Returns None when no complete line is
    /// available. A trailing lone `\r` waits for the next byte — it may be
    /// the first half of a `\r\n`.
    ///
    /// Single scan: the first `\n` or `\r` is the line end — equal to
    /// min(first `\n`, first `\r`) without walking the buffer twice.
    fn next_line(&mut self) -> Option<(usize, usize, &'static str)> {
        let start = self.cursor;
        let line_end = start
            + self.buffer[start..]
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')?;
        let terminator: &'static str = match self.buffer[line_end] {
            b'\r' => {
                if line_end + 1 == self.buffer.len() {
                    return None; // lone trailing \r — may pair with a following \n
                }
                if self.buffer[line_end + 1] == b'\n' {
                    "\r\n"
                } else {
                    "\r"
                }
            }
            _ => "\n",
        };
        self.cursor = line_end + terminator.len();
        Some((start, line_end, terminator))
    }

    /// Process one line given as buffer bounds `[start, end)`. An empty
    /// line dispatches the pending event. Field matching happens on bytes;
    /// only `data`/`event` values are materialized (once, at parse time).
    fn process_line(&mut self, start: usize, end: usize, events: &mut Vec<SseEvent>) {
        if start == end {
            self.dispatch(events);
            return;
        }
        if self.buffer[start] == b':' {
            return; // comment line
        }
        // `field: value` — one optional leading space after the colon is
        // stripped; beyond that the value is kept verbatim. A line without
        // a colon is a field with an empty value (spec §9.2.9).
        let colon = start
            + self.buffer[start..end]
                .iter()
                .position(|&b| b == b':')
                .unwrap_or(end - start);
        let field_end = colon;
        let value_start = if colon < end {
            let after = colon + 1;
            if after < end && self.buffer[after] == b' ' {
                after + 1
            } else {
                after
            }
        } else {
            end
        };
        if &self.buffer[start..field_end] == b"data" {
            let value = String::from_utf8_lossy(&self.buffer[value_start..end]).into_owned();
            self.data_lines.push(value);
        } else if &self.buffer[start..field_end] == b"event" {
            let value = String::from_utf8_lossy(&self.buffer[value_start..end]).into_owned();
            self.event_type = Some(value);
        }
        // id / retry / unknown — not consumed by the gateway
    }

    /// Dispatch the pending event (empty line / end of stream).
    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if self.data_lines.is_empty() {
            // A frame with no data (keep-alive, `event:`-only ping) is
            // not dispatched — drop its raw text too so raw stays 1:1
            // with dispatched events.
            self.raw_frame.clear();
            self.event_type = None;
            return;
        }
        // Single-line events (the overwhelmingly common case) re-use the
        // parsed line instead of joining a copy.
        let data = if self.data_lines.len() == 1 {
            self.data_lines.pop().unwrap_or_default()
        } else {
            let joined = self.data_lines.join("\n");
            self.data_lines.clear();
            joined
        };
        events.push(SseEvent {
            event_type: self.event_type.take().unwrap_or_default(),
            data,
            raw: std::mem::take(&mut self.raw_frame),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datas(events: &[SseEvent]) -> Vec<&str> {
        events.iter().map(|e| e.data.as_str()).collect()
    }

    #[test]
    fn lf_crlf_and_cr_line_endings_all_frame() {
        let mut p = SseParser::new();
        let events = p.push(b"data: a\n\ndata: b\r\n\r\ndata: c\r\rdata: d\n\n");
        assert_eq!(datas(&events), ["a", "b", "c", "d"]);
    }

    /// A trailing lone `\r` at stream end waits for bytes that never come;
    /// `finish()` must treat EOF as its terminator.
    #[test]
    fn trailing_lone_cr_at_stream_end_is_closed_by_finish() {
        let mut p = SseParser::new();
        let events = p.push(b"data: c\r\rdata: d\n\ndata: e\r");
        assert_eq!(
            datas(&events),
            ["c", "d"],
            "only the \\r-held event stays pending"
        );
        let (events, _) = p.finish();
        assert_eq!(datas(&events), ["e"]);
    }

    /// The bug this parser exists for: a segment ending in `\r` must NOT
    /// fabricate a line break — `\r\n` split across pushes is one terminator.
    #[test]
    fn crlf_split_across_pushes_is_one_terminator() {
        let mut p = SseParser::new();
        assert!(p.push(b"data: {\"a\":1}\r").is_empty());
        let events = p.push(b"\ndata: {\"b\":2}\r\n\r\n");
        assert_eq!(
            datas(&events),
            ["{\"a\":1}\n{\"b\":2}"],
            "two data lines join into one event"
        );
    }

    /// Cursor compaction must not disturb an event still being assembled:
    /// the first line is consumed (cursor advances), the second push
    /// compacts the buffer, and the multi-line event still joins.
    #[test]
    fn compaction_between_pushes_keeps_pending_event() {
        let mut p = SseParser::new();
        let events = p.push(b"data: a\n");
        assert!(events.is_empty(), "line consumed, event still pending");
        let events = p.push(b"data: b\n\n");
        assert_eq!(datas(&events), ["a\nb"]);
    }

    #[test]
    fn data_prefix_without_space_is_equivalent() {
        let mut p = SseParser::new();
        let events = p.push(b"data:a\n\ndata:  b\n\n");
        assert_eq!(
            datas(&events),
            ["a", " b"],
            "only one leading space is stripped"
        );
    }

    #[test]
    fn event_field_is_captured() {
        let mut p = SseParser::new();
        let events = p.push(b"event: content_block_delta\ndata: {\"x\":1}\n\n");
        assert_eq!(events[0].event_type, "content_block_delta");
        assert_eq!(events[0].data, "{\"x\":1}");
    }

    #[test]
    fn comments_and_unknown_fields_are_ignored() {
        let mut p = SseParser::new();
        let events = p.push(b": keep-alive\nid: 42\nretry: 3000\ndata: a\n\n");
        assert_eq!(datas(&events), ["a"]);
    }

    #[test]
    fn bom_is_stripped_once() {
        let mut p = SseParser::new();
        let events = p.push("\u{feff}data: a\n\n".as_bytes());
        assert_eq!(datas(&events), ["a"]);
    }

    /// A multi-byte UTF-8 character split across TCP segments must survive —
    /// the byte buffer defers conversion until the line is complete.
    #[test]
    fn utf8_split_across_pushes_is_not_corrupted() {
        let mut p = SseParser::new();
        let full = "data: 你好\n\n".as_bytes().to_vec();
        let split_at = 6 + 1; // inside the 3-byte 你
        assert!(p.push(&full[..split_at]).is_empty());
        let events = p.push(&full[split_at..]);
        assert_eq!(datas(&events), ["你好"]);
    }

    #[test]
    fn finish_dispatches_pending_event_without_final_blank_line() {
        let mut p = SseParser::new();
        assert!(p.push(b"data: tail").is_empty());
        let (events, leftover) = p.finish();
        assert_eq!(datas(&events), ["tail"]);
        assert_eq!(leftover, String::new());
    }

    #[test]
    fn empty_event_with_no_data_is_not_dispatched() {
        let mut p = SseParser::new();
        let events = p.push(b"event: ping\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn raw_preserves_original_line_endings() {
        let mut p = SseParser::new();
        let events = p.push(b"data: a\r\n\r\n");
        assert_eq!(events[0].raw, "data: a\r\n\r\n");
    }

    #[test]
    fn take_pending_raw_exposes_incomplete_frame_bytes() {
        let mut p = SseParser::new();
        p.push(b"data: partial\r\n");
        let pending = p.take_pending_raw();
        assert_eq!(pending, "data: partial\r\n");
    }

    /// Without raw capture the parser must produce events with identical
    /// `event_type`/`data` and empty `raw` — and nothing may change for
    /// `finish`/leftover.
    #[test]
    fn capture_off_yields_same_events_with_empty_raw() {
        let strip = |evs: Vec<SseEvent>| -> Vec<(String, String)> {
            evs.into_iter().map(|e| (e.event_type, e.data)).collect()
        };
        let mut on = SseParser::new();
        let mut off = SseParser::without_raw_capture();
        let input = b"event: x\ndata: {\"a\":1}\r\ndata: {\"b\":2}\r\n\r\ndata: tail\r";
        let ev_on = on.push(input);
        let ev_off = off.push(input);
        assert_eq!(datas(&ev_on), ["{\"a\":1}\n{\"b\":2}"]);
        assert_eq!(datas(&ev_on), datas(&ev_off));
        assert!(ev_off.iter().all(|e| e.raw.is_empty()));
        let (fin_on, left_on) = on.finish();
        let (fin_off, left_off) = off.finish();
        assert_eq!(datas(&fin_on), datas(&fin_off));
        assert_eq!(datas(&fin_off), ["tail"]);
        assert!(fin_off.iter().all(|e| e.raw.is_empty()));
        assert_eq!(left_off, String::new());
        assert_eq!(left_on, String::new());
        // Capture on: the EOF-promoted tail rides the dispatched event's
        // raw (verbatim, lone \r included) — the leftover itself is empty.
        assert_eq!(fin_on.last().unwrap().raw, "data: tail\r");
        assert_eq!(strip(ev_on), strip(ev_off));
        assert_eq!(strip(fin_on), strip(fin_off));
    }
}
