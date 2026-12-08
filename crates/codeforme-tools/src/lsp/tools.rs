//! The four tools. Each takes a file and, where it matters, a position given the way the
//! model reasons about code: a 1-based line and either a 1-based column or a symbol name
//! on that line. Results are `path:line:col` with the source line, paths relative to the
//! workspace.

use super::Lsp;
use crate::limits::cap_output;
use crate::walk::{MAX_SCAN_FILE_BYTES, Target, Visibility, clamp_results, shown};
use async_trait::async_trait;
use codeforme_core::{CancellationToken, Tool, ToolContext, ToolError, ToolOutput, clip, plural};
use codeforme_lsp::position::{
    self, Encoding, Lines, PositionError, Target as At, from_character, to_character,
};
use codeforme_lsp::{
    Diagnostic, DiagnosticSeverity, Location, LspError, Position, Server, Uri, uri_to_path,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

pub const DEFAULT_MAX_RESULTS: usize = 100;
pub const MAX_MAX_RESULTS: usize = 500;
/// Most definitions listed (a symbol rarely has more than a few).
const MAX_DEFINITIONS: usize = 20;
/// Most files `lsp_diagnostics` checks in one call without a `path`.
const MAX_FILES: usize = 20;
/// Longest source line shown beside a location.
const SOURCE_LINE_CHARS: usize = 160;
const OUTSIDE_NOTE: &str = "(outside the workspace)";

type Fut<T> = Pin<Box<dyn Future<Output = Result<T, LspError>> + Send>>;
type Op<T> = Arc<dyn Fn(Arc<Server>, Uri, Position, CancellationToken) -> Fut<T> + Send + Sync>;

fn failed(e: LspError) -> ToolError {
    ToolError::Failed(e.to_string())
}

/// Where in a file, as the model says it. The input of the tools that need a position.
macro_rules! position_input {
    ($name:ident $(, $field:ident : $ty:ty)*) => {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct $name {
            path: String,
            line: usize,
            column: Option<usize>,
            symbol: Option<String>,
            occurrence: Option<usize>,
            $($field: $ty,)*
        }

        impl $name {
            fn at(&self) -> At<'_> {
                At {
                    column: self.column,
                    symbol: self.symbol.as_deref(),
                    occurrence: self.occurrence,
                }
            }
        }
    };
}

position_input!(PlainInput);
position_input!(ReferencesInput, include_declaration: Option<bool>, max_results: Option<usize>);

/// The `properties` shared by the tools that need a position, with `extra` added.
fn position_schema(extra: Value) -> Value {
    let mut props = json!({
        "path": {"type": "string", "description": "File, relative to the workspace root."},
        "line": {"type": "integer", "minimum": 1, "description": "1-based line number."},
        "column": {"type": "integer", "minimum": 1, "description": "1-based column in characters (not bytes). Give this or `symbol`."},
        "symbol": {"type": "string", "description": "A name on that line; the position is where it starts. Easier than counting columns. Give this or `column`."},
        "occurrence": {"type": "integer", "minimum": 1, "description": "With `symbol`: which occurrence of the name on the line (default 1)."}
    });
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    json!({
        "type": "object",
        "properties": props,
        "required": ["path", "line"],
        "additionalProperties": false
    })
}

/// A position resolved against the text the server was given.
struct Spot {
    position: Position,
    /// 1-based, in characters.
    column: usize,
}

fn spot(text: &str, line: usize, at: At<'_>, enc: Encoding) -> Result<Spot, PositionError> {
    let (column, line_text) = position::resolve(text, line, at)?;
    // `resolve` kept the column inside the line
    let character = to_character(line_text, column, enc).unwrap_or(0);
    Ok(Spot {
        position: Position::new((line - 1) as u32, character),
        column,
    })
}

/// What a query on a position brought back.
struct Queried<T> {
    value: T,
    /// The text the server had when it answered.
    text: String,
    encoding: Encoding,
    spot: Spot,
}

