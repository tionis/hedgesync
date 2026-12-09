//! Agents for the assistant (and later commands that ask an AI): a command
//! that reads the prompt on stdin and prints the answer (Claude Code, llm,
//! ollama, any script), or an OpenAI-compatible chat completions API
//! (OpenAI, OpenRouter, Ollama, LM Studio, vLLM, Anthropic's compatibility
//! endpoint, ...). Both stream.

use std::process::Stdio;
use std::time::Duration;

use clap::Args;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::{CliError, Result};

/// What the agent is asked.
#[derive(Clone)]
pub struct AgentRequest {
    /// The note's text when the request was taken.
    pub note: String,
    pub url: String,
    /// The paragraph with the mention.
    pub request: String,
    /// Who wrote it, when known.
    pub user: Option<String>,
    /// The assistant's name, as mentioned.
    pub name: String,
    /// Replaces the assistant's system prompt (for other uses of an agent).
    pub system: Option<String>,
    /// Replaces the user prompt built from note and request.
    pub prompt: Option<String>,
}

impl AgentRequest {
    fn system(&self) -> String {
        self.system.clone().unwrap_or_else(|| system_prompt(&self.name))
    }

    fn prompt(&self) -> String {
        self.prompt.clone().unwrap_or_else(|| user_prompt(self))
    }
}

pub fn system_prompt(name: &str) -> String {
    format!(
        "You are {name}, an assistant writing in a shared Markdown note (HedgeDoc) that people are editing at the same time. \
Someone mentioned you with a request. Answer it: your answer is inserted right below the request, as a quote. \
Write Markdown. Be concise, do not repeat the request, and do not wrap the whole answer in a code block. \
Earlier quotes in the note that start with your name are your previous answers."
    )
}

pub fn user_prompt(req: &AgentRequest) -> String {
    let from = req.user.as_ref().map(|u| format!(", from {u}")).unwrap_or_default();
    format!("The note ({}):\n\n<note>\n{}\n</note>\n\nThe request{from}:\n\n{}", req.url, req.note, req.request)
}

#[derive(Clone)]
pub enum Agent {
    /// A shell command: the prompt on stdin, the answer on stdout.
    Command { command: String, model: Option<String>, timeout: Duration },
    /// An OpenAI-compatible chat completions endpoint.
    OpenAi { base_url: String, model: String, api_key: Option<String>, timeout: Duration },
}

/// Model names safe to put in a command line as they are.
fn safe_model(m: &str) -> bool {
    !m.is_empty() && m.chars().all(|c| c.is_ascii_alphanumeric() || "_.:/@-".contains(c))
}

/// A preset for a well-known agent CLI: (command, mention name).
/// `ollama:<model>` also picks a model. `no_tools` runs Claude Code without
/// tools or MCP servers.
pub fn preset(
    spec: &str,
    model: Option<&str>,
    no_tools: bool,
) -> std::result::Result<Option<(String, String)>, String> {
    let bad = |m: &str| format!("Unexpected characters in model name '{m}'");
    if let Some(m) = model.filter(|m| !safe_model(m)) {
        return Err(bad(m));
    }
    Ok(match spec {
        "claude" => Some((
            format!(
                "claude -p{}{}",
                model.map(|m| format!(" --model {m}")).unwrap_or_default(),
                if no_tools { " --tools \"\" --strict-mcp-config --no-session-persistence" } else { "" }
            ),
            "claude".into(),
        )),
        "llm" => Some((model.map_or("llm".into(), |m| format!("llm -m {m}")), "ai".into())),
        "ollama" => model.map(|m| (format!("ollama run {m}"), "ai".into())),
        _ => match spec.strip_prefix("ollama:") {
            Some(m) if !safe_model(m) => return Err(bad(m)),
            Some(m) => Some((format!("ollama run {}", model.unwrap_or(m)), "ai".into())),
            None => None,
        },
    })
}

