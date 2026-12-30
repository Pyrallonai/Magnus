//! Addressable evidence handles (`evidence_locate`, `evidence_read`) with
//! immutable revisions, bounded text/Markdown slicing, isolated zip-bomb-safe
//! DOCX extraction, and live owner/revocation/trash invalidation (Recovery §4).

use crate::boundary::Action;
use crate::kernel::Kernel;
use anyhow::Result;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};

/// Maximum characters returned per `evidence_read` call.
pub const MAX_EVIDENCE_READ_CHARS: usize = 8_000;

/// Hard upper bound on decompressed XML bytes read from a single DOCX archive.
pub const MAX_DOCX_UNCOMPRESSED_BYTES: usize = 2_097_152;

/// Maximum ZIP archive entries inspected in a DOCX file.
pub const MAX_DOCX_ARCHIVE_ENTRIES: usize = 256;

/// Retrieval state of an evidence handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceState {
    Located,
    Partial,
    Full,
    Unavailable,
}

fn sha256_revision(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(&Sha256::digest(bytes)[..16]))
}

fn is_docx(name: &str, media: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".docx") || media.eq_ignore_ascii_case("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
}

fn is_text_media(name: &str, media: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    media.starts_with("text/")
        || matches!(media, "application/json" | "application/xml" | "application/yaml" | "application/x-yaml" | "application/csv")
        || lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".json")
        || lower.ends_with(".csv")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".toml")
        || lower.ends_with(".xml")
}

/// Minimal pure-Rust bounded ZIP entry reader for DOCX archives using `flate2`.
/// Enforces `MAX_DOCX_ARCHIVE_ENTRIES` and `MAX_DOCX_UNCOMPRESSED_BYTES`
/// (zip-bomb safe, zero external `zip` crate dependency).
fn read_zip_xml_entries(bytes: &[u8]) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
    const EOCD_SIG: &[u8; 4] = b"PK\x05\x06";
    const CD_SIG: &[u8; 4] = b"PK\x01\x02";
    const LFH_SIG: &[u8; 4] = b"PK\x03\x04";
    if bytes.len() < 22 {
        return Err("invalid docx archive: truncated".into());
    }
    let search_start = bytes.len().saturating_sub(65_557);
    let eocd_pos = (search_start..=bytes.len() - 22).rev().find(|&i| &bytes[i..i + 4] == EOCD_SIG).ok_or_else(|| "invalid docx archive: missing EOCD".to_string())?;
    let entry_count = u16::from_le_bytes([bytes[eocd_pos + 10], bytes[eocd_pos + 11]]) as usize;
    if entry_count > MAX_DOCX_ARCHIVE_ENTRIES {
        return Err(format!("docx exceeds entry limit ({MAX_DOCX_ARCHIVE_ENTRIES})"));
    }
    let cd_offset = u32::from_le_bytes([bytes[eocd_pos + 16], bytes[eocd_pos + 17], bytes[eocd_pos + 18], bytes[eocd_pos + 19]]) as usize;
    let mut pos = cd_offset;
    let mut total_xml_bytes = 0usize;
    let mut out = Vec::new();
    for _ in 0..entry_count {
        if pos + 46 > bytes.len() || &bytes[pos..pos + 4] != CD_SIG {
            return Err("invalid docx archive: corrupt central directory".into());
        }
        let method = u16::from_le_bytes([bytes[pos + 10], bytes[pos + 11]]);
        let comp_size = u32::from_le_bytes([bytes[pos + 20], bytes[pos + 21], bytes[pos + 22], bytes[pos + 23]]) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;
        let lfh_offset = u32::from_le_bytes([bytes[pos + 42], bytes[pos + 43], bytes[pos + 44], bytes[pos + 45]]) as usize;
        if pos + 46 + name_len + extra_len + comment_len > bytes.len() {
            return Err("invalid docx archive: central directory out of bounds".into());
        }
        let name = String::from_utf8_lossy(&bytes[pos + 46..pos + 46 + name_len]).into_owned();
        pos += 46 + name_len + extra_len + comment_len;
        let wanted = name == "word/document.xml" || (name.starts_with("word/header") && name.ends_with(".xml")) || (name.starts_with("word/footer") && name.ends_with(".xml"));
        if !wanted {
            continue;
        }
        if lfh_offset + 30 > bytes.len() || &bytes[lfh_offset..lfh_offset + 4] != LFH_SIG {
            return Err(format!("invalid docx archive: corrupt local header for {name}"));
        }
        let l_name_len = u16::from_le_bytes([bytes[lfh_offset + 26], bytes[lfh_offset + 27]]) as usize;
        let l_extra_len = u16::from_le_bytes([bytes[lfh_offset + 28], bytes[lfh_offset + 29]]) as usize;
        let data_start = lfh_offset + 30 + l_name_len + l_extra_len;
        let data_end = data_start.saturating_add(comp_size);
        if data_end > bytes.len() {
            return Err(format!("invalid docx archive: entry {name} truncated"));
        }
        let raw = &bytes[data_start..data_end];
        let remaining = MAX_DOCX_UNCOMPRESSED_BYTES.saturating_sub(total_xml_bytes);
        let mut buf = Vec::new();
        match method {
            0 => {
                if raw.len() > remaining {
                    return Err(format!("docx XML exceeds uncompressed limit ({MAX_DOCX_UNCOMPRESSED_BYTES} bytes)"));
                }
                buf.extend_from_slice(raw);
            }
            8 => {
                let mut dec = flate2::read::DeflateDecoder::new(Cursor::new(raw)).take((remaining + 1) as u64);
                dec.read_to_end(&mut buf).map_err(|e| format!("docx inflate {name}: {e}"))?;
                if buf.len() > remaining {
                    return Err(format!("docx XML exceeds uncompressed limit ({MAX_DOCX_UNCOMPRESSED_BYTES} bytes)"));
                }
            }
            other => return Err(format!("unsupported docx compression method {other}")),
        }
        total_xml_bytes += buf.len();
        out.push((name, buf));
    }
    Ok(out)
}

