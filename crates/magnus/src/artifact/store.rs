//! Writing an artifact. A change is made on a base version and lands as the
//! version after the head; one made on an older base merges by paragraph
//! with whatever landed since, as a co-edited text file does: an Office
//! file's paragraphs are its blocks, sheet rows or slides. Changes land one at a time
//! (`WRITES`), so two never land on the same head.
use super::ooxml;
use super::{Body, Change, Kind, MAX_ARTIFACT_BYTES, MAX_ARTIFACT_FILE_BYTES, MAX_TITLE_CHARS};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::shared::coedit::merge::{self, Choices, Conflict, Format, Merged};
use crate::state::Run;
use crate::tools::Label;
use anyhow::{Context, Result};
use chrono::Utc;
use std::collections::BTreeSet;

static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a write came to.
#[derive(Debug, PartialEq)]
pub enum Wrote {
    /// It is this version now; `merged` when it was made on an older one.
    Version { id: String, version: u32, merged: bool },
    /// Made on an older version, and these parts were changed since too.
    Conflicts { head: u32, conflicts: Vec<Conflict> },
    /// It cannot land as it is, and why.
    Refused(String),
    /// The person has no such artifact.
    Missing,
}

/// A write: whose, from which run if Magnus's, and the file it leaves.
pub struct Write<'a> {
    pub person: &'a str,
    pub run: Option<&'a Run>,
    pub title: Option<&'a str>,
    pub body: Body,
}

impl Write<'_> {
    fn actor(&self) -> String {
        match self.run {
            Some(_) => "kernel".into(),
            None => format!("person:{}", self.person),
        }
    }

    fn run_id(&self) -> Option<String> {
        self.run.map(|r| r.id.clone())
    }

    /// What the writer had read: its run's taint and private sources, or
    /// nothing for the person's own words.
    fn taint(&self) -> (Label, Vec<String>) {
        self.run.map_or((Label::PRINCIPAL, vec![]), |r| (Label { untrusted: r.untrusted, private: r.private }, r.private_from.iter().cloned().collect()))
    }
}

/// Why this source or title cannot be kept, if so: too big, or a block that
/// does not draw.
fn refusal(w: &Write<'_>) -> Option<String> {
    let most = if matches!(w.body, Body::Md(_)) { MAX_ARTIFACT_BYTES } else { MAX_ARTIFACT_FILE_BYTES };
    if w.body.bytes().len() > most {
        return Some(format!("a {} artifact holds at most {} KB", w.body.format().ext(), most / 1024));
    }
    if w.title.is_some_and(|t| t.chars().count() > MAX_TITLE_CHARS) {
        return Some(format!("a title is at most {MAX_TITLE_CHARS} characters"));
    }
    match &w.body {
        Body::Md(text) => {
            if crate::ui::docs::fences(text).iter().any(|f| f.html) {
                return Some("an artifact's blocks are magnus-ui; magnus-html stays in answers".into());
            }
            crate::ui::docs::problems(text, w.person, &[])
        }
        Body::File(..) => w.body.not_its_file(),
    }
}

/// A version as lines that merge by paragraph: a Markdown file's text, or
/// an Office file's units (a block, a sheet's row, a slide), one to a
/// paragraph. None for a file that does not merge: a page, drawing, table,
/// image, or a PDF Magnus did not write, is replaced whole.
fn lines(b: &Body) -> Option<String> {
    match b {
        Body::Md(t) => Some(t.clone()),
        Body::File(..) => b.parts().map(|p| p.units().join("\n\n")),
    }
}

/// Merged lines back as the file they are of.
fn from_lines(like: &Body, merged: String, title: &str) -> Option<Body> {
    match like {
        Body::Md(_) => Some(Body::Md(merged)),
        Body::File(f, _) => ooxml::Parts::of_units(*f, merged.lines().filter(|l| !l.trim().is_empty())).map(|p| Body::of_parts(title, &p)),
    }
}

/// Why a run may not write into a shared artifact: it read the person's
/// private data, which would reach everyone the artifact is shared with
/// without the person's say. The person's own edits are theirs to make.
/// What it read of the spaces it is shared into is theirs already.
fn private_into_shared(w: &Write<'_>, shared: &BTreeSet<String>) -> Option<String> {
    let run = w.run.filter(|r| r.private)?;
    let theirs: BTreeSet<String> = shared.iter().map(|ws| crate::shared::project_source(ws)).collect();
    let apps: Vec<&str> = run.private_from.iter().filter(|a| !theirs.contains(*a)).map(String::as_str).collect();
    if !run.private_from.is_empty() && apps.is_empty() {
        return None;
    }
    let named: Vec<&str> = apps.iter().copied().filter(|a| !a.is_empty() && !crate::shared::is_project_source(a)).collect();
    let from = if named.is_empty() { "private data".to_string() } else { format!("private data from {}", named.join(", ")) };
    Some(format!(
        "this artifact is shared, and this run has read the person's {from}, which would reach everyone it is shared with; the person can make this edit in the app themselves"
    ))
}

/// A title from a document's markup: its first heading, else its first line.
pub(crate) fn title_of(text: &str) -> String {
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("```"));
    let first = lines().find(|l| l.starts_with('#')).or_else(|| lines().next()).unwrap_or("Untitled");
    first.trim_start_matches('#').trim().chars().take(MAX_TITLE_CHARS).collect()
}

