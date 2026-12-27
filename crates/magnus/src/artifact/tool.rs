//! The `artifact` tool's actions (decisions/2026-12-03-one-tool-per-kind-of-work.md):
//! records the loop writes itself, as the rich-answer tools are, since an
//! artifact goes nowhere but to the people its chat was shared with. Magnus
//! writes each file itself (decisions/2026-12-06-magnus-writes-its-files.md):
//! it sends the content in the file's own structure (a document's blocks, a
//! spreadsheet's sheets, a presentation's slides, a page's or drawing's own
//! text) and Magnus's writers make the .docx, .xlsx, .pptx or .pdf from it.
//! `read` gives that structure back and `update` takes it changed. `edit` is
//! `ui_edit`, which changes a named block of an answer by search and replace.
use super::ooxml::Parts;
use super::store::Write;
use super::{Body, Format, Kind, Wrote};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::run::Flow;
use crate::state::Run;
use crate::tools::{obj, Label};
use crate::ui::docs;
use anyhow::Result;
use base64::Engine;
use magnus_adapter_proto::ToolSpec;
use serde_json::{json, Value};

pub const CREATE: &str = "artifact_create";
pub const UPDATE: &str = "artifact_update";
pub const READ: &str = "artifact_read";
pub const LIST: &str = "artifact_list";
pub const EXPORT: &str = "artifact_export";
pub const VIEW: &str = "artifact_view";
/// The actions' tools, `ui_edit` (edit) among them: run records.
pub const ACTIONS: [&str; 7] = [CREATE, UPDATE, docs::EDIT_TOOL, READ, LIST, EXPORT, VIEW];

/// The formats Magnus writes.
const WRITTEN: [Format; 8] = [Format::Docx, Format::Xlsx, Format::Pptx, Format::Pdf, Format::Html, Format::Svg, Format::Csv, Format::Md];

