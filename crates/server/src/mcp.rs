//! MCP tools over the server's vault.
//!
//! Every write goes through the same [`Store`](crate::Store) as the sync API,
//! so connected daemons pick it up right away and `revert_note` can undo it.

use obsidian_agent_core::{Base, FileEntry, VaultPath};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::Instrument as _;

use crate::AppState;
use crate::store::WriteOutcome;
use crate::telemetry::HttpContext;

/// Device name recorded in the change log for edits made through MCP.
pub const MCP_DEVICE: &str = "mcp";

const INSTRUCTIONS: &str = "Tools for an Obsidian vault of Markdown notes. Paths are relative to the \
vault root and use '/' (for example 'Daily/2026-12-17.md'). Notes link to each other with \
[[wikilinks]] and may start with YAML frontmatter. Prefer edit_note or append_note over \
write_note for existing notes, and pass expected_hash to write_note when replacing a note you \
read, so you don't overwrite edits made in the meantime. Every change is versioned: \
note_history and revert_note can undo it. CSS snippets go in '.obsidian/snippets/<name>.css' \
and sync to the user's devices, where the user turns each on under Settings, Appearance, CSS \
snippets. Other files under '.obsidian/' reach only desktop clients that opt in.";

type ToolResult = Result<CallToolResult, String>;

#[expect(
    clippy::unnecessary_wraps,
    reason = "every tool returns ToolResult; this keeps call sites to `text(...)`"
)]
fn text(s: impl Into<String>) -> ToolResult {
    Ok(CallToolResult::success(vec![ContentBlock::text(s.into())]))
}

fn path(raw: &str) -> Result<VaultPath, String> {
    VaultPath::new(raw).map_err(|e| e.to_string())
}

