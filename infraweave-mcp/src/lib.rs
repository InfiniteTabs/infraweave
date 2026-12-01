//! InfraWeave MCP server.
//!
//! Stdio MCP server that exposes the curated `infraweave-tools` registry to
//! IDE clients and coding agents (Claude Code, Codex, Claude Desktop, VS Code, Cline, ...).
//!
//! ```text
//! agent -- stdio JSON-RPC --> infraweave-mcp -- HTTPS+JWT --> internal-api
//!                                    |
//!                                    +-- *.tf in the module directory
//! ```
//!
//! Given a module directory, it also serves the authoring tools, which write its `.tf` files
//! through `stack-compose` just as the builder page does.

use anyhow::{anyhow, Context, Result};
use infraweave_tools::{authoring_tools, registry, ApiClient, Draft, Tool, ToolContext};
use rmcp::{
    handler::server::ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool as McpTool, ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    ErrorData as McpError, ServiceExt,
};
use serde_json::Value;
use stack_compose::ComposeConfig;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Clone, Default)]
pub struct Options {
    /// `None` serves the read tools alone: a tool that can only fail teaches an agent to retry it.
    pub module_dir: Option<PathBuf>,
}

/// Run the MCP server on stdio with the read tools alone.
pub async fn run() -> Result<()> {
    run_with(Options::default()).await
}

