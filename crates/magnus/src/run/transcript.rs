//! The conversation a chat turn, or a task started from one, reads: its
//! newest entries, within a byte budget. A long thread is not sent whole at
//! every model call. The window's start moves only in steps of whole blocks
//! of entries, so from one turn to the next the transcript mostly only grows
//! at its end, and the provider's prompt cache keeps reading it (C1).
use serde_json::Value;

/// The most of a conversation one model call carries, in bytes.
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 24_000;
/// How many entries the window's start moves by when the conversation outgrows it.
pub(crate) const TRANSCRIPT_STEP_ENTRIES: usize = 8;
/// What separates two entries.
const SEPARATOR: &str = "\n\n";

/// Who said what, newest last: the whole conversation when it fits, otherwise
/// its newest entries, after a line saying how many earlier ones are left out.
#[cfg(test)]
pub(crate) fn transcript(conversation: &[Value]) -> String {
    let lines: Vec<String> = conversation.iter().map(line).collect();
    let start = window_start(&lines.iter().map(|l| l.len() + SEPARATOR.len()).collect::<Vec<_>>());
    let shown = lines[start..].join(SEPARATOR);
    match start {
        0 => shown,
        1 => format!("(1 earlier message of this conversation is left out.){SEPARATOR}{shown}"),
        n => format!("({n} earlier messages of this conversation are left out.){SEPARATOR}{shown}"),
    }
}

/// Preserve prior conversation turns as actual `Role::User` / `Role::Assistant`
/// messages instead of flattening them into the first user message (Revision 2 §1, §5),
/// using the same cache-friendly block windowing.
pub(crate) fn messages(conversation: &[Value]) -> Vec<magnus_adapter_proto::Message> {
    use magnus_adapter_proto::{Block, Message, Role};
    if conversation.is_empty() {
        return Vec::new();
    }
    let lines: Vec<String> = conversation.iter().map(line).collect();
    let start = window_start(&lines.iter().map(|l| l.len() + SEPARATOR.len()).collect::<Vec<_>>());
    let mut out: Vec<Message> = Vec::new();
    if start > 0 {
        let omitted =
            if start == 1 { "(1 earlier message of this conversation is left out.)".to_string() } else { format!("({start} earlier messages of this conversation are left out.)") };
        out.push(Message { role: Role::User, content: vec![Block::Text { text: omitted }], state: None });
    }
    for e in &conversation[start..] {
        let text = e["text"].as_str().unwrap_or_default().to_string();
        if text.is_empty() {
            continue;
        }
        let raw_role = e["role"].as_str().unwrap_or("unknown");
        let (role, rendered) = match raw_role {
            "you" | "assistant" | "magnus" => (Role::Assistant, text),
            "person" | "user" => (Role::User, text),
            other => (Role::User, format!("[recorded {other} data]: {text}")),
        };
        // Avoid leading Assistant message (some providers require User first) and merge consecutive same-role entries.
        if out.is_empty() && role == Role::Assistant {
            out.push(Message { role: Role::User, content: vec![Block::Text { text: "[earlier conversation context]".into() }], state: None });
        }
        match out.last_mut() {
            Some(last) if last.role == role => last.content.push(Block::Text { text: rendered }),
            _ => out.push(Message { role, content: vec![Block::Text { text: rendered }], state: None }),
        }
    }
    out
}

fn line(e: &Value) -> String {
    format!("{}: {}", e["role"].as_str().unwrap_or("?"), e["text"].as_str().unwrap_or_default())
}

/// The first entry shown: the earliest block start whose entries fit the
/// budget. When even the newest block does not fit, as many of the newest
/// entries as fit, and the newest always.
fn window_start(sizes: &[usize]) -> usize {
    let n = sizes.len();
    // from[i]: the bytes of entries i.. together.
    let mut from = vec![0usize; n + 1];
    for i in (0..n).rev() {
        from[i] = from[i + 1] + sizes[i];
    }
    if let Some(s) = (0..n).step_by(TRANSCRIPT_STEP_ENTRIES).find(|&s| from[s] <= MAX_TRANSCRIPT_BYTES) {
        return s;
    }
    let mut s = n.saturating_sub(1);
    while s > 0 && from[s - 1] <= MAX_TRANSCRIPT_BYTES {
        s -= 1;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(n: usize, bytes: usize) -> Vec<Value> {
        (0..n).map(|i| json!({ "role": if i % 2 == 0 { "person" } else { "you" }, "text": format!("{i:04} {}", "x".repeat(bytes)) })).collect()
    }

    #[test]
    fn a_short_conversation_is_read_whole() {
        let c = said(6, 100);
        let t = transcript(&c);
        assert!(t.starts_with("person: 0000 "), "{t}");
        assert!(!t.contains("left out"));
        assert_eq!(t.matches(SEPARATOR).count(), 5);
    }

    /// A long thread was sent whole at every call of every turn: hundreds
    /// of kilobytes, growing without end.
    #[test]
    fn a_long_conversation_is_cut_to_its_newest_entries() {
        let c = said(400, 500);
        let t = transcript(&c);
        assert!(t.len() <= MAX_TRANSCRIPT_BYTES + 100, "{} bytes", t.len());
        assert!(t.ends_with(&format!("you: 0399 {}", "x".repeat(500))), "the newest entry is missing");
        let left = t.split(" earlier messages").next().unwrap_or_default().trim_start_matches('(');
        let left: usize = left.parse().unwrap_or_else(|_| panic!("no count of what is left out: {}", &t[..80]));
        assert_eq!(left % TRANSCRIPT_STEP_ENTRIES, 0, "the window starts inside a block");
        assert!(t.contains(&format!("{:04} ", left)), "the first entry shown is not the one after those left out");
    }

    /// Turn after turn the transcript only grows at its end, except when
    /// the window steps ahead a block: the provider's cache keeps reading it.
    #[test]
    fn the_window_moves_by_blocks_so_turns_share_their_start() {
        let c = said(300, 700);
        let (mut steps, mut prev) = (0, transcript(&c[..1]));
        for n in 2..=c.len() {
            let t = transcript(&c[..n]);
            if !t.starts_with(&prev) {
                steps += 1;
            }
            prev = t;
        }
        assert!(steps <= c.len() / TRANSCRIPT_STEP_ENTRIES, "the start moved {steps} times in {} turns", c.len());
        assert!(steps > 0, "a 210 KB conversation was never cut");
    }

    #[test]
    fn the_newest_entry_is_kept_whole_however_long() {
        let c = said(3, MAX_TRANSCRIPT_BYTES * 2);
        let t = transcript(&c);
        assert!(t.starts_with("(2 earlier messages"), "{}", &t[..60]);
        assert!(t.ends_with(&"x".repeat(MAX_TRANSCRIPT_BYTES * 2)));
        assert_eq!(transcript(&[]), "");
    }
}
