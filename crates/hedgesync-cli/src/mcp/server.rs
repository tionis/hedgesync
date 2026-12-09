//! The MCP server: hedgesync's tools for HedgeDoc notes, on rmcp, which
//! speaks both the current protocol (2026-07-28) and the 2025-era
//! `initialize` handshake.
//!
//! Besides the tools, notes are resources (their URL is the resource URI),
//! with change notifications for subscribed notes, and there is a prompt for
//! working with people in a note.
//!
//! rmcp's model types are built from their JSON form: it follows the spec
//! closely, and stays readable next to it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, GetPromptRequestParams, GetPromptResponse,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ServerConfig, SubscribeRequestParams,
    SubscriptionFilter, UnsubscribeRequestParams,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::{RoleServer, ServerHandler};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::tools::{instructions, Group, ToolDef, ToolRun, Tools};

/// How long a note read as a resource over HTTP stays open, so listeners
/// hear about changes.
const HTTP_RESOURCE_KEEP: Duration = Duration::from_secs(60 * 60);

/// A model type from its JSON form.
fn model<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).expect("MCP model JSON matches rmcp's types")
}

/// A complete result: `2026-07-28` peers require the `resultType`
/// discriminator on every result, and rmcp strips it again for peers on
/// the older `initialize` handshake. A result built from JSON without it
/// (rather than with rmcp's constructors, which default to `"complete"`)
/// would leave it out for every peer.
fn complete(mut v: Value) -> Value {
    v["resultType"] = json!("complete");
    v
}

fn invalid(message: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(message.into(), None)
}

/// The tool groups an HTTP request may use (from its token), put into the
/// request's extensions by the auth layer.
#[derive(Clone)]
pub struct Scopes(pub Vec<Group>);

/// One server instance (one per connection; the tool pool can be shared).
#[derive(Clone)]
pub struct Server {
    tools: Arc<Tools>,
    enabled: Arc<Vec<ToolDef>>,
    http: bool,
    /// Notes 2025 clients subscribed to with resources/subscribe.
    legacy: Arc<Mutex<Legacy>>,
}

#[derive(Default)]
struct Legacy {
    subscribed: BTreeSet<String>,
    forwarding: bool,
}

impl Server {
    /// Only tools of `groups`, if given (e.g. the scopes of an OAuth token).
    pub fn new(tools: Arc<Tools>, groups: Option<&[Group]>, http: bool) -> Self {
        let enabled = tools.enabled().into_iter().filter(|t| groups.is_none_or(|g| g.contains(&t.group))).collect();
        Server { tools, enabled: Arc::new(enabled), http, legacy: Arc::default() }
    }

    fn has(&self, name: &str) -> bool {
        self.enabled.iter().any(|t| t.name == name)
    }

    fn has_prompt(&self) -> bool {
        self.has("wait_for_change") && self.has("edit_note")
    }

    /// The tools this request may use: over HTTP, limited by its token's scopes.
    fn scoped(&self, context: &RequestContext<RoleServer>) -> Vec<&ToolDef> {
        let scopes = context.extensions.get::<axum::http::request::Parts>().and_then(|p| p.extensions.get::<Scopes>());
        self.enabled.iter().filter(|t| scopes.is_none_or(|s| s.0.contains(&t.group))).collect()
    }

    fn scoped_has(&self, context: &RequestContext<RoleServer>, name: &str) -> bool {
        self.scoped(context).iter().any(|t| t.name == name)
    }

    fn scoped_prompt(&self, context: &RequestContext<RoleServer>) -> bool {
        self.scoped_has(context, "wait_for_change") && self.scoped_has(context, "edit_note")
    }

    /// Unpin what legacy subscriptions pinned (the connection ended).
    pub async fn release(&self) {
        let notes = std::mem::take(&mut self.legacy.lock().unwrap().subscribed);
        for url in notes {
            self.tools.unpin(&url).await;
        }
    }

    fn tool_json(t: &ToolDef) -> Value {
        let mut annotations =
            json!({ "title": t.title, "readOnlyHint": t.annotations.read_only, "openWorldHint": true });
        if let Some(d) = t.annotations.destructive {
            annotations["destructiveHint"] = json!(d);
        }
        if let Some(i) = t.annotations.idempotent {
            annotations["idempotentHint"] = json!(i);
        }
        let mut v = json!({
            "name": t.name, "title": t.title, "description": t.description,
            "inputSchema": t.input_schema, "annotations": annotations,
        });
        if let Some(o) = &t.output_schema {
            v["outputSchema"] = o.clone();
        }
        v
    }
}

