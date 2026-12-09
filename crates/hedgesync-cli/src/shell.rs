//! Running shell commands with text on stdin, with a time limit.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A command line for the platform's shell.
pub fn command(line: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(line);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(line);
        c
    }
}

/// Run `line` with `input` on stdin; its stdout, or why it failed
/// ("exited with 3: <first stderr line>", "timed out after 10s").
pub fn pipe(line: &str, input: &str, timeout: Duration) -> Result<String, String> {
    let out = run(command(line), input.as_bytes(), timeout)?;
    String::from_utf8(out).map_err(|_| "printed something that is not UTF-8".to_owned())
}

/// Run a command with `input` on stdin; its stdout, or why it failed.
pub fn run(mut cmd: Command, input: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    let mut group = ProcessGroup(Some(child.id()));
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.read_to_end(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            group.0 = None;
            break status;
        }
        if Instant::now() >= deadline {
            group.kill_hard();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {}s", timeout.as_secs_f32()));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.join();
    let stdout = out.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    if !status.success() {
        let code = status.code().map_or("a signal".to_owned(), |c| c.to_string());
        let first = stderr.trim().lines().next().map(|l| format!(": {l}")).unwrap_or_default();
        return Err(format!("exited with {code}{first}"));
    }
    Ok(stdout)
}

/// Whether a program is on the PATH.
pub fn has(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| {
        let p = dir.join(program);
        p.is_file() || (cfg!(windows) && p.with_extension("exe").is_file())
    })
}

/// A command's process group (it runs with `process_group(0)` on unix):
/// killed with everything it started when dropped, unless taken.
pub struct ProcessGroup(pub Option<u32>);

impl ProcessGroup {
    pub fn kill(&mut self) {
        let Some(pid) = self.0.take() else { return };
        #[cfg(unix)]
        // SAFETY: signalling the process group created for the command.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).status();
    }
}

impl ProcessGroup {
    /// Kills with SIGKILL (a command that ignores SIGTERM, after a timeout).
    pub fn kill_hard(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take() {
            // SAFETY: signalling the process group created for the command.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        self.kill();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Environment variable that carries placeholder `name`.
pub fn placeholder_env(name: &str) -> String {
    format!("HS_{}", name.to_uppercase())
}

/// A command template with `{NAME}` placeholders as a command line plus
/// environment. Values come from notes, which collaborators control, so
/// they never become command text: each placeholder turns into a quoted
/// variable reference (bare `{1}` -> `"${HS_1}"`, inside double quotes
/// `${HS_1}`, inside single quotes `'"${HS_1}"'`) and the value goes in the
/// environment. Only names in `values` are replaced; a backslash escapes the
/// next character outside single quotes, as in sh.
pub fn render_template(template: &str, values: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut env = Vec::new();
    let mut out = String::new();
    let mut quote = Quote::None;
    let mut rest = template;
    while let Some(ch) = rest.chars().next() {
        let len = ch.len_utf8();
        if ch == '\\' && quote != Quote::Single && rest.len() > 1 {
            let next = rest[1..].chars().next().unwrap();
            out.push(ch);
            out.push(next);
            rest = &rest[1 + next.len_utf8()..];
            continue;
        }
        if ch == '\'' && quote != Quote::Double {
            quote = if quote == Quote::Single { Quote::None } else { Quote::Single };
        } else if ch == '"' && quote != Quote::Single {
            quote = if quote == Quote::Double { Quote::None } else { Quote::Double };
        } else if ch == '{' {
            let name_len = rest[1..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len() - 1);
            let name = &rest[1..1 + name_len];
            let closed = rest[1 + name_len..].starts_with('}');
            if let (true, false, Some((_, value))) = (closed, name.is_empty(), values.iter().find(|(n, _)| *n == name))
            {
                let var = placeholder_env(name);
                if !env.iter().any(|(k, _): &(String, String)| *k == var) {
                    env.push((var.clone(), (*value).to_owned()));
                }
                let reference = format!("${{{var}}}");
                match quote {
                    Quote::Double => out.push_str(&reference),
                    Quote::Single => out.push_str(&format!("'\"{reference}\"'")),
                    Quote::None => out.push_str(&format!("\"{reference}\"")),
                }
                rest = &rest[name_len + 2..];
                continue;
            }
        }
        out.push(ch);
        rest = &rest[len..];
    }
    (out, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_pass_values_through_the_environment() {
        let (cmd, env) =
            render_template(r#"echo {1} "x {DOC} y" 'a {1} b' \{1} {NOPE} {}"#, &[("1", "$(rm -rf /)"), ("DOC", "d")]);
        assert_eq!(cmd, r#"echo "${HS_1}" "x ${HS_DOC} y" 'a '"${HS_1}"' b' \{1} {NOPE} {}"#);
        assert_eq!(env, [("HS_1".to_owned(), "$(rm -rf /)".to_owned()), ("HS_DOC".to_owned(), "d".to_owned())]);
        #[cfg(unix)]
        {
            let mut c = command(&cmd);
            c.envs(env);
            let out = run(c, b"", Duration::from_secs(5)).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), "$(rm -rf /) x d y a $(rm -rf /) b {1} {NOPE} {}\n");
        }
    }
}
