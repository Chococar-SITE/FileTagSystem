//! The user-defined classification system (§5).
//!
//! * **Field types** are independent facets (作品, 角色, 場景 …). Each holds one
//!   kind of thing (§5.10) and may be single- or multi-valued.
//! * **Field values** form an unlimited tree per field, stored as a
//!   Materialized Path (`/1/3/5/`, §5.4). Siblings have unique names.
//! * Values are applied to files/folders (`file_fields`); folder tags are
//!   inherited by everything below at query time (§4.2).

mod governance;
mod rules;
mod tagging;
mod vocab;

pub use governance::*;
pub use rules::*;
pub use tagging::*;
pub use vocab::*;

#[cfg(test)]
mod tests;
