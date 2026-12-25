//! Static identity, immutable authority boundary, and typed source provenance
//! for model requests (Revision 2 §2, §5).
//!
//! No developer-authored text here prescribes priorities, tone, tool sequences,
//! conclusions, or decision menus.

pub mod render;
pub mod source;

#[cfg(test)]
mod tests;

pub use render::{system_prefix, AUTHORITY_DECLARATION, IDENTITY};
pub use source::{SourceAttribution, TrustLevel};
