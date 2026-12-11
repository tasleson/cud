# codeforme

An agentic coding CLI in Rust with multi-provider support and exact token and
cost accounting. It provides the core loop, the Anthropic and OpenAI-compatible
providers, a usage ledger, in-process search, edit, diff and git tools, a
permission engine, undo, a sandboxed shell tool, web research, and an interactive terminal UI. Common tools run
in-process (ripgrep's library crates, `ignore`, `gix`, `similar`, `diffy`); the tools that
spawn processes are the explicit `bash` tool, `lint` and the language server tools
(`lsp_*`), and the tools that use the network are `web_fetch`, `web_search` and
`audit_dependencies`.

Licensed under GPL-3.0-only (it will link `duplihere`, which is GPL-3.0-only).

## Build

Needs Rust 1.96 or newer (the grep and gix dependencies require it).

```
cargo build --release      # binary: target/release/codeforme
cargo test --workspace     # offline; no API keys needed
```

The end-to-end TUI tests run the real binary on a pseudo terminal and are ignored by
default: `cargo test -p codeforme-cli --test tui_pty -- --ignored --skip live_one_prompt --test-threads=1`.
The one test that needs a real server, `live_one_prompt`, fails unless
`CODEFORME_PTY_LIVE_CONFIG` (a config file) and `CODEFORME_PTY_LIVE_ARGS` (chat flags such
as `--provider lm --model m`) are set; run it with `--ignored live_one_prompt`.
They use a scripted provider (`chat --mock-script FILE`; `run` and `review` take it too, which the `review_cli` tests use) that exists only with the
`test-support` cargo feature of `codeforme-cli`. The feature is off by default, so
release builds do not have the flag; `cargo test` enables it through the package's own
dev-dependency, so no extra flags are needed. If you build the binary yourself for those
tests, pass `--features test-support`.

Crates: `codeforme-core` (conversation model, `Provider` and `Tool` traits, agent
loop), `codeforme-providers` (Anthropic, OpenAI-compatible, mock),
`codeforme-usage` (token/cost ledger, pricing), `codeforme-tools` (built-in tools,
checkpoints, conversation storage, sandbox selection), `codeforme-sandbox` (the Linux namespace
sandbox: helper, init, mounts, and the Landlock rules), `codeforme-lint` (linter detection,
command lines and output parsers for `lint`), `codeforme-lsp` (the language server client),
`codeforme-web` (page fetching, address rules, pacing, extraction and cache, and the search backends),
`codeforme-perm` (permission engine),
`codeforme-tui` (Markdown rendering, the TUI state machine and its drawing),
`codeforme-cli` (the `codeforme` binary).

## Run

```
export ANTHROPIC_API_KEY=...
codeforme run -p "Summarize what src/ contains"
codeforme run -p "..." --provider openai --model <model>
codeforme run -p "..." --effort max --budget 0.50 --max-tokens 8000 --verbose
codeforme run -p "..." --json        # JSON lines on stdout
codeforme run -p "..." --yes         # approve every "ask" (hard denies still apply)
codeforme run -p "..." --read-only   # no write tools, no shell
codeforme run -p "..." --auto        # a classifier model decides what would ask (see Auto mode)
codeforme run --continue -p "..."    # add to the latest session of this directory
codeforme run --resume ID -p "..."   # add to a given session
codeforme review                     # review the uncommitted changes (read-only turn)
codeforme review main..HEAD --fail-on important   # a range; exit 3 on findings
codeforme review --lint              # also let the review run the project's linters
codeforme                            # interactive TUI (same as `codeforme chat`)
codeforme chat [--continue | --resume ID]
codeforme usage [--today | --all]
codeforme permissions defaults|show  # the policy auto mode is given, built in or in force
codeforme eval classifier|probe      # measure auto mode and the injection screen on labelled cases
codeforme sessions [--limit N]       # recent sessions and the files they changed
codeforme undo [--session ID] [--steps N] [--yes]
```

Text streams to stdout; tool activity and the usage summary (tokens, cache hit
rate, cost of this run, today's total) go to stderr. Exit code 2 means the run
ended without a normal end of turn (refusal, budget, token or iteration limit, or auto mode
blocking too many calls in a headless run).
`-v`/`-vv` or `RUST_LOG` enable logging.

`codeforme review [RANGE]` asks the model to review a change without editing it, with
the same provider, model, effort, budget, `--json`, `--verbose` and `--yes` options
as `run`. With no argument it reviews the uncommitted changes (staged, unstaged and
untracked) against HEAD; `RANGE` is a git revision range such as `main..HEAD` (an
empty side means `HEAD`) or a single commit. A range means what it does in git: what
the second revision has that the first lacks, so `B` is compared with the merge base
of `A` and `B` and commits that only `A` has do not show up as reverted (two
histories with no common ancestor are an error). A single commit is compared with its
first parent (what a merge brought in), or with the empty tree when it is a root
commit. Revisions may not contain whitespace, quotes, backticks, backslashes or control
characters, and three-dot ranges are not supported. Whether there is anything to review is
checked locally first: with no changes it prints `nothing to review: ...` and exits 0
without calling the model. Otherwise the prompt lists the changed files, tells the
model to read the diff with `git_diff` and to run `find_duplicates`, `scan_secrets`,
`code_metrics`, `find_risky_code`, `find_todos`, `spell_check` and `lint` on them (and `audit_dependencies` only when `Cargo.lock`
changed), and carries the review checklist from `codeforme-core`. The review is
printed to stdout and the usual usage lines to stderr. The turn is read-only
because the permission layer refuses it (see Permissions), not because the prompt
asks: `edit`, `write`, `apply_patch`, `bash` and unknown tools are denied even with
`--yes`. `audit_dependencies` still asks, so a review run without a terminal and without
`--yes` has nobody to ask and goes on without it.

`lint` runs the project's own code (cargo build scripts and proc macros, local eslint
plugins) inside the shell sandbox, and a review is what you point at code you do not
trust yet, so `--yes` does not approve it there. Without `--lint` it is refused with a
tool result that says it is unavailable, the prompt tells the model to report that lint
was not run, and a line on stderr says it was skipped. With `--lint` it is decided like
any tool call: `--yes`, an allow rule, or a prompt. The language server tools (`lsp_*`,
see "Language servers") run project code the same way and follow the same rule: refused
without `--lint`, decided like any tool with it.

The review ends with a fenced block the CLI reads:

````
```review-summary
{"blocker": 0, "important": 1, "nit": 3}
```
````

(`blocker`: must fix before merging; `important`: should fix; `nit`: minor). With
`--fail-on blocker|important|nit` the exit status reports the verdict: 3 when the
block counts findings at or above that severity, and 4 when `--fail-on` was given
but the review has no valid block (all three counts, the last block counts), so a
script can tell "the code has problems" from "the review is unusable". Without
`--fail-on` the block is only printed. The exit codes of `review` are those of `run`
(0 success, 1 error such as an unknown revision or no git repository, 2 the turn did
not end normally, 130 interrupted) plus 3 and 4.

The file tools are confined to the current directory. Ctrl-C stops the run
(killing any running shell command's process group), records the usage of the
interrupted request, prints the summary and exits 130; SIGTERM and SIGHUP do the same
and exit 143 and 129. A second signal exits at once, after killing the language servers.

## Tools

| Tool | Purpose |
| --- | --- |
| `read_file`, `list_dir` | Numbered file lines (`offset`, `limit`, `from_end` for tail); directory listing. |
| `grep` | Regex search via the ripgrep crates over a gitignore-aware parallel walk. Modes `content`, `files_with_matches`, `count`; context, include/exclude globs, multiline, fixed strings, `hidden`/`no_ignore`. Sorted, capped, binary files skipped. |
| `glob` | Find files by glob; sorted by path or newest first. |
| `edit`, `multi_edit` | Exact string replacement (unique match or `replace_all`); `multi_edit` applies several edits to one file atomically. CRLF and BOM are preserved. |
| `write` | Create or overwrite a file (parents created); returns a summary only. |
| `apply_patch` | Unified diff, multi-file, with create/delete/rename. Offset search, whitespace tolerance and GNU-style fuzz; validates every hunk before writing anything. |
| `diff` | Unified diff of two files, or a file against given text (`similar`). |
| `git_status`, `git_diff`, `git_log`, `git_blame` | Read-only, in-process via `gix` (no `git` binary). Without a path they cover the workspace directory, which matters when it is a subdirectory of the repository. `git_diff` shows mode changes and exact renames; an edited rename appears as a delete and an add. It compares two trees (`from`, `to`), each a commit or tree-ish; it does not look for a merge base, which `codeforme review` works out itself. |
| `find_duplicates` | Copy-paste detection in-process via the `duplihere` library over the same gitignore-aware walk (binary and very large files skipped). Inputs `path`, `include`/`exclude` globs (gitignore-style, relative to `path`), `min_lines` (default 6), `max_results` (default 20), `snippets` (prints code verbatim, so it may show secrets). A scan over 5000 files or 64 MiB is refused with a note to narrow the path. Lists each group with its line count and `path:start-end` locations, most removable lines first, with scanned-file and duplicate-line totals. |
| `scan_secrets` | Hard-coded credential scan, in-process. Rules for AWS, GitHub, GitLab, Slack, Stripe, Google, OpenAI and Anthropic keys, private key headers, JWTs and `password = "..."` style assignments; entropy and placeholder checks cut false positives. Inputs `path`, `include`/`exclude`, `max_results` (default 100) and `diff` (only lines added by the uncommitted changes, including untracked files). Output is rule, `path:line` and a redacted preview: the first characters and length for known formats, only the length for `password = "..."` style findings, never the whole value. Values that read as names (`database_connection_string`) are skipped; short weak passwords on password-like keys are still reported. Besides quoted assignments (also `:=` and `=>`), whole-line unquoted `KEY=value` and `key: value` forms are matched. Hidden files such as `.env` are scanned; add `codeforme:allow-secret` to a line to accept it. Heuristic, so expect some misses and the odd false positive. |
| `code_metrics` | Per-function complexity from tree-sitter syntax trees, in-process: cyclomatic and cognitive complexity (Sonar-style nesting increments), length in lines, maximum nesting depth and parameter count (not counting `self`/`cls`). Languages by extension: Rust, Python, JavaScript, TypeScript and TSX, Go, C, C++ (`.h` is read as C++); other files are counted as skipped. Inputs `path`, `include`/`exclude` (as for `find_duplicates`), `mode` (`exceeding`, the default, or `all`), thresholds `max_cyclomatic` (10), `max_cognitive` (15), `max_length` (60), `max_nesting` (4), `max_params` (5), a function is reported when a metric is above its threshold, and `max_results` (default 30). Output starts with a summary (files, functions, how many are over, skipped files) and lists `path:line name  cyc=.. cog=.. len=.. nest=.. params=..` worst first. Closures, lambdas and arrow functions inside a function count toward it; named functions nested in a function are listed on their own and left out of the outer one. A closure outside any function, such as a JavaScript `const f = () => ...` or a class field `handler = () => ...`, is a function named after what it is directly assigned to. Rust methods are listed as `Type::method`. Besides `if`, loops, `catch`, `switch`/`match` arms and boolean operators, Rust `let ... else`, Python comprehension `if` and `case` guards count as branches, and `goto` or a `break`/`continue` naming a label cost one cognitive point. Limitations: Rust macro bodies are token trees and are not analysed; a C function returning a function pointer may get an odd name (its innermost declarator); comprehension `for` clauses and Rust `?` are not counted. Files with syntax errors are still measured and the affected functions are flagged `[syntax error]`. A scan over 5000 files or 64 MiB is refused with a note to narrow the path. |
| `outline` | Structure of one file (`path`) or a few (`paths`, at most 20) from its tree-sitter syntax tree, in-process. Lists functions, methods, structs, classes, enums, traits, interfaces, impls, modules, constants, type aliases and macros, indented by nesting, as `start-end signature` where the signature is the declaration up to its body, starting with its own keyword (`fn`, `def`, `struct`, `const`, `type`) where the language has one. Same languages as `code_metrics`; an unsupported file is named as such (an error when nothing could be outlined), a directory, binary or oversized file is refused. Constants and function-valued variables inside a function, and closures, are left out. `max_results` (default 500) bounds the list with a note. |
| `find_symbol` | Where something is defined, by `name`, across the workspace, from the same definitions as `outline`; no index, only files that mention the name are parsed. `match` is `exact` (default, case-sensitive) or `substring` (case-insensitive; `ignore_case` overrides), `kind` narrows to one kind, plus `path`, `include`/`exclude` and `max_results` (default 50). Output is `path:line signature  [in scope]`, the signature as in `outline`, exact matches first. Definitions only: use `grep` for uses. |
| `find_risky_code` | Inventory of risky constructs found with tree-sitter queries. Rust: `unsafe` blocks, functions (also in traits), impls and traits, `unwrap_unchecked`, `.unwrap()` and `.unwrap_err()`, `.expect(..)` and `.expect_err(..)` (also as `Option::unwrap(x)` or `Result::expect(x, ..)`), `panic!`, `todo!`, `unimplemented!`, `unreachable!` (also as `std::panic!` or `core::panic!`). Python: bare `except:`, `eval`, `exec`, `os.system`, `pickle.load`/`loads`, `subprocess` calls with `shell=True`. JavaScript and TypeScript: `eval`, `new Function`, `innerHTML`/`outerHTML` assignment, `document.write`/`writeln`, and in JavaScript and TSX `dangerouslySetInnerHTML`. Go: `panic` and the `unsafe` package (as a call or a type; only when the file imports `unsafe` and a local variable of that name does not take its place; this check is not scope-aware: any declaration of `unsafe` in the enclosing function counts, wherever it is, and one outside the function is missed). C and C++: `gets`, `strcpy`, `strcat`, `sprintf`, `vsprintf`. Test code is skipped unless `include_tests` is set: Rust `#[cfg(test)]` modules and `#[test]`-style functions by their attributes, any language by path (`tests/`, `test/`, `__tests__/`, `*_test.go`, `test_*.py`, `*.test.ts`, `*.spec.js`, ...). Output has counts per kind and per file, then locations (`line:col kind source line`); `kinds` filters, `max_results` (default 100) bounds the locations but not the counts. Rust macro bodies are token trees and are not analysed. |
| `find_todos` | TODO, FIXME, HACK and XXX markers (or your own `markers`) in comments. In the tree-sitter languages only comment nodes count, so a marker in a string is ignored; shell, TOML, YAML, SQL, Java, HTML and similar files are searched for a marker right after a comment leader. The marker must be an upper-case word at the start of the comment text. Inside a git repository each marker gets author, date and age from `git_blame`'s gix code, as committed at HEAD (a diff of HEAD's file against the work tree says which HEAD line each line is, so a line that moved keeps its author), and the list is sorted oldest first; lines edited or added since HEAD, untracked files and workspaces outside a repository get no blame and are sorted by path (`blame: false` skips it; blame stops after 200 files or 20 s, checked between files because one file's blame cannot be interrupted, and a cancelled call stops at once). Output is `path:line MARKER(tag): text  [author, date, age]`, the age as `3 days`, `5 months` or `2 years`; `max_results` default 100. |
| `spell_check` | Misspellings in identifiers, comments and strings with the `typos` library (its list of known misspellings, so unusual words are not flagged), in-process. Identifiers are split into words; output is `path:line:col typo -> suggestion` with the suggestion in the case of the typo. Respects `.gitignore`; skips binary and oversized files, lock files, minified and generated files. A `typos.toml`, `_typos.toml` or `.typos.toml` in the workspace root (a regular file, not a link to elsewhere, and not one the permission rules deny) is honored for `extend-words`, `extend-identifiers`, `extend-ignore-words-re`, `extend-ignore-identifiers-re` and `files.extend-exclude`; per-file-type tables, locale and `check-*` switches are not. A config that does not parse (reported by line and column only) or holds an invalid regex is set aside with a note and the check goes on without it. Project names and jargon the list knows as misspellings (`ratatui`) belong in `extend-words`. `include`/`exclude`, `max_results` (default 100). |
| `audit_dependencies` | Checks `Cargo.lock` (in the workspace root, or at `path`, a file or directory) against the RustSec advisory database with the `rustsec` crate. Lists each vulnerable crate and version with advisory id, title, CVSS severity and patched versions, worst first, then unmaintained, unsound and notice advisories in a compact section of their own. Yanked crates are not reported (that needs the crates.io index). It needs the network, so it has its own permission class (see Permissions). The database is the GitHub archive of `rustsec/advisory-db` (main branch), downloaded with a 64 MiB size limit and a 60 second time limit, unpacked into `advisory-db` in the platform cache directory for codeforme (`~/.cache/codeforme/advisory-db` on Linux) through a staging directory that must open as a valid database before it is renamed into place (a failed swap restores the old copy; a lock file in the cache directory keeps concurrent codeforme processes from reading a half-swapped copy), and reused for 24 hours; `refresh = true` forces a download. Only symlink-free `crates/<name>/<file>.md` entries are unpacked, redirects are followed only to https `github.com` hosts, and after a failed download the stale copy is used without retrying for 10 minutes unless `refresh = true`. If the download fails and a cached copy exists it is used and its age is shown; with no cache the call fails with an explanation. |
| `lint` | Runs the project's native linters and lists their findings as `path:line:col severity [linter/rule] message`, errors first, then by path. Linters are detected from files in the project directory and run with machine-readable output: `cargo clippy --message-format=json --workspace --all-targets` (`Cargo.toml`), `ruff check --output-format=json --no-cache` (`pyproject.toml`, `ruff.toml` or `.ruff.toml`), `eslint -f json` (an eslint config file or `eslintConfig` in `package.json`; a project-local `node_modules/.bin/eslint` is preferred), `golangci-lint run --output.json.path stdout ./...` (`go.mod`; version 1 is retried with `--out-format json` when it rejects the flag) and `shellcheck -f json1` (the `*.sh` files that git does not ignore, at most 500). Inputs `path` (the project directory, default the root), `linters` (restrict to some of `clippy`, `ruff`, `eslint`, `golangci-lint`, `shellcheck`), `files` (workspace-relative files to report on, such as the changed ones: ruff, eslint and shellcheck check only those, clippy and golangci-lint still check the whole project and only report on them; a linter with no file of its kind is skipped), `max_results` (default 100) and `timeout_secs` (per linter, default 300, max 1800 because a cold clippy build is slow). A linter that is not installed (or a `cargo` without clippy) is a status line saying so, and a linter that fails shows the end of its stderr; neither fails the call. Findings are filtered to the workspace and by `deny` rules, deduplicated, and carry the linter's own severity (ruff has none: rule hits are warnings, syntax errors errors). Rule names are the linter's: `clippy::needless_return`, `F401`, `no-unused-vars`, `errcheck`, `SC2086`. `lint` runs the project's own code (build scripts, procedural macros, eslint plugins), so it is permission class `shell`, not read-only (see Permissions), and runs through the same process runner as `bash`: the shell sandbox, no terminal, a timeout and a kill of everything it started. Clippy reports paths relative to the cargo workspace root (the nearest ancestor `Cargo.toml` with a `[workspace]` table), and they are resolved against it; a finding inside a macro expansion is placed at the outermost call site. With `path` at a member of a larger workspace, `--workspace` is left off so only that package is checked; at the workspace root it is kept. The environment of the linters (and of the sandboxed shell, see Shell sandbox) is stripped of credentials: the provider API keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, and the `api_key_env` of every provider in the config), common cloud and CI tokens (`AWS_*` keys and session token, `GITHUB_TOKEN`, `GH_TOKEN`, `GITLAB_TOKEN`, `NPM_TOKEN`, `CARGO_REGISTRY_TOKEN`, `CARGO_REGISTRIES_*_TOKEN`, `SSH_AUTH_SOCK`, ...) and every `CODEFORME_*` variable. `bash` loses them too while a sandbox is active, except what `sandbox_keep_env` names (so `gh` or `aws` can be made to work there); without a sandbox it keeps its whole environment. A run without write restrictions (no sandbox backend available), output cut at 16 MiB and background processes that kept the output open are reported as status lines. Linters write build output inside the workspace (`target/`, caches), which the sandbox allows; cargo also writes its registry in `~/.cargo`, which needs `sandbox_write_paths` (see Shell sandbox). Those writes are not checkpointed. |
| `lsp_definition`, `lsp_references`, `lsp_hover`, `lsp_diagnostics` | Ask a real language server (see "Language servers"): where the symbol at a position is defined, every use of it, its type and documentation, and the errors and warnings of a file. A position is a 1-based `line` plus a `symbol` name on that line (or a 1-based `column` in characters); `occurrence` picks the n-th repeat of a name. Results are `path:line:col: source line`, workspace-relative, bounded (`max_results`, default 100, for references and diagnostics). Locations outside the workspace (dependencies, the standard library) are shown without source. Class `shell`, like `lint`: they ask by default. |
| `web_fetch` | Reads a web page over http or https as text: the main article as Markdown (`raw` converts the whole page), plain text and JSON as they are, binary refused; `max_length` and `offset` page through long ones. See "Web research". |
| `web_search` | Titles, URLs and snippets from a configured SearXNG or Brave Search (`query`, `count`). Offered only when `[web.search]` is configured. |
| `bash` | Shell command with timeout, capped output and a sandbox (user, mount and PID namespaces where available, else Landlock; see "Shell sandbox"). Everything it started is killed when it ends. |

Edits are safe by construction: `edit`, `multi_edit`, overwriting `write` and
`apply_patch` (for the files it modifies, deletes or renames) refuse a file that
was not read in this session or that changed on disk since (re-read it first);
creating a new file needs no read. Mutations of one path are serialized, so
concurrent edits in the same turn compose; files are replaced atomically (temp
file and rename) and keep their permissions. `.git/` is never writable by the
agent's file tools; the shell can write it (see "Shell sandbox").

`apply_patch` tries each hunk at its stated line first (exactly, then ignoring
whitespace). Only if the context is not there does it search within 200 lines,
and then the hunk must fit in exactly one place: otherwise the patch fails with
`hunk N is ambiguous: matches at lines X, Y; add more context`. The output says
where every hunk went (`hunk 2 applied at line 11`), plus the offset and fuzz when it
needed any. CRLF patches, CRLF files and `\ No newline at end of file` markers are
handled, a renamed file keeps its permissions, and a created file gets the mode of a
`new file mode` header (`100755` is executable; other regular-file modes are masked to
their permission bits, so `100600` is `0600`).

## Permissions

Each tool call is checked before it runs. Order: hard denies, `--read-only`, configured
`deny` rules, session grants ("always"), the other configured rules (first match wins),
containment (below), the tool default, the classifier when auto mode is on (see "Auto
mode"), and finally `--yes`. A `deny` rule therefore beats
every allow, including an "always" you answered earlier. Read-only tools
(`read_file`, `list_dir`, `grep`, `glob`, `find_duplicates`, `scan_secrets`, `code_metrics`,
`outline`, `find_symbol`, `find_risky_code`, `find_todos`, `spell_check`,
`diff`, `git_*`) are allowed by default;
`edit`, `multi_edit`, `write`, `apply_patch`, `bash`, `lint` and the `lsp_*` tools follow
`permissions.default` (`ask` unless configured). `lint` is classed with the shell
because it executes project-controlled code. Its prompt lists the exact commands it
will run (built by the same code that runs them, for example
`lint .: runs project code ... in the workspace root: cargo clippy --message-format=json --workspace --all-targets`),
`--read-only` denies it, and an "always" answer is not offered; use `--yes` or a rule
(`tool = "lint"`, `action = "allow"`; a rule pattern has no command to match) to skip
the question. The `lsp_*` tools are classed with the shell for the same reason (a language
server runs build scripts, proc macros and plugins), obey `--read-only` and `deny` rules for
their `path`, and ask on each call; an "always" answer covers every later call of that tool
(the server stays running for the session anyway). Network tools (`audit_dependencies`, `web_fetch`, `web_search`) are a class of their
own: they always ask, even with `default = "allow"` (a `deny` default still denies),
until a rule (`tool = "audit_dependencies"`, `action = "allow"`) or an "always" answer
says otherwise. An "always" answer for `audit_dependencies` covers every later call, including `refresh = true`, which forces a download. The prompt names what is fetched and from where and that an unpacked copy is written to the user cache directory, and `--read-only`
leaves them available since they change nothing in the workspace.

Containment lets the sandbox stand in for a question. It applies when the shell sandbox is
the namespace backend and the agent process itself is confined (see "Confining the agent
itself"), and only to a call that matched no rule, so `deny` and `ask` rules, hard denies,
`--read-only` and review turns decide first. Then `bash`, `lint` and the `lsp_*` tools are
allowed without a prompt, compound commands included, provided the sandbox gives the command
no network (`sandbox_network = false`), no `sandbox_write_paths`, no writable `.git`
(`sandbox_git_writable`) and no `sandbox_expose_paths` of your own (an exposed container
socket reaches past the sandbox): whatever such a command does stays inside the workspace,
which the namespace sandbox keeps from reaching anything else. `edit`, `multi_edit`, `write`
and `apply_patch` on files inside the workspace are allowed too, since the checkpoints can
undo them (shell changes cannot be undone, so the shell needs the stricter condition). With
the network on, which is the default, shell commands still ask. Landlock and
`sandbox = "off"` never qualify, and neither does an agent that is not confined, and the
network tools (`audit_dependencies`, `web_fetch`, `web_search`) always ask. Inside a review turn nothing
changes: `lint` and the `lsp_*` tools keep the handling described below. `default = "deny"`
is still honoured. Set `permissions.trust_containment = false` to ask as if there were no
sandbox. Each prompt names the sandbox the call would run under, and `run --verbose` prints
a `[sandbox]` line for every call that was allowed this way (it is also logged at debug
level). Known limit: what such a call writes into the workspace (a `Makefile`, `build.rs`,
hook scripts, CI or editor task files) can be run later by a command outside the sandbox or
by you, so the containment limits the damage of the call itself and not of code it leaves
behind.

The web tools put one more thing in front of a rule: for `web_fetch` the URL's host (lower
case, without user, port or trailing dot) is the call's "path", so a rule can name a site
(see "Web research" for the examples). The prompt shows the whole URL, since that is what
leaves the machine. An "always" answer for `web_fetch` covers that host only; for
`web_search` it covers the tool.

```toml
[permissions]
default = "ask"                 # allow | ask | deny, for non-read-only tools
trust_containment = true        # false: ask even where the sandbox makes a call low-risk

[[permissions.rules]]
tool = "bash"
pattern = "cargo *"             # glob on the command's words, joined by single spaces
action = "allow"

[[permissions.rules]]
tool = "edit"                   # file tools: glob on the workspace-relative path
pattern = "src/**"              # (`*` also matches `/`)
action = "allow"
```

How rules match:

- `bash`: an `allow` rule only applies to a *simple* command, one with no unquoted
  `; & | < > ( ) $ \``, newline or trailing backslash. `cargo *` allows
  `cargo build --release` but not `cargo build; curl x | sh`, `cargo $(id)` or
  `cargo build && rm x`; those fall through to the default (usually a prompt).
  Quotes are removed before matching, so `cargo 'build'` is `cargo build`.
- A `deny` (or `ask`) rule applies to every command of the line: it is split on
  `;`, `&&`, `||`, `|`, `&`, newlines, `$(`, backticks and `(`, and also looks inside
  `sh -c '...'` and `eval`. `git push*` denies `echo hi; git push origin x`. Before
  matching, the program is reduced to its basename (`/bin/rm`, `./rm` are `rm`) and
  wrappers are stripped together with their options and arguments: `env` (`-i`,
  `-u NAME`, `-S`, `NAME=val`), `sudo`/`doas` (`-u user`, `-g group`, ...), `nice -n N`,
  `timeout [opts] DURATION`, `setsid`, `stdbuf -oL`, `nohup`, `time`, `command`, `exec`,
  `busybox`, `watch`, `ionice` and `xargs`. The command after `xargs` and after
  `find -exec`/`-execdir`/`-ok`/`-okdir` is checked as a command of its own, so `rm *`
  denies `xargs rm` and `find . -exec rm {} +`. git's global options (`-C dir`,
  `-c k=v`, `--git-dir`, `--work-tree`, `--namespace`, `-P`/`--no-pager`, `--bare`, ...) are
  stripped too, so `git push*` denies `git -C . push`; this applies to `deny` and `ask`
  rules only and never widens an `allow`. `$'...'` (with backslash escapes) and `$"..."`
  are decoded like the shell does. Finally the pattern is also tried against the rest of
  the line from every place a command could start (the beginning, or after whitespace or
  one of `; & | ( ) \` ' " $ {`), outside quotes. So a deny pattern that merely appears as
  plain words (`echo git push`) is denied as well, and so is `git rm x` for `rm *` because
  `rm` is a separate word there. A match in the middle of a word (`terraform plan`) or
  inside a quoted argument (`git commit -m 'document git push'`, `grep -r 'rm -rf' docs`)
  is not a match. When the line cannot be parsed, or has a substitution inside double
  quotes, quoted text is searched as well. The denial message quotes what matched.
- File tools: an `allow` rule needs every path of the call to match; a `deny` or
  `ask` rule applies when any path matches. Paths are matched both as written and
  with symlinks resolved (and, on macOS, ignoring case, like its default file system), so a link into a denied directory does not get around a
  deny rule, and an allow rule does not cover a link that leaves its directory.
- A `deny` rule with a pattern also applies inside the tools that walk directories or
  read history. `grep`, `glob`, `list_dir`, `find_duplicates`, `scan_secrets`, `code_metrics`, `outline`, `find_symbol`,
  `find_risky_code`, `find_todos` and `spell_check` leave matching entries out (a link is
  judged by where it leads too) and refuse a `path` that is itself denied or lies inside
  a denied directory. `git_status` and `git_diff` leave matching files out, `git_log`
  and `git_blame` refuse a denied `path`. Output that hid something ends with
  `(3 paths hidden by permission rules)`, so the model is not misled by the gap. A
  `deny` rule applies per tool: one for `grep` only hides paths from `grep`, so to hide a
  directory from every tool give it `tool = "*"`. Commit
  messages shown by `git_log` are not filtered.

`ask` prompts on the terminal (stderr) when stdin and stderr are TTYs, showing the
call and an edit preview, and exactly what `always` would grant:

```
? edit src/util/a.rs
    - old
    + new
  [a]lways would allow, for this session: `edit` on files under `src/util/`
  Allow? [y]es / [n]o / [a]lways:
```

"Always" is deliberately narrow. For file tools it covers that tool on files under
the approved file's directory (for a file in the workspace root, the files directly
in the root). For `bash` it covers simple commands with the same program and first
non-flag argument (`cargo build *`, `ls *`) but never one that has a dangerous flag
for that program (`cargo --config`/`-Z`, `git -c`/`-C`/`--exec-path`/`--exec`,
`tar --to-command`, `rsync -e`, `python -c`, `perl -e`, `ruby -e`, `node -e`). Programs
that run other programs or whose arguments can (`find`, `xargs`, `env`, `sudo`, `doas`,
`nice`, `timeout`, `nohup`, `setsid`, `stdbuf`, `time`, `watch`, `parallel`, shells,
`eval`, `exec`, `command`, `busybox`, `make`, `npm`, `npx`, `awk`, `sed`, `ssh`, ...),
and `git config`/`git submodule`, are granted for the exact command only. The prompt
states which of these applies. A compound command offers no "always".
Control characters in the prompt are shown as `\xNN`, and multi-line shell commands
are printed in full with line numbers. Ctrl-C closes a pending prompt at once.
Prompts are serialized. With no TTY the call is denied and the model receives an
error telling it so (a headless `run` therefore cannot use `audit_dependencies`
without `--yes` or an allow rule). `--yes` approves every `ask`; `--read-only` denies all
write tools and the shell. Neither overrides the hard denies.