/// --agent / --api / --model / --api-key-env / --timeout.
#[derive(Args, Clone, Default)]
pub struct AgentArgs {
    /// The agent: claude, llm, ollama:<model>, or any command (prompt on
    /// stdin, answer on stdout)
    #[arg(short, long, value_name = "AGENT")]
    pub agent: Option<String>,
    /// An OpenAI-compatible API base URL (…/v1), with --model
    #[arg(long, value_name = "URL")]
    pub api: Option<String>,
    /// The model: required for --api; picks the model of claude, llm and
    /// ollama; a command gets HEDGESYNC_MODEL
    #[arg(short, long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Environment variable with the API key (default OPENAI_API_KEY; none is
    /// sent if it is unset)
    #[arg(long, value_name = "VAR")]
    pub api_key_env: Option<String>,
    /// Give up on an answer after this many seconds
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<f64>,
}

/// The chosen agent, how to describe it, and the preset's mention name.
pub struct AgentChoice {
    pub agent: Agent,
    pub described: String,
    pub preset_name: Option<String>,
}

pub fn seconds(value: Option<f64>, fallback: f64, option: &str) -> Result<Duration> {
    let v = value.unwrap_or(fallback);
    if !v.is_finite() || v < 0.0 {
        return Err(CliError::new(format!("{option} must be a number of seconds, got '{v}'")));
    }
    Duration::try_from_secs_f64(v).map_err(|_| CliError::new(format!("{option} is out of range, got '{v}'")))
}

impl AgentArgs {
    /// The agent from the options. `claude_model`: the model for `--agent
    /// claude` when --model is not given.
    pub fn choose(
        &self,
        usage: &str,
        default_timeout: f64,
        no_tools: bool,
        claude_model: Option<&str>,
    ) -> Result<AgentChoice> {
        let timeout = seconds(self.timeout, default_timeout, "--timeout")?;
        let spec = self.agent.as_deref().filter(|s| !s.is_empty());
        let api = self.api.as_deref().filter(|s| !s.is_empty());
        let mut model = self.model.clone().filter(|s| !s.is_empty());
        if model.is_none() && spec == Some("claude") {
            model = claude_model.map(str::to_owned);
        }
        match (spec, api) {
            (None, Some(api)) => {
                let Some(model) = model else { return Err(CliError::new("--api needs --model")) };
                let var = self.api_key_env.clone().unwrap_or_else(|| "OPENAI_API_KEY".into());
                let api_key = std::env::var(&var).ok().filter(|k| !k.is_empty());
                let described = format!(
                    "{model} at {api}{}",
                    if api_key.is_some() { String::new() } else { format!(" (no {var})") }
                );
                Ok(AgentChoice {
                    agent: Agent::OpenAi { base_url: api.to_owned(), model, api_key, timeout },
                    described,
                    preset_name: None,
                })
            }
            (Some(spec), None) => {
                let preset = preset(spec, model.as_deref(), no_tools).map_err(CliError::new)?;
                if spec == "ollama" && preset.is_none() {
                    return Err(CliError::new("--agent ollama needs a model")
                        .hint("Use --agent ollama:<model> or --model <model>"));
                }
                let described = match (&preset, &model) {
                    (Some((c, _)), _) => c.clone(),
                    (None, Some(m)) => format!("{spec} (HEDGESYNC_MODEL={m})"),
                    (None, None) => spec.to_owned(),
                };
                let (command, preset_name) = match preset {
                    Some((c, n)) => (c, Some(n)),
                    None => (spec.to_owned(), None),
                };
                Ok(AgentChoice { agent: Agent::Command { command, model, timeout }, described, preset_name })
            }
            _ => Err(CliError::new("Which agent?").hint(format!("Pass either --agent or --api. Usage: {usage}"))),
        }
    }
}

