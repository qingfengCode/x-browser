// SSE frame parsing + streaming tool-call assembly, and the public streaming
// entry points (StreamEvent + chat_stream*). Split out of the former
// single-file provider.rs.

use serde::Serialize;

use crate::storage::active_provider;

use super::context::trim_request;
use super::openai;
use super::retry::{is_retryable_llm_error, llm_retry_delay, LLM_MAX_RETRIES};
use super::types::*;

/// A frame separator (two consecutive line terminators, each `\n` or `\r\n`
/// — legal per the SSE spec, and mixed forms DO occur behind reverse proxies)
/// ends a frame; searching only for `\n\n` used to lose the ENTIRE response
/// on such streams. Returns (separator offset, separator length).
pub fn find_sse_frame_sep(buf: &[u8]) -> Option<(usize, usize)> {
    find_sse_frame_sep_from(buf, 0)
}

/// Length of the SSE line terminator starting at byte `i` of `buf`: `\n`,
/// `\r\n`, or a bare `\r`. A `\r` that is the last byte received so far is
/// none yet — the `\n` of a `\r\n` may still be in flight, and ending the
/// frame on it cut the separator one byte short on exactly the chunk
/// boundaries that split that pair.
fn sse_terminator_len(buf: &[u8], i: usize) -> Option<usize> {
    match (buf.get(i)?, buf.get(i + 1)) {
        (b'\n', _) => Some(1),
        // CRLF is one terminator: the second terminator of "\r\n\r\n" starts
        // with \r too, and matching it as 1 byte truncates the separator.
        (b'\r', Some(b'\n')) => Some(2),
        (b'\r', Some(_)) => Some(1),
        _ => None,
    }
}

/// Longest frame separator (`\r\n\r\n`) in bytes: one straddling a chunk
/// boundary can start up to this far before the end of the data received so
/// far.
const SSE_SEP_MAX_LEN: usize = 4;

/// [`find_sse_frame_sep`] starting at byte `from`. A previous call that found
/// nothing in `buf[..n]` proved no separator starts before `n - 3` (one that
/// did would lie entirely inside), so the next scan after more bytes arrive
/// resumes there instead of re-reading the whole buffer.
pub fn find_sse_frame_sep_from(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    for i in from..buf.len() {
        let Some(first) = sse_terminator_len(buf, i) else {
            continue;
        };
        if let Some(second) = sse_terminator_len(buf, i + first) {
            return Some((i, first + second));
        }
    }
    None
}

/// Incremental SSE framer over a raw byte stream. Feed network chunks to
/// [`SseFramer::push`]; each complete frame goes to the callback, which
/// returns `true` to stop (the `[DONE]` marker, an error frame) — any
/// remaining input is dropped. Cost is linear in the bytes received: the
/// separator scan resumes where the previous chunk left off instead of
/// restarting at the front of the buffer, and the consumed prefix is dropped
/// once per chunk instead of shifting the remainder after every frame.
/// Hard cap on a single not-yet-terminated SSE frame. A server that trickles
/// bytes without ever sending a blank-line separator otherwise grows `buf`
/// without bound (reqwest's read_timeout resets on every received byte).
const MAX_PENDING_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct SseFramer {
    buf: Vec<u8>,
    /// Start of the not-yet-complete frame in `buf`.
    start: usize,
    /// Bytes of that frame already scanned for a separator.
    scanned: usize,
    overflowed: bool,
}

impl SseFramer {
    /// Add a chunk. Returns `true` when `on_frame` asked to stop (or the
    /// pending frame exceeded [`MAX_PENDING_FRAME_BYTES`] — check
    /// [`Self::overflowed`] to tell the two apart).
    pub fn push(&mut self, chunk: &[u8], on_frame: &mut impl FnMut(&str) -> bool) -> bool {
        self.buf.extend_from_slice(chunk);
        loop {
            let pending = self.buf.len() - self.start;
            let found = find_sse_frame_sep_from(&self.buf[self.start..], self.scanned);
            let Some((idx, sep_len)) = found else {
                // Only the UNTERMINATED tail counts against the cap: judging
                // the whole chunk up front aborted a healthy stream whenever a
                // single large chunk carried many complete frames.
                if pending > MAX_PENDING_FRAME_BYTES {
                    self.buf.clear();
                    self.start = 0;
                    self.scanned = 0;
                    self.overflowed = true;
                    return true;
                }
                // Nothing complete yet: next time resume just before the
                // longest separator that may be straddling the chunk boundary.
                self.scanned = pending.saturating_sub(SSE_SEP_MAX_LEN - 1);
                break;
            };
            let end = self.start + idx + sep_len;
            let frame = String::from_utf8_lossy(&self.buf[self.start..end]).into_owned();
            self.start = end;
            self.scanned = 0;
            if on_frame(&frame) {
                return true;
            }
        }
        // One shift per chunk, not one per frame.
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        false
    }

