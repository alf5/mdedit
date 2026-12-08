//! mdedit's model and logic: everything that needs no UI, so all of it can be
//! tested with plain `cargo test`.
//!
//! The app crate (`crates/mdedit`) draws these with GPUI; nothing here knows
//! GPUI exists.

pub mod attach;
pub mod buffer;
pub mod d2;
pub mod detach;
pub mod digital_ids;
pub mod display;
pub mod docx;
pub mod edit;
pub mod export;
pub mod find;
pub mod fold;
pub mod format;
pub mod hex;
pub mod history;
pub mod html_import;
pub mod markdown;
pub mod math;
pub mod mermaid;
pub mod numfmt;
pub mod os;
pub mod pdf;
pub mod plot;
pub mod prefs;
pub mod project;
pub mod scan;
pub mod sheet;
pub mod spell;
pub mod syntax;
pub mod table;
pub mod themes;
pub mod tree_watch;
pub mod watch;
pub mod wiki;