/// Isolated, bounded pure-Rust DOCX XML text extraction.
/// Guards against zip bombs (`MAX_DOCX_ARCHIVE_ENTRIES`,
/// `MAX_DOCX_UNCOMPRESSED_BYTES`) and never executes embedded content/macros.
pub fn extract_docx_text(bytes: &[u8]) -> std::result::Result<String, String> {
    let mut entries = read_zip_xml_entries(bytes)?;
    if entries.is_empty() {
        return Err("docx archive does not contain word/document.xml".into());
    }
    entries.sort_by(|(a, _), (b, _)| {
        let rank = |n: &str| {
            if n == "word/document.xml" {
                0
            } else if n.starts_with("word/header") {
                1
            } else {
                2
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    let mut sections: Vec<String> = Vec::new();
    for (_, buf) in entries {
        let xml = String::from_utf8_lossy(&buf);
        let extracted = parse_wordprocessing_xml(&xml);
        if !extracted.trim().is_empty() {
            sections.push(extracted);
        }
    }
    Ok(sections.join("\n\n"))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'")
}

/// Extract paragraphs, tabs, breaks, and text runs from OOXML WordprocessingML.
fn parse_wordprocessing_xml(xml: &str) -> String {
    let mut out = String::new();
    let mut in_text = false;
    let mut rest = xml;
    while !rest.is_empty() {
        if let Some(lt) = rest.find('<') {
            if in_text && lt > 0 {
                out.push_str(&unescape_xml(&rest[..lt]));
            }
            let after_lt = &rest[lt + 1..];
            let Some(gt) = after_lt.find('>') else { break };
            let tag = after_lt[..gt].trim();
            let tag_name = tag.split_whitespace().next().unwrap_or("").trim_end_matches('/');
            match tag_name {
                "w:t" | "t" if !tag.ends_with('/') => in_text = true,
                "/w:t" | "/t" => in_text = false,
                "w:tab" | "tab" => out.push('\t'),
                "w:br" | "br" | "w:cr" | "cr" => out.push('\n'),
                "/w:p" | "/p" | "/w:tr" | "/tr" => {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                }
                "/w:tc" | "/tc" => out.push('\t'),
                _ => {}
            }
            rest = &after_lt[gt + 1..];
        } else {
            if in_text {
                out.push_str(&unescape_xml(rest));
            }
            break;
        }
    }
    out.trim().to_string()
}

fn slice_chars(text: &str, offset: usize, limit: usize) -> (String, usize, bool) {
    let total = text.chars().count();
    let cap = limit.clamp(1, MAX_EVIDENCE_READ_CHARS);
    let sliced: String = text.chars().skip(offset).take(cap).collect();
    let returned = sliced.chars().count();
    let truncated = offset.saturating_add(returned) < total;
    (sliced, total, truncated)
}

fn is_xlsx(name: &str, media: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xlsx") || media.eq_ignore_ascii_case("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
}

fn is_pptx(name: &str, media: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".pptx") || media.eq_ignore_ascii_case("application/vnd.openxmlformats-officedocument.presentationml.presentation")
}

fn is_pdf(name: &str, media: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".pdf") || media.eq_ignore_ascii_case("application/pdf")
}

fn extract_xlsx_text(bytes: &[u8]) -> std::result::Result<String, String> {
    let Some(book) = crate::artifact::ooxml::xlsx::read(bytes) else {
        return Err("could not parse .xlsx workbook".into());
    };
    let mut out = String::new();
    for sheet in &book.sheets {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("# Sheet: {}\n", sheet.name));
        for row in &sheet.rows {
            let line: Vec<String> = row
                .iter()
                .map(|c| {
                    let display = if !c.shown.is_empty() { &c.shown } else { &c.v };
                    if c.kind == crate::artifact::ooxml::sheet::Kind::Error {
                        format!("[ERROR:{display}]")
                    } else {
                        display.to_string()
                    }
                })
                .collect();
            if line.iter().any(|s| !s.is_empty()) {
                out.push_str(&line.join("\t"));
                out.push('\n');
            }
        }
    }
    Ok(out.trim().to_string())
}

fn extract_pptx_text(bytes: &[u8]) -> std::result::Result<String, String> {
    let Some(deck) = crate::artifact::ooxml::pptx_read::read(bytes) else {
        return Err("could not parse .pptx presentation".into());
    };
    let mut out = String::new();
    for (idx, slide) in deck.slides.iter().enumerate() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("# Slide {}\n", idx + 1));
        if let Ok(val) = serde_json::to_value(slide) {
            collect_slide_strings(&val, &mut out);
        }
    }
    Ok(out.trim().to_string())
}

