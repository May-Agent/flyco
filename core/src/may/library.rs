//! Session library. The daemon supplies both the session and its profile;
//! client paths are relative to one of May's three session directories.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Leaves space for the base64 expansion, path and envelope in one relay frame.
pub const CHUNK_BYTES: usize = 720 * 1024;

/// The three roots in May's session layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LibraryRoot {
    /// Material attached to the session.
    Files,
    /// Command output and context dumps.
    Outputs,
    /// Generated deliverables.
    Artifacts,
}

/// A single directory page. Empty path denotes the root.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryPage {
    /// Session directory.
    pub root: LibraryRoot,
    /// Directory below that root.
    pub path: String,
    /// Zero-based page number.
    pub page: u32,
}

impl LibraryPage {
    /// First page of a section.
    #[must_use]
    pub const fn first(root: LibraryRoot) -> Self {
        Self {
            root,
            path: String::new(),
            page: 0,
        }
    }
}

/// A leaf within a directory listing. Links and special files never appear.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LibraryEntry {
    /// A direct child directory.
    Directory {
        /// One path component.
        name: String,
    },
    /// A version of one regular file.
    File {
        /// One path component.
        name: String,
        /// Total length in bytes.
        size: u64,
        /// Opaque identity scoped to this session open, directory and file.
        revision: String,
    },
}

/// One explicit read. The offset is in decoded bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryRead {
    /// Page to return to after preview.
    pub directory: LibraryPage,
    /// Leaf as listed.
    pub name: String,
    /// Expected length.
    pub size: u64,
    /// Identity from the listing.
    pub revision: String,
    /// Start of this chunk.
    pub offset: u64,
}

macro_rules! private_debug {
    ($($ty:ty),+) => {$(
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($ty), "(private)"))
            }
        }
    )+};
}

private_debug!(LibraryPage, LibraryEntry, LibraryRead);