/// A private temporary directory, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> std::result::Result<Self, String> {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("hedgesync-agent-{name}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Agent {
    /// The whole answer.
    pub async fn ask(&self, req: &AgentRequest, cancel: CancellationToken) -> std::result::Result<String, String> {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let collect = async {
            let mut text = String::new();
            while let Some(c) = rx.recv().await {
                text.push_str(&c);
            }
            text
        };
        let (result, text) = tokio::join!(self.answer(req, cancel, tx), collect);
        result.map(|()| text)
    }

    /// Streams the answer into `out`; Err says why it failed. Stops early
    /// (Ok) when `cancel` fires or `out` is closed.
    pub async fn answer(
        &self,
        req: &AgentRequest,
        cancel: CancellationToken,
        out: mpsc::UnboundedSender<String>,
    ) -> std::result::Result<(), String> {
        let timeout = match self {
            Agent::Command { timeout, .. } | Agent::OpenAi { timeout, .. } => *timeout,
        };
        let work = async {
            match self {
                Agent::Command { command, model, .. } => run_command(command, model.as_deref(), req, &out).await,
                Agent::OpenAi { base_url, model, api_key, .. } => {
                    run_api(base_url, model, api_key.as_deref(), req, &out).await
                }
            }
        };
        tokio::select! {
            r = work => r,
            _ = cancel.cancelled() => Ok(()),
            _ = tokio::time::sleep(timeout) => Err(format!("The agent took longer than {}s", timeout.as_secs_f32())),
        }
    }
}

