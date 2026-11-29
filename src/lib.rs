//! # omni-dev
//!
//! A command-line tool and MCP server for Jira and Confluence, built on JFM
//! (JIRA-Flavoured Markdown).
//!
//! The crate is primarily a command-line tool; it also exposes the library
//! types that power it for programmatic use. See the [`cli`] module for the
//! command-line surface, and the `mcp` module (gated on the `mcp` feature)
//! for the MCP server implementation.
//!
//! ## Highlights
//!
//! - Read, edit, and create Jira issues and Confluence pages via JFM — see
//!   [`atlassian`].
//! - Convert between JFM and the Atlassian Document Format (ADF), validated
//!   against Atlassian's published ADF schema.
//! - Expose every CLI capability as an MCP server for AI assistants by
//!   enabling the `mcp` feature.
//!
//! ## Library example
//!
//! ```rust
//! use omni_dev::VERSION;
//!
//! println!("omni-dev v{VERSION}");
//! ```

#![warn(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

pub mod atlassian;
pub mod build_info;
pub mod cli;
pub mod data;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod request_log;
pub mod resources;
pub mod utils;

#[cfg(test)]
mod test_support;

pub use crate::cli::Cli;

/// The current version of omni-dev.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
