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

Usage is appended to `$XDG_DATA_HOME/codeforme/usage.jsonl` (UTC dates).