async fn run_command(
    command: &str,
    model: Option<&str>,
    req: &AgentRequest,
    out: &mpsc::UnboundedSender<String>,
) -> std::result::Result<(), String> {
    let dir = TempDir::new()?;
    let note_file = dir.0.join("note.md");
    std::fs::write(&note_file, &req.note).map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::from(crate::shell::command(command));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("HEDGESYNC_NOTE_URL", &req.url)
        .env("HEDGESYNC_NOTE_FILE", &note_file)
        .env("HEDGESYNC_REQUEST", &req.request)
        .env("HEDGESYNC_REQUEST_USER", req.user.as_deref().unwrap_or(""))
        .env("HEDGESYNC_ASSISTANT_NAME", &req.name);
    if let Some(m) = model {
        cmd.env("HEDGESYNC_MODEL", m);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("Could not start the agent ({command}): {e}"))?;
    let mut killer = crate::shell::ProcessGroup(child.id());
    let input = format!("{}\n\n{}\n", req.system(), req.prompt());
    let mut stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    });
    let mut stderr = child.stderr.take().unwrap();
    let errors = tokio::spawn(async move {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s).await;
        String::from_utf8_lossy(&s).into_owned()
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut buf = [0u8; 4096];
    let mut pending = Vec::new();
    loop {
        let n = stdout.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        // Send whole characters only.
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        let chunk: Vec<u8> = pending.drain(..valid).collect();
        if !chunk.is_empty() && out.send(String::from_utf8_lossy(&chunk).into_owned()).is_err() {
            return Ok(());
        }
    }
    if !pending.is_empty() {
        let _ = out.send(String::from_utf8_lossy(&pending).into_owned());
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    killer.0 = None;
    if !status.success() {
        let stderr = errors.await.unwrap_or_default();
        let why = stderr.trim().lines().last().map(|l| format!(": {l}")).unwrap_or_default();
        let code = status.code().map_or("a signal".to_owned(), |c| c.to_string());
        return Err(format!("The agent ({command}) failed with exit code {code}{why}"));
    }
    Ok(())
}

async fn run_api(
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    req: &AgentRequest,
    out: &mpsc::UnboundedSender<String>,
) -> std::result::Result<(), String> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "stream": true,
        "messages": [
            { "role": "system", "content": req.system() },
            { "role": "user", "content": req.prompt() },
        ],
    });
    let mut request = reqwest::Client::new()
        .post(&url)
        .header("content-type", "application/json")
        .header("user-agent", concat!("hedgesync/", env!("CARGO_PKG_VERSION")))
        .body(body.to_string());
    if let Some(k) = api_key {
        request = request.bearer_auth(k);
    }
    let mut res = request.send().await.map_err(|e| format!("{url}: {e}"))?;
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| text.chars().take(300).collect());
        let message = if message.is_empty() { String::new() } else { format!(": {message}") };
        return Err(format!("{url} answered {status}{message}"));
    }
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        buffer.extend_from_slice(&chunk);
        while let Some(nl) = buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                return Ok(());
            }
            let delta = serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|v| v["choices"][0]["delta"]["content"].as_str().map(str::to_owned));
            if let Some(d) = delta.filter(|d| !d.is_empty()) {
                if out.send(d).is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets() {
        assert_eq!(preset("claude", None, false).unwrap().unwrap().0, "claude -p");
        assert_eq!(
            preset("claude", Some("haiku"), true).unwrap().unwrap().0,
            "claude -p --model haiku --tools \"\" --strict-mcp-config --no-session-persistence"
        );
        assert_eq!(
            preset("ollama:llama3.2", None, false).unwrap().unwrap(),
            ("ollama run llama3.2".into(), "ai".into())
        );
        assert_eq!(preset("ollama", None, false).unwrap(), None);
        assert!(preset("llm", Some("x; rm -rf /"), false).is_err());
        assert_eq!(preset("./my-agent.sh", None, false).unwrap(), None);
    }

    // The commands are POSIX shell; on Windows they go to cmd.
    #[cfg(unix)]
    #[tokio::test]
    async fn command_agent_streams_and_reports_failures() {
        let req = AgentRequest {
            note: "the note".into(),
            url: "https://md.example.com/x".into(),
            request: "@ai hi".into(),
            user: Some("alice".into()),
            name: "ai".into(),
            system: None,
            prompt: None,
        };
        let agent = Agent::Command {
            command: "cat \"$HEDGESYNC_NOTE_FILE\"; printf ' %s' \"$HEDGESYNC_REQUEST_USER\"; grep -c '<note>'".into(),
            model: None,
            timeout: Duration::from_secs(10),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent.answer(&req, CancellationToken::new(), tx).await.unwrap();
        let mut text = String::new();
        while let Some(c) = rx.recv().await {
            text.push_str(&c);
        }
        assert_eq!(text, "the note alice1\n");
        let failing =
            Agent::Command { command: "echo oops >&2; exit 3".into(), model: None, timeout: Duration::from_secs(10) };
        let (tx, _rx) = mpsc::unbounded_channel();
        let e = failing.answer(&req, CancellationToken::new(), tx).await.unwrap_err();
        assert!(e.contains("exit code 3: oops"), "{e}");
        let slow = Agent::Command { command: "sleep 5".into(), model: None, timeout: Duration::from_millis(200) };
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(slow.answer(&req, CancellationToken::new(), tx).await.unwrap_err().contains("longer than"));
    }

    #[tokio::test]
    async fn api_agent_streams_server_sent_events() {
        use axum::http::HeaderMap;
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|headers: HeaderMap, body: String| async move {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                if headers.get("authorization").and_then(|h| h.to_str().ok()) != Some("Bearer k") {
                    return (axum::http::StatusCode::UNAUTHORIZED, r#"{"error":{"message":"bad key"}}"#.to_owned());
                }
                assert_eq!(v["model"], "m");
                assert_eq!(v["stream"], true);
                assert_eq!(v["messages"][1]["content"], "custom prompt @ai hi");
                let sse = ": keep-alive\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                           data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\ndata: [DONE]\n\n";
                (axum::http::StatusCode::OK, sse.to_owned())
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let req = AgentRequest {
            note: "n".into(),
            url: "u".into(),
            request: "@ai hi".into(),
            user: None,
            name: "ai".into(),
            system: None,
            prompt: Some("custom prompt @ai hi".into()),
        };
        let agent = |key: &str| Agent::OpenAi {
            base_url: base.clone(),
            model: "m".into(),
            api_key: Some(key.into()),
            timeout: Duration::from_secs(10),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent("k").answer(&req, CancellationToken::new(), tx).await.unwrap();
        let mut text = String::new();
        while let Some(c) = rx.recv().await {
            text.push_str(&c);
        }
        assert_eq!(text, "Hello");
        let (tx, _rx) = mpsc::unbounded_channel();
        let e = agent("wrong").answer(&req, CancellationToken::new(), tx).await.unwrap_err();
        assert!(e.ends_with("answered 401: bad key"), "{e}");
    }
}