const MADE: &str = "Make an artifact: a file you write, which the person keeps, opens, edits and downloads in the app, version by version. format: docx (Word), xlsx (Excel), pptx (PowerPoint), pdf, html (a web page), svg (a drawing), csv or md. content is the file in its own structure, from which the file is written. docx and pdf: {\"theme\": {...}, \"blocks\": [...]}. theme is the document's design, all optional: \"design\": modern (the default), classic (serif type), minimal or bold (headings on bands); \"accent\" #RRGGBB (default #1F4E79), which colours the headings, title rule, table headers and figures; \"heading_font\", \"body_font\"; \"page\": letter or a4; \"landscape\"; \"header\" (default the title, \"\" for none); \"footer\" words; \"numbers\" (page N of M, default true). Each block {\"type\": \"title\", \"title\", \"subtitle\", \"meta\", \"cover\"} (the document's title; cover: true gives it a page of its own), {\"type\": \"callout\", \"tone\": info, success, warning, danger or note, \"title\", \"runs\"} (a coloured box), {\"type\": \"stats\", \"stats\": [{\"value\", \"label\"}]} (1-4 big figures in cards), {\"type\": \"toc\"} (the contents, from the headings), {\"type\": \"page_break\"}, {\"type\": \"heading\", \"level\": 1-6, \"runs\", \"align\"}, {\"type\": \"para\", \"runs\", \"align\", \"fill\"}, {\"type\": \"item\", \"ordered\", \"level\": 0-8, \"runs\"}, {\"type\": \"quote\", \"runs\"}, {\"type\": \"code\", \"lines\"}, {\"type\": \"table\", \"rows\": [[runs per cell]], \"header\", \"style\": striped (the default), grid or plain}, {\"type\": \"image\", \"src\", \"width\", \"align\", \"caption\"} or {\"type\": \"rule\"}; a run is {\"text\", \"bold\", \"italic\", \"underline\", \"strike\", \"code\", \"link\", \"color\", \"highlight\", \"size\", \"font\"}. Colours are #RRGGBB: a run's color and highlight, a paragraph's fill (a shaded box), a table's header row (default the accent). Figures in table cells are set right. size is in points, font a typeface name, align left, center, right or justify. An image's src is the id image_generate gave (it is waited for), or media:N for the Nth picture already in the document; width is in inches, up to 6.5. xlsx: {\"accent\": #RRGGBB, \"sheets\": [{\"name\", \"rows\": [[cells]], \"columns\", \"styles\", \"table\", \"freeze\", \"merge\"}]}. A cell is a string, number, true/false, null, or {\"v\", plus a look}; a value starting with = is an Excel formula, worked out by Excel's own rules (SUM, SUMIF(S), COUNTIF(S), AVERAGE, IF, IFERROR, VLOOKUP, XLOOKUP, INDEX, MATCH, ROUND, TEXT, DATE, DAYS, PMT and the rest, across sheets as Sheet!A1), and the file keeps the formula with its result, so the person edits the formula. A look is {\"look\": title, subtitle, header, total, note, input, good, bad or neutral, \"bold\", \"italic\", \"underline\", \"strike\", \"color\", \"fill\", \"size\", \"font\", \"align\": left, center or right, \"valign\": top, middle or bottom, \"wrap\", \"format\", \"border\"}; a named look sets several (header: bold white on the accent; total: bold with a line above and a double line below; input: blue on pale yellow), and the fields beside it change it. format is general, number, integer, currency, currency0, accounting, percent, percent1, percent2, date, short_date, datetime, time, text, or an Excel number format code; a date is a number of days, as Excel holds it (=DATE(2026,12,31) is one). border is all, outline, top, bottom, left, right, total or none, or {\"top\", \"bottom\", \"left\", \"right\": thin, medium, thick, double, dotted or dashed, \"color\"}. columns lists each column's width in characters, or {\"width\", plus a look for every cell in it}. styles is [{\"range\": \"A1:D1\", \"C:C\" or \"5:5\", plus a look}], laid in order over the columns' looks, a cell's own look last; with border outline, the line is drawn around the range. table is a range drawn as a table: its first row a header, its rows banded, a last row starting Total a total row. freeze is the first cell not frozen (\"A2\" keeps row 1 in view); merge lists ranges each made one cell, holding its first cell's value. accent is the workbook's colour (#1F4E79 left out). A sheet given no looks, styles, table or columns is laid out as a table: a line on its own above the first row of headings is its title, the next its subtitle, money columns (cost, price, total, amount and the like) show as currency, the header row is frozen and every column is fitted to its words. pptx: {\"theme\": {\"background\", \"text\", \"accent\", \"heading_font\", \"body_font\"}, \"size\": {\"width\", \"height\"} in inches (left out, 13.333 by 7.5), \"slides\": [...]}; a slide is {\"layout\", \"title\", \"subtitle\", \"body\", \"right\", \"picture\", \"table\", \"chart\", \"stats\", \"shapes\", \"background\", \"notes\"}. layout is title, section, bullets, two_column, picture (a picture beside the words), cover (a full-slide picture under the title), quote, table, chart, stats (2-4 big numbers), or blank (only shapes). body and right are paragraphs {\"runs\", \"bullet\", \"level\": 0-4, \"align\"} with the same runs; picture is an image src as for docx; table is rows of cell strings, the first row the header; chart is {\"kind\": \"bar\" or \"line\", \"title\", \"labels\", \"series\": [{\"name\", \"values\"}]}; stats is [{\"value\", \"label\"}]; a shape is {\"kind\": text, rect, rounded, ellipse, arrow, picture, table or chart, \"x\", \"y\", \"w\", \"h\" in percent of the slide, \"fill\", \"line\", \"body\", \"anchor\": top, middle or bottom, \"src\", \"rows\" (a table's), \"chart\" (as a slide's)}; background is the slide's #RRGGBB; notes are the speaker notes. html, svg, csv and md: the file's text as a string.";
const UPDATED: &str = "Change an artifact: content is all of it, in the structure artifact_read gives and artifact_create takes, made on version (the one you read). Changes the person made since are merged into a document, spreadsheet, presentation or PDF; a page, drawing or table is replaced whole.";
const EDITED: &str = "Change a named magnus-ui or magnus-html block of an answer by search and replace: find must appear exactly once in it.";
const READS: &str = "An artifact's content in its own structure, as artifact_update takes it, with its version.";
const LISTS: &str = "The person's artifacts and those shared with them, the last changed first.";
const EXPORTS: &str = "Put a copy of an artifact's file in the person's files; as pdf, a presentation or document as a PDF Magnus draws, a presentation a page per slide.";
const VIEWS: &str = "See a presentation as it looks: its slides drawn as the app and PowerPoint show them, up to 6 at a time, starting at slide from (1 on).";