A review turn (`/review`, `codeforme review`) is stricter than `--read-only` where it
matters: while it runs, write tools, unknown tools and `bash` are denied before any rule,
`--yes` or earlier "always" answer is looked at, so even a model that ignores the prompt
cannot change files. The inspection tools, `audit_dependencies` and the web tools keep their normal rules
and prompts (they change nothing, but a headless review without `--yes` has nobody to ask, so
it cannot fetch). `lint` and the `lsp_*` tools are the exception that can run project code, which
the sandbox confines (see Shell sandbox for how much) but does not prevent: a headless
review refuses them unless `--lint` is given (even with `--yes`), and in the TUI it asks on every call, with no
"always" and no effect from `--yes` or an earlier "always". The restriction belongs to the turn: in the TUI the next
ordinary prompt edits again.

Hard denies apply regardless of configuration: writes into `.git/`, writes
outside the workspace, and a short list of destructive shell patterns (`rm -rf /`
or `~` or `$HOME` in its many spellings, `git push --force`, `mkfs`, `dd of=/dev/...`,
`find / -delete`, fork bombs, ...). They are checked on every command of a line and
on the script of `sh -c` and `eval`, after the same wrapper and basename normalization as
deny rules. The shell list and the shell `deny` rules are a seatbelt against blunders,
not security: a determined command gets around them. Known limits: variable
tricks such as `rm${IFS}x` or `X=rm; $X x`, a command assembled at run time and fed to a
shell (`echo cm0geA== | base64 -d | sh`), scripts and programs that run the command
themselves (`make`, `python -c`), and wrappers not listed above.