fn format_time(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

fn describe(entry: &FileEntry) -> String {
    let what = if entry.is_deleted() {
        "deleted"
    } else {
        "written"
    };
    format!(
        "rev {} | {} | {} | {} by {}",
        entry.rev,
        format_time(entry.modified),
        entry.path,
        what,
        entry.device
    )
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    /// Only list files inside this folder. Omit for the whole vault.
    pub folder: Option<String>,
    /// Include non-Markdown files such as images and PDFs. Default false.
    pub include_attachments: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PathArgs {
    /// Path of the note, relative to the vault root.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteArgs {
    /// Path of the note, relative to the vault root. Folders are created as needed.
    pub path: String,
    /// Full new content of the note.
    pub content: String,
    /// The hash `read_note` returned. When given, the write fails if the note
    /// changed since. Use "absent" to only create a new note.
    pub expected_hash: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AppendArgs {
    /// Path of the note. Created if missing.
    pub path: String,
    /// Text to add at the end of the note.
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditArgs {
    /// Path of the note.
    pub path: String,
    /// Exact text to replace. Must occur exactly once in the note.
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MoveArgs {
    /// Current path.
    pub from: String,
    /// New path. Must not exist yet.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Text to look for, case-insensitive.
    pub query: String,
    /// Only search inside this folder.
    pub folder: Option<String>,
    /// Maximum number of matching lines to return. Default 50.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecentArgs {
    /// Number of changes to return. Default 20.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryArgs {
    /// Path of the note.
    pub path: String,
    /// Number of versions to return. Default 20.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RevertArgs {
    /// Path of the note.
    pub path: String,
    /// Revision to restore, from `note_history`.
    pub rev: u64,
}

#[derive(Clone)]
pub struct VaultTools {
    state: AppState,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for VaultTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultTools").finish_non_exhaustive()
    }
}

impl VaultTools {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    async fn read_text(&self, p: VaultPath) -> Result<Option<(FileEntry, String)>, String> {
        let found = self
            .state
            .with_store(move |s| s.read(&p))
            .await
            .map_err(|e| format!("{e:#}"))?;
        match found {
            None => Ok(None),
            Some((entry, bytes)) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not a text file", entry.path))?;
                Ok(Some((entry, text)))
            }
        }
    }

    async fn write(
        &self,
        p: VaultPath,
        content: String,
        base: Base,
    ) -> Result<WriteOutcome, String> {
        let outcome = self
            .state
            .with_store(move |s| s.write(&p, content.as_bytes(), &base, MCP_DEVICE))
            .await
            .map_err(|e| format!("{e:#}"))?;
        if let WriteOutcome::Written(entry) = &outcome {
            self.state.notify(entry.rev);
        }
        Ok(outcome)
    }

    /// Read-modify-write with a few retries if a daemon writes in between.
    async fn update<F>(&self, p: VaultPath, mut change: F) -> ToolResult
    where
        F: FnMut(Option<&str>) -> Result<String, String>,
    {
        for _ in 0..3 {
            let current = self.read_text(p.clone()).await?;
            let base = Base::from_hash(current.as_ref().and_then(|(e, _)| e.hash.as_deref()));
            let new = change(current.as_ref().map(|(_, t)| t.as_str()))?;
            match self.write(p.clone(), new, base).await? {
                WriteOutcome::Written(e) | WriteOutcome::Unchanged(e) => {
                    return text(format!(
                        "Saved {} (rev {}, hash {})",
                        e.path,
                        e.rev,
                        e.hash.unwrap_or_default()
                    ));
                }
                WriteOutcome::Conflict(_) => {}
            }
        }
        Err(format!("{p} kept changing while saving; try again"))
    }
}

#[tool_router]
impl VaultTools {
    #[tool(
        description = "List notes in the vault or in one folder, with size and last change time."
    )]
    async fn list_notes(&self, Parameters(args): Parameters<ListArgs>) -> ToolResult {
        let folder = args.folder.clone();
        let entries = self
            .state
            .with_store(move |s| s.list(folder.as_deref()))
            .await
            .map_err(|e| format!("{e:#}"))?;
        let all = args.include_attachments.unwrap_or(false);
        let lines: Vec<String> = entries
            .iter()
            .filter(|e| all || e.path.extension().as_deref() == Some("md"))
            .map(|e| format!("{}\t{} B\t{}", e.path, e.size, format_time(e.modified)))
            .collect();
        if lines.is_empty() {
            return text("No notes found.");
        }
        text(format!("{} files\n{}", lines.len(), lines.join("\n")))
    }

    #[tool(
        description = "Read a note. Returns its content, then a line with its hash and revision."
    )]
    async fn read_note(&self, Parameters(args): Parameters<PathArgs>) -> ToolResult {
        let p = path(&args.path)?;
        match self.read_text(p).await? {
            None => Err(format!("{} does not exist", args.path)),
            Some((entry, content)) => Ok(CallToolResult::success(vec![
                ContentBlock::text(content),
                ContentBlock::text(format!(
                    "path: {} | hash: {} | rev: {} | modified: {}",
                    entry.path,
                    entry.hash.unwrap_or_default(),
                    entry.rev,
                    format_time(entry.modified)
                )),
            ])),
        }
    }

    #[tool(description = "Create a note or replace its whole content.")]
    async fn write_note(&self, Parameters(args): Parameters<WriteArgs>) -> ToolResult {
        let p = path(&args.path)?;
        let base = match args.expected_hash.as_deref() {
            None => Base::Any,
            Some(h) => Base::from_header(Some(h)),
        };
        match self.write(p, args.content, base).await? {
            WriteOutcome::Written(e) | WriteOutcome::Unchanged(e) => text(format!(
                "Saved {} (rev {}, hash {})",
                e.path,
                e.rev,
                e.hash.unwrap_or_default()
            )),
            WriteOutcome::Conflict(current) => Err(match current.hash {
                Some(h) => format!(
                    "{} changed since you read it (now hash {h}, rev {}). Read it again and retry.",
                    current.path, current.rev
                ),
                None => format!("{} does not exist", current.path),
            }),
        }
    }

    #[tool(description = "Append text to the end of a note, creating it if missing.")]
    async fn append_note(&self, Parameters(args): Parameters<AppendArgs>) -> ToolResult {
        let p = path(&args.path)?;
        self.update(p, |current| {
            let mut out = current.unwrap_or_default().to_string();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&args.content);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            Ok(out)
        })
        .await
    }

    #[tool(description = "Replace one exact, unique piece of text in a note.")]
    async fn edit_note(&self, Parameters(args): Parameters<EditArgs>) -> ToolResult {
        let p = path(&args.path)?;
        if args.old_text.is_empty() {
            return Err("old_text must not be empty".into());
        }
        self.update(p, |current| {
            let current = current.ok_or_else(|| format!("{} does not exist", args.path))?;
            match current.matches(&args.old_text).count() {
                1 => Ok(current.replacen(&args.old_text, &args.new_text, 1)),
                0 => Err("old_text not found in the note".into()),
                n => Err(format!("old_text occurs {n} times; include more context")),
            }
        })
        .await
    }

    #[tool(description = "Move or rename a note. Does not rewrite links to it.")]
    async fn move_note(&self, Parameters(args): Parameters<MoveArgs>) -> ToolResult {
        let from = path(&args.from)?;
        let to = path(&args.to)?;
        let outcome = self
            .state
            .with_store(move |s| {
                let Some((entry, bytes)) = s.read(&from)? else {
                    anyhow::bail!("{from} does not exist");
                };
                match s.write(&to, &bytes, &Base::Absent, MCP_DEVICE)? {
                    WriteOutcome::Written(_) => {}
                    _ => anyhow::bail!("{to} already exists"),
                }
                s.delete(&from, &Base::from_hash(entry.hash.as_deref()), MCP_DEVICE)
            })
            .await
            .map_err(|e| format!("{e:#}"))?;
        self.state.notify(outcome.entry().rev);
        text(format!("Moved {} to {}", args.from, args.to))
    }

    #[tool(description = "Delete a note. It can be restored with revert_note.")]
    async fn delete_note(&self, Parameters(args): Parameters<PathArgs>) -> ToolResult {
        let p = path(&args.path)?;
        let outcome = self
            .state
            .with_store(move |s| s.delete(&p, &Base::Any, MCP_DEVICE))
            .await
            .map_err(|e| format!("{e:#}"))?;
        match outcome {
            WriteOutcome::Written(e) => {
                self.state.notify(e.rev);
                text(format!("Deleted {} (rev {})", e.path, e.rev))
            }
            _ => Err(format!("{} does not exist", args.path)),
        }
    }

    #[tool(
        description = "Search note contents for text (case-insensitive). Returns matching lines as path:line: text."
    )]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> ToolResult {
        let needle = args.query.to_lowercase();
        if needle.is_empty() {
            return Err("query must not be empty".into());
        }
        let limit = args.limit.unwrap_or(50).clamp(1, 500);
        let folder = args.folder.clone();
        let hits = self
            .state
            .with_store(move |s| {
                let mut hits = Vec::new();
                for entry in s.list(folder.as_deref())? {
                    if !entry.path.is_text() {
                        continue;
                    }
                    let Some(hash) = &entry.hash else { continue };
                    let Ok(text) = String::from_utf8(s.read_blob(hash)?) else {
                        continue;
                    };
                    let name_hit = entry.path.as_str().to_lowercase().contains(&needle);
                    if name_hit {
                        hits.push(format!("{}: (file name matches)", entry.path));
                    }
                    for (i, line) in text.lines().enumerate() {
                        if line.to_lowercase().contains(&needle) {
                            let line: String = line.trim().chars().take(240).collect();
                            hits.push(format!("{}:{}: {}", entry.path, i + 1, line));
                            if hits.len() >= limit {
                                return Ok(hits);
                            }
                        }
                    }
                }
                Ok(hits)
            })
            .await
            .map_err(|e| format!("{e:#}"))?;
        if hits.is_empty() {
            return text(format!("No matches for '{}'.", args.query));
        }
        text(hits.join("\n"))
    }

    #[tool(description = "Show the most recent changes across the vault, newest first.")]
    async fn recent_changes(&self, Parameters(args): Parameters<RecentArgs>) -> ToolResult {
        let limit = args.limit.unwrap_or(20).clamp(1, 500);
        let log = self
            .state
            .with_store(move |s| s.log(None, limit))
            .await
            .map_err(|e| format!("{e:#}"))?;
        text(log.iter().map(describe).collect::<Vec<_>>().join("\n"))
    }

    #[tool(description = "Show the version history of one note, newest first.")]
    async fn note_history(&self, Parameters(args): Parameters<HistoryArgs>) -> ToolResult {
        let p = path(&args.path)?;
        let limit = args.limit.unwrap_or(20).clamp(1, 500);
        let log = self
            .state
            .with_store(move |s| s.log(Some(&p), limit))
            .await
            .map_err(|e| format!("{e:#}"))?;
        if log.is_empty() {
            return Err(format!("{} has no history", args.path));
        }
        text(log.iter().map(describe).collect::<Vec<_>>().join("\n"))
    }

    #[tool(
        description = "Restore a note to an earlier revision from note_history. Also undeletes."
    )]
    async fn revert_note(&self, Parameters(args): Parameters<RevertArgs>) -> ToolResult {
        let p = path(&args.path)?;
        let rev = args.rev;
        let outcome = self
            .state
            .with_store(move |s| s.revert(&p, rev, MCP_DEVICE))
            .await
            .map_err(|e| format!("{e:#}"))?;
        if let WriteOutcome::Written(e) = &outcome {
            self.state.notify(e.rev);
        }
        text(format!(
            "Restored {} to rev {} (now {})",
            args.path,
            args.rev,
            describe(outcome.entry())
        ))
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "rmcp's tool_handler macro generates async fns without awaits"
)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for VaultTools {
    /// The router's dispatch, in a span with the call's duration recorded.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // An unknown name would add a metric series per typo.
        let tool = if self.tool_router.has_route(&request.name) {
            request.name.to_string()
        } else {
            "_OTHER".to_owned()
        };
        let http = context.extensions.get::<axum::http::request::Parts>();
        let session = http
            .and_then(|p| p.headers.get("mcp-session-id"))
            .and_then(|v| v.to_str().ok());
        let parent = http.and_then(|p| p.extensions.get::<HttpContext>());
        let call = self.state.metrics.tool_call(&tool, session, parent);
        let span = call.span();
        let result = self
            .tool_router
            .call(ToolCallContext::new(self, request, context))
            .instrument(span)
            .await;
        match &result {
            Err(e) => call.finish(Some(&e.code.0.to_string())),
            Ok(CallToolResponse::Complete(r)) if r.is_error == Some(true) => {
                call.finish(Some("tool_error"));
            }
            Ok(_) => call.finish(None),
        }
        result
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("obsidian-agent", env!("CARGO_PKG_VERSION"))
                    .with_title("Obsidian Agent")
                    .with_description(
                        "Read, search and edit the notes of an Obsidian vault, with every \
                         change versioned",
                    )
                    .with_website_url("https://github.com/sukovanej/obsidian-agent"),
            )
            .with_instructions(INSTRUCTIONS)
    }
}