pub fn specs() -> Vec<ToolSpec> {
    let s = json!({ "type": "string" });
    let formats: Vec<&str> = WRITTEN.iter().map(|f| f.ext()).collect();
    let content = json!({ "type": ["object", "string"] });
    let spec = |name: &str, description: &str, props: Value, required: &[&str]| ToolSpec { name: name.into(), description: description.into(), input_schema: obj(props, required) };
    vec![
        spec(CREATE, MADE, json!({ "title": s, "format": { "type": "string", "enum": formats }, "content": content }), &["title", "format", "content"]),
        spec(UPDATE, UPDATED, json!({ "id": s, "version": { "type": "integer" }, "content": content }), &["id", "version", "content"]),
        spec(docs::EDIT_TOOL, EDITED, json!({ "id": s, "find": s, "replace": s }), &["id", "find", "replace"]),
        spec(READ, READS, json!({ "id": s }), &["id"]),
        spec(LIST, LISTS, json!({}), &[]),
        spec(EXPORT, EXPORTS, json!({ "id": s, "as": { "type": "string", "enum": ["pdf"] } }), &["id"]),
        spec(VIEW, VIEWS, json!({ "id": s, "from": { "type": "integer" } }), &["id"]),
    ]
}

/// The file Magnus's content makes, written by Magnus: Err says what is
/// wrong with the content.
pub(super) fn written(format: Format, title: &str, content: &Value) -> Result<Body, String> {
    if !WRITTEN.contains(&format) {
        return Err(format!("Magnus does not write a {} file", format.ext()));
    }
    if format.is_text() {
        let text = content.as_str().ok_or_else(|| format!("a {}'s content is its text, a string", format.name()))?;
        return Ok(Body::of_file(format, text.as_bytes().to_vec()));
    }
    let parts = Parts::of_content(format, content)?;
    Ok(Body::of_parts(title, &parts))
}

/// An artifact's content as Magnus reads and writes it: a written file's
/// parts, or a text file's text.
fn content_of(body: &Body) -> Option<Value> {
    match parts_of(body) {
        Some(v) => Some(super::pictures::named(v)),
        None => body.format().is_text().then(|| Value::String(body.markup())),
    }
}

/// A written file's parts as they are kept, its pictures' bytes in them.
fn parts_of(body: &Body) -> Option<Value> {
    body.parts().and_then(|p| serde_json::to_value(p).ok()).and_then(|v| v.as_object().and_then(|o| o.values().next().cloned()))
}

/// What a call came to: its text, whether it failed, and what the app draws.
type Said = (String, bool, Option<Value>);

fn refused(why: impl std::fmt::Display) -> Said {
    (format!("Nothing was changed: {why}."), true, None)
}

/// A write's outcome, as the model and the app are told it, with optional runtime verification facts.
fn said_verified(w: Wrote, verification: Option<super::verify::ArtifactVerification>) -> Said {
    match w {
        Wrote::Version { id, version, merged } => {
            let how = if merged { ", merged with changes made since" } else { "" };
            let note = verification.as_ref().filter(|v| !v.ok).map_or_else(String::new, |v| v.summary_note());
            let mut data = json!({ "artifact": id, "version": version });
            if let Some(v) = verification {
                data["verification"] = json!(v);
            }
            (format!("{id} is at version {version}{how}.{note}"), false, Some(data))
        }
        Wrote::Conflicts { head, conflicts } => refused(format!("{} parts were changed since, and it is at version {head} now: read it again", conflicts.len())),
        Wrote::Refused(why) => refused(why),
        Wrote::Missing => refused("there is no such artifact"),
    }
}

/// What a run is shown of an artifact carries: what its writers had read,
/// and someone else's words when anyone else wrote part of it, as a
/// co-edited file's read does.
fn seen(a: &super::Artifact, person: &str) -> Label {
    let others = Label { untrusted: a.written_by_others(person), private: false };
    a.label.join(others)
}

fn s_id(input: &Value) -> &str {
    input["id"].as_str().unwrap_or_default()
}

/// The file name an artifact exports as.
pub(super) fn file_name(title: &str, ext: &str) -> String {
    let slug: String = title.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let slug = slug.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    format!("{}.{ext}", if slug.is_empty() { "artifact" } else { &slug })
}

