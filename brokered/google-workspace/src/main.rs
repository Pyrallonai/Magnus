//! Google Workspace, brokered: a single MCP server over Gmail, People/Contacts,
//! Calendar, Drive, Docs, Sheets, Slides, Tasks, Forms and Chat REST APIs, run
//! as the `/init` of one microVM per person. Every tool is classified in
//! `catalog/google.toml`.

mod calendar;
mod chat;
mod docs_sheets;
mod drive;
mod gmail;
mod gmail_observe;
mod gmail_profile;
mod slides_tasks_forms;

#[cfg(test)]
mod main_tests;

use magnus_brokered_kit::{serve_with_observer, Tool};

pub(crate) fn tools() -> Vec<Tool> {
    let mut out = Vec::new();
    out.extend(gmail::tools());
    out.extend(calendar::tools());
    out.extend(drive::tools());
    out.extend(docs_sheets::tools());
    out.extend(slides_tasks_forms::tools());
    out.extend(chat::tools());
    out
}

fn main() {
    serve_with_observer("magnus-google-workspace", tools(), gmail_observe::observe)
}
