//! The MCP server: hedgesync's tools for HedgeDoc notes, on rmcp, which
//! speaks both the current protocol (2026-07-28) and the 2025-era
//! `initialize` handshake.
//!
//! Besides the tools, notes are resources (their URL is the resource URI),
//! with change notifications for subscribed notes, and there is a prompt for
//! working with people in a note.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult, ErrorData,
    ExperimentalCapabilities, GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation,
    InitializeRequestParams, InitializeResult, JsonObject, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, MetaObject, PaginatedRequestParams, ProgressNotificationParam, Prompt,
    PromptArgument, PromptMessage, PromptsCapability, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ResourceUpdatedNotificationParam,
    ResourcesCapability, Role, ServerCapabilities, ServerConfig, SubscribeRequestParams, SubscriptionFilter, Tool,
    ToolAnnotations, UnsubscribeRequestParams,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::{RoleServer, ServerHandler};
use serde_json::{json, Value};

use super::tools::{instructions, Group, PinGuard, ToolDef, ToolRun, Tools};

/// How long a note read as a resource over HTTP stays open, so listeners
/// hear about changes.
const HTTP_RESOURCE_KEEP: Duration = Duration::from_secs(60 * 60);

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
    http: bool,
    /// Notes 2025 clients subscribed to with resources/subscribe.
    legacy: Arc<Mutex<Legacy>>,
}

#[derive(Default)]
struct Legacy {
    /// Canonical note URL -> (requested URIs to notify with, pin guard).
    subscribed: HashMap<String, (BTreeSet<String>, PinGuard)>,
    forwarding: bool,
}

impl Server {
    pub fn new(tools: Arc<Tools>, http: bool) -> Self {
        Server { tools, http, legacy: Arc::default() }
    }

    fn has(&self, name: &str) -> bool {
        self.tools.enabled().iter().any(|t| t.name == name)
    }

    /// The tools this request may use: over HTTP, limited by its token's scopes.
    fn scoped(&self, context: &RequestContext<RoleServer>) -> Vec<&ToolDef> {
        let scopes = context.extensions.get::<axum::http::request::Parts>().and_then(|p| p.extensions.get::<Scopes>());
        self.tools.enabled().iter().filter(|t| scopes.is_none_or(|s| s.0.contains(&t.group))).collect()
    }

    fn scoped_has(&self, context: &RequestContext<RoleServer>, name: &str) -> bool {
        self.scoped(context).iter().any(|t| t.name == name)
    }

    fn scoped_prompt(&self, context: &RequestContext<RoleServer>) -> bool {
        self.scoped_has(context, "wait_for_change") && self.scoped_has(context, "edit_note")
    }

    /// Unpin what legacy subscriptions pinned (the connection ended).
    pub fn release(&self) {
        let guards = std::mem::take(&mut self.legacy.lock().unwrap().subscribed);
        drop(guards);
    }

    fn server_config(&self, enabled: &[&ToolDef]) -> ServerConfig {
        let has = |name: &str| enabled.iter().any(|t| t.name == name);
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        if has("read_note") {
            // Over HTTP requests have no connection to subscribe on.
            let mut resources = ResourcesCapability::default();
            resources.subscribe = Some(!self.http);
            resources.list_changed = Some(false);
            capabilities.resources = Some(resources);
        }
        if has("wait_for_change") && has("edit_note") {
            capabilities.prompts = Some(PromptsCapability::default());
        }
        if self.tools.channel.is_some() {
            let mut experimental = ExperimentalCapabilities::new();
            experimental.insert("claude/channel".into(), JsonObject::new());
            capabilities.experimental = Some(experimental);
        }
        ServerConfig::new(capabilities)
            .with_protocol_version(self.newest())
            .with_server_info(
                Implementation::new("hedgesync", env!("CARGO_PKG_VERSION"))
                    .with_title("HedgeDoc (hedgesync)")
                    .with_website_url("https://github.com/tionis/hedgesync"),
            )
            .with_instructions(instructions(&self.tools, enabled))
    }