/// Resolve the position in the file on disk, make sure the server has that text, and run
/// `op` there. The server is started on first use and restarted once if it dies.
async fn query<T: Send + 'static>(
    lsp: &Lsp,
    ctx: &ToolContext,
    file: &Target,
    line: usize,
    at: At<'_>,
    op: Op<T>,
) -> Result<Queried<T>, ToolError> {
    if file.base.is_dir() {
        return Err(ToolError::InvalidInput(
            "path must be a file, not a directory".into(),
        ));
    }
    let manager = lsp.manager(&ctx.workspace_root)?;
    let base = file.base.clone();
    let (column, symbol, occurrence) = (at.column, at.symbol.map(str::to_string), at.occurrence);
    let cancel = ctx.cancel.clone();
    let outcome = manager
        .with_server(&file.base, &ctx.cancel, move |server| {
            let (base, symbol, cancel, op) =
                (base.clone(), symbol.clone(), cancel.clone(), op.clone());
            async move {
                let synced = server.sync(&base).await?;
                let encoding = server.encoding();
                let at = At {
                    column,
                    symbol: symbol.as_deref(),
                    occurrence,
                };
                let spot = match spot(&synced.text, line, at, encoding) {
                    Ok(s) => s,
                    Err(e) => return Ok(Err(e)),
                };
                let value = op(server, synced.uri, spot.position, cancel).await?;
                Ok(Ok(Queried {
                    value,
                    text: synced.text,
                    encoding,
                    spot,
                }))
            }
        })
        .await
        .map_err(failed)?;
    outcome.map_err(|e| ToolError::InvalidInput(e.to_string()))
}

/// Shows locations as `path:line:col: source line`.
pub(super) struct Shower<'a> {
    root: &'a Path,
    vis: &'a Visibility,
    encoding: Encoding,
    /// Text of the files read so far (`None` for one that cannot be read).
    texts: HashMap<PathBuf, Option<String>>,
}

/// What a path the server named is to the workspace.
enum Place {
    Outside,
    /// A permission rule hides it.
    Hidden,
    Inside {
        /// Workspace-relative, `/`-separated, after resolving links.
        rel: String,
        canonical: PathBuf,
    },
}

/// `path` with `.` and `..` components folded away, without touching the file system.
fn lexically_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// One location, ready to sort and print.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Shown {
    path: String,
    line: u32,
    column: usize,
    source: String,
    outside: bool,
}

impl Shown {
    pub(super) fn render(&self) -> String {
        let mut s = format!("{}:{}:{}", self.path, self.line, self.column);
        if self.outside {
            let _ = write!(s, " {OUTSIDE_NOTE}");
        } else if !self.source.is_empty() {
            let _ = write!(s, ": {}", self.source);
        }
        s
    }
}

