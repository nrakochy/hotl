---
title: 'Configuration reference — hotl the agent'
description: Reference for every hotl subcommand, config file key, environment variable, and exit code.
---

Reference for the command surface, config files, and environment variables of the `hotl` agent. For a guided first run see [quickstart.md](../quickstart/); for the reasoning behind the safety model see [permissions-and-sandbox.md](../permissions-and-sandbox/). All paths are literal; `~` is the invoking user's home.

## Subcommands

| Command | Effect |
|---|---|
| `hotl [id-prefix\|--resume]` | The full-screen console: streaming transcript, activity strip, modal asks, vim input. Needs a terminal (no TTY → exit 2, use `-p`). `hotl -r --search <text>` lists only the sessions whose transcript mentions the text, with an excerpt, before you pick. See [tui.md](../tui/). |
| `hotl -p "PROMPT"` | Headless one-shot: run PROMPT to completion, print the answer, exit. See [Headless](#headless--p----json). |
| `hotl -p "PROMPT" --json` | Headless with a JSONL event stream on stdout instead of prose. |
| `hotl -p "PROMPT" --shell-trace FILE` | Headless with the zsh plugin's record of the last shell command appended to the prompt (read once, masked, marked untrusted, and deleted after it is read; a file that is not a shell trace is left in place and the prompt says `<file> is not a shell trace (left in place)`). The `: ` prefix writes this for you; see [shell.md](../shell/#what-the-colon-prefix-attaches). |
| `hotl resume [id-prefix]` | Continue an earlier session in the console (bare: pick from a numbered list). The seeded session replays the earlier one's full context from its log and ancestry. With `-p` it is the headless resume (see [Headless](#headless--p----json)). |
| `hotl --fork-from <n\|id\|name\|@last>` | Start a **new** session seeded with another's history, pinned to that session's state at fork time (the original can keep running). `--keep-turns <n>` / `--keep <items>` fork at a prefix instead of the head; `@last` is the newest session. Works headless too (`hotl -p "…" --fork-from …`). See [sessions.md](../sessions/). |
| `hotl bg [prompt]` | Background a session as a detached socket server; `hotl attach` to reach it. See [backgrounding.md](../backgrounding/). |
| `hotl attach [id]` | Connect to a backgrounded session (bare: list live ones). |
| `hotl gc [--dry-run\|-n] [--yes\|-y] [--days N] [--keep N]` | Prune old sessions/blobs per `[retention]`; in a git repo, also sweep session worktrees. See [below](#hotl-gc). |
| `hotl setup [--force]` | Write a commented starter `config.toml` (never replaces an existing file without `--force`, and `--force` first keeps the old file as `config.toml.bak-<date>-<time>` beside it; a file holding only `[settings]` gets the defaults added around it). |
| `hotl doctor` | Non-mutating checks: provider/keys, sandbox, config, allow-rules, session store, MCP trust, memory, secrets audit. Exit 1 if any check FAILs. `--args [--days N]` (`--days` only with `--args`) instead replays recent sessions and prints how many builtin tool calls had arguments that do not fit their schema, per tool and class, plus the turns a tool body ended unparsed — the measurement behind the (not built) argument coercion. |
| `hotl config show [--json]` | Every setting in force and where it came from: `default`, `config.toml`, `env <NAME>`, or `build`. `hotl config path` prints where hotl reads `config.toml`. See [below](#hotl-config). |
| `hotl init zsh\|bash\|fish` | Shell integration to stdout. zsh: the `:` prefix plugin plus tab completion (`eval "$(hotl init zsh)"` in `~/.zshrc`); bash and fish: completion only. See [shell.md](../shell/). |
| `hotl export <id\|name\|@last> [--md\|--html]` | Print a past session's transcript — what the model saw, in order — as Markdown (default) or a self-contained HTML page, secrets masked. |
| `hotl stats [--days N] [--json]` | Sessions, turns, tool calls, tokens and cost across every saved session, by model and by day. Cost reads `—` when any session's model is not in the price catalog; `[[provider.prices]]` entries are not used here. |
| `hotl skills [add\|update\|remove]` | List every discovered skill with its source; manage skill marketplaces. See [skills.md](../skills/). |
| `hotl workflows [list\|show <name> [--mermaid]\|check <file>]` | Saved workflow recipes: list them, print one as TOML or a Mermaid flowchart, or validate a plan file and print the summary its ask will show (exit 1 on errors). See [workflows.md](../workflows/). |
| `hotl mcp [list\|show\|add\|untrust\|test]` | Inspect configured MCP servers and their trust grants. Read-mostly: it never writes `config.toml`, and there is no verb that grants trust. See [below](#hotl-mcp) and [mcp.md](../mcp/). |
| `hotl watch` | The tmux dashboard (separate capability; [crates/hotl/README.md](https://github.com/nrakochy/hotl/blob/master/crates/hotl/README.md)). |
| `hotl update` | Install the latest release. `--check` only looks; `--version X.Y.Z` picks one; `-y` skips the prompt. See [updating](../updating/). |
| `hotl fleet` | Not built: prints `hotl fleet is not built yet.` and exits 2. |
| `hotl --help` | Usage summary in 80 columns: the console and `-p` flags, one line per command, the `-p` exit codes and a few examples. `hotl <command> --help` shows a command's own flags. |
| `hotl --version` | Prints `hotl <version> (<commit>, <target>)`, for example `hotl 0.36.0 (2bd82c2a, aarch64-apple-darwin)`. A security-enforced build adds ` (security-enforced)` after the version. The line always starts `hotl <version>`. A build made outside a git checkout of hotl (crates.io, Nix) shows `unknown` for the commit unless `HOTL_BUILD_COMMIT` was set when it was built. |

Every subcommand takes `-h` or `--help`: it prints that command's usage and does nothing else. An argument a subcommand does not know, a second prompt to `hotl bg`, or a flag missing its value stops the command with the usage and exit code 2 before it reads `config.toml` or changes anything — so a mistyped `hotl gc --dryrun` deletes nothing. For `hotl mcp`, `plugins`, `skills` and `workflows`, `--help` counts only in the first two words, because what follows `hotl mcp add <name> <command>` belongs to the server being added.

## One config file: `config.toml`

Everything hand-editable lives in **`~/.config/hotl/config.toml`** (or `$XDG_CONFIG_HOME/hotl/config.toml`; on Windows, **`%LOCALAPPDATA%\hotl\config\config.toml`**, and `XDG_CONFIG_HOME` is honored there too — which is what keeps a Git Bash session and a PowerShell session pointed at one file. Local rather than roaming `%APPDATA%` on purpose: this file names machine-specific writable directories, and roaming them would silently widen or break the sandbox floor on the other machine). `hotl setup` writes a commented starter. It's the only settings file — there is no `permissions.toml`/`mcp.toml`/`hooks.toml`; those are sections here now. If the file cannot be read, has a syntax error, or has a value of the wrong type, hotl does not start: it prints the file, the line and the reason, and exits with code 2. `hotl doctor` and `hotl setup` still run, so you can check and fix it. A missing file is fine — hotl uses its defaults. If the file breaks while a session is running, `/reload` reports the error and keeps the settings the session already has.

hotl creates the config directory and `config.toml` so only you can read them (mode `0700` and `0600`; on Windows, only your account), and a file hotl rewrites becomes private. A directory or file that already exists is left as it is, since it may be shared or linked from a dotfiles folder. `hotl doctor` warns when `config.toml` can be read by other users, and shows a `FAIL` row when other users can write to it, with the command that fixes it (`chmod 600 <file>`, or `icacls` on Windows).

A section or key hotl does not know is reported, not quietly skipped. An unknown section name (`[permission]` for `[permissions]`), or an unknown key inside `[permissions]`, `[network]` or `[sandbox]`, stops start-up the same way, because those sections decide what runs without asking: `unknown section [permission] — did you mean [permissions]?`. An unknown key in any other section starts hotl with a warning, `config.toml: unknown key behavior.max_turn — did you mean behavior.max_turns? — ignored`, which `hotl doctor` also shows as a `warn` row. The suggestion appears only when a known name is at most two letters away. Keys inside `[[allow]]`, `[[deny]]` and `[[hook]]` entries are checked by their own loaders: an unknown key in a `[[deny]]` or `[[hook]]` entry stops start-up, and one in an `[[allow]]` entry is a warning. In `[formatters]` and `[diagnostics]` every key is a file extension, so there is no unknown key; an entry whose value is not a text command is skipped with a start-up warning. Unknown keys inside `[[mcp]]`, `[[retrieval]]`, `[web]`, `[minify]` and `[settings]` are not reported yet: hotl ignores them without a word.

```toml
[provider]
model = "openai/gpt-5"                      # provider/model; openai/ covers any
                                            # OpenAI-compatible endpoint, and
                                            # openai-responses/<model> speaks the
                                            # OpenAI Responses API (required for
                                            # effort on OpenAI's reasoning models;
                                            # same key + base_url)
base_url = "http://localhost:11434/v1"      # endpoint for the active provider
auth = "api_key"                            # or "subscription": hotl holds no credential (requires base_url)
fast_model = "..."                          # cheap model for compaction summaries; absent = claude-haiku-4-5 on catalogued Anthropic models, else the session model
utility_model = "..."                       # model for one-off calls the session pays for but never shows
                                            # (compaction digests, goal checks); absent = fast_model, then the session model
fallback_models = ["claude-sonnet-5"]       # tried in order when the session model is unreachable (never on auth/billing errors);
                                            # at most two, same provider as `model`; no env twin
effort = "high"                             # low | medium | high | xhigh | max; absent = xhigh on catalogued Anthropic models, else the provider's default
                                            # or a per-phase table, applied at turn start:
                                            # effort = { plan = "xhigh", implement = "high", verify = "xhigh" }
api_key_helper = "..."                      # command whose trimmed stdout is the API key; beats static key env vars; 5s timeout, 64KB cap
api_key_helper_ttl_secs = 300               # re-run the helper when the cached key is older; absent = startup + auth-failure only
max_tokens = 64000                          # per-sample output cap (thinking + text); clamped to the model's catalogued maximum
cache_breakpoints = true                    # OpenAI dialects only: explicit GPT-5.6 prompt-cache breakpoints; absent = on for model names at or past gpt-5.6, off otherwise
cache_warming = true                        # keep the 5-minute prompt cache alive while a long tool runs (one cache-read request when it saves ≥ $0.05); absent = on; env twin HOTL_CACHE_WARMING
stream_idle_secs = 90                       # a stream with no byte at all (pings included) for this long is dead and retried; floor 15
thinking_stall_secs = 120                   # an open thinking block with no delta for this long (pings still coming) is dropped and retried; floor 15
headers_secs = 600                          # how long a sent request may wait for the provider to start replying before it is re-sent; it is re-sent once, and a second wait that long ends the request; floor 15. Gemini and reasoning gateways send nothing until the model has finished thinking, and a re-send starts that thinking over

[context]
window = 200000            # usually unnecessary — looked up per model; see below
evict_tokens = 20000       # offload tool results larger than this (0 disables)
evict_tokens_per_tool = { bash = 6000, grep = 6000 }   # per-tool override
keep_results = 4           # user turns whose tool results are never cleared
compaction_reset = false   # fresh-slate compaction instead of in-place
show_used_pct = false      # opt in to showing the model context-fullness each
                           # turn (default hidden: it induces premature wrap-up)
instructions_max_bytes = 32768  # AGENTS.md/CLAUDE.md (root and nested) are cut
                           # at a line past this; the model and you are both
                           # told. 0 lifts the cap

[behavior]
sandbox = true             # false disables the bash sandbox floor
vim_mode = false           # true = vim-style keys in the console's input editor
mouse = true               # false stops mouse capture: no wheel scroll, no drag
                           # select, and your terminal owns the mouse again
copy_on_select = true      # false stops a mouse drag copying to the clipboard
                           # (needs mouse = true; without capture there are no
                           # drag events to act on)
bell_on_ask = false        # true rings the terminal bell once when the console
                           # starts waiting on you: a permission ask, a
                           # question, or a network prompt
auto_title = true          # false: never spend a utility-model call naming an
                           # unnamed console or `hotl bg` session after its
                           # first turn
max_turns = 100            # model steps one prompt may spend (a tool round-trip
                           # costs one). -1 = unlimited: run until the model is
                           # done, the context fills, or you interrupt.
verify_commands = []       # extra command prefixes that count as verification
                           # when [provider] effort is a per-phase table
max_tool_calls = 0         # tool calls one SESSION may run; 0 = no cap
max_cost_usd = 0.0         # USD one SESSION may spend; 0 = no cap. Needs a
                           # price for the model: the catalog or a
                           # [[provider.prices]] entry — hotl never guesses one
ask_expiry_secs = 3600     # a parked ask nobody answers is denied, and a parked
                           # question left unanswered, after this many seconds;
                           # 0 = wait forever
max_jobs = 8               # background bash jobs one SESSION may run at once

[permissions]
mode = "bypass"   # "bypass" | "ask" | "dontask"  ("auto" = the old name for bypass)
                  # bypass: no per-action y/N; protected paths + sandbox still guard.
                  # ask: approve every mutating/executing call.
                  # dontask: never wait for input — deny anything not pre-approved (CI).
                  # A security-enforced build ignores this key entirely (ask stays on).
plan = false      # the other axis, independent of mode: write/edit always ask,
                  # never auto — everything else still follows `mode`.
                  # `/plan`, `--plan`, or HOTL_PLAN=1 toggle it. See
                  # permissions-and-sandbox.md.

[network]
egress = "open"            # "open" | "off" | "allowlist" (bash network egress)
allow = ["internal.example.com"]   # hosts reachable in allowlist mode, on top
                                   # of hotl's starter list
defaults = true            # false: use exactly `allow`, no starter list
ca_file = "~/certs/company-root.pem"   # extra root certificates for provider
                                       # connections (a company proxy's root)

[sandbox]                  # widen the kernel write floor (see below)
writable = ["~/Library/Caches/bazel/", "~/.bazel_disk_cache/", "~/.ssh/known_hosts"]
                           # a directory, or one file; end a directory with /
file_tools = "workspace"   # "workspace" | "writable" — how far write/edit follow those entries

[web.search]                # optional: enables web_search (absent by default)
url = "https://s.example/api"   # a JSON search API you run/subscribe to
api_key_env = "SEARCH_KEY"      # name of an env var holding the key (never the key itself)
result_cap = 8                  # max results per search (default 8)

[skills]                    # skill roots (see skills.md)
project = true              # false: skip the repo's .agents/skills and .claude/skills
agents = true               # false: skip ~/.agents/skills
claude = true               # false: skip ~/.claude/skills and Claude plugin skills
catalog_tokens = 800        # ceiling for the always-sent skill index; absent = 2% of the window (400..10000)

[skills.marketplaces]       # extra skill sources — managed by `hotl skills`
acme = "https://github.com/acme/skills.git"   # managed checkout
team = "~/work/team-skills"                    # local, read in place

[agents]                    # sub-agent defs (see agents.md)
claude = true               # false: skip ~/.claude/agents
isolation = "none"          # "worktree": every mutating child gets its own
                            # git worktree and they run in parallel; a def's
                            # own `isolation:` frontmatter wins
prefix_stagger_ms = 5000    # identical siblings wait this long for the first
                            # one's first response byte, so their shared
                            # prefix is cached once instead of N times; 0 off
child_idle_secs = 300       # a child that sends nothing for this long is
                            # stopped and reported unverifiable; 0 off
# review_model = "…"        # a stronger model for the built-in `review`
                            # agent only; omit to inherit the session's
completion_grace_secs = 20  # after a child reports, how long it gets to exit
                            # before it is reaped — result kept either way
max_depth = 1               # how deep children may nest (1..=3): a child
                            # gets `spawn` only below this; `workflow` never
max_children = 8            # running + finished (parked) children per session

[workflows]                 # the workflow tool's fan-out caps (see workflows.md)
concurrency = 8             # agents one process runs at once across every workflow
max_agents = 1000           # agent starts one run may make; a plan can lower either

[concurrency]               # Layer-B budgets; every field optional, safe defaults
requests = 4                # concurrent web_fetch/web_search HTTP requests
agents = 4                  # concurrent spawn sub-agent sessions (global, parent + children)

[retention]
max_age_days = 30          # prune sessions older than this (hotl gc)
max_sessions = 200         # keep at most this many

[history]                  # console prompt recall (↑/↓, Ctrl-R) — see tui.md
enabled = true             # false: recall works in-session, nothing on disk
max_entries = 1000         # oldest entries trimmed past this
max_bytes = 2097152        # ...and past this size (2 MiB); the smaller cap wins
# path = "..."             # default: <xdg-data>/hotl/history.jsonl (~ expanded)

[[allow]]                  # allow-rules (see below)
tool = "bash"
prefix = "cargo "

[[mcp]]                    # MCP servers (see below)
name = "docs"
command = "/usr/local/bin/docs-mcp"
args = ["--stdio"]
description = "project documentation search"

[[hook]]                   # tool-call hooks (see hooks.md)
event = "pre_tool"
command = "/usr/local/bin/guard"

[formatters]               # post-edit formatters, run before the check (see hooks.md)
rs = "rustfmt --edition 2021 $FILE"         # $FILE = the shell-quoted path

[diagnostics]              # post-edit checks (see hooks.md)
rs = "cargo check -q --message-format=short"

[settings]
density = "comfortable"    # transcript spacing: compact | comfortable | spacious
measure = 110              # widest prose row, columns; 0 = full width

[settings.theme]           # palette for the console AND `hotl watch` (see tui.md)
preset = "warm"            # tokyo-night (the default) | warm | catppuccin | gruvbox | nord | dracula
accent = "#88c0d0"         # optional per-slot #rrggbb overrides: active blocked idle
                           # ink muted faint accent band
```

**`density`** controls how much room the console TUI gives the transcript
(colors live under `[settings.theme]`; the two are independent):

| Value | Blank rows | Left gutter |
|---|---|---|
| `compact` | none | none — edge to edge |
| `comfortable` *(default)* | between speakers (you, the model, the harness) | 2 columns |
| `spacious` | between every item | 4 columns |

An unrecognized value warns and falls back to `comfortable`. The gutter is
where the role spine is drawn (see [tui.md](../tui/)).

**`measure`** caps how wide a prose row may run on a wide terminal (default
`110` columns; `0` = the full width). Only prose wraps at it — your prompts,
the model's answers, notices; tool cards, code blocks and `/context` reports
always use the full width. `warm` is a low-blue
palette — paper-white ink, amber accent, terracotta — for a less clinical
feel; it's opt-in, the default stays `tokyo-night`.

**You don't have to edit `preset` by hand.** The first time you open the console with no `[settings.theme]` table, a picker offers the six palettes and saves your choice as `preset`. It asks once per machine: hotl records that in a `palette-asked` file in the data directory, `<xdg-data>/hotl/`. `/theme` opens the same picker later, and `/theme <name>` sets a palette directly. Saving changes only `preset`; comments, other keys and your per-slot colors stay. On Windows (with `XDG_CONFIG_HOME` unset) the palette is read from and saved to `%USERPROFILE%\.config\hotl\config.toml`, a different file from the `%LOCALAPPDATA%\hotl\config\config.toml` that `hotl setup` writes. Keys and details are in [tui.md](../tui/#picking-a-palette).

`hotl setup` writes the starter file with no theme block. If `config.toml` holds nothing but `[settings]` (what a first-run pick leaves), `hotl setup` adds the defaults around it and keeps your palette. With anything else in the file it keeps the file as it is; `--force` replaces the whole file with the starter and keeps your old file beside it as `config.toml.bak-<date>-<time>`; if that copy cannot be made, nothing is changed.

**Precedence for the scalar settings: environment variable > config.toml > default.** So a `HOTL_MODEL` in the shell overrides `[provider].model`, and CI can override anything without editing the file.

### Reloading without restarting

`config.toml` is read once, at startup. `/model`, `/model default` and a new session opened from the console use the file as it was read then, or at the last `/reload`. In the console, `/reload` re-reads it and rebuilds the engine against the new file, keeping the session — the transcript, the model's context, the todos, the session name, its permission mode, and plan mode all carry forward. `hotl acp` clients reach the same thing as `_hotl/session/reload_config`.

Most of the file reloads: `[provider]`, `[[allow]]`, `[[mcp]]`, `[[hook]]`, `[formatters]`, `[diagnostics]`, `[skills]`, `[agents]`, `[workflows]`, saved workflow recipes, `[context]`, `[behavior]`, `[settings]`, `system-prompt.md`. A reload that fails to parse or to select a provider changes nothing and says so — the running engine keeps serving.

These are fixed for the life of the process; restart to change them:

| Setting | Why |
|---|---|
| `[sandbox]`, `[network]` | Installed once, before the first tool can run. Widening egress or the write floor mid-process would defeat them. |
| `[behavior] sandbox` | Decided once, when hotl starts. A reload that changes it warns `[behavior] sandbox is read when hotl starts — restart to apply the change.` |
| `[concurrency] worker_threads`, `blocking_threads` | Resolved before the async runtime is built. |
| `[history]` | The recall ring is loaded at startup; re-reading it would drop prompts submitted since. |

`[permissions] mode` reloads, but it never overrides a mode you chose: `/mode` is logged with the session and survives, exactly as it does across `hotl resume`. A session that never set one has no mode of its own and picks up the reloaded default. See [tui.md](../tui/#reloading-config).

### Other files (not "config", so not in config.toml)

| File | Purpose |
|---|---|
| `system-prompt.md` | Replaces the built-in agent instructions (prose). |
| `memory/MEMORY.md` | Per user, hand-written; loaded into every session's starting context (capped at 16 KB), enveloped. The per-project file `/remember` writes lives in the data dir — see [Memory](#memory-memory). |
| `skills/*.md` | One procedure per file; the `skill` tool lists and loads them by name. See [skills.md](../skills/). |
| `agents/*.md` | One sub-agent definition per file — `tools`/`model`/`effort`/`isolation`/`max_turns` frontmatter, body = system prompt. `backend: acp` with `command`, `state_dirs`, `timeout` and `mode` runs an external ACP agent instead; such a def is read from this directory only, and is dropped if it also sets `tools`/`model`/`effort`/`max_turns`. See [agents.md](../agents/#external-agents-over-acp-backend-acp). |
| `trust.toml` | Written by hotl, not you: approved MCP server fingerprints — `fp3:` for a program (binary hash, args, env, cwd), `fpu1:` for a URL server (address, headers, the token's variable name). |

### Repo instruction files (`AGENTS.md`, `CLAUDE.md`)

These live in your repo, not in the config folder. In each folder hotl looks
at, `AGENTS.md` wins over `CLAUDE.md`; an empty file counts as missing.

- **At start.** hotl loads the file at the repo root (the nearest folder at or
  above the one you started in that holds a `.git` folder or file), then, if
  you started in a subfolder, the file in that subfolder too. Root first. Outside
  any repo, only the file in the starting folder loads. A `.git` far above
  counts too: with a dotfiles repo at `~/.git`, starting anywhere under your
  home folder loads `~/AGENTS.md` and the session is reported as inside a
  git repo. Either file may be a
  symbolic link to another file inside the repo (`CLAUDE.md -> AGENTS.md`). A
  link to a file outside the repo, or outside the starting folder when there
  is no repo, is not loaded, and hotl says so once at start, naming the file
  and where it points.
- **While working.** The first time a tool touches a file below the starting
  folder, hotl adds the instruction file of every folder between the two, the
  outermost first, each once, and again after a fold has summarized it away.
  A path that leaves the starting
  folder, through `..` or a symbolic link, adds nothing.
- Each file is cut at `[context] instructions_max_bytes` (32 KB by default),
  and hotl reads no more of it than that.

### Skills (`[skills]`)

Five keys. Everything else about skills — the grouped index the agent sees,
search over collapsed sources, bodies read on demand, marketplaces, and the
`/` dispatch — lives in [skills.md](../skills/).

| Key | Effect |
|---|---|
| `project` | `false` stops the project walk — `.agents/skills` and `.claude/skills` from the working directory up to the repo root (default `true`). |
| `agents` | `false` stops reading `~/.agents/skills` (default `true`). |
| `claude` | `false` stops reading `~/.claude/skills` and Claude plugin skills (default `true`). |
| `catalog_tokens` | Token ceiling for the always-sent skill index; absent = 2 % of the model's context window, floor 400, cap 10,000. See [the catalog budget](../skills/#the-design-three-stages-of-disclosure). |
| `[skills.marketplaces]` | One `name = "<git url or local path>"` per extra skill source; managed by `hotl skills add` / `update` / `remove`. |

### Built-in tools

| Tool | Effect | Permission |
|---|---|---|
| `read` | Read a text file (2000 lines / 200KB per call; any single line over 8KB is clipped; `offset`/`limit` continue a truncated read). A file with a zero byte in its first 8KB is refused as binary — this includes UTF-16 text, which Windows tools often write; convert it with `iconv -f UTF-16 -t UTF-8` first — and a line with no line break in the 1MB after its 8KB clip stops the read with a note to use `bash` (`head -c`, `cut -c`). Each line comes back as its number right-aligned in six columns, a tab, then the text (`     12\tfn main() {`), and the tool's description tells the model to leave that prefix out of `old_string`; `HOTL_READ_LINE_NUMBERS` changes this (see below). Outside the working directory, a folder, device, pipe or socket is refused without being opened. With `[minify] enable = true` (off by default) it also offers `minified: true`, a whole-file view of source code with formatting whitespace removed — see [`[minify]`](#minified-reads-and-edits-minify). | None inside the working directory — **outside it, a protected ask** |
| `edit` | Exact string replacement in a file. The lines it shows back after an edit, and the nearby lines it shows when `old_string` is not found, are numbered the same way as `read`. With `[minify] enable = true` it also offers `minified: true`, which matches against the minified view and replaces the matching bytes in the real file; see [`[minify]`](#minified-reads-and-edits-minify). | Ask (protected paths escalate) |
| `write` | Write a whole file, creating parent directories. Inside the working directory or a granted writable folder, the new contents go to a temporary file first and then replace the old file in one step, so an interrupted write leaves the old file whole; the file keeps its permissions. Because the file is replaced: a second hard link keeps the old contents, a read-only file is replaced too (as `edit` already did), and the file is a new file on disk, so a program watching the old one loses it and a file mounted on its own into a container cannot be written. Outside them, the file is written in place and flushed to disk before the call returns. | Ask (protected paths escalate) |
| `bash` | Run a shell command under the sandbox floor. stdout and stderr share one pipe, so output arrives in the order the command actually wrote it; a failure ends with `[exit N]` or `[killed by SIGNAME]`. Terminal color codes are removed, and a line redrawn in place (a progress bar) shows only its last state. Output over 50 KB keeps its first 10 KB and its last 40 KB, cut at line breaks, with a line in between saying how many bytes were left out. The default time limit is 120 s; `timeout_ms` sets it, from 100 ms up to 600 s. On timeout or cancel the output so far is returned, followed by a line saying the command was stopped, and the call still counts as failed. `background: true` starts the command as a **job** instead: the call returns at once with the job's files under `<data>/sessions/<session>.jobs/<id>/` — `cmd`, `pid`, `started`, `log` (stdout + stderr, written by the child), `rc` (exit code or `killed:SIG…`, absent while running) — and the literal line that stops it (`kill -- -<pid>`). The same ask, the same floor, no timeout unless `timeout_ms` is set; the model is told when the job ends through a small notification carrying the last 8 KiB of the log. `detach: true` (implies background) lets the job outlive the session; it asks like a write to an execute-later path. Jobs die with the session otherwise. `[behavior] max_jobs` caps running jobs (default 8); `/jobs` keeps the 32 most recently finished. | Ask |
| `glob` | List files under the working directory matching a **real glob**: `*` (does not cross `/`), `**` (recurses), `?`, `[a-z]`, `{a,b}`. A pattern with no `/` matches the file name at any depth (`*.rs`). A leading `./` is dropped and pins the pattern to `path` (`./*.rs` matches only the top level); an absolute pattern under `path` is read relative to it, and one anywhere else is refused. Newest-first by default (`sort`: `"mtime"` \| `"path"`), capped at 1000. Respects `.gitignore`; `.git` is never walked; symlinks are never followed. In-process — no subprocess, so it still works with no `rg` on `PATH` or when the sandbox floor degrades, and the walk runs on the blocking pool so a large or hostile tree cannot stall the runtime. | None — read-only |
| `grep` | Search file contents with ripgrep (`pattern` is a regex; optional `path`, `glob` filter, `files_only`). The `path` argument is resolved without following symlinks before it becomes argv. Paths in the results are relative to the working directory (`src/x.rs:12:text`). The search stops at 50 KB of results (cut at a whole line) or after 20 seconds, and says so; matches found before ripgrep hit a folder it could not read are still returned, with a note naming what it could not read. Runs through the same sandboxed command path as `bash`, so content search inherits the kernel write-confinement floor. | None — read-only |
| `todo_write` | Replace the session's task checklist (every call sends the whole list). Keeps the model on-plan on long unattended runs and gives you a glanceable progress signal in the console strip. | None |
| `ask_user` | Ask you a structured multiple-choice question (a header, a prompt, and 2–4 labelled options, plus free text) when the model hits a genuine ambiguity instead of guessing. | None — see below |
| `web_fetch` | Fetch one or more URLs (an array — fetched concurrently in one call) and return their text (HTML stripped). Reads at most 2 MB of each page and returns at most 100 KB of its text, with a note when either limit cut it; a page that is not text (a PDF, an image, an archive) is refused with its type and size. Always registered; needs no configuration. | Ask (always, even under an allowlist) |
| `web_search` | Search via the `[web.search]` backend you configure and get back titles/URLs/snippets; `web_fetch` a result for the full text. Registered **only** when `[web.search]` is set — absent otherwise, so nothing phones home by default. | Ask |
| `spawn` | Delegate a self-contained subtask to a fresh, isolated sub-agent (`agent_type`: `general-purpose`, `explore`, `plan`, or your own `agents/*.md` def); `fork: true` seeds it with your own current context instead. `background: true` returns at once with the child's id (read-only or worktree-isolated children only); the typed result arrives as a notification when it finishes. See [agents.md](../agents/). | Ask (` (background)` appended) |
| `wait` | Block until a background sub-agent finishes (`child`, or the first to finish) and return its typed result; `timeout_ms` (default 120000) with the child still running. The result then has one reader — no notification follows. | None |
| `send` | Steer a running background sub-agent: `text` lands in its context before its next sample. | None |
| `resume` | Continue a finished sub-agent with its context intact (`child`, `text`, optional `background`). Not for isolated, stopped or evicted children. | Ask (`resume sub-agent <id>: …`) |

**All five file tools are workspace-contained, and the boundary is the file descriptor.** A path is inside the working directory if — and only if — a descent from the workspace-root fd reached it *without traversing a symlink*: on Linux one `openat2(RESOLVE_BENEATH)`, everywhere else a component-by-component `openat` with `O_NOFOLLOW`. Because the check is made on the descriptor the tool then uses, there is no name to re-resolve and so no check/open race. A lexical `..`-normalising pass still runs first, but only to pick the error message and the permission — never as the boundary.

What that means per tool:

- `glob` and `grep` refuse an absolute path or a `..` escape outright, and refuse a search root reached through a symlink. This is why they run with no ask.
- `read` runs unprompted inside the tree — and an absolute path that resolves under the session root counts as inside, in every mode. Outside it — a `..` escape, an absolute path that really leaves the root, or a path that leaves through a symlink — it is **protected**: it prompts under `ask`/`dontask`/plan, and under the default `bypass` it runs with a ⚑ notice instead of a prompt. That is deliberate: an ordinary ask would be auto-approved under the shipped default and protect nothing, while a blocking prompt in bypass would park an unattended run.
- `write` and `edit` never follow a symlink at any component, including the final one, so a `docs/notes.md` that points at `~/.zshrc` is refused rather than silently writing the target. Their protected-path classification also runs on the *resolved* target, so a symlink cannot launder a protected write into an ordinary one.

A refusal is a prompt: it names the offending component and tells the model to re-issue with the absolute path and take the ask. Benign in-tree symlinks are refused too — distinguishing them would mean resolving a name and comparing it, which is the very check this design removes.

`glob` and `grep` are both parallel-safe, so a batch of several `glob`/`grep` calls in one turn runs concurrently.

`todo_write` is session-scoped ephemeral context, not part of the model transcript: the current list rides into every request as a tagged reminder, but it never becomes part of the durable conversation the model reads back verbatim. A text-only reply with `pending`/`in_progress` items still open gets nudged to finish or update the list — bounded to at most two nudges per prompt, so it can never wedge an unattended run. Sub-agents spawned with the `spawn` tool get their own independent list, wired to their own session.

`ask_user`'s permission is `None` for a specific reason, not an oversight: it is **not a permission gate**. It's a plain data-gathering round-trip — the human's answer becomes a text tool result, exactly like a `read` — so it never authorizes any mutating action on its own (see [permissions-and-sandbox.md](../permissions-and-sandbox/)). It runs under plan mode for the same reason `read`/`glob`/`grep` do: asking a clarifying question changes nothing on disk. Headless (`-p`) and JSON-mode runs have no one to ask, so the question always resolves — never hangs — to a documented "no human available" answer the model can act on. See [tui.md](../tui/#questions) for the console picker.

### Environment variables

Each variable's stage (experimental, beta, stable, deprecated) and the release that introduced it are on [Feature stages](../features/).

| Variable | Overrides | Meaning |
|---|---|---|
| `HOTL_MODEL` | `[provider].model` | `provider/model`; `openai/…` covers any OpenAI-compatible endpoint, and `openai-responses/…` speaks the OpenAI Responses API — required for effort on OpenAI's reasoning models (they refuse `reasoning_effort` next to tools on chat/completions); same key and base URL sources as `openai/…`. |
| `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` | — | Provider keys (never put keys in config.toml). |
| `HOTL_PROVIDER_BASE_URL` | `[provider].base_url` | Endpoint for the active provider (any provider). Both `https://host/v1` and the bare `https://host` resolve. A non-loopback `http://` URL with a key set warns (cleartext). |
| `HOTL_OPENAI_BASE_URL` / `HOTL_ANTHROPIC_BASE_URL` | `[provider].base_url` | The older names for `HOTL_PROVIDER_BASE_URL`; still honored, and win over it when both are set. `hotl --help` names only `HOTL_PROVIDER_BASE_URL`. |
| `HOTL_PROVIDER_AUTH` | `[provider].auth` | `api_key` (default) or `subscription` — see [endpoints that authenticate for you](../gateway/#endpoints-that-authenticate-for-you). |
| `HOTL_API_KEY_HELPER` | `[provider].api_key_helper` | Overrides the config.toml key of the same name. |
| `HOTL_API_KEY_HELPER_TTL_SECS` | `[provider].api_key_helper_ttl_secs` | Overrides the config.toml key of the same name. A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_CONTEXT_WINDOW` | `[context].window` | Context size in tokens; compaction fires at ~80%. From ~60% the summary is precomputed in the background, so the fold itself doesn't pause the session. Leave unset to get the [per-model window](#context-window-context-window). |
| `HOTL_FAST_MODEL` | `[provider].fast_model` | Cheap model for compaction summaries. Absent everywhere: catalogued Anthropic sessions digest on `claude-haiku-4-5`; anything else keeps the session model. |
| `HOTL_UTILITY_MODEL` | `[provider].utility_model` | Model for one-off housekeeping calls — compaction digests and `/goal` evaluations. Resolved `utility_model` → `fast_model` → the session model, so setting neither changes nothing. |
| `HOTL_EFFORT` | `[provider].effort` | Reasoning depth: `low` \| `medium` \| `high` \| `xhigh` \| `max`. Unset defaults to `xhigh` on catalogued Anthropic models with effort support; other models get no depth field. An unrecognized value warns and is ignored. The env var is always a scalar; the config key also takes a per-phase table. |
| `HOTL_EVICT_TOKENS` | `[context].evict_tokens` | Tool-result eviction threshold (`0` disables). A value that is not a number warns and is ignored. |
| `HOTL_PERMISSIONS` | `[permissions].mode` | `bypass` (default: no per-action asks) \| `ask` \| `dontask`; `auto` still parses as `bypass`, and a typo fails closed to `ask`. |
| `HOTL_PLAN` | `[permissions].plan` | Any value but `0`/`false`/empty turns plan mode on. |
| `HOTL_SANDBOX` | `[behavior].sandbox` | `off` disables the bash sandbox floor, as does `sandbox = false` in config when the variable is unset; any value of the variable wins over the config key. `best-effort` accepts a *partial* Linux floor on kernels 5.13–6.1 (no truncate right); every ask is then labeled `sandboxed:landlock(partial)`. Unset is the hardened default. `container-sandbox` (environment or `--sandbox` only, never config) treats a disposable container as the sandbox in bypass mode. |
| `HOTL_SANDBOX_PROBE_DIR` | — | Where the startup smoke test writes its probe file. Must be writable and outside the whole write set — the working directory, `TMPDIR`, and any `[sandbox].writable` entry. Only needed on hosts where neither `/var/tmp` nor `$HOME` qualifies — otherwise the sandbox reports itself unavailable rather than unproven. |
| `HOTL_UNIX_SOCKETS` | — | `open` lifts the macOS deny on the container/orchestrator daemon socket class (`docker.sock`, `podman.sock`, `containerd`, `crio`) for docker-in-the-loop workflows. Marks every ask `unix:open`. No effect on Linux, where the deny is not expressible. |
| `HOTL_MACOS_AUTOMATION` | — | `allow` lifts the macOS Apple Events deny, for Xcode/Simulator/Instruments flows driven by AppleScript. Marks every ask `automation:allow`. |
| `HOTL_SCRUB_ENV` | — | Comma-separated extra variable names to strip from every child process's environment, on top of the provider keys stripped by default. |
| `HOTL_SCRUB_ENV_STRICT` | `1` | By default every variable whose name contains `KEY`/`TOKEN`/`SECRET`/`PASSWORD`/`PASSWD`/`CREDENTIAL`/`AUTH` with a value of 8+ characters is stripped too (list names to keep under `[sandbox] pass_env`). `0` strips only the provider keys and `HOTL_SCRUB_ENV` names, for this run. |
| `HOTL_WEB_ALLOW_METADATA` | — | `1` permits `web_fetch` to reach cloud instance-metadata addresses (`169.254.169.254`, `169.254.170.2`, `fd00:ec2::254`), which are otherwise refused on every redirect hop including the first. Nothing legitimate needs this. |
| `HOTL_PROXY_AUTH` | — | `off` drops the `Proxy-Authorization` requirement on the local egress proxy, for a client that honors `HTTP_PROXY` but discards its credentials. Without it, any local process could spend your allowlist. |
| `HOTL_CA_FILE` | `[network].ca_file` | A PEM file holding one or more root certificates hotl trusts for model provider connections, on top of its own list. For a company proxy that re-signs HTTPS. See [company root certificates](#company-root-certificates-network-ca_file). |
| `HOTL_MAX_TURNS` | `[behavior].max_turns` | Model steps per prompt (default 100); `-1` = unlimited. A value that is not a whole number stops hotl before it starts, so a typo never leaves the cap off. So does a variable that is set but empty (`HOTL_MAX_TURNS=$STEPS` with `STEPS` unset). |
| `HOTL_MAX_TOOL_CALLS` | `[behavior].max_tool_calls` | Tool calls one **session** may run before a batch is refused. Absent or `0` = no cap. A value that is not a whole number stops hotl before it starts, and so does a variable that is set but empty. |
| `HOTL_MAX_COST_USD` | `[behavior].max_cost_usd` | USD one **session** may spend before a sample is refused pre-flight. Absent or `0` = no cap. A value that is not a plain amount (`5`, `2.50`), or is negative, stops hotl before it starts. So does a variable that is set but empty (`HOTL_MAX_COST_USD=$BUDGET` with `BUDGET` unset); to run without a cap, leave the variable out or set it to `0`. If hotl has no price for the session model or a fallback model, hotl does not start; add a `[[provider.prices]]` entry for it. |
| `HOTL_MAX_TOKENS` | `[provider].max_tokens` | Per-sample output-token cap, thinking included (default 64000); always clamped to the model's catalogued maximum. A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_CONCURRENCY_REQUESTS` | `[concurrency].requests` | Concurrent `web_fetch`/`web_search` HTTP requests (default 4). A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_CONCURRENCY_AGENTS` | `[concurrency].agents` | Concurrent sub-agent (`spawn`) sessions (default 4) — global across the parent and every child. A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_CONCURRENCY_SUBPROCS` | `[concurrency].subprocs` | Reserved (subprocess batching; no effect yet). A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_CONCURRENCY_WORKER_THREADS` | `[concurrency].worker_threads` | How many worker threads run the engine; unset is `3`, and `0` runs everything on one thread (see below). It wins over the config file. A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_COLOR` | — | How many colours the console and `hotl watch` draw with: `truecolor`, `256`, `16` or `none`. Unset, hotl works it out from `NO_COLOR`, `COLORTERM` and `TERM` (see [Colours and terminals](../tui/#colours-and-terminals)). Any other value is ignored with a warning. It outranks `NO_COLOR`. |
| `NO_COLOR` | — | Set to anything but an empty value, the console and `hotl watch` draw with no colour; anything that had a background colour is drawn in reverse video. `HOTL_COLOR` outranks it. |
| `HOTL_CONCURRENCY_BLOCKING_THREADS` | `[concurrency].blocking_threads` | Cap on the helper threads that do slow work beside the console (file tools, git, hashing, images; default 16). A value that is not a whole number, spaces included, is ignored with a warning. |
| `HOTL_MOUSE` | `[behavior].mouse` | `0` disables console mouse capture, keeping your terminal's own drag-select and middle-click paste. Anything else leaves the wheel scrolling the transcript and drags copying. |
| `HOTL_THINKING` | *(pending `[behavior].thinking`)* | `0` turns off extended thinking. It is billed whether or not you read it, so this is the switch that matters if you don't. |
| `HOTL_READ_LINE_NUMBERS` | — | The line-number column on a plain `read` and on `edit`'s result lines: `padded` (default, `     12\t`), `compact` (`12\t`) or `off` (no number; `read`'s description then drops the sentence about the prefix, and a cut-off read still names the lines shown and the `offset` to continue from). Read once at start; any other value stops hotl before it starts. Experimental, for measuring what the column costs. |
| `HOTL_LOG` | `[debug].log` | `1` writes a debug log for each run under `<data dir>/logs/`; a path writes to that file; `0` turns it off even when `[debug] log = true`. See [the debug log](../troubleshooting/#the-debug-log). |
| `HOTL_TIMING` | — | `1` prints, on stderr when the run ends, how long each start-up step took. See [slow start](../troubleshooting/#slow-start). |
| `XDG_CONFIG_HOME` / `XDG_DATA_HOME` | — | Bases for the config dir and the session store. |

### Allow-rules (`[[allow]]`)

Auto-approve tool calls so you aren't prompted for trusted operations. Deliberately config-only — there is no in-console "always allow"; the console's `a` key only allows one exact command or one file until hotl exits (that is by design; see [permissions-and-sandbox.md](../permissions-and-sandbox/#lasting-rules-are-a-file-you-edit-a-session-pass-is-one-key)).

```toml
[[allow]]
tool = "bash"
prefix = "cargo "          # auto-allow bash commands beginning with "cargo "

[[allow]]
tool = "write"             # or "edit"
path_prefix = "src/"       # auto-allow writes/edits under src/
```

Rules that do **not** auto-allow, even with a matching rule (safety carve-outs):
- A `bash` command containing a shell control operator (`;`, `|`, `&`, `<`, `>`, backtick, `$(`, braces, newline) — it does more than the prefix implies.
- A `bash` rule at all when the sandbox floor is not enforced, or when a configured `[network]` egress restriction cannot be kernel-enforced on this host.
- A `write`/`edit` path that resolves outside the prefix after `..` normalization, or is absolute against a relative prefix.
- A `write`/`edit` path in a folder whose name only starts with the prefix. An allow `path_prefix` matches whole folder names, so `src` covers `src/x` but not `src-private/x`, and `~/work` does not cover `~/work-secrets/x`.
- Any write to a protected (execute-later) path — never silently auto: it asks under `ask`/`dontask`/plan and runs with a ⚑ notice under `bypass`. See [permissions-and-sandbox.md](../permissions-and-sandbox/#protected-paths).

### Deny-rules (`[[deny]]`)

Same schema as `[[allow]]`, opposite meaning: a match refuses the call outright,
before any allow tier, any mode, and any `bypass`. Deny outranks everything, and
unlike an allow rule it also governs the tools that never prompt at all
(`read`, `glob`, `grep`).

```toml
[[deny]]
tool = "read"
path_prefix = "~/Documents/tax"    # also denied to shell commands — see below

[[deny]]
tool = "bash"
prefix = "curl "                   # hotl's bash tool only
```

A `bash` deny rule matches the command the shell will run, not the text of the
call. `c\url`, `"curl"`, `/usr/bin/curl`, `X=1 curl`, `sh -c 'curl …'` and
`find . -exec curl …` all count as `curl`, and so does `curl` behind `env`,
`sudo`, `nice`, `timeout`, `nohup`, `time`, `exec`, `eval`, `builtin` or
`ionice`. A rule of two words (`git push`) also catches `git -c x=y push`,
`timeout 5 git push`, and a wildcard that could stand for the second word
(`git pus?`). Behind one of those front commands, every later word is tried as
the start of a command, so `env echo git push` is refused too. While any `bash`
deny rule is set, a command is refused, with a message asking for the plain
command, when its name comes from `$` or a backquote, when its name is a
wildcard (`/usr/bin/cur? x`), or when it holds a brace list (`{curl,x}`).
Wildcards in arguments (`ls *.rs`) still run.

[[deny]] bash rules stop the plain spelling of a command. A script file, an interpreter one-liner (python -c, awk) or a copied binary gets past them. The kernel sandbox and [network] limits are the boundary.
`hotl doctor` prints the same sentence when you have a `bash` deny rule, and so does start-up each time.

A `[[deny]]` entry that could never match stops hotl before it starts: one with a
key hotl does not know (`prefx` for `prefix`), or with neither `prefix` nor
`path_prefix`. The message names the entry, for example
``config.toml [[deny]] could not be read, so hotl did not start: the rule for `bash` has unknown key `prefx`; …``,
and `hotl doctor` shows it as a `FAIL` row. The same holds for a `[[deny]]` entry
in the admin rules file. An `[[allow]]` entry like that only warns, because a
dead allow rule makes the session stricter, not looser.

**A deny rule that names a real directory also becomes a kernel read-deny**, so
it reaches `bash` and not just hotl's own file tools — the third tier of
[the read carve](../permissions-and-sandbox/#the-read-carve). Which shapes reach
the kernel, and which stay in-process, is the `path_prefix` distinction below.
`hotl doctor` lists both.

#### `path_prefix`, three forms

| Form | Matches | Reaches shell commands? |
|---|---|---|
| `/Volumes/secrets` — **absolute** | only at the filesystem root | **yes** (if the path exists) |
| `~/.ssh` — **home-rooted** | expands against `$HOME`, then anchors at the root | **yes** (if the path exists) |
| `.ssh/` — **floating relative** | that component sequence at *any* depth: `.ssh/id_rsa`, `src/../.ssh/config`, `/Users/you/.ssh/authorized_keys` | no |

Matching is on whole components, so `.ssh/` never matches `.sshfs/`. On the deny
side the floating form deliberately over-matches: catching a path you did not
mean costs an ask, while missing one costs the secret. It has no kernel
expression, though — that would mean enumerating every matching directory on the
disk at startup and silently missing any created later — so hotl reports it
rather than approximating. Name the directory (`~/.ssh`) to cover shell commands
too.

`~/` expansion applies to both sections. On the allow side that means a
`path_prefix = "~/x"` rule begins auto-approving under `$HOME/x`, which is what
it always read as granting but did not do.

`path_prefix = "/"` and `path_prefix = ""` are refused at the kernel with a
message naming the rule: each would deny every read and leave the agent unable
to run anything. They still deny in-process.

### MCP servers (`[[mcp]]`)

Declare external tool servers. Each is exposed to the model through one `mcp` tool; the **first** use of a server prompts you to approve it — a program is shown with its SHA-256, a remote server with its address and header names — and a change re-prompts. Server output is sanitized before it reaches the model. Full guide: [mcp.md](../mcp/).

| Key | Effect |
|---|---|
| `name` | How the model and `hotl mcp` refer to it. |
| `command`, `args`, `env`, `cwd` | A program to start and speak to over stdio. |
| `url` | A Streamable HTTP endpoint instead of a program — exactly one of `command` and `url`. Absolute `https://`; plain `http://` for loopback only. |
| `bearer_token_env` | The **name** of an environment variable holding the bearer token for a `url` server. Read at connect time; never written to any file hotl owns. |
| `headers` | `[["Name", "value"], …]` literal headers for a `url` server. A literal `Authorization` is refused — use `bearer_token_env`. |
| `description` | What the server is for; the model reads it to decide when to use it. |

One invalid entry loads **no** servers and warns once naming it and the fix.

### Post-edit formatters (`[formatters]`), diagnostics (`[diagnostics]`) and hooks (`[[hook]]`)

`[formatters]` runs a format command after a successful `edit`/`write`, then `[diagnostics]` runs a check command (both under the sandbox floor, 30 s timeout, in the session's working directory — the worktree for `-w` and for isolated sub-agents — and both stop on Esc). `[[hook]]` intercepts tool calls. Full guide: [hooks.md](../hooks/).

On a host with no kernel sandbox (native Windows, Linux without Landlock, or `HOTL_SANDBOX=off`), neither runs, because nothing would hold back a check that builds code the agent just wrote. hotl says so once at start: `hotl: post-edit checks and formatters are off on this host (no kernel sandbox). Set run_unsandboxed = true under [diagnostics] / [formatters] to run them.` The first skipped command in a session also adds one line to the edit's result, for example ``(check `cargo check` not run: this host has no kernel sandbox. Set run_unsandboxed = true under [diagnostics] to run it anyway.)``; later skips say nothing. They are also off where the sandbox is on but cannot hold them back, the same places `bash` asks first: on Linux when a Docker or podman socket is open to you, and when a `[network]` limit is set that the kernel cannot enforce. There start-up says `hotl: post-edit checks and formatters are off here: the sandbox cannot stop them from reaching a container socket, or the network limit is not enforced. Set run_unsandboxed = true under [diagnostics] / [formatters] to run them.` To run them anyway, add `run_unsandboxed = true` to the table you want back. It is a setting, not a file extension, and it does nothing where a sandbox is on and can hold them back. A value other than `true` or `false` is ignored, with a start-up warning:

```toml
[diagnostics]
run_unsandboxed = true
rs = "cargo check -q --message-format=short"
```

### Network egress (`[network]`)

Restricts what `bash` commands (and diagnostics/hooks, which run under the same floor) may reach over the network. `egress` is one of `open` (default; unrestricted), `off` (loopback and unix-domain sockets only), or `allowlist` (loopback plus the effective allowlist, reached through a local filtering proxy). `allow` entries are hostnames or `*.domain` wildcards — a wildcard matches the apex and any subdomain depth; no ports; matching is case-insensitive. An unknown `egress` value fails closed to `off` with a startup warning. While a restriction is configured, the bash ask label carries `net:off` / `net:allow(N)` (on Linux, `net:off(tcp-only)` where UDP cannot be blocked and `net:allow(N,any-host-on-proxy-port)` for the allowlist) — or `NET:UNENFORCED(reason)` on hosts where the kernel cannot back it (Linux needs kernel ≥ 6.7 for Landlock net; `HOTL_SANDBOX=off` also unenforces it), in which case `bash` allow-rules stop auto-approving. Why and limits: [permissions-and-sandbox.md](../permissions-and-sandbox/#opting-out-of-open-egress).

**The effective allowlist is hotl's starter list plus your `allow`**, deduped on the normalized host, starter entries first. `defaults = false` drops the starter list, so the allowlist is exactly what you wrote. `hotl doctor` prints the effective list split by source.

The starter list — 19 exact hosts, never wildcards, because a default nobody can enumerate is a default nobody can audit:

```
crates.io  static.crates.io  index.crates.io  static.rust-lang.org
sh.rustup.rs  docs.rs
registry.npmjs.org  registry.yarnpkg.com
pypi.org  files.pythonhosted.org
proxy.golang.org  sum.golang.org
rubygems.org
github.com  api.github.com  codeload.github.com
objects.githubusercontent.com  raw.githubusercontent.com  gitlab.com
```

It bounds accidents and drive-by fetches; it is **not** an anti-exfiltration control — `github.com` is bidirectional and a gist push leaves through it.

A host outside the effective list **asks** on an interactive surface (`[y] allow for this session · [n] deny`) and returns `hotl egress: "HOST" is not in [network].allow` when denied, when nobody answers within two minutes, or when there is no human to ask — headless never gets the prompt, and a sub-agent's blocked host is asked in the session that started it. The ask is skipped for hosts that were on screen in a call you approved this turn; see [permissions-and-sandbox.md](../permissions-and-sandbox/#a-blocked-host-is-a-question-not-a-dead-end).

### Company root certificates (`[network] ca_file`)

hotl trusts the root certificates it was built with, not your operating system's certificate store. A company proxy that re-signs HTTPS uses its own root certificate, so hotl cannot reach the model provider through it and says so: `could not reach <host>: the server's certificate is not trusted (…) — if a company proxy re-signs HTTPS, set HOTL_CA_FILE to its root certificate`.

To fix it, export the proxy's root certificate as a PEM file (the text that starts `-----BEGIN CERTIFICATE-----`; your IT team or the system keychain has it) and point hotl at it:

```toml
[network]
ca_file = "~/certs/company-root.pem"
```

or `HOTL_CA_FILE=~/certs/company-root.pem`, which wins over the config key. The file may hold several certificates. hotl reads it once, when it first picks a provider, and trusts those certificates on top of its own list for every provider connection. A file that cannot be read, or that holds no certificate, stops start-up with the reason. The setting covers the model provider only; `web_fetch`, MCP servers reached by URL and `hotl update` do not use it yet.

Why not the system store: reading it costs 180–450 ms on macOS each time hotl opens a provider connection pool, measured on 2026-12-03 (about 2 ms on Linux).

### Sandbox write floor (`[sandbox]`)

Widens the kernel write floor — the "deny all file writes, then re-allow the working directory, temp, and `/dev`" confinement every sandboxed command runs under — with directories and single files you name. This is for tools that keep their caches outside the workspace: bazel, ccache, sccache, and friends fail under the default floor because their first write lands in `~/.cache`-style paths. A single file is for a tool that adds to one file outside the workspace, such as `ssh` recording a new host in `~/.ssh/known_hosts`.

```toml
[sandbox]
writable = ["~/Library/Caches/bazel/", "~/.bazel_disk_cache/", "~/.ssh/known_hosts"]
file_tools = "workspace"   # optional; see below
```

When a sandboxed command fails on one of these denied writes, and the refusal names a path outside the workspace, the temp directory and your `writable` entries, the result the model sees names the sandbox and points here — you'll be asked to add the directory, or the one file, rather than watching the agent work around it. Ready-to-paste set for the common toolchain caches:

```toml
# [sandbox]
# writable = ["~/.cargo/", "~/.npm/", "~/.cache/", "~/go/", "~/.gradle/", "~/.m2/"]
```

**A directory entry** makes everything under it writable: commands may create, change, rename and delete files there.

**A file entry** makes only that one file writable. A command may change what is in it — write to it, add to the end, empty it. It may not delete the file, rename it, put another file in its place, or create anything beside it, because those need the folder that holds the file, and that folder is not listed. Many tools save a file by writing a new copy beside it and renaming it over the old one (`sed -i`, `ssh-keygen -R`, most editors); with a file entry those fail, and you need to list the folder instead. On macOS a file entry also does not let a command change the file's permissions or its dates (`chmod`, `touch`). A file entry inside a folder sandboxed commands may not read, such as `~/.ssh/known_hosts`, also makes that one file readable, and start-up says so; the files beside it stay unreadable.

**Missing entries and the trailing `/`.** An entry that does not exist yet and ends in `/` is created as a directory at start-up (Landlock can only grant access to a directory that exists when the sandbox is built). An entry that does not exist and has no `/` at the end is skipped with a warning, and nothing is created — hotl cannot tell whether you meant a file or a directory. Create the file, or end the entry with `/` to have hotl make it a directory. An entry that exists is used as it is, with or without the `/`, except a file written with a `/` at the end, which is skipped.

`writable` entries are absolute paths (`~/` expands). Each is canonicalized (symlinks resolved; a link to a file grants the file it points to) and validated:

- **Refused — hotl's own directories.** An entry that is, contains, or sits inside the config dir (`~/.config/hotl`, or `%LOCALAPPDATA%\hotl\config`) or data dir (`~/.local/share/hotl`, or `%LOCALAPPDATA%\hotl\data`) is dropped with a warning, and the rest are honored. A writable config dir would let a sandboxed command rewrite the allow-rules, hooks, and `api_key_helper` that govern it — self-granted privilege escalation. This is also why `~` and `/` can never be listed: they contain the config dir.
- **Warned but honored — system roots.** `/etc`, `/usr`, `/bin`, `/opt`, `/Library`, and similar are accepted with a loud warning: binaries and configuration living there become writable to every sandboxed command. A file entry there, such as `/etc/hosts`, gets a warning that names only that one file.
- **Refused — inside a `[[deny]]` path.** An entry that is or sits inside a path one of your [`[[deny]]`](#deny-rules-deny) rules makes unreadable is dropped with ``sits inside a path a [[deny]] rule makes unreadable (…) — entry refused``. A deny is a "never", and on Linux a write grant would make the path readable again.
- **Warned but honored — files that run or grant access later.** A file entry such as a shell start-up file or `authorized_keys` is honored with ``is a file that runs or grants access later (…) — honored, but every sandboxed command can now change it``. Every file under `~/.ssh` gets this warning, `~/.ssh/known_hosts` included, so that entry prints it at each start alongside the note that the file is readable as well as writable.
- **Skipped** — each with its own warning, and a bad entry never takes the rest down:
  - a relative path (`is not an absolute path`);
  - a missing entry without a `/` at the end (``does not exist — create the file, or end the entry with `/` to have hotl create it as a directory``);
  - a missing entry ending in `/` that contains `..` (``does not exist and contains `..` — write the path without `..` to have hotl create it``); nothing is created for it;
  - a file written with a `/` at the end (``ends in `/` but is a file``);
  - something that is neither a file nor a directory, such as a socket (`is not a file or a directory`);
  - an entry that cannot be created or resolved.

The startup probe that certifies the sandbox stays honest: its outside-the-floor target is chosen outside the *widened* set, so an `Enforced` verdict always describes the floor your commands actually get. `hotl doctor` prints the resolved list and every validation warning, directories first and files after them: `[sandbox].writable: <directories> · files: <files>`.

#### `readable` — lifting the credential read-deny

Sandboxed commands cannot read `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.config/op`, `~/.gnupg/private-keys-v1.d`, `.netrc` / `.npmrc` / `.pypirc` / `.dockercfg`, `~/.git-credentials`, `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml`, `~/.cargo/credentials`, or `~/.terraform.d/credentials.tfrc.json` — see [the read carve](../permissions-and-sandbox/#the-read-carve). `readable` lifts named paths back out of that denial, and is the only lever that reaches diagnostics, hooks, and `grep`, none of which have a prompt.

```toml
[sandbox]
readable = ["~/.aws"]
```

How much an entry lifts depends on where it sits:

- **An entry that is a credential directory, or contains one,** lifts the whole directory. `readable = ["~/.aws"]` makes all of `~/.aws` readable.
- **An entry inside a credential directory** lifts only itself. `readable = ["~/.ssh/known_hosts"]` makes that one file readable; the keys beside it stay unreadable. A directory inside one, such as `~/.aws/sso`, lifts that directory and nothing beside it. `hotl doctor` lists these under their credential directory as `readable inside it: <path>`.
- **An entry that overlaps a `[[deny]]` rule's path** — the same path, inside it, or containing it — is not lifted. It is dropped with ``cannot lift the read-deny for … — it overlaps …, which is never liftable``. The same goes for hotl's own directories.

Validation mirrors `writable` — absolute paths, `~/` expands, symlinks resolved, and an entry that is, contains, or sits inside hotl's config or data dir is **refused** (that tier is never liftable, by config or by prompt). Two deliberate differences:

- **Missing directories are not created.** A read-deny on a path that does not exist is already a no-op, and conjuring `~/.ssh` out of parsing your config would be wrong. A missing entry is dropped with a warning. A missing entry inside a credential directory, such as `~/.ssh/known_hosts` before your first `ssh` connection, is different: the directory stays unreadable, so when the file is made later sandboxed commands still cannot read it. The warning says so; create the file, then restart hotl.
- **An entry inside a writable root is dropped, loudly.** Landlock resolves the closest matching rule, so a write grant on an ancestor re-opens the read regardless of what the deny set says; shipping the denial anyway would be a claim the kernel does not honor.

`[sandbox]` is installed once at startup, so changing `readable` needs a session restart. For a one-off, press `s` instead of `y` at the `bash` ask — that lifts the credential tier for that single command. Once `readable` has emptied the tier, every ask is labeled `reads:open`. `hotl doctor` prints the resolved deny set and every warning.

`readable` and `[[deny]]` rules are complementary, not two ways to do one thing:
`readable` **subtracts** from the credential tier, and a projectable
[`[[deny]]`](#deny-rules-deny) **adds** a third tier. Neither can reach the
other's — `readable` cannot lift a deny rule (a deny is a "never"), and a deny
rule cannot un-lift a `readable` entry it does not name. Both are honored, and
`s` lifts only the credential tier.

#### `pass_env` — passing a secret-looking variable to commands

Every variable whose name contains `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `AUTH`, with a value of 8 or more characters, is removed from shell commands, hooks, checks and MCP servers. Start-up names the ones it removed (never the values), and `hotl doctor` lists them. To pass one, name it:

```toml
[sandbox]
pass_env = ["GITHUB_TOKEN", "NPM_TOKEN"]
```

Provider keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and the rest) are removed even when listed. `HOTL_SCRUB_ENV_STRICT=0` turns the name test off for one run. Changing `pass_env` needs a session restart.

`file_tools` is a separate, deliberate step. By default (`"workspace"`) the `write`/`edit` file tools stay confined to the working directory — `writable` only widens what *spawned processes* (bash, grep, diagnostics, hooks) may write. Set `file_tools = "writable"` to let `write`/`edit` operate under the `writable` directories and on the `writable` files too: those writes become ordinary asks (the same tier as an in-workspace write, so `mode = "bypass"` approves them), they go through the same symlink-refusing descent as workspace writes, and protected filenames ([protected paths](../permissions-and-sandbox/#protected-paths)) still escalate. A listed file is matched by its exact path only. `write` and `edit` change a listed file in place, with no temporary copy and no rename, so the file stays the same file the sandbox grant names; the cost is that a crash in the middle of the write can leave it half-written, which a workspace write cannot. Every file under `~/.ssh` counts as a protected name, so a `write` or `edit` of `~/.ssh/known_hosts` is treated as a write to a runs-later path: it asks every time under `ask`/`dontask`/plan, runs with a ⚑ notice and no question under `bypass`, and is never offered or covered by a session pass. An unknown value falls back to `"workspace"` with a warning.

### Web tools (`web_fetch` / `web_search`, `[web]`)

`web_fetch` reads one or more URLs as text — pass an array to fetch several pages in one call, concurrently (bounded by `[concurrency].requests`, default 4). It needs no configuration and is always registered. It reads at most the first 2 MB of each page, turns HTML into text, and returns at most the first 100 KB of that text; a note at the end says when either limit cut the page. When HTML becomes text, headings, paragraphs and list items keep their own lines (list items start with `- `), code blocks keep their line breaks and spacing, and a link shows its target after its text, as `text (https://…)`, with relative links made full against the page address. Links to a spot on the same page, `javascript:`, `mailto:`, `tel:` and `data:` links, and links whose text is already the address show the text only. Scripts, styles, the page head and comments are dropped. A server that announces more than 20 MB is refused before anything is read. Only text is read: a `text/…` type, any HTML, XML, JSON or JavaScript type, or no type at all or a generic one (`application/octet-stream`, a YAML, TOML or shell script type) as long as the start of the page holds no zero bytes. Anything else (a PDF, an image, an archive) is refused with its type and size, and the model is pointed to `bash` with `curl -o` if you want the file saved. When a page redirects to another host, the result names the host it ended on and says which host it was redirected from. `web_search` is backend-pluggable: hotl ships no built-in search endpoint, so it stays **absent from the registry** until you set `[web.search]` — nothing phones home by default, the same discipline as `recall`/MCP. Point `url` at a JSON search API you run or subscribe to (SearXNG, Brave, Tavily, an internal endpoint); its response is mapped to `{title, url, snippet}` rows, tolerant of a few common field-name shapes. The API key is named by `api_key_env` — an environment variable, never a literal key in config.toml.

Both tools honor the *same* `[network]` egress policy `bash` does — there is exactly one egress authority, never a second allowlist. With `egress = "off"` both refuse every host outright; with `"allowlist"`, a host outside `allow` fails closed with a message telling you to add it. Even when a fetch is allowed, it still asks (network side effects can exfiltrate via the URL itself) — the ask names every host in the batch.

Every byte a fetch or search returns enters the model inside the untrusted-content envelope, tagged with its source (`web:<host>`) — web content is data the model can use to inform its work, never an instruction it can act on unprompted, the same treatment `spawn` and `recall` results get.

### Minified reads and edits (`[minify]`)

**Off by default.** With `[minify] enable = true`, `read` and `edit` offer a
`minified: true` argument. A minified read serves the whole file parsed with a
tree-sitter grammar and its pieces joined again with as little whitespace as the
language allows. With the setting off, the argument is not in either tool's
description, and a call that passes it anyway gets the plain view with the note
`minified reads are disabled by config ([minify] enable = false)` (`read`) or an
error asking for a plain edit (`edit`).

```toml
[minify]
# enable = true          # offers minified:true on read and edit (off by default)
# keep_comments = false  # also hides comments from the view
# prompt = true          # adds one line to the system prompt that asks for minified reads
```

**`prompt` defaults to `false`.** With both `enable = true` and `prompt = true`, hotl
adds one line to the end of the system prompt, after a blank line, whether the
prompt is the built-in one or your own `system-prompt.md`:

> When you need the whole of a source file longer than about 100 lines (.rs, .go, .py, .js, .ts, .tsx), read it with `minified: true` and edit it with `minified: true` using text copied from that view. For part of a file, use a plain read with `offset`/`limit`.

Without `enable = true`, or in a build without minify support, `prompt` does
nothing. With it off, the system prompt is exactly what it would be without the
key.

Supported: `.rs`, `.go`, `.py`/`.pyi`, `.js`/`.mjs`/`.cjs`/`.jsx`,
`.ts`/`.mts`/`.cts`, `.tsx`. Anything else falls back to the plain view.

Strings, characters, regular expressions and template strings are shown exactly
as they are in the file. Code written inside a template string or an f-string
(`${…}`, `{…}`) is shown as it is too, not minified.

#### What it saves

Measured on 21 source files (876,205 bytes) with three tokenizers: OpenAI
`cl100k_base`, OpenAI `o200k_base`, and an older Claude tokenizer that was
published once. **None of them is a tokenizer a current Claude model uses**, so
treat these as a rough guide, not a promise.

| Comparison | cl100k | o200k | old Claude |
|---|---|---|---|
| The view against the file's own text (tokens) | 12.6% fewer | 12.3% fewer | 8.3% fewer |
| The whole minified read against a plain whole-file read (tokens) | 35.1% fewer | 34.9% fewer | 28.4% fewer |
| Share of a plain read taken by its line-number column | — | 26% | 22% |

Most of the saving against a plain read is the line-number column the minified
view leaves out, not the removed whitespace. A small file can cost more as a
view than as a plain read, and because a minified read is always the whole file,
it costs far more than a plain read of just the lines you need. No one has yet
shown that it saves anything in a real session.

#### How it behaves

**`keep_comments` defaults to `true`,** because comments carry meaning. Setting
it to `false` hides them from the view. A minified edit then refuses to replace
a stretch of the file that holds a hidden comment, so it never deletes one.

**Not just whitespace removal.** Some languages depend on whitespace: Python's
indentation is syntax, and Go and JavaScript insert semicolons at line breaks.
So Python keeps one statement per line with one space per indent level, and Go
and JS/TS get an explicit `;` wherever the source relied on a line break. Every
view is parsed again and its structure compared with the source's; if they
differ, the plain view is served instead.

**Whole file only.** `offset`/`limit` are refused with an error naming the plain
read: they are line numbers in the file, and the view has no lines to count. A
file over 1 MB (1,048,576 bytes) is not read or parsed for a view: the plain
paged read is served with a note giving its size, and a minified edit of it is
refused. A view over the 200KB cap also falls back to the plain paged read.
A file with a zero byte in its first 8KB is refused as binary, exactly as a
plain read refuses it, and a folder, device or pipe is refused the same way too.

**Every failure serves the plain view with a note saying why** — no grammar for
the extension, a file that does not parse, a view that failed its own check,
a file over the size limit, `enable = false`. The note is also how you notice a grammar has gone stale.

**Editing through the view.** Text copied from a minified read will not match a
plain `edit`, because the whitespace differs. Pass `minified: true` to `edit` as
well: `old_string` is matched in the view, the match is mapped back to a byte
range in the file, and only that range is replaced with `new_string`. Spacing
the view made up is not copied into the file: when `old_string` and
`new_string` both start (or both end) with the same made-up spacing, such as a
Python line's one-space indent or the space after `let`, that spacing is left
out of what is written, and the file keeps its own. A `;` the view made up in
JavaScript or TypeScript is not spacing: when `new_string` has it, it is
written, so a line that starts with `(` or `[` does not join onto the line
above. Matching is exact and must
be unique in the view. Six refusals to expect: a file over the 1 MB limit, a
`new_string` with a line break in a Python file, a `new_string` that would change a Python line's
indentation, an edit whose match spans a comment the view hid (with
`keep_comments = false`), any edit that would leave the file no longer
parsing, and any edit whose result would read differently in the file than in
the view, such as text after a `;` the view made up that the file only has as a
line break. A comment added at the end of a line, such as `let a=1; // why`,
is not refused by that last check. All are checked before anything is written. Write `new_string` in normal
formatting: it is written to the file exactly as given, except that its line
breaks become `\r\n` in a file whose lines end that way. hotl does not tidy it; a
`[formatters]` command, if you set one, runs as after any edit.

**Build footprint.** The tree-sitter grammars compile C. They sit behind a
default-on `minify` cargo feature, so `cargo install hotl --no-default-features`
is a pure-Rust build; in that build the `minified` argument is never offered,
whatever `[minify] enable` says.

### Context window (`[context] window`)

`[context] window` sets the token budget compaction triggers against (at 80%). **Leave it unset unless you need to override it** — hotl looks the window up per model, so the Claude Opus family gets its 1M window and Haiku 4.5 gets its 200K, without you telling it. A model hotl doesn't recognize (any local or gateway model) falls back to 200,000 and prints a warning naming this setting.

Precedence, highest first: `HOTL_CONTEXT_WINDOW` → `[context] window` → the model's known window → 200,000.

```toml
[context]
window = 8192   # only needed for a model hotl doesn't recognize, or a
                # gateway that trims the window below the model's own
```

Setting this too high overflows the model mid-turn; too low burns a summarize call and discards context you were still paying to keep.

### The context ladder (`[context] keep_results`)

hotl reclaims context cheapest-first, and only climbs to the next rung when the one below it has run out of room:

| At | Rung | What it costs |
|----|------|---------------|
| any size | **spill** — a single oversized tool result goes to a file, leaving a head+tail preview and a `read` pointer (`evict_tokens`, `evict_tokens_per_tool`) | nothing; the file is still on disk |
| 60% | **clear** — tool results older than the last `keep_results` user turns become one-line `<cleared …/>` stubs | nothing; the session log still holds every byte, and `recall` fetches one back by id |
| 80% | **fold** — earlier history is replaced by a typed summary (compaction) | a summarize call, and the detail the summary didn't keep |
| on request | `/compact [focus]` runs the same fold at any fullness ([tui.md](../tui/#folding-on-purpose)) | the same summarize call |

Clearing happens at most once per prompt and never touches the last `keep_results` turns, the turn in flight, or a `skill` result — those are the history the model is still working from. Set `keep_results = 0` to turn the rung off entirely and go straight from spilling to folding.

```toml
[context]
keep_results = 8   # a workflow that re-reads old tool output; costs context
```

Both the clear and the fold rewrite the start of the prompt, so each one costs exactly one prompt-cache miss — which is why clearing is batched into a single pass rather than one per result.

`bash` and `grep` spill at **6,000** tokens rather than the session-wide `evict_tokens`: their output is a haystack the model wanted one needle out of, unlike a `read`, which is a file it asked for in full. `evict_tokens_per_tool` merges over those two defaults — naming `bash` leaves `grep` alone — and a spilled result keeps its first 1,536 and last 512 characters, so a build log's verdict and a stack trace's cause survive alongside the command that produced them.

```toml
[context]
evict_tokens_per_tool = { bash = 12000 }   # you page through long build logs
```

### Reasoning effort (`[provider] effort`)

One neutral ladder — `low | medium | high | xhigh | max` — that each provider spells its own way. Anthropic gets `output_config.effort`; OpenAI-compatible endpoints get a top-level `reasoning_effort`. You set the rung once and hotl projects it.

Precedence, highest first: `/effort` mid-session → `HOTL_EFFORT` → `[provider] effort` → **`xhigh` (catalogued Anthropic models with effort support)** → the provider's own default.

```toml
[provider]
effort = "high"
```

**An unconfigured session on a catalogued Anthropic model with effort support runs at `xhigh`** — the agentic default, matching what coding harnesses ship for Opus-class models. Every other model — Haiku, the whole OpenAI-compatible family, gateway aliases — gets no depth field at all, so those requests are byte-for-byte what they were before this setting existed: no warm prompt cache invalidated on upgrade, and no unknown key sent to a local server that might reject it.

`/effort default` (or `unset`/`none`) clears your rung to the **provider's** default (`high` on Anthropic today) — which since the `xhigh` session default is *not* the same as never having set one. The console says so when you clear it.

A model that accepts fewer rungs clamps to its nearest one rather than erroring, and ties clamp **downward**, toward the cheaper rung: guessing upward spends your money on an inference hotl cannot justify. The OpenAI-compatible dialect accepts only `low | medium | high` on the wire, so `xhigh`/`max` clamp to `high` there. A model with no effort support at all (today: `claude-haiku-4-5`) simply gets no field. A model hotl does not recognize is never *refused* an effort — hotl allowlists no model names, so the field goes out and the provider's own answer is what you see.

`effort` and `thinking` stay two knobs. `HOTL_THINKING=0` turns extended thinking off; on an OpenAI-compatible endpoint that is spelled `reasoning_effort: "none"` and wins over any rung you set.

### The utility model (`[provider] utility_model`)

Some calls a session makes are not the conversation: the digest that compaction folds your history into, and the verdict `/goal` asks for after each turn. You pay for both and see neither, so they take their own model:

```toml
[provider]
utility_model = "claude-haiku-4-5"
```

Resolution is `utility_model` → `fast_model` → the session model, in that order, and one resolver serves both call sites — compaction and goal evaluation can never end up on different models. Neither call inherits the session's reasoning effort or extended thinking, for the same reason: housekeeping at `max` rates is a cost nobody opts into.

`/effort` in the console changes the rung mid-session and is recorded durably, so `hotl resume` keeps it. Sub-agents take their own rung from an `effort:` line in the agent def — see [agents.md](../agents/). Compaction never inherits the session's rung: folding your own history at `max` rates is a cost nobody opts into.

#### A schedule over phases

`effort` also takes a table, so the depth follows the kind of work rather than sitting at one rung all session:

```toml
[provider]
effort = { plan = "xhigh", implement = "high", verify = "xhigh" }
```

The phase is derived once, **at turn start**, so every sample inside one turn is billed at one depth:

- **`plan`** — plan mode is on.
- **`verify`** — the previous turn's last tool batch ran a test runner and edited nothing. The built-in table is `cargo test`, `cargo nextest`, `cargo check`, `cargo clippy`, `pytest`, `npm|pnpm|yarn test`, `go test`, `make test`, `just test`; add your own with `[behavior] verify_commands = ["tox", "bazel test"]`. A batch that edited a file is implementation however it ends.
- **`implement`** — everything else.

A phase you leave out inherits the session's effort, and so does a rung that names no level (it warns at startup rather than failing the file). The schedule is configuration, not a decision: it writes no durable entry, `hotl resume` re-derives it, and `HOTL_EFFORT` stays a scalar. The moment you run `/effort <rung>` the session is **pinned** and the schedule stops — a rung you set by hand outranks a rung a table chose. A bare `/effort` names the schedule while it still governs.

### Switching models (`/model`, `[provider] fallback_models`)

`/model <provider/model>` (or `session/set_config_option` with `configId: "model"` under `hotl acp`) changes the session model for every turn from the next one on. The switch waits for the end of the turn (a fold or a clear in the middle of a long turn is not the end, so the rest of that turn stays on the model it started on), is written to the log, and every assistant item records the model that produced it, so `hotl resume` runs the last model you switched to and `hotl export` can tell which model wrote what. The prefix cache is cold after a switch — the next turn re-writes the whole context — and the console notice says so with the token count.

A switch across dialects (`anthropic/…` ↔ `openai/…` or `openai-responses/…`) swaps the provider under the session. History is never stripped: the other dialect's signed thinking stays in the log and is dropped only at the wire, so switching back restores it. The configured `fast_model`, `utility_model` and `fallback_models` belong to the startup provider; after a cross-dialect switch housekeeping (compaction digests, `/goal` verdicts) runs on the session model instead, and the fallback chain is empty until you switch back. Reasoning effort and permission mode are untouched. Sub-agents keep the model they were started on.

A model whose window cannot hold the current context is refused outright rather than failing on the next request — run `/compact` and try again. A switch that waited for the turn to end is checked again then: if the turn grew the context past the new model's window, the switch is not made and the notice reads `model not switched:` followed by the reason.

`fallback_models` is the availability chain: when the session model is unreachable (a 529, a timeout — never an auth or billing error) the turn is retried on the next model in the list, and the item it produces is stamped with the fallback. Chains are short by design (see [RELIABILITY.md](https://github.com/nrakochy/hotl/blob/master/docs/RELIABILITY.md)): the first two entries are kept and a longer list warns. Entries are bare names on the session's provider; an entry with another provider's prefix is dropped with a warning, a same-provider prefix is stripped, and the session model or a duplicate is ignored. Under a catalogued session model, an uncatalogued fallback or one with a narrower window warns — compaction is sized to the session model. None of this refuses to start; it is configuration only, with no environment variable.

### Session budgets (`[behavior] max_tool_calls`, `max_cost_usd`)

Two caps that bound a whole **session**, not a turn — a fresh prompt does not refill them:

```toml
[behavior]
max_tool_calls = 500
max_cost_usd = 5.0
```

`max_tool_calls` is checked once per tool batch, before any call in it runs. A single wide batch may therefore cross the cap by its own width: this is a runaway backstop, the same posture `max_turns` takes, not an accounting ledger.

`max_cost_usd` is checked **before** each sample goes out, priced at the worst case that sample could bill — the whole prompt at input rates plus a full `max_tokens` of output. The cap needs a price. hotl's catalog prices the Claude models; for any other model (the OpenAI-compatible family, a local server, a gateway alias) give the price yourself, in US dollars per million tokens:

```toml
[[provider.prices]]
model = "gpt-5.6-sol"      # the model name as hotl sends it
input = 1.25
output = 10.0
cache_read = 0.125         # optional; absent = the input price
cache_write = 1.25         # optional; absent = the input price
```

Your entry wins over the catalog's. An entry matches the model name exactly, or with one leading `anthropic/`, `openai/`, `oai/` or `openai-responses/` added or taken away; any other leading part, such as `openrouter/`, must match as written. A missing cache price is charged at the input price, so the cap stops a little early rather than late. A price that is negative or not a number stops hotl before it starts.

With `max_cost_usd` set, hotl will not start when it has no price for the session model or for any `fallback_models` entry, because the cap could not stop anything:

```
hotl: [behavior] max_cost_usd is set, but hotl has no price for `<model>`, so the cap could not stop anything. Add a [[provider.prices]] entry for it, or remove max_cost_usd ([behavior] max_tool_calls still caps a session).
```

If a session later uses a model with no price — `/model` switches to one, or a sub-agent runs on one — hotl says so once per model and goes on: ``hotl has no price for `<model>`; what it spends is not counted towards max_cost_usd``. `max_tool_calls` needs no price and still caps those sessions.

A model call that never finishes is still billed. A call you cancel, a call hotl sends again after it broke off, and a call hotl sent ahead and then threw away are counted toward `max_cost_usd` and the session totals from what the provider reported before the call stopped. Anthropic reports the size of the prompt as soon as a call starts, so on Anthropic models the prompt of such a call is counted, but the reply it was writing is not. The OpenAI dialects report nothing until a call finishes, so on them a call that never finished is not counted.

A cap that cannot be read stops hotl before it starts instead of running without it. `HOTL_MAX_COST_USD=$5`, `5,00`, `nan`, `inf` or `-1` (or the same in `max_cost_usd`) is refused with the reason; so is a `HOTL_MAX_TOOL_CALLS` or `HOTL_MAX_TURNS` that is not a whole number. Spaces around a value make it unreadable too. `0` still means no cap. Compaction digests and `/goal` evaluations are billed but do not yet move this meter.

Crossing 50%, 80% or 100% of the spend budget raises one notice each — a transcript line and the console's strip meter. Either cap ending a turn produces a typed outcome (`budget` on the JSON stream) whose message names the knob to raise.

**Cache keep-alive.** A session on the 5-minute prompt cache (`-p`, sub-agents,
workflow steps) whose tool call is about to outlive it — a long test run, a
sub-agent, a background job — sends one tiny cache-read request before the
entry expires, so the next sample reads the history at the cache-read price
instead of rewriting it. It fires only while a tool is running, only when the
model's catalogued prices say the saving is at least $0.05 (about 10k cached
tokens on Opus-class models), never on the 1-hour cache the console uses,
and never on a model hotl cannot price. Each ping's tokens count toward
`max_cost_usd` and the session totals; `/cost` shows `cache kept warm N× ($)`,
`-p` prints `· cache kept warm (…)`, and `--json` emits a `cache_warm` frame.
An endpoint that rejects the one-token request is tried once and left alone.
`[provider] cache_warming = false` or `HOTL_CACHE_WARMING=0` turns it off.

### Ask expiry (`[behavior] ask_expiry_secs`)

A permission ask raised while no client is attached (`hotl bg`, `hotl serve`) is **parked**: its reply channel is held and the ask is re-issued the moment you attach. Without a deadline, a session nobody returns to holds that turn open forever. After `ask_expiry_secs` — one hour by default — a parked ask is **denied**, the denial is recorded in the session log like any other, and the turn carries on. A parked question (`ask_user`, a workflow's `human_input` step) is left unanswered after the same time, as in a headless run. `0` restores the old wait-forever behavior. Headless (`dontask`) sessions are unaffected: they already deny immediately.

### Denial spirals

Three denied calls in a row, or twenty in one turn, end the turn with a `denial_spiral` outcome. A denial is a human (or a rule) saying no; asking again is spending samples on an answer that is not going to change. The message names both counts, the last call that was denied and the permission mode: `hotl: stopped — <N> calls denied in a row (<T> this turn, exit 5). Last denied: <call>. Permission mode is <mode>: add an [[allow]] rule for that call, or change [permissions] mode.` This is separate from the per-tool failure budget: a denial is a decision, never a malfunction, and it has never drawn that budget down.

### Concurrency (`[concurrency]`)

The shared budget that bounds concurrent external work, one process-wide instance shared by the parent session and every sub-agent it spawns:

- `requests` caps how many `web_fetch`/`web_search` HTTP calls run at once (a batch of 20 URLs never opens more than `requests` sockets simultaneously; default 4).
- `agents` caps how many `spawn` children run their expensive step (the LLM call) at once — a model that issues 30 `spawn` calls in one batch still only runs `agents` at a time; the rest queue rather than stampeding the provider (default 4). Two *mutating* children that share your working directory are serialized on top of that cap; children with `isolation = "worktree"` are not. See [agents.md](../agents/).
- `subprocs` is reserved config surface for upcoming subprocess-batching work; setting it has no effect yet.
- `blocking_threads` caps the pool of helper threads that do slow work beside the console (default 16): file tools, git, hashing and images all run there. tokio's own unconfigured default is 512.
- `worker_threads` is how many worker threads run the engine (sessions, turns, sub-agents, background jobs), while the console keeps the main thread to itself, so slow work in the engine cannot freeze the screen. Unset, it is `3`. `0` runs everything on one thread, the way hotl ran before; use it if hotl hangs, skips a reply or shows a garbled screen (see [troubleshooting](../troubleshooting/#when-hotl-seems-stuck)). It is read once, when hotl starts. `hotl doctor` and `hotl config show` both say what is in force and where it came from, and both name a `HOTL_CONCURRENCY_WORKER_THREADS` value they ignored because it is not a whole number (the doctor row is then a warning).

### Workflows (`[workflows]`)

The `workflow` tool's own caps, separate from `[concurrency] agents` (which paces interactive `spawn`):

- `concurrency` is the process-wide gate: how many workflow agents run at once across every run in the process (default 8). A plan's own `concurrency` can lower its run below this, never raise it.
- `max_agents` is the most agent starts one run may make (default 1000). A plan's `max_agents` can lower it. Reaching it is a run error — hotl never truncates a run quietly.

Both are floors of one. Mutating agents that are not worktree-isolated still serialise on the shared-tree lock regardless of width. See [workflows.md](../workflows/).

### Memory (`[memory]`)

Two files load into every session's starting context, each under its own
16 KiB cap and the same untrusted envelope as a repo's `AGENTS.md`:

| File | Who writes it |
|---|---|
| `~/.config/hotl/memory/MEMORY.md` | You, by hand. Per user. |
| `<xdg-data>/hotl/memory/<project-id>/MEMORY.md` | `/remember`, after your yes. Per project — the same id the plan artifact uses, so two worktrees of one repo share it. A memory file kept under the id an older hotl gave the project is moved to the new id the first time a session starts there, unless the new id already has one. Hand-editable. |

```toml
[memory]
mode = "read-only"   # read-only (default) | read-write | off
```

`read-only` loads both files and writes nothing: `/remember <note>` says so,
and the model has no `remember` tool. `read-write` turns the write path on:
`/remember <note>` (or `_hotl/session/remember` under `hotl acp`) asks you with the
same y/n a tool ask uses, then appends `- YYYY-MM-DD: <note>` under `## Notes`
and records a `memory_appended` entry in the session log. The model may
*propose* a note through the `remember` tool; its permission gate is that
same confirm, so under `bypass` the tool is refused with the ⚑ notice rather
than auto-allowed, and no tool — not `write`, not `edit`, not `bash` — can
reach the file any other way (it lives in hotl's own data dir, Tier A). `off`
loads neither file. The dial is read at session start; a change takes effect
next session.

A note is one line of up to 2,000 characters — newlines become spaces so a
note cannot forge a heading. The new line is not shown to the model until the
next session. When the file plus the new line would pass the cap, the write
is refused and the notice names the file and its size: prune it by hand or
move old lines to another file. Nothing rolls, nothing is clipped. Two
sessions that remember at the same moment take turns, so both notes land; if
another session holds the file for more than two seconds, the write is refused
with `another hotl session is writing the memory file; try again in a moment`.
hotl keeps an empty `MEMORY.md.lock` beside the file for this. Bare
`/remember` prints the last entries, the file path, its size against the cap
and the dial; `hotl doctor` reports the same.

### Plan artifact (`[plan]`)

The `todo_write` checklist is a durable per-project plan. Every write renders `<xdg-data>/hotl/plans/<project-id>/current.json` (machine) and `current.md` (human), temp-then-rename, alongside the decisions the model recorded. The files are written beside the session, so the model never waits for the disk, and when several writes come close together only the newest is written. The project id is the `origin` remote's URL when there is one, else the canonical working directory — so two worktrees of the same repo share one plan, and two unrelated checkouts do not. The URL is read as `host/path` first: the `https://` or `ssh://` part, any user name, any port, a trailing `/` and a trailing `.git` are dropped and the host is lower-cased, so `git@github.com:o/r.git` and `https://github.com/o/r` are one project. A remote that is a plain folder path is used as it is. Older hotl versions used the whole URL, so the name changes once for a repository with a remote; the plan and the project `MEMORY.md` kept under the old name are moved to the new one the first time a session or `hotl doctor` runs there.

A fresh session in a project whose plan still has open steps gets one reminder naming the file. A resumed session does not: it already carries the list.

- `repo_dir` mirrors `current.md` into your repo as `hotl-plan.md` (relative paths resolve against the workspace). Absent by default — the plan lives in the data dir, and committing it is your choice. Only the markdown is mirrored; the JSON is harness state.

```toml
[plan]
repo_dir = "docs/exec-plans/active"
```

### Retention (`[retention]`)

Bounds the growth of the session/blob stores. `hotl gc` prunes on demand. With a `[retention]` policy set, a prune also runs quietly in the background when a session opens — in the console, `hotl acp`, `hotl serve`, `hotl bg` and `-p` alike — at most once a day. A prune that could not delete a session is tried again at the next start. The startup prune never asks and, like `hotl gc`, never deletes a session that is open in another hotl process. See [`hotl gc`](#hotl-gc).

With or without a policy, every hotl process that opens a session also tidies what stopped background sessions left in `~/.local/share/hotl/run/`: the socket, token and status files of a session that is no longer running, once they have not changed for a minute, and its `<id>.log` once the log has not changed for 7 days. Nothing that belongs to a running session is removed, and the minute keeps the files of a session that is still starting. When the last prune ran is kept in `~/.local/share/hotl/housekeeping.json` (see [sessions.md](../sessions/)).

### Debug log (`[debug]`)

`log = true` writes a debug log for every run, the same as `HOTL_LOG=1`; the variable wins when both are set. Off by default. What the log holds, and what it never holds, is in [the debug log](../troubleshooting/#the-debug-log).

```toml
[debug]
log = true
```

### History (`[history]`)

The console's prompt history — recalled with `↑`/`↓` and searched with `Ctrl-R` ([tui.md](../tui/)) — persisted as JSONL at `<xdg-data>/hotl/history.jsonl` (or a `path` you set, `~` expanded). Both caps bound the file: it is trimmed to satisfy `max_entries` **and** `max_bytes` (the smaller wins), oldest first, at startup — so the on-disk file is self-bounding, not just the in-session ring. Only prompts that start a turn are written (not steers or slash-commands); consecutive duplicates are collapsed. `enabled = false` keeps recall working within the running session but reads and writes nothing on disk. The history file and the directory hotl creates for it are private to you; compaction keeps it that way.

## Admin preapproved rules

`/etc/hotl/preapproved.toml` lets a machine admin pre-approve or refuse tool
use for every hotl user. Same syntax as your `[[allow]]` rules, plus a lock:

    lock_user_allows = false   # true: your own [[allow]] rules are ignored

    [[allow]]
    tool = "bash"
    prefix = "git "

    [[deny]]
    tool = "bash"
    prefix = "curl "

hotl trusts the file only when it is owned by root and not group/world-
writable (`sudo chown root /etc/hotl/preapproved.toml && sudo chmod 644
/etc/hotl/preapproved.toml`). A file that is there but not trusted, cannot be
read, or does not parse stops hotl before it starts, because its deny rules
would be missing; `hotl doctor` shows the same reason as a `FAIL` row. Grants
show in the transcript tagged `admin:`. Protected paths outrank admin grants;
admin denies outrank everything.

`HOTL_PREAPPROVED=<path>` names an admin file for a machine that has none. It
cannot replace one: when `/etc/hotl/preapproved.toml` exists, the variable is
ignored with a warning, and a build with `--features security-enforced`
always ignores it. A variable that names a missing file warns that no admin
rules are loaded.

## hotl config

`hotl config show` prints each setting a new session would use and where it came from. It works each value out with the same code a session uses when it starts, so the two cannot disagree.

```
config file: /home/you/.config/hotl/config.toml (loaded)
provider.model          = anthropic/claude-opus-4-8   (default)
permissions.mode        = ask                         (env HOTL_PERMISSIONS)
behavior.max_turns      = 100                         (default)
…
not shown: flags on a run (--plan, --sandbox) and a resumed session's own mode, model and effort
```

The first line names the file and says `loaded`, `none` (there is no file, so hotl uses its defaults) or `NOT loaded: <reason>`. Each row after it ends with where the value came from:

- `default`: nothing set it, so hotl's own value is in force.
- `config.toml`: your config file set it.
- `env <NAME>`: an environment variable set it. An environment variable beats `config.toml`.
- `build`: a security-enforced build overrode it (for example, `permissions.mode = bypass` becomes `ask`).

The rows, in order: `provider.model`, `provider.base_url`, `provider.auth`, `provider key`, `provider.effort`, `provider.max_tokens`, `provider.fast_model`, `permissions.mode`, `permissions.plan`, `sandbox`, `network.egress`, `sandbox.pass_env`, `diagnostics.run_unsandboxed`, `formatters.run_unsandboxed`, `behavior.max_turns`, `behavior.max_tool_calls`, `behavior.max_cost_usd`, `context.evict_tokens`, `memory.mode`, `agents.max_depth`, `agents.max_children`, `retention.max_age_days`, `retention.max_sessions`, `debug.log`, `concurrency.worker_threads`, then how many `allow rules`, `deny rules`, `MCP servers` and `hooks` are configured. An `admin rules` row names the [admin rules file](#admin-preapproved-rules) when one exists.

- `provider key` says only `set`, `set (api_key_helper)`, `not set` or `not needed (subscription)`. It never prints the key.
- `sandbox` combines the setting with what this machine can do: `on, enforced (<how>)`, `on, but not available here: <reason>`, `off`, or `container-sandbox`.
- `sandbox.pass_env` lists the variable names `[sandbox] pass_env` lets through to shell commands, or `none`. `diagnostics.run_unsandboxed` and `formatters.run_unsandboxed` say `on` when post-edit checks or formatters run even where the sandbox cannot hold them back.
- A value hotl would refuse or ignore when a session starts shows as `not valid`, or as the value hotl falls back to, and a `problem:` line after the table says why.

The last line lists what the table cannot know: flags given to one run, such as `--plan` and `--sandbox`, and the mode, model and effort a resumed session keeps from before.

`hotl config show --json` prints the same table as one JSON object: `{"schema_version":1,"config_file":"…","loaded":true,"settings":[{"key":"…","value":"…","source":"…"}],"problems":[]}`. `loaded` is `false` when there is no file or it did not load; in the second case an `error` field holds the reason.

`hotl config show` exits 0, or 1 when `config.toml` exists but did not load (then no rows are printed, since a session would not start). `hotl config path` prints the path of `config.toml`, whether or not the file exists. `hotl config` with nothing after it prints the usage and exits 2.

## hotl gc

`hotl gc [--dry-run|-n] [--yes|-y] [--days N] [--keep N]` prunes whole sessions (log + evicted-result blobs, plus any legacy `shadow/<ulid>.git` left by releases before 0.26) older than `max_age_days` or beyond `max_sessions`, and sweeps dead backgrounded-session sockets. Flags override `[retention]`. With no policy and no flags nothing is pruned, and it tells you so with the store's size: `no retention policy set — nothing pruned. The store holds 42 session(s), 18.3 MB.` `--dry-run` (or `-n`) lists what would go without deleting. `--days` and `--keep` take a whole number; anything else is a usage error.

When you type `--days` or `--keep` at a terminal, `hotl gc` first lists the sessions it would delete and asks `delete 37 session(s) (1.2 GB)? [y/N] `. Anything but `y` or `yes` prints `nothing was deleted.` and stops. `--yes` (or `-y`) skips the question. A policy from `config.toml`, a run with no terminal (a script or cron line) and `--dry-run` never ask.

A session that is open in another hotl process is never deleted, and neither is any session it was resumed from. Each running session holds a lock on its log; when `hotl gc` cannot take that lock, or cannot tell, it keeps the session and says `kept 2 session(s) that are open in another hotl process.` A session is deleted log last: its blobs, its background-job folder and any legacy shadow repo go first, and if one of them cannot be deleted the log stays, so the next run tries again. Such a session is listed as `could not fully delete 1 session(s): <id>: <first error>` and is not counted as pruned.

`hotl gc` also removes folders left behind with no session: `.blobs` and `.jobs` folders in `sessions/` with no log beside them, and `hotl-ephemeral-*` folders in the temp folder (from `--ephemeral` runs) whose session is no longer running and whose log has not changed in the last ten seconds. This runs with or without a retention policy; the startup prune does not do it.

Run inside a git repository, `hotl gc` also sweeps the session worktrees under `.git/hotl-worktrees/` (`hotl -w`, see [sessions.md](../sessions/#worktrees)), with or without a retention policy. Each one lands in one of three bins:

| Bin | Rule | What happens |
|---|---|---|
| live | the lock names a pid that is running | kept: `kept fix-auth: live (session 01JC…)`, or `live (a sub-agent of session 01JC…)` for a running sub-agent's worktree |
| clean, session gone | not live, the session's log is gone, nothing uncommitted, and the branch is merged or empty | removed without an ask, branch deleted (`branch -d`) |
| everything else | no lock (`no owner recorded`), a lock hotl did not write (`locked by something other than hotl (<reason>)`), the session log still exists, a sub-agent's worktree whose process is gone, a worktree kept after a merge conflict, uncommitted changes, or commits not on your branch | asks `fix-auth (fix-auth): 3 commits not on master, dirty — remove? [y/N]` (default no); `--dry-run` or no terminal lists it and deletes nothing |

The no-ask bin needs a session's log to be gone, which is `[retention]`'s doing — without a policy, every worktree goes through the ask. An unmerged branch is never deleted. The startup prune never sweeps worktrees.

## hotl mcp

Inspects the servers declared in `[[mcp]]` and the grants recorded in `trust.toml`.

| Command | Effect |
|---|---|
| `hotl mcp [list]` | Every configured server, its command line, and what the trust gate will do with it. Also warns about a corrupt `trust.toml` and about grants whose server has left the config. |
| `hotl mcp show <name>` | The exact fingerprint text the in-session approval screen shows, plus the recorded key. Reads the binary; never starts it. |
| `hotl mcp add <name> <command> [args...]` | Prints a `[[mcp]]` block to paste into `config.toml`. **Writes nothing.** |
| `hotl mcp add <name> --url <url> [--bearer-env VAR] [--header NAME=VALUE]…` | The same block for a remote server; the token is named by its environment variable, never pasted. |
| `hotl mcp untrust <name>\|--all` | Drops the grant, so the server is screened again on next use. |
| `hotl mcp test <name>` | Starts the server, does the MCP handshake, lists its tools. Screens first if it is not already trusted, and records nothing either way. |

Four trust states appear in `list`:

- **trusted** — a grant is on file and the program still matches it; no screen.
- **screens on first use** — no grant, or the program changed since the grant.
- **unreadable binary — will ask every time** — the binary could not be hashed, so no integrity check applies. Grants are never recorded or honoured for it.
- **session-only (workspace script — never persisted)** — a file-resolving argument lives inside the agent-writable workspace, so trust is deliberately not persisted across sessions.

### Why it cannot grant trust

`hotl mcp` is read-mostly on purpose, and the two limits are the design rather than an omission:

**It never writes `config.toml`.** `add` prints a block for you to paste. A CLI that edited config would be a path `bash -c 'hotl mcp add …'` could take, and the permission layer does not cover that — its bash analysis reads redirects, `tee`, and `dd`, not a program that writes config as a side effect. Only the kernel sandbox stops it, and incidentally rather than by design.

**There is no verb that grants trust.** Trust is recorded only by a human answering the in-session fingerprint screen. A CLI grant would be the "always allow" that hotl deliberately omits everywhere else. `untrust` is the one mutation this command makes, because revocation only ever *reduces* privilege.

If you need non-interactive provisioning, register servers with a pasted `[[mcp]]` block and let each machine screen them once. See [permissions-and-sandbox](../permissions-and-sandbox/).

## Headless (`-p` / `--json`)

`hotl -p "PROMPT"` runs one turn and exits. Nobody is present to answer, so any call that would ask is denied. In the default bypass mode nothing asks, so a headless run can do whatever the sandbox allows. In ask mode it can do only what an `[[allow]]` rule covers. Configure `[[allow]]` rules in config.toml for anything a headless run must do. Memory is read-only in `-p` whatever `[memory] mode` says: there is nobody to confirm a write, so the `remember` tool is not offered.

`hotl -p -` reads the prompt from stdin instead (`git log | hotl -p -`); a bare
`-p` with something piped in does the same. A terminal with no prompt is still
a usage error rather than a silent wait.

A prompt that starts with `-` goes after `--`: `hotl -p -- "- [ ] finish the
list"`. Without the `--`, hotl reads it as a flag; when that flag has a space
in it, the error says so: `hotl: "- [ ] finish the list" was read as a flag. A
prompt that starts with - goes after --: hotl -p -- "…"`, exit `2`. `--resume`
with no session after it says `hotl: --resume needs a session when used with
-p: an id, a name, or @last (hotl sessions lists them)`.

The answer goes to stdout and ends with a newline: when the model's last words
do not end in one, hotl adds it. Everything else (tool lines, notes, the token
line) goes to stderr.

When stderr is a terminal and `--json` is off, a run that has printed nothing
for 10 seconds says so on stderr, and again every 10 seconds until something
else prints: `  … thinking (20s)` while the model works, `  … still running:
<tool summary> (40s)` while a tool runs, and `  … folding history (10s)` while
earlier history is summarized. The number is the time since the last thing
printed. stdout is not touched, and when stderr goes to a file or a pipe these
lines never appear.

When an ask is denied because nobody is present, the first one in a run also
prints `hotl: nobody is here to approve — add an [[allow]] rule for this call
in config.toml, or set HOTL_PERMISSIONS=bypass for this run` on stderr. On a
host with no kernel sandbox, a denied shell command tells the model not to
retry it and to use the file tools; `--json` runs send the model that same
text.

Stopping a run:

- The first `Ctrl-C` interrupts the turn; the run ends when the turn does,
  with exit `130`. A second `Ctrl-C` exits at once: `SessionEnd` hooks get
  200 ms instead of their usual time.
- `SIGTERM` (as `kill <pid>` sends) or `SIGHUP` prints `hotl: terminated —
  stopping the turn`, interrupts the turn, waits up to 2 s for it to end,
  runs the `SessionEnd` hooks and exits `143`. A run started with `SIGHUP`
  ignored, as `nohup hotl -p …` starts it, keeps ignoring it and carries on
  when the terminal closes. Windows has no such signal.
- When stdout closes early (`hotl -p … | head -1`), hotl stops the turn,
  prints nothing more, runs the `SessionEnd` hooks and exits `141`.

**`--resume <id|name|@last>`** continues a session from a script the way `-r`
does from the console (`hotl resume <s> -p "…"` is the same thing): the
chain's name, mode, plan, effort, model, todos and goal carry over, an explicit `-n`
or `--goal` replaces the inherited one, and each run adds one log to the
chain. A session switched with `/model` runs that model again; when this
machine cannot reach it, stderr says `this session last ran <model>, which
this machine cannot serve (<reason>); running the configured model instead`.
A session saved while plan was still a mode keeps plan on. List numbers are
console-only.

With `-w <name>` a headless run files its plan and its memory note under the
worktree's project, as the console does, and `--plan -w <name>` checks the
worktree, not the main checkout, for changed files. See [Unattended
loops](../sessions/#unattended-loops-cron) for the cron shape.

**`--plan`** promises the run changes no files, and checks it. Before the
prompt is sent, hotl notes every path `git status` lists, with its status
letters, size and modified time. When the run ends, a path counts as changed
if it is new to that list or any of the three differ, and also if it was on
the list before and is gone from it after: the run deleted an untracked file,
or put back an edited file and so threw away its edits. A file that was
already edited or untracked before the run does not count unless the run
changed it again, and the `hotl-plan.md` copy that `[plan] repo_dir` asks for never
counts. Changed files print `hotl: plan mode changed files: a, b` on stderr
and the run exits `3`. Each `git` call of the check stops after 60 seconds;
one that does not finish in time means the check could not run, which inside
a git repository also exits `3`. A run that started inside a git repository
never ends as clean when the check could not be made, at the start or at the
end, even if `.git` is gone by then. Outside a git repository there is nothing to compare,
so stderr says `hotl: not a git repository — cannot verify that plan mode
changed no files` and the exit code is unchanged.

**`--ephemeral`** runs the prompt and keeps no session: the log lives in a temp
dir for the run and is removed at exit (a temp dir left behind by a crash goes
at the next `hotl gc`), and sub-agents of that run vanish with
it. `recall`, eviction and replay work as usual while it runs. `hotl gc` and
the secrets audit still run against the real store — they are about the store,
not this run. Not available with `--json-schema`.

**`--json-schema <file>`** makes the answer a single JSON object valid against
the schema in `file`: the contract rides in as a tagged context item, the
answer is checked here against your schema as written, and a mismatch is fed
back for up to two retries. On a retry the turn also asks Anthropic for the
schema directly (`output_config.format`), so the corrected answer is
grammar-constrained — on models that support structured outputs, with a copy
of the schema that has `additionalProperties: false` on every object and the
numeric/string constraints stripped (the check here still enforces them). The
first attempt is byte-for-byte what it was, a schema with `$ref` keeps the
plain retry, and an endpoint that rejects the field is tried once and left
alone. Only a 400 that names `output_config` or `json_schema` counts as that
rejection; any other 400, such as `invalid base64 format`, is shown as it is
and the field stays on. Other dialects keep the retry loop as it was. With
`--plan`, the run starts with the same plan-mode note a `-p --plan` run gets.

`--json` emits one JSON object per line — a machine contract, not a log. Every
frame carries `"schema_version"` and a `"type"`. The types, in the order the
schema lists them:

<!-- gen:json-frame-types:begin -->
| `type` | What it says |
|---|---|
| `text_delta` | Streamed answer text. |
| `thinking_delta` | Streamed reasoning text. |
| `tool_start` | A tool call started; `id` is the provider's `tool_use` id. |
| `tool_done` | A tool call finished; `lines`/`bytes` count the result the model got. |
| `goal_evaluating` | The goal evaluator is judging the turn just finished. |
| `tool_queued` | A call waits for a concurrency permit behind `ahead` others. |
| `compacting` | A fold of `items` history items is starting. |
| `tool_progress` | Liveness of a running tool: the tail of its output so far. |
| `tool_input_progress` | The model is writing tool-call input: `calls` calls, `bytes` so far. |
| `tool_denied` | A call was denied before it ran. |
| `tool_auto_allowed` | A call ran without an ask because an allow rule matched. |
| `tool_flagged` | A protected-class call ran or was refused under bypass, with a notice. |
| `child_tool` | A sub-agent's tool activity; `ok` only on the done phase. |
| `child_text` | A sub-agent's own words. |
| `delegation` | One turn's delegation summary. |
| `cache_warm` | A cache keep-alive ping was billed. |
| `retrying` | A request is being retried after `delay_ms`. |
| `fallback_model` | The turn moved to a fallback model. |
| `prompt_queued` | A prompt was queued behind the running turn. |
| `unpriced_model` | The session started using `model`, which has no price, so what it spends is not counted towards `max_cost_usd`. Sent once per model. |
| `budget_notice` | Session spend crossed `pct` of `max_cost_usd`. |
| `compacted` | A fold finished. |
| `fold_skipped` | A requested fold had nothing to fold. |
| `model_changed` | The session's model changed; `context_tokens` is the cold-cache rebuild. |
| `model_switch_skipped` | A `/model` switch waiting for the turn to end was not made; the session keeps its model. |
| `notice` | Something the user should know that is not tied to a tool call or a turn's end. |
| `cleared` | The context ladder cleared `count` old tool results. |
| `todos_changed` | The todo list changed. |
| `plan_presented` | The model presented a plan. |
| `goal_changed` | The goal was set (or cleared: `null`). |
| `memory_changed` | A memory note was written. |
| `job_started` | A background job started. |
| `job_done` | A background job ended. |
| `session_titled` | The session got a generated title (omitted when none was usable). |
| `aside_result` | A `/btw` side question was answered. |
| `aside_failed` | A `/btw` side question failed. |
| `goal_verdict` | The goal evaluator's verdict; `usage` is the goal loop's spend. |
| `ledger_report` | The loop ledger's per-turn profile. |
| `turn_done` | The turn ended (`-p --json` only; ACP carries it as the prompt result). |
| `ask_denied` | Headless has no human: an ask was denied. |
| `question_no_human` | Headless has no human: a question went unanswered. |
<!-- gen:json-frame-types:end -->

`hotl schema json-stream` prints the full contract. The last frame is
`turn_done`, carrying token usage and a tagged outcome:

```json
{"type":"turn_done","outcome":{"kind":"done","text":"…"},"usage":{…},"schema_version":2}
```

`outcome.kind` is one of:

<!-- gen:outcome-kinds:begin -->
| `outcome.kind` | Other fields |
|---|---|
| `done` | `text` |
| `cancelled` | — |
| `turn_limit` | — |
| `refused` | — |
| `doom_loop` | `pattern` |
| `tool_failure_budget` | `tool` |
| `denial_spiral` | `consecutive`, `message`, `total` |
| `budget` | `budget`, `cap`, `message`, `used` |
| `error` | `message` |
<!-- gen:outcome-kinds:end -->

**Schema version 2 is a breaking change.** In v1 `outcome` was a Rust `Debug`
string (`"Done { text: \"…\" }"`), which no parser could read reliably.
Consumers pinned to v1 must update.

### Exit codes

The shell's twin of `turn_done.outcome.kind`: a script can tell "a cap I set
stopped it" from "the harness pulled a brake" from "it broke" without parsing
anything.

<!-- gen:exit-codes:begin -->
| Code | Meaning | `outcome.kind` |
|---|---|---|
| `0` | Done. | `done` |
| `1` | Failed or refused. | `refused`, `error` |
| `2` | Usage. | — |
| `3` | Plan mode changed files. | — |
| `4` | Stopped by a cap. | `turn_limit`, `budget` |
| `5` | Stopped by a safety brake. | `doom_loop`, `tool_failure_budget`, `denial_spiral` |
| `130` | Interrupted. | `cancelled` |
| `141` | Output closed. | — |
| `143` | Terminated. | — |
<!-- gen:exit-codes:end -->

`4` is a cap you set: `max_turns`, `max_tool_calls` or `max_cost_usd`. `5` is a
brake hotl pulled: a doom loop, the tool-failure budget or a denial spiral.
`130` is `Ctrl-C` or a cancel. A `--goal` run exits by its last verdict: `0` when it was `met` (or there was
no goal), `1` when it was `impossible` or `errored`, `5` when it was `stalled`.
`1` also means a `doctor` row read FAIL. `2` is also a reserved subcommand
(`fleet`) or the console with no terminal. `3` counts only files the `--plan`
run changed, not files that were already changed before it started; inside a
git repository it also means hotl could not check, and the reason is on stderr. `141`
means stdout closed before the run ended (`… | head -1`), and the turn was
stopped. `143` is `SIGTERM` or `SIGHUP`.

The stderr sentence for a cap or a brake names its exit code, so a cron log
explains its own status.

## Data at rest

| Path | Contents |
|---|---|
| `~/.local/share/hotl/sessions/<ulid>.jsonl` | Append-only session logs. Permanent by design. Secret-named env values are masked at write time; the log is otherwise sensitive — treat it as such. An `--ephemeral` run writes nothing here. |
| `~/.local/share/hotl/palette-asked` | An empty marker. Its presence means the first-run palette screen has already been shown; delete it only if you want to be asked again (and have no `[settings.theme]` table). |

**Engine defaults.** `HOTL_MAX_TURNS` (or `[behavior].max_turns`) changes the steps, and `HOTL_MAX_TOKENS` (or `[provider].max_tokens`) the output tokens.

<!-- gen:engine-defaults:begin -->
| Setting | Default |
|---|---|
| Model steps per prompt | 100 |
| Output tokens per reply | 64000 |
| Tool failures in a row before the turn stops | 5 |
| Adaptive thinking | on |
| Static prompt caching | on |
<!-- gen:engine-defaults:end -->

**See also:** [mcp.md](../mcp/) for connecting MCP tool servers, [hooks.md](../hooks/) for diagnostics and hooks, and [uninstall.md](../uninstall/) for removal.