fn collect_slide_strings(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && !t.starts_with('#') && !t.starts_with("media:") {
                out.push_str(t);
                out.push('\n');
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_slide_strings(item, out);
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                if matches!(k.as_str(), "title" | "subtitle" | "text" | "body" | "right" | "notes" | "rows" | "value" | "label" | "runs" | "shapes") {
                    collect_slide_strings(val, out);
                }
            }
        }
        _ => {}
    }
}

fn extract_pdf_text(bytes: &[u8]) -> std::result::Result<String, String> {
    crate::pdf_text::extract_pdf_text(bytes)
}

fn decode_bytes_to_text(name: &str, media: &str, bytes: &[u8]) -> std::result::Result<String, String> {
    if is_docx(name, media) {
        return extract_docx_text(bytes);
    }
    if is_xlsx(name, media) {
        return extract_xlsx_text(bytes);
    }
    if is_pptx(name, media) {
        return extract_pptx_text(bytes);
    }
    if is_pdf(name, media) {
        return extract_pdf_text(bytes);
    }
    if is_text_media(name, media) {
        return Ok(String::from_utf8_lossy(bytes).into_owned());
    }
    match std::str::from_utf8(bytes) {
        Ok(s) if !s.contains('\0') => Ok(s.to_string()),
        _ => Err(format!("binary artifact ({media}, {} bytes); text extraction unsupported for this media type", bytes.len())),
    }
}