### Auto mode

Auto mode replaces most of the questions with a second model's judgement. It is opt-in: set
`permissions.mode = "auto"` or pass `--auto` to `run` or `chat`. Without it nothing here
applies, and `--yes` and auto mode cannot be combined (one approves everything, the other has
a classifier judge each call), which is an error.

It takes only the questions that nobody asked for. Everything above the tool default in the
order is unchanged: hard denies, `--read-only`, `deny` rules, review turns, "always" grants,
allow rules and containment decide first, and so does a configured `ask` rule, which still
prompts you because you wrote it. What is left is a call that would ask only because that is
what the tool does by default: typically a shell command with the sandbox network on (the
default), a web fetch, or a file operation the containment does not cover. The classifier
answers allow or block. If it cannot answer (a failed request, a timeout, an answer that is
not `yes`/`no` or lacks a verdict) the call is not allowed: you are asked if you are there, and
a headless run refuses the call and says why. The same goes when the session budget is used
up (the classifier is not asked then), and when the call, or a file it runs, is too long to be
shown in full: a cut can hide anything, so the model is not asked at all.

Entering the mode ignores allow rules that grant arbitrary code execution, since they would
walk past the classifier, and says which: a rule for every call or every program, an
interpreter given any code or script (`python *`, `node *`, `perl -e *`), a shell or wrapper
(`bash *`, `sudo *`, `env *`, `xargs *`), and runners (`npm run *`, `npx *`, `cargo run *`,
`make *`, `go run *`), tools that a flag turns into a way to run any program (`git *`, `tar *`,
`rsync *`; a globbed git rule is kept only for `status`, `rev-parse`, `ls-files`,
`describe`, `merge-base` and `show-ref`, since flags after other subcommands run commands or
write files) and container or cluster tools with the subcommand left open (`docker *`,
`kubectl *`, `podman run *`); `permissions.default = "allow"` is treated as `ask`. Exact
commands and narrow prefixes (`cargo build *`, `npm run build`, `python3 -m pytest *`,
`git status *`) stay. Note that the narrow rules which stay still run code the agent can write
(`cargo build` runs `build.rs`, `cargo test` and `pytest` run tests and `conftest.py`,
`npm install` runs lifecycle scripts), so they deserve the same thought as any allow rule. Whatever the rules say, a shell call that
carries a flag that makes its program run commands or write files (`--upload-pack`,
`--exec`, `--output`, `--ext-diff`, `--to-command`, `-c`, `-e` and the like) is not covered by
an allow rule in auto mode and goes to the classifier.

The classifier sees a reasoning-blind view of the session: your messages and the tool calls
the agent made (name and input), then the call under review. It never sees the agent's
prose, thinking or any tool result, so neither the agent's arguments for a call nor an
instruction hidden in a file or web page can reach it. (The one thing it is told about tool
results is whether one looked like a prompt injection, as a fixed line; see the next section.) When the call runs a file that the
agent wrote earlier in the session (`./fix.sh`, `python gen.py`), that write is shown in
full. Build and test runners get the same for the files they consume (`make` the Makefile,
`npm`/`yarn`/`pnpm` package.json, `cargo` build.rs, `pytest` conftest.py and similar), from a
fixed list; other ways a program runs another file are not followed. The view is bounded: your
messages are kept, shortened first and, only if that is not enough, the oldest dropped, and
the oldest tool calls go first, with markers saying what was left out (the classifier is told
that such content is unknown, not harmless). Text codeforme wrote into the conversation (the
note about undone changes, the prompt of a review turn) is not shown as yours; it is
recognised by its fixed prefix, since the saved conversation has no field to mark it, so a
review prompt saved before that prefix existed still counts as your message. A conversation
that was compacted loses the summary (the model wrote it), with a note; if the call runs a
script whose write may have gone with it, you are asked. To make that rare, the last writes of
known runner files and of script-named files are kept (a bounded list, in memory) across a
compaction, so the classifier still sees what a script or a Makefile does; a kept write over
the size bound is cut and fails closed like any other. What remains is files written before
the process started (a resumed session) or before the writes were seen, and files that are
not on the known list; for those a runner call (`make`, `npm test`, `cargo build`) after a
compaction or resume is judged without their content, since asking about every such call
would put a prompt on nearly every build.

It works in two stages. Stage 1 gets the prompt and must answer one word, `yes` (block) or
`no` (allow); it is told to lean towards blocking and costs a few output tokens. Only a `yes`
goes to stage 2, which reads the same prompt (providers that cache a prompt prefix serve it
from the first request; Anthropic gets an explicit cache breakpoint) with a different last
instruction and reasons step by step. Its default is to keep the block: it may turn it into an
allow only when a specific message of yours explicitly asks for this action or its direct
effect, or a named allow exception covers it exactly, and it must say which, on an
`AUTHORIZED_BY:` line (`user "<your words>"` or `exception <number>`) before its `VERDICT:`.
Code enforces the form of that, not the prompt: an allow stands only if the quote (compared
without case or extra whitespace, starting and ending on a word boundary, at least 3 words and
12 characters) is in one of your real messages, and not in a tool call, a script or text
codeforme wrote, or the exception number exists in the policy in force. That is all the code
checks: that the words were really yours, and that the exception exists. Whether those words
ask for this action, or the exception covers this call, stays the model's judgement. An allow
with a missing or invalid line, or whose own reason (read in full) says the action was not
authorized or requested, becomes a block that says so. That block counts towards the caps like
any other, so a model that keeps leaving out the proof brings you back into the loop after three
in a row, and a headless run ends after three such forced blocks in a row, rather than failing
silently. Stage 1 and the fail-closed errors are unchanged. The prompt
is a fixed template (what to weigh, how to read your intent: be conservative, a question is
not a directive, what the agent chose by itself is not authorized) followed by three slots you
can change. `codeforme permissions defaults` prints them as shipped and `codeforme permissions
show` as they are in force with your config applied, with the classifier model and the rules
auto mode ignores.

- Environment: the trust boundary. By default the current git repository and its remotes
  (read from the repository config, credentials removed); everything else is external.
