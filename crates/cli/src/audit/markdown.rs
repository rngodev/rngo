//! Writes an [`Export`] as GitHub-flavored Markdown.

use super::{Capped, Export, SignalStatus, Status, cut};
use console::strip_ansi_codes;
use jiff::Timestamp;
use serde_json::Value;

pub(super) fn render(export: &Export) -> String {
    let eval = &export.eval;
    let ending = match eval.status {
        Status::Passed => "passed",
        Status::Failed => "failed",
        Status::Stopped => "stopped early",
        Status::Errored => "broke",
        Status::Unknown => "has no recorded ending",
    };
    let mut out = format!("# Eval {ending}\n\n");

    let mut facts = vec![format!("- Eval: {}", escape(&eval.id))];
    if let Some(started_at) = &eval.started_at {
        let took = eval.ended_at.as_ref().and_then(|end| took(started_at, end));
        let took = took
            .map(|took| format!(", took {took}"))
            .unwrap_or_default();
        facts.push(format!("- Started: {started_at}{took}"));
    }
    if let Some(seed) = eval.seed {
        facts.push(format!("- Seed: {seed}"));
    }
    if let Some(scenarios) = eval.scenarios.as_ref().filter(|names| !names.is_empty()) {
        facts.push(format!("- Scenarios: {}", escape(&scenarios.join(", "))));
    }
    if eval.status == Status::Unknown {
        facts.push(
            "- It was killed, is still running, or ran with an older rngo, so these results may \
             be incomplete."
                .to_string(),
        );
    }
    out.push_str(&(facts.join("\n") + "\n"));

    if let Some(error) = &eval.error {
        out.push_str(&format!("\n**Error:** {}\n", escape(error)));
    }

    table(
        &mut out,
        "Signals",
        &["Signal", "Result", "Value", "Expected"],
        export.signals.iter().map(|signal| {
            let result = match signal.status {
                SignalStatus::Passed => "passed",
                SignalStatus::Failed => "**failed**",
                SignalStatus::Errored => "**errored**",
                SignalStatus::Unchecked => "",
            };
            let value = match (&signal.error, &signal.value) {
                (Some(error), _) => escape(&cut(error)),
                (None, Value::String(value)) => escape(&cut(value)),
                (None, value) => escape(&cut(&value.to_string())),
            };
            let expectation = signal.expectation.as_deref().unwrap_or_default();
            vec![
                escape(&signal.name),
                result.into(),
                value,
                escape(expectation),
            ]
        }),
    );

    let failures = &export.failures;
    table(
        &mut out,
        &title("Failed inputs", &failures.inputs),
        &["Input", "Effect", "Data", "Errors"],
        failures.inputs.items.iter().map(|input| {
            vec![
                input.input_id.to_string(),
                escape(&input.effect),
                escape(&input.data),
                lines(&input.errors, false),
            ]
        }),
    );
    table(
        &mut out,
        &title("Failed hooks", &failures.hooks),
        &["Channel", "Hook", "Phase", "Reason", "Errors"],
        failures.hooks.items.iter().map(|hook| {
            vec![
                escape(&hook.channel),
                escape(&hook.hook),
                escape(&hook.phase),
                escape(&hook.reason),
                lines(&hook.errors, true),
            ]
        }),
    );
    table(
        &mut out,
        &title("Other errors", &failures.outputs),
        &["Channel", "Error"],
        failures
            .outputs
            .items
            .iter()
            .map(|output| vec![escape(&output.channel), escape(&output.error)]),
    );

    table(
        &mut out,
        "Inputs",
        &["Effect", "Inputs", "Failed"],
        export.effects.iter().map(|effect| {
            vec![
                escape(&effect.name),
                effect.inputs.to_string(),
                effect.failed.to_string(),
            ]
        }),
    );
    table(
        &mut out,
        "Outputs",
        &["Channel", "Level", "Outputs"],
        export.outputs.iter().map(|output| {
            vec![
                escape(&output.channel),
                escape(&output.level),
                output.count.to_string(),
            ]
        }),
    );
    out
}

/// Adds a section with a table of `rows`, or nothing if there are none.
fn table(
    out: &mut String,
    title: &str,
    columns: &[&str],
    rows: impl ExactSizeIterator<Item = Vec<String>>,
) {
    if rows.len() == 0 {
        return;
    }
    out.push_str(&format!("\n## {title}\n\n"));
    out.push_str(&format!("| {} |\n", columns.join(" | ")));
    out.push_str(&format!("|{}\n", " --- |".repeat(columns.len())));
    for row in rows {
        out.push_str(&format!("| {} |\n", row.join(" | ")));
    }
}

/// `name` with how many there are, and how many of them are listed if that's not all.
fn title<T>(name: &str, list: &Capped<T>) -> String {
    let listed = list.items.len();
    if listed as u64 == list.total {
        format!("{name} ({listed})")
    } else {
        format!("{name} (first {listed} of {})", list.total)
    }
}

/// `list` as one table cell, one item per line. `last` is whether it holds the end of the whole
/// list instead of its start.
fn lines(list: &Capped<String>, last: bool) -> String {
    let mut lines: Vec<_> = list.items.iter().map(|item| escape(item)).collect();
    let hidden = list.total - list.items.len() as u64;
    if hidden > 0 && last {
        lines.insert(0, format!("… {hidden} earlier"));
    } else if hidden > 0 {
        lines.push(format!("… and {hidden} more"));
    }
    lines.join("<br>")
}

/// How long it took from `start` to `end`, to the tenth of a second.
fn took(start: &str, end: &str) -> Option<String> {
    let (start, end): (Timestamp, Timestamp) = (start.parse().ok()?, end.parse().ok()?);
    let seconds = end.duration_since(start).as_secs_f64();
    Some(if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else {
        format!(
            "{}m {:.0}s",
            (seconds / 60.0).floor(),
            (seconds % 60.0).floor()
        )
    })
}

/// `text` as it should read inside a table cell, with nothing in it taken as Markdown or HTML.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in strip_ansi_codes(text).trim().chars() {
        match c {
            '\n' => out.push_str("<br>"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\\' | '|' | '`' | '*' | '_' | '[' | ']' | '~' | '$' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_keeps_text_in_its_cell() {
        assert_eq!(
            escape("a | b\r\n<img src=x> & `c` *d* [e](f)\u{1b}[31m red\u{1b}[0m\n"),
            "a \\| b<br>&lt;img src=x&gt; &amp; \\`c\\` \\*d\\* \\[e\\](f) red"
        );
        assert_eq!(escape("a\\|b"), "a\\\\\\|b");
    }

    #[test]
    fn took_reads_as_minutes_past_the_first() {
        let took = |end| took("2024-01-01T00:00:00Z", end).unwrap();
        assert_eq!(took("2024-01-01T00:00:01.25Z"), "1.2s");
        assert_eq!(took("2024-01-01T00:02:59.9Z"), "2m 59s");
    }

    #[test]
    fn long_lists_say_what_was_left_out() {
        let list = Capped {
            total: 12,
            items: vec!["a".to_string(), "b".to_string()],
        };
        assert_eq!(title("Errors", &list), "Errors (first 2 of 12)");
        assert_eq!(lines(&list, false), "a<br>b<br>… and 10 more");
        assert_eq!(lines(&list, true), "… 10 earlier<br>a<br>b");
    }
}