    /// Whether the last `push` aborted because a single frame grew past the
    /// safety cap.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// The trailing frame of a finished stream. A final frame without a
    /// trailing blank line is legal SSE — parse the leftover instead of
    /// dropping the tail of the reply. `None` when nothing is pending.
    pub fn finish(&mut self) -> Option<String> {
        let frame = (self.start < self.buf.len())
            .then(|| String::from_utf8_lossy(&self.buf[self.start..]).into_owned());
        self.buf.clear();
        self.start = 0;
        self.scanned = 0;
        frame
    }
}

/// Assemble streamed tool-call fragments (keyed by the model's call index)
/// into canonical `ToolCall`s. Fragments without a name are dropped — sending
/// half-formed calls upstream only confuses the caller. An empty `id` is
/// synthesized from the index: some OpenAI-compatible servers (vLLM, Ollama
/// builds) stream `tool_calls` fragments without an id, and forwarding an
/// empty id produces an assistant call the NEXT request's tool_result can't
/// reference — a hard 400 that also poisons the history.
pub fn assemble_stream_tool_calls(
    pending: std::collections::BTreeMap<usize, (String, String, String)>,
) -> Vec<ToolCall> {
    // Pre-collect explicit non-empty ids so synthesized `call_<n>` ids can never
    // collide with a sibling call's real id (duplicate tool_call ids are a hard
    // 400 on the next request). Mirrors non-streaming `completion_response`.
    let mut used_ids: std::collections::HashSet<String> = pending
        .values()
        .map(|(id, _, _)| id.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    pending
        .into_iter()
        .filter_map(|(index, (id, name, arguments))| {
            if name.is_empty() {
                return None;
            }
            let mut id = id.trim().to_string();
            if id.is_empty() {
                let mut n = index;
                loop {
                    let candidate = format!("call_{n}");
                    if used_ids.insert(candidate.clone()) {
                        id = candidate;
                        break;
                    }
                    n += 1;
                }
            }
            Some(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall { name, arguments },
            })
        })
        .collect()
}

/// A single streamed chunk. `Delta` carries incremental text; `Thinking`
/// carries incremental chain-of-thought (arrives before the text); `Done`
/// carries the final tool calls (empty for plain chat). This is the canonical
/// streaming shape regardless of provider.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StreamEvent {
    /// Incremental assistant text.
    Delta { text: String },
    /// Incremental chain-of-thought (DeepSeek reasoning_content and the
    /// `reasoning` field of OpenAI-compatible reasoning models). Always
    /// precedes the corresponding `Delta`s.
    Thinking { text: String },
    /// Stream finished. `full` is the complete text; `tool_calls` any calls;
    /// `truncated` is set when the provider stopped at its output limit
    /// (`finish_reason: "length"` / `stop_reason: "max_tokens"`) so the UI
    /// can mark the reply as cut off; `usage` carries the request's token
    /// counts when the server included them in the stream (most servers omit
    /// usage unless asked — best effort).
    Done {
        full: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        truncated: bool,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        usage: Option<Usage>,
    },
    /// Fatal error during the stream.
    Error { message: String },
}

/// Stream a chat completion, invoking `on_event` for each chunk. Each provider
/// parses its own SSE format and emits canonical [`StreamEvent`]s.
pub async fn chat_stream<F>(
    app: &tauri::AppHandle,
    req: &ChatRequest,
    on_event: F,
) -> Result<(), LlmError>
where
    F: Fn(StreamEvent) + Send + Sync + 'static,
{
    let provider = active_provider(app).ok_or(LlmError::NoProvider)?;
    chat_stream_with_provider(&provider, req, on_event).await
}