impl Kernel {
    /// A new artifact, version 1.
    pub(crate) async fn artifact_make(&self, w: Write<'_>, kind: Kind) -> Result<Wrote> {
        if let Some(why) = refusal(&w) {
            return Ok(Wrote::Refused(why));
        }
        let title = w.title.map(str::trim).filter(|t| !t.is_empty()).map_or_else(|| title_of(&w.body.markup()), String::from);
        let id = new_id("art");
        let (label, sources) = w.taint();
        let verification = Some(super::verify::verify_body(&w.body));
        let (format, file, text) = w.body.stored();
        let made = Change::Made { id: id.clone(), person: w.person.into(), kind, title, text, format, file, run: w.run_id(), label, sources, verification, at: Utc::now() };
        let mut evs = vec![Ev::Artifact(made)];
        // One made in a shared chat is that chat's, as everything said there is.
        if let Some(workspace) = w.run.and_then(|r| self.read(|s| s.shared.run_of(&r.task).map(|x| x.workspace.clone()))) {
            evs.push(Ev::Artifact(Change::Shared { id: id.clone(), workspace, person: w.person.into(), at: Utc::now() }));
        }
        let actor = w.actor();
        self.emit_all(evs.into_iter().map(|e| (actor.as_str(), e)).collect()).await?;
        Ok(Wrote::Version { id, version: 1, merged: false })
    }

    /// A new version of `id`, made on `base`.
    pub(crate) async fn artifact_edit(&self, id: &str, base: u32, w: Write<'_>) -> Result<Wrote> {
        let _held = WRITES.lock().await;
        let found = self.read(|s| {
            s.artifact(w.person, id).map(|a| (a.version, a.body.clone(), a.title.clone(), a.versions.iter().find(|m| m.number == base).map(|m| m.seq), a.shared.clone()))
        });
        let Some((head, head_body, head_title, base_seq, shared)) = found else { return Ok(Wrote::Missing) };
        if w.body.format() != head_body.format() {
            return Ok(Wrote::Refused(format!("{id} is a {} file, and stays one", head_body.format().ext())));
        }
        if let Some(why) = refusal(&w).or_else(|| (!shared.is_empty()).then(|| private_into_shared(&w, &shared)).flatten()) {
            return Ok(Wrote::Refused(why));
        }
        let (body, merged) = if base == head {
            (w.body.clone(), false)
        } else {
            let Some(seq) = base_seq.filter(|_| base < head) else { return Ok(Wrote::Refused(format!("{id} has no version {base}; it is at {head}"))) };
            let was = self.artifact_body_at(seq, &head_title).await?.context("an artifact's base version is gone")?;
            let (Some(was), Some(ours), Some(theirs)) = (lines(&was), lines(&w.body), lines(&head_body)) else {
                return Ok(Wrote::Refused(format!(
                    "{id} was changed after version {base} and is at {head} now; a {} is replaced whole, so start from version {head}",
                    head_body.format().name()
                )));
            };
            match merge::merge(Format::Text, was.as_bytes(), ours.as_bytes(), theirs.as_bytes(), &Choices::new()) {
                Merged::Clean(b) => (from_lines(&head_body, String::from_utf8_lossy(&b).into_owned(), &head_title).context("a merged file reads back")?, true),
                Merged::Conflicts(conflicts) => return Ok(Wrote::Conflicts { head, conflicts }),
            }
        };
        // What lands is the merge, which neither side's check saw whole.
        let w = Write { body, ..w };
        if let Some(why) = merged.then(|| refusal(&w)).flatten() {
            return Ok(Wrote::Refused(why));
        }
        let title = w.title.map(str::trim).filter(|t| !t.is_empty() && *t != head_title).map(String::from);
        if w.body == head_body && title.is_none() {
            return Ok(Wrote::Version { id: id.into(), version: head, merged });
        }
        let version = head + 1;
        let (label, sources) = w.taint();
        let verification = Some(super::verify::verify_body(&w.body));
        let (format, file, text) = w.body.stored();
        let edited =
            Change::Edited { id: id.into(), person: w.person.into(), version, base, title, text, format, file, run: w.run_id(), label, sources, verification, at: Utc::now() };
        self.emit(&w.actor(), Ev::Artifact(edited)).await?;
        Ok(Wrote::Version { id: id.into(), version, merged })
    }

    /// The file of the version whose event is at `seq`; `title` names a
    /// Word document made from one from before documents were their files.
    pub(crate) async fn artifact_body_at(&self, seq: i64, title: &str) -> Result<Option<Body>> {
        let bodies = self.log.contents(&[seq]).await?;
        Ok(bodies.get(&seq).and_then(|b| Body::from_content(b, title)))
    }

    /// Deletes `person`'s artifact `id` and every version's title and text:
    /// false when there is none. The removal's record and the deletion are
    /// written together, before any content goes, so a removal cut short
    /// finishes at the next start (`Log::finish_removals`).
    pub(crate) async fn artifact_delete(&self, person: &str, id: &str) -> Result<bool> {
        let _held = WRITES.lock().await;
        // Only its owner deletes it, for everyone it is shared with.
        let Some(seqs) = self.read(|s| s.artifact(person, id).filter(|a| a.person == person).map(|a| a.versions.iter().map(|m| m.seq).collect::<Vec<i64>>())) else {
            return Ok(false);
        };
        let actor = format!("person:{person}");
        let deleted = Change::Deleted { id: id.into(), person: person.into(), at: Utc::now() };
        self.emit_all(vec![(actor.as_str(), Ev::Removed { item: id.into(), seqs: seqs.clone() }), (actor.as_str(), Ev::Artifact(deleted))]).await?;
        self.log.delete_content(&seqs).await?;
        Ok(true)
    }
}
