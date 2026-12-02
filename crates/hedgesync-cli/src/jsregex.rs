//! Regular expressions written the JavaScript way (flags, $1 replacements),
//! as the TypeScript CLI took them.

use regex::{Regex, RegexBuilder};

use crate::error::{CliError, Result};

/// A pattern with JavaScript flags (i, m, s, u; g is returned as `global`).
pub fn build(pattern: &str, flags: &str) -> Result<(Regex, bool)> {
    let mut builder = RegexBuilder::new(pattern);
    let mut global = false;
    for flag in flags.chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            'g' => global = true,
            'u' => {}
            other => return Err(CliError::new(format!("Unknown flag '{other}'")).hint("Flags: i, m, s, g")),
        }
    }
    let re = builder.build().map_err(|e| CliError::new(format!("Invalid regular expression: {e}")))?;
    Ok((re, global))
}

/// A JavaScript replacement string ($1, $&, $<name>, $$) in the regex
/// crate's syntax (${1}, ${0}, ${name}, $$).
pub fn js_replacement(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                out.push_str("$$");
            }
            Some('&') => {
                chars.next();
                out.push_str("${0}");
            }
            Some(d) if d.is_ascii_digit() => {
                let mut n = String::new();
                while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
                    n.push(d);
                    chars.next();
                    if n.len() == 2 {
                        break;
                    }
                }
                out.push_str(&format!("${{{n}}}"));
            }
            Some('<') => {
                let rest: String = chars.clone().collect();
                match rest.find('>') {
                    Some(end) => {
                        out.push_str(&format!("${{{}}}", &rest[1..end]));
                        for _ in 0..=end {
                            chars.next();
                        }
                    }
                    None => out.push_str("$$"),
                }
            }
            _ => out.push_str("$$"),
        }
    }
    out
}
