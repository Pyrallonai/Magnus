//! Compaction: a long run's older tool results leave its context.
//!
//! Every model call resends the whole run, so a result read early (a mail,
//! a page, a list) was paid for again at every later step: an hour of
//! unsubscribing cost 5% of a week's plan. Once the results the model reads
//! whole pass `COMPACT_AFTER_RESULT_BYTES`, those older than the newest
//! `KEEP_WHOLE_RESULT_STEPS` replies keep only their start, and say how much
//! left. The call that made one is still there, so the model can make it
//! again. A short run is never compacted.
//!
//! Each move of the line changes the context where it moves, and the
//! provider reads everything after that point again, uncached: in
//! production a move every 4 replies cost 40-60k uncached tokens each time,
//! more than it saved. So the line moves rarely and far: only once that
//! much has built up again past it, and then to the newest replies. Between
//! moves the context only grows at its end (C1). The line is worked out
//! from the run's own results, the same at every call.

/// The bytes of whole results, past the line, that move it.
pub(crate) const COMPACT_AFTER_RESULT_BYTES: usize = 128_000;
/// How many of the newest replies keep their results whole.
pub(crate) const KEEP_WHOLE_RESULT_STEPS: usize = 4;
/// How much of a compacted result stays, in bytes.
pub(crate) const COMPACTED_RESULT_BYTES: usize = 1_500;
/// What a compacted result's note adds, in bytes at most: a result this much
/// over the kept start is left whole, as compacting it would save nothing.
const NOTE_BYTES: usize = 160;

/// How many of a run's replies have their results compacted, given each
/// reply's result bytes as the model reads them, oldest first.
pub(crate) fn compacted_before(reply_result_bytes: &[usize]) -> usize {
    let mut line = 0;
    let mut whole = 0;
    for (i, bytes) in reply_result_bytes.iter().enumerate() {
        whole += bytes;
        let replies = i + 1;
        if whole > COMPACT_AFTER_RESULT_BYTES && replies > line + KEEP_WHOLE_RESULT_STEPS {
            let to = replies - KEEP_WHOLE_RESULT_STEPS;
            whole -= reply_result_bytes[line..to].iter().sum::<usize>();
            line = to;
        }
    }
    line
}

/// Maximum byte slice returned by a single `read_result` call.
pub(crate) const MAX_READ_RESULT_BYTES: usize = 16_384;
/// Default byte slice returned by `read_result` when `limit` is omitted.
pub(crate) const DEFAULT_READ_RESULT_BYTES: usize = 8_192;

/// An older result as the model reads it: its start, how much left, and the
/// exact `read_result` handle to reopen any stored byte range without re-running
/// the external tool (Revision 2 §1, §6).
pub(crate) fn compact_with_ref(call_id: &str, text: &str) -> String {
    if text.len() <= COMPACTED_RESULT_BYTES + NOTE_BYTES {
        return text.to_string();
    }
    let mut head = COMPACTED_RESULT_BYTES;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    format!(
        "{}\n[The other {} bytes (bytes {}..{}) of result `{call_id}` left your context. Reopen any byte range with read_result(call_id: \"{call_id}\", offset: {head}, limit: {DEFAULT_READ_RESULT_BYTES}).]",
        &text[..head],
        text.len() - head,
        head,
        text.len(),
    )
}

/// UTF-8-safe byte range slice of a recorded tool result for `read_result`.
/// Returns `(slice, actual_start, actual_end, has_more)`.
pub(crate) fn slice_result(text: &str, offset: usize, limit: usize) -> (String, usize, usize, bool) {
    let total = text.len();
    if offset >= total {
        return (String::new(), total, total, false);
    }
    let mut start = offset;
    while start < total && !text.is_char_boundary(start) {
        start += 1;
    }
    let bounded = limit.clamp(1, MAX_READ_RESULT_BYTES);
    let mut end = start.saturating_add(bounded).min(total);
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == start && start < total {
        end = text[start..].chars().next().map_or(total, |c| start + c.len_utf8());
    }
    (text[start..end].to_string(), start, end, end < total)
}

#[cfg(test)]
pub(crate) fn compact(text: &str) -> String {
    compact_with_ref("c0", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_run_keeps_every_result() {
        assert_eq!(compacted_before(&[COMPACT_AFTER_RESULT_BYTES / 4; 4]), 0);
        assert_eq!(compacted_before(&[10 * COMPACT_AFTER_RESULT_BYTES; KEEP_WHOLE_RESULT_STEPS]), 0);
    }

    /// Production, 2026-12-02: the line moved every 4 replies, and every
    /// move made the provider read 40-60k tokens again uncached.
    #[test]
    fn the_line_moves_rarely_and_keeps_the_newest_whole() {
        const READ: usize = 10_000;
        const REPLIES: usize = 100;
        let mut last = 0;
        let mut moves = 0;
        for replies in 0..=REPLIES {
            let at = compacted_before(&vec![READ; replies]);
            assert!(at >= last, "the line moved back at {replies}");
            assert!(replies < KEEP_WHOLE_RESULT_STEPS || at <= replies - KEEP_WHOLE_RESULT_STEPS, "a newest reply was compacted at {replies}");
            if at != last {
                moves += 1;
            }
            last = at;
        }
        assert!(last > 0, "a long run was never compacted");
        assert!(moves <= REPLIES * READ / (COMPACT_AFTER_RESULT_BYTES - KEEP_WHOLE_RESULT_STEPS * READ), "{moves} moves");
    }

    #[test]
    fn an_old_result_keeps_its_start_and_exposes_recoverable_range_handle() {
        let mail = format!("From: shop@example.com\nSubject: Sale\n\n{}", "é".repeat(8_000));
        let c = compact_with_ref("call_42", &mail);
        assert!(c.starts_with("From: shop@example.com\nSubject: Sale"));
        assert!(c.contains("read_result(call_id: \"call_42\""), "compacted result must name recoverable handle: {c}");
        let (chunk, s, e, more) = slice_result(&mail, COMPACTED_RESULT_BYTES, 128);
        assert!(!chunk.is_empty());
        assert!(s >= COMPACTED_RESULT_BYTES && e > s && more);
        let short = "a".repeat(COMPACTED_RESULT_BYTES + 10);
        assert_eq!(compact(&short), short, "a result barely over was cut for nothing");
    }
}
