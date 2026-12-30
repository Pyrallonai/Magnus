//! Artifacts: files Magnus makes and keeps for a person
//! (decisions/2026-12-05-artifacts.md). Each is the file it was asked for,
//! which Magnus writes itself from content in that file's own structure and
//! keeps as it, version by version
//! (decisions/2026-12-06-magnus-writes-its-files.md): a Word document,
//! spreadsheet, presentation, PDF, web page, drawing, CSV table or Markdown
//! file; an image the person adds is kept too. Every
//! change is a version, made on a base version: one on an older base merges
//! with what landed since by paragraph (`shared::coedit::merge`), and one
//! that conflicts lands nowhere and says where.

mod drawn;
pub(crate) mod exports;
pub(crate) mod ooxml;
mod page;
pub(crate) mod pdf;
mod pictures;
mod readback;
mod redo;
mod routes;
mod store;
#[cfg(test)]
mod tests;
mod tool;
pub mod verify;

pub use routes::router;
pub use store::{Write, Wrote};
pub use tool::{specs, ACTIONS, CREATE, EXPORT, LIST, READ, UPDATE, VIEW};

use crate::tools::Label;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The most a Markdown file may hold: about 120 pages of prose.
pub const MAX_ARTIFACT_BYTES: usize = 512 * 1024;
/// The most any other artifact's file may hold.
pub const MAX_ARTIFACT_FILE_BYTES: usize = 20 * 1024 * 1024;
/// The most a title may hold.
pub const MAX_TITLE_CHARS: usize = 200;

/// What an artifact is. A document today; slides, designs and apps follow.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Doc,
}

/// The file an artifact is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// A Word document.
    Docx,
    /// An Excel spreadsheet.
    Xlsx,
    /// A PowerPoint presentation.
    Pptx,
    /// A PDF.
    Pdf,
    /// A web page.
    Html,
    /// A drawing.
    Svg,
    /// A PNG image.
    Png,
    /// A JPEG image.
    Jpg,
    /// A table as comma-separated values.
    Csv,
    /// A Markdown file.
    Md,
}

impl Format {
    /// Every format, as the tool and the routes name them.
    pub const ALL: [Format; 10] = [Format::Docx, Format::Xlsx, Format::Pptx, Format::Pdf, Format::Html, Format::Svg, Format::Png, Format::Jpg, Format::Csv, Format::Md];

    /// Its file name's extension.
    pub fn ext(self) -> &'static str {
        match self {
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
            Format::Pptx => "pptx",
            Format::Pdf => "pdf",
            Format::Html => "html",
            Format::Svg => "svg",
            Format::Png => "png",
            Format::Jpg => "jpg",
            Format::Csv => "csv",
            Format::Md => "md",
        }
    }

    /// The format a file name's extension names, in any case.
    pub fn of_ext(ext: &str) -> Option<Format> {
        let ext = ext.to_ascii_lowercase();
        let ext = match ext.as_str() {
            "htm" => "html",
            "jpeg" => "jpg",
            "markdown" => "md",
            e => e,
        };
        Format::ALL.into_iter().find(|f| f.ext() == ext)
    }

    /// The format of a file by its name's extension.
    pub fn of_path(path: &str) -> Option<Format> {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.rsplit_once('.').and_then(|(_, ext)| Format::of_ext(ext))
    }

    /// Whether it is Word, Excel or PowerPoint, which the app edits.
    pub fn is_office(self) -> bool {
        matches!(self, Format::Docx | Format::Xlsx | Format::Pptx)
    }

    /// Whether its file is text: a web page, drawing, table or Markdown.
    pub fn is_text(self) -> bool {
        matches!(self, Format::Html | Format::Svg | Format::Csv | Format::Md)
    }

    /// Its media type.
    pub fn media_type(self) -> &'static str {
        match self {
            Format::Docx => ooxml::DOCX_TYPE,
            Format::Xlsx => ooxml::XLSX_TYPE,
            Format::Pptx => ooxml::PPTX_TYPE,
            Format::Pdf => "application/pdf",
            Format::Html => "text/html; charset=utf-8",
            Format::Svg => "image/svg+xml",
            Format::Png => "image/png",
            Format::Jpg => "image/jpeg",
            Format::Csv => "text/csv; charset=utf-8",
            Format::Md => "text/markdown; charset=utf-8",
        }
    }

    /// What it is called, for the person and the model.
    pub fn name(self) -> &'static str {
        match self {
            Format::Docx => "Word document",
            Format::Xlsx => "spreadsheet",
            Format::Pptx => "presentation",
            Format::Pdf => "PDF",
            Format::Html => "web page",
            Format::Svg => "drawing",
            Format::Png | Format::Jpg => "image",
            Format::Csv => "CSV table",
            Format::Md => "Markdown file",
        }
    }
}

