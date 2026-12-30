//! Pure-Rust bounded PDF text extraction supporting `/ToUnicode` CMap tables
//! (`beginbfchar` / `beginbfrange`), hex strings `<...>`, `TJ` kerning arrays,
//! octal escapes, positioning line breaks (`T*`, `'`, `"`, `Td`, `TD`, `Tm`),
//! and `/FlateDecode` content streams.

use std::collections::HashMap;
use std::io::Read;

const MAX_DECOMPRESSED_PDF_BYTES: usize = 16 * 1024 * 1024;
/// Kerning adjustment threshold (in thousandths of text space) treated as an inter-word space.
const TJ_WORD_SPACE_THRESHOLD: f64 = -160.0;

pub(crate) fn extract_pdf_text(bytes: &[u8]) -> Result<String, String> {
    if !bytes.starts_with(b"%PDF-") {
        return Err("invalid PDF header".into());
    }
    if let Some(doc) = crate::artifact::pdf::read(bytes) {
        if let Ok(val) = serde_json::to_value(&doc) {
            let mut out = String::new();
            collect_magnus_pdf_strings(&val, &mut out);
            if !out.trim().is_empty() {
                return Ok(out.trim().to_string());
            }
        }
    }

    let streams = collect_decoded_streams(bytes);
    let mut cmap: HashMap<u32, String> = HashMap::new();
    let mut cmap_has_2byte = false;
    parse_cmaps_in_slice(bytes, &mut cmap, &mut cmap_has_2byte);
    for stream in &streams {
        parse_cmaps_in_slice(stream, &mut cmap, &mut cmap_has_2byte);
    }

    let mut out = String::new();
    if streams.is_empty() {
        extract_content_stream(bytes, &cmap, cmap_has_2byte, &mut out);
    } else {
        for stream in &streams {
            if stream.windows(12).any(|w| w == b"beginbfchar" || w.starts_with(b"beginbfrang")) {
                continue;
            }
            extract_content_stream(stream, &cmap, cmap_has_2byte, &mut out);
        }
        if out.trim().is_empty() {
            extract_content_stream(bytes, &cmap, cmap_has_2byte, &mut out);
        }
    }

    let normalized = normalize_extracted_lines(&out);
    if normalized.is_empty() {
        Err("PDF contains no extractable text layer (may be scanned image)".into())
    } else {
        Ok(normalized)
    }
}