impl Kernel {
    /// The loop's handling of the artifact actions, if `name` is one.
    pub(crate) async fn artifact_record(&self, run: &Run, call_id: &str, name: &str, input: &Value) -> Option<Result<Flow>> {
        let s = |k: &str| input[k].as_str().unwrap_or_default();
        let done = match name {
            CREATE => self.create_called(run, input).await,
            UPDATE => self.update_called(run, input).await,
            docs::EDIT_TOOL => Ok(self.block_edit(&run.person, s("id"), s("find"), s("replace"))),
            READ => Ok(self.read_called(&run.person, s("id"))),
            LIST => Ok(self.list_called(&run.person)),
            EXPORT => self.export_called(run, s("id"), s("as")).await,
            VIEW => self.view_called(run, s("id"), input["from"].as_u64().map_or(1, |n| usize::try_from(n).unwrap_or(1))).await,
            _ => return None,
        };
        // What the model is shown of an artifact carries what its writers
        // had read: a read of one a tainted run wrote taints this run too.
        let taint = match name {
            READ | VIEW => self.read(|s| s.artifact(&run.person, s_id(input)).map(|a| (seen(a, &run.person), a.sources.iter().cloned().collect())).unwrap_or_default()),
            LIST => self.read(|s| {
                let all = s.artifacts_of(&run.person);
                (all.iter().fold(Label::PRINCIPAL, |l, a| l.join(seen(a, &run.person))), all.iter().flat_map(|a| a.sources.iter().cloned()).collect())
            }),
            _ => (Label::PRINCIPAL, vec![]),
        };
        Some(match done {
            Ok((text, is_error, data)) => self.result_labelled(&run.id, call_id, text, is_error, data, taint).await.map(|()| Flow::Continue),
            Err(e) => Err(e),
        })
    }