/// What a version holds: the file itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// Any other file and its bytes.
    File(Format, Vec<u8>),
    /// A Markdown file's text.
    Md(String),
}

impl Body {
    pub fn format(&self) -> Format {
        match self {
            Body::File(f, _) => *f,
            Body::Md(_) => Format::Md,
        }
    }

    /// The file's bytes.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Body::File(_, b) => b,
            Body::Md(t) => t.as_bytes(),
        }
    }

    /// The artifact a file is, by its format.
    pub fn of_file(format: Format, bytes: Vec<u8>) -> Body {
        match format {
            Format::Md => Body::Md(String::from_utf8_lossy(&bytes).into_owned()),
            f => Body::File(f, bytes),
        }
    }

    /// The parts of a file Magnus writes: a Word document's, spreadsheet's,
    /// presentation's, or a PDF's that Magnus made.
    pub fn parts(&self) -> Option<ooxml::Parts> {
        match self {
            Body::File(f, b) => ooxml::Parts::read(*f, b),
            _ => None,
        }
    }

    /// Its words, to search and quote: a text file's text, a written file's
    /// parts as text with its headings and tables marked; nothing for an image.
    pub fn markup(&self) -> String {
        match self {
            Body::Md(t) => t.clone(),
            Body::File(f, b) if f.is_text() => String::from_utf8_lossy(b).into_owned(),
            Body::File(..) => self.parts().map(|p| p.markup()).unwrap_or_default(),
        }
    }

    /// Why these bytes are not the file their format says, if they are not.
    pub fn not_its_file(&self) -> Option<String> {
        let Body::File(f, b) = self else { return None };
        let fine = match f {
            Format::Docx | Format::Xlsx | Format::Pptx => self.parts().is_some(),
            Format::Pdf => b.starts_with(b"%PDF-"),
            Format::Png => b.starts_with(b"\x89PNG\r\n\x1a\n"),
            Format::Jpg => b.starts_with(&[0xFF, 0xD8, 0xFF]),
            Format::Svg => std::str::from_utf8(b).is_ok_and(|t| t.contains("<svg")),
            Format::Html | Format::Csv | Format::Md => std::str::from_utf8(b).is_ok(),
        };
        (!fine).then(|| format!("that is not a {} file", f.ext()))
    }

    /// The Office file written from its parts, as the app's edits are.
    pub fn of_parts(title: &str, parts: &ooxml::Parts) -> Body {
        Body::File(parts.format(), parts.file(title))
    }

    /// The version a change carries: its file, or, from before documents
    /// were their files, the Markdown they were, as the Word document their
    /// download made of it.
    fn of_change(format: Option<Format>, file: &str, text: &str, title: &str) -> Body {
        match format {
            Some(Format::Md) => Body::Md(text.to_string()),
            Some(f) => Body::File(f, base64::engine::general_purpose::STANDARD.decode(file).unwrap_or_default()),
            None => Body::word_from_markup(title, text),
        }
    }

    /// A Word document built from the markup Magnus writes.
    pub(crate) fn word_from_markup(title: &str, markup: &str) -> Body {
        Body::File(Format::Docx, ooxml::docx(title, &ooxml::markup::word_of(markup)))
    }

    /// How a change stores it: (format, file, text).
    pub(super) fn stored(&self) -> (Option<Format>, String, String) {
        match self {
            Body::File(f, b) => (Some(*f), base64::engine::general_purpose::STANDARD.encode(b), String::new()),
            Body::Md(t) => (Some(Format::Md), String::new(), t.clone()),
        }
    }

    /// The version stored in a change's content (`Log::contents`).
    pub(crate) fn from_content(v: &serde_json::Value, title: &str) -> Option<Body> {
        let format: Option<Format> = serde_json::from_value(v["format"].clone()).ok();
        let (file, text) = (v["file"].as_str(), v["text"].as_str());
        let has_payload = match format {
            Some(Format::Md) | None => text.is_some(),
            Some(f) if f.is_text() => file.is_some() || text.is_some(),
            Some(_) => file.is_some_and(|s| !s.is_empty()),
        };
        has_payload.then(|| Body::of_change(format, file.unwrap_or_default(), text.unwrap_or_default(), v["title"].as_str().unwrap_or(title)))
    }
}