/// Stream a chat completion against an explicitly chosen provider. Mirrors
/// [`chat_with_provider`]'s transient-failure retry, with one streaming
/// nuance: a stream that already EMITTED events (partial text reached the
/// UI) is never retried — a retry would replay those events and duplicate
/// the text on screen. Only a failure before the first event retries.
pub async fn chat_stream_with_provider<F>(
    provider: &crate::storage::ProviderConfig,
    req: &ChatRequest,
    on_event: F,
) -> Result<(), LlmError>
where
    F: Fn(StreamEvent) + Send + Sync + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let req = trim_request(provider, req).await?;
    let on_event: std::sync::Arc<dyn Fn(StreamEvent) + Send + Sync> = std::sync::Arc::new(on_event);
    let emitted = std::sync::Arc::new(AtomicBool::new(false));
    let mut attempt = 0u32;
    loop {
        let sink: std::sync::Arc<dyn Fn(StreamEvent) + Send + Sync> = {
            let inner = on_event.clone();
            let flag = emitted.clone();
            Arc::new(move |evt: StreamEvent| {
                flag.store(true, Ordering::Relaxed);
                inner(evt)
            })
        };
        let result = openai::chat_stream(provider, &req, sink).await;
        match result {
            Ok(()) => return Ok(()),
            Err(e)
                if attempt < LLM_MAX_RETRIES
                    && !emitted.load(Ordering::Relaxed)
                    && is_retryable_llm_error(&e) =>
            {
                tokio::time::sleep(llm_retry_delay(attempt)).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framer_stops_an_unterminated_frame_at_the_size_cap() {
        let mut framer = SseFramer::default();
        let mut frame = b"data: ".to_vec();
        frame.resize(MAX_PENDING_FRAME_BYTES + 1, b'x');
        let stopped = framer.push(&frame, &mut |_| false);
        assert!(stopped);
        assert!(framer.overflowed());
    }

    #[test]
    fn sse_sep_matches_mixed_line_endings() {
        // Spec-legal mixes must all frame; a lone \n\r\n used to stall framing
        // until EOF (silently swallowing every delta).
        assert_eq!(find_sse_frame_sep(b"data: x\n\n"), Some((7, 2)));
        assert_eq!(find_sse_frame_sep(b"data: x\r\n\r\n"), Some((7, 4)));
        assert_eq!(find_sse_frame_sep(b"data: x\n\r\n"), Some((7, 3)));
        assert_eq!(find_sse_frame_sep(b"data: x\r\n\n"), Some((7, 3)));
        assert_eq!(find_sse_frame_sep(b"data: x"), None);
        assert_eq!(find_sse_frame_sep(b"data: x\n"), None);
    }

    #[test]
    fn sse_sep_scan_resumes_across_a_straddling_separator() {
        let mut buf = b"data: x\r".to_vec();
        assert_eq!(find_sse_frame_sep_from(&buf, 0), None);
        let resume = buf.len() - (SSE_SEP_MAX_LEN - 1);
        buf.extend_from_slice(b"\n\r\n");
        // Resuming behind the straddling "\r\n\r\n" finds the same separator
        // a full rescan would.
        assert_eq!(find_sse_frame_sep_from(&buf, resume), Some((7, 4)));
        assert_eq!(find_sse_frame_sep_from(&buf, 0), find_sse_frame_sep(&buf));
        // An offset past the end (nothing pending yet) is a no-op.
        assert_eq!(find_sse_frame_sep_from(&[], 3), None);
    }

    #[test]
    fn framer_frames_identically_for_every_chunk_split() {
        // Mixed line endings, a multi-byte char, a comment frame — the frame
        // list must not depend on where the network split the bytes.
        let stream = "data: {\"a\":1}\n\ndata: 中\r\n\r\n: keep-alive\n\ndata: x\r\n\nDATA: nope\n\ndata: [DONE]\n\n";
        let expected = [
            "data: {\"a\":1}\n\n",
            "data: 中\r\n\r\n",
            ": keep-alive\n\n",
            "data: x\r\n\n",
            "DATA: nope\n\n",
            "data: [DONE]\n\n",
        ];
        let cuts = stream
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(stream.len()));
        for cut in cuts {
            let (a, b) = stream.split_at(cut);
            let mut framer = SseFramer::default();
            let mut frames: Vec<String> = Vec::new();
            let mut collect = |f: &str| {
                frames.push(f.to_string());
                false
            };
            framer.push(a.as_bytes(), &mut collect);
            framer.push(b.as_bytes(), &mut collect);
            assert_eq!(frames, expected, "split at byte {cut}");
            assert!(framer.finish().is_none(), "nothing pending after [DONE]");
        }
    }

    /// The byte-at-a-time framer the incremental one has to agree with: a
    /// frame ends at two consecutive line terminators (`\r` is one unless the
    /// next byte is `\n` — then the pair is one), and what is left when the
    /// stream ends is the final frame.
    fn reference_frames(stream: &[u8]) -> Vec<String> {
        let mut frames: Vec<String> = Vec::new();
        let mut frame: Vec<u8> = Vec::new();
        let mut after_terminator = false;
        let mut i = 0;
        while i < stream.len() {
            let len = match (stream[i], stream.get(i + 1)) {
                (b'\n', _) => 1,
                (b'\r', Some(b'\n')) => 2,
                (b'\r', _) => 1,
                _ => 0,
            };
            if len == 0 {
                frame.push(stream[i]);
                after_terminator = false;
                i += 1;
                continue;
            }
            frame.extend_from_slice(&stream[i..i + len]);
            i += len;
            if after_terminator {
                frames.push(String::from_utf8_lossy(&frame).into_owned());
                frame.clear();
            }
            after_terminator = !after_terminator;
        }
        if !frame.is_empty() {
            frames.push(String::from_utf8_lossy(&frame).into_owned());
        }
        frames
    }

    /// Feed `chunks` to a fresh framer and collect its frames (the trailing
    /// one from `finish` included). With `stop_after` the callback asks to
    /// stop at that frame, as the `[DONE]` / error-frame handlers do, and the
    /// frames up to and including it are returned.
    fn framed_in_chunks(chunks: &[&[u8]], stop_after: Option<usize>) -> Vec<String> {
        let mut framer = SseFramer::default();
        let mut frames: Vec<String> = Vec::new();
        for chunk in chunks {
            let mut on_frame = |f: &str| {
                frames.push(f.to_string());
                stop_after == Some(frames.len() - 1)
            };
            if framer.push(chunk, &mut on_frame) {
                return frames;
            }
        }
        assert!(
            stop_after.is_none(),
            "the stream ended before the frame that should stop it"
        );
        if let Some(tail) = framer.finish() {
            frames.push(tail);
        }
        frames
    }

    /// Every way of cutting `stream` must frame exactly like the reference:
    /// one piece, every two- and three-way split, and one byte at a time.
    fn assert_frames_like_the_reference(stream: &[u8]) {
        let expected = reference_frames(stream);
        assert_eq!(framed_in_chunks(&[stream], None), expected, "one piece");
        let n = stream.len();
        for a in 0..=n {
            assert_eq!(
                framed_in_chunks(&[&stream[..a], &stream[a..]], None),
                expected,
                "split at byte {a}"
            );
            for b in a..=n {
                assert_eq!(
                    framed_in_chunks(&[&stream[..a], &stream[a..b], &stream[b..]], None),
                    expected,
                    "split at bytes {a} + {b}"
                );
            }
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(framed_in_chunks(&bytes, None), expected, "byte at a time");
    }

    #[test]
    fn framer_agrees_with_a_char_by_char_framer_for_every_split() {
        // Mixed line endings, bare CRs, multi-byte chars, comment frames, a
        // [DONE] marker with and without a trailing blank line, a final frame
        // without one, and a stream that ends on a lone \r.
        for stream in [
            &b"data: {\"a\":1}\n\ndata: \xe4\xb8\xad\r\n\r\n: keep-alive\n\ndata: x\r\n\nDATA: nope\n\ndata: [DONE]\n\n"[..],
            b"data: a\r\ndata: b\r\n\r\ndata: [DONE]\r\n\r\n",
            b"data: \xe4\xb8\xad\n\ndata: y",
            b"data: [DONE]",
            b"data: a\n\ndata: [DONE]",
            b"data: a\r\rdata: b\r\r",
            b"data: a\r\n\rdata: b\n\rdata: c\r\n\n",
            b"data: a\n\r",
            b"data: a\n\n\n",
            b"\r\n\r\n",
            b"data: \xf0\x9f\x98\x80 \xe4\xb8\xad\r\n\r\ndata: b\n\n",
        ] {
            assert_frames_like_the_reference(stream);
        }
    }

    #[test]
    fn framer_stops_on_the_same_frame_for_every_split() {
        // An error frame in the middle of the stream: the handler stops on
        // it, and the frames seen before that must not depend on the chunking.
        let stream = &b"data: {\"a\":1}\r\n\r\ndata: {\"error\":{\"message\":\"boom\"}}\n\ndata: {\"a\":3}\n\n"[..];
        let expected = reference_frames(stream);
        assert_eq!(expected.len(), 3);
        for stop_after in 0..expected.len() {
            assert_eq!(
                framed_in_chunks(&[stream], Some(stop_after)),
                expected[..=stop_after]
            );
            let n = stream.len();
            for a in 0..=n {
                for b in a..=n {
                    assert_eq!(
                        framed_in_chunks(
                            &[&stream[..a], &stream[a..b], &stream[b..]],
                            Some(stop_after)
                        ),
                        expected[..=stop_after],
                        "stop at frame {stop_after}, split at bytes {a} + {b}"
                    );
                }
            }
        }
    }

    #[test]
    fn framer_handles_byte_at_a_time_and_a_trailing_frame() {
        let mut framer = SseFramer::default();
        let mut frames: Vec<String> = Vec::new();
        let mut on_frame = |f: &str| {
            frames.push(f.to_string());
            false
        };
        for byte in "data: 中\n\ndata: y".bytes() {
            assert!(!framer.push(&[byte], &mut on_frame));
        }
        assert_eq!(frames, ["data: 中\n\n"]);
        // No blank line before EOF is legal SSE: the tail is the last frame.
        assert_eq!(framer.finish().as_deref(), Some("data: y"));
        assert!(framer.finish().is_none());
    }

    #[test]
    fn framer_stops_at_the_done_marker_and_drops_the_rest() {
        let mut framer = SseFramer::default();
        let mut frames: Vec<String> = Vec::new();
        let mut on_done = |f: &str| {
            frames.push(f.to_string());
            f.lines().any(|l| l.trim() == "data: [DONE]")
        };
        let stopped = framer.push(b"data: a\n\ndata: [DONE]\n\ndata: b\n\n", &mut on_done);
        assert!(stopped);
        assert_eq!(frames, ["data: a\n\n", "data: [DONE]\n\n"]);
    }

    #[test]
    fn stream_tool_calls_synthesize_missing_ids() {
        let mut pending = std::collections::BTreeMap::new();
        pending.insert(0, (String::new(), "click".into(), "{}".into()));
        pending.insert(1, ("call_real".into(), "fill".into(), "{}".into()));
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(
            calls[0].id, "call_0",
            "empty id must be synthesized from the index"
        );
        assert_eq!(calls[1].id, "call_real");
    }

    #[test]
    fn stream_tool_calls_synthesized_ids_avoid_explicit_collisions() {
        // Slot 0 has explicit id `call_1`, slot 1 has blank id: naive synthesis
        // produced `call_1` for BOTH → HTTP 400 on the next round.
        let mut pending = std::collections::BTreeMap::new();
        pending.insert(0, ("call_1".into(), "click".into(), "{}".into()));
        pending.insert(1, (String::new(), "fill".into(), "{}".into()));
        let calls = assemble_stream_tool_calls(pending);
        assert_eq!(calls[0].id, "call_1");
        assert_ne!(calls[1].id, calls[0].id);
        let ids: std::collections::HashSet<_> = calls.iter().map(|c| &c.id).collect();
        assert_eq!(ids.len(), calls.len());

        // Also avoid colliding with a LATER slot's explicit id (`call_0`).
        let mut pending2 = std::collections::BTreeMap::new();
        pending2.insert(0, (String::new(), "a".into(), "{}".into()));
        pending2.insert(1, ("call_0".into(), "b".into(), "{}".into()));
        pending2.insert(2, ("  ".into(), "c".into(), "{}".into()));
        let calls2 = assemble_stream_tool_calls(pending2);
        let ids2: std::collections::HashSet<_> = calls2.iter().map(|c| &c.id).collect();
        assert_eq!(ids2.len(), 3, "all synthesized/explicit ids distinct");
        assert_eq!(calls2[1].id, "call_0");
        for c in &calls2 {
            assert!(!c.id.trim().is_empty());
        }
    }
}
