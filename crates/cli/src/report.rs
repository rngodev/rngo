//! How the CLI prints an error.

use crate::eval::InScenario;
use rngo::{BuildErrors, ParseErrors};
use std::error::Error;

/// Formats `error` for the terminal, one line or more, each ending in a newline. Each error in a
/// [`ParseErrors`] or [`BuildErrors`] gets its own `error: ` line, and any further lines of an error
/// are indented under its first. An error found with scenarios applied starts with a line naming
/// them, and its errors are indented under it.
pub fn format_error(error: &(dyn Error + 'static)) -> String {
    let mut out = String::new();
    if let Some(in_scenario) = error.downcast_ref::<InScenario>() {
        out.push_str(&format!("error: {}:\n", in_scenario.heading()));
        for message in messages(in_scenario.source.as_ref()) {
            out.push_str(&format!("  {}\n", indent(&message, "    ")));
        }
    } else {
        for message in messages(error) {
            out.push_str(&format!("error: {}\n", indent(&message, "  ")));
        }
    }
    out
}

/// The messages of the errors in `error`: one per error of a [`ParseErrors`] or [`BuildErrors`],
/// otherwise just its own.
fn messages(error: &(dyn Error + 'static)) -> Vec<String> {
    if let Some(errors) = error.downcast_ref::<ParseErrors>() {
        errors.iter().map(ToString::to_string).collect()
    } else if let Some(errors) = error.downcast_ref::<BuildErrors>() {
        errors.iter().map(ToString::to_string).collect()
    } else {
        vec![error.to_string()]
    }
}

/// Puts `prefix` before every line of `message` after the first.
fn indent(message: &str, prefix: &str) -> String {
    message.replace('\n', &format!("\n{prefix}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rngo::{BuildError, ParseError};

    fn two_errors() -> ParseErrors {
        [
            ParseError::invalid("bad expression\n  a +\n    ^").at(["a"]),
            ParseError::invalid("second").at(["b"]),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn prefixes_each_error_in_a_list_and_indents_its_further_lines() {
        assert_eq!(
            format_error(&two_errors()),
            "error: failed to parse `a`: bad expression\n    a +\n      ^\n\
             error: failed to parse `b`: second\n"
        );
    }

    #[test]
    fn prefixes_a_single_error() {
        let errors: BuildErrors = BuildError::proxy("broken").into();
        assert_eq!(
            format_error(&errors),
            "error: failed to build proxy: broken\n"
        );
        let other: Box<dyn Error> = "no spec\nfound".into();
        assert_eq!(format_error(other.as_ref()), "error: no spec\n  found\n");
    }

    #[test]
    fn indents_a_scenarios_errors_under_its_name() {
        let error = InScenario {
            names: vec!["ci".into()],
            source: Box::new(two_errors()),
        };
        assert_eq!(
            format_error(&error),
            "error: with scenario `ci` applied:\n\
             \x20 failed to parse `a`: bad expression\n      a +\n        ^\n\
             \x20 failed to parse `b`: second\n"
        );
    }

    #[test]
    fn names_every_scenario_applied() {
        let error = InScenario {
            names: vec!["small".into(), "ci".into()],
            source: "broken".into(),
        };
        assert_eq!(
            format_error(&error),
            "error: with scenarios `small`, `ci` applied:\n  broken\n"
        );
    }
}
