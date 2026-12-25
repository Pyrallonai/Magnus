//! Microsoft 365, brokered: a single MCP server over Outlook mail,
//! People/Contacts, Outlook Calendar, OneDrive and Excel Workbooks via
//! Microsoft Graph (`graph.microsoft.com`), run as the `/init` of one
//! microVM per person. Every tool is classified in `catalog/microsoft.toml`.

mod calendar;
mod onedrive;
mod outlook;
mod outlook_extra;
mod outlook_observe;
mod outlook_profile;
mod workbook;

#[cfg(test)]
mod main_tests;

use magnus_brokered_kit::{serve_with_observer, Tool};

pub(crate) fn tools() -> Vec<Tool> {
    let mut out = Vec::new();
    out.extend(outlook::tools());
    out.extend(outlook_extra::tools());
    out.extend(calendar::tools());
    out.extend(onedrive::tools());
    out.extend(workbook::tools());
    out
}

fn main() {
    serve_with_observer("magnus-microsoft-365", tools(), outlook_observe::observe)
}
