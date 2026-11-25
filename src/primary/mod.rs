mod history;
mod mutation;
mod row;
mod scan;

pub use history::Primary;
pub use mutation::{Batch, Change, Check, Operation, Prepared};
pub use row::{Fields, Key, Row, Version};
pub use scan::{KeyWindow, PrimaryPage, PrimaryScan};
pub(crate) use row::{validate_name, validate_value};
pub(crate) use scan::check_page_size;

pub const MAX_KEY: usize = 120;
pub const MAX_FIELD: usize = 80;
pub const MAX_VALUE: usize = 144;
pub const MAX_FIELDS: usize = 48;
pub const MAX_TERMS: usize = 256;
pub const MAX_BODY: usize = 16 * 1024;
pub const MAX_BATCH: usize = 512;
pub const MAX_PAGE: usize = 2048;
