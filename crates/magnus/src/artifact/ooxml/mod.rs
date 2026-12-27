//! The one OOXML writer (docs/proposals/2026-12-05-artifacts-and-apps.md):
//! a zip of XML parts, so a real Office file is made on the server with no
//! Office, LibreOffice or python-docx. Word documents are `docx` (written
//! from `word::Word`, read back by `word::read`), spreadsheets `xlsx`
//! (`sheet::Workbook`, made and worked out by a spreadsheet engine), presentations
//! `pptx` (`slides::Deck`, written by `pptx`, read by `pptx_read`). Charts are native Office
//! charts (`chart`). `Parts` is any of the three as the app edits it.

mod chart;
mod docx;
mod docx_style;
pub mod markup;
pub mod media;
mod package;
mod parts;
pub mod pptx;
mod pptx_foreign;
pub(crate) mod pptx_read;
pub mod sheet;
mod sheet_look;
pub mod slide_layout;
pub mod slides;
pub mod word;
pub mod word_theme;
pub mod xlsx;
mod xlsx_repair;

pub use docx::{docx, DOCX_TYPE};
pub use parts::Parts;
pub use word::Word;
pub use xlsx::{xlsx, XLSX_TYPE};

/// A presentation's media type.
pub const PPTX_TYPE: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";

pub(crate) const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
pub(crate) const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Text made safe for an XML element or attribute, stripping illegal XML 1.0 characters.
pub(crate) fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let legal = matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && !matches!(c, '\u{FFFE}' | '\u{FFFF}'));
        if !legal {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// A part's relationships, numbered rId1 on in the order given.
pub(crate) fn rels(items: &[(&str, String)]) -> String {
    let all: String = items.iter().enumerate().map(|(i, (kind, to))| format!(r#"<Relationship Id="rId{}" Type="{REL}/{kind}" Target="{to}"/>"#, i + 1)).collect();
    format!(r#"{HEAD}<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{all}</Relationships>"#)
}

/// A zip with nothing compressed, which every reader accepts. Names are
/// marked UTF-8 (general purpose bit 11).
pub(crate) fn zip<B: AsRef<[u8]>>(entries: &[(String, B)]) -> Vec<u8> {
    let (mut out, mut central, count) = (Vec::new(), Vec::new(), entries.len() as u16);
    for (name, body) in entries {
        let body = body.as_ref();
        let offset = out.len() as u32;
        let crc = crc32fast::hash(body);
        let size = body.len() as u32;
        let shared = |sig: &[u8], extra: &[u8], to: &mut Vec<u8>| {
            to.extend_from_slice(sig);
            to.extend_from_slice(extra);
            to.extend_from_slice(&[20, 0, 0, 8, 0, 0, 0, 0, 33, 0]);
            for v in [crc, size, size] {
                to.extend_from_slice(&v.to_le_bytes());
            }
            to.extend_from_slice(&(name.len() as u16).to_le_bytes());
            to.extend_from_slice(&[0, 0]);
        };
        shared(&[0x50, 0x4b, 3, 4], &[], &mut out);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(body);
        shared(&[0x50, 0x4b, 1, 2], &[20, 0], &mut central);
        central.extend_from_slice(&[0; 10]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let start = out.len() as u32;
    let size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&[0x50, 0x4b, 5, 6, 0, 0, 0, 0]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    /// The parts of a stored zip, by name, read back the way any reader
    /// does: from the central directory.
    pub(crate) fn unzip(bytes: &[u8]) -> std::collections::BTreeMap<String, String> {
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]) as usize;
        let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        let end = bytes.len() - 22;
        assert_eq!(&bytes[end..end + 4], &[0x50, 0x4b, 5, 6], "no end of central directory");
        let (count, mut at) = (u16_at(end + 10), u32_at(end + 16));
        let mut out = std::collections::BTreeMap::new();
        for _ in 0..count {
            assert_eq!(&bytes[at..at + 4], &[0x50, 0x4b, 1, 2]);
            let (crc, size, name_len, local) = (u32_at(at + 16), u32_at(at + 20), u16_at(at + 28), u32_at(at + 42));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
            let body_at = local + 30 + u16_at(local + 26) + u16_at(local + 28);
            let body = &bytes[body_at..body_at + size];
            assert_eq!(crc32fast::hash(body) as usize, crc, "{name}'s checksum");
            out.insert(name, String::from_utf8_lossy(body).into_owned());
            at += 46 + name_len;
        }
        out
    }
}
