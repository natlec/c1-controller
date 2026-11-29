//! Formatting for errors.

use std::error::Error;

/// Returns the message of `error` followed by those of its sources, joined
/// with ": ".
///
/// The error types in this crate leave their source out of their own
/// message, so this is what to show or log.
pub fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("outer")]
    struct Outer(#[source] Middle);

    #[derive(Debug, thiserror::Error)]
    #[error("middle")]
    struct Middle(#[source] std::fmt::Error);

    #[test]
    fn sources_are_listed_outermost_first() {
        let error = Outer(Middle(std::fmt::Error));
        let inner = std::fmt::Error.to_string();
        assert_eq!(chain(&error), format!("outer: middle: {inner}"));
        assert_eq!(chain(&std::fmt::Error), inner);
    }
}
