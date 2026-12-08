---
title: 'Quickstart — your first hotl session'
description: Install hotl, point it at a model, and complete one approved agent task. Every command is paired with the output you should see.
---

From nothing installed to a completed agent task. Every command is copy-runnable and paired with the output you should see; the why behind things lives in [permissions-and-sandbox.md](../permissions-and-sandbox/) and [configuration.md](../configuration/).

**Preconditions:**
- macOS, Linux, or Windows; a terminal; and `git`.
- On Windows, `git` is doubly worth having: [Git for
  Windows](https://gitforwindows.org/) ships the POSIX `sh.exe` that hotl's
  `bash` tool runs commands in, and hotl finds it automatically. Without one,
  `bash` drops out of the tool list and says so — the file tools keep working.
- A model to talk to — one of: a local [Ollama](https://ollama.com) server, or an API key for any OpenAI-compatible endpoint. You do **not** need an Anthropic key for this tutorial.

`mutates:` this installs the `hotl` binary, creates config files under `~/.config/hotl/` and a session log under `~/.local/share/hotl/`, and (in the last step) makes one approved edit in a git repo of your choosing. On Windows read those two paths as `%LOCALAPPDATA%\hotl\config\` and `%LOCALAPPDATA%\hotl\data\` throughout this page.

## 1. Install the binary

Prebuilt, no toolchain needed:

```
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/nrakochy/hotl/releases/latest/download/hotl-installer.sh | sh
```

On Windows, from PowerShell:

```powershell
irm https://github.com/nrakochy/hotl/releases/latest/download/hotl-installer.ps1 | iex
```

The PowerShell installer does not check the archive it downloads. To check it yourself, compare `Get-FileHash hotl-x86_64-pc-windows-msvc.tar.gz` with its line in the release's `sha256.sum`, or verify the build record as below.

Every release archive carries a GitHub build record that says which workflow run built it. Download an archive from the release and check it with `gh attestation verify <file> -R nrakochy/hotl`.

(Or, with a Rust toolchain ≥ 1.88: `cargo install hotl`. Building from a checkout — `cargo build --release -p hotl` — works too; then substitute your `target/release/hotl` path for `hotl` below.)

(Or with Nix, flakes enabled: `nix profile install github:nrakochy/hotl` installs it, or `nix run github:nrakochy/hotl` runs it without installing — then substitute `nix run github:nrakochy/hotl --` for `hotl` below. Nix builds from source, so the first build compiles the whole dependency tree; the prebuilt installer above is the fast path.)

Expected: the installer reports where it put `hotl` (usually `~/.cargo/bin`). Open a fresh shell if needed, then confirm:

```
hotl --version
```

## 2. Point it at a model

Pick the lines that match what you have, and run them in this shell:

```
# Local Ollama (nothing leaves your machine):
export HOTL_MODEL=openai/llama3.1
export HOTL_OPENAI_BASE_URL=http://localhost:11434/v1

# — or — a hosted OpenAI-compatible API:
export HOTL_MODEL=openai/gpt-5
export OPENAI_API_KEY=sk-your-key-here
```

The value of `HOTL_MODEL` is always `provider/model`. `openai/…` covers every OpenAI-compatible endpoint, local or hosted.

Then, **for this tutorial only**, turn on per-action prompts so you see every decision the agent wants to make:

```
export HOTL_PERMISSIONS=ask
```

(The out-of-the-box default is `bypass`: ordinary tool calls run without asking, under the sandbox floor. `ask` makes the gate visible, which is the point of a first session.)

## 3. Confirm the setup

```
hotl doctor
```

Expected — the provider line reads `ok`, and the sandbox line names a mechanism:

<!-- gen:doctor-rows:begin -->
```
hotl 0.36.0 — doctor
  ok    provider: gpt-5 selected (auth: static env key)
  ok    sandbox: containment · reads denied to shell commands
        ~/.config/hotl    built-in, not liftable
        ~/.local/share/hotl    built-in, not liftable
        ~/.ssh    hotl default (lift: [sandbox].readable)
        ~/.aws    hotl default (lift: [sandbox].readable)
        ~/.config/gcloud    hotl default (lift: [sandbox].readable)
        ~/.azure    hotl default (lift: [sandbox].readable)
        ~/.npmrc    hotl default (lift: [sandbox].readable)
        ~/.pypirc    hotl default (lift: [sandbox].readable)
        ~/.netrc    hotl default (lift: [sandbox].readable)
        ~/.dockercfg    hotl default (lift: [sandbox].readable)
  ok    sandbox: enforced (seatbelt)
  ok    shell: sh (found via path)
  ok    egress: open — unrestricted; the human gate is the exfiltration boundary
  ok    config: none at ~/.config/hotl/config.toml (defaults; run `hotl setup`)
  ok    permissions: ask (protected paths always ask)
  ok    allow rules: none (ask mode: every gated tool call asks)
  ok    sessions: ~/.local/share/hotl/sessions (writable)
  ok    mcp: no servers configured
  ok    skills: none discovered
  ok    memory: read-only · no user file (~/.config/hotl/memory/MEMORY.md) · no project file yet (~/.local/share/hotl/memory/1275394d22d8517f/MEMORY.md)
  ok    secrets audit: no current secret values found in stored logs
  ok    key helper: not configured (static env keys)
  ok    gateway: no custom base_url (direct provider)
  ok    runtime: console on the main thread, engine on 3 worker threads (from the default)
  ok    features: no experimental or deprecated switches set (50 registered; `hotl features` lists them)
  ok    colour: 16 colours (neither COLORTERM nor TERM says the terminal shows more than 16 colours)
```
<!-- gen:doctor-rows:end -->

If the provider line says `FAIL`, your `HOTL_MODEL`/key env vars aren't set — redo step 2 in this same shell. Do not continue past a `FAIL` provider line.

If you skip this and run `hotl` with no key, it does not open. It prints the model it tried and the lines to copy, then exits:

```
hotl: no API key for anthropic/claude-opus-4-8.

  Anthropic:  export ANTHROPIC_API_KEY=sk-ant-...
  OpenAI:     export HOTL_MODEL=openai/<model> OPENAI_API_KEY=sk-...
  Local:      export HOTL_MODEL=openai/<model> HOTL_PROVIDER_BASE_URL=http://localhost:11434/v1

Then run `hotl doctor`. A key helper command or a signed-in gateway also works: https://nrakochy.github.io/hotl/gateway/
```

## 4. Run one task

`cd` into any git repository — `git diff` is how you'll check the edit — and start the agent:

```
hotl
```

The first time, hotl asks you to pick a colour palette; press enter to keep the default. Then you see an input box at the bottom of the screen. With no config file yet, hotl also shows a notice that there is no config and `hotl setup` writes one, then `type a request, or / for commands`. Without the `HOTL_PERMISSIONS=ask` from step 2, a notice between those two says the mode is `bypass` and that `/mode ask` turns prompts on. Ask for something small and concrete — a typo fix, a comment, a rename:

```
fix the typo in README.md
```

The agent reads freely, then asks before it edits. A box like this appears:

```
┌ waiting on you ──────────────────────────────────────────────────────────┐
│ edit README.md                                                           │
│                                                                          │
│ - teh quick start                                                        │
│ + the quick start                                                        │
│                                                                          │
│ a allows: edits to README.md, until hotl exits                           │
│ y allow once · a allow for this session · n deny · type a reason after n │
└──────────────────────────────────────────────────────────────────────────┘
```

For the first half second, and while you are still typing, the last line reads `hold on · keys are ignored until you stop typing for a moment`, so a key you meant for something else does not answer. Then press `y`; it acts at once, with no `Enter`. `a` would also let later edits to the same file run without asking until hotl exits; `y` allows just this one. The agent applies the edit and reports what it changed. Confirm with `git diff`.

## You've now seen the whole loop

Type a request → the agent reads freely → it **asks before changing anything** (in `ask` mode) → you approve per step. Reversing an edit is your own VCS's job: `git diff` shows exactly what the agent touched, and `git checkout` puts it back. When you drop the `HOTL_PERMISSIONS=ask` from step 2, the default `bypass` mode silences the ordinary prompts but keeps everything else: the kernel sandbox floor on `bash`, a ⚑ notice on writes to execute-later paths (git hooks, shell rc, Makefiles, agent-instruction files) and a refusal, with the same notice, for writes into hotl's own folders and for writes outside the working folder (those run with the notice instead when the session is inside a container sandbox) (under `ask`, `dontask` and plan mode those paths always prompt), and the full transcript of every auto-allowed call.

**Next:**
- Staying in `ask` mode but tired of approving trusted commands every time? → allow-rules in [configuration.md](../configuration/#allow-rules-allow).
- Want to know exactly what the gate and sandbox protect (and what they don't)? → [permissions-and-sandbox.md](../permissions-and-sandbox/).
- Running it in a script instead of interactively? → headless mode in [configuration.md](../configuration/#headless--p----json).
- Want `: fix the tests` straight from your shell prompt? → [shell.md](../shell/).

**Not covered here:** connecting MCP tool servers and the post-edit hooks feature (see [configuration.md](../configuration/), stubs noted there).