/// What happened to an artifact. The title and text are content
/// (`events_content`), the person's own, and go when they are erased.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    Made {
        id: String,
        person: String,
        /// Stored as `type`: an event's `kind` is the log's own.
        #[serde(default, rename = "type")]
        kind: Kind,
        #[serde(default)]
        title: String,
        /// Before documents were their files: the Markdown it was. Now a
        /// Markdown file's text.
        #[serde(default)]
        text: String,
        /// The file it is; none from before documents were their files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<Format>,
        /// A Word document's file, base64.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<String>,
        /// What the writer had read: a run's taint, or clean for the person.
        #[serde(default)]
        label: Label,
        /// Where private data in it came from (a run's `private_from`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification: Option<verify::ArtifactVerification>,
        at: DateTime<Utc>,
    },
    /// Version `version`, made on `base`. A title is set only when it changed.
    Edited {
        id: String,
        person: String,
        version: u32,
        base: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<Format>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<String>,
        #[serde(default)]
        label: Label,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification: Option<verify::ArtifactVerification>,
        at: DateTime<Utc>,
    },
    Deleted {
        id: String,
        person: String,
        at: DateTime<Utc>,
    },
    /// It went with a shared chat: the members of `workspace` open it and
    /// edit it as co-editors. `person` is its owner, who shared it.
    Shared {
        id: String,
        workspace: String,
        person: String,
        at: DateTime<Utc>,
    },
    /// The provider was read back after an action that delivered it and
    /// holds it under `provider_readback_id` (`readback`).
    ProviderConfirmed {
        id: String,
        person: String,
        provider_readback_id: String,
        at: DateTime<Utc>,
    },
}

/// One version: where its event is, so its text can be read back, and who made it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Mark {
    pub number: u32,
    pub base: u32,
    #[serde(skip)]
    pub seq: i64,
    /// Who wrote it: the owner, or a co-editor of a shared one.
    #[serde(skip)]
    pub by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<verify::ArtifactVerification>,
    pub at: DateTime<Utc>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Artifact {
    pub id: String,
    #[serde(skip)]
    pub person: String,
    pub kind: Kind,
    pub title: String,
    pub format: Format,
    /// The head version: the file itself.
    #[serde(skip)]
    pub body: Body,
    /// The head: the last version's number. The first is 1.
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<verify::ArtifactVerification>,
    pub made: DateTime<Utc>,
    pub changed: DateTime<Utc>,
    #[serde(skip)]
    pub versions: Vec<Mark>,
    /// Everything any version's writer had read, joined: an edit never
    /// cleans what an earlier writer brought in.
    #[serde(skip)]
    pub label: Label,
    #[serde(skip)]
    pub sources: BTreeSet<String>,
    /// The shared spaces it went to with a chat: their members co-edit it.
    #[serde(skip)]
    pub shared: BTreeSet<String>,
}

impl Artifact {
    /// Whether anyone but `person` wrote a version of it.
    pub fn written_by_others(&self, person: &str) -> bool {
        self.versions.iter().any(|m| m.by != person)
    }
}

#[derive(Default, Clone, Debug)]
pub struct Ledger {
    by_id: BTreeMap<String, Artifact>,
}