impl Server {
    /// Claude Code does not register a channel that negotiates 2026-07-28
    /// (https://code.claude.com/docs/en/channels), so a channel server
    /// speaks the 2025 revisions only.
    fn newest(&self) -> ProtocolVersion {
        if self.tools.channel.is_some() {
            ProtocolVersion::LATEST_WITH_INITIALIZE
        } else {
            ProtocolVersion::LATEST
        }
    }
}

impl ServerHandler for Server {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Borrowed(ProtocolVersion::known_up_to(&self.newest()))
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = json!({ "tools": {} });
        if self.has("read_note") {
            // Over HTTP requests have no connection to subscribe on.
            capabilities["resources"] = json!({ "subscribe": !self.http, "listChanged": false });
        }
        if self.has_prompt() {
            capabilities["prompts"] = json!({});
        }
        if self.tools.channel.is_some() {
            capabilities["experimental"] = json!({ "claude/channel": {} });
        }
        model(json!({
            "protocolVersion": self.newest(),
            "capabilities": capabilities,
            "serverInfo": {
                "name": "hedgesync", "title": "HedgeDoc (hedgesync)", "version": env!("CARGO_PKG_VERSION"),
                "websiteUrl": "https://github.com/tionis/hedgesync",
            },
            "instructions": instructions(&self.tools, &self.enabled),
        }))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools: Vec<Value> = self.scoped(&context).into_iter().map(Self::tool_json).collect();
        Ok(model(complete(json!({ "tools": tools }))))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(tool) = self.scoped(&context).into_iter().find(|t| t.name == request.name) else {
            return Err(invalid(format!("Unknown tool: {}", request.name)));
        };
        let args = request.arguments.map(Value::Object).unwrap_or_else(|| json!({}));
        let progress_token = context.meta.get_progress_token();
        let peer = context.peer.clone();
        let run = ToolRun {
            cancel: context.ct.clone(),
            progress: Box::new(move |progress, total, message| {
                let Some(token) = &progress_token else { return };
                let param =
                    model(json!({ "progressToken": token, "progress": progress, "total": total, "message": message }));
                let peer = peer.clone();
                tokio::spawn(async move {
                    let _ = peer.notify_progress(param).await;
                });
            }),
        };
        // Agents see the message and can correct themselves.
        let result: CallToolResult = match self.tools.call(tool.name, &args, &run).await {
            Ok(r) => {
                let mut v = json!({ "content": [{ "type": "text", "text": r.text }] });
                if let (true, Some(s)) = (tool.output_schema.is_some(), r.structured) {
                    v["structuredContent"] = s;
                }
                model(complete(v))
            }
            Err(e) => model(complete(json!({ "content": [{ "type": "text", "text": e.0 }], "isError": true }))),
        };
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        if !self.scoped_has(&context, "read_note") {
            return Ok(model(complete(json!({ "resources": [] }))));
        }
        let notes: Vec<(String, String)> = match self.tools.history(None).await {
            Ok((_, notes)) => notes.into_iter().map(|n| (n.title, n.url)).collect(),
            // No default server or no login: only the open notes are listed.
            Err(_) => self.tools.open_notes().await.into_iter().map(|u| (u.clone(), u)).collect(),
        };
        let resources: Vec<Value> = notes
            .into_iter()
            .take(100)
            .map(|(title, url)| json!({ "uri": url, "name": title, "mimeType": "text/markdown" }))
            .collect();
        Ok(model(complete(json!({ "resources": resources }))))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let templates = if self.has("read_note") {
            json!([{
                "uriTemplate": "{+url}", "name": "note", "title": "HedgeDoc note", "mimeType": "text/markdown",
                "description": "A note's live Markdown text, by its URL. Subscribe to be told when people change it.",
            }])
        } else {
            json!([])
        };
        Ok(model(complete(json!({ "resourceTemplates": templates }))))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if !self.scoped_has(&context, "read_note") {
            return Err(invalid("Notes cannot be read on this server"));
        }
        let (url, title, text) = self.tools.text(&request.uri).await.map_err(|e| invalid(e.0))?;
        if self.http {
            self.tools.keep_open(&url, HTTP_RESOURCE_KEEP).await;
        }
        let result: rmcp::model::ReadResourceResult = model(complete(json!({
            "contents": [{ "uri": url, "mimeType": "text/markdown", "text": text, "_meta": { "title": title } }],
        })));
        Ok(result.into())
    }

    fn accepted_subscription_filter(&self, requested: &SubscriptionFilter) -> Option<SubscriptionFilter> {
        if !self.has("read_note") {
            return None;
        }
        // Notes this server gives access to; the rest are dropped from the filter.
        let notes: Vec<String> = requested
            .resource_subscriptions
            .iter()
            .flatten()
            .filter_map(|uri| self.tools.note_url(uri).ok().map(|n| n.url()))
            .collect();
        Some(model(json!({ "resourceSubscriptions": notes })))
    }

    /// A 2026-07-28 subscription: keep its notes open and report their changes.
    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let wanted: BTreeSet<String> = context.accepted().resource_subscriptions.iter().flatten().cloned().collect();
        let mut changes = self.tools.subscribe_changes();
        let mut pinned = Vec::new();
        for url in &wanted {
            if let Ok(u) = self.tools.pin(url).await {
                pinned.push(u);
            }
        }
        loop {
            tokio::select! {
                _ = context.cancelled() => break,
                changed = changes.recv() => match changed {
                    Ok(url) if wanted.contains(&url) => {
                        if context.sink().notify_resource_updated(url).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                },
            }
        }
        for url in pinned {
            self.tools.unpin(&url).await;
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        if self.http || !self.has("read_note") {
            return Err(invalid("Subscriptions need a connection (stdio, or subscriptions/listen)"));
        }
        let url = self.tools.note_url(&request.uri).map_err(|e| invalid(e.0))?.url();
        let new = !self.legacy.lock().unwrap().subscribed.contains(&url);
        if new {
            self.tools.pin(&url).await.map_err(|e| invalid(e.0))?;
            self.legacy.lock().unwrap().subscribed.insert(url);
        }
        // One forwarder per connection, for the notes it subscribed to.
        let start = !std::mem::replace(&mut self.legacy.lock().unwrap().forwarding, true);
        if start {
            let (legacy, peer, mut changes) =
                (self.legacy.clone(), context.peer.clone(), self.tools.subscribe_changes());
            tokio::spawn(async move {
                loop {
                    match changes.recv().await {
                        Ok(url) => {
                            if !legacy.lock().unwrap().subscribed.contains(&url) {
                                continue;
                            }
                            let param = model(json!({ "uri": url }));
                            if peer.notify_resource_updated(param).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
            });
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let Ok(note) = self.tools.note_url(&request.uri) else { return Ok(()) };
        let url = note.url();
        let removed = self.legacy.lock().unwrap().subscribed.remove(&url);
        if removed {
            self.tools.unpin(&url).await;
        }
        Ok(())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let prompts = if self.scoped_prompt(&context) {
            json!([{
                "name": "work_in_note", "title": "Work with people in a note",
                "description": "Stay in a HedgeDoc note and do what people ask for in it, e.g. when they write \"@agent please summarize this\".",
                "arguments": [
                    { "name": "url", "description": "The note's URL", "required": true },
                    { "name": "mention", "description": "What people write to address you (default \"@agent\")", "required": false },
                ],
            }])
        } else {
            json!([])
        };
        Ok(model(complete(json!({ "prompts": prompts }))))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        if request.name != "work_in_note" || !self.scoped_prompt(&context) {
            return Err(invalid(format!("Unknown prompt: {}", request.name)));
        }
        let arg = |k: &str| request.arguments.as_ref().and_then(|a| a.get(k)).and_then(|v| v.as_str()).unwrap_or("");
        let url = arg("url");
        if url.is_empty() {
            return Err(invalid("url is required"));
        }
        let tag = if arg("mention").is_empty() { "@agent" } else { arg("mention") };
        let text = [
            format!("Work with the people in the HedgeDoc note {url}."),
            String::new(),
            "1. Read it with read_note to see what it is about.".into(),
            format!("2. Call wait_for_change with url {url} and until \"{tag}\". It returns what people changed."),
            format!("3. When someone writes a request addressed to {tag}, do it in the note: edit_note or edit_section for changes, or answer right below the request. Then remove or mark the {tag} line so it is not handled twice (e.g. replace \"{tag}\" with \"✓\")."),
            "4. Go back to step 2. Keep going until told to stop; when wait_for_change times out, just call it again.".into(),
            String::new(),
            "People keep typing while you work: make small, targeted edits and read the note again if text you expected has moved.".into(),
        ]
        .join("\n");
        let result: rmcp::model::GetPromptResult = model(complete(json!({
            "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
        })));
        Ok(result.into())
    }
}