fn collect_magnus_pdf_strings(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && !t.starts_with('#') && !t.starts_with("media:") {
                out.push_str(t);
                out.push('\n');
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_magnus_pdf_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, val) in map {
                if matches!(k.as_str(), "title" | "subtitle" | "text" | "body" | "right" | "notes" | "rows" | "value" | "label" | "runs" | "shapes") {
                    collect_magnus_pdf_strings(val, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_decoded_streams(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut budget = MAX_DECOMPRESSED_PDF_BYTES;
    while pos < bytes.len() && budget > 0 {
        let Some(rel) = find_stream_keyword(&bytes[pos..]) else {
            break;
        };
        let mut s_start = pos + rel + 6;
        if bytes.get(s_start) == Some(&b'\r') {
            s_start += 1;
        }
        if bytes.get(s_start) == Some(&b'\n') {
            s_start += 1;
        } else if bytes.get(s_start - 1) != Some(&b'\r') {
            pos = s_start;
            continue;
        }
        let Some(end_rel) = bytes[s_start..].windows(9).position(|w| w == b"endstream") else {
            break;
        };
        let mut raw = &bytes[s_start..s_start + end_rel];
        while raw.last().is_some_and(|b| *b == b'\r' || *b == b'\n') {
            raw = &raw[..raw.len() - 1];
        }
        let dict_start = (pos + rel).saturating_sub(256);
        let dict_slice = &bytes[dict_start..pos + rel];
        let is_flate = dict_slice.windows(11).any(|w| w == b"FlateDecode");
        let mut decoded = Vec::new();
        if is_flate {
            let dec = flate2::read::ZlibDecoder::new(raw);
            if dec.take(budget as u64).read_to_end(&mut decoded).is_err() || decoded.is_empty() {
                decoded.clear();
                let raw_deflate = flate2::read::DeflateDecoder::new(raw);
                let _ = raw_deflate.take(budget as u64).read_to_end(&mut decoded);
            }
        }
        if !decoded.is_empty() {
            budget = budget.saturating_sub(decoded.len());
            out.push(decoded);
        } else if !is_flate && !raw.is_empty() {
            let take_len = raw.len().min(budget);
            budget = budget.saturating_sub(take_len);
            out.push(raw[..take_len].to_vec());
        }
        pos = s_start + end_rel + 9;
    }
    out
}

fn find_stream_keyword(hay: &[u8]) -> Option<usize> {
    let mut idx = 0usize;
    while idx + 6 <= hay.len() {
        let rel = hay[idx..].windows(6).position(|w| w == b"stream")?;
        let abs = idx + rel;
        let prev_is_end = abs >= 3 && &hay[abs - 3..abs] == b"end";
        let next_ok = matches!(hay.get(abs + 6), Some(b'\r' | b'\n'));
        if !prev_is_end && next_ok {
            return Some(abs);
        }
        idx = abs + 6;
    }
    None
}

fn parse_cmaps_in_slice(data: &[u8], cmap: &mut HashMap<u32, String>, has_2byte: &mut bool) {
    let text = String::from_utf8_lossy(data);
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("beginbfchar") {
        let after = &rest[start + "beginbfchar".len()..];
        let Some(end) = after.find("endbfchar") else { break };
        parse_bfchar_section(&after[..end], cmap, has_2byte);
        rest = &after[end + "endbfchar".len()..];
    }
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("beginbfrange") {
        let after = &rest[start + "beginbfrange".len()..];
        let Some(end) = after.find("endbfrange") else { break };
        parse_bfrange_section(&after[..end], cmap, has_2byte);
        rest = &after[end + "endbfrange".len()..];
    }
}

fn next_hex_token(s: &str) -> Option<(&str, &str)> {
    let open = s.find('<')?;
    let after = &s[open + 1..];
    if let Some(rest) = after.strip_prefix('<') {
        return next_hex_token(rest);
    }
    let close = after.find('>')?;
    Some((&after[..close], &after[close + 1..]))
}

fn parse_hex_u32(hex_s: &str) -> Option<(u32, usize)> {
    let clean: String = hex_s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.is_empty() || clean.len() > 8 {
        return None;
    }
    u32::from_str_radix(&clean, 16).ok().map(|v| (v, clean.len()))
}

fn decode_unicode_hex(hex_s: &str) -> Option<String> {
    let clean: String = hex_s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.is_empty() {
        return None;
    }
    if clean.len() == 2 {
        let b = u8::from_str_radix(&clean, 16).ok()?;
        return Some((b as char).to_string());
    }
    let mut units = Vec::new();
    let mut i = 0;
    while i + 4 <= clean.len() {
        units.push(u16::from_str_radix(&clean[i..i + 4], 16).ok()?);
        i += 4;
    }
    if units.is_empty() {
        let code = u32::from_str_radix(&clean, 16).ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    String::from_utf16(&units).ok()
}

fn parse_bfchar_section(sec: &str, cmap: &mut HashMap<u32, String>, has_2byte: &mut bool) {
    let mut cur = sec;
    while let Some((src_hex, rest1)) = next_hex_token(cur) {
        let Some((dst_hex, rest2)) = next_hex_token(rest1) else { break };
        if let (Some((code, hex_len)), Some(mapped)) = (parse_hex_u32(src_hex), decode_unicode_hex(dst_hex)) {
            if hex_len > 2 {
                *has_2byte = true;
            }
            cmap.insert(code, mapped);
        }
        cur = rest2;
    }
}

fn parse_bfrange_section(sec: &str, cmap: &mut HashMap<u32, String>, has_2byte: &mut bool) {
    let mut cur = sec;
    loop {
        let trimmed = cur.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let Some((lo_hex, rest1)) = next_hex_token(trimmed) else { break };
        let Some((hi_hex, rest2)) = next_hex_token(rest1) else { break };
        let (Some((lo, lo_len)), Some((hi, _))) = (parse_hex_u32(lo_hex), parse_hex_u32(hi_hex)) else {
            cur = rest2;
            continue;
        };
        if lo_len > 2 {
            *has_2byte = true;
        }
        let rest2_trim = rest2.trim_start();
        if let Some(after_bracket) = rest2_trim.strip_prefix('[') {
            let Some(end_bracket) = after_bracket.find(']') else { break };
            let mut arr_s = &after_bracket[..end_bracket];
            let mut code = lo;
            while code <= hi && (code - lo) < 4096 {
                let Some((dst_hex, next_arr)) = next_hex_token(arr_s) else { break };
                if let Some(mapped) = decode_unicode_hex(dst_hex) {
                    cmap.insert(code, mapped);
                }
                arr_s = next_arr;
                code += 1;
            }
            cur = &after_bracket[end_bracket + 1..];
        } else if let Some((dst_hex, rest3)) = next_hex_token(rest2_trim) {
            if let Some(base_str) = decode_unicode_hex(dst_hex) {
                let mut chars: Vec<u32> = base_str.chars().map(|c| c as u32).collect();
                if let Some(&last_cp) = chars.last() {
                    let span = hi.saturating_sub(lo).min(4096);
                    for offset in 0..=span {
                        let len = chars.len();
                        chars[len - 1] = last_cp.saturating_add(offset);
                        let s: String = chars.iter().filter_map(|&cp| char::from_u32(cp)).collect();
                        if !s.is_empty() {
                            cmap.insert(lo + offset, s);
                        }
                    }
                }
            }
            cur = rest3;
        } else {
            break;
        }
    }
}

#[derive(Debug)]
enum PdfAtom {
    Bytes(Vec<u8>, bool),
    Array(Vec<PdfAtom>),
    Number(f64),
    Op(String),
}

fn extract_content_stream(stream: &[u8], cmap: &HashMap<u32, String>, cmap_has_2byte: bool, out: &mut String) {
    let atoms = tokenize_bt_blocks(stream);
    let mut args: Vec<PdfAtom> = Vec::new();
    let mut last_tm_y: Option<f64> = None;

    for atom in atoms {
        match atom {
            PdfAtom::Op(op) => {
                match op.as_str() {
                    "BT" => {
                        last_tm_y = None;
                    }
                    "ET" => {
                        push_newline(out);
                        last_tm_y = None;
                    }
                    "T*" => push_newline(out),
                    "Tj" => {
                        if let Some(PdfAtom::Bytes(b, is_hex)) = args.pop() {
                            append_decoded_bytes(&b, is_hex, cmap, cmap_has_2byte, out);
                        }
                    }
                    "'" => {
                        push_newline(out);
                        if let Some(PdfAtom::Bytes(b, is_hex)) = args.pop() {
                            append_decoded_bytes(&b, is_hex, cmap, cmap_has_2byte, out);
                        }
                    }
                    "\"" => {
                        push_newline(out);
                        if let Some(PdfAtom::Bytes(b, is_hex)) = args.pop() {
                            append_decoded_bytes(&b, is_hex, cmap, cmap_has_2byte, out);
                        }
                    }
                    "TJ" => {
                        if let Some(PdfAtom::Array(items)) = args.pop() {
                            for item in items {
                                match item {
                                    PdfAtom::Bytes(b, is_hex) => append_decoded_bytes(&b, is_hex, cmap, cmap_has_2byte, out),
                                    PdfAtom::Number(kern) if kern <= TJ_WORD_SPACE_THRESHOLD && !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') => {
                                        out.push(' ');
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "Td" | "TD" => {
                        if args.len() >= 2 {
                            let dy = match &args[args.len() - 1] {
                                PdfAtom::Number(n) => *n,
                                _ => 0.0,
                            };
                            let dx = match &args[args.len() - 2] {
                                PdfAtom::Number(n) => *n,
                                _ => 0.0,
                            };
                            if dy.abs() > 0.5 {
                                push_newline(out);
                            } else if dx > 3.0 && !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                                out.push(' ');
                            }
                        }
                    }
                    "Tm" if args.len() >= 6 => {
                        if let PdfAtom::Number(y) = args[args.len() - 1] {
                            if let Some(prev_y) = last_tm_y {
                                if (y - prev_y).abs() > 1.5 {
                                    push_newline(out);
                                } else if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                                    out.push(' ');
                                }
                            }
                            last_tm_y = Some(y);
                        }
                    }
                    _ => {}
                }
                args.clear();
            }
            other => args.push(other),
        }
    }
}

fn push_newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn append_decoded_bytes(bytes: &[u8], is_hex: bool, cmap: &HashMap<u32, String>, cmap_has_2byte: bool, out: &mut String) {
    if bytes.is_empty() {
        return;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        if let Ok(s) = String::from_utf16(&units) {
            out.push_str(&s);
            return;
        }
    }
    if !cmap.is_empty() {
        if (is_hex || cmap_has_2byte) && bytes.len().is_multiple_of(2) {
            let mut mapped_all = String::new();
            let mut any_hit = false;
            for pair in bytes.as_chunks::<2>().0 {
                let cid = u16::from_be_bytes([pair[0], pair[1]]) as u32;
                if let Some(s) = cmap.get(&cid) {
                    mapped_all.push_str(s);
                    any_hit = true;
                } else if pair[0] == 0 && (0x20..=0x7e).contains(&pair[1]) {
                    mapped_all.push(pair[1] as char);
                }
            }
            if any_hit {
                out.push_str(&mapped_all);
                return;
            }
        }
        let mut mapped_1b = String::new();
        let mut hits_1b = 0usize;
        for &b in bytes {
            if let Some(s) = cmap.get(&(b as u32)) {
                mapped_1b.push_str(s);
                hits_1b += 1;
            } else if (0x20..=0x7e).contains(&b) {
                mapped_1b.push(b as char);
            }
        }
        if hits_1b > 0 {
            out.push_str(&mapped_1b);
            return;
        }
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        for ch in utf8.chars() {
            if ch == '\n' || ch == '\t' || !ch.is_control() {
                out.push(ch);
            }
        }
    } else {
        for &b in bytes {
            if b == b'\n' || b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0xa0 {
                out.push(b as char);
            }
        }
    }
}

fn tokenize_bt_blocks(stream: &[u8]) -> Vec<PdfAtom> {
    let mut atoms = Vec::new();
    let mut i = 0usize;
    let mut in_bt = false;
    while i < stream.len() {
        let b = stream[i];
        if b.is_ascii_whitespace() || b == 0 {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < stream.len() && stream[i] != b'\n' && stream[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if !in_bt {
            if is_token_at(stream, i, b"BT") {
                in_bt = true;
                atoms.push(PdfAtom::Op("BT".into()));
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'(' => {
                let (lit, next) = read_literal_string(stream, i);
                atoms.push(PdfAtom::Bytes(lit, false));
                i = next;
            }
            b'<' if stream.get(i + 1) == Some(&b'<') => {
                i = skip_dict(stream, i);
            }
            b'<' => {
                let (hex_b, next) = read_hex_string(stream, i);
                atoms.push(PdfAtom::Bytes(hex_b, true));
                i = next;
            }
            b'[' => {
                let (arr, next) = read_array(stream, i);
                atoms.push(PdfAtom::Array(arr));
                i = next;
            }
            b'/' => {
                i += 1;
                while i < stream.len() && !is_pdf_delim(stream[i]) {
                    i += 1;
                }
            }
            _ => {
                let start = i;
                while i < stream.len() && !is_pdf_delim(stream[i]) {
                    i += 1;
                }
                let tok = &stream[start..i];
                if tok == b"ET" {
                    in_bt = false;
                    atoms.push(PdfAtom::Op("ET".into()));
                } else if let Ok(s) = std::str::from_utf8(tok) {
                    if let Ok(num) = s.parse::<f64>() {
                        atoms.push(PdfAtom::Number(num));
                    } else {
                        atoms.push(PdfAtom::Op(s.to_string()));
                    }
                }
            }
        }
    }
    atoms
}

fn is_pdf_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0 || matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_token_at(stream: &[u8], idx: usize, kw: &[u8]) -> bool {
    stream[idx..].starts_with(kw) && (idx == 0 || is_pdf_delim(stream[idx - 1])) && stream.get(idx + kw.len()).is_none_or(|&b| is_pdf_delim(b))
}

fn skip_dict(stream: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i + 1 < stream.len() {
        if stream[i] == b'<' && stream[i + 1] == b'<' {
            depth += 1;
            i += 2;
        } else if stream[i] == b'>' && stream[i + 1] == b'>' {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                break;
            }
        } else {
            i += 1;
        }
    }
    i
}

fn read_literal_string(stream: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start + 1;
    let mut depth = 1usize;
    let mut out = Vec::new();
    while i < stream.len() && depth > 0 {
        let b = stream[i];
        if b == b'\\' && i + 1 < stream.len() {
            i += 1;
            let esc = stream[i];
            match esc {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'b' | b'f' => i += 1,
                b'\r' => {
                    i += 1;
                    if stream.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                b'\n' => i += 1,
                b'0'..=b'7' => {
                    let mut oct = (esc - b'0') as u16;
                    i += 1;
                    for _ in 0..2 {
                        if let Some(&d @ b'0'..=b'7') = stream.get(i) {
                            oct = oct * 8 + (d - b'0') as u16;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    out.push((oct & 0xFF) as u8);
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
            continue;
        }
        if b == b'(' {
            depth += 1;
            out.push(b);
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                i += 1;
                break;
            }
            out.push(b);
        } else {
            out.push(b);
        }
        i += 1;
    }
    (out, i)
}

fn read_hex_string(stream: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start + 1;
    let mut nibbles = Vec::new();
    while i < stream.len() {
        let b = stream[i];
        i += 1;
        if b == b'>' {
            break;
        }
        if let Some(n) = (b as char).to_digit(16) {
            nibbles.push(n as u8);
        }
    }
    if nibbles.len() % 2 == 1 {
        nibbles.push(0);
    }
    let bytes = nibbles.as_chunks::<2>().0.iter().map(|c| (c[0] << 4) | c[1]).collect();
    (bytes, i)
}

fn read_array(stream: &[u8], start: usize) -> (Vec<PdfAtom>, usize) {
    let mut i = start + 1;
    let mut items = Vec::new();
    while i < stream.len() {
        let b = stream[i];
        if b.is_ascii_whitespace() || b == 0 {
            i += 1;
            continue;
        }
        if b == b']' {
            i += 1;
            break;
        }
        match b {
            b'(' => {
                let (lit, next) = read_literal_string(stream, i);
                items.push(PdfAtom::Bytes(lit, false));
                i = next;
            }
            b'<' if stream.get(i + 1) != Some(&b'<') => {
                let (hex_b, next) = read_hex_string(stream, i);
                items.push(PdfAtom::Bytes(hex_b, true));
                i = next;
            }
            b'[' => {
                let (nested, next) = read_array(stream, i);
                items.extend(nested);
                i = next;
            }
            _ => {
                let s_idx = i;
                while i < stream.len() && !is_pdf_delim(stream[i]) {
                    i += 1;
                }
                if i == s_idx {
                    i += 1;
                } else if let Ok(s) = std::str::from_utf8(&stream[s_idx..i]) {
                    if let Ok(num) = s.parse::<f64>() {
                        items.push(PdfAtom::Number(num));
                    }
                }
            }
        }
    }
    (items, i)
}

fn normalize_extracted_lines(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn extracts_tounicode_cmap_hex_strings_and_tj_kerning_arrays() {
        let cmap_stream = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
2 beginbfchar
<0001> <0049>
<0002> <006E>
endbfchar
1 beginbfrange
<0010> <0014> <0030>
endbfrange
endcmap";
        let content_stream = b"BT
/F1 12 Tf
100 700 Td
[<00010002> -15 (voice) -240 (#) <001400100012>] TJ
0 -18 Td
(Total:\\040\\04412,450.00) Tj
ET";
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(content_stream).unwrap();
        let compressed = z.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n1 0 obj\n<< /Length 100 >>\nstream\n");
        pdf.extend_from_slice(cmap_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n2 0 obj\n<< /Filter /FlateDecode >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

        let extracted = extract_pdf_text(&pdf).expect("extract pdf");
        assert!(extracted.contains("Invoice #402"), "expected ToUnicode + TJ word spacing in {extracted:?}");
        assert!(extracted.contains("Total: $12,450.00"), "expected octal escapes + second line in {extracted:?}");
    }
}
