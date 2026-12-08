# codeforme

An agentic coding CLI in Rust with multi-provider support and exact token and
cost accounting. Milestone 1 provides the core loop, the Anthropic and
OpenAI-compatible providers, a usage ledger, and `read_file` / `list_dir` tools.
Everything runs in-process; there is no fork/exec.

Licensed under GPL-3.0-only (it will link `duplihere`, which is GPL-3.0-only).

## Build

```
cargo build --release      # binary: target/release/codeforme
cargo test --workspace     # offline; no API keys needed
```

Crates: `codeforme-core` (conversation model, `Provider` and `Tool` traits, agent
loop), `codeforme-providers` (Anthropic, OpenAI-compatible, mock),
`codeforme-usage` (token/cost ledger, pricing), `codeforme-tools` (built-in tools),
`codeforme-cli` (the `codeforme` binary).

## Run

```
export ANTHROPIC_API_KEY=...
codeforme run -p "Summarize what src/ contains"
codeforme run -p "..." --provider openai --model <model>
codeforme run -p "..." --effort max --budget 0.50 --max-tokens 8000 --verbose
codeforme run -p "..." --json        # JSON lines on stdout
codeforme usage [--today | --all]
```

Text streams to stdout; tool activity and the usage summary (tokens, cache hit
rate, cost of this run, today's total) go to stderr. Exit code 2 means the run
ended without a normal end of turn (refusal, budget, token or iteration limit).
`-v`/`-vv` or `RUST_LOG` enable logging.

The file tools are confined to the current directory. Ctrl-C stops the run,
records the usage of the interrupted request, prints the summary and exits 130.

The budget (`--budget` / `budget_usd`) is per run (session) and is checked before
each model request, so the request that crosses the cap still completes and may
overshoot it. Models without a known price cannot be budgeted: their cost is
unknown and does not count toward the cap (a warning is printed).

## Configure

`$XDG_CONFIG_HOME/codeforme/config.toml` (override with `--config`):

```toml
default_provider = "anthropic"
default_model = "claude-opus-5-5"
effort = "high"          # low | medium | high | xhigh | max
budget_usd = 5.0         # stop before a new request once spend reaches this
max_iterations = 50
max_tokens = 8192        # optional output cap; Anthropic defaults to 64000, others to the server default

# Any OpenAI-compatible server (OpenAI itself is built in as "openai").
[providers.ollama]
base_url = "http://localhost:11434/v1"
default_model = "qwen3-coder"

[providers.groq]
base_url = "https://api.groq.com/openai/v1"
api_key_env = "GROQ_API_KEY"

[providers.anthropic]    # optional overrides
server_side_fallback = false

# USD per million tokens. Built-in prices exist only for the Claude models in
# crates/codeforme-usage/src/pricing.toml; other models report tokens with
# "cost: unknown" until priced here.
[pricing."qwen3-coder"]
input = 0.0
output = 0.0
cache_read = 0.0
```

Usage is appended to `$XDG_DATA_HOME/codeforme/usage.jsonl`. Days (and
`usage --today`) use your local date; each record also stores an RFC 3339
timestamp with its UTC offset. Older records without one keep their stored date
(UTC).

When a request ends without server-reported usage (Ctrl-C, an error, a
truncated stream, or a server that sends no usage), codeforme records an
estimate (about 4 characters per token; input is built from the previous
reported prompt size plus the new messages). Estimates are marked `estimated`
in the ledger and JSON summary and shown with a `~` in the text summary and
`usage` table. Estimates count about 4 characters per token and undercount when a
provider hides or summarizes its reasoning, so budget enforcement is soft for
estimated requests. Reasoning streamed in `reasoning_content`/`reasoning` is shown
with `--verbose`, counted in estimates, and never sent back to the server.

## Live test

An opt-in test runs one tool-using turn against a real OpenAI-compatible
server. It is ignored by default and does nothing unless both variables are set:

```
CODEFORME_LIVE_OPENAI_BASE_URL=http://localhost:1234/v1 \
CODEFORME_LIVE_OPENAI_MODEL=qwen/qwen3-coder-next \
  cargo test -p codeforme-cli --test live_openai -- --ignored --nocapture
```

## Roadmap

1. **Core loop and accounting** (done). Agent loop, Anthropic and
   OpenAI-compatible providers, token and cost ledger with budgets and
   estimates, `read_file` / `list_dir`, headless `codeforme run`.
2. **Core tools and safety.** In-process search (grep via the ripgrep crates,
   glob/find via `ignore`), edit, multi-edit, apply-patch, write, diff, and git
   status/diff/log/blame via `gix`. A shell tool for builds and tests. An
   allow/ask/deny permission engine per tool and path, and checkpoints so every
   edit can be undone.
3. **Interactive TUI.** A ratatui interface with a live token, cost and
   context status bar, session persistence and resume.
4. **Code quality.** Duplicate detection through the `duplihere` library, and a
   built-in guidelines pass (DRY, KISS, YAGNI, Rust API guidelines, OWASP) used
   both in the system prompt and as a review step.
5. **Code intelligence and scale.** Tree-sitter outlines and symbol search, an
   LSP client for definitions, references and diagnostics, an MCP client,
   context compaction, and subagents with separately attributed cost.
6. **Web research.** `web_search` and `web_fetch` tools so the agent can look
   up answers online. Pages are fetched with `reqwest` (already a dependency).
   The main content is extracted with `dom_smoothie`, a port of Mozilla's
   Readability, and returned as Markdown. `htmd` converts whole pages when
   Readability finds no article. Search goes through a pluggable backend
   (self-hosted SearXNG, or a hosted API such as Brave Search). With the
   Anthropic provider the server-side `web_search` and `web_fetch` tools can be
   used instead. Pages that need JavaScript can be rendered with
   `chromiumoxide`, behind an optional `browser` feature. Every fetch honours
   robots.txt (`texting_robots`) and has size and time limits. Requests to
   private and loopback addresses are blocked unless allowed. Results are
   cached on disk. Fetched text is passed to the model as untrusted data, never
   as instructions.