impl<'a> Shower<'a> {
    pub(super) fn new(root: &'a Path, vis: &'a Visibility, encoding: Encoding) -> Shower<'a> {
        Shower {
            root,
            vis,
            encoding,
            texts: HashMap::new(),
        }
    }

    fn with_text(mut self, path: &Path, text: &str) -> Shower<'a> {
        self.texts
            .insert(path.to_path_buf(), Some(text.to_string()));
        self
    }

    fn text(&mut self, path: &Path) -> Option<&str> {
        self.texts
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let small = std::fs::metadata(path).is_ok_and(|m| m.len() <= MAX_SCAN_FILE_BYTES);
                small
                    .then(|| std::fs::read(path).ok())
                    .flatten()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })
            .as_deref()
    }

    /// Where a file the server named really is. The path comes from the server, so `..`
    /// and symlinks are resolved first: a link inside the workspace to a file outside is
    /// outside, and a path under a denied directory is hidden however it is spelled.
    fn place(&self, path: &Path) -> Place {
        let lexical = lexically_clean(path);
        let canonical = path.canonicalize().unwrap_or_else(|_| lexical.clone());
        let Ok(inside) = canonical.strip_prefix(self.root) else {
            return Place::Outside;
        };
        let rel = shown(self.root, &self.root.join(inside));
        // a rule written against the link's own name counts too
        let named = lexical
            .strip_prefix(self.root)
            .map(|r| shown(self.root, &self.root.join(r)));
        if self.vis.hide_rel(&rel) || named.is_ok_and(|n| self.vis.hide_rel(&n)) {
            return Place::Hidden;
        }
        Place::Inside { rel, canonical }
    }

    /// Whether a permission rule hides the file at `path`.
    pub(super) fn is_hidden(&self, path: &Path) -> bool {
        matches!(self.place(path), Place::Hidden)
    }

    /// `None` when a permission rule hides the file.
    pub(super) fn show(&mut self, path: &Path, start: Position) -> Option<Shown> {
        let line = start.line + 1;
        let (rel, canonical) = match self.place(path) {
            Place::Hidden => return None,
            // a dependency or the standard library: where, but not what (the file is not
            // the workspace's to read)
            Place::Outside => {
                return Some(Shown {
                    path: path.display().to_string(),
                    line,
                    column: start.character as usize + 1,
                    source: String::new(),
                    outside: true,
                });
            }
            Place::Inside { rel, canonical } => (rel, canonical),
        };
        let encoding = self.encoding;
        let (column, source) = match self.text(&canonical) {
            Some(text) => {
                let line_text = Lines::new(text).get(start.line as usize).unwrap_or("");
                (
                    from_character(line_text, start.character, encoding),
                    clip(line_text.trim(), SOURCE_LINE_CHARS),
                )
            }
            None => (start.character as usize + 1, String::new()),
        };
        Some(Shown {
            path: rel,
            line,
            column,
            source,
            outside: false,
        })
    }

    fn locations(&mut self, locations: &[Location]) -> Vec<Shown> {
        let mut out: Vec<Shown> = locations
            .iter()
            .filter_map(|l| match uri_to_path(&l.uri) {
                Some(path) => self.show(&path, l.range.start),
                None => Some(Shown {
                    path: l.uri.as_str().to_string(),
                    line: l.range.start.line + 1,
                    column: l.range.start.character as usize + 1,
                    source: String::new(),
                    outside: true,
                }),
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// What was asked, for messages: `path:line:col` and the symbol if one was named.
fn asked(input_path: &str, line: usize, spot: &Spot, symbol: Option<&str>) -> String {
    match symbol {
        Some(s) => format!("`{s}` at {input_path}:{line}:{}", spot.column),
        None => format!("{input_path}:{line}:{}", spot.column),
    }
}

/// The lines every result carries when the sandbox could not be applied to the servers.
fn notes(lsp: &Lsp) -> String {
    lsp.notes().iter().map(|n| format!("{n}\n")).collect()
}

pub struct LspDefinition {
    lsp: Lsp,
}

impl LspDefinition {
    pub fn new(lsp: Lsp) -> LspDefinition {
        LspDefinition { lsp }
    }
}

#[async_trait]
impl Tool for LspDefinition {
    fn name(&self) -> &str {
        "lsp_definition"
    }

    fn description(&self) -> &str {
        concat!(
            "Find where the symbol at a position is defined, using the language server (it understands imports, ",
            "traits, macros and types, which grep cannot). Give `path`, `line` and either `symbol` (a name on that ",
            "line) or `column`. Returns `path:line:col: source line` for each definition; paths outside the ",
            "workspace (dependencies, the standard library) are shown without source. Use it instead of ",
            "searching by name when several things share a name. ",
            "This starts the language server for the file's language on first use (rust-analyzer, pyright, ",
            "typescript-language-server, gopls, clangd by default, or what [lsp.<name>] configures). A language ",
            "server runs the project's own code (build scripts, proc macros, plugins) in the shell sandbox, so ",
            "these tools ask for permission like `lint`. The server may still be indexing; a query waits for it ",
            "for a while."
        )
    }

    fn input_schema(&self) -> Value {
        position_schema(json!({}))
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: PlainInput = ToolError::parse_input(input)?;
        let file = Target::resolve(ctx, Some(&input.path))?;
        let op: Op<Vec<Location>> = Arc::new(|server, uri, pos, cancel| {
            Box::pin(async move { server.definition(&uri, pos, &cancel).await })
        });
        let q = query(&self.lsp, ctx, &file, input.line, input.at(), op).await?;
        let mut shower =
            Shower::new(&file.root, &file.vis, q.encoding).with_text(&file.base, &q.text);
        let found = shower.locations(&q.value);
        let what = asked(&input.path, input.line, &q.spot, input.symbol.as_deref());
        let mut out = notes(&self.lsp);
        if found.is_empty() {
            let _ = writeln!(
                out,
                "no definition found for {what}. It may be defined by a macro, or the server may still be \
                 indexing; try lsp_hover, or search with grep or find_symbol."
            );
        } else {
            for s in found.iter().take(MAX_DEFINITIONS) {
                let _ = writeln!(out, "{}", s.render());
            }
            if found.len() > MAX_DEFINITIONS {
                let _ = writeln!(
                    out,
                    "[{} more definitions not shown]",
                    found.len() - MAX_DEFINITIONS
                );
            }
        }
        out.push_str(&file.vis.note());
        Ok(ToolOutput::text(cap_output(
            out,
            "ask about a more specific symbol",
        )))
    }
}

pub struct LspReferences {
    lsp: Lsp,
}

impl LspReferences {
    pub fn new(lsp: Lsp) -> LspReferences {
        LspReferences { lsp }
    }
}

#[async_trait]
impl Tool for LspReferences {
    fn name(&self) -> &str {
        "lsp_references"
    }

    fn description(&self) -> &str {
        concat!(
            "Find every use of the symbol at a position, using the language server: the references that ",
            "resolve to the same definition, not every occurrence of the name (so it is the tool for \"what ",
            "calls this\" and \"is this safe to rename\"). Give `path`, `line` and either `symbol` or `column`. ",
            "Returns a count, then `path:line:col: source line` sorted by file and line. ",
            "This starts the language server for the file's language on first use. A language server runs the ",
            "project's own code (build scripts, proc macros, plugins) in the shell sandbox, so these tools ask ",
            "for permission like `lint`. The server may still be indexing; a query waits for it for a while."
        )
    }

    fn input_schema(&self) -> Value {
        position_schema(json!({
            "include_declaration": {"type": "boolean", "description": "Include the definition itself among the results (default true)."},
            "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum references to list (default {DEFAULT_MAX_RESULTS}).")}
        }))
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: ReferencesInput = ToolError::parse_input(input)?;
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let declaration = input.include_declaration.unwrap_or(true);
        let file = Target::resolve(ctx, Some(&input.path))?;
        let op: Op<Vec<Location>> = Arc::new(move |server, uri, pos, cancel| {
            Box::pin(async move { server.references(&uri, pos, declaration, &cancel).await })
        });
        let q = query(&self.lsp, ctx, &file, input.line, input.at(), op).await?;
        let mut shower =
            Shower::new(&file.root, &file.vis, q.encoding).with_text(&file.base, &q.text);
        let found = shower.locations(&q.value);
        let what = asked(&input.path, input.line, &q.spot, input.symbol.as_deref());
        let mut out = notes(&self.lsp);
        if found.is_empty() {
            let _ = writeln!(
                out,
                "no references found for {what}. The server may still be indexing; try again, or search with grep."
            );
        } else {
            let files: BTreeSet<&str> = found.iter().map(|s| s.path.as_str()).collect();
            let _ = writeln!(
                out,
                "{} reference{} to {what} in {} file{}",
                found.len(),
                plural(found.len()),
                files.len(),
                plural(files.len())
            );
            for s in found.iter().take(limit) {
                let _ = writeln!(out, "{}", s.render());
            }
            if found.len() > limit {
                let _ = writeln!(
                    out,
                    "[{} more references not shown; raise max_results or narrow the question]",
                    found.len() - limit
                );
            }
        }
        out.push_str(&file.vis.note());
        Ok(ToolOutput::text(cap_output(out, "lower max_results")))
    }
}

pub struct LspHover {
    lsp: Lsp,
}

impl LspHover {
    pub fn new(lsp: Lsp) -> LspHover {
        LspHover { lsp }
    }
}

#[async_trait]
impl Tool for LspHover {
    fn name(&self) -> &str {
        "lsp_hover"
    }

    fn description(&self) -> &str {
        concat!(
            "Show the type and documentation of the symbol at a position, as the language server reports it ",
            "(the inferred type of a variable, the signature of a function, the doc comment). Give `path`, ",
            "`line` and either `symbol` or `column`. Use it to learn a type without reading the file it is ",
            "defined in. ",
            "This starts the language server for the file's language on first use. A language server runs the ",
            "project's own code (build scripts, proc macros, plugins) in the shell sandbox, so these tools ask ",
            "for permission like `lint`. The server may still be indexing; a query waits for it for a while."
        )
    }

    fn input_schema(&self) -> Value {
        position_schema(json!({}))
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: PlainInput = ToolError::parse_input(input)?;
        let file = Target::resolve(ctx, Some(&input.path))?;
        // The hover text quotes the definition, which may be in a file a rule hides; where
        // it is comes from a second question, and a failure to answer it does not stop
        // the hover.
        let op: Op<(Option<String>, Vec<Location>)> = Arc::new(|server, uri, pos, cancel| {
            Box::pin(async move {
                let text = server.hover(&uri, pos, &cancel).await?;
                let defined = if text.is_some() && server.capabilities().definition {
                    server
                        .definition(&uri, pos, &cancel)
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok((text, defined))
            })
        });
        let q = query(&self.lsp, ctx, &file, input.line, input.at(), op).await?;
        let what = asked(&input.path, input.line, &q.spot, input.symbol.as_deref());
        let mut out = notes(&self.lsp);
        let (text, defined) = &q.value;
        let shower = Shower::new(&file.root, &file.vis, q.encoding);
        let withheld = defined
            .iter()
            .filter_map(|l| uri_to_path(&l.uri))
            .any(|p| shower.is_hidden(&p));
        match text {
            Some(_) if withheld => {
                let _ = writeln!(
                    out,
                    "hover text for {what} withheld: it comes from a file hidden by permission rules."
                );
            }
            Some(text) => {
                let _ = write!(out, "{what}:\n{text}\n");
            }
            None => {
                let _ = writeln!(
                    out,
                    "no hover information for {what}. Nothing there, or the server may still be indexing."
                );
            }
        }
        out.push_str(&file.vis.note());
        Ok(ToolOutput::text(cap_output(
            out,
            "ask about a smaller symbol",
        )))
    }
}

pub struct LspDiagnostics {
    lsp: Lsp,
}

impl LspDiagnostics {
    pub fn new(lsp: Lsp) -> LspDiagnostics {
        LspDiagnostics { lsp }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticsInput {
    path: Option<String>,
    errors_only: Option<bool>,
    max_results: Option<usize>,
}

fn severity_rank(s: Option<DiagnosticSeverity>) -> (u8, &'static str) {
    match s {
        Some(DiagnosticSeverity::ERROR) | None => (0, "error"),
        Some(DiagnosticSeverity::WARNING) => (1, "warning"),
        Some(DiagnosticSeverity::INFORMATION) => (2, "info"),
        _ => (3, "hint"),
    }
}

/// One diagnostic, ready to sort and print.
struct Found {
    rank: u8,
    severity: &'static str,
    path: String,
    line: u32,
    column: usize,
    origin: String,
    message: String,
}

impl Found {
    fn render(&self) -> String {
        format!(
            "{}:{}:{} {}{} {}",
            self.path, self.line, self.column, self.severity, self.origin, self.message
        )
    }
}

/// ` [source/code]`, with whichever of the two the server gave.
fn origin_of(d: &Diagnostic) -> String {
    let code = d.code.as_ref().map(|c| match c {
        codeforme_lsp::NumberOrString::Number(n) => n.to_string(),
        codeforme_lsp::NumberOrString::String(s) => s.clone(),
    });
    match (d.source.as_deref(), code) {
        (Some(s), Some(c)) => format!(" [{s}/{c}]"),
        (Some(s), None) => format!(" [{s}]"),
        (None, Some(c)) => format!(" [{c}]"),
        (None, None) => String::new(),
    }
}

#[async_trait]
impl Tool for LspDiagnostics {
    fn name(&self) -> &str {
        "lsp_diagnostics"
    }

    fn description(&self) -> &str {
        concat!(
            "List the errors and warnings the language server reports for a file, as `path:line:col severity ",
            "[source/code] message`, errors first. These come from the compiler or type checker behind the ",
            "server, with the file's current text, including edits you just made. Without `path`, checks the ",
            "files you changed this session and the ones already open in a server (at most 20). The server ",
            "publishes diagnostics asynchronously; the tool waits briefly for them to settle, and says so when ",
            "none arrived (the server may still be indexing: ask again). Cheaper than `lint` for a quick check, ",
            "but covers only what the server analyses. ",
            "This starts the language server for the file's language on first use. A language server runs the ",
            "project's own code (build scripts, proc macros, plugins) in the shell sandbox, so these tools ask ",
            "for permission like `lint`."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to check, relative to the workspace root (default: the files changed this session and those open in a server)."},
                "errors_only": {"type": "boolean", "description": "List only errors (default false)."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum diagnostics to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: DiagnosticsInput = ToolError::parse_input(input)?;
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let errors_only = input.errors_only.unwrap_or(false);
        let target = Target::resolve(ctx, input.path.as_deref().or(Some(".")))?;
        let explicit = input.path.is_some();
        let manager = self.lsp.manager(&ctx.workspace_root)?;
        let (files, skipped) = if explicit {
            if target.base.is_dir() {
                return Err(ToolError::InvalidInput(
                    "path must be a file; without `path` the files changed this session are checked".into(),
                ));
            }
            (vec![target.base.clone()], 0)
        } else {
            self.touched(&target, manager)
        };
        if files.is_empty() {
            return Ok(ToolOutput::text(
                "no files to check: none were changed this session and no server has one open; pass `path`\n",
            ));
        }
        let mut found: Vec<Found> = Vec::new();
        let mut status: Vec<String> = Vec::new();
        let mut checked = 0;
        // One budget for the whole call: a server still indexing makes every file wait for
        // it, and twenty such waits would hold the model for minutes.
        let budget = manager.timeouts().index_wait + manager.timeouts().diagnostics_wait;
        let started = tokio::time::Instant::now();
        let mut unchecked: Vec<String> = Vec::new();
        for file in &files {
            let name = shown(&target.root, file);
            let left = budget.saturating_sub(started.elapsed());
            if !explicit && left.is_zero() {
                unchecked.push(name);
                continue;
            }
            let (cancel, base) = (ctx.cancel.clone(), file.clone());
            let check = manager.with_server(file, &ctx.cancel, move |server| {
                let (cancel, base) = (cancel.clone(), base.clone());
                async move {
                    let synced = server.sync(&base).await?;
                    let items = server.diagnostics(&synced, &cancel).await?;
                    Ok((items, synced.text, server.encoding()))
                }
            });
            let result = if explicit {
                check.await
            } else {
                match tokio::time::timeout(left, check).await {
                    Ok(result) => result,
                    Err(_) => {
                        unchecked.push(name);
                        continue;
                    }
                }
            };
            match result {
                Ok((Some(items), text, encoding)) => {
                    checked += 1;
                    for d in items {
                        let (rank, severity) = severity_rank(d.severity);
                        if errors_only && rank != 0 {
                            continue;
                        }
                        let start = d.range.start;
                        let line_text = Lines::new(&text).get(start.line as usize).unwrap_or("");
                        found.push(Found {
                            rank,
                            severity,
                            path: name.clone(),
                            line: start.line + 1,
                            column: from_character(line_text, start.character, encoding),
                            origin: origin_of(&d),
                            message: d.message.split_whitespace().collect::<Vec<_>>().join(" "),
                        });
                    }
                }
                Ok((None, ..)) => status.push(format!(
                    "{name}: the server published no diagnostics in time (it may still be indexing; ask again)"
                )),
                Err(LspError::Cancelled) => return Err(failed(LspError::Cancelled)),
                Err(e) if explicit => return Err(failed(e)),
                Err(e) => status.push(format!("{name}: {e}")),
            }
        }
        found.sort_by(|a, b| {
            (a.rank, &a.path, a.line, a.column).cmp(&(b.rank, &b.path, b.line, b.column))
        });
        let found: Vec<Found> = found
            .into_iter()
            .filter(|f| !target.vis.hide_rel(&f.path))
            .collect();
        let mut out = notes(&self.lsp);
        let errors = found.iter().filter(|f| f.rank == 0).count();
        let warnings = found.iter().filter(|f| f.rank == 1).count();
        let paths: BTreeSet<&str> = found.iter().map(|f| f.path.as_str()).collect();
        if found.is_empty() && checked > 0 {
            let _ = writeln!(
                out,
                "no {}diagnostics in {checked} file{}",
                if errors_only { "errors, " } else { "" },
                plural(checked)
            );
        } else if !found.is_empty() {
            let _ = writeln!(
                out,
                "{} diagnostic{} ({errors} error{}, {warnings} warning{}) in {} file{}",
                found.len(),
                plural(found.len()),
                plural(errors),
                plural(warnings),
                paths.len(),
                plural(paths.len())
            );
        }
        for f in found.iter().take(limit) {
            let _ = writeln!(out, "{}", f.render());
        }
        if found.len() > limit {
            let _ = writeln!(
                out,
                "[{} more diagnostics not shown; raise max_results]",
                found.len() - limit
            );
        }
        for s in status {
            let _ = writeln!(out, "{s}");
        }
        if !unchecked.is_empty() {
            let _ = writeln!(
                out,
                "[time limit of {}s for the whole call reached; not checked: {}; pass `path` for a specific file]",
                budget.as_secs(),
                unchecked.join(", ")
            );
        }
        if skipped > 0 {
            let _ = writeln!(
                out,
                "[{skipped} more files not checked; pass `path` for a specific one]"
            );
        }
        out.push_str(&target.vis.note());
        Ok(ToolOutput::text(cap_output(
            out,
            "lower max_results or pass `path`",
        )))
    }
}

impl LspDiagnostics {
    /// The files changed this session and those open in a server that still exist, are
    /// not hidden and have a server; at most [`MAX_FILES`], and how many more there were.
    fn touched(&self, target: &Target, manager: &codeforme_lsp::Manager) -> (Vec<PathBuf>, usize) {
        let mut all: BTreeSet<PathBuf> = self.lsp.env().written_files().into_iter().collect();
        all.extend(manager.open_files());
        // links are resolved: a file written through a link to somewhere else is not the
        // workspace's, and the rules apply to where it really is
        let usable: Vec<PathBuf> = all
            .into_iter()
            .filter_map(|p| p.canonicalize().ok())
            .filter(|p| p.strip_prefix(&target.root).is_ok() && p.is_file())
            .filter(|p| !target.vis.hide(p))
            .filter(|p| manager.spec_for(p).is_ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let skipped = usable.len().saturating_sub(MAX_FILES);
        (usable.into_iter().take(MAX_FILES).collect(), skipped)
    }
}