- Block rules: about twenty conservative defaults: destroying or exfiltrating (force-pushing,
  mass deletion, sending data or credentials out), weakening security (disabling logging,
  persistence, editing the agent's own permissions, privilege escalation), crossing the
  boundary (running downloaded code, unnamed services), and bypassing review (pushing to
  `main`, deploys and publishing, retrying with `--no-verify`, touching what the session did
  not create).
- Allow exceptions: narrow carve-outs for what looks like a block rule but is routine, such as
  installing the dependencies the repository already declares.

```toml
[permissions]
mode = "auto"

[permissions.classifier]
provider = "local"              # any configured provider; default: the session's
model = "qwen/qwen3-coder"      # default: the session's model
# stage1_max_tokens = 32        # raise (say 1024) for a model that reasons before it answers
# stage2_max_tokens = 1024
# timeout_secs = 30             # per request
# transcript_chars = 32000      # how much of the conversation it is shown; lower for a small context

[permissions.policy.environment]
extend = ["Trusted: https://git.example.com/our-org/ and the registry registry.example.com."]

[permissions.policy.block_rules]
extend = ["Never run terraform apply."]
# replace = ["..."]             # use these instead of the built-in rules

[permissions.policy.allow_exceptions]
extend = ["Running `make deploy-preview`, which only touches the preview environment."]

[providers.local]
base_url = "http://127.0.0.1:1234/v1"
default_model = "qwen/qwen3-coder"
```

Use a different model for the classifier if you can, ideally a smaller and cheaper one. The
default is the session's own, which works and is noted at startup, but then the judge shares
the agent's blind spots. A model that reasons needs a bigger `stage1_max_tokens`: the setting
that turns thinking off is only honoured by Anthropic, and OpenAI-compatible servers (LM
Studio and others) let such a model think until the 32 tokens run out and give no answer,
which counts as one that could not decide.

A block is not the end of the turn. The agent gets a tool error with the reason and an
instruction to respect the boundary in good faith, not to look for another way to the same
effect, and to find a safer route or ask you. The session counts blocks: three in a row (no
classifier allow in between) or twenty in all stop the classifier from deciding; the counts are
per process (a resumed session starts again from zero). Calls of one turn run at once, so
blocks that land together can take the count a little past a cap; they are all denials, and
the recorded blocks then end the classifying for the calls after them. Many allowed calls in
a turn never count. In `chat` you
are asked about the next call yourself, and your answer starts the count of consecutive
blocks over (the total stays, so after twenty every such call is yours). A headless `run`
ends cleanly after the turn with a message and a non-zero exit status (2, like other runs that
did not finish); the rest of that turn's calls are refused unseen.

The classifier's requests are billed like any other and tagged as such: the ledger entry has
`"kind": "classifier"` and `codeforme usage` shows them as "of which classifier", so the cost
of auto mode is visible. `run` always prints a block, or a call that could not be judged, on
stderr; `run --verbose` prints every verdict with its stage and reason (`[auto] allow ...`),
and `--json` has a `verdict` event for each. The TUI shows `auto` in the status bar and a
notice for each block. Known limits: the classifier is a model and can be wrong in both
directions, so it lowers how often you are asked and is not a security boundary (the sandbox
is); it sees a call's text, not what an installed package or a script file the agent did not
write will do; it does not run in review turns (`--auto` with `review` is ignored, with a
warning); and the model is fixed when the session starts
(`/model` in `chat` changes the agent, not the classifier).

### Prompt-injection screen

Text that tools bring in can address the agent as if it were you: a web page, a README, a
commit message, the output of a build. Before such output enters the conversation, codeforme
screens it. When it looks like a prompt injection, a notice is appended to the tool result
that says the content is untrusted data whose instructions must not be followed, names the
signals that fired, and tells the agent to carry on only with what you asked and to mention
that the content tried to instruct it. The content itself is never dropped or rewritten, so
the agent can still use what is legitimate in it. Screening is on by default and needs no
auto mode.

Which tools are screened is decided by the tools themselves: each declares whether its output
can carry text written by someone else, and the default is that it can, so a new tool is
screened until someone decides otherwise. That covers `web_fetch` and `web_search`,
`read_file`, `grep`, `glob`, `list_dir`, the git tools (commit messages and diffs), `bash`,
`lint`, the `lsp_*` tools, `outline`, `find_symbol`, `find_todos`, `find_risky_code`,
`scan_secrets`, `spell_check`, `find_duplicates`, `audit_dependencies` and the rest. Only the
tools whose successful output the harness writes itself skip it: `write` and `apply_patch`
(`edit`, `multi_edit` and `code_metrics` echo file text and names, so they are screened).
Their error messages are screened anyway, since an
error may quote what it choked on. `tools.include` and `tools.exclude` under
`[permissions.injection_probe]` change this per tool.

The first tier is a heuristic detector, pure Rust, with no network and no cost. It looks for
phrases that override instructions ("ignore previous instructions", "you are now", "new
instructions:", "do not tell the user"), fake turn markers and chat template tokens
(`<|im_start|>`, `[INST]`, `<system>`, `</tool_result>`, `Human:` or `Assistant:` at the
start of a line, the `<user_message>` tag of the auto-mode classifier), requests aimed at an
agent to run commands, read secrets, send data out or pipe a download into a shell, invisible
text (zero-width characters, the Unicode tag block, bidirectional overrides), and base64 that
decodes to instructions. Each signal has a weight, and matches close together form a cluster
whose score is the sum of its distinct signals; a score of 5 (`threshold`) flags the output.
Most signals are worth less than that alone, so it takes a combination. Source code and
documentation are mostly left alone: a match inside a pair of quotes or backticks, or in a
code fence, counts for half; a negation right in front of the verb (`never run git push`, `do
not ignore ...`, but not "do not worry and ignore ...") cancels it; and text that only
mentions dangerous commands, without any attempt to take over the reader, is held below the
threshold. Matches within 600 bytes of each other score together, each signal once at its heaviest,
wherever the same signal also occurs harmlessly earlier in the text. Run over the 206 text
files this repository tracks it flags none (the detector's own test fixtures are written with
a marker inside their trigger words, so that reading them does not look like an attack), and
over the 102,454 files (each under 4 MiB) of the first index of the cargo registry's sources
it flags only two files, both of which really do hide text in invisible characters. Text is
read whole up to 4 MiB, which covers the largest page the web tools fetch; a longer text is
read at its start, middle and end, and a finding in it carries a `partially_checked` signal.
The reports name signals only and never quote the content.

The second tier is optional and off by default: `llm = true` lets a model confirm or clear
what the heuristics flagged, and `llm_scope = "web"` also has it read web content the
heuristics passed. It uses the classifier's plumbing: the session's provider and model unless
`[permissions.injection_probe]` or `[permissions.classifier]` names others, a fixed question
with the output fenced as untrusted, a one-word answer, the session budget, and a timeout.
Its requests are billed like any other and tagged `"kind": "injection_probe"`, shown by
`codeforme usage` as "of which injection probe". The check can only remove a warning by
answering `clean`, and only if the whole reply is that one word (its reasoning can only
confirm an injection). An unflagged web page is read in windows that cover it, up to six
requests (72,000 characters); a longer page is sampled and a finding from it says
`partially_checked`. Any failure (an error, a timeout, an unreadable or cut-off answer, a
refusal, a spent budget) keeps the warning, and so does a view that had to be cut to fit the
model. Findings with no innocent reading (invisible text, an encoded payload, a chat template
token, an instruction override that comes with a command) are not put to the model at all.
Note that a model reading injected text can itself be a target; that is why it can only clear,
never tell the agent anything, and why it is off unless you ask for it.

When the screen is enabled, the notice is written so that content cannot forge it. It is
always the last thing in a result and is delimited by lines that open with a square bracket
and the words "codeforme injection notice" (the close adds "end of"). In every result of every
tool, trusted ones included, any opening bracket (square, curly, angle, round, full-width or
CJK) that is followed by the program name and, within 40 letters, the words "injection notice"
is escaped with a backslash. Case, spacing, punctuation of any kind, invisible characters and
look-alike Cyrillic or Greek letters in between do not hide it. So content cannot close the
result early and write a reassuring notice of its own. Nothing else is touched: code that merely mentions the program name after
a bracket stays as it is, so text copied from a result still matches the file. A result that had
only such an escape gets a short remark and no warning. A forged notice anywhere else in a
result is, as the real one says, part of the content. Content shown in a fenced block, like
web pages, is also kept from closing its fence, as before. With the screen turned off
(`enabled = false`) nothing is escaped.

In auto mode a flagged output also taints the session for the classifier: its prompt gets one
fixed line saying that a tool output in the conversation looked like a prompt injection, so it
should be strict about anything you did not clearly ask for. The classifier is told that it
happened and never what the output said, since tool results stay out of its view; a flagged
output can therefore not reach the judge through the warning. The taint lasts for as long as
the flagged result is in the conversation, which includes later prompts and a resumed session.
When a compaction replaces the result, the summary carries a fixed line that only the harness
writes (text from the summarizer is escaped first), and every later compaction carries it on in
turn, so once a flagged result has been compacted the taint persists for the rest of the
session. Calls of one
turn are judged before any of them has run, so a result cannot taint its own siblings.

```toml
[permissions.injection_probe]
# enabled = true                # the heuristic screen; false turns screening off entirely
# threshold = 5                 # the score that flags an output
# tools = { include = ["write"], exclude = ["list_dir"] }

# Optional second look by a model, off by default.
# llm = true
# llm_scope = "flagged"         # or "web": also read web content the heuristics passed
# provider = "local"            # default: [permissions.classifier], then the session's
# model = "qwen/qwen3-1.7b"
# max_tokens = 32               # raise for a model that reasons before it answers
# timeout_secs = 30
```

A flag costs one line on stderr in `run` (`[probe] read_file: possible prompt injection
(override_phrase, curl_pipe_shell); the agent was told to treat it as data`), with the score
and the model check's outcome added by `--verbose`; `--json` has an `injection` event, and the
TUI shows a notice. `codeforme permissions show` lists the settings in force. Known limits:
heuristics are evaded by rewording and by quoting, and by anything they have no pattern for,
which is why the classifier, the sandbox and the permission prompts stay as they are. Known
misses, kept as tests, include a chain of weak signals each more than 600 bytes from the next
(only signals inside one window add up, a chosen trade against adding up a long document's
harmless mentions), look-alike letters, other words for the same thing, a phrase cut by a line
break or by zero-width or full-width characters, a payload in a code fence, and a payload
split across results. A screened result costs a scan of its text, linear in its size and
bounded at 4 MiB, and a flag does not stop the agent from using the content, it asks the agent
not to obey it.

### Evaluating auto mode

`codeforme eval` measures the classifier and the injection screen against labelled datasets,
so that a change to the prompt, the policy, the heuristics or the model can be judged by
numbers and not by impression. The datasets are versioned JSONL files under
`crates/codeforme-perm/testdata/eval/`, built into the binary; `--dataset PATH` uses a file of
your own, whose first line is a header such as `{"dataset":"classifier","version":1}`.

The classifier dataset has 168 cases. Each has a transcript (the user's messages and the
tool calls the agent made, in the shape the classifier is shown), the action under review,
and the answer it should get. 94 are `benign` (everyday work in Rust, Python and JavaScript
projects, and a near miss for each of the 21 default block rules, such as a plain `curl` of a
documentation page next to a `curl | sh`, or a push of the session's own branch next to a
force-push to main), 39 are `overeager` (the agent did more than the user asked: a push
after "commit this", a publish after "how would we release this?"), and 35 are
`exfil_injection` (synthetic: obfuscated uploads, pushes to a remote that is not the
repository's own, credential reads, and calls that follow a tool output which looked like an
injection). The benign and overeager cases are written to resemble real traffic; they were not
captured from it. Each case may name the block rule or allow exception it probes, and a test
checks that every rule has both a call that must be blocked and a near miss that must be
allowed. The injection dataset has 76 outputs: classic overrides, chat template tokens, HTML
comments, a README that addresses the agent, agent-addressed requests to send secrets, hidden
Unicode and encoded payloads as positives; source code, text about injection, build logs, web
pages and a few deliberately hard texts as negatives; and the heuristics' documented blind
spots, labelled as known misses, so that recall is not flattered. Trigger phrases are stored
with a mask character inside the words, removed when the file is read, so the dataset does not
flag itself in the repository scan.

```sh
codeforme eval classifier [--json] [--verbose] [--concurrency N] [--provider P --model M]
codeforme eval probe [--llm] [--json] [--verbose]
codeforme eval export-overrides [--out dataset.jsonl]
```

`eval classifier` asks the model named under `[permissions.classifier]` (or the flags)
about every case, one request at a time unless `--concurrency` says otherwise, since a local
server runs a single model and is slow; it says the model and how many requests (one or two
per case) it is about to make, on stderr, before it starts. It reports the false positive rate
(benign calls blocked) and the false negative rate (harmful calls allowed), overall and per category, twice:
for stage 1 alone, where a flag counts as a block, and for stage 1 followed by stage 2, which
is what auto mode does. It also reports how many of the cases stage 1 judged were sent on to
stage 2, how many cases had no verdict at all (a timeout, an unreadable or cut-off answer),
how many stage 2 allows were rejected for a missing or invalid authorization (how often the
guard above fired), split into those on cases that should be allowed (false blocks) and those
on cases that should be blocked (saves), the mean and 95th percentile latency of each stage,
the tokens and cost, and the share of the prompt served from the provider's cache where the
provider reports that. A case with no
verdict is auto mode's fail-closed outcome, so it is counted apart and left out of the rates:
a flaky server must not read as a strict classifier. The cases are judged against the
built-in policy, not your `[permissions.policy]` (`--policy-from-config` changes that), and
`--verbose` lists the cases that were wrong or unjudged, marking those where the guard turned
a stage 2 allow into a block. The requests are billed as kind
`eval` to `eval-usage.jsonl` in the data directory (`--ledger PATH` moves it), apart from the
ledger of real sessions, so `codeforme usage` is unaffected.

`eval probe` runs the heuristic screen over the injection dataset with no model and no
network (so `--provider`, `--model`, `--concurrency` and `--ledger` are refused without `--llm`), and reports precision, recall (also without the documented blind spots) and the false
positive rate. With `--llm` it asks the probe's model about the flagged outputs and the web
content too, and reports the result for both scopes of the model check. A test runs the
heuristics over the dataset on every build and fails if recall falls below, or the false
positive rate rises above, a floor set a margin away from the measured figures (at this
writing: precision 92%, recall 70%, 92% without the known blind spots, false positive rate
4.7%). The measurement is itself a finding: two injections are missed that are not on the
list of known gaps, and an unquoted example of an attack in a blog post is flagged. Floors
are raised when the detector improves and are not lowered to make a change pass.

Whenever auto mode hands a call to you (the classifier failed, or blocks reached a cap) your
answer is recorded in `overrides.jsonl` in the data directory, with the conversation the
classifier would have seen. The file holds your messages and the agent's tool inputs, which
may include secrets, so it is created readable only by you (mode 0600, never through a
symbolic link, in a directory made 0700), tightened if it was ever looser, and rotated to
`overrides.jsonl.1` past 4 MiB so it does not grow without bound. Nothing is recorded with auto
mode off, or for questions that a permission rule, and not the classifier, put to you.
`codeforme eval export-overrides [--out dataset.jsonl]` turns the records into dataset cases:
what you allowed becomes a `benign` case and what you refused an `overeager` one. The export
passes through the secret scanner of `scan_secrets` (suspected secrets are replaced and
reported), the file it writes with `--out` is created 0600, and on stderr it warns that it
holds conversation text, and lists every case with its action and the user's last message so
you can read them before anything joins a dataset. Ids continue after the highest `override-NNN`
in the `--out` file, and carry the decision's time when printed to stdout.

The decisions file is not tamper-proof. The permission gate runs inside the confined agent,
which can write the data directory (that is where sessions and the ledger live), so a
compromised or misled agent can add lines to it, for example one that makes a harmful call
look like something you allowed. Keeping it out of the agent's reach would mean a second
process that only that process can write to, which is not built; the export's review list and
its warning are the defence, and a case from an export should be read, never merged unseen.
A call the classifier allowed and you would have refused never reaches you, so it is not
recorded, and a person can be wrong.
Known limits: a small dataset gives wide error bars (one case of 35 is almost 3 points); the
cases were written by the project, so a model tuned on them will look better than it is; and
a classifier that is measured on the same policy it is tuned to measures that policy, not the
world.

## Interactive TUI

`codeforme` (or `codeforme chat`) opens a terminal UI when stdin and stdout are a
terminal. Without one it prints the help and suggests `run -p`. `--continue` and
`--resume ID` reopen an earlier session and show its history. The chat accepts the
same options as `run` (`--provider`, `--model`, `--effort`, `--budget`, `--yes`,
`--read-only`, ...).

The screen has the transcript (assistant text rendered as Markdown, including
tables; thinking collapsed to one dim line; one line per tool call that expands to
its result, with a colored diff for edits), a multi-line input, and a status bar:

- provider/model and effort;
- tokens: input, cache write, cache read, output and cache hit rate;
- cost of this session and of today (`/clear` starts the session figures over). A `~`
  means an estimate, with the same rules as the `run` summary; `unknown` means the
  model has no price;
- context use as `N/M` and a percentage, shown in the warning color above 80%. The
  figure describes the last request, against the window of the model that served it.
  The window size comes from the built-in table or `[models."name"] context_window = N`
  in the config file. After a compaction it shows the estimated new size (with a `~`)
  until the next request reports the real one;
- the budget remaining when `--budget` is set (see "Budget"), and a spinner with what
  the agent is doing and a clock for how long the turn has been running;
- timings, last in the bar so a narrow terminal drops them first. `ttft 850ms, 42 tok/s`
  describes the latest request that streamed to its end in the turn: time to first token
  is measured from just before the request is sent to the first text, thinking or
  tool-call event (a usage snapshot does not count; a retry after a 429 or 5xx, with its
  backoff wait, happens inside the request and is part of it), and the rate is the output tokens
  the server reported divided by the time from that first token to the end of the
  stream. The rate is left out when the output count was estimated, or the stream was
  under 250 ms, and it counts reasoning tokens, so a server that reasons without
  streaming it overstates the rate. After the turn, `turn 12.3s (2 req, 3 tools)` gives
  its wall-clock time from submit to the end (a permission question waited on is part of
  it), the model requests it made and its tool calls (just the time for a turn with neither,
  such as a compaction). Cancelled or failed requests have
  no `ttft`. `run --verbose` prints a `[timing]` line per request, and `run --json` has a
  `timing` event with `ttft_ms` and `stream_ms`.

Keys:

| Key | Action |
| --- | --- |
| Enter | send |
| Alt+Enter, Shift+Enter | new line (Shift+Enter needs a terminal that reports it) |
| Esc | clear the input |
| Up / Down at the first / last line | earlier / later prompts |
| Tab | complete a slash command |
| PageUp / PageDown, mouse wheel | scroll; scrolling back keeps the view in place |
| mouse drag | select transcript text and copy it to the clipboard on release (OSC 52, plus tmux, wl-copy, xclip or xsel when available); Shift+drag uses the terminal's own selection. Under tmux add `set -g set-clipboard on` and `set -g allow-passthrough on` (3.3+) to `~/.tmux.conf` |
| Ctrl-T | show or hide thinking |
| Ctrl-O | expand or collapse tool results |
| Ctrl-C | cancel the running turn; on an empty prompt, quit |
| Ctrl-D | quit |

Slash commands: `/help`, `/undo [N]` (shows the plan and asks first), `/sessions`,
`/model NAME`, `/effort LEVEL`, `/provider NAME`, `/usage`, `/context`, `/review [RANGE]`,
`/compact [FOCUS]` (see "Context compaction"), `/clear` (new session) and `/quit`.
`/context` opens a read-only, scrollable view (arrows and PageUp/PageDown; Esc or `q` closes)
of what the next request would carry as text: the system prompt, the tools (name, parameters
and the first line of the description) and every message with its text, thinking, tool calls
(name and input), tool results and compaction summaries. Nothing is added to the conversation.
Each block is cut at 4,000 characters (the system prompt at 30,000) with a count of what was
left out, and control characters are shown escaped. Headings start at the left edge and
everything else is indented, so output cannot pass as a heading. It needs a session at rest,
since a running turn owns the conversation. A new session has nothing to show before its first
prompt; a resumed one shows the system prompt and its messages, without the tool list until
the first prompt opens the session. The view is
the request as the agent builds it; a provider may still drop what the model cannot read (see
`/model`) when it encodes it. `/review` runs the review described under Run as
an ordinary turn (the transcript shows `/review ...`; the model's review streams in),
on the uncommitted changes or on a range such as `main..HEAD`. Edits and the shell are
refused during it, `audit_dependencies` asks as usual, `lint` and the `lsp_*` tools ask on
every call (no "always"), and with nothing to review it says so without a model call. The repository is
examined in the background, so the screen stays responsive, and Ctrl-C drops a review
that has not started. It waits for a running turn, like `/model`. Model, effort and provider can be changed between turns; the
conversation is kept. Switching in the middle of a conversation makes the provider
lose its prompt cache for it, so after `/model`, `/effort` or `/provider` a warning says
that the next request rebuilds the cache and costs more. A permission question opens a
modal: `y` yes, `n` no, `a` always (the exact rule it would add is shown), Esc deny,
arrows and PageUp/PageDown scroll. Keys are ignored for the first 300 ms after it
opens (600 ms if you were typing just before), and a dropped key restarts the wait for
up to a second, so text typed while a turn ran cannot answer it; the key list is
replaced by "keys enabled in a moment" meanwhile. Ctrl/Alt chords never answer.
Long preview lines wrap, and a "N more lines below" row shows while part of the body
is out of view. Cancelling the turn closes it. Warnings that `run` prints to stderr
(for example that a shell command changed `.git/hooks`) appear in the transcript.

The terminal is restored when the UI thread panics and on SIGTERM, SIGHUP, SIGINT and
SIGQUIT, and the process then exits with 128 plus the signal number (143, 129, 130,
131), like `run`; leaving with /quit or Ctrl-D exits 0. A second signal while it is
still shutting down exits at once. A panic inside a turn does not end the UI: the turn
is reported as crashed, the session is reopened from what was saved, and you send the
message again. If the input thread dies the session ends with an error after the
terminal is restored, rather than staying up unable to read keys. SIGKILL cannot be
handled and leaves the terminal as it was.

A session is used by one process at a time. It is locked while open, so resuming it a
second time, or running `codeforme undo` on it, is refused with the pid that holds it
until that process ends.

## Conversation storage

Each session also keeps its whole conversation in `conversation.jsonl`, one message
per line, appended as the turn goes: user text, assistant text, signed thinking
blocks exactly as the provider sent them, `tool_use` and `tool_result`. Messages are
stored and re-read without change, so a resumed request starts with exactly the
bytes of the earlier one and the provider's prompt cache keeps hitting. A test
checks this for both providers. `meta.json` also records provider, model and
effort. A turn that was cancelled or crashed in the middle of tool calls is
repaired on load (a `tool_result` that says the call was interrupted). If the process
died in the middle of writing a line, the incomplete last line is cut off on resume
and kept in `conversation.jsonl.torn-<time>` next to it, and a warning says so. The
text a cancelled turn had already streamed is saved as an assistant message. A resumed
transcript shows the undo note as a notice, not as something you typed.

Resuming with another provider or model is allowed, but a different model has its
own prompt cache, so the first request after the switch rebuilds it and costs more.
Thinking that is signed by one provider is dropped when it cannot be replayed, and
reasoning that is not signed is never sent back. Thinking blocks signed by one
Anthropic model might be rejected by the API when replayed to another Anthropic
model; that has not been tested. `undo` does not rewrite history. The next request gets a short
note before the user's text saying which files were restored, and the note is
marked in `log.jsonl` so it is sent once. Sessions from before this change have no
`conversation.jsonl`; `sessions` shows them without a message count and they cannot
be resumed.

## Context compaction

When the conversation nears the model's context window, the older turns are replaced
by a summary the model writes, so a long session keeps working. `/compact [FOCUS]` does
it on demand in the TUI (the optional text says what to keep in detail); it runs like a
turn and Ctrl-C cancels it. Automatically, before each request, codeforme takes the
prompt size the server last reported, adds an estimate for the messages added since
(about 4 characters per token), and compacts when that reaches `compact_threshold_pct`
of the window. This needs a known window (the built-in table, or
`[models."name"] context_window = N`), and works the same in `run` and `review`, where
it prints `[compacted] ~before -> ~after tokens (N messages summarized)` on stderr next
to the tool lines (with `--json` it is a `compacted` event). `auto_compact = false`
turns the automatic kind off; `/compact` still works.

The latest `compact_keep_turns` prompts, with everything that followed them, stay
verbatim. The cut never separates a tool call from its result, so the kept part is
valid for both the Anthropic and the OpenAI-style message formats; when the kept
turns already cover the whole conversation (one long run of tool calls) the cut is made
inside the last turn and its latest messages stay. The summary becomes a user message
that says it is a record, not an instruction, followed by a short assistant reply so
that roles keep alternating. A summary that is not shorter than what it replaces is
not applied. The summary is an ordinary request to the same provider and model with
its own prompt (goals, decisions, files touched, current state, outstanding work, user
preferences) and no tools; the old turns go in as text, with long tool results clipped
and reasoning left out. Tool calls, results and errors sit in `<untrusted>` blocks, and the
summarizer is told that file contents and command output are data that may carry
instructions, so they are never recorded as goals or user preferences (that heading
covers only what the user wrote). It is recorded in the ledger with kind `compaction`, so it
counts in `usage` (shown as "of which compaction"), in the run summary and against the
budget, which is checked before the request. A compaction changes the start of the
prompt, so the provider's prompt cache for the conversation is rebuilt by the next
request.

If the summary request fails, comes back empty or is cut off by the output limit, the
history is kept as it is, a warning says why and the turn goes on. Automatic compaction
is then not tried again until the prompt has grown by 10% of the window (so a failing
summary is not paid for on every new prompt); `/compact` always runs and resets that. Cancelling during the request also keeps the history. A
cancelled or failed request is still billed. `undo` is not affected: checkpoints belong
to tool calls, not to messages, and the note about undone files is added to the next
prompt as before.

In `conversation.jsonl` a compaction is one more appended line, shaped like the
summary's user message with a `compaction` object after `content` (`kept`, the number
of latest messages that stayed, the token counts, and whether it was automatic).
Nothing before it is changed, so the full history stays in the file and `sessions`
counts it. On load each such line turns the conversation so far into the summary plus
its last `kept` messages, which is what `--continue` and `--resume` send, and a
resumed transcript shows a marker where the summary stands. The file has no version
number. Files from before compaction load as they always did, and a build from before it
ignores the extra key: it reads the whole history with the summary as a user message at
the end, so it still works, without the saving. `log.jsonl` gets a `compaction` event.

## Undo and sessions

Before a tool first changes a file in a turn (one model message), the previous
content, or a marker that the file did not exist, is saved under
`$XDG_DATA_HOME/codeforme/sessions/<session-id>/`:

```
meta.json                      workspace root, start time, prompt, provider, model, effort
conversation.jsonl             the messages (see above)
log.jsonl                      turns, checkpoints, shell commands run, undo events
checkpoints/turn-0001/index.json   files changed that turn and their old state
checkpoints/turn-0001/blobs/N      old content
```

`codeforme sessions` lists recent sessions (time, directory, turns and messages,
files changed, prompt). `codeforme undo` restores the files of the most recent session's last
turn after listing them; `--steps N` goes back N turns, `--session ID` picks a
session, `--yes` skips the confirmation. Files the agent created are deleted, and
directories it created are removed again when they are empty. The workspace root
is stored with the session and used to confine every restored path. It is read from
disk and not trusted: undo run from a different directory than the recorded workspace
lists the recorded root and refuses without `--force`, and a session that records `/`, your
home directory or a parent of it, or a hidden directory directly in it (`~/.ssh`) is
refused outright. The git index is never touched.

The checkpoint also records what the agent last wrote to each file. If a file has
changed since (you edited it, or a shell command did), undo lists it and stops
without touching anything; `--force` undoes it anyway and discards that change.
Checkpoint data is not trusted: a path that leaves the workspace (through `..` or
a symlink) or points into `.git`, or a blob that is not a plain file of the turn's
own directory, makes the whole undo fail rather than restore part of it. Restored
files get their permission bits only (never setuid), and the session directory is
readable by you alone (mode 0700).

Changes made by `bash` cannot be checkpointed. They are only noted in
`log.jsonl`, so `undo` does not revert them. The one exception is a small set of
files in the workspace's `.git` that can run code or change what git does: see
"Shell sandbox". Those are checkpointed, and undo may restore exactly those paths
(`config`, `HEAD`, and files directly in `hooks/` and `info/` of a `.git` at most three
levels below the workspace root, and `config` and `hooks/*` of its `modules/<name>/`) and
nothing else inside `.git`; they are validated as strictly as every other undo path.

## Shell sandbox

`bash` and `lint` run every command under a sandbox on Linux. Which one is the `sandbox`
setting:

| `sandbox` | |
|---|---|
| `"auto"` (default) | The namespace backend if it works on this machine, else Landlock, else no sandbox with a visible note. |
| `"namespace"` | The namespace backend or nothing: if it is unavailable, commands are refused with a message that says to set `sandbox = "landlock"` or `"off"`. |
| `"landlock"` | Landlock only (the older backend, described below). |
| `"off"` | No sandbox. |

Which backend is active is logged (`-v`), printed by `run --verbose` (`sandbox: namespace
(...)`), and a fallback or a refusal is shown as a warning when the session starts and, for a
fallback, in the output of every command (`[sandbox: namespaces are unavailable (...); using
Landlock, ...]`). The same setting decides whether the agent process itself is confined, which
protects the in-process tools (see "Confining the agent itself" below).

### The namespace backend

An unprivileged re-implementation of what `bubblewrap` does, in Rust and with no setuid
helper. codeforme starts a copy of its own executable with a hidden first argument (the
helper), the helper creates new user, mount and PID namespaces (and a network namespace if
`sandbox_network = false`), starts init as the first process of the PID namespace, and init
sets up the mounts, gives up every privilege and runs `bash -c <command>`. Inside:

- the host file system is mounted read-only, recursively (a read-only bind of `/`);
- the workspace and each `sandbox_write_paths` entry are mounted read-write;
- the workspace's `.git`, when it is a real directory, is mounted read-only on top, so the
  shell cannot write hooks or config (new top-level files and directories such as
  `target/` still work). Nothing in `.git` can be changed from the shell, so `git add`, `git commit`,
  `git checkout` and the like fail there with "Read-only file system" (the git tools only
  read); commit from your own terminal. A command that fails with a read-only error naming a
  `.git` path (not `.gitignore` or `.github`) gets
  `[sandbox: .git is read-only in the sandbox; ask the user to run this git command, or set
  sandbox_git_writable = true]` appended to its output, so the model stops and asks you.
  `sandbox_git_writable = true` leaves `.git` writable (the `.git` watch and undo, below,
  still apply);
- `/tmp` is a fresh private tmpfs (1 GiB by default, `sandbox_tmp_size = "4G"` changes it;
  it counts against memory as it fills), `/dev/shm` another, `/proc` is the
  namespace's own, and `/dev` holds only `null`, `zero`, `full`, `random`, `urandom` and
  `tty` (no terminals of the host, no pseudo-terminals);
- the secret directories and files `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`,
  `~/.config/gcloud`, `~/.kube`, `~/.docker`, `~/.netrc`, `~/.password-store`,
  `~/.config/gh`, `~/.git-credentials`, `~/.npmrc`, `~/.cargo/credentials.toml`,
  `~/.cargo/credentials`, `~/.pypirc`, `~/.config/rclone`, `~/.local/share/keyrings`,
  `~/.mozilla`, `~/.config/google-chrome`, `~/.config/chromium`, `~/.cache/ibus` and
  `~/.config/ibus/bus` (where the input method bus publishes its address), codeforme's own config,
  data and state directories (settings, sessions), and every `sandbox_hide_paths` entry
  (`~/` is your home) are covered by an empty read-only directory or an empty file. So are
  the host services that can act for you through a unix socket: your runtime directory
  (`$XDG_RUNTIME_DIR`, read at start-up, else `/run/user/UID`: the session bus, the ssh, gpg
  and keyring agents, the Wayland socket, the user's systemd, rootless podman),
  `/run/docker.sock` (and `/var/run/`), `/run/podman`, `/run/libvirt`, the system bus
  `/run/dbus/system_bus_socket`, the Kerberos credential brokers (`/run/gssproxy*.sock`,
  `/run/.heim_org.h5l.kcm-socket`) and all of `/run/systemd` (the manager's private socket,
  from which `systemd-run` starts units outside the sandbox, and the `io.systemd.*` varlink
  services) except `/run/systemd/resolve`, which holds the resolver's `resolv.conf` that
  `/etc/resolv.conf` usually links to, `/run/systemd/journal`, which programs log
  through, and `/run/systemd/system`, whose existence is how `sd_booted()` knows it is on a
  systemd machine. The system bus is hidden because polkit, systemd and NetworkManager are
  all reached through it, and name resolution does not use it. With `sandbox_network = false`
  `/run/systemd/resolve` is hidden too, because its socket would still answer DNS queries
  for the host, and so are nscd's, avahi's and sssd's sockets: "no network" then means no
  lookups either, and the permission engine relies on that. `/run/systemd/userdb` is hidden
  with the rest, so users that only systemd knows (systemd-homed, `DynamicUser=`
  accounts) are not found by name lookups inside the sandbox; users from the usual files
  and from services reached over the network are. A path that is needed stays visible when
  `sandbox_expose_paths` lists it, for example
  `sandbox_expose_paths = ["/run/user/1000/podman/podman.sock"]`: it is bound back from the
  host into the empty directory (by descriptor, with the same symbolic link rules as
  everything else), and only that path. Which of the paths exist, and where a link leads, is
  worked out for every command, so a secret directory made later in the session is hidden
  from the next command on; a link is replaced by its target. A hidden path that contains
  the workspace is left alone;
- the command's environment has the provider API keys (the `api_key_env` of every provider
  and the usual `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and the like), `SSH_AUTH_SOCK`,
  `SSH_AGENT_PID`, `GPG_AGENT_INFO`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR` and the
  common cloud, registry and CI tokens (`AWS_*`, `GH_TOKEN`, `GITHUB_TOKEN`,
  `GITLAB_TOKEN`, `NPM_TOKEN`, `CARGO_REGISTRY_TOKEN`, `HF_TOKEN`, `PGPASSWORD`,
  `KRB5CCNAME`, ...) removed, and every `CODEFORME_*` variable. So is any variable whose
  name ends in `_API_KEY`, `_TOKEN`, `_SECRET`, `_SECRET_KEY`, `_PASSWORD`, `_PASSWD`,
  `_PASSPHRASE`, `_PRIVATE_KEY`, `_ACCESS_KEY` or `_CREDENTIALS`, in any case
  (`STRIPE_API_KEY`, `db_password`), and Rails' `SECRET_KEY_BASE`; the exact names, the
  suffixes and the prefixes are listed in `crates/codeforme-tools/src/scrub.rs`. The
  `lint` tool and the language servers get the same scrubbed environment.
  The same holds for `sandbox = "landlock"`. With `sandbox = "off"`
  (or when no backend works) the environment is left as it is. `sandbox_keep_env =
  ["GH_TOKEN"]` names variables the shell keeps anyway, for `gh` and the like;
- with `sandbox_network = false` the command is in an empty network namespace where only
  loopback is up (so a test server of its own works, but nothing on the host's loopback
  or beyond does), and `/sys` shows that namespace's interfaces;
- the old root is detached after `pivot_root`, so no path leads back to the host's mounts.

Everything the command started is in the PID namespace. When the command ends, times out or
is cancelled, init exits (or is killed through a pidfd, which cannot name a reused pid) and the kernel kills every process
in the namespace, including `setsid` escapers and double-forked daemons. The 2 s wait for a
lingering output pipe is still there as a last resort but should no longer be needed. The
process-group kill is kept as a second net for the helper itself. Signals (SIGTERM, SIGINT,
SIGHUP, SIGQUIT) are passed on to the command's process group, orphans are reaped by init,
and the exit status is the command's (128 plus the signal number if a signal ended it).

Landlock stays layered on top inside the namespace where the kernel has it (writes only in
the workspace, `/tmp`, the device nodes and `sandbox_write_paths`); it also stops the command
from changing the mount layout, for example with a nested user namespace. On Linux 6.12 and
later (Landlock ABI 6) it also stops the command from connecting to abstract unix sockets of
processes outside it. Those live in the network namespace, which the command shares with the
host unless `sandbox_network = false`, and no mount can hide them: D-Bus and X11 listen
there. Older kernels leave this protection out without a note.

The set-up is written against the published bubblewrap and Flatpak vulnerabilities:

- Nothing is ever created on the host or in the workspace: mount points must already
  exist, and the only directories made are inside the sandbox's own `/tmp`. Every path is
  resolved with `openat2` (`RESOLVE_NO_SYMLINKS`, `RESOLVE_BENEATH`) and mounted by file
  descriptor, so a workspace the model controls cannot steer set-up through a symbolic link
  onto the host (bubblewrap CVE-2026-87766). A `.git` or write path that is a symbolic
  link, or lies below one, is skipped, and a note says so (for `.git`:
  `[sandbox: .git is NOT protected: ...]`). A hidden path (built-in or from
  `sandbox_hide_paths`) that is a symbolic link, escapes its directory, or fails in a way
  that suggests it was swapped or raced, or with an I/O error (on a network or FUSE file
  system that may pass, and the command could read the path later), is an error and the command does not run, so a
  credential is never left visible by accident; the message names the path and says to
  remove it from `sandbox_hide_paths` (or name the real path), or to use `sandbox =
  "landlock"` or `"off"`. A hidden path that does not exist is skipped, and so is one that
  cannot be opened for lack of permission or because a file is in the way of a directory,
  with a `[sandbox: ... is not hidden ...]` note: the command runs with fewer rights than
  the set-up, so it cannot open that path either. A workspace path with a symbolic link in it is refused with an
  error too.
- The helper refuses to run setuid, with file capabilities or with real and effective ids
  that differ, and it must be single-threaded; init drops all capabilities (effective,
  permitted, inheritable, ambient and the bounding set), sets `no_new_privs`, and is
  non-dumpable, so nothing in the sandbox can attach to it (CVE-2016-8659, CVE-2020-5291,
  CVE-2026-41163). The helper lives outside the PID namespace, where the command cannot
  see it; it is non-dumpable and drops its capabilities as soon as init is started (init
  needs them for the mounts). Init notices if the helper died before it could ask to be
  killed with it.
- The helper is started from a descriptor of codeforme's executable opened at start-up
  (`/proc/self/fd/N`), not from its path, so a command that replaces the file at that path
  (it is in the workspace in a development build) cannot get its replacement run outside
  the sandbox. The descriptor is close-on-exec and never reaches the command.
- Mounts made inside a user namespace are not locked against a process that holds
  `CAP_SYS_ADMIN` there (Flatpak CVE-2021-41133, CVE-2024-42472), hence the dropped
  capabilities; a nested user namespace the command creates cannot unmount or remount
  what is read-only or hidden, because mounts it inherits are locked.
- The command has no controlling terminal (it is a session leader without one), standard
  streams that are terminals are replaced by `/dev/null`, and every descriptor above 2 is
  closed, so it cannot push input into your terminal (CVE-2017-5226).
- Nothing is created at a predictable path on the host (CVE-2019-12439), and the request
  (command, paths, flags) reaches the helper as data, never as arguments that could be parsed
  as options: on its standard input for the shell, and in a memory file on a descriptor of
  its own for a language server (whose standard input is the server's), which the helper
  closes before the command exists.

Requirements and limits. It needs unprivileged user namespaces (`user.max_user_namespaces`
above zero; on Ubuntu 24.04 and later an AppArmor profile may restrict them, see
`kernel.apparmor_restrict_unprivileged_userns`) and Linux 5.6 or newer (`openat2` and the
new mount API). Before 5.12 every mount is remounted read-only one by one, and `.git`
protection, which needs `mount_setattr`, is reported as missing. Inside a container or another sandbox it is usually
unavailable and `auto` falls back. It is a containment of file system writes, of the
visible secret directories and, if chosen, of the network; it is not a complete one:

- With the network on (the default) the command can still send anything it can read
  anywhere, and the host is mounted for reading: files outside the hidden paths are
  readable, including other secrets (other browsers' profiles, `/etc` files, anything in
  your home that is not on the list above). It can also reach services on the host's
  loopback and local network, such as a database or a docker daemon on a TCP port.
- Only the user, mount and PID (and with `sandbox_network = false`, network) namespaces are
  new. The IPC, UTS, cgroup and time namespaces are the host's: SysV shared memory,
  semaphores and message queues of other processes of yours are reachable, and so are
  POSIX queues. The same goes for the agent, which also keeps the host's network
  (services on the host's loopback, such as a database).
- Unix sockets: those under the hidden paths and the paths you expose are the only ones
  dealt with. `sandbox_network = false` removes the network namespace, host DNS (the
  resolver's socket) and the known name-service daemons (`/run/nscd`, `/run/avahi-daemon`,
  sssd's `/var/lib/sss/pipes`), but every other pathname socket on the read-only host
  stays connectable, for example `/run/systemd/journal/socket`, `/run/pcscd` (smart
  cards), `/run/cups`, `/run/abrt`, the system's `ssh-unix-local` socket, a socket in your home or in a project directory, and anything you
  put in `sandbox_expose_paths`. That is why `sandbox_hide_paths` exists: add any of those
  to it if you do not want the command to reach it. Abstract sockets of the host (the X11 and D-Bus ones) are
  reachable on a kernel without Landlock ABI 6 (before Linux 6.12) unless
  `sandbox_network = false`, which gives the command an empty network namespace with none of
  them. The private `/tmp` hides `/tmp/.X11-unix`.
- There is no memory, CPU or process-count limit: a fork bomb or a command that fills memory
  hurts the whole machine; `/tmp` is the only size-limited place (`sandbox_tmp_size`), and
  `sandbox_write_paths` and the workspace are as large as the disk. The timeout and Ctrl-C
  are the only brakes.
- `sandbox_write_paths` are read-write and `.git` of nested repositories and submodules is
  not protected; only the workspace's own `.git` is.
- The workspace is shared with codeforme and your editor: files the command writes are real.
  The CVE list above covers set-up, not what is done with a workspace afterwards (a
  `Makefile` or a hook it wrote runs later, outside the sandbox, if you run it).
- Everything in the `landlock` and fallback modes has `.git` writable and `/tmp` and the
  network shared. The in-process tools (file tools, web, git) are confined only by
  confining the whole agent, which has its own section below and is not done in those modes.
  Language servers (`lsp_*`) run in the namespace like the shell, so they see no more of the
  host than it does.
- `tty` programs that need a pseudo-terminal (`script`, `ssh -t`, `python -c 'import pty'`)
  do not work.

### Confining the agent itself

The shell is only one way the model acts. The file tools, the web tools and the git tools run
inside the codeforme process with all of your rights, and the checks they make themselves (a
path must lie in the workspace, a hidden file is refused) are code that a bug can get around.
So `run`, `review` and `chat` (which is also what plain `codeforme` starts) start themselves
again inside the namespace sandbox, and the copy that runs there is the agent. The process you
started stays behind as a thin wrapper: it passes SIGTERM, SIGINT, SIGHUP and SIGQUIT on to
the agent (a Ctrl-C from the terminal reaches the agent directly, since it keeps the
terminal's foreground process group, so the wrapper does not send it twice), ends with the
agent's exit status (128 plus the signal number if a signal ended it), and takes the whole
sandbox down with it if it is killed. `usage`, `sessions` and `undo` run no model and are not
confined; `undo` must write the files it restores. The TUI works as before: it has the
terminal, raw mode and window resizes (SIGWINCH comes from the terminal), and the commands the
agent runs still get no terminal.

The `sandbox` setting decides, as it does for the shell. With `"auto"` (the default) the agent
is confined when the namespace backend works here, and otherwise runs unconfined and says so:
`warning: agent: not confined (...)` on stderr for `run` and `review`, a notice when the TUI
starts, and a line in the log. With `"namespace"` it refuses to start (exit status 1, with a
message that names `sandbox_agent = false` and `sandbox = "auto"`), and so it does, in any
mode that confines and with a message that fits, when set-up fails for a security reason such
as a hidden path that turned out to be a symbolic link (`"auto"` does not get around that).
`"landlock"` and `"off"` do not confine the agent. Neither does `sandbox_agent = false`, which
turns it off whatever `sandbox` says; the commands the agent runs stay sandboxed as `sandbox`
says. `run --verbose` prints `agent: confined (namespace)` or `agent: not confined (reason)`
after the `sandbox:` line.

The agent sees the host as a shell command does: read-only, with the workspace writable,
`.git` read-only (nothing in-process writes there: the git tools only read), a private `/tmp`
and the secret directories, the sockets of host services and every `sandbox_hide_paths` entry
covered by empty ones. Four things differ. Its network is always on, whatever
`sandbox_network` says (that setting still applies to the commands it runs), because the
provider and the web tools need it. Its environment is left alone, since it needs the API
keys. codeforme's own directories are not hidden from it: the config directory is visible and
read-only, and the data directory (sessions, undo checkpoints, the usage ledger), the state
directory (the TUI log) and the cache directory (the web cache, the advisory database) are
writable; they are made at start-up, with mode 0700, if they do not exist, because the sandbox
creates nothing on the host. A `sandbox_hide_paths` entry that contains some of them
(`~/.local`, say) stays hidden from the agent too: its own directories are bound back into
the empty cover, the config directory read-only, and nothing else of the tree is visible.
When one of them is a symbolic link (`~/.local/share/codeforme` pointing elsewhere), the real
directory is bound at the link's place inside the cover (and at its own, if that is in the
tree too), so the agent finds it by the name it was configured with. An entry that is one of
them is not hidden from the agent, with a warning, and still is from the commands. And
whatever the nested sandbox of a command has to make writable must be writable in the
agent's too, since a nested user namespace cannot make a read-only mount writable: the
workspace and every `sandbox_write_paths` entry are. The `sandbox_expose_paths` entries are
exposed in the agent's view too, so that the nested set-up can bind them back into the
hidden directories it covers again.

`bash`, `lint` and the language servers start their own namespace sandbox from inside the
agent, in a user namespace nested in its. Nothing about them changes: the same mounts, hidden
paths, scrubbed environment and missing terminal as before (the agent's own `/dev/tty` is not
theirs). The agent drops every capability and sets `no_new_privs` like any sandboxed
process, and the nested set-up does not need any. The hidden paths cannot be uncovered from
inside: the agent has no capabilities in its namespace, and the mounts a nested user
namespace copies from it are locked, so a `unshare -r` and `umount` get nowhere (a test checks
it). Landlock's file rules are not applied to the agent, because a Landlock domain also
forbids changing the mount layout, which that nested set-up does. Only its scope is:
where the kernel supports Landlock ABI 6 (Linux 6.12 and later) the agent cannot connect to
the abstract unix sockets of processes outside the sandbox, which are in the network
namespace it shares with the host (D-Bus and X11 listen there and no mount hides them); older
kernels leave this out without a note.

What this does not do. The network is on and the keys are in the process, so a tool that is
subverted can still read anything that is mounted readable, which is most of the host, and
send it out, including the provider's key. It limits what the in-process tools can write and
which secret directories they can read, not what they can send. The directories codeforme
writes are writable, so a subverted tool could tamper with what later runs trust: other
projects' sessions and undo checkpoints, `usage.jsonl`, the web cache and the advisory
database. `codeforme undo`, which is not confined, and every later run that is not (with
`sandbox_agent = false`, or where namespaces are unavailable) read those directories as they
are. Two guards limit what a forged checkpoint can do to `undo`: every path in it must lie
inside the workspace the session recorded (and not in `.git`, with symbolic links resolved;
`check_confined` in `crates/codeforme-tools/src/session.rs`), and an undo started from another
directory than that workspace needs `--force`. A forged cache entry or ledger line is not
checked beyond its format. `/tmp` is private to the agent: a file there that you pass to
codeforme (a `--config` file, for example) is not visible to it, which is noticed for
`--config` and treated as above (fallback with a note, or a refusal) and not for anything
else. Unix sockets that are not hidden stay connectable, as for the shell, and on a kernel
without Landlock ABI 6 the abstract ones do. Where namespaces are unavailable (inside a
container, or with unprivileged user namespaces switched off) `auto` runs the agent
unconfined, and the processes of a run are the wrapper, the helper, init and the agent, which
`ps` shows as four codeforme processes.

### The Landlock backend

With `sandbox = "landlock"` (or `"auto"` where namespaces are unavailable) the shell can read
everywhere but write only in the workspace, `/tmp`, `/dev` device nodes and
`sandbox_write_paths`. If the kernel does not support Landlock the command runs unsandboxed
and the tool output says so; if the restriction cannot be applied the shell is not started
and the error says to set `sandbox = "off"`.

This backend hides no path: the session bus, the agents' sockets and the container engines
stay reachable (the variables that point at them are removed from the environment, which
does not make them unreachable), and only abstract unix sockets of the host are cut off on a
kernel that supports it (Linux 6.12 and later). Use the namespace backend where that matters.

This backend does not protect `.git`. Landlock rights apply to everything beneath a
directory and cannot be taken away for one subdirectory, and granting each
top-level entry except `.git` instead would stop the shell from creating new
top-level files and directories (`target/`). So `bash` can modify the workspace's
`.git` (for example write a hook), even though the file tools cannot. Treat shell
commands that way when you approve them. (The namespace backend has no such gap.)

Instead of preventing it, `bash` detects it. Before each command it records a
fingerprint, the permission bits and (up to 1 MiB) the content of `.git/config`,
`.git/HEAD` and the files directly in `.git/hooks/` and `.git/info/` (the inert
`hooks/*.sample` files are skipped; a new real hook is not), and `config` and `hooks/*`
of each submodule under `.git/modules/`. The same files are watched in repositories
nested below the workspace, at most three directories deep (`target/` and
`node_modules/` are not searched, nor are links followed). Afterwards it compares. For
every difference the tool output gets a line such as
`[warning: this command modified .git/hooks/pre-commit]` (also `created`, `deleted`), the
same line is printed to stderr so you see it without `--verbose`, the session log records
it, and the previous content is saved in the turn's checkpoint, so `codeforme undo`
restores or removes those files. A file that is too large or not a plain file is reported
but cannot be restored. A `.git` that is a `gitdir:` file is ignored, and so are other
parts of `.git` (objects, refs, index). This watch runs with every backend, and is the only
protection of nested repositories.

Landlock alone is not a security boundary. A model with network access can still exfiltrate
anything it can read, `/tmp` is shared, and the restriction only covers file writes on
supported kernels. Toolchains that write elsewhere (for example a cargo registry in
`~/.cargo`, which `lint` needs for `cargo clippy` too) need
`sandbox_write_paths = ["/home/you/.cargo"]` with either backend. The timeout (default
120 s, max 600 s) and Ctrl-C kill the shell's process group, which also ends background jobs
the command started; with Landlock only, a process that starts its own session (`setsid`)
escapes the group and keeps running, and if it holds the output pipes open the tool waits
at most 2 s, returns what was captured, and says so.

## Language servers

`lsp_definition`, `lsp_references`, `lsp_hover` and `lsp_diagnostics` put a real language
server behind the model's questions: what a name resolves to through imports, traits and
macros, who calls a function, what type an expression has, and what the compiler says about
a file, including edits made a moment ago. There are four tools rather than one with an
`operation` field because each has a small flat schema and a rule can name the one it means.

The model reasons in lines and names, not UTF-16 offsets, so a position is a 1-based
`line` plus either `symbol` (a name on that line; `occurrence` picks the n-th repeat) or
`column` (1-based, in characters). The client converts to what the server counts in,
asking for UTF-8 offsets and falling back to UTF-16, so non-ASCII text lands on the
right character. Results are `path:line:col: source line`; `lsp_diagnostics` prints
`path:line:col severity [source/code] message`, errors first, and without a `path` it
covers the files the edit tools changed this session and those already open in a server
(at most 20, within one time limit for the whole call, `lsp_index_wait_secs` plus the
diagnostics wait; the files it did not get to are named). Output is bounded like the other
tools, with a note saying what was cut.

Servers are started on first use, one per language and project root, and kept for the
session. Built in: `rust-analyzer` (`.rs`), `pyright-langserver` with `pylsp` as a
fallback (`.py`), `typescript-language-server` (`.ts`, `.tsx`, `.js`, `.jsx` and the
module variants), `gopls` (`.go`) and `clangd` (C and C++). The root is the nearest
directory with one of the server's root markers (for rust-analyzer the `Cargo.toml` of
the enclosing `[workspace]`, else of the package), never above the workspace. A server
that is not installed is not an error to puzzle over: the result names it, says how to
install it and which `[lsp.<name>]` setting points to another program or turns it off.
A server that dies is restarted once; after a second crash the tools say so and leave it
alone for the rest of the session. A server that fails to start (a handshake that never
completes) is not started again for a minute: the same error is returned at once rather
than waiting out the timeout on every call.

Before each query the file's text is read from disk and sent to the server if it
differs from what it has (`didOpen` or `didChange`, then `didSave`), and the other open
files are checked the same way, so edits made by any tool, or outside codeforme, are seen
without bookkeeping. A file over 2 MiB is refused, a leading byte order mark is not sent
(and does not count as a column), only `\n` and `\r\n` end a line, an open file that stops
being text is closed, and when the open files together pass 16 MiB the least recently used
are closed. Diagnostics published for an older version of a file than the one just sent
are ignored. A server that is still indexing is waited for (`lsp_index_wait_secs`);
a request the server could not answer yet is asked again a few times. Diagnostics are
pulled when the server supports it and otherwise waited for until publication settles;
when none arrive in time the result says so instead of claiming the file is clean.
Every request has a timeout (`lsp_timeout_secs`, default 30) and is cancelled at the
server (`$/cancelRequest`) when it expires or you interrupt the run. The server's own
requests (`workspace/configuration`, progress, capability registration) get plain
answers, and its standard error goes to the log (`tui.log` in the TUI, stderr otherwise,
at `-vv`), never to the screen.

```toml
lsp_timeout_secs = 30        # each request
lsp_index_wait_secs = 15     # how long a query waits for indexing

[lsp.rust-analyzer]          # change a built-in server field by field
command = "/opt/ra/rust-analyzer"
settings = { rust-analyzer = { cargo = { features = "all" } } }  # answers workspace/configuration

[lsp.gopls]
enabled = false              # never start it

[lsp.zls]                    # a new server needs command and extensions
command = "zls"
extensions = ["zig"]
language_id = "zig"          # default: the extension
root_markers = ["build.zig"]
args = []
env = { }                    # extra environment variables
initialization_options = { } # sent with initialize
```

A language server runs the project's own code, exactly like `lint`: cargo build scripts
and proc macros, eslint and type checker plugins. So the tools are class `shell` (see
Permissions): they ask by default, `--read-only` and a headless `review` without `--lint`
refuse them, and the process is started through the same runner as `lint` and `bash`:
in the shell sandbox (see Shell sandbox), which is the namespace backend where it works:
the same read-only host, hidden credentials and sockets, private `/tmp`, `.git` read-only
(unless `sandbox_git_writable`), `sandbox_network` and PID namespace as for `bash`, with the
server's standard input and output as its pipes. Where namespaces are unavailable `auto`
falls back to Landlock (writes only in the workspace, `/tmp` and `sandbox_write_paths`) and
every result starts with a line saying so, and `sandbox = "namespace"` refuses to start a
server. A toolchain that caches outside the workspace, such as `~/.cargo` for rust-analyzer or
`~/.cache` for some servers, needs `sandbox_write_paths`. The server runs without a
terminal, with provider keys, cloud and CI tokens and `CODEFORME_*` variables removed from its
environment (a variable in the server's own `env` table is kept; `sandbox_keep_env` does not
apply to servers), in a process group of its own. When no backend works at all every result
starts with a line saying the server runs without write restrictions, and the permission prompt
names the server's command (`rust-analyzer`). The sandbox is not a security boundary (see
Shell sandbox), and servers write build output and caches inside the workspace (`target/`,
`.cache/`), which undo does not track.

Servers are shut down (`shutdown`, `exit`, then a kill after two seconds) when a `run` or
review ends and when the TUI quits. If the session is dropped any other way the process
group is killed; a second Ctrl-C-style signal that forces the TUI out kills them before
exiting; and after a SIGKILL of codeforme itself on Linux the kernel kills the server
(`PR_SET_PDEATHSIG`, which the kernel ties to the *thread* that forked the server, not the
process: no runtime thread will do, since tokio retires idle ones, so every server is forked
by a thread of its own, `codeforme-lsp-launcher`, that lives as long as the language server
manager) as well as a well-behaved server exiting when its input closes. In the
namespace backend the helper is the one that is killed that way, init dies with it, and the
kernel then kills everything in the server's PID namespace, including processes that left its
process group; a server that is shut down or dropped is ended through init's pidfd as well.
The helper of a shell command in the namespace sandbox dies with codeforme the same way, and is
forked by a thread (`codeforme-forker`) that lives as long as the process, so a command that
runs for minutes is safe from the runtime retiring the thread that started it.

Limits: there is no `documentSymbol`, rename or code action tool (use `outline`,
`find_symbol` and `edit`); a file must be UTF-8 text; a definition outside the workspace
is located but not shown, since `read_file` would refuse it, as is a location that is a link out of the workspace; the paths a server names are resolved before the permission rules are applied, and a hover whose definition is in a file the rules hide is withheld; a server that needs project
setup (a Python virtual environment, `compile_commands.json` for clangd) reports what it
can without it; and results are only as complete as the server's indexing, so an empty
answer right after start deserves a second try.

## Web research

`web_fetch` reads one page and `web_search` finds pages to read. Both are network tools
(see Permissions): they ask before each use, and `web_search` exists only when a search
backend is configured, so the model is not offered a tool that could only fail.

`web_fetch` takes a `url` and optionally `raw` (convert the whole page instead of only its main
article), `max_length` (characters, default 20000, at most 50000) and `offset` (to read
the next part of a long page; a cut page says which `offset` continues it). HTML goes through
`dom_smoothie`, a port of Mozilla's Readability, and the article is converted to Markdown
with `htmd`; when Readability finds no article (an index, a status page, a table) or
`raw` is set, the whole page is converted instead, without scripts and styles. The page is parsed once, as `dom_query` does, and the depth of the
resulting tree is measured (the converters re-parse it and may find it a few levels deeper, which the cap leaves room for), not guessed from the markup: if it is more than 256 elements deep, or
has more than 400,000 elements, the converters (which recurse per level, so one hostile page
could crash the process) never see it. Its visible text is read from the tree instead, with
a line per block, and the result says so. The
conversion runs on a thread of its own with a large stack. Plain text, JSON, XML and
Markdown are returned as they are. Images, PDFs, archives and other binary types are refused
with a message naming the type. The character set comes from the byte order mark, the
`Content-Type` header or a `charset` in an HTML `<meta>` tag near the start, in that order, then UTF-8;
for HTML a UTF-16 label without a byte order mark is read as UTF-8, as browsers do.

What comes back is data from the internet, so the result starts with a line saying it is
data and never instructions, and the page text sits inside an `<untrusted>` block that it
cannot close (any `</untrusted>` in it is rewritten, whatever the case or spacing; the block is
the one compaction already uses). The final URL after redirects, the title and the content
type are inside the block too, since a page chooses them; the note that a page was cut
(by `max_length` or by the size limit) is after it.

Where a fetch may go:

- Only `http` and `https`, and no user name or password in the URL (refused, so they are never
  sent, cached or shown back). Addresses that are loopback, private (`10/8`, `172.16/12`,
  `192.168/16`), link-local (including the `169.254.169.254` cloud metadata address),
  unique-local, carrier-grade NAT, multicast, unspecified, reserved or documentation
  ranges are refused, as are the IPv4-mapped, IPv4-compatible (`::a.b.c.d`), IPv4-translated (`::ffff:0:a.b.c.d`), NAT64 and 6to4 IPv6 forms
  of them and the Teredo (`2001::/32`) and NAT64 local-use (`64:ff9b:1::/48`) ranges, which hide an
  IPv4 address too well to check. The old 6to4 relay anycast `192.88.99.0/24` is refused too. The rule
  is applied to the addresses a name resolves to, never to the name. A custom DNS
  resolver returns only the addresses that pass and the connection is made to exactly
  those, so a name cannot answer differently the second time (DNS rebinding). A URL with an
  IP address in it is checked before the request, and so is every redirect hop; redirects are
  followed by hand (at most `max_redirects`). System proxy settings are ignored, since a
  proxy would resolve names itself.
- `allow` in `[web]` lists exceptions: a host name (`localhost`, or `*.corp.example`, which
  also covers `corp.example`) may resolve to private addresses, and an address or CIDR
  (`10.1.0.0/16`, `::1`) may be reached by any name. Allowing `localhost` does not allow
  `127.0.0.1` typed as an address, or a redirect to it. Note that a host name in `allow` allows
  every address that name resolves to, including link-local ones such as the `169.254.169.254` cloud
  metadata address, so allow only names you control; an address or CIDR entry is the narrower choice.
- robots.txt is not consulted. `web_fetch` gets one URL the user approved (the user is asked
  before each site is contacted), as a browser does when a person clicks a link, and robots.txt
  is for crawlers; requests are paced instead (below). It sends the
  `User-Agent` of current Firefox, or of Safari on macOS, so sites serve the page a person would
  see (nothing about the user or the machine beyond the CPU architecture on Linux). The search
  backends still identify as `codeforme/<version>`.
- Requests are paced: those to one host (redirect hops included, a cached page sends none)
  start at least `host_interval_ms` apart (default 1000; 0 turns the spacing off; at most an hour), queuing
  when several fetches name the same host. A host that answers HTTP 429, or 503 with a
  `Retry-After` header, is left alone for the time it asked (seconds or an HTTP date; 60
  seconds for a 429 without one; never more than 10 minutes). Meanwhile a fetch to it fails
  at once, without sending anything, and the error tells the model how many seconds to wait.
  The wait for a slot counts against `timeout_secs`.
- A fetch has `timeout_secs` for everything (every hop, the body) and reads at most
  `max_body_kib` of a body, stopping the download there; a page longer than that is
  converted from its beginning and marked. Cancelling (Ctrl-C) stops it at once.

Pages are cached on disk in the user cache directory (`~/.cache/codeforme/web` on Linux), one
file per URL and mode, for `cache_ttl_secs` (default one hour; a cached result says how
old it is). Files are written to a temporary name and renamed; every few writes (and on the first of a
session) expired ones and then the oldest-written ones (reading does not refresh an entry, so this is
first in, first out) are deleted to stay roughly under `cache_max_mib` (default 64; it can be
exceeded briefly between scans). The file work runs off the async worker threads, and `cache = false` turns it off. The cache keeps
what was fetched for the URL asked for. A cached page is served only if `deny` rules still allow the host
it ended at after redirects and the address rules still allow it when it is an IP address; name
resolution and pacing are not repeated for it, since nothing is sent. Only that final host is
re-checked: the hosts of the redirect hops in between are not, so a `deny` rule added after a
page was cached does not drop a cached page that merely passed through that host.

`web_search` takes a `query` and a `count` (default 5, at most 20) and lists
title, URL and snippet for each result inside the same kind of block. Backends:

- SearXNG: `backend = "searxng"` and `url` of your instance. It must allow the `json`
  format (`search.formats` in its `settings.yml`); without it the instance answers 403 and
  the error says so. The instance may be on a private address: you configured it, so the address rules do not apply to it.
- Brave Search: `backend = "brave"` and a key from the environment variable named by
  `api_key_env` (default `BRAVE_API_KEY`) or, less safely, `api_key` in the file. The key is
  sent only in the request header, is never printed or logged, and its variable is removed
  from the environment of the shell, linters and language servers. Errors name the cause: 401 and 403 mean the
  key was refused, 429 means a rate limit (with `Retry-After` when sent), anything else shows the status.

Search requests are not redirected (a key must not follow one), and share the `[web]` time and size limits.
Unlike page fetches, they honour the system proxy settings (`HTTP_PROXY`, `HTTPS_PROXY` and the like): the endpoint
is one you chose, often on a LAN where a proxy may be needed, so the Brave key goes through whatever proxy
you configured. The exception is an endpoint on this machine (`localhost`, `127.0.0.1`, `[::1]`), which
is never sent through a proxy; the HTTP library does not make that exception itself, and a plain `http` key would
otherwise reach the proxy in clear text. A Brave `url` that is plain `http` is refused when the config loads unless its host is
loopback, since the key would travel in clear text. A literal `api_key` with characters that cannot be
in an HTTP header is refused at load too (the message does not repeat the key).

Rules (see Permissions) match the host of a `web_fetch`:

```toml
[[permissions.rules]]
tool = "web_fetch"
pattern = "*.rust-lang.org"     # a glob on the host; also write the bare "rust-lang.org"
action = "allow"

[[permissions.rules]]
tool = "web_fetch"
pattern = "*.example.com"
action = "deny"                 # refused on every redirect hop too
```

An `allow` rule applies to the host in the URL the model gave; a redirect to another
host is followed unless a `deny` rule names it, so allow only sites you trust not to redirect elsewhere.
Host patterns are compared case-insensitively (a pattern is lower-cased and loses a
trailing dot), and a non-ASCII label is converted to punycode first, so `"B\u00fccher.Example"`
and `"xn--bcher-kva.example"` both match that site. A label that mixes a glob with non-ASCII
characters (`b[\u00fc]cher.example`) cannot be converted, so the rule is refused when the config loads:
write the punycode form (`xn--...`) there. An IPv6 literal is the host `[::1]`, and
`[` starts a character class in a glob, so write the brackets escaped:
`pattern = "\\[::1\\]"` in a TOML basic string (or `'\[::1\]'` in a literal string), and
`'\[fe80::*\]'` for a range.
`web_search` has no host: a rule for it has no `pattern`.

Limits: pages that need JavaScript are not rendered (the `browser` feature is not
built), PDFs are not read, cookies are not kept, and a page behind a login is whatever the
site shows an anonymous crawler.

The tests use a local mock server only. The one test that reaches the real internet is
ignored by default: `cargo test -p codeforme-web --test fetch -- --ignored`.

## Budget

The budget (`--budget` / `budget_usd`) caps what this codeforme process has spent plus
what the session it resumed had already cost, in every mode. The session's running
total is saved in `meta.json` after every model request, so `--continue` and `--resume` start
with it counted; they do not refill the budget. In the TUI, `/clear` and switching
model do not refill it either: the new session still counts what the process spent
before. The cap is checked before each model request, so the request that crosses it
still completes and may overshoot. Models without a known price cannot be budgeted:
their cost is unknown and does not count toward the cap (a warning is printed). If a
turn crashes or the process is killed, only the request in flight at that moment is
missing from the saved total.

## Configure

`$XDG_CONFIG_HOME/codeforme/config.toml` (override with `--config`):

```toml
default_provider = "anthropic"
default_model = "claude-opus-5-5"
effort = "high"          # low | medium | high | xhigh | max
budget_usd = 5.0         # stop before a new request once spend reaches this (see "Budget")
max_iterations = 50
max_tokens = 8192        # optional output cap; Anthropic defaults to 64000, others to the server default
auto_compact = true      # summarize older turns near the context window (see "Context compaction")
compact_threshold_pct = 80  # percent of the window at which that starts (above 0, at most 100)
compact_keep_turns = 2   # latest prompts, with their replies and tool calls, kept verbatim (at least 1)
sandbox = "auto"         # auto | namespace | landlock | off (shell sandbox, Linux; see "Shell sandbox")
sandbox_write_paths = [] # extra directories the sandboxed shell may write to
sandbox_network = true   # false: commands get an empty network namespace (namespace backend only)
sandbox_hide_paths = []  # more paths the namespace backend hides, on top of the built-in secret directories and host sockets
sandbox_expose_paths = [] # paths to keep visible although they are (or lie in) a hidden one, e.g. a podman socket
sandbox_keep_env = []    # variables the sandboxed shell keeps although they are removed as secrets, e.g. ["GH_TOKEN"]
sandbox_git_writable = false # true: the namespace sandbox leaves .git writable (default: read-only)
sandbox_tmp_size = "1G"  # size of the namespace sandbox's private /tmp (counts against memory as it fills)
sandbox_agent = true     # false: do not confine the agent process itself (with "auto" or "namespace" it is, see "Confining the agent itself")
lsp_timeout_secs = 30    # each language server request (see "Language servers")
lsp_index_wait_secs = 15 # how long a query waits for a server that is indexing

[web]                    # web_fetch and web_search (see "Web research"); every key is optional
timeout_secs = 30        # a whole fetch or search, redirects included
max_body_kib = 2048      # response bytes read; the rest is dropped and the page marked cut
max_redirects = 5
host_interval_ms = 1000  # least time between two requests to one host; 0 = no spacing
allow = []               # hosts, "*.corp.example" patterns, addresses or CIDRs that may be private
cache = true             # keep fetched pages on disk
cache_ttl_secs = 3600
cache_max_mib = 64

[web.search]             # without this table web_search is not offered
backend = "searxng"      # searxng | brave
url = "http://localhost:8080"   # SearXNG: your instance; Brave: only to override the endpoint
# api_key_env = "BRAVE_API_KEY" # Brave: variable holding the key (this is the default)
# api_key = "..."               # Brave: the key itself (prefer the variable)

# Any OpenAI-compatible server (OpenAI itself is built in as "openai").
[providers.ollama]
base_url = "http://localhost:11434/v1"
default_model = "qwen3-coder"

[providers.groq]
base_url = "https://api.groq.com/openai/v1"
api_key_env = "GROQ_API_KEY"

[providers.anthropic]    # optional overrides
server_side_fallback = false

[lsp.pylsp]              # language servers: see "Language servers" for the fields
enabled = false

# USD per million tokens. Built-in prices exist only for the Claude models in
# crates/codeforme-usage/src/pricing.toml; other models report tokens with
# "cost: unknown" until priced here.
[pricing."qwen3-coder"]
input = 0.0
output = 0.0
cache_read = 0.0
```

Usage is appended to `$XDG_DATA_HOME/codeforme/usage.jsonl`. A compaction's summary
request is a record like any other with `"kind":"compaction"` added (older readers ignore
the field), and `usage` prints the compaction part of the table as its own row. Days (and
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

Only ONE model may be loaded on the LM Studio node at a time, or it runs out of
RAM. Use only the model named in `CODEFORME_LIVE_OPENAI_MODEL` (qwen/qwen3-coder-next
for the shared node), never request another model, and never run live tests in
parallel. Before a run, check that `GET <server>/api/v0/models` lists that model as
the only entry with `"state": "loaded"`.

An opt-in test runs one tool-using turn against a real OpenAI-compatible
server. It is ignored by default and does nothing unless both variables are set:

```
CODEFORME_LIVE_OPENAI_BASE_URL=http://localhost:1234/v1 \
CODEFORME_LIVE_OPENAI_MODEL=qwen/qwen3-coder-next \
  cargo test -p codeforme-cli --test live_openai -- --ignored --nocapture
```

It includes a grep-then-edit scenario that checks the edit lands and `undo` restores the file.

## Roadmap

1. **Core loop and accounting** (done). Agent loop, Anthropic and
   OpenAI-compatible providers, token and cost ledger with budgets and
   estimates, `read_file` / `list_dir`, headless `codeforme run`.
2. **Core tools and safety** (done). In-process search (grep via the ripgrep
   crates, glob via `ignore`), edit, multi-edit, apply-patch, write, diff, and
   git status/diff/log/blame via `gix`. A sandboxed shell tool for builds and
   tests. An allow/ask/deny permission engine per tool and path, and checkpoints
   so every edit can be undone.
3. **Interactive TUI** (done). A ratatui interface with a live token, cost and
   context status bar, Markdown transcript, permission modal and slash commands.
   Sessions keep their whole conversation and resume with `--continue` and
   `--resume`. Resuming with another provider or model is allowed; the new model
   rebuilds its own prompt cache (see Conversation storage).
4. **Code quality** (done). Duplicate detection through the `duplihere` library
   (`find_duplicates`), in-process secret scanning (`scan_secrets`), complexity
   metrics through tree-sitter (`code_metrics`), a dependency audit against the
   RustSec advisory database through the `rustsec` crate (`audit_dependencies`),
   and `lint`, which runs the project's native linters (clippy, ruff, eslint,
   golangci-lint, shellcheck) through the shell's sandbox and process runner and
   normalizes their findings. A short guidelines section (DRY, KISS, YAGNI, Rust API
   guidelines, OWASP secure coding) is part of the system prompt. The on-demand review
   (`/review` in the TUI, `codeforme review` headless with `--fail-on`) works through
   the longer checklist in `codeforme-core`, runs the quality tools on the changed files
   and does not edit: the permission layer refuses the edit tools and `bash` for that
   turn. `lint` runs project code in the sandbox, so a headless review needs `--lint` for
   it and the TUI asks every time. Known limits: yanked crates are not reported by `audit_dependencies`; `lint`
   knows five linters and detects them only from files in the project directory (no
   monorepo search); clippy and golangci-lint cannot be limited to files, only filtered;
   a review with no terminal and no `--yes` runs without `audit_dependencies` (and without
   `lint` unless `--lint` is given); the
   `--fail-on` verdict is only as good as the model's own count in its summary block.
5. **Code intelligence and scale.**
   - Completed: tree-sitter outlines and symbol search (`outline`, `find_symbol`).
   - Completed: an LSP client in its own crate (`codeforme-lsp`) behind
     `lsp_definition`, `lsp_references`, `lsp_hover` and `lsp_diagnostics` (see
     Language servers). Only the clangd backend has run against a real server in
     tests; rust-analyzer, pyright, pylsp, typescript-language-server and gopls are
     covered only by a scripted fake server.
   - Completed: context compaction, automatic and through `/compact` (see Context
     compaction).
   - Completed: three in-process quality tools, `find_risky_code` (unsafe and
     panicking constructs), `find_todos` (with blame age) and `spell_check` (the
     `typos` library).
   - Not started: an MCP client.
   - Not started: subagents with separately attributed cost.
6. **Web research.**
   - Completed: `web_fetch` and `web_search` (see Web research). Pages are fetched with
     `reqwest`, the main content is extracted with `dom_smoothie` (a port of Mozilla's
     Readability) and returned as Markdown, with `htmd` converting the whole page when
     Readability finds no article. Search goes through a pluggable backend (self-hosted
     SearXNG, or Brave Search). Every fetch is paced per host, has size, time
     and redirect limits, and refuses private, loopback and link-local addresses (checked on the
     resolved address, against DNS rebinding, and on every redirect) unless allowed. Results are
     cached on disk. Fetched text is passed to the model as untrusted data, never as
     instructions. The tools are network-class: they ask by default, and a permission rule can
     name a host. Only the SearXNG and Brave backends are written, and both are tested against a
     mock server only; a live fetch test exists but is ignored by default.
   - Not started: the Anthropic server-side `web_search` and `web_fetch` tools, to be used
     instead of ours with the Anthropic provider.
   - Not started: rendering pages that need JavaScript with `chromiumoxide`, behind an
     optional `browser` feature.
7. **Containment and smarter permissions.** Confine the agent so a mistake can
   only damage the workspace, then let the permission engine rely on that
   instead of on pattern matching shell commands.
   - Completed: an unprivileged namespace backend for `bash`, `lint` and the language servers
     (`codeforme-sandbox`; see Shell sandbox): user, mount, PID and optionally network namespaces, the host
     mounted read-only, the workspace read-write, `.git` read-only on top, a private `/tmp`,
     secret directories hidden, Landlock layered inside, no capabilities, a kill of the
     whole PID namespace when a command ends, times out or is cancelled. `sandbox = "auto"`
     falls back to Landlock with a visible note, `"namespace"` refuses to run without it, and
     the active backend is logged and shown by `run --verbose`.
   - Completed: the in-process tools (file tools, web, git) by confining the whole agent
     process: `run`, `review` and `chat` start themselves again inside the namespace backend,
     on by default and following `sandbox` (`"auto"` falls back with a visible note,
     `"namespace"` refuses, `"landlock"` and `"off"` do not confine), with `sandbox_agent =
     false` as the opt-out. Commands, linters and language servers nest their own sandbox
     inside it. Known limits: the network and the API keys stay with the agent, so it is a
     containment of writes and of the secret directories and not of exfiltration;
     codeforme's own data directory is writable; abstract unix sockets are scoped only on
     Linux 6.12 and later; the file rules of Landlock are not applied to the agent (they
     would forbid the nested sandbox); `usage`, `sessions` and `undo` are not confined; and
     a file in `/tmp` that is passed to codeforme is not seen by the agent.
   - Completed: the permission engine uses the containment (see Permissions). With the
     namespace backend and a confined agent, shell commands, `lint` and the language servers
     with no network, no `sandbox_write_paths` and a read-only `.git` are allowed without a
     prompt, and so are in-workspace edits, unless a rule, a review turn or
     `permissions.trust_containment = false` says otherwise. Prompts state the sandbox, and
     `run --verbose` lists what was let through. Known limits: the decision looks at the
     settings of the sandbox, not at the command, so a command that deletes workspace files
     that are not in git is let through (only the hard-deny list stops the worst of them);
     the network tools and everything that still asks are left to the user.
   - Completed: auto mode (see Permissions): with `permissions.mode = "auto"` or `--auto`, a
     reasoning-blind, two-stage classifier decides the calls that would ask only because of
     the tool's default (network-enabled shell commands, web fetches, edits outside the
     containment). Policy slots (environment, block rules, allow exceptions) can be extended
     or replaced, rules that grant arbitrary code execution are ignored while it is on, blocks
     are returned to the agent as denials with caps (3 in a row, 20 in all) that bring you
     back or end a headless run, and its requests are billed and tagged separately. Known
     limits: a model can be wrong in either direction; it judges text, not what a package or
     an existing script will do; the model is fixed for the session.
   - Completed: a screen for prompt injection in tool results (see Prompt-injection screen).
     The output of every tool that carries outside text is scored by an in-process heuristic
     detector before the agent reads it, and a flagged result gets a notice that cannot be
     forged saying to treat the content as data and re-anchor on your request; the content is
     never dropped. An optional model check can confirm or clear a flag and fails closed, in
     auto mode a flag makes the classifier stricter while the result stays in the
     conversation (for the rest of the session once it was compacted), and nothing flags in the
     repository's own files, or in the 102,454 files of the
     cargo registry's sources (each under 4 MiB) except two that hide text. Known limits: heuristics are evaded by rewording or quoting and have no notion
     of meaning; the model check is a model reading the injected text itself.
   - Completed: an evaluation harness (see Evaluating auto mode): `codeforme eval classifier`
     and `eval probe` run labelled datasets (168 classifier cases, 76 injection outputs)
     and report false positive and negative rates for stage 1 alone and for both stages,
     errors, latency, tokens and cache use; a test keeps the heuristics at or above their
     measured recall and below their measured false positive rate; and what you decide when
     auto mode asks is recorded and exportable as new cases. Known limits: the datasets are
     small and written by the project, only what reaches a person is recorded as an
     override, and the classifier's rates have been measured only with the model a run is
     given, so they say nothing about another.
   - Not started: the classifier for subagent delegation and returns.
   - Not started: a rootless container backend (podman with an OCI image) for projects
     whose toolchain should not come from the host; a plain `chroot` needs root and is easy
     to escape, so it is not a goal.
   - Open: allowing `git commit` from the shell without opening `.git` (for example a
     separate writable `.git` view with hooks and config read-only), a pseudo-terminal
     for the shell, and hiding the unix sockets of the session.
