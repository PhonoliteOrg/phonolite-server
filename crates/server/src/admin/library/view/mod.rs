//! Library page and fragment composition, independent of authenticated actions.

mod detail;
mod page;

pub(super) use page::admin_library_page;

use crate::library_search::{SearchResult, SearchTarget};
use page::format_genres_html;
