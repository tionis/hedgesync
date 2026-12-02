//! transform: rewrite a note with pandoc (shift heading levels, normalize
//! the Markdown), or convert it to another format.

use std::process::Command;
use std::time::Duration;

use clap::Args;
use serde_json::{json, Value};

use crate::context::{note_arg, Context};
use crate::error::{CliError, Result};

const PANDOC_TIMEOUT: Duration = Duration::from_secs(120);

/// Transform a note with pandoc (heading levels, normalize, convert)
#[derive(Args)]
#[command(after_help = "Without options the note is normalized: read and written back by pandoc
(no line wrapping), which tidies lists, emphasis, headings and tables.
--demote, --promote and --shift move every heading. The result is merged
three-way, so edits others make meanwhile are kept. --to converts to any
format pandoc writes and prints it; the note is not changed.

Needs pandoc on the PATH (https://pandoc.org/installing.html).

EXAMPLES:
  hedgesync transform https://md.example.com/abc --demote
  hedgesync transform https://md.example.com/abc --shift -2
  hedgesync transform https://md.example.com/abc --to html > abc.html")]
pub struct Transform {
    /// The note's URL
    url: String,
    /// Convert to this format (html, latex, rst, ...) and print it
    #[arg(long, value_name = "FORMAT", conflicts_with_all = ["demote", "promote", "shift"])]
    to: Option<String>,
    /// Demote every heading by one level
    #[arg(long, conflicts_with_all = ["promote", "shift"])]
    demote: bool,
    /// Promote every heading by one level
    #[arg(long, conflicts_with = "shift")]
    promote: bool,
    /// Shift heading levels by N (negative promotes)
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    shift: Option<i64>,
}

fn pandoc(args: &[&str], input: &str) -> Result<String> {
    let mut cmd = Command::new("pandoc");
    cmd.args(args);
    let out = crate::shell::run(cmd, input.as_bytes(), PANDOC_TIMEOUT).map_err(|e| {
        if e.starts_with("could not start") {
            CliError::new("pandoc is not installed or not on PATH").hint("See https://pandoc.org/installing.html")
        } else {
            CliError::new(format!("pandoc {e}"))
        }
    })?;
    String::from_utf8(out).map_err(|_| CliError::new("pandoc printed something that is not UTF-8"))
}

/// Moves every Header in a pandoc JSON AST by `delta` levels (1 to 6).
pub fn shift_headers(v: &mut Value, delta: i64) {
    match v {
        Value::Object(o) => {
            if o.get("t").and_then(Value::as_str) == Some("Header") {
                if let Some(level) = o.get_mut("c").and_then(|c| c.get_mut(0)) {
                    if let Some(n) = level.as_i64() {
                        *level = json!((n + delta).clamp(1, 6));
                    }
                }
            }
            o.values_mut().for_each(|c| shift_headers(c, delta));
        }
        Value::Array(a) => a.iter_mut().for_each(|c| shift_headers(c, delta)),
        _ => {}
    }
}

impl Transform {
    pub fn run(self, ctx: &Context) -> Result<()> {
        let note = note_arg(&self.url)?;
        if let Some(to) = &self.to {
            // Converting only reads the note.
            let live = ctx.open(&note)?;
            let output = pandoc(&["-f", "markdown", "-t", to], live.text())?;
            ctx.result(
                json!({ "action": "transform", "operation": "convert", "format": to, "content": output }),
                || {
                    print!("{output}");
                    if !output.ends_with('\n') {
                        println!();
                    }
                },
            );
            return Ok(());
        }
        let shift = if self.demote {
            1
        } else if self.promote {
            -1
        } else {
            self.shift.unwrap_or(0)
        };
        let operation = match shift {
            0 => "normalize",
            s if s > 0 => "demote",
            _ => "promote",
        };
        let mut live = ctx.open_for_edit(&note)?;
        let base = live.text().to_owned();
        let mut ast: Value = serde_json::from_str(&pandoc(&["-f", "markdown", "-t", "json"], &base)?)
            .map_err(|e| CliError::new(format!("pandoc's JSON could not be read: {e}")))?;
        if shift != 0 {
            shift_headers(&mut ast, shift);
        }
        let new = pandoc(&["-f", "json", "-t", "markdown", "--wrap=none"], &ast.to_string())?;
        let merged = live.merge(&base, &new)?;
        live.flush(crate::context::ACK_TIMEOUT)?;
        let done = if shift != 0 { format!("Headings shifted by {shift}") } else { "Note normalized".to_owned() };
        ctx.result(
            json!({ "action": "transform", "operation": operation, "shift": shift, "changed": base != new,
                "mergedOthers": merged.merged_others }),
            || {
                if base == new {
                    ctx.info("No change");
                } else {
                    ctx.info(&ctx.paint("32", &format!("✓ {done}")));
                }
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifts_headers_within_bounds() {
        let mut ast = json!({ "blocks": [
            { "t": "Header", "c": [1, ["", [], []], []] },
            { "t": "Div", "c": [["", [], []], [{ "t": "Header", "c": [6, ["", [], []], []] }]] },
        ]});
        shift_headers(&mut ast, 1);
        assert_eq!(ast["blocks"][0]["c"][0], 2);
        assert_eq!(ast["blocks"][1]["c"][1][0]["c"][0], 6);
        shift_headers(&mut ast, -5);
        assert_eq!(ast["blocks"][0]["c"][0], 1);
    }
}
