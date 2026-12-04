---
title: 'Troubleshooting — hotl the agent'
description: hotl error messages mapped to causes and fixes; run hotl doctor first.
---

Look up the message you saw. Text in `code` is what hotl prints; find yours by grepping this file for a distinctive phrase. Run `hotl doctor` first for setup problems — it diagnoses most of the table below in one shot.

## Startup / provider

| Message or symptom | Cause | Fix |
|---|---|---|
| `no API key for anthropic/<model>.` | Provider is anthropic (the default) but no key. The console prints this before it opens and exits 1. | Copy one of the three `export` lines the message shows: `ANTHROPIC_API_KEY`, or `HOTL_MODEL=openai/<model>` with `OPENAI_API_KEY`, or `HOTL_MODEL=openai/<model>` with `HOTL_PROVIDER_BASE_URL` for a local server. Then run `hotl doctor`. A key helper command (`[provider] api_key_helper`) or a [signed-in gateway](../gateway/) also works. |
| You have a Claude Pro/Max plan and no API key | A subscription covers Claude Code and claude.ai, not third-party tools. | Get a key from the [Claude Console](https://platform.claude.com/) (billed per token), or run a local model. Full answer: [can I use my Claude subscription?](../gateway/#can-i-use-my-claude-pro-or-max-subscription) |
| `no API key for openai/<model>.` (or `openai-responses/<model>`) | An OpenAI provider against the default hosted URL, no key. | Copy one of the two `export` lines the message shows: `OPENAI_API_KEY`, or `HOTL_PROVIDER_BASE_URL` pointing at a local server (e.g. `http://localhost:11434/v1`) to run keyless. |
| `unknown provider \`X\` in the model setting \`X/<model>\`` | The model set by `HOTL_MODEL` or `[provider] model` starts with a provider hotl does not know. | Use `anthropic/<model>`, `openai/<model>` or `openai-responses/<model>`. `openai` covers any OpenAI-compatible endpoint; `HOTL_PROVIDER_BASE_URL` points it at a local one. |
| `doctor` provider line shows `FAIL` | Same as the above three. | Fix the env vars in the shell you'll run `hotl` from, then re-run `hotl doctor`. |
| `the provider rejected the API key (HTTP 401): … — check ANTHROPIC_API_KEY or [provider] api_key_helper` | The key is wrong, expired or revoked. With an `api_key_helper`, hotl has already run the helper again once and the new key was refused too. | Fix the key the message names. `hotl doctor` checks that a key is found and that the helper runs; it sends a test request only when `[provider] base_url` points at a gateway, so an `ok` from it does not prove a key the provider accepts. Its test request also does not use `HOTL_CA_FILE`, so behind a proxy that re-signs HTTPS it can fail where hotl itself works. |
| `the provider refused this request (HTTP 403): … — the key may not have access to this model, or a proxy in front of the provider blocked it` | The key works but is not allowed this request: usually a model the account cannot use, or a company proxy or gateway that blocks the call. | Switch model with `/model`, or check the account's model access and the proxy's rules. |
| `no usable API key: …` | No key was found, or the `api_key_helper` failed; the rest of the line says which. | Set the key or fix the helper, then run `hotl doctor`. |
| `no usable API key: the key has a line break or another character that cannot go in an HTTP header — check …` | The key holds a character that cannot be sent, usually a line break inside it from a bad copy and paste or a helper that prints two lines. Spaces and line breaks at either end are removed before sending, so those are not the cause. hotl does not send the request at all. | Set the key again as one line, or make the helper print only the key. |
| `could not reach <host>: <cause> — check your network, VPN or proxy, or [provider] base_url` | hotl could not open a connection to the provider. The cause comes from the operating system, for example `Connection refused` or a name that does not resolve. While it retries, the notice reads `retrying … — could not reach <host>: <cause>`. The message names the host and port only, never the whole address, so a password or key in `base_url` is not shown. | Check the network, VPN or proxy, and that `[provider] base_url` names the right host and port. |
| `could not reach <host>: no connection within 10s — …` | The connection did not open within 10 seconds. Nothing answered at all, which often means a firewall or VPN drops the traffic. | Same as above. |
| `could not reach <host>: the server's certificate is not trusted (<cause>) — if a company proxy re-signs HTTPS, set HOTL_CA_FILE to its root certificate` | The connection opened, but the certificate the server sent is not signed by a root hotl trusts. Almost always a company proxy or VPN that re-signs HTTPS with its own root. The cause is the TLS library's reason, for example `invalid peer certificate: UnknownIssuer`. hotl does not retry this. | Export the proxy's root certificate as a PEM file and set `HOTL_CA_FILE` or `[network] ca_file` to it; see [company root certificates](../configuration/#company-root-certificates-network-ca_file). |
| `HOTL_CA_FILE or [network] ca_file: cannot read the root certificate file <path>: … Point it at a PEM file holding your company's root certificate, or unset it.` | hotl stopped at start-up because the root certificate file you named could not be read, or (`… holds no certificate; it needs one or more -----BEGIN CERTIFICATE----- blocks`) has no certificate in it. | Fix the path, or export the certificate again in PEM form. |
| `… — gave up after 5 tries; wait a minute and send again, or switch model with /model` | A rate limit, server error or connection failure lasted through all five tries (up to about 15 seconds of waiting in all). The start of the line is the last error. When that error already says what to check, as a network failure does, the line ends with `; gave up after 5 tries` instead. | Wait a minute and send again, or switch model with `/model`. |
| `WARNING — HOTL_OPENAI_BASE_URL is a non-loopback http:// URL and OPENAI_API_KEY is set` | Your key would cross the network unencrypted. | Use `https://`, an SSH tunnel, or a loopback address. The run proceeds, but the key is exposed. |

## Slow start

If hotl takes long to start, run it once with `HOTL_TIMING=1` set. When the run ends, hotl prints on stderr how many milliseconds after the program started each step finished:

```text
hotl: start-up timing (ms since process start)
  args  0.1  (+0.1)
  config  0.4  (+0.3)
  runtime  0.6  (+0.2)
  provider  1.2  (+0.6)
  ...
  first_byte  412.5  (+380.0)
  counts: config loads 1, subprocesses 5, fsyncs 4
```

The number in brackets is the time since the line above, so the biggest one is the slow step. `key_helper` is when your `api_key_helper` command finished: it runs while hotl reads your rules, skills, plugins and MCP settings, so a slow helper shows up after `registry`. `sandbox_probe` is the sandbox check, `registry` is reading skills, plugins and MCP settings, `project_id` and `seed_built` wait for the `git` reads in your folder, which start as soon as hotl knows the folder and are stopped after 1.5 seconds (a `git status` stopped that way reaches the model as `status could not be read`, never as clean), and `first_byte` is the first reply from the model. The last line counts how often `config.toml` was read, how many programs hotl started before the first request, and how many times it waited for the session log to reach the disk.

`hotl -p` prints the whole list. The console prints it after you quit and the screen is back, and covers start-up up to the session opening. With the variable unset, nothing is printed.

Two jobs that read your whole session store, the check for old logs holding secrets and the `[retention]` prune, run at most once a day and never hold up the session; see [start-up housekeeping](../sessions/#start-up-housekeeping). To see the secrets check's answer for every log at any time, run `hotl doctor`.

## The debug log

When hotl stops answering, or something went wrong and you want to know why afterwards, turn on the debug log and run hotl again. It is off unless you turn it on:

- `HOTL_LOG=1` writes a new file for each run, `<data dir>/logs/hotl-<date>-<time>-<pid>.jsonl` (the date and time are UTC; the data dir is `~/.local/share/hotl` on Linux and macOS).
- `HOTL_LOG=<path>` writes to that file, adding to it if it is already there. Two hotl runs can share one file.
- `[debug] log = true` in `config.toml` does what `HOTL_LOG=1` does. The variable wins: `HOTL_LOG=0` turns the log off for one run even when the config turns it on.

`hotl doctor` shows whether the log is on and where it goes: `debug log: off`, or `debug log: on → <path>`. The console, `hotl -p`, `hotl acp`, `hotl bg`, `hotl attach`, `hotl approve` and `hotl update` write the log; other subcommands do not.

Each line is one JSON object: `t` (milliseconds since 1970), `pid`, `kind`, `name`, and, when they apply, `ms` (how long it took), `ok`, `session` and `detail`. The kinds are `wait` (hotl waited on the network or another program), `retry`, `spawn` (hotl started a program), `hook`, `stall` (hotl itself was held up), `ignored_error` (an error hotl set aside and carried on) and `note`.

What it records:

- Each request to the model: a `wait` named `provider.request` with how long the attempt took, whether it got an answer, and the provider's host and port, the attempt number, what happened (`ok`, `retry`, `failed`, `auth failed` or `probe`) and the HTTP status. A retry adds a `retry` named `provider.retry` with how long hotl waits before trying again and why.
- Hooks: a `spawn` named `hook` with its process id, then a `hook` record named after the event (`pre_tool`, `stop` and so on) with how long it ran, `ok`, and a detail such as `hook 1, exit 2, timed out no`; the number counts the hooks for that event in `config.toml` order, from 0. When hotl stops waiting for all the hooks of an event, the record says `timed out yes`.
- Your key helper: a `spawn` named `key_helper` with its process id, and a `wait` named `key_helper` with how long it ran and its exit code. Its command and the key it prints are never written.
- Programs the model runs: a `spawn` named `bash` (or `bash.job` for a background command, `grep` for a search) with the process id and the command's first word and length.
- `git` for worktrees (a sub-agent's, a workflow agent's, `hotl -w` and the `hotl gc` sweep): a `spawn` named `git` with the process id and the command as `git -C <folder> <arguments>`, and a `wait` named `git` with how long it ran and its exit code, or `did not finish in <limit>` when hotl stopped it.
- The sandbox check: a `spawn` named `sandbox.probe` with the program and its arguments, and a `wait` named `sandbox.probe` with how long the check took and what it found.
- MCP servers: a `spawn` named `mcp.server` with the program and its process id when hotl starts one, a `wait` named `mcp.connect` for the start-up handshake, a `wait` named `mcp.call` (detail `<server>/<tool>`) for each call or tool listing, and a `retry` named `mcp.restart` with the reason when a server that stopped is started again. The reason is hotl's own short line; what the server printed on its stderr is not recorded.
- External sub-agents (`backend: acp`): a `spawn` named `acp.agent` with the program and its process id when hotl starts one.
- Stalls: hotl checks itself every 20 milliseconds. When that check comes back more than 50 milliseconds late, because something held hotl up, it writes a `stall` named `runtime` with how many milliseconds late it was.
- Notes: a `note` named `egress` for each decision about a host outside `[network].allow` (detail such as `allowed "example.com" — human`, `denied "example.com" — no answer`, or `denied "example.com" — sub-agent`), `hook.evicted` when a hook failed three times and stops running for the session, `spawn.brief` when a sub-agent's brief file could not be written, `agents` for a problem in an `agents/*.md` file found when a sub-agent starts, and `actor` when a fault inside hotl ended the session (detail `the session stopped unexpectedly: <message>`).
- Errors hotl sets aside: an `ignored_error` named `plan.artifact` or `plan.mirror` when the plan file could not be written, `workflow.result` when a workflow's `result.json` could not be written, and `editor.draft` when the text you wrote in `$EDITOR` could not be read back.

The log never holds what you or the model wrote, tool input or output, file contents, environment values, request or response headers, or your key helper's command. A shell command the model runs is recorded only as its first word and its length. The `git` calls for worktrees and the sandbox check are recorded with their arguments. Other programs hotl runs for itself are not recorded yet: the `git` reads at start-up, formatters and diagnostics, `!` commands, `$EDITOR` and the clipboard helpers. `hotl watch` does not write to the log. Any text that matches the value of a secret in your environment is replaced with `«masked:NAME»` before it is written.

The file is readable only by you (mode `0600`; on Windows, only your account). Log files in `<data dir>/logs/` older than 14 days are removed when hotl opens a new one.

| Message or symptom | Cause | Fix |
|---|---|---|
| `debug log not started: <path>: <error>` | hotl could not create or open the log file, for example because the folder in `HOTL_LOG=<path>` does not exist. hotl runs without the log. | Create the folder, or point `HOTL_LOG` somewhere you can write. |

## When hotl seems stuck

The screen stops moving, keys do nothing, or a turn sits on the same line for a long time. To find out why:

1. Start hotl again with the [debug log](#the-debug-log) on: `HOTL_LOG=1 hotl` (or set `[debug] log = true` in `config.toml`). `hotl doctor` shows where the file goes.
2. Do what you did before until it gets stuck, wait a little, then quit.
3. Open the newest file in `<data dir>/logs/`. Each line has a `t` (milliseconds since 1970, UTC), so you can find the moment it got stuck.

What each kind of line tells you:

| `kind` | What it means when hotl seems stuck |
|---|---|
| `stall` | hotl itself was held up: for `ms` milliseconds it could not redraw the screen, read keys or show the model's text. This should not happen; a `stall` line is worth a bug report. |
| `wait` | hotl was waiting on something outside it: the model (`provider.request`), an MCP server (`mcp.connect`, `mcp.call`), your key helper, `git` or the sandbox check. A large `ms` means that thing was slow, not hotl. The line is written when the wait ends, so a wait still going on when you quit has no line yet. |
| `spawn` | hotl started a program. The `detail` holds its process id, so you can look for it with `ps`. A `git` or `key_helper` program with a `spawn` line and no `wait` line after it was still running when you quit. |
| `retry` | hotl asked the model again after an error, or started an MCP server that had stopped. Many of these in a row look like a hang from outside; `detail` says why and how long hotl waits before the next try. |
| `hook` | One of your hooks ran, how long it took and its exit code. A hook that runs close to its time limit slows every tool call. |
| `ignored_error` | Something failed and hotl carried on without it, such as the plan file not being written. |
| `note` | A decision or event worth knowing, such as a network host allowed or refused, a hook switched off after three failures, or a session that stopped because of a fault inside hotl. |

What to send with a bug report:

- the log file, or the lines from a minute before it got stuck until you quit;
- the output of `hotl --version` and `hotl doctor`;
- what you were doing, and roughly what time it was.

What is never in the log: what you or the model wrote, tool input or output, file contents, environment values, request or response headers, and your key helper's command and key. A shell command the model runs appears only as its first word and its length, and any text that matches a secret in your environment is replaced with `«masked:NAME»`. The `git` calls for worktrees and the sandbox check appear with their arguments, which can include folder names; look through the file before you send it if that matters to you.

## Settings in `config.toml` and the environment

| Message or symptom | Cause | Fix |
|---|---|---|
| A setting does not seem to take effect | An environment variable beats `config.toml`, so an exported `HOTL_*` variable can hide the line you edited. hotl may also be reading a different `config.toml` than the one you edited. | Run `hotl config show`: each row says whether the value came from `default`, `config.toml`, `env <NAME>` or `build`. `hotl config path` prints the file hotl reads. |
| `… config.toml could not be loaded, so hotl did not start.` | `config.toml` has a syntax error, a value of the wrong type (`max_turns = "5"` where a number belongs), or cannot be read. hotl exits with code 2 rather than run on defaults. | Fix the line the message names and run again. `hotl doctor` and `hotl setup` still run while the file is broken. |
| `unknown section [<name>]` or `unknown key permissions.<key>` (also `network.`, `sandbox.`) after `could not be loaded` | A section name hotl does not know, or a misspelled key in `[permissions]`, `[network]` or `[sandbox]`. hotl stops rather than run without the setting you meant, for example `[permission] mode = "ask"` running in bypass. | Use the name the `did you mean` part suggests, or remove the line. |
| `config.toml: unknown key <section>.<key> … — ignored` | A key hotl does not know in a section other than `[permissions]`, `[network]` or `[sandbox]`. hotl starts and ignores the key. | Fix the spelling the warning suggests, or remove the line. A key written for a newer hotl also shows this. |
| `config.toml [[deny]] could not be read, so hotl did not start: …` | A `[[deny]]` entry has a value of the wrong type or shape (for example `path_prefix = 5`), a key hotl does not know (`prefx`), or neither `prefix` nor `path_prefix`. hotl stops rather than run without the rule, because a deny rule that is not loaded blocks nothing. | Fix the entry the message shows and run again. `hotl doctor` shows the same line as a `FAIL` row. |
| `config.toml [[allow]] ignored: … — no allow rule is in force; [[deny]] rules still apply` | An `[[allow]]` entry has a value of the wrong type or shape. hotl starts, but none of your allow rules are used, so actions they would have approved ask you instead. Your `[[deny]]` rules still apply. | Fix the entry the message shows and restart the session. |
| `config.toml [[hook]] could not be read, so hotl did not start: …` | A `[[hook]]` entry has a value of the wrong type, or a key hotl does not know (`on_falure` for `on_failure`). hotl stops rather than run without the hook, because a guard hook that is not loaded blocks nothing. | Fix the entry the message shows and run again. `hotl doctor` shows the same line as a `FAIL` row. |
| `config.toml [[hook]] event = "…" is not an event (…), so hotl did not start.` | The `event` of a `[[hook]]` entry is misspelled, for example `pre-tool` for `pre_tool`. | Use one of the events the message lists. |
| `config.toml [[hook]] on_failure = "…" is not deny or allow, so hotl did not start.` | `on_failure` takes only `"deny"` (the default) or `"allow"`. | Write one of the two. `"allow"` lets a call through when that hook fails, as before this setting existed. |
| `config.toml [[hook]] on_failure is only read on a pre_tool hook, and this one has event = "…", so hotl did not start.` | `on_failure` is set on a hook that is not a `pre_tool` hook. Only a `pre_tool` hook can block a call, so the key would do nothing there. | Remove the `on_failure` line from that entry. |
| ``HOTL_MAX_COST_USD=`…` is not an amount in dollars (write 5 or 2.50), so hotl did not start: the spend cap would be off.`` (also `[behavior] max_cost_usd = …`) | The spend cap is not a plain amount, is negative, or the variable is set but empty (`HOTL_MAX_COST_USD=$BUDGET` with `BUDGET` unset). | Write a plain amount such as `5` or `2.50`, or leave the variable out to run without a cap. |
| ``hotl: [behavior] max_cost_usd is set, but hotl has no price for `<model>`, so the cap could not stop anything. …`` | A spend cap is set, and hotl's catalog has no price for the session model or a `fallback_models` entry. | Add a `[[provider.prices]]` entry for that model (see [configuration](../configuration/#session-budgets-behavior-max_tool_calls-max_cost_usd)), or remove `max_cost_usd` and cap the session with `max_tool_calls`. |
| ``HOTL_MAX_TOOL_CALLS=`…` is not a whole number, so hotl did not start: the tool-call cap would be off.`` | The tool-call cap is not a whole number, or the variable is set but empty. | Write a whole number, or leave the variable out. |
| ``HOTL_MAX_TURNS=`…` is not a whole number (-1 removes the cap), so hotl did not start: the step cap would be off.`` | The step cap is not a whole number, or the variable is set but empty. | Write a whole number (`-1` removes the cap), or leave the variable out. |

## Colours and the terminal

| Message or symptom | Cause | Fix |
|---|---|---|
| Colours look wrong: the palette looks off, too few colours, or no colour at all | hotl picked a colour level from `HOTL_COLOR`, `NO_COLOR`, `COLORTERM` and `TERM`, and your terminal can show more (or fewer) colours than that. Without `COLORTERM=truecolor`, a `TERM` with `256color` gets 256 colours; a `TERM` with neither `256color` nor `direct` gets 16. | Run `hotl doctor`: its `colour:` line names the level and the rule that picked it. Set `HOTL_COLOR=truecolor`, `256`, `16` or `none` to choose for yourself. See [Colours and terminals](../tui/#colours-and-terminals). |
| `HOTL_COLOR="…" is not one of truecolor, 256, 16 or none; it is ignored` | `HOTL_COLOR` has a value hotl does not know. hotl starts and works the level out as if the variable were unset. | Write one of the four values, or remove the variable. |
| Shift-Enter sends my prompt | The terminal does not tell hotl that `Shift` was held with `Enter`, so it reads as a plain `Enter`. Terminal.app, default iTerm2 and tmux behave this way. hotl asks the terminal at start-up; the help overlay (`?`) names `shift-enter` only when the terminal said it reports it. | Use `Alt-Enter` (`Option-Enter` on a Mac, with Option set to send Esc), `Ctrl-J`, or end the line with `\` and press `Enter`. Under tmux, `set -g extended-keys on` (tmux 3.2 or later) lets more keys through, and the outer terminal must support them too. |
| ``the console TUI needs a terminal that can draw a full screen, and TERM is dumb — use `hotl -p "prompt"` for scripted runs`` (also `TERM is not set`, and `the watch dashboard needs …`) | `TERM` is `dumb`, as in some editor shells and CI runners, or is not set. hotl exits with code 2. | Run hotl in a real terminal, or use `hotl -p "prompt"` for a scripted run. |

## Permissions & sandbox

| Message or symptom | Cause | Fix |
|---|---|---|
| The agent's action was `(denied)` and you never saw a prompt | Headless (`-p`) or non-interactive terminal — asks auto-deny. | Run interactively, or add an allow-rule in `config.toml` for the action the run needs. See [configuration.md](../configuration/#allow-rules-allow). |
| An allow-rule you wrote still prompts | The command has a shell operator, the path escapes the prefix via `..`, the target is a protected path, or (for `bash`) the sandbox isn't enforced. | Expected — these are the carve-outs. See [permissions-and-sandbox.md](../permissions-and-sandbox/). Simplify the command, or approve it by hand. |
| Ask shows `UNSANDBOXED` (in the console: `NO SANDBOX`) | No kernel sandbox on this host, or `HOTL_SANDBOX=off`. | On older Linux, none is available; on macOS ensure `/usr/bin/sandbox-exec` exists. `bash` allow-rules are disabled while unsandboxed, by design. |
| A headless run prints `shell commands will be refused in this run` | No kernel sandbox on this host, and a headless run has nobody to approve commands. | Run where the sandbox works. Inside a disposable container, set `HOTL_SANDBOX=container-sandbox` with bypass mode. See [permissions-and-sandbox.md](../permissions-and-sandbox/#running-in-a-container-or-ci-container-sandbox). |
| `WARNING — <socket> is open to this user and the Linux sandbox cannot block it`, and every `bash` ask says `unix:daemon-reachable` | Linux only. You can open a Docker or podman socket (usually because you are in the `docker` group). A shell command could use it to start a container that can change any file on the machine, and Landlock cannot block it. So shell commands ask first in every mode, and a headless run refuses them. `hotl doctor` shows the socket in its `container socket:` row. | Leave the socket's group (`sudo gpasswd -d $USER docker`, then log in again), or stop the daemon. To accept the risk, set `HOTL_UNIX_SOCKETS=open`: shell commands go back to the usual rules and every ask says `unix:open`. |
| The agent's `git push` fails with `Permission denied (publickey)`, or `aws`/`gcloud`/`npm`/`gh`/`kubectl`/`docker`/`cargo publish` can't find credentials | The [read carve](../permissions-and-sandbox/#the-read-carve) denies `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml` and the other credential files to sandboxed commands. A token in the environment (`GITHUB_TOKEN`, `NPM_TOKEN`) is hidden too unless it is listed under `[sandbox] pass_env`. | Load your key into `ssh-agent` (`ssh-add`) — the agent socket stays reachable and `ssh` then never opens a key file. For a one-off, press `s` instead of `y` at the ask. For a standing lift, add `readable = ["~/.aws"]` under `[sandbox]` and restart the session. |
| Your `[[deny]]` rule stops the `read` tool but not `bash cat …` | A path deny reaches shell commands only when it can be expressed at the kernel: an **absolute** or **`~/`-rooted** `path_prefix` naming a directory that exists. A floating relative prefix (`.ssh/`), a `prefix` on a path tool, a `field` override, and a command-subject rule (`bash prefix = "curl "`) cannot be. | Run `hotl doctor`. If the path is listed under `containment · reads denied to shell commands`, it is enforced at the kernel. If the rule is listed under `not reaching shell commands`, the same line names the form to write instead — usually `path_prefix = "~/.ssh"` rather than `".ssh/"`. See [deny-rules](../configuration/#deny-rules-deny). |
| `hotl doctor` says a `[[deny]]` path `sits inside the writable root …` | Landlock resolves the closest matching rule, so a write grant on an ancestor re-opens the read. The path is inside your working directory, `TMPDIR`, `/dev`, or a `[sandbox].writable` entry. | Undeliverable at the kernel, so it is dropped rather than reported as live — the in-process deny still holds. Move the directory outside every write root if you need shell commands covered. |
| A `[[deny]]` rule you wrote started refusing things it never used to | Before 0.11 a `[[deny]]` in `config.toml` was dropped before the rules loaded, so only `/etc/hotl/preapproved.toml` could deny. It now loads, and `~/`-rooted prefixes expand. | Intended — the rule does what it said. Narrow or remove the rule if that is not what you meant. |
| `read`/`edit` refuses a path under `~/.config/hotl` or `~/.local/share/hotl`, in every mode | Tier A of the read carve. The session token there drives hotl's control socket, so no approval unlocks it. | Intended, and there is no override. Open the file yourself and paste what the agent needs. |
| Every `bash` ask says `reads:open` | `[sandbox].readable` lifted the whole credential tier, or the probe found the carve unenforceable on this host. In the second case start-up also prints `WARNING — this host cannot block reads of credential folders; shell commands can read ~/.ssh and the like.` | Check `hotl doctor` — it prints the resolved deny set and whether the probe certified the carve. |
| `sandbox: the read carve could not open …` in `hotl doctor` | The carve's descent could not open a directory, so reads under it are denied to sandboxed commands without anyone asking for that. | Fail-closed, but usually a permissions oddity on that directory. Fix its mode, or expect commands reading under it to fail. |
| `⚠ PROTECTED PATH —` before an ask | The write targets a write-now/execute-later file (git hook, build.rs, ssh, creds, …). | Intended. Approve only if you meant to write that file; it can run code or grant access later. |
| A command hangs about two minutes, then fails with `hotl egress: "HOST" is not in [network].allow` | `egress = "allowlist"` and the host isn't covered. An egress prompt went up and nobody answered inside the two-minute deadline. | Answer the prompt (`y` allows the host for the session). Nothing is recorded on a timeout, so the next attempt asks again. Add the host to `[network].allow` to stop being asked. |
| Under `allowlist`, an unlisted host 403s instantly with `(no interactive surface …)` and you were never asked | Headless (`-p`, `--json-schema`) never gets the egress prompt — by construction, not by a flag. A sub-agent's blocked host is asked in the session that started it. | Add the host to `[network].allow`, or run interactively. |
| You get an egress prompt for a host you *just* approved in a bash command | The command was approved by an `[[allow]]` rule rather than by you, or the URL carried userinfo (`https://a.com@b.com/`), or you edited the command at the ask. | Working as intended — a rule is not a human, and in the userinfo case the host your eye read is not the host being reached. Answer the prompt. |
| Every host prompts and `allow` looks right | `defaults = false` dropped hotl's starter list, or the entries don't match (no ports in patterns; `example.com` is exact, `*.example.com` is the wildcard). | `hotl doctor` prints the effective list split by source. |
| You want egress restriction off entirely | — | One line: `egress = "open"` under `[network]`. |

## During a turn

| Message or symptom | Cause | Fix |
|---|---|---|
| `stopped — the model kept repeating: …` | Doom-loop guard: the model made the same tool call in a tight cycle. In `ask` mode you declined to continue; in `bypass`/`dontask` it stops on its own (nobody is watching). | Re-prompt with a more specific instruction; the loop usually means the task was ambiguous. |
| `stopped — \`TOOL\` failed too many times in a row.` | A tool failed 5 consecutive times (tool-failure budget). | Check the tool's error output in the transcript; the underlying command or path is wrong. |
| `turn limit reached` / `stopped after N model steps` | The turn spent its `max_turns` budget (default 100 model steps; a tool round-trip costs one). | Raise `[behavior] max_turns` in `config.toml` (or `HOTL_MAX_TURNS`). `-1` removes the cap — the turn then ends only when the model is done, the context fills, or you interrupt. |
| A tool result reads `Not executed: this call's arguments were cut off before they were complete, so nothing was run.` | The model's reply stopped while it was still writing a tool call, usually because it reached the output-token limit, so the call's input was incomplete. hotl runs nothing for that call or any call after it in the same reply. Calls before it still run if the reply stopped to run tools or at the output-token limit; if the reply was refused or simply ended, nothing in it runs and the turn ends as it would have. The model sees the message and usually tries again with smaller steps. | Nothing, most of the time. If it keeps happening, raise `[provider] max_tokens` (or `HOTL_MAX_TOKENS`), or ask for the work in smaller pieces, such as one file at a time. |
| `the model's tool call was cut off by the output-token limit 4 times in a row` | The same as the row above, four times in one turn, so hotl stopped the turn instead of trying again. | Raise `[provider] max_tokens` (or `HOTL_MAX_TOKENS`), or ask for smaller steps. |
| `the model's tool call arrived cut off 4 times in a row` | The same, but the model server did not say it hit the output-token limit, so the cause is the server or the model, not the limit. | Ask for smaller steps. If it keeps happening, check the model server or its gateway. |
| ``Could not read `X`: the disk did not answer in 30 s.`` / ``Could not write `X`: the disk did not answer in 30 s.`` | A `read`, `write` or `edit` waited 30 seconds for the disk and got nothing back. Usual causes are a network drive that dropped, a sleeping external disk, or a path that is a pipe rather than a file. The rest of hotl kept running while it waited. | Check the path and the drive, then ask again. A `write` or `edit` that timed out, or that you stopped with Esc, may still land when the disk answers, so read the file before trying again. |
| `(context compacted — …)` | Normal: history was summarized to stay within the window. | None. If it happens too early, set `HOTL_CONTEXT_WINDOW` to your model's real window size. |
| The strip reads `stalled 60s · retry at 90s` | No byte has arrived on the stream for a minute (the `quiet Ns` segment escalates at 60 s). At 90 s the connection is treated as dead and the sample retried. | Usually a gateway or a dropped connection; nothing to do. A provider that pings slower than Anthropic's 10–15 s gets `[provider] stream_idle_secs`. |
| `stream stalled: no data for 90s. The connection is likely dead …` | No byte arrived on the stream for `stream_idle_secs` (default 90), so hotl treated the connection as dead and samples again on its own. | Usually nothing. If it keeps happening, check the proxy or network path to the provider; a provider that pings slower than every 90 seconds gets a larger `[provider] stream_idle_secs`. |
| The strip reads `waiting on the model 95s` | The request is sent and the provider has not started replying. Some providers (Gemini, gateways in front of reasoning models) send nothing at all until the model has finished thinking, so minutes of this are normal there. hotl waits up to 10 minutes before re-sending, because a re-send makes the model start thinking again from the beginning. | Nothing, or press Esc. `[provider] headers_secs` changes the 10 minutes. |
| `retrying (attempt 1) — response header timeout` | The provider sent nothing for `headers_secs` (default 600) after the request, so it was re-sent. hotl re-sends once only. | If your provider routinely takes longer, raise `[provider] headers_secs`. |
| `<host> accepted the request but sent nothing for 600s, twice — giving up. …` | The re-sent request also got no reply within `headers_secs`. hotl stops there, so a dead endpoint fails in about 20 minutes at the default instead of waiting on. A refused or reset connection is still tried five times (about a minute in all). | Check that the endpoint is up. If your provider really thinks that long before it starts replying, raise `[provider] headers_secs`. |
| `rate limited by the provider (HTTP 429): … it asked hotl to wait 120s, longer than hotl waits on its own (60s). …` | The provider's `Retry-After` asked for a wait over 60 seconds. On a 5xx the message opens with the same words as any other server error, such as `the provider is overloaded (HTTP 529)`. hotl does not sleep that long on its own, so it stops at once. A shorter `Retry-After` is honoured in full: hotl never re-sends earlier than the provider asked. | Send again after the wait, or switch model with `/model`. |
| `retrying (attempt 1) — thinking block stalled for 120s` | The model's reasoning went quiet while the socket kept pinging; the sample was dropped and re-sent. The reasoning that streamed stays on screen. | None. `[provider] thinking_stall_secs` changes the number. |
| `rate limited by the provider (HTTP 429): …` | The provider is limiting how fast you send. hotl waits and re-sends on its own, up to five tries. | Wait, or switch model with `/model`. |
| `the provider is overloaded (HTTP 529): …` (also `HTTP 503` with an overload message) | The provider has too much traffic right now. hotl re-sends on its own, and moves to a fallback model if you set one. | Wait, or switch model with `/model`. |
| `the provider had a server error (HTTP 5xx): …` | The provider failed on its side. hotl re-sends on its own. | Send again later; quote the request id if it keeps happening. |
| `the provider rejected the request (HTTP 4xx): …` | The provider refused this request as it was written: the rest of the line is the provider's own reason. A 400 or 413 that says the request is too long makes hotl compact the history and try again. | Read the provider's reason. If it names a setting hotl sent, report it as a bug with the request id. |
| `… (HTTP <n>): in-stream error: …` | The provider accepted the request, then sent an error inside the reply. hotl reads the status from that error: a rate limit is 429, an overload 529, a server error 500 or its own 5xx code, and anything else 400. | The same as for that status in the rows above: hotl re-sends a 429, 529 or 5xx on its own. |
| `the connection to <host> dropped mid-reply: <cause>` | The connection closed while the reply was streaming in. hotl samples again on its own unless a tool call had already been written. | Usually nothing. If it keeps happening, check the proxy or network path to the provider. |
| `the reply was cut off before it finished (…) — hotl retries this on its own; …` | The connection closed normally, but before the provider's last event. That is a proxy or gateway ending the reply early. hotl samples again on its own. | If it keeps happening, check the proxy or gateway in front of the provider. |
| `the provider sent a reply hotl could not read: … — this is a bug in hotl or in a gateway in front of the provider` | The reply was not in the format the provider documents. | Report it with the request id. If you use a gateway, try the provider directly. |
| `retrying … · request-id req_…` / `the provider had a server error (HTTP 5xx): … (request-id req_…)` | The provider's request id for the failed attempt. | Paste the id into the support ticket; it is also in the session log's `usage` entry for every completed sample. |
| `the model's reply ended early with no finish signal. Send the prompt again.` | The connection to the model closed before the model said its reply was finished, so hotl could not trust what arrived. | Send the prompt again. If it keeps happening, check your network or the model server's gateway. |
| `the session ended before the model could be called` | The session was closing (you quit, or the program running hotl stopped it) while a turn was about to ask the model. | Nothing to fix. Open the session again with `hotl resume` and send the prompt again if you still want an answer. |
| `could not save this step (internal error)` | hotl could not turn a step of the conversation into a line for the session log. This is a bug in hotl, not a problem with your files or disk. | Start a new session or `hotl resume` this one, and report the bug with the session log attached. |
| `prompt not queued: 128 prompts are already waiting. Wait for the current turn, or press Esc to stop it.` | 128 prompts were already waiting behind the running turn, and the new one could not be joined to the last waiting prompt, so it was not kept. | Wait for the running turn to finish, or press Esc to stop it, then send the prompt again. |
| `` `X` is not valid UTF-8 text, so `edit` cannot change it `` | The file holds bytes that are not UTF-8 (often an older encoding such as Latin-1). `read` shows those bytes as replacement characters, and text copied from it can never match the file. | Expected: the model changes the file with `bash` instead (for example `sed`). The file was not touched. |
| `session log is sealed` / `your message was not saved: the session log is sealed` / `N messages were not saved: the session log is sealed` / `could not create session log` / `could not write … to the session log` | The session log couldn't be written (permissions, disk). A session that cannot record its start-up settings does not open. | Check `~/.local/share/hotl/sessions/` is writable (`hotl doctor` reports this). If the message says a worktree was made but not recorded, remove it with `hotl gc`. |
| `the session stopped unexpectedly: <message>` | A fault inside hotl ended the session. This is the last thing the session says; it no longer answers prompts. | Start a new session or `hotl resume` this one, and report the bug with the message. With the debug log on, the same text is a `note` named `actor`. |
| `the admin rules file … exists but was not loaded (…), so hotl did not start` | The admin file isn't root-owned, is group/world-writable, cannot be read, does not parse, or has a `[[deny]]` entry with an unknown key or with neither `prefix` nor `path_prefix`. hotl will not run without its deny rules. | For ownership or mode: `sudo chown root /etc/hotl/preapproved.toml && sudo chmod 644 /etc/hotl/preapproved.toml`. Otherwise fix the file the message names. |
| `HOTL_PREAPPROVED ignored: …` | `/etc/hotl/preapproved.toml` exists, or this is a security-enforced build; the variable cannot replace the machine's admin file. | Unset `HOTL_PREAPPROVED`. |
| `permissions.mode=auto requested, but this is a security-enforced build` | Expected on enforced builds; per-action asks are the build's contract. | None. |

## hotl in an editor (`hotl acp`)

| Message or symptom | Cause | Fix |
|---|---|---|
| `no API key — set ANTHROPIC_API_KEY (or HOTL_MODEL and that provider's key) in the environment hotl starts from, then run \`hotl doctor\`` | hotl found no key for its provider. | Set the provider's key variable where the editor starts hotl (the `env` of its agent entry). `hotl setup` does not store a key. |
| `params.cwd must be an absolute path` / `params.cwd is not an existing directory` | The editor sent a project folder hotl cannot use. | Open a folder in the editor first. hotl needs a full path to a folder that exists. |
| `unknown method \`session/set_model\`` (or another old name) | A client written for hotl's pre-ACP-v1 protocol. hotl now speaks standard ACP v1. | Update the client. The CHANGELOG lists each old method and its new name. |
| `hotl acp: the client has not read hotl's output for 120 s; stopping.` (exit code 1) | The editor stopped reading what hotl writes for 120 seconds. hotl stops the turn instead of waiting for ever. | Make the client read hotl's output all the time, even while it is busy with something else. |
| `hotl acp: the client left more than 128 MiB of hotl's replies unread; stopping.` (exit code 1) | The editor sent requests but did not read hotl's answers, and more than 128 MiB of them were waiting. hotl stops the turn instead of holding them all. | Make the client read hotl's output all the time, even while it is busy with something else. |
| Goals, jobs, or memory notes never show up in the editor | They are hotl-only extras, sent only to a client that asks for them. | Expected. Use the console or `hotl attach` for those. |

## External agents (`backend: acp`)

| Message or symptom | Cause | Fix |
|---|---|---|
| `Could not start sub-agent: the agent speaks ACP vN, hotl speaks v1` | The binary speaks a different major version of the Agent Client Protocol. | Use a release of the agent (or adapter) that speaks ACP v1. |
| `Could not start sub-agent: \`X\` is not on PATH` | The def's `command:` names a program the shell running hotl can't find. | Install it, or give `command:` an absolute path. |
| Every action of the external agent is `(denied)` | No allow rule covers it, or the agent offered no `allow_once` option (hotl never picks an "always" option). | Add an `[[allow]]` rule for what it needs — a shell command is judged as `bash`, an edit as `edit`/`write`. If the agent offers only "always" options, its requests are cancelled; pick another `mode:`. |
| `The sub-agent did not finish: timed out after Ns` | The agent's prompt ran past the def's `timeout:` (default 900 s). It was cancelled, then killed. | Raise `timeout:` in the def, or give it a smaller task. |
| An `npx` adapter can't reach your package registry | `~/.npmrc` is a credential file the sandbox denies to every sub-process. | By design. Set the registry in the adapter's own config, or install the adapter globally so `npx` has nothing to fetch. |
| `Could not start sub-agent: … agent stderr: … not logged in` | The agent found no login or key of its own; hotl passes it none. | Log in or set the agent's own key variable as its vendor documents, outside hotl. |

## Minified reads and edits

| Message or symptom | Cause | Fix |
|---|---|---|
| `[minified unavailable for \`X\`: no grammar for this file type…]` | The extension isn't one of the six supported languages. | None — the plain view was served. Expected for Markdown, TOML, shell, and everything else. |
| `[minified unavailable for \`X\`: the file does not parse cleanly…]` | The grammar found a syntax error. Either the file really is broken, or the pinned grammar is older than the syntax the file uses (a new language edition feature). | If the file is valid, the grammar is stale — that's the note's purpose. The plain view was served, so nothing is blocked. |
| `[minified unavailable …: the minifier produced output it could not verify…]` | Self-validation caught its own output: the view failed re-parse, or its structure didn't match the source's. A bug guard firing, not a file problem. | None needed — it degraded to the plain view, which is the designed behavior. Worth reporting with the file. |
| `[minified unavailable for \`X\`: the file is N bytes, over the 1048576 byte limit for a minified read…]` | The file is over 1 MB, so it was not read or parsed for a view. | None — the plain paged read was served. Use `offset`/`limit` on it as usual. |
| `minified edits are not available for \`X\` (the file is N bytes, over the 1048576 byte limit for a minified read)` | A minified edit of a file over 1 MB. | Use a plain edit (omit `minified`). Nothing was written. |
| `[minified unavailable …: the minified view is N bytes, over the … cap]` | Minified reads are whole-file or nothing, and this file exceeds 200KB even minified. | None — the plain paged read was served. Use `offset`/`limit` on it as usual. |
| `minified reads return the whole file, so \`offset\`/\`limit\` do not apply` | The model passed both `minified: true` and a paging argument. | Expected, and self-correcting: the error names the plain read. The minified view has no line numbers to page by. |
| `\`old_string\` was not found in the minified view of \`X\`` | Almost always: the text was quoted from a **plain** read, whose whitespace differs. | Re-read with `minified: true` and copy from that view — or drop `minified` from the edit. |
| `the matched text … is only formatting the minifier inserted` | `old_string` covered only separators the minifier synthesized, which exist nowhere in the file. | Include a real token in `old_string`. |
| `multi-line replacements can corrupt python indentation through the minified view` | A `new_string` containing a newline, in a language where indentation *is* syntax. | Use a plain edit (omit `minified`) for that change. Deliberate refusal, not a limitation to work around. |
| `` `new_string` would change the indentation of a python line, which the minified view cannot place `` | The edit starts at the first word of a Python line and `new_string` starts with a space or tab, which would move the line into or out of a block. | Use a plain edit (omit `minified`) for that change. Nothing was written. |
| `this edit would also delete a comment the minified view does not show` | With `keep_comments = false`, the matched text runs across a comment the view hid. Replacing that stretch of the file would delete the comment too. | Match fewer tokens so the comment is not between them, or use a plain edit (omit `minified`). Nothing was written. |
| `this edit would change the code differently in \`X\` than in the minified view` | The view shows a `;` or an indent that the file does not have where the edit lands, so the same `new_string` would mean one thing in the view and another in the file: two JavaScript statements joined into one, or a Python line left at a depth the view no longer shows. | Put the text on both sides of the change in `old_string` and `new_string` (for example `;bar()` rather than `bar()`), or use a plain edit (omit `minified`). Nothing was written. |
| `this edit would leave \`X\` no longer parsing; nothing was written` | The projected splice would break the file. Caught before the write. | Re-check `old_string`/`new_string` against a fresh minified read. The file is untouched. |
| `this build has no minify support` | A `--no-default-features` build (no C toolchain). The `minified` argument isn't in the tool schema for such builds, so a model shouldn't reach this. | Re-issue without `minified`, or use a default build. |

## MCP servers

| Message or symptom | Cause | Fix |
|---|---|---|
| First `mcp` use shows a `PROTECTED PATH`-style screen with a hash | First use of that server (or its binary changed). | Expected — approving runs that binary and lets its output into context. Verify the path/hash, then approve. |
| MCP call returns `… timed out after 30s` | The server didn't respond. | Check the server runs standalone; hotl won't hang on it. |
| MCP call returns `` `<name>` has crashed 4 times this session; hotl stopped restarting it `` | The server stopped on its own four times in this session. hotl restarted it after the first three and now leaves it stopped, so every call to it returns this message. A remote server that only lost its session is not counted. | Check the server runs standalone. Then run `/reload`, or start hotl again, to start the count over. |
| Listing an MCP server's tools says `(this server did not say it has tools, so hotl did not ask it for a list)` | The server's answer to hotl's first message did not list `tools` among its capabilities. The MCP spec says a client asks for tools only when the server says it has them. | Fix the server so its `initialize` answer includes `"capabilities": {"tools": {}}`. |

## Resume

| Message or symptom | Cause | Fix |
|---|---|---|
| `no session starts with \`X\`` | No session id has that prefix. | Run bare `hotl resume` to list ids, then use a longer prefix. |
| `…: line N is damaged and could not be read. Everything before it was loaded; …` on resume | A line in the middle of the session's log cannot be read (the file was edited, or the disk damaged it). | The session loads up to that line; that line and every line after it in the file are left out. Copy the file aside if you need the rest, and tell the model anything recent it is missing. hotl never writes to that file again: the resumed session writes a new one. |
| `an earlier session in this conversation is damaged (…, line N)` on resume | The log of a session this one was resumed from cannot be read at that line. | That session and every session before it are left out; the newer ones load. Tell the model anything older that matters. |
| `an earlier session in this conversation is missing (…)` on resume | The log of a session this one was resumed from no longer exists. | That session and every session before it are left out; the newer ones load. Tell the model anything older that matters. |
| `N tool result(s) were left out because the tool calls they answer were in a session that is no longer available.` on resume | An earlier session was left out (missing, damaged, or past the limit of 32 resumes), and the newer session held answers to tool calls made in it. | Those answers are dropped so the provider does not refuse the conversation. Everything else loads in its place. |
| `WARNING — … broken parent_id chain …` on resume | The session log was edited or truncated after it was written. | The context is still loaded, but treat it as untrusted — a broken chain means tampering or corruption. |

**Report a bug hotl mislabels or a fix that's wrong:** the harness treats a repeated failure as a docs/behavior bug — file it against the repo. **Not covered here:** live-provider quirks — no real model has driven hotl end to end yet, so novel model behavior is expected and worth reporting.