    fn tool(t: &ToolDef) -> Tool {
        let mut annotations = ToolAnnotations::with_title(t.title).read_only(t.annotations.read_only).open_world(true);
        if let Some(d) = t.annotations.destructive {
            annotations = annotations.destructive(d);
        }
        if let Some(i) = t.annotations.idempotent {
            annotations = annotations.idempotent(i);
        }
        let mut tool = Tool::new(t.name, t.description, Arc::clone(&t.input_schema))
            .with_title(t.title)
            .with_annotations(annotations);
        if let Some(o) = &t.output_schema {
            tool = tool.with_raw_output_schema(Arc::clone(o));
        }
        tool
    }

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
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&self.newest()))
    }

    fn get_info(&self) -> ServerConfig {
        let enabled: Vec<&ToolDef> = self.tools.enabled().iter().collect();
        self.server_config(&enabled)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        context.peer.set_peer_info(request.clone());
        let negotiated = self.negotiate_initialize(&request)?;
        Ok(self.server_config(&self.scoped(&context)).with_protocol_version(negotiated.protocol_version))
    }

    async fn discover(&self, context: RequestContext<RoleServer>) -> Result<DiscoverResult, ErrorData> {
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.server_config(&self.scoped(&context)),
        ))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.enabled().iter().find(|t| t.name == name).map(Self::tool)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.scoped(&context).into_iter().map(Self::tool).collect();
        Ok(ListToolsResult::with_all_items(tools))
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
                let Some(token) = progress_token.clone() else { return };
                let mut param = ProgressNotificationParam::new(token, progress as f64).with_message(message);
                if let Some(total) = total {
                    param = param.with_total(total as f64);
                }
                let peer = peer.clone();
                tokio::spawn(async move {
                    let _ = peer.notify_progress(param).await;
                });
            }),
        };
        // Agents see the message and can correct themselves.
        let result = match self.tools.call(tool.name, &args, &run).await {
            Ok(r) => {
                let mut res = CallToolResult::success(vec![ContentBlock::text(r.text)]);
                if tool.output_schema.is_some() {
                    res.structured_content = r.structured;
                }
                res
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.0)]),
        };
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        if !self.scoped_has(&context, "read_note") {
            return Ok(ListResourcesResult::default());
        }
        let notes: Vec<(String, String)> = match self.tools.history(None).await {
            Ok((_, notes)) => notes.into_iter().map(|n| (n.title, n.url)).collect(),
            // No default server or no login: list open notes and any --note allowlist.
            Err(_) => {
                let mut urls: BTreeSet<String> = self.tools.open_notes().await.into_iter().collect();
                if let Some(allowed) = &self.tools.allowed_notes {
                    urls.extend(allowed.iter().cloned());
                }
                urls.into_iter().map(|u| (u.clone(), u)).collect()
            }
        };
        let resources = notes
            .into_iter()
            .take(100)
            .map(|(title, url)| Resource::new(url, title).with_mime_type("text/markdown"))
            .collect();
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let templates = if self.scoped_has(&context, "read_note") {
            vec![ResourceTemplate::new("{+url}", "note")
                .with_title("HedgeDoc note")
                .with_mime_type("text/markdown")
                .with_description(
                    "A note's live Markdown text, by its URL. Subscribe to be told when people change it.",
                )]
        } else {
            Vec::new()
        };
        Ok(ListResourceTemplatesResult::with_all_items(templates))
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
        let mut meta = MetaObject::new();
        meta.0.insert("title".into(), Value::String(title));
        let contents = ResourceContents::text(text, url).with_mime_type("text/markdown").with_meta(meta);
        Ok(ReadResourceResult::new(vec![contents]).into())
    }

    fn accepted_subscription_filter(&self, requested: &SubscriptionFilter) -> Option<SubscriptionFilter> {
        if self.http || !self.has("read_note") {
            return None;
        }
        // Keep the requested URIs verbatim so rmcp's filter intersection matches;
        // invalid or disallowed notes are dropped.
        let notes: Vec<String> = requested
            .resource_subscriptions
            .iter()
            .flatten()
            .filter(|uri| self.tools.note_url(uri).is_ok())
            .cloned()
            .collect();
        let mut builder = SubscriptionFilter::builder();
        if !notes.is_empty() {
            builder = builder.resource_subscriptions(notes);
        }
        Some(builder.build())
    }

    /// A 2026-07-28 subscription: keep its notes open and report their changes.
    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let mut wanted: HashMap<String, Vec<String>> = HashMap::new();
        for uri in context.accepted().resource_subscriptions.iter().flatten() {
            if let Ok(note) = self.tools.note_url(uri) {
                wanted.entry(note.url()).or_default().push(uri.clone());
            }
        }
        let mut changes = self.tools.subscribe_changes();
        let mut _pinned = Vec::new();
        for url in wanted.keys() {
            if let Ok(guard) = self.tools.pin(url).await {
                _pinned.push(guard);
            }
        }
        'listen: loop {
            tokio::select! {
                _ = context.cancelled() => break,
                changed = changes.recv() => match changed {
                    Ok(url) => {
                        if let Some(uris) = wanted.get(&url) {
                            for uri in uris {
                                if context.sink().notify_resource_updated(uri.clone()).await.is_err() {
                                    break 'listen;
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                },
            }
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        if self.http || !self.scoped_has(&context, "read_note") {
            return Err(invalid("Subscriptions need a connection (stdio, or subscriptions/listen)"));
        }
        let url = self.tools.note_url(&request.uri).map_err(|e| invalid(e.0))?.url();
        let needs_pin = {
            let mut legacy = self.legacy.lock().unwrap();
            if let Some((uris, _)) = legacy.subscribed.get_mut(&url) {
                uris.insert(request.uri.clone());
                false
            } else {
                true
            }
        };
        if needs_pin {
            let guard = self.tools.pin(&url).await.map_err(|e| invalid(e.0))?;
            let duplicate = {
                let mut legacy = self.legacy.lock().unwrap();
                match legacy.subscribed.entry(url) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        e.get_mut().0.insert(request.uri);
                        Some(guard)
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert((BTreeSet::from([request.uri]), guard));
                        None
                    }
                }
            };
            drop(duplicate);
        }
        // One forwarder per connection, for the notes it subscribed to.
        let start = !std::mem::replace(&mut self.legacy.lock().unwrap().forwarding, true);
        if start {
            let (legacy, peer, mut changes) =
                (self.legacy.clone(), context.peer.clone(), self.tools.subscribe_changes());
            tokio::spawn(async move {
                'forward: loop {
                    match changes.recv().await {
                        Ok(url) => {
                            let uris: Vec<String> = legacy
                                .lock()
                                .unwrap()
                                .subscribed
                                .get(&url)
                                .map(|(u, _)| u.iter().cloned().collect())
                                .unwrap_or_default();
                            for uri in uris {
                                let param = ResourceUpdatedNotificationParam::new(uri);
                                if peer.notify_resource_updated(param).await.is_err() {
                                    break 'forward;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
                legacy.lock().unwrap().forwarding = false;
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
        let removed = {
            let mut legacy = self.legacy.lock().unwrap();
            let remove_entry = match legacy.subscribed.get_mut(&url) {
                Some((uris, _)) => {
                    if !uris.remove(&request.uri) && request.uri == url {
                        uris.clear();
                    }
                    uris.is_empty()
                }
                None => false,
            };
            if remove_entry {
                legacy.subscribed.remove(&url)
            } else {
                None
            }
        };
        drop(removed);
        Ok(())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let prompts = if self.scoped_prompt(&context) {
            vec![Prompt::new(
                "work_in_note",
                Some(
                    "Stay in a HedgeDoc note and do what people ask for in it, e.g. when they write \"@agent please summarize this\".",
                ),
                Some(vec![
                    PromptArgument::new("url").with_description("The note's URL").with_required(true),
                    PromptArgument::new("mention")
                        .with_description("What people write to address you (default \"@agent\")")
                        .with_required(false),
                ]),
            )
            .with_title("Work with people in a note")]
        } else {
            Vec::new()
        };
        Ok(ListPromptsResult::with_all_items(prompts))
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
        let result = GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)]);
        Ok(result.into())
    }
}