    async fn create_called(&self, run: &Run, input: &Value) -> Result<Said> {
        let title = input["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("Untitled");
        let Some(format) = input["format"].as_str().and_then(Format::of_ext) else {
            return Ok(refused(format!("format is one of {}", WRITTEN.iter().map(|f| f.ext()).collect::<Vec<_>>().join(", "))));
        };
        let content = match self.with_pictures(&run.person, input["content"].clone(), None).await {
            Ok(c) => c,
            Err(why) => return Ok(refused(why)),
        };
        Ok(match written(format, title, &content) {
            Ok(body) => {
                let verification = super::verify::verify_body(&body);
                said_verified(self.artifact_make(Write { person: &run.person, run: Some(run), title: Some(title), body }, Kind::Doc).await?, Some(verification))
            }
            Err(why) => refused(why),
        })
    }

    async fn update_called(&self, run: &Run, input: &Value) -> Result<Said> {
        let id = s_id(input);
        let Some((head, title, format, body)) = self.read(|s| s.artifact(&run.person, id).map(|a| (a.version, a.title.clone(), a.format, a.body.clone()))) else {
            return Ok((format!("There is no artifact {id}."), true, None));
        };
        let base = input["version"].as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(head);
        // The pictures `media:N` names are the document's own.
        let before = parts_of(&body);
        let content = match self.with_pictures(&run.person, input["content"].clone(), before.as_ref()).await {
            Ok(c) => c,
            Err(why) => return Ok(refused(why)),
        };
        Ok(match written(format, &title, &content) {
            Ok(body) => {
                let verification = super::verify::verify_body(&body);
                said_verified(self.artifact_edit(id, base, Write { person: &run.person, run: Some(run), title: None, body }).await?, Some(verification))
            }
            Err(why) => refused(why),
        })
    }

    /// A named block of an answer, changed: what it makes must still draw,
    /// and clients get the result on the stream (`ui::docs::documents`).
    fn block_edit(&self, person: &str, id: &str, find: &str, replace: &str) -> Said {
        let Some(text) = self.read(|s| docs::documents(s, person).remove(id)) else { return refused(format!("there is no artifact or block {id:?}")) };
        let html = text.trim_start().starts_with('<');
        let new = docs::edited(&text, find, replace).and_then(|new| {
            let fence = docs::Fence { html, id: Some(id.to_string()), body: new.clone(), range: 0..0 };
            docs::problem(&fence, person, &[]).map_or(Ok(new), Err)
        });
        match new {
            Ok(new) => (format!("Edited {id}."), false, Some(json!({ "id": id, "text": new, "patch": { "find": find, "replace": replace } }))),
            Err(why) => refused(why),
        }
    }

    fn read_called(&self, person: &str, id: &str) -> Said {
        let Some((title, version, body)) = self.read(|s| s.artifact(person, id).map(|a| (a.title.clone(), a.version, a.body.clone()))) else {
            return (format!("There is no artifact {id}."), true, None);
        };
        let head = format!("{title} ({id}), a {} ({}), version {version}", body.format().name(), body.format().ext());
        match content_of(&body) {
            Some(c) => (format!("{head}. Its content:\n{c}"), false, None),
            None => (format!("{head}: a file the person added, kept as it is."), false, None),
        }
    }

    fn list_called(&self, person: &str) -> Said {
        let lines: Vec<String> =
            self.read(|s| s.artifacts_of(person).iter().map(|a| format!("{} · {} · {} file · version {}", a.id, a.title, a.format.ext(), a.version)).collect());
        (if lines.is_empty() { "The person has no artifacts.".into() } else { lines.join("\n") }, false, None)
    }

    async fn export_called(&self, run: &Run, id: &str, made_as: &str) -> Result<Said> {
        let Some((title, body)) = self.read(|s| s.artifact(&run.person, id).map(|a| (a.title.clone(), a.body.clone()))) else {
            return Ok((format!("There is no artifact {id}."), true, None));
        };
        let format = body.format();
        let (bytes, ext, media_type) = if made_as.is_empty() || made_as == format.ext() {
            (body.bytes().to_vec(), format.ext(), format.media_type())
        } else {
            match self.artifact_as(&run.person, &title, &body, made_as).await {
                Ok(Some((bytes, media_type))) => (bytes, made_as, media_type),
                Ok(None) => return Ok(refused(format!("a {} is not made into a .{made_as} file", format.name()))),
                Err(e) => return Ok((format!("It could not be drawn: {e:#}"), true, None)),
            }
        };
        let (out, name, size) = (new_id("out"), file_name(&title, ext), bytes.len());
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let output = crate::events::OutputPayload { id: out.clone(), run: run.id.clone(), name: name.clone(), media_type: media_type.into(), data_b64 };
        self.emit("kernel", Ev::Output(output)).await?;
        Ok((format!("Delivered {name} ({size} bytes) to the person."), false, Some(json!({ "output_id": out }))))
    }

    /// A presentation's slides drawn by Magnus, as a picture the model sees.
    async fn view_called(&self, run: &Run, id: &str, from: usize) -> Result<Said> {
        let Some((title, body)) = self.read(|s| s.artifact(&run.person, id).map(|a| (a.title.clone(), a.body.clone()))) else {
            return Ok((format!("There is no artifact {id}."), true, None));
        };
        let Some(Parts::Slides(deck)) = body.parts() else {
            return Ok((format!("{title} is a {}; only a presentation is drawn here, and artifact_read gives any artifact's content.", body.format().name()), true, None));
        };
        let (some, first, last) = super::drawn::seen(&deck, from);
        if some.slides.is_empty() {
            return Ok((format!("{title} has no slides."), true, None));
        }
        let page = super::drawn::html(&some, &title, some.slides.len() > 1);
        let how = json!({ "full_page": true, "width": super::drawn::PHOTO_WIDTH_PX });
        Ok(match self.render_page_as(&run.id, &run.person, &page, false, how).await {
            Ok(v) => match v["image_b64"].as_str() {
                Some(image) => {
                    let which = if first == last { format!("Slide {first}") } else { format!("Slides {first} to {last}") };
                    (format!("{which} of {} of {title}, as they look, attached.", deck.slides.len()), false, Some(json!({ "image_b64": image })))
                }
                None => (String::from("It could not be drawn: the browser returned no picture."), true, None),
            },
            Err(e) => (format!("It could not be drawn: {e:#}"), true, None),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_export_is_named_from_its_title() {
        assert_eq!(super::file_name("Q3 review: Northwind!", "pdf"), "q3-review-northwind.pdf");
        assert_eq!(super::file_name("???", "md"), "artifact.md");
    }
}