impl Kernel {
    /// Load a task's attachments from in-memory state, falling back to
    /// owner-scoped `public.content` (via `task.seq`) after a server restart.
    pub(crate) async fn task_attachments_for(&self, person: &str, task_id: &str) -> Vec<Value> {
        let (in_mem, seq) = self.read(|s| (s.attachments.get(task_id).cloned(), s.tasks.get(task_id).map(|t| t.seq)));
        if let Some(atts) = in_mem.filter(|v| !v.is_empty()) {
            return atts;
        }
        let Some(seq) = seq else { return Vec::new() };
        self.recall
            .fields(person, &[seq], &["attachments"])
            .await
            .ok()
            .and_then(|mut map| map.remove(&seq))
            .and_then(|v| v.get("attachments").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    }

    /// `evidence_locate`: enumerate addressable evidence handles accessible to
    /// the current run (attachments, library files, project files, recorded tool
    /// results) with immutable revision tokens and availability state.
    pub(crate) async fn evidence_locate_tool(&self, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else { anyhow::bail!("no such run") };
        let query = a.input["query"].as_str().map(|q| q.trim().to_ascii_lowercase()).filter(|q| !q.is_empty());
        let matches_query = |hay: &str| query.as_ref().is_none_or(|q| hay.to_ascii_lowercase().contains(q));

        let mut handles: Vec<Value> = Vec::new();
        let attachments = self.task_attachments_for(&run.person, &run.task).await;
        let (file_ids, project_files) = self.read(|s| {
            let fids = s.tasks.get(&run.task).map(|t| t.files.clone()).unwrap_or_default();
            let pfiles: Vec<(String, String, usize)> = s
                .tasks
                .get(&run.task)
                .and_then(|t| t.project.as_ref())
                .map(|p| {
                    p.files
                        .iter()
                        .filter_map(|fid| {
                            let f = s.library.files().get(fid)?;
                            if s.trash.gone(fid) || f.person != run.person {
                                return None;
                            }
                            Some((f.name.clone(), f.media_type.clone(), f.size))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (fids, pfiles)
        });

        for (idx, att) in attachments.iter().enumerate() {
            let name = att["name"].as_str().unwrap_or("attachment");
            let media = att["media_type"].as_str().unwrap_or("application/octet-stream");
            if !matches_query(name) && !matches_query(media) {
                continue;
            }
            let raw_b64 = att["data_b64"].as_str().unwrap_or_default();
            let (rev, byte_len, state) = match base64::engine::general_purpose::STANDARD.decode(raw_b64) {
                Ok(bytes) if !bytes.is_empty() => (sha256_revision(&bytes), bytes.len(), EvidenceState::Located),
                _ => ("unavailable".into(), 0, EvidenceState::Unavailable),
            };
            handles.push(json!({
                "handle": format!("att:{idx}:{name}"),
                "source_kind": "attachment",
                "name": name,
                "media_type": media,
                "revision": rev,
                "byte_len": byte_len,
                "state": state,
            }));
        }

        for fid in file_ids {
            let meta = self.read(|s| {
                let gone = s.trash.gone(&fid);
                s.library.files().get(&fid).filter(|f| f.person == run.person).map(|f| (f.name.clone(), f.media_type.clone(), f.size, f.seq, gone))
            });
            let Some((name, media, bytes, seq, gone)) = meta else { continue };
            if !matches_query(&name) && !matches_query(&fid) {
                continue;
            }
            handles.push(json!({
                "handle": format!("file:{fid}"),
                "source_kind": "library_file",
                "name": name,
                "media_type": media,
                "revision": format!("seq:{seq}"),
                "byte_len": bytes,
                "state": if gone { EvidenceState::Unavailable } else { EvidenceState::Located },
            }));
        }

        for (name, media, bytes) in project_files {
            if !matches_query(&name) {
                continue;
            }
            handles.push(json!({
                "handle": format!("proj:{name}"),
                "source_kind": "project_file",
                "name": name,
                "media_type": media,
                "revision": format!("bytes:{bytes}"),
                "byte_len": bytes,
                "state": EvidenceState::Located,
            }));
        }

        let mut call_ids: Vec<&String> = run.results.keys().collect();
        call_ids.sort();
        for cid in call_ids {
            let Some(rec) = run.results.get(cid) else { continue };
            let recalled_data = match rec.data.clone() {
                Some(d) => Some(d),
                None => self.recall.fields(&run.person, &[rec.seq], &["data"]).await.ok().and_then(|mut m| m.remove(&rec.seq)).and_then(|v| v.get("data").cloned()),
            };
            if let Some(dls) = recalled_data.as_ref().and_then(|d| d.get("downloads")).and_then(Value::as_array) {
                for (d_idx, dl) in dls.iter().enumerate() {
                    let dl_name = dl["filename"].as_str().unwrap_or("download");
                    if !matches_query(dl_name) && !matches_query(cid) {
                        continue;
                    }
                    let b64 = dl["content_b64"].as_str().unwrap_or_default();
                    let (rev, blen, st) = match base64::engine::general_purpose::STANDARD.decode(b64) {
                        Ok(bytes) if !bytes.is_empty() => (sha256_revision(&bytes), bytes.len(), EvidenceState::Located),
                        _ => ("unavailable".into(), 0, EvidenceState::Unavailable),
                    };
                    handles.push(json!({
                        "handle": format!("dl:{cid}:{d_idx}:{dl_name}"),
                        "source_kind": "browser_download",
                        "name": dl_name,
                        "media_type": dl["media_type"].as_str().unwrap_or("application/octet-stream"),
                        "revision": rev,
                        "byte_len": blen,
                        "state": st,
                    }));
                }
            }
            if !matches_query(cid) && !matches_query(&rec.status) {
                continue;
            }
            handles.push(json!({
                "handle": format!("call:{cid}"),
                "source_kind": "tool_result",
                "name": cid,
                "media_type": "text/plain",
                "revision": format!("seq:{}", rec.seq),
                "byte_len": rec.text.len(),
                "state": EvidenceState::Located,
            }));
        }

        let shared_msgs: Vec<(String, String, String, String, usize)> = self.read(|s| {
            let mut out = Vec::new();
            for w in s.shared.all() {
                if !w.members.contains_key(&run.person) {
                    continue;
                }
                let ws_id = &w.id;
                for (ch_id, ch) in &w.channels {
                    if !w.sees(ch_id, &run.person) {
                        continue;
                    }
                    for m in ch.messages.iter().rev().take(16) {
                        if m.id.is_empty() || w.chat.unsent.contains(&m.id) {
                            continue;
                        }
                        let h = format!("shared:{ws_id}:{ch_id}:{}", m.id);
                        if !matches_query(&h) && !matches_query(&m.sender) && !matches_query(&ch.name) {
                            continue;
                        }
                        let seq = s.shared.message_seqs(&m.id).last().copied().unwrap_or(0);
                        out.push((h, format!("{} in #{}", m.sender, ch.name), format!("seq:{seq}"), m.id.clone(), m.text.len()));
                    }
                }
            }
            out
        });
        for (h, label_name, rev, _mid, blen) in shared_msgs {
            handles.push(json!({
                "handle": h,
                "source_kind": "shared_message",
                "name": label_name,
                "media_type": "text/plain",
                "revision": rev,
                "byte_len": blen,
                "state": EvidenceState::Located,
            }));
        }

        let payload = json!({ "handles": handles });
        Ok((serde_json::to_string_pretty(&payload)?, false, Some(payload)))
    }

    /// `evidence_read`: read a bounded character range from an addressable
    /// evidence handle after rechecking current owner access and non-erasure.
    pub(crate) async fn evidence_read_tool(&self, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else { anyhow::bail!("no such run") };
        let handle = a.input["handle"].as_str().map(str::trim).unwrap_or_default();
        let offset = a.input["offset"].as_u64().unwrap_or(0) as usize;
        let limit = a.input["limit"].as_u64().unwrap_or(MAX_EVIDENCE_READ_CHARS as u64) as usize;

        let unavailable = |reason: String| {
            let v = json!({ "handle": handle, "state": EvidenceState::Unavailable, "reason": reason });
            Ok((serde_json::to_string(&v).unwrap_or(reason), true, Some(v)))
        };

        let (revision, text) = if let Some(rest) = handle.strip_prefix("att:") {
            let Some((idx_str, _)) = rest.split_once(':') else {
                return unavailable("malformed attachment handle".into());
            };
            let Ok(idx) = idx_str.parse::<usize>() else {
                return unavailable("malformed attachment index".into());
            };
            let att = self.task_attachments_for(&run.person, &run.task).await.into_iter().nth(idx);
            let Some(att) = att else {
                return unavailable("attachment is unavailable or erased".into());
            };
            let name = att["name"].as_str().unwrap_or("attachment");
            let media = att["media_type"].as_str().unwrap_or("application/octet-stream");
            let raw_b64 = att["data_b64"].as_str().unwrap_or_default();
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw_b64) else {
                return unavailable("attachment bytes could not be decoded".into());
            };
            let rev = sha256_revision(&bytes);
            match decode_bytes_to_text(name, media, &bytes) {
                Ok(t) => (rev, t),
                Err(why) => return unavailable(why),
            }
        } else if let Some(fid) = handle.strip_prefix("file:") {
            let file = self.read(|s| {
                if s.trash.gone(fid) {
                    return None;
                }
                s.library.files().get(fid).filter(|f| f.person == run.person).cloned()
            });
            let Some(f) = file else {
                return unavailable("file is unavailable, revoked, or trashed".into());
            };
            let Some(bytes) = self.file_bytes(&f).await? else {
                return unavailable("file content has been erased".into());
            };
            let rev = sha256_revision(&bytes);
            match decode_bytes_to_text(&f.name, &f.media_type, &bytes) {
                Ok(t) => (rev, t),
                Err(why) => return unavailable(why),
            }
        } else if let Some(name) = handle.strip_prefix("proj:") {
            let Some(f) = self.project_file(&run.id, name) else {
                return unavailable("project file is unavailable or access was revoked".into());
            };
            let Some(bytes) = self.file_bytes(&f).await? else {
                return unavailable("project file content has been erased".into());
            };
            let rev = sha256_revision(&bytes);
            match decode_bytes_to_text(&f.name, &f.media_type, &bytes) {
                Ok(t) => (rev, t),
                Err(why) => return unavailable(why),
            }
        } else if let Some(rest) = handle.strip_prefix("dl:") {
            let parts: Vec<&str> = rest.splitn(3, ':').collect();
            if parts.len() < 2 {
                return unavailable("malformed download handle".into());
            }
            let cid = parts[0];
            let Ok(d_idx) = parts[1].parse::<usize>() else {
                return unavailable("malformed download index".into());
            };
            let rec_opt = self.read(|s| s.runs.values().filter(|r| r.person == run.person).find_map(|r| r.results.get(cid).cloned()));
            let Some(rec) = rec_opt else {
                return unavailable("browser download record not found".into());
            };
            let recalled_data = match rec.data {
                Some(d) => Some(d),
                None => self.recall.fields(&run.person, &[rec.seq], &["data"]).await.ok().and_then(|mut m| m.remove(&rec.seq)).and_then(|v| v.get("data").cloned()),
            };
            let Some(dl) = recalled_data.as_ref().and_then(|d| d.get("downloads")).and_then(Value::as_array).and_then(|a| a.get(d_idx)) else {
                return unavailable("browser download content is unavailable or erased".into());
            };
            let dl_name = dl["filename"].as_str().unwrap_or("download");
            let dl_media = dl["media_type"].as_str().unwrap_or("application/octet-stream");
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(dl["content_b64"].as_str().unwrap_or_default()) else {
                return unavailable("browser download bytes could not be decoded".into());
            };
            let rev = sha256_revision(&bytes);
            match decode_bytes_to_text(dl_name, dl_media, &bytes) {
                Ok(t) => (rev, t),
                Err(why) => return unavailable(why),
            }
        } else if let Some(rest) = handle.strip_prefix("shared:") {
            let parts: Vec<&str> = rest.splitn(3, ':').collect();
            if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
                return unavailable("malformed shared message handle".into());
            }
            let (ws_id, ch_id, msg_id) = (parts[0], parts[1], parts[2]);
            let lookup = self.read(|s| {
                let w = s.shared.workspace(ws_id)?;
                if !w.members.contains_key(&run.person) || !w.sees(ch_id, &run.person) || w.chat.unsent.contains(msg_id) {
                    return None;
                }
                let ch = w.channels.get(ch_id)?;
                let msg = ch.messages.iter().find(|m| m.id == msg_id)?;
                let seqs = s.shared.message_seqs(msg_id).to_vec();
                Some((msg.sender.clone(), msg.text.clone(), seqs))
            });
            let Some((sender, mem_text, seqs)) = lookup else {
                return unavailable("shared message is unavailable, unsent, or access was revoked".into());
            };
            let body_text = if !mem_text.is_empty() {
                mem_text
            } else if !seqs.is_empty() {
                let contents = self.log.contents(&seqs).await?;
                seqs.iter()
                    .rev()
                    .find_map(|sq| {
                        let b = contents.get(sq)?;
                        b["chat"]["text"].as_str().or_else(|| b["message"]["text"].as_str()).filter(|t| !t.is_empty()).map(String::from)
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if body_text.is_empty() {
                return unavailable("shared message content has been erased".into());
            }
            let last_seq = seqs.last().copied().unwrap_or(0);
            (format!("seq:{last_seq}"), format!("[{sender}]\n{body_text}"))
        } else if let Some(cid) = handle.strip_prefix("call:") {
            let Some(rec) = run.results.get(cid) else {
                return unavailable("recorded tool result not found in this run".into());
            };
            (format!("seq:{}", rec.seq), rec.text.clone())
        } else {
            return unavailable("handle must start with att:, file:, proj:, dl:, shared:, or call:".into());
        };

        let (content, total_chars, truncated) = slice_chars(&text, offset, limit);
        let state = if truncated || offset > 0 { EvidenceState::Partial } else { EvidenceState::Full };
        let returned_chars = content.chars().count();
        let data = json!({
            "handle": handle,
            "revision": revision,
            "state": state,
            "offset": offset,
            "returned_chars": returned_chars,
            "total_chars": total_chars,
            "truncated": truncated,
            "content": content,
        });
        let summary = format!("[evidence {handle} rev={revision} state={state:?} chars={offset}..{}/{total_chars}]\n{content}", offset + returned_chars);
        Ok((summary, false, Some(data)))
    }
}

#[cfg(test)]
#[path = "evidence_handles_tests.rs"]
mod tests;
