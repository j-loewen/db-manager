//! What the filter row above a column understands.

use crate::value::{Affinity, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    Contains(String),
    /// `=`, `<>`, `<`, `<=`, `>`, `>=`
    Compare(&'static str, Value),
    Null,
    NotNull,
}

impl Filter {
    /// `berlin` contains, `=5`, `!=5`, `>5`, `<=5`, `null`, `!null`.
    pub fn parse(text: &str, affinity: Affinity) -> Option<Filter> {
        let t = text.trim();
        if t.is_empty() {
            return None;
        }
        if t.eq_ignore_ascii_case("null") || t.eq_ignore_ascii_case("=null") {
            return Some(Filter::Null);
        }
        if ["!null", "not null", "!=null", "<>null"].iter().any(|n| t.eq_ignore_ascii_case(n)) {
            return Some(Filter::NotNull);
        }
        for (prefix, op) in [("<=", "<="), (">=", ">="), ("<>", "<>"), ("!=", "<>"), ("=", "="), ("<", "<"), (">", ">")]
        {
            if let Some(rest) = t.strip_prefix(prefix) {
                let rest = rest.trim();
                if rest.is_empty() && !matches!(op, "=" | "<>") {
                    // Still being typed.
                    return None;
                }
                let value = if rest.is_empty() { Value::text("") } else { Value::parse(rest, affinity, None) };
                return Some(Filter::Compare(op, value));
            }
        }
        Some(Filter::Contains(t.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing() {
        let p = |t| Filter::parse(t, Affinity::Integer);
        assert_eq!(p(" "), None);
        assert_eq!(p("5"), Some(Filter::Contains("5".into())));
        assert_eq!(p(">= 5"), Some(Filter::Compare(">=", Value::Int(5))));
        assert_eq!(p("!=5"), Some(Filter::Compare("<>", Value::Int(5))));
        assert_eq!(p(">"), None);
        assert_eq!(p("NULL"), Some(Filter::Null));
        assert_eq!(p("not null"), Some(Filter::NotNull));
        assert_eq!(Filter::parse("=", Affinity::Text), Some(Filter::Compare("=", Value::text(""))));
    }
}
