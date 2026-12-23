//! Reading and rewriting SQL text without a database.

pub mod batch;
pub mod format;
pub mod minimize;
pub mod split;
pub mod token;
pub mod words;

/// Why SQL was left as it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Unchanged(pub String);

impl std::fmt::Display for Unchanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