impl Ledger {
    pub fn apply(&mut self, c: &Change, seq: i64) {
        match c {
            Change::Made { id, person, kind, title, text, format, file, run, label, sources, verification, at } => {
                let body = Body::of_change(*format, file, text, title);
                let verif = verification.clone().or_else(|| (!body.bytes().is_empty()).then(|| verify::verify_body(&body)));
                let mark = Mark { number: 1, base: 0, seq, by: person.clone(), run: run.clone(), verification: verif.clone(), at: *at };
                let a = Artifact {
                    id: id.clone(),
                    person: person.clone(),
                    kind: *kind,
                    title: title.clone(),
                    format: body.format(),
                    body,
                    version: 1,
                    verification: verif,
                    made: *at,
                    changed: *at,
                    versions: vec![mark],
                    label: *label,
                    sources: sources.iter().cloned().collect(),
                    shared: BTreeSet::new(),
                };
                self.by_id.insert(id.clone(), a);
            }
            Change::Edited { id, person, version, base, title, text, format, file, run, label, sources, verification, at } => {
                let Some(a) = self.by_id.get_mut(id) else { return };
                a.label = a.label.join(*label);
                a.sources.extend(sources.iter().cloned());
                a.versions.push(Mark { number: *version, base: *base, seq, by: person.clone(), run: run.clone(), verification: verification.clone(), at: *at });
                a.version = *version;
                if verification.is_some() {
                    a.verification = verification.clone();
                }
                a.changed = *at;
                if let Some(t) = title {
                    a.title = t.clone();
                }
                if format.is_some_and(|f| f != Format::Md && !f.is_text()) && file.is_empty() {
                    return;
                }
                let body = Body::of_change(*format, file, text, title.as_deref().unwrap_or(&a.title));
                if a.verification.is_none() && !body.bytes().is_empty() {
                    a.verification = Some(verify::verify_body(&body));
                }
                a.format = body.format();
                a.body = body;
            }
            Change::Deleted { id, .. } => {
                self.by_id.remove(id);
            }
            Change::Shared { id, workspace, .. } => {
                if let Some(a) = self.by_id.get_mut(id) {
                    a.shared.insert(workspace.clone());
                }
            }
            Change::ProviderConfirmed { id, provider_readback_id, .. } => {
                let Some(a) = self.by_id.get_mut(id) else { return };
                let confirm = |v: &mut Option<verify::ArtifactVerification>, body: &Body| {
                    v.get_or_insert_with(|| verify::verify_body(body)).provider_readback_id = Some(provider_readback_id.clone());
                };
                confirm(&mut a.verification, &a.body);
                if let Some(m) = a.versions.last_mut() {
                    confirm(&mut m.verification, &a.body);
                }
            }
        }
    }

    pub fn owner(&self, id: &str) -> Option<&str> {
        self.by_id.get(id).map(|a| a.person.as_str())
    }

    /// The artifacts any of whose versions `runs` wrote: what a chat made.
    pub fn written_in<'a>(&'a self, runs: &'a BTreeSet<String>) -> impl Iterator<Item = &'a Artifact> + 'a {
        self.by_id.values().filter(|a| a.versions.iter().any(|m| m.run.as_ref().is_some_and(|r| runs.contains(r))))
    }

    /// The artifacts a run made or changed, each with the version it left
    /// it at, for the cards its answer shows.
    pub fn cards(&self, run: &str) -> Vec<serde_json::Value> {
        let left = |a: &Artifact| a.versions.iter().rev().find(|m| m.run.as_deref() == Some(run)).map(|m| m.number);
        self.by_id.values().filter_map(|a| left(a).map(|n| serde_json::json!({ "id": a.id, "title": a.title, "version": n }))).collect()
    }

    /// IDs of artifacts created or revised by `run`, for `ResultEnvelope.output_refs`
    /// and branch completion `evidence_refs`.
    pub fn written_by_run(&self, run: &str) -> Vec<String> {
        self.by_id.values().filter(|a| a.versions.iter().any(|m| m.run.as_deref() == Some(run))).map(|a| a.id.clone()).collect()
    }
}

impl crate::state::State {
    /// Artifact `id` as `person` may open it: theirs, or shared into a space
    /// they are a member of. Nobody else's is ever found by them.
    pub fn artifact(&self, person: &str, id: &str) -> Option<&Artifact> {
        self.artifacts.by_id.get(id).filter(|a| self.may_open_artifact(person, a))
    }

    /// The artifacts `person` may open, the last changed first.
    pub fn artifacts_of(&self, person: &str) -> Vec<&Artifact> {
        let mut v: Vec<&Artifact> = self.artifacts.by_id.values().filter(|a| self.may_open_artifact(person, a)).collect();
        v.sort_by(|a, b| b.changed.cmp(&a.changed).then_with(|| a.id.cmp(&b.id)));
        v
    }

    fn may_open_artifact(&self, person: &str, a: &Artifact) -> bool {
        a.person == person || a.shared.iter().any(|w| self.shared.workspace(w).is_some_and(|w| w.members.contains_key(person)))
    }
}

impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.by_id.retain(|_, a| a.person != who.person);
    }
}