/// Run the MCP server on stdio. Blocks until the client disconnects.
pub async fn run_with(options: Options) -> Result<()> {
    eprintln!("=== InfraWeave MCP Server ===");

    let (endpoint, token) = load_endpoint_and_token()?;
    eprintln!("[MCP] api endpoint: {endpoint}");

    let api = ApiClient::new(&endpoint, token).context("could not build API client")?;

    let mut tool_ctx = ToolContext::new(api);
    if let Ok(p) = std::env::var("INFRAWEAVE_DEFAULT_PROJECT") {
        tool_ctx = tool_ctx.with_project(p);
    }
    if let Ok(r) = std::env::var("INFRAWEAVE_DEFAULT_REGION") {
        tool_ctx = tool_ctx.with_region(r);
    }
    if let Ok(e) = std::env::var("INFRAWEAVE_DEFAULT_ENVIRONMENT") {
        tool_ctx = tool_ctx.with_environment(e);
    }
    if let Ok(t) = std::env::var("INFRAWEAVE_DEFAULT_TRACK") {
        tool_ctx = tool_ctx.with_track(t);
    }

    let mut tools = registry();

    // The same registry host the builder page derives, so both write the same `source`.
    if let Some(dir) = &options.module_dir {
        let draft = Draft::in_directory(dir, ComposeConfig::for_api_endpoint(&endpoint))
            .with_context(|| format!("could not open `{}` as a module", dir.display()))?;
        let open: Vec<String> = draft.files().into_iter().map(|file| file.name).collect();
        eprintln!(
            "[MCP] editing {} ({})",
            dir.display(),
            if open.is_empty() {
                "no .tf files yet".to_string()
            } else {
                open.join(", ")
            }
        );
        tool_ctx = tool_ctx.with_draft(draft);
        tools.extend(authoring_tools());
    }

    let writes: BTreeSet<String> = tools
        .iter()
        .filter(|tool| tool.writes())
        .map(|tool| tool.def().name.to_string())
        .collect();

    eprintln!(
        "[MCP] {} tools registered, {} of which write",
        tools.len(),
        writes.len()
    );

    let handler = InfraWeaveServer {
        tool_ctx,
        tools,
        writes,
        editing: options.module_dir.clone(),
    };

    let transport = (tokio::io::stdin(), tokio::io::stdout());
    eprintln!("=== Server Ready ===");

    let running = handler
        .serve(transport)
        .await
        .map_err(|e| anyhow!("MCP server failed to start: {e}"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow!("MCP server exited with error: {e}"))?;
    Ok(())
}

/// Read the InfraWeave API endpoint + JWT from the same locations the CLI uses.
///
/// Order:
///   1. `INFRAWEAVE_API_ENDPOINT` + `INFRAWEAVE_TOKEN` env vars (for ad-hoc / CI use).
///   2. `~/.infraweave/tokens.json` (written by `infraweave login`).
///
/// The token is sent as a bearer to internal-api; project-level authorization
/// there is the single source of truth, so MCP doesn't validate it.
fn load_endpoint_and_token() -> Result<(String, String)> {
    if let (Ok(endpoint), Ok(token)) = (
        std::env::var("INFRAWEAVE_API_ENDPOINT"),
        std::env::var("INFRAWEAVE_TOKEN"),
    ) {
        return Ok((endpoint, token));
    }

    let path = env_utils::config_path::get_token_path()
        .context("could not resolve infraweave config path")?;
    if !path.exists() {
        return Err(anyhow!(
            "no auth configured: run `infraweave login --api-endpoint <url>`, or set \
             INFRAWEAVE_API_ENDPOINT + INFRAWEAVE_TOKEN env vars"
        ));
    }
    let json = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let v: Value = serde_json::from_str(&json).context("tokens.json is not valid JSON")?;

    let endpoint = std::env::var("INFRAWEAVE_API_ENDPOINT")
        .ok()
        .or_else(|| {
            v.get("api_endpoint")
                .and_then(|s| s.as_str())
                .map(String::from)
        })
        .ok_or_else(|| anyhow!("no api_endpoint in tokens.json"))?;
    let token = v
        .get("id_token")
        .and_then(|s| s.as_str())
        .map(String::from)
        .ok_or_else(|| anyhow!("no id_token in tokens.json - re-run `infraweave login`"))?;
    Ok((endpoint, token))
}

struct InfraWeaveServer {
    tool_ctx: ToolContext,
    tools: Vec<Box<dyn Tool>>,
    writes: BTreeSet<String>,
    editing: Option<PathBuf>,
}

impl InfraWeaveServer {
    /// Names the open module: an agent that does not know it is editing one reads the catalog,
    /// describes it, and stops.
    fn instructions(&self) -> String {
        let read = "Curated tools for inspecting InfraWeave modules, stacks, deployments, and \
                    debugging deployment failures. Pass `project`, `region`, `environment`, or \
                    `track` arguments where required.";
        match &self.editing {
            None => read.to_string(),
            Some(dir) => format!(
                "{read}\n\nThis server is also editing the InfraWeave module in `{}`. The \
                 authoring tools write those `.tf` files directly: `add_module_for` adds \
                 published infrastructure from a description of what is wanted, \
                 `set_module_input` wires values between modules, `consolidate_inputs` collapses \
                 several name inputs into one, `declare_output` hands values back, and \
                 `write_module_manifest` makes the module publishable. Every \
                 result ends with what is still wrong and what the module still needs — work \
                 through it rather than reporting it. Building a module involves no project, \
                 region or environment: those are chosen by whoever deploys it.",
                dir.display()
            ),
        }
    }
}

impl ServerHandler for InfraWeaveServer {
    fn get_info(&self) -> ServerConfig {
        // Tools only - the list is fixed at startup, so no `listChanged`.
        let capabilities = ServerCapabilities::builder().enable_tools().build();

        InitializeResult::new(capabilities)
            .with_protocol_version(ProtocolVersion::default())
            .with_server_info(
                Implementation::new("infraweave-mcp", env!("CARGO_PKG_VERSION"))
                    .with_title("InfraWeave"),
            )
            .with_instructions(self.instructions())
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }
        Ok(self.get_info())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self
            .tools
            .iter()
            .map(|t| {
                let def = t.def();
                // ToolDef.input_schema is a JSON object (`{"type":"object", ...}`).
                // rmcp wants it as a JsonObject (serde_json::Map<String, Value>).
                let schema = def.input_schema.as_object().cloned().unwrap_or_default();
                // Clients skip the confirmation prompt for a read-only tool.
                let writes = self.writes.contains(def.name);
                McpTool::new(def.name, def.description, schema)
                    .with_annotations(ToolAnnotations::new().read_only(!writes))
            })
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let Some(tool) = self
            .tools
            .iter()
            .find(|t| t.def().name == request.name.as_ref())
        else {
            return Err(McpError::invalid_params(
                format!("unknown tool `{}`", request.name),
                None,
            ));
        };

        let args = request
            .arguments
            .map(Value::Object)
            .unwrap_or(Value::Object(Default::default()));

        let result = match tool.execute(&self.tool_ctx, args).await {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        };
        Ok(result.into())
    }
}
