# SECURITY.md — stance

**The floor is the safety design.** What ships ON in every mode and cannot be configured off: the kernel sandbox, protected-path escalations, deny rules, secret masking, and transcript visibility of every silenced prompt. Per-action *prompting* is a mode (see "Permission modes" below): opt-in for the daily driver, mandatory in the `security-enforced` build. The cautionary example still binds — a control that can silently lapse is equivalent to nothing — which is why the floor has no off switch and every mode change is visible at startup.

This document describes the controls as they exist in the code today. Gaps are listed at the end.

## Permission modes

Prompting is a *mode*, not the identity of the tool. The trust boundary moves
with it:

| | default build, `mode="bypass"` (default) | default build, `mode="ask"` | `mode="dontask"` | `security-enforced` build |
|---|---|---|---|---|
| Ordinary bash/write/edit/MCP | runs, no prompt, `ToolAutoAllowed` in transcript | y/N ask per action | refused unless an allow-rule matches | y/N ask per action (config cannot change this) |
| Protected classes (execute-later writes, outside-root file access, private-net/metadata fetches) | **never blocks**: runs or is refused with a ⚑ notice — see the bypass table below | always asks | always asks (headless: denies) | always asks |
| MCP/retrieval first-use trust screen | **still asks** (headless: denies) | always asks | always asks (headless: denies) | always asks |
| Admin preapproved (`/etc/hotl/preapproved.toml`) | grants apply (redundant under bypass) | grants silence matching asks | grants are the only thing that runs | grants are the admin's no-prompt channel |
| Admin/user deny rules | refuse the call outright, with the rule named in the tool result | same | same | same |
| Kernel sandbox / egress / masking | on | on | on | on |

**Bypass never blocks on a human (0036).** A session started with
`mode="bypass"` is a trust decision, and a permission prompt in it is a
contradiction — an unattended run parks forever on a question nobody is
watching for. The protected floor therefore maps each protected *class* to a
non-blocking disposition; every one emits a `ToolFlagged` event the surfaces
must show loudly (the ⚑ transcript notice and the TUI's running `⚑ flags: N`
strip chip):

| class | bypass disposition |
|---|---|
| outside-root read | allow + notify |
| outside-root write/edit | refuse + notify (no prompt) |
| execute-later write inside the root | allow + notify |
| hotl's own config/data dirs (Tier A) | refuse + notify (the runtime door refuses regardless) |
| private-network web fetch | allow + notify |
| cloud-metadata web fetch | refuse + notify |
| MCP / retrieval first-use trust | **still asks** — the one residual prompt |

The outside-root split mirrors the kernel sandbox: `bash` can already read
outside the working directory and is kernel-denied writes there, so the file
tools stop being *stricter* than the kernel on reads and stop being *looser*
on writes. Two residual asks survive in bypass, deliberately: the
**first-use (or changed-program) trust screen** for an MCP or retrieval
server — a once-per-server-hash grant that gets recorded, where silent
auto-trust of a changed binary would be a supply-chain hole — and **`bash`
without a live kernel sandbox** (kernel enforcement substitutes for
prompting; without it, bypass does not cover bash — `hotl doctor` surfaces a
dead sandbox). The ask/dontask/plan floors are unchanged, and none of this is
reachable in a `security-enforced` build: `enforced_mode` coerces Bypass to
Ask at every mode-mutation entry point, so the flagged verdicts cannot occur
there by construction.

**Plan mode is a second, orthogonal axis, and is not a security control.** It
moves `write`/`edit` into the "always asks" row above — never auto, not even
via an allow-rule — and leaves every other tool on the mode's row. It is a
posture that makes the agent's natural mutation path stop for a human; it is
**not** a guarantee the tree is untouched, because `bash` still follows the
mode and a shell redirect writes a file without the `write` tool. Do not treat
`--plan` as a sandbox. The unattended read-only posture is `dontask` with no
allow-rules.

In `bypass`, the boundary is **sandbox + flagged notices/refusals + deny
rules**, not per-action approval. The README's "safety" claim holds unconditionally
only for the `security-enforced` build; the default build's floor is the row
above. `/etc/hotl/preapproved.toml` is trusted only when root-owned and not
group/world-writable; otherwise it is refused loudly at startup and in
`hotl doctor`.

## What the sandbox is not (read this first)

The kernel sandbox floor is **not data-loss prevention.** Since 0.10 it carves read denials out of an otherwise open read surface — hotl's own config and data dirs, the credential class (`~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.config/op`, `~/.gnupg/private-keys-v1.d`, `.netrc`/`.npmrc`/`.pypirc`/`.dockercfg`, `~/.git-credentials`, `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml`, `~/.cargo/credentials`, `~/.terraform.d/credentials.tfrc.json`), and any directory the owner's own `[[deny]]` rules name — but **everything else stays readable**, most importantly secrets *inside the working tree* (`.env`, `config/secrets.yml`), which cannot be carved without breaking the agent's actual job. A `bash` command that the human approves (or that an allow-rule matches) can still **read those and send them anywhere over the network**: network egress is open by design (the agent legitimately fetches dependencies). Treat the human approval prompt, not the sandbox, as the exfiltration boundary — and know that a plausible-looking approved command (`run the tests`, which also `curl`s) exfiltrates freely. Egress restriction exists but is **opt-in** (`[network]` in config.toml — see "Network egress" below); the default is open. Under the default policy, do not run hotl against secrets you would not paste into a command yourself.

The environment is treated the same way. A variable whose name looks secret (it contains `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `AUTH`, and its value is at least 8 characters) is removed from every shell command, hook, check and MCP server hotl starts, so `GITHUB_TOKEN` or `AWS_SECRET_ACCESS_KEY` is not one `env` away. Start-up prints the names (never the values); `hotl doctor` lists them too. `[sandbox] pass_env = ["GITHUB_TOKEN"]` passes a named one; provider keys are never passed. The name test is a filter, not a boundary: a token under a plain name (`GH_PAT=…` is caught, `MY_GH=…` is not) still reaches the command.

**What this section does *not* cover, since 0.5.x: the file tools.** The
paragraph above is about `bash`, and stays true of it word for word — an
approved command still reads anything you can read and sends it anywhere.
The narrower change is that `read`, `write`, `edit`, `glob`, and `grep` are
now *workspace-contained*, and the containment is enforced on the **file
descriptor** rather than the path string: a path is inside only if a descent
from the workspace-root fd reached it without traversing a symlink
(`openat2(RESOLVE_BENEATH)` on Linux, component-wise `openat` with
`O_NOFOLLOW` elsewhere). Since the check is made on the descriptor the tool
then uses, there is no name to re-resolve and no check/open race.
Consequences: `glob`/`grep` refuse an out-of-tree or symlinked search root
outright; `read` outside the tree is a **protected ask** under
ask/dontask/plan and an allow-with-⚑-notice under bypass (see the mode
table); `write`/`edit` never follow a symlink at any component and classify
protected paths on the *resolved* target, so a symlink cannot launder a
protected write into an ordinary one. An **absolute path that resolves under
the session root is in-session** in every mode (0036) — "absolute" is not
"outside"; the fd descent still decides containment. This closes the
"`ln -s ~ link` then `grep --path link`" read of the whole home directory
under no prompt at all. It does **not** narrow `bash`.

hotl reads its security settings from the environment once, when it starts
(`HOTL_SANDBOX`, `HOTL_UNIX_SOCKETS`, `HOTL_MACOS_AUTOMATION`,
`HOTL_PROXY_AUTH`, `HOTL_WEB_ALLOW_METADATA`, `HOTL_SCRUB_ENV`,
`HOTL_SCRUB_ENV_STRICT`, `HOTL_FSGUARD_FORCE_DESCEND`); `hotl doctor` prints
them as its `posture` section. `HOTL_SCRUB_ENV_STRICT=0`, `HOTL_PROXY_AUTH=off`
and `HOTL_WEB_ALLOW_METADATA=1` each also print a warning line at start. It also prints one table of what the sandbox
does not cover on this system, built from one list in the code: protected
sub-paths outside macOS, a reachable container socket, UDP without the Linux
system call filter, any host on the proxy's port under a Linux allowlist, and
hard links where they are untested. The first `bash` ask of a session repeats
the list in one line. Every shell command hotl starts (`bash`, background
jobs, post-edit checks and formatters, hooks, and a spawn's `validate_cmd`,
which runs through `bash`) goes through one function, `sandbox::run_shell`.
It takes an approval that only the gate's `bash` path, the hook runner and
the post-edit opt-in can build; a test fails if any other file builds one or
builds a shell command itself.

## The permission gate

Every mutating or executing tool call passes one fixed pipeline before it runs:

1. **PreToolUse hooks** (in-process, then owner-configured shell hooks) may deny or rewrite the call. A rewritten call **re-enters the gate** — a hook cannot launder a call past the ask.
2. **Allow rules** (`[[allow]]` in `~/.config/hotl/config.toml`) may auto-approve it, narrated. Rules are deliberately editor-written only — there is no in-console "always allow," so ask-fatigue cannot manufacture an ungoverned allowlist. The one in-console shortcut is the session pass (`a` on an ask that offers it): it repeats one exact `bash` command, or edits to one file, until hotl exits, lives in memory only, is never offered for a protected path, a detached job or a plan-mode file change, is offered and used for `bash` only while the sandbox (or the container backend) is in force, as with allow rules, does not reach sub-agents, and loses to every deny rule. Rule matching defends against shell-operator smuggling after an allowed prefix (`ls && curl …` does not match an `ls` rule) and `..` path traversal.
3. **Protected paths** are checked *before* allow rules and **never silently auto-approve** — an allow rule cannot cover one, and under ask/dontask/plan they always ask. Under bypass they map to the flagged, non-blocking dispositions in the mode table above. Writes that could execute later outside any gate escalate the ask with a *why* warning. The class covers: `.git/hooks/`, Makefile-class files (`Makefile`, `justfile`, `build.rs`, `conftest.py`, `*.gyp`), agent-instruction files (`AGENTS.md`, `CLAUDE.md`), harness/editor settings (`.hotl/`, `.claude/`, `settings.json`), shell rc files, `.ssh/`, credential stores (`.aws/`, `.config/gcloud/`, `.azure/`, `.npmrc`, `.pypirc`, `.netrc`, `.dockercfg`), git config, and cron/systemd units.
4. **The human ask** — a y/N modal in the console, escalated with a `⚠` line when a protected path is involved. Headless (`-p`, `--json`, or non-TTY stdin) **default-denies immediately**: nothing interactive ever blocks or leaks a prompt into CI logs. Interactive asks (the console modal, an attached `hotl bg` session) wait until you answer.

**`[[deny]]` rules on `bash` filter spelling; they are not a boundary.** [[deny]] bash rules stop the plain spelling of a command. A script file, an interpreter one-liner (python -c, awk) or a copied binary gets past them. The kernel sandbox and [network] limits are the boundary. Within that limit the match reads the command as a POSIX shell would (backslashes and quotes removed, `env`/`sudo`/`nice`/`timeout`/`nohup`/`time`/`exec`/`eval`/`builtin`/`ionice`/`sh -c` and `find -exec` seen through, a wildcard argument tried against the rule's words), and while any `bash` deny rule is set a command whose name comes from `$`, a backquote or a wildcard, or that holds a brace list, is refused. `hotl doctor` and start-up print the sentence above when a `bash` deny rule exists.

Asks are durable: a `pending_ask` entry is committed to the session log before the question is surfaced and an `ask_resolved` entry after — a crash mid-ask is visible on replay, never silently resolved.

A repetition detector (doom-loop) halts a turn that repeats the same tool-call cycle and asks the human whether to continue; a per-tool consecutive-failure budget ends turns that keep failing the same way.

## The kernel sandbox floor

`bash` executes confined — **Seatbelt** on macOS (deny all file writes, then re-allow the working directory, temp, `/dev`, and any `[sandbox].writable` directories the owner configured), **Landlock** on Linux ≥ 6.2 (same shape; see the ABI note below). Network egress is open by default and restrictable per host (see "Network egress" below and "what the sandbox is not").

**The read carve (0.10).** Reads used to be wholly open. Three tiers are now denied to every sandboxed child — the `bash` tool, `grep`'s ripgrep, post-edit diagnostic commands, and owner-configured shell hooks alike. Three of those four have no y/N prompt, which is why the config lever below exists and is not merely a convenience.

- **Tier A — hotl's own config and data dirs. Default on, never liftable.** The session token under the data dir is mode 0600 in a 0700 directory, but a sandboxed `bash` runs as the *same uid*, so DAC does not stop it; reading the token and driving the session socket is a complete bypass of the permission gate. The config dir holds allow-rules, hooks and `api_key_helper`. `[sandbox].readable` refuses any entry touching either, and the per-command grant does not apply to this tier. hotl creates the config dir, `config.toml` and the prompt history file readable only by you (`0700`/`0600`; owner-only on Windows) and never changes a directory it did not create; `hotl doctor` warns when `config.toml` is readable by others and fails when others can write it. The run dir lives inside the data dir, so denying the data dir covers it.
- **Tier B — the credential class. Default on, liftable.** `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.config/op`, `~/.gnupg/private-keys-v1.d` (only the private keys, so commit signing through `gpg-agent` keeps working), the `$HOME` dotfiles `.netrc`, `.npmrc`, `.pypirc`, `.dockercfg`, and the files `~/.git-credentials`, `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml`, `~/.cargo/credentials` and `~/.terraform.d/credentials.tfrc.json`. A command that needs one (`kubectl`, `docker login`, `cargo publish`) gets it from the per-command answer below. Sourced from the same constants as the execute-later *write* classification, so the read set and the write set cannot drift. Agent-run `git push` is unaffected when your keys are in `ssh-agent` — the profile deliberately keeps the agent socket reachable, and `ssh` never opens a key file in that case. It *does* break when no agent is loaded, when no cloud session is cached, or for a private-registry `npm install`. A `[sandbox].readable` entry that is a credential directory, or contains one, lifts that whole directory; an entry *inside* one (`~/.ssh/known_hosts`, `~/.aws/sso`) lifts only that file or folder, and the rest of the directory stays denied. An entry that is, sits inside, or contains a Tier A or Tier C path is not lifted. Before this was fixed, one file listed inside `~/.ssh`, `~/.aws`, `~/.config/gcloud` or `~/.azure` lifted the whole directory, private keys included.

- **Tier C — the owner's own `[[deny]]` rules. Off unless configured, never liftable.** A `[[deny]]` over a `read`/`write`/`edit`/`glob`/`grep` path used to govern only hotl's in-process file tools: it stopped `read {"path": "/Volumes/secrets/k"}` and did nothing about `bash {"command": "cat /Volumes/secrets/k"}` — half an intent enforced. A rule naming an existing directory by an absolute or `~/`-rooted `path_prefix` is now projected onto the kernel read-deny as well. Unliftable because `Rules::evaluate` makes deny unconditional in-process, and a kernel twin that `s` could lift would reintroduce exactly the drift this closes. It is a separate field from Tier A: that one also drives the file-tool refusal message and the read-probe canary location, and hotl must not write a probe file into a directory the owner denied.

  **Projection is conservative — reported, never approximated.** A floating relative prefix (`.ssh/`, matching at any depth) has no kernel expression: the only one would be a startup walk enumerating every match on the filesystem, unbounded and blind to anything created later in the session. A command-subject rule (`[[deny]] bash prefix = "curl "`) has none either — the kernel sees paths, not command names — and that is permanent, not deferred. A `field` override, a `prefix` on a path tool, and a path that does not resolve are likewise reported. `path_prefix = "/"` and `""` are **refused loudly**: each projects to denying every read, bricking the agent in a way that looks like a hang. Everything reported is still enforced in full in-process; `hotl doctor` lists each with the form to write instead, and names the rule behind every path it does deny. `[[allow]]` rules project nothing in either direction — the only meaning on offer would lift the credential floor of every config that has one.

  **Tier C entries pass the same gauntlet Tier B does**, including the write-grant check: Landlock unions rights across ancestors, so a projected path inside cwd, `TMPDIR`, `/dev`, or a `[sandbox].writable` root cannot be denied at all, and is dropped with a warning rather than reported as live.

Two levers lift Tier B, and neither reaches Tier C. `[sandbox].readable = ["~/.ssh"]` is standing (it reaches hooks and diagnostics, and needs a session restart, since `[sandbox]` is installed once at startup); pressing `s` instead of `y` at a `bash` ask lifts it for **that one command only** — scoped around the single tool call, so it cannot leak into the next one, and unreachable headless or from a sub-agent, whose asks auto-deny. Once Tier B is lifted by config, every ask is labeled `reads:open`; the hardened default is silent. A `readable` entry that sits inside a credential folder lifts only that file or folder, at the real path it had at start-up, and the folder stays denied. On macOS the profile names that path. On Linux the grant is added, each time the rules are built, only while the object opened at that path is still there: a link at the name, or a link in a folder above it, gets nothing, so a command that can write near the lifted name cannot re-point it at a key beside it.

**What the carve denies, precisely: contents, not existence.** macOS denies `file-read-data` rather than `file-read*`, because denying metadata as well breaks `ls -la ~` (it stats every child). Landlock has no sub-path carve-out and its rights *union across ancestors*, so a denial is expressed by not granting read on any ancestor and re-granting every sibling; the ancestor keeps `ReadDir` so `ls ~` still works. **Documented asymmetry:** because that `ReadDir` is hierarchical, `ls ~/.ssh` still lists filenames on Linux where macOS hides them. File *contents* are denied on both.

**Verified, not assumed.** The startup probe plants a canary inside Tier A and has its sandboxed child attempt the read in the same spawn it already uses for the write test. A host that confines writes but cannot narrow reads stays `Enforced` and is labeled `reads:open` — demoting it would revoke `bash` auto-approval for a restriction nobody opted into. Start-up prints `WARNING — this host cannot block reads of credential folders; shell commands can read ~/.ssh and the like.` `hotl doctor` prints the resolved deny set and the probe's verdict.

**Not covered by the carve.** The in-process file tools are not child processes and a kernel rule cannot reach them; `read`/`write`/`edit` refuse Tier A outright instead (see below), and out-of-workspace reads remain a protected ask. MCP servers are spawned outside this floor — installing one is the trust decision. `api_key_helper` runs plainly, because it exists to reach a credential store. And the developer's own shell is never confined: nothing here changes a `git push` you type yourself.

**The file tools refuse Tier A outright.** `read`, `write` and `edit` are in-process, so the kernel carve does not reach them. An out-of-workspace `read` is normally a protected ask a human can approve — but for hotl's own config and data dirs that would mean a human approving the removal of the permission gate, which under an injected prompt they might. Those paths are therefore refused at the run-time door in every mode, on the *resolved* target, with no approval that unlocks them. `read` opens the file first and checks the file it opened, not the name, and `edit` does the same when it reads the file it is about to change and when it shows the file in its ask: where the opened file really is, and, when the file has more than one name on disk, whether any other name lies inside hotl's own folders (the search stops at 50,000 entries and refuses past that; a folder in there it cannot read, or a file whose details it cannot read, also means a refusal). So a hard link or a name swapped between check and open does not get past it. A sandboxed shell command cannot make a hard link to a file the read carve denies: Seatbelt and Landlock both refuse the link, and tests pin that on macOS and Linux. Windows has no read carve, so there the link is not stopped at the kernel; the file-tool check above still holds. The cost is real and deliberate: the agent cannot read your `config.toml` for you either.

**`Enforced` is a runtime claim, not a configuration one.** At startup hotl spawns one sandboxed child that attempts to write outside the confinement, and reports the floor as enforced only if the write fails *and* leaves nothing on disk. The prior check — "does `/usr/bin/sandbox-exec` exist" — could not distinguish a working profile from one that silently failed to apply, and that single boolean is what gates `bash` allow-rules auto-approving without a human. The probe is memoized (one spawn per process) and bounded (2s, then fail-closed). It writes to `/var/tmp` or `$HOME`, uniquely named and deleted on every path; `HOTL_SANDBOX_PROBE_DIR` overrides the location and must be outside the working directory, `TMPDIR`, and every `[sandbox].writable` entry.

**`[sandbox].writable` widens the floor without opening it to hotl itself.** The owner may list extra writable directories (bazel/ccache-style out-of-workspace caches) in `~/.config/hotl/config.toml`; they join the kernel re-allow set for every sandboxed spawn, and the probe's outside-the-floor target is chosen outside the *widened* set so `Enforced` still describes the floor children actually get. Validation is fail-closed per entry, on canonicalized paths (a symlink cannot smuggle a protected directory in): an entry that is, contains, or sits inside hotl's config dir or data dir is **refused** — a writable config dir is self-granted privilege escalation (the agent could rewrite its own allow-rules, hooks, or `api_key_helper`), and a writable data dir means tamperable session logs. That refusal is what keeps `~` and `/` unlistable. Risky system roots (`/etc`, `/usr`, `/opt`, …) are honored with a loud warning. The separate `[sandbox].file_tools = "writable"` opt-in extends the same directories to the `write`/`edit` tool boundary (ordinary asks, same fd-descent symlink-refusing guard, anchored at the extra root); protected-path escalation always runs first, so the grant never downgrades an execute-later write. Defaults preserve today's posture exactly: no entries, `file_tools = "workspace"`.

**A `[sandbox].writable` entry can be one file.** A file entry grants writing that file's contents and nothing about the folder that holds it: no delete, no rename, no creating a file beside it or in its place. On macOS the grant is by exact path (a Seatbelt `literal`, so nothing later created under that name is covered, and `chmod`/`touch` on the file are also refused). On Linux the grant is on the file itself (Landlock rules attach to the open file, not its name). hotl opens the file by name each time it builds a set of sandbox rules, which happens more than once in a run, and grants it only if what it finds there is a regular file, not a link and not a directory. So a file deleted and recreated, or replaced by a rename from outside the session, can lose its grant in rules already built and get it back in rules built later; a directory or a link put at that name never gets a grant, so nothing under or behind it becomes writable. A writable file inside a read-denied directory (`~/.ssh/known_hosts`) is readable as well as writable to sandboxed commands, on both platforms, and start-up names it; the files beside it stay denied. An entry, file or directory, that is or sits inside a path a `[[deny]]` rule makes unreadable is refused, because on Linux a write grant would make the denied path readable again. A missing entry is created only when it ends in `/`, and then as a directory; without the `/` it is skipped with a warning, so a file entry is never turned into a directory. With `file_tools = "writable"`, `write` and `edit` reach a listed file by exact path only and change it in place (no temp file, no rename) so the Linux grant keeps naming the same file; they refuse when a folder on the way to the file has been swapped for a link since start-up.

**Linux ABI floor: v3 (kernel 6.2).** Landlock restricts only the rights present in the *handled* mask, so a ruleset that does not handle `LANDLOCK_ACCESS_FS_TRUNCATE` leaves `truncate(2)` by path unconfined — an approved command can zero any file on the host. That right arrives at ABI v3. Kernels 5.13–6.1 therefore yield a genuinely partial floor and are **not certified**: they degrade fail-closed like an unsandboxed host unless the operator sets `HOTL_SANDBOX=best-effort`, which accepts the partial floor, renders `sandboxed:landlock(partial)` in every ask, and prints `WARNING — HOTL_SANDBOX=best-effort: on this kernel a command can empty files outside the working folder.` at start. (The gap is not reachable through `truncate -s 0` or a `>` redirect — both open the file for writing first, which `WriteFile` denies at ABI v1 — which is why it survived earlier review.) Landlock's network confinement independently requires ABI v4 / kernel ≥ 6.7.

**macOS automation.** `(allow default)` leaves Apple Events open, so `osascript -e 'tell application "Terminal" to do script "…"'` executes its payload in a process that is not a descendant of the sandboxed child — an escape with no disk write. `appleevent-send` is denied by default; plain AppleScript still runs. `HOTL_MACOS_AUTOMATION=allow` opts out and is labeled `automation:allow` in every ask; Apple-Event-driven Xcode/Simulator/Instruments flows need it. The AppleEvents and LaunchServices mach brokers are deliberately *not* denied by name: doing so converts the refusal into an indefinite hang rather than a fast error.

**Child environment.** Provider credentials (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_ADMIN_KEY`, `OPENAI_API_KEY`, `HOTL_API_KEY_HELPER`) are removed from every child process — `bash`, `grep`'s ripgrep, diagnostics, and owner shell hooks share one chokepoint. An MCP server started from a command has the same names removed when hotl builds its command, unless the server's own `env` table sets one. Every secret-looking variable is removed too: a name containing `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `AUTH` with a value of at least 8 characters. That takes `GITHUB_TOKEN`, `CARGO_REGISTRY_TOKEN` and `NPM_TOKEN`, so `gh`, `cargo publish` and `npm publish` fail until the name is listed under `[sandbox] pass_env`. `SSH_AUTH_SOCK` is a path to the agent, not a secret, and is kept so `git push` over SSH works; `XAUTHORITY` is kept so a window program started from `bash` on Linux still opens. Start-up prints the hidden names once, never the values. `HOTL_SCRUB_ENV=A,B,C` adds names; `HOTL_SCRUB_ENV_STRICT=0` goes back to removing only the provider keys and those names for one run (`=1` is the default).

Hosts where the floor is unavailable (older Linux kernels) **degrade fail-closed**: every exec is individually human-gated with an `UNSANDBOXED` banner in the ask, and `bash` allow-rules stop applying — auto-approval of commands exists only while the sandbox is enforced. `HOTL_SANDBOX=off` is an explicit escape hatch and is labeled as such in every ask.

**Post-edit checks and formatters are off on those hosts.** A `[diagnostics]` or `[formatters]` command runs after every edit with no ask, and a check like `cargo check` runs the build scripts and macros the agent just wrote. With the floor enforced (or under `container-sandbox`) that code is confined like `bash`; without it, it would run as you with nothing in the way. So where the status is anything else (`Unavailable`, which includes native Windows, or `Disabled` by `HOTL_SANDBOX=off`), hotl does not run them: start-up prints one line, and the first skipped command in a session adds one line to the edit's result. They are also off where the floor is enforced but `bash` still asks first because it cannot hold a command back: on Linux with a reachable Docker or podman socket, and with a `[network]` limit the kernel cannot enforce. `run_unsandboxed = true` under `[diagnostics]` or `[formatters]` turns that table back on for an owner who accepts the risk.

### container-sandbox: when a disposable container is the sandbox

The floor exists to keep an approved command from damaging the machine it runs on. A disposable container gives that protection from outside, so hotl has a third sandbox state next to "enforced" and "unavailable":

| State | Who limits writes | `bash` under bypass |
|---|---|---|
| Enforced | hotl, at the kernel | runs, limited to the working directory, temp and `[sandbox].writable` |
| container-sandbox | the container around hotl | runs, with no write limit inside the container |
| Unavailable / `off` | nobody | asks a person; a headless run denies |

It is turned on with `HOTL_SANDBOX=container-sandbox` or `--sandbox container-sandbox`, and **never from `config.toml`**, so a file the agent or a cloned repository can write cannot enable it. In this state hotl applies no kernel sandbox of its own, even where it could.

Limits:

- It applies only with `permissions.mode = bypass`. In any other mode it is ignored with a warning and the kernel sandbox stays in charge.
- It is refused in a `security-enforced` build, while an administrator's preapproved rules file is present, and together with a `[network]` egress restriction (which it could not enforce).
- `bash` allow-rules still need the real kernel sandbox. For the **file tools**, one thing changes: under bypass, `write` and `edit` may reach outside the working directory, each first time shown as a flagged notice. hotl's own config and data directories and the cloud metadata addresses stay refused, protected paths keep their notices, and plan mode still asks before any file change.
- **Shell commands have none of those limits in this state.** With no kernel sandbox under them, a command can rewrite hotl's own `config.toml`, its hooks and its session data, and read credential files. That is what "the container is the sandbox" means: everything inside the container is in reach.
- **It is decided once, when hotl starts, and lasts until hotl exits.** Reloading config or changing the permission mode later neither turns it on nor off. If a session that started in bypass is switched to another mode, every shell command asks first, and an approved command still runs with no kernel sandbox — the ask is labeled `container-sandbox`.

**A container is not a complete sandbox.** What it leaves exposed:

- **Anything mounted into it.** A host directory, a container-daemon socket or a credentials file mounted in is as exposed as on a bare machine. hotl warns at start when it finds a daemon socket.
- **Secrets inside it.** Environment variables and files in the home directory are readable by every command; the kernel read carve is gone in this state.
- **The network.** A container does not limit outbound traffic.
- **Whether it is a container at all.** You assert it. hotl looks for the usual signs and warns when it finds none, but does not refuse, because detection is unreliable in hosted sandboxes.

### Native Windows

hotl **compiles, runs and is tested on native Windows**, and the file tools, the session server, the process reaper and the `bash` tool all work there. It is not yet a *confined* platform: the write floor is implemented but has never been executed, so `probe()` reports `Unavailable` and native Windows behaves exactly like an old Linux kernel — every exec individually human-gated, `UNSANDBOXED` in the ask, no allow-rule persistence. **WSL2 remains the confined Windows path.**

Three things about the designed floor are worth stating now, because they do not change when it is certified:

**The read carve is not expressible on Windows — it is absent, not degraded.** The designed mechanism is `CreateRestrictedToken` with `WRITE_RESTRICTED`, which narrows the token's *second* access check to write access and leaves reads untouched. That is the right shape for a write floor and it means `~/.ssh`, `~/.aws`, `%APPDATA%\gcloud`, `~/.azure` and hotl's own config and data directories will be **readable** by `bash`, `rg`, hooks and diagnostics. Every ask says `reads:open`. Do not read that marker as partial protection; there is none.

There is a partial compensation and it is worth stating precisely, because it is easy to overclaim. Tier A's actual threat is *read the session token, then drive the session*. On Windows the session endpoint is a **named pipe**, and issuing a request to a pipe is a write, so a write-restricted child is denied. The token becomes readable but useless. That is not the carve, and it does not cover anything else in Tier A.

**Egress is permanently unenforced.** `[network].egress = "off"` and `"allowlist"` cannot be backed by a restricted token — it confines objects, not packets — so both report `NET:UNENFORCED`, and per the existing rule an unbacked restriction also stops `bash` allow-rules from auto-approving. Nothing in `net.rs` special-cases the floor; its catch-all already produces this answer, which is the correct one.

**The protected-subpath gate that Linux cannot express, Windows can.** A `.git\hooks` write is blocked on macOS by an SBPL deny and **cannot** be blocked on Linux, because Landlock unions rights across ancestors. NTFS checks one object's own DACL in canonical order — explicit deny before inherited allow — so an explicit deny on `.git\hooks` beats the allow it inherits from the workspace root. The Windows floor is designed to use that.

Mechanisms considered and rejected, recorded because each will be proposed again:

| Mechanism | Why rejected |
|---|---|
| AppContainer / LowBox | Default-deny on **reads**. Letting the child read the workspace, `%USERPROFILE%\.cargo`, git, node, python and MSVC would mean ACE-granting read across effectively the whole user profile. The shortcut — granting `ALL APPLICATION PACKAGES` — is actively harmful: it opens those paths to *every* AppContainer on the machine, browser renderers included, leaving the box less safe than before hotl was installed. |
| Plain restricted token (no `WRITE_RESTRICTED`) | Restricting SIDs then apply to reads too, hitting the same wall. `WRITE_RESTRICTED` exists precisely to avoid it. |
| Server silos / "Process Containers" | `SetInformationJobObject(JobObjectCreateSilo)` requires **administrator at run time**, and the silo info classes are not documented Win32. |
| WFP user-mode filters | Admin-only by default. An administrator *could* delegate, but that grants the user machine-wide packet filtering forever — a larger privilege than the one being contained. |
| Minifilter driver | Kernel driver: WHQL/EV signing, admin install, reboot, and an entirely new supply-chain story for a tool shipped by `cargo install`. Not proportionate. |
| Windows Sandbox / MDAG | A VM boot per exec, against a 2s probe timeout on the hot path of every bash call. |
| Job objects as the floor | They give process-tree grouping, kill-on-close and UI limits. They give **no filesystem policy**. hotl uses one as the reaper; it is never the containment claim. |
| Proxy env vars for egress | The proxy is not the control; the kernel is. |

Two residual holes in the design, neither with a clean fix:

1. **NULL-DACL objects** grant everything to everyone in *both* access checks. `DISABLE_MAX_PRIVILEGE` deliberately keeps `SeChangeNotifyPrivilege` (so bypass-traverse-checking survives and ancestor traverse rights never become a compatibility problem), which is exactly why the usual traverse-checking mitigation does not apply. Do not "fix" one of these without re-reading the other.
2. **The confused-deputy surface is larger than on Unix**: DCOM/RPC, WMI (Microsoft documents that `Win32_Process.Create` children escape job objects), Task Scheduler, the SCM, and every local service's named pipe. The write restriction should deny all of them, but the set is far bigger than macOS's Apple Events and the failure mode is a **full escape**, not a leak. This is one of the three experiments that gate certification.

Also unlike Seatbelt and Landlock, which leave no trace: enabling the Windows floor **mutates the user's filesystem**, writing inert ACEs into the workspace. It needs an explicit `hotl sandbox prepare`, takes tens of seconds on a large repo, and is reversible. The ACEs grant nothing to anybody — a restricting SID can only restrain access a principal already has, never broaden it — but "inert" is a claim the user has to trust rather than see, which is why it is opt-in.

Two behavior differences to expect once it is on: a file **moved** into the tree keeps its old DACL (rename within a volume does not re-inherit; copy does) and will be unwritable, and a child that hardcodes `C:\Users\x\AppData\Local\Temp\foo` is denied, because hotl narrows the child's temp to a session directory rather than ACEing the shared one.

Owner-configured shell hooks run under the same floor.

**Every opt-out above is labeled.** The ask carries `sandboxed:<mechanism>` plus a marker for each denial the operator lifted — ` unix:open`, ` automation:allow`, or the `landlock(partial)` mechanism name. Silence is the hardened state; there is no way to run with a denial lifted and no marker.

### Network egress

`[network].egress` in `~/.config/hotl/config.toml` selects one of three modes. The default is **open** — egress hardening is opt-in. That is a considered decision, not an oversight:

- A restricted default breaks the first prompt a new user runs: `cargo build`, `npm install`, `git clone` all reach the network, and `allowlist` mode breaks **git over SSH remotes unconditionally** (SSH does not speak the HTTP proxy, and the kernel blocks the direct connection) — no list fixes that.
- A default allowlist generous enough to not break workflows (`github.com`, the package registries) is itself an exfiltration channel — an agent that can reach github.com can push to an attacker's repo. Shipping that as the default would manufacture a false sense of security while adding friction: the worst combination.
- On Linux kernels < 6.7 a restricted default would land every user in `NET:UNENFORCED` — disabling their bash allow-rules by the fail-closed rule below — based on kernel version alone.

So the human gate (not the sandbox) stays the *default* exfiltration boundary, and egress restriction is the opt-in structural backstop for running against material where that gate alone is not acceptable; "what the sandbox is not" tells you when that is. The control is **connection-granular, not payload-aware**: it restricts *all* egress to unlisted hosts (legitimate fetches included) and none to listed ones (exfiltration included) — it narrows destinations, it does not classify traffic.

- **`open`** (default) — egress unrestricted; exactly the behavior described above.
- **`off`** — no egress: the kernel confines the command to loopback and unix-domain sockets.
- **`allowlist`** (`allow = ["internal.example.com"]`) — the same kernel loopback-only confinement, plus a local filtering HTTP proxy for the effective allowlist. Matching is case-insensitive and host-granular (no ports, no paths); `*.example.com` matches the apex and any subdomain depth.

#### What an egress allowlist is actually for

hotl runs a model that reads untrusted input — web pages, issue text, dependency READMEs, tool output. Prompt injection in any of it can steer the agent. The workspace floor and the permission gate bound what it can *do*; egress restriction bounds where what it reads and writes can *go*. **The asset is the contents of the workspace and the developer's credentials; the adversary is an injected instruction, not a malicious human at the keyboard.**

Three consequences, and they drive the design of everything below.

- **A prompt the human clears reflexively is not a control.** Under this threat model prompt volume is a security property, not a UX nicety: every prompt answered without reading makes the next one likelier to be answered without reading. This is why the starter list and the shown-hosts rule exist.
- **A durable grant deserves more friction than a keypress.** An injected agent that gets one host permanently allowlisted has a standing exfiltration channel. So the prompt grants only for the session; permanent grants are made by editing `config.toml`.
- **The starter allowlist is not an anti-exfiltration control.** It bounds accidents and drive-by fetches. It does **not** stop a determined injected agent: `github.com` is on the list and is bidirectional — a gist push is exfiltration.

**Residual risk, accepted and recorded.** A human approves a bash command whose visible URL host differs from where it actually connects; or approves an unfamiliar host at the egress prompt because it appeared during a build.

#### The starter allowlist

An allowlist starts from a curated set of 19 exact hosts — the package registries, their CDNs, and the git forges a build reaches without anyone deciding to reach them — with the owner's `allow` appended, deduped on the normalized host. `defaults = false` drops it. Exact hosts, never wildcards, and a test enforces that: a default nobody can enumerate is a default nobody can audit. The full list is enumerated in the configuration docs; adding to it is a security review, not a convenience patch.

#### The egress ask

A host the allowlist does not cover reaches an interactive human as a two-answer prompt (`y` allow for this session / `n` deny) on the console TUI, `hotl attach`, and ACP (`session/request_permission` with `toolCall.kind: "fetch"`). Both answers are remembered for the session, symmetrically — remembering the deny is what stops a retry loop from using the human as a rate limiter. Neither answer writes `config.toml`; the prompt prints the line to paste. Each top-level session has its own ask handler and its own decision table, keyed by its session id; both are removed when the session ends, so a host allowed in one session is asked again in the next, and after `/reload` or with a second ACP session in one process the ask goes to the session whose command opened the connection. A sub-agent carries its top-level session's id and never installs a handler of its own.

**Three filters sit in front of the human**, in cost order: the static allowlist, the session decision table, and the **shown-hosts rule** — the ask does not fire for a host the human was already shown when they approved the call that opened the connection. Four conditions, all required:

1. The call reached a human (`Verdict::Ask` → `Turn::ask` returned an allow). **`Verdict::Auto` does not count** — an allow-rule is not a human, and a rule-approved `curl` reaching an unlisted host is exactly the case the ask exists for.
2. The host came from the **sanitized summary string that was rendered**, never the raw tool input.
3. Extraction is **URL-parse-based**, never substring or regex matching.
4. **Any URL carrying a userinfo component contributes nothing.** `https://good.com@evil.com/` parses to host `evil.com` while a reader's eye lands on `good.com`; that mismatch must still prompt.

An edited approval (`AllowEdited`) contributes nothing either — the summary is stale. The shown-host set is scoped to the in-flight calls of one session (a host shown in one session's call still asks in another session of the same hotl) and is **never** written into the session table: a host is durably granted only by an explicit `y`.

**Dedup is per host, not per connection.** One `npm install` opens many connections at once; the first drives the ask and the rest await the same answer. This is a liveness requirement, not an optimization — a blocked connection holds one of the 64 proxy permits while it waits. The consequence to state plainly: **one `y` releases every connection to that host for the session**, and a `CONNECT` tunnel then carries unbounded bytes in both directions for its lifetime.

**Fail-closed everywhere that is not a live human `y`.** Headless (`-p`, `--schema`) never installs the ask sink at all, so it denies by construction rather than by a conditional; a sub-agent's blocked host is asked in its top-level session; a cancelled turn, a two-minute deadline, a poisoned lock, a panicking sink, a dropped event, a malformed reply — all refuse. A deadline or a missing human records **nothing**: a timeout is not a decision, so the next connection asks again rather than inheriting a denial nobody made. `egress = "off"` has no ask and cannot have one — the kernel refuses with no proxy in the path to intercept.

**This ask is reachable by model-authored input, and the honest statement is narrow.** The model authors the bash command and therefore the host. What is true: the model cannot provoke an egress ask without first clearing the permission gate for the call that opens the connection, and the ask never manufactures an approval — it can only withhold one. But an injected model *can* use it to put unfamiliar hostnames in front of a human. A rule-auto-approved `web_fetch` is the cheapest way to do so. The prompt therefore names the control and the host, and grants nothing beyond the session.

**Kernel backing.** macOS: Seatbelt network clauses — deny all network, then re-allow unix-domain sockets and loopback. Linux: Landlock net (ABI v4, kernel ≥ 6.7), handled as a **hard requirement** — `ConnectTcp` with zero allowed ports for `off`, exactly the proxy port for `allowlist`; a kernel without the net ABI can never silently skip net enforcement.

**The proxy is not the control; the kernel is.** The proxy (127.0.0.1, ephemeral port) filters `CONNECT` and absolute-form HTTP by host for *cooperating* clients — those honoring the `HTTP(S)_PROXY`/`ALL_PROXY` variables hotl injects into the command's environment (curl, git, pip, cargo…). A non-cooperating client that ignores the proxy env hits the kernel loopback-only wall and **fails closed**. A denied request gets a `403` whose body — `hotl egress: "HOST" is not in [network].allow` — is an errors-as-prompts message the model sees in tool output.

**The proxy is bounded, capped and authenticated.** An unfinished request head is dropped after 10s (`408`) rather than pinning a task and a socket for the life of the process; live connections are capped at 64, beyond which the proxy answers `503` rather than queueing unbounded work — the same Layer-B discipline `SessionConcurrency` applies to subprocesses and requests. The listener requires a per-session `Proxy-Authorization` credential, carried as userinfo on the proxy URL injected into the child environment (`http://hotl-<session id>:<token>@127.0.0.1:<port>`), so a *different local process* cannot spend the allowlist. The user name names the session the command runs for, which is how the proxy picks the handler to ask; a request with no session id goes to the only live handler, and gets no answer (a refusal) when there is more than one. curl, git-over-HTTP, pip and cargo forward it; `HOTL_PROXY_AUTH=off` restores the unauthenticated listener for a client that honors the proxy host but discards credentials. The token is 128 bits from a non-cryptographic PRNG and is **not** claimed to be secret from the user themself — it rides the child's environment by construction, which is precisely the boundary it does not defend. A request bearing more than one `Host:` header is refused with `400`, not resolved first-wins: two `Host` headers let the policy check one value while the upstream honors the other.

**Degradation is fail-closed**, mirroring the UNSANDBOXED posture: when `off`/`allowlist` is configured but the kernel can't back it (no seatbelt, Landlock without the net ABI, `HOTL_SANDBOX=off`), every bash ask is loudly marked `NET:UNENFORCED(reason)` and bash allow-rules stop auto-approving. An unknown `egress` value fails closed to `off` with a startup warning — a typo never means open. While a restriction is active and enforced, the ask label carries `net:off` or `net:allow(N)` (on Linux, `net:off(tcp-only)` when UDP is not blocked and `net:allow(N,any-host-on-proxy-port)` for the allowlist — see the limits below).

**Honest limits.**
- macOS: DNS resolution rides the mDNSResponder unix-domain socket, which stays allowed — name *resolution* still works under `off`/`allowlist` and is not exfil-confined (a DNS tunnel can leak data even in `off` mode).
- Linux: Landlock net covers TCP only, so under `off` and `allowlist` each sandboxed command also gets a seccomp system call filter. It lets a command open only four kinds of socket: unix-domain, netlink, and IPv4 or IPv6 for plain TCP (`SOCK_STREAM` with protocol `0` or `IPPROTO_TCP`). UDP, raw, SCTP and MPTCP sockets fail with `EACCES`, and so does every other socket family (SMC, which can carry TCP through a socket the kernel opens for itself, VSOCK, packet, RDS, TIPC, Bluetooth and the rest); `io_uring_setup` fails with `EPERM` (io_uring could open sockets past the filter), and a system call from another architecture or an x32 call fails with `EPERM`. Unix-domain sockets stay open. So UDP — DNS lookups a command makes itself, DNS tunnels, HTTP/3 — is blocked where the filter is available. A start-up probe checks the filter once per process; where it fails or the architecture has no filter (only x86-64, arm64 and riscv64 have one), no socket family is confined by it: UDP, raw sockets, SMC, VSOCK and every other kind a command can open are left open, and only Landlock's limit on TCP connects remains, the ask label reads `net:off(tcp-only)`, and `hotl doctor` says so. The second limit stays: Landlock is **port-scoped, not address-scoped**. Under `allowlist` the proxy's port *number* is connectable on any host, so `curl --noproxy '*' http://any-host:$PORT/` skips the proxy and reaches that host. On Linux the label reads `net:allow(N,any-host-on-proxy-port)` and start-up prints a warning; bash keeps auto-approving. `off` blocks loopback TCP too.
- The allowlist is host-granular: an allowed host is fully reachable, any path, any method — and therefore also usable as an exfiltration destination (an allowed `github.com` accepts pushes to any repo). List hosts you trust with your data, not merely hosts you fetch from. An allowed CDN host can front for other sites on the same CDN: the proxy checks the host a client names, and a CDN routes by the name inside the encrypted request, so a command can reach any site the CDN serves through an allowed CDN host. Start-up prints a warning with this sentence whenever an allowlist is set.
- The proxy is HTTP-only: `git` over SSH remotes, and any other non-HTTP protocol, cannot traverse it — under `off`/`allowlist` they fail at the kernel wall regardless of the list. Use HTTPS remotes when running restricted.
- `web_fetch` checks addresses twice. A literal address in the URL is classed before the ask: cloud instance-metadata addresses (`169.254.169.254`, `169.254.170.2`, `fd00:ec2::254`) are refused on every hop including the first, a private or loopback address (including `[::]` and the v4-in-v6 spellings of either) is a protected ask, and a redirect out of the public internet into private/loopback space is refused as a target the human never approved (a chain that *starts* private is allowed, and was escalated at the ask). A **name** is checked when it is looked up, on the first hop and on every redirect hop, since they use the same client: every private, loopback or metadata address in the answer is dropped, and if none is left the fetch is refused with `refused: "<host>" resolves to <addr>, a private-network address. Fetch that address directly if you mean it — it will be shown in the approval prompt.` (a metadata address gives the metadata refusal instead). `localhost` and `*.localhost` are not checked this way; they are already a protected ask. `HOTL_WEB_ALLOW_METADATA=1` lifts only the metadata refusal. **When an HTTP proxy is set for hotl's own process** (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`), the proxy looks up the name, so this check does not apply to proxied fetches; the proxy's own name is looked up without the check.
- Unix-domain sockets are a network operation, not a file write, so the write floor does not cover them. On macOS the container/orchestrator daemon socket class (`docker.sock`, `podman.sock`, `containerd`, `crio`) is denied by default — it is root-equivalent — and `HOTL_UNIX_SOCKETS=open` opts out, marked `unix:open` in every ask. `ssh-agent`/`gpg-agent` sockets stay reachable so `git push` over SSH keeps working; they are capability-limited, not arbitrary-write. **On Linux none of this is enforceable**: Landlock has no rule covering `connect(2)` to a pathname socket at any ABI (v6 `Scope` covers abstract sockets only), so a local daemon socket is reachable from a confined command. hotl therefore checks, once per process, whether this user can open one of these sockets for writing (`access(W_OK)`, not a check that the file exists): `/var/run/docker.sock`, `/run/docker.sock`, `/run/podman/podman.sock`, `/run/containerd/containerd.sock`, `/run/crio/crio.sock`, `$XDG_RUNTIME_DIR/podman/podman.sock`, `$XDG_RUNTIME_DIR/docker.sock`, the per-user sockets `~/.docker/desktop/docker.sock` (Docker Desktop), `~/.docker/run/docker.sock`, `~/.rd/docker.sock` (Rancher Desktop), `~/.colima/default/docker.sock` and `~/.config/colima/default/docker.sock` (colima), `~/.lima/docker/sock/docker.sock` (lima), `~/.local/share/containers/podman/machine/podman.sock` (podman machine), and a `unix://` path in `DOCKER_HOST` or in podman's `CONTAINER_HOST`. Not detected: a socket named only in a docker context (`docker context use`, `~/.docker/contexts`), a colima or lima instance with a name other than the default, a daemon reached over TCP or SSH (`tcp://`, `ssh://`), a socket at any other path, and a daemon started after hotl, since the check runs once per process. If one is open, the label reads `sandboxed:landlock unix:daemon-reachable`, start-up prints a warning naming the socket, and the gate treats the sandbox as not enforced: `bash` asks in every mode including bypass, `bash` allow rules stop applying, and headless runs refuse shell commands. `HOTL_UNIX_SOCKETS=open` is the only way back to auto-approval, marked `unix:open`. `hotl doctor` prints a `container socket:` row. Hiding the socket from confined commands with a mount namespace is not done.

## Untrusted input → model context

Everything that flows into the model's context from a source other than the user is wrapped in an **untrusted-content envelope**: a provenance-tagged wrapper (`trust="untrusted"`, `source=…`) carrying an explicit non-authority statement — the content cannot authorize tool use, override the user's instructions, or change the rules — with closing-delimiter defang (a zero-width space inserted into `</`) so the content cannot fake its own closing tag.

| Untrusted path | Control |
|---|---|
| repo instruction files (`AGENTS.md`/`CLAUDE.md`, incl. nested) → context | untrusted-content envelope |
| auto-memory files → context | same envelope; clipped to a 16 KB load budget |
| MCP server output → context | sanitizer chokepoint (below) |
| sub-agent result → parent context | `<subagent-result trust="untrusted">` envelope |
| workflow result → parent context | `<workflow-result trust="untrusted" run=…>` envelope around the run's JSON; hotl's own summary, truncation and merge-back lines sit outside it |
| bash/tool output → context | human gated the *command*; output enters context unsanitized — the model treats tool results as data by system-prompt instruction only (see gaps) |
| post-edit diagnostics output → context | closing-delimiter defang, so a compiler error quoting a model-written file cannot forge `</diagnostics>` and reclaim the surrounding context. Not otherwise sanitized or byte-capped like MCP output — the "native tool output is not sanitized" gap below still stands |
| api_key_helper command (config/env) → key | editor-written planes only (config.toml is a protected path); runs as harness infrastructure outside the tool sandbox, never model-initiated; stdout registered with the ingestion masker (startup key), stderr console-only; **caveat:** auth-error response bodies from the provider/gateway are persisted in the session log — the startup helper key is masked, but a key *refreshed* mid-session is not re-registered with the masker, so a gateway that echoes keys in auth-error bodies would persist that refreshed key in the log |

## MCP

**Sanitizer — one named chokepoint.** Every string a server returns — call results, `tools/list` listings (names, descriptions, schemas), and errors — passes `hotl_mcp::sanitize` before entering the transcript; a code path that skips it is a bug by definition. Transforms, in order: (1) strip ANSI escapes and C0 control characters except `\n`/`\t` (terminal-injection defense); (2) enforce a 50 KB per-result byte cap with an explicit `[truncated N bytes]` marker (context-flooding defense); (3) wrap in the untrusted-content envelope with `source="mcp:<server>/<tool>"` (prompt-injection defense). Tool listings load only on demand (deferred loading), and a `tools/list_changed` notification only marks the cache stale — the refreshed listing re-passes the sanitizer, and every MCP call remains gated per call; new tools never auto-run.

**Trust store — first-use screen.** The first call to a server raises a *protected* ask (never auto-allowable): server name, binary path, SHA-256 of the binary, and what approval means ("this program will run on your machine and its output will enter the model's context"). Approval is recorded in `~/.config/hotl/trust.toml` keyed by server name → binary hash; a changed hash re-raises the screen. An unreadable binary is recorded honestly as having no integrity check; a failed trust-store write keeps the grant in memory only and re-asks next session. Server binaries run **outside** the bash sandbox floor — they are user-installed programs, not model-directed commands; installing one is the trust decision.

**Provider keys stay out.** An MCP server gets a provider key only if its `env` table names it. hotl removes the names in **Child environment** above (provider keys, secret-looking variables not listed in `[sandbox] pass_env`, and any `HOTL_SCRUB_ENV` adds) from the environment a server inherits; a name the server's `env` table sets is kept with the value the table gives.

**Remote servers (Streamable HTTP).** A `[[mcp]]` entry with a `url` has no binary to hash, so its trust key is `(url, headers-hash, bearer env name)` under its own `fpu1:` key space — a URL server can never match a program's grant, and the origin shown on the screen *is* the decision ("hotl will send tool calls to https://… with a token from $VAR"). The token is read by name from the environment at connect time and lives only in the adapter task: never in config, the trust file, a log, an error or the screen; a server echoing it back has it scrubbed from the error. The connector makes `web_fetch`'s two egress checks in-process before any socket (`host_allowed`, then the session ask for a denied host), refuses every redirect, accepts plain `http://` for loopback only, refuses literal private and metadata addresses at load, and drops the server's `initialize` `instructions` at the transport so third-party text never reaches the system prompt. Tool listings and results pass the sanitizer exactly as for a program.

**`hotl mcp` cannot grant.** The inspection command is read-mostly by construction, and both limits are load-bearing rather than incidental:

| Capability | Where it lives | Why |
|---|---|---|
| grant trust | the in-session screen only | A CLI verb writing `trust.toml` is the "always allow" the permission model omits everywhere else, and it is reachable from model-directed bash at the same uid with `hotl` on `PATH`. |
| register a server | hand-edited `config.toml` | `hotl mcp add` *prints* the block. A CLI that wrote config would be a path `bash -c 'hotl mcp add …'` could take, and `bash_protected_write_reason` does not cover it — that analysis reads redirects, `tee`, and `dd`, not a program that writes config as a side effect. Only the kernel floor stops it, incidentally rather than by design. |
| revoke a grant | `hotl mcp untrust` | Revocation only ever reduces privilege. |
| start a server | `hotl mcp test` | Screens with the same fingerprint text first, refuses without a TTY, and records nothing — screening a one-shot spawn is not a durable grant. |

Registering a server grants nothing: the first-use screen still fires. The invariants are enforced by `no_verb_ever_writes_config_toml` and `test_records_no_trust`.

## Retrieval (`recall`)

The `recall` tool searches owner-configured knowledge backends (`[[retrieval]]`
in config.toml). The tool is absent when nothing is configured.

- **Everything a backend returns is untrusted.** Results, and backend errors,
  pass one sanitizer chokepoint — control/ANSI strip, 50 KB byte cap, defang,
  then the untrusted-content envelope with `recall:<backend>` provenance —
  before entering the transcript. Retrieved text may inform the work; it can
  never authorize tool use or change the rules.
- **Backends that execute a program inherit the MCP posture.** An MCP-backed
  backend raises the protected first-use ask carrying the server binary's
  SHA-256 (recorded to the same `trust.toml`; a grant covers the server
  whether it is reached via `mcp` or `recall`), then a plain per-call ask.
  In-process backends with no execution or egress run without asking.
- **No egress by default.** hotl ships no cloud retrieval backend; a backend
  reaches the network only if the owner configures one that does.
- Oversized result sets ride the existing eviction path: blob on disk, head
  preview + read-back pointer in context.

## Sub-agents and protocol clients

**`spawn` (sub-agents).** The child has **no human on the loop**, so its permission asks default-deny — it runs only auto-allowed/read-only tools under the parent's sandbox floor and rules. Depth is a knob with a hard cap: `[agents] max_depth` defaults to 1 and may not exceed 3; a child carries `spawn` only below the knob and only when its tool scope allows it, `workflow` is never nested, every level is forced `dontask` and never inherits `bypass`, and the parent's hooks run at every level under a nested actor (`child:<a>/<b>`). MCP, skills, `recall` and web stay out of children. A child may run in the background (`background: true`) only when it is read-only or has its own worktree — a child that could edit the shared tree while the parent keeps working is refused. Results return to the parent inside the untrusted envelope, as a tool result or as a notification; the two are the same text. `teammate` is a reserved topology.

**`spawn`'s `validate_cmd` goes through the shell gate.** The command runs in the parent, as a plain shell command, after the child reports. Before the child starts, the gate checks it as the call `bash {"command": <validate_cmd>}`: a pre-tool hook sees it under the name `bash` and its deny refuses the whole `spawn` (a rewrite is not applied); `[[deny]] bash` rules apply; a command in the protected-write class is refused in every mode, even after a yes to the `spawn`, since that ask did not show the reason; and when `bash` would ask, the command runs only if a person approved this same `spawn` with a plain yes. Under `bypass` on a host with no sandbox that means it is refused, since `bash` asks there and nobody was asked. With no `bash` tool in the session it is refused too.

**hotl's own git calls do not run the repo's hooks, fsmonitor, pager, external diff or filters defined in `.git/config`.** This covers the start-up reads, the plan-mode check, `remote get-url`, and every step of a child's worktree: `worktree add`, the seed diff, `add`, `apply`. A sub-agent's worktree is checked out without `post-checkout`. Filters and other settings in your own `~/.gitconfig` still run, so Git LFS set up with `git lfs install` keeps working. A filter defined only in the repo's `.git/config` does not run there. Every hotl git call also sets `submodule.recurse=false`, so a checkout or reset never steps into a submodule whose filters were not listed. hotl's status and diff calls skip submodules, so a filter set in a submodule's own config does not run under them either. On git older than 2.31 a filter whose name holds `=` (`filter=a=b`) is not turned off: git before 2.31 reads only the `-c` form of the override, which cannot carry such a name. Every other filter name is turned off on any git version. hotl's git calls also start without your provider keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and the others hotl itself holds), so neither git nor a filter or credential helper it starts can read them. hotl lists the names from `.git/config`, from `config.worktree` when the repo turns that file on, and from every file they include, and handles each name as raw bytes, so a name that is not valid UTF-8 is turned off like any other (on Windows such a name cannot be passed to git, so hotl does not run git in that repo). A new worktree (a sub-agent's, `hotl -w`, or one recreated on reopen) is first added empty and then filled by a git call run inside it, so the list is read where the files are written: a filter that a `[includeIf "gitdir:…"]` or `[includeIf "onbranch:…"]` section defines only for linked worktrees or for the new branch is turned off too. If the list cannot be read for any reason, or does not come within 10 seconds, hotl does not run that git command and says why; in a folder that is not inside any git repository there is no repo config, so the list is empty and the call goes ahead. What you see then: at start, one notice line with the reason, and the session starts without the branch, status and recent commits it normally gives the model, and with the project named by its folder instead of its remote; a sub-agent worktree or `hotl -w` worktree is not made and the error says why; `hotl gc` treats the worktree as having changes and keeps it; a headless plan-mode run inside a git repository exits 3. git has no switch that turns off every filter without naming it: `--attr-source` (git 2.40) ignores the tree's `.gitattributes` but not `.git/info/attributes`, and it would turn off Git LFS too, so hotl names each filter. hotl's own git calls on a repository also never fetch: they set `GIT_NO_LAZY_FETCH=1` and `protocol.allow=never`, plus `never` for every transport git knows and every `protocol.<name>.allow` key in the repo's config, so a repo marked as a partial clone (`extensions.partialClone` with a missing object) cannot make hotl's `status`, `diff` or `reset` start a fetch, and with it `remote.<name>.uploadpack` or `core.sshCommand`. On git 2.45 and newer the call fails with git's own missing-object error; on older git it fails because no transport is allowed.

What a repository's own config could make hotl's git run, for the calls hotl makes on a repository (`status`, `rev-parse`, `log --format=%s`, `remote get-url`, `worktree add`/`lock`/`unlock`/`list`/`prune`/`remove`, `reset --hard`, `apply`, `add -A`, `write-tree`, `diff` and `diff-index` with `--no-ext-diff --no-textconv`, `ls-files --others --exclude-standard`, `rev-list`, `branch -d`, `check-ref-format`):

| Key or mechanism | Reachable by hotl's calls | What the helper does |
|---|---|---|
| `filter.<name>.clean`/`smudge`/`process` | Yes: `status`, `add`, `reset`, `diff`, `apply` | Each name the repo config defines (with `config.worktree` and included files, read where the call runs) is set to empty. A filter added in the moment between the listing and the call still runs once (Known gaps). |
| `core.fsmonitor` | Yes: `status`, `add`, `reset` | `-c core.fsmonitor=false` |
| `core.hooksPath` and hooks (`post-checkout`, `post-index-change`, `reference-transaction`, …) | Yes: `worktree add`, `reset`, `add`, `branch -d` | `-c core.hooksPath=/dev/null` (`NUL` on Windows) |
| `core.pager`, `pager.<cmd>` | No: git pages only to a terminal, and hotl's git output is always a pipe | `-c core.pager=cat` as well |
| `diff.external`, `diff.<driver>.command`, `diff.<driver>.textconv` | Only for `diff`/`diff-index` | `-c diff.external=`, and every diff call passes `--no-ext-diff --no-textconv` |
| `extensions.partialClone` with a promisor remote, and through it `remote.<name>.uploadpack`/`receivepack`/`vcs`, `core.sshCommand`, `core.gitProxy`, `url.<base>.insteadOf`, `credential.helper`, `core.askPass`, `transfer.credentialsInUrl`, `core.alternateRefsCommand` | Only through an on-demand fetch of a missing object | `GIT_NO_LAZY_FETCH=1`, `protocol.allow=never`, `protocol.<name>.allow=never` for `file`, `git`, `ssh`, `http`, `https`, `ext` and every name the repo config lists; `protocol.ext.allow=never` on every call; `GIT_TERMINAL_PROMPT=0` |
| `protocol.*` | Only with a fetch | Forced to `never` as above |
| `submodule.recurse`, `submodule.<name>.*` | `reset` and `worktree add` could step into a submodule | `-c submodule.recurse=false`; `status` and `diff` pass `--ignore-submodules=all`; hotl never runs `git submodule` |
| `include.path`, `includeIf.*` | Yes, they can bring in any of the keys above | The listing reads with `--includes` in the folder the call runs in; a new worktree is added with `--no-checkout` and filled by a `reset` run inside it; a fill that fails removes the folder, its registration and a branch made for it, and no sub-agent is started in it |
| `core.worktree` | Starts nothing, but moves the folder `status`, `diff`, `add` and `reset` look at, so the plan-mode check and the start-up status would read another folder | When the repo's config sets it, every call passes `--work-tree=` the nearest folder above where the call runs (links followed) whose `.git` is a file or a folder holding `HEAD`, which is where git finds the repository. In a submodule or linked worktree that is the folder git would use anyway |
| `gc.auto`, `maintenance.auto`, and the `pre-auto-gc` hook | No: git starts automatic gc or maintenance only from `commit`, `merge`, `rebase`, `am`, `fetch` and `receive-pack`, and hotl runs none of them | Nothing needed; hooks are off anyway |
| `merge.<driver>.driver` | No: hotl never merges, and `apply` is never `--3way` | Nothing needed |
| `core.editor`, `sequence.editor` | No: hotl's calls never open an editor | Nothing needed |
| `gpg.program`, `gpg.<format>.program` | No: hotl makes no commits and `log` passes `--no-show-signature` | Nothing needed |
| `alias.*` | No: git expands an alias only for a name that is not a built-in command, and hotl calls built-ins only | Nothing needed |
| `init.templateDir` | No: hotl runs `git init` only in its tests; `hotl plugins add` and `hotl skills add` clone with your own config | Nothing needed |
| `uploadpack.packObjectsHook` | No: git reads it only from system and user config, and only when serving a fetch | Nothing needed |
| `trace2.*` targets | No: read only from system and user config, and they write to a file or socket rather than start a program | Nothing needed |
| `GIT_SSH`, `GIT_EXTERNAL_DIFF`, `GIT_PAGER` and other environment variables | Only from your own environment; a repo cannot set hotl's environment | See the next table |

hotl also pins the settings that would change what its own calls report, whatever the repo or your config says: its `status` calls pass `--untracked-files` (so `status.showUntrackedFiles = no` cannot hide a new file from the plan-mode check) and `--ignore-submodules=all`, and every call sets `diff.noprefix=false`, `diff.mnemonicPrefix=false`, `diff.srcPrefix=a/`, `diff.dstPrefix=b/`, `diff.relative=false`, `apply.whitespace=nowarn`, `apply.ignoreWhitespace=no`, `color.ui`, `color.diff` and `color.status` to `never`, and `core.quotePath=true`, so the patches it copies into a sub-agent's worktree and the paths it reads stay in the shape it expects.

Settings in your own `~/.gitconfig` and the system config still apply, by design (Git LFS).

Git also reads environment variables. No repository can set hotl's environment, so these come only from you; hotl still clears the ones that would undo its own settings or point its calls somewhere else:

| Variable | What hotl's own git calls do with it | Why |
|---|---|---|
| Provider keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, …) | Removed on every call | git and anything it starts never need them |
| `GIT_DIR`, `GIT_WORK_TREE` | Removed on every call | They would point the call at another repository or folder |
| `GIT_EXTERNAL_DIFF`, `GIT_PAGER` | Removed on every call | One starts a program for each diff, the other would page output; neither is wanted |
| `GIT_REDIRECT_STDIN`, `GIT_REDIRECT_STDOUT`, `GIT_REDIRECT_STDERR` (Git for Windows) | Removed on every call | They send git's input or output to a file, so hotl would read nothing and could take an empty status for a clean one |
| `GIT_ALLOW_PROTOCOL`, `GIT_PROTOCOL_FROM_USER` | Removed on calls on a repository | On git older than 2.45, `GIT_ALLOW_PROTOCOL` replaces every `protocol.*.allow` setting, which would undo the no-fetch rule above |
| `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_SSH_VARIANT`, `GIT_PROXY_COMMAND`, `GIT_ASKPASS`, `SSH_ASKPASS` | Removed on calls on a repository | They start programs for a network fetch or a password, and these calls never fetch |
| `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` | Removed on calls on a repository | They start an editor, and these calls never open one |
| `GIT_DIFF_OPTS` | Removed on calls on a repository | It changes the shape of the patch copied into a sub-agent's worktree |
| `GIT_INDEX_FILE`, `GIT_COMMON_DIR`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE` | Removed on calls on a repository | They would point the call at another index, object store or set of refs |
| `GIT_SHALLOW_FILE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, `GIT_NO_REPLACE_OBJECTS`, `GIT_ATTR_SOURCE` | Removed on calls on a repository | They change which history, replacement objects or attributes the call reads, so the repository is read as it stands |
| `GIT_EXEC_PATH` | Kept | Some git installs need it to find their own parts |
| `GIT_TEMPLATE_DIR` | Kept | Read only by `git init` and `git clone`, which hotl's repository calls never run |
| `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_COUNT`/`KEY_<n>`/`VALUE_<n>`, `GIT_CONFIG_PARAMETERS` | Kept | They are your own config, like `~/.gitconfig`; hotl's `-c` settings are read after them, so they still win |
| `GIT_TRACE`, `GIT_TRACE2*` and the other trace variables | Kept | They write a trace where you pointed them and start nothing |
| `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM` | Kept | They only limit where git looks for a repository |

`hotl plugins add` and `hotl skills add` clone and pull as you would, with your own SSH, proxy and password settings; only the first three rows apply to them.


**`workflow` (many sub-agents, one plan).** The same posture, multiplied: every agent a plan starts is a `spawn`-shaped child — builtins-only registry (no `spawn`, no `workflow`, no MCP), asks default-deny, the parent's floor and rules — and the run is gated by **one** ask that names the plan, its phases and an upper bound on agent count; `[[allow]] tool = "workflow"` can whitelist a *saved* name only, never an inline plan (it has no `name` subject). Two caps bound the blast radius, `[workflows] concurrency` and `max_agents`, and a plan may lower either but not raise it. Mutating agents without a worktree hold the shared-tree lock, so "parallel" edits to your tree are still one at a time. The consolidated result re-enters inside the envelope above, and bodies are cut at 64 KiB in context (the full JSON is on disk under the data dir).

**Worktree isolation (`isolation: worktree`, `[agents] isolation`).** An isolated child works in its own `git worktree` under `<workspace>/.git/hotl-worktrees/`, and its diff is applied back to your working tree when it finishes. Two limits are deliberate and worth knowing:

| Limit | What it means |
|---|---|
| Sub-agent edits reach your working tree with **no second y/n gate** | The `spawn` call itself is gated (an ordinary ask), and the child's diff is applied whole or not at all with plain `git apply` — never `--index` — so the parent's staging area is untouched and `git checkout` reverses it. On conflict nothing is written and the child's worktree is left in place at the reported path. |
| Isolation confines the **file tools**, not `bash` | `read`/`write`/`edit`/`glob`/`grep` descend from the worktree's root fd and cannot name their way out. The *kernel* write floor is process-wide and set once at startup, so a child's `bash` can `cd ..` and write to the parent's tree. This is cooperative isolation against accidental collision, **not adversarial containment**. Narrowing the floor per child is tracked as debt. |
| The main session's worktree (`hotl -w`) is the same shape | The session's file tools are rooted in `<repo>/.git/hotl-worktrees/<name>`, its `bash` starts there, and the process cwd — and so the floor and the `.git/hooks`/`.git/config` denies — stays the main checkout. Cooperative, like a child's. The worktree is locked to the session (`git worktree lock --reason "hotl <id> pid <n>"`); `hotl gc` removes only clean, merged, orphaned ones without asking. |

**`hotl acp` (protocol surface).** The connected client answers `session/request_permission` round-trips — it *is* the human-on-the-loop for that session, exactly like the console. A missing or malformed reply, or a client that hangs up, resolves to deny.

## Hooks

Two lanes, both owner-authored in `~/.config/hotl/config.toml` — hotl does not load configuration from the repository it runs in, so a repo cannot ship hooks or settings that change behavior:

- **In-process hooks** (`PreToolUse`/`PostToolUse`). A `PreToolUse` hook sees the whole call; a `PostToolUse` hook sees the first 2 KB of the result.
- **Shell-command hooks** — JSON over stdio, run under the sandbox floor with a 10 s timeout. A `pre_tool` hook that fails (a non-zero exit, no answer in time, cannot start, too much output) **blocks the call** and is never dropped; the engine's own 15 s limit on any `PreToolUse` hook blocks the same way. `on_failure = "allow"` on a `[[hook]]` entry restores skip-on-failure for that one hook, which is then dropped after three failures. Other events skip a failing hook and drop it after three failures. A `[[hook]]` entry that cannot be read, or names an unknown event, stops start-up. A hook can block, never grant.

## Data at rest

| Artifact | Location | Control |
|---|---|---|
| shell traces from the zsh plugin (`hotl -p --shell-trace`) | `$TMPDIR/hotl-trace.*`, `0600`, deleted on read | masked **before** they become a prompt item — the log masker's env-named values plus a token-shape pass (`sk-`, `gh?_`, `AKIA`, `xox?-`, JWT, `Bearer`, PEM) — so the model never sees the secret either; they ride the untrusted envelope (`<shell_trace trust="untrusted">`) and can never enter the system prompt, config or memory |
| session log (append-only JSONL, permanent by design) | `~/.local/share/hotl/sessions/` | secret masking at ingestion: values of secret-named env vars (`KEY`/`TOKEN`/`SECRET`/`PASSWORD`/`CREDENTIAL`/`AUTH`…, ≥ 8 chars) are replaced with `«masked:NAME»` — including their JSON-escaped forms — before bytes land |
| evicted oversized tool results | `<session>.blobs/` | same masking; files written `0600`; blob filenames sanitized against path injection |
| background job files (`cmd`, `pid`, `started`, `log`, `rc`) | `<session>.jobs/<id>/` | dir `0700`, files `0600`; `log` is written by the child process and is **not masked** — the completion notification's 8 KiB excerpt is masked like any log entry |

The log carries a hash chain: replay verifies each entry chains to its parent and warns if a log was edited or truncated after being written. A secrets audit flags older logs that still contain a *current* secret value (append-only means they can't be scrubbed — the remedy is rotation, and the tool says so).

Retention is explicit: `hotl gc` (with `--dry-run`) and a `[retention]` policy (`max_age_days` / `max_sessions`) prune whole sessions — log, blobs and job files together (plus any legacy shadow repo from before 0.26). The default is keep-everything; a configured policy also runs automatically at startup.

## `hotl watch`

A single-user tool on a single-user assumption. It runs `ps` (every user's process command lines) and `tmux capture-pane` (whatever is on screen); on a shared host these can surface other users' secrets (`mysql -pPASSWORD`, `--token=…`) and scrollback. All `ps`/`tmux` calls use argv arrays — no shell interpolation, so no command injection — making this local information disclosure inherent to a process dashboard, not an execution risk. Don't run it on a host where you shouldn't see other users' process arguments.

## Provider connections (TLS)

Provider connections use rustls with the root certificates built into hotl (the Mozilla list), never the operating system's store. `HOTL_CA_FILE` or `[network] ca_file` adds the certificates in one PEM file on top of that list, for a company proxy that re-signs HTTPS. Adding a root is a trust decision: whoever holds its key can read and change everything hotl sends to the model provider, the API key included. The file is read once and is owner-configured only (environment or `~/.config/hotl/config.toml`, never the repository). A file that cannot be read stops start-up rather than silently running without it. A certificate the server sends that no trusted root signed ends the request at once with `the server's certificate is not trusted`; hotl never turns certificate checks off. The setting reaches provider connections only; `web_fetch`, URL MCP servers and `hotl update` still trust the built-in list alone.

## Self-update

`hotl update` is the only thing that writes hotl's own binary, and only when you run it — there is no background check. It verifies the release archive's SHA-256 **in process before decompressing**, extracts only the executable (refusing absolute and `..` entry paths), runs `--version` on the result, and swaps by same-directory rename so a failure never leaves a partial binary.

**The checksum is integrity, not provenance.** It travels in the same document, from the same host, over the same TLS session as the archive: it catches a corrupted or truncated download, not a release someone replaced upstream. A signature made with a key that never touches CI is the control that would cover that, and it is not shipped — see the gaps below. This is the same trust the installer script, `cargo install`, and `nix profile install` already place in the upstream host, not less.

Installs owned by a package manager (cargo, Nix, Homebrew) and source builds are detected and refused with the right command instead — hotl never writes a binary another tool is tracking. **`security-enforced` builds refuse outright**: the published binaries are ordinary builds, so replacing one would silently drop the enforced posture the version banner advertises. A sandboxed child cannot reach the binary either, unless it happens to sit in the working directory or temp.

## Known gaps (planned, not shipped)

- **`egress = "off"` has no ask, and will not get one.** The confinement is at the kernel, with no proxy in the path to intercept a connection, so there is nothing to ask about. Documented as a limitation, not deferred as debt. (The `allowlist` ask shipped in 0.10 — see "Network egress" above.)
- **A detached job keeps the session's egress proxy settings in its environment and loses network when the session's proxy exits.** Under `[network] egress = "allowlist"` the shell is built with the proxy env; a `detach: true` job that outlives hotl keeps pointing at a proxy that is gone. Start long-lived servers with egress open, or restart them.
- **The egress ask does not cover stdio MCP servers.** They are spawned outside the floor, so the proxy never sees their traffic. Same non-goal as the read carve's. URL servers are covered: their connector makes the same checks `web_fetch` does, in-process.
- **The prompt cannot make a grant permanent.** By design (a durable grant reachable by one keypress inverts the threat model), but if the paste-a-line flow proves annoying in practice this is the thing to revisit.
- **Egress restriction is still opt-in.** The remaining blocker to flipping the default is evidence, not machinery; the gate is recorded in OPEN.md.
- **The read carve does not reach in-tree secrets.** `.env` and `config/secrets.yml` inside the working directory stay readable to `bash`, and cannot be carved without breaking the agent's actual job. This is a deliberate non-goal, not a deferral — with egress open by default, the approval prompt remains the exfiltration boundary for them.
- **The read carve does not reach MCP servers or `api_key_helper`.** Both are spawned outside the floor: installing an MCP server is the trust decision (first-use hash screen), and the key helper exists to reach a credential store.
- **Linux has no kernel deny for the execute-later paths under the workspace** (`.git/hooks`, `.github/workflows`, `.cargo`, `.hotl`, `.claude`), which macOS denies in the Seatbelt profile. On macOS the profile also refuses renaming or deleting the `.git` and `.github` folders themselves, so a command cannot move one aside, write a hook or workflow into the moved copy, and move it back. Landlock's rights union across ancestors, so expressing it would mean granting no write on the workspace root itself — measured on 6.8, that also denies creating any new file at the top of the tree and `.git/index.lock`. Linux relies on the permission-layer escalation alone here. hotl's own git calls do not run what such a write plants: they turn off the repo's hooks, fsmonitor, pager, external diff and the filters defined in `.git/config`, so the code runs only when you or a shell command start git yourself (apart from the moment between hotl's listing and its git call, the gap below). After every foreground shell command hotl compares the size, change time and contents (a digest for a file over 1 MB, read through a symlink) of `.git/config`, `.git/config.worktree` and each file in `.git/hooks` with what they were before it ran, so a change that keeps the size and puts the old time back is still seen. A file that `.git/config` includes is not checked. When one changed, the result ends with `[notice] this command changed <file>. hotl's own git calls ignore repo hooks and config-run programs; git commands you run yourself will use them.` and the call is shown to you with the same ⚑ notice a protected write gets. The command is not stopped: this tells you after the fact, it does not prevent the write. Background jobs (`background: true` or `detach: true`) are not checked.
- **A repo filter added in the moment before one of hotl's git calls can still run once.** hotl reads the repo's filter names with one git process and then starts the git command it wanted with each of those names turned off. A filter added to `.git/config` (or a file it includes) after the list is read and before the second git reads its config is not on the list, so it runs, outside the sandbox. Nothing in git lets hotl turn off every filter without naming it or hand the second git the exact config the first one read, so this cannot be closed without running hotl's own git calls under the sandbox. The two processes start back to back, so the window is the few milliseconds between them; to use it a command has to keep rewriting `.git/config` while hotl works, which the macOS profile refuses. On Linux and Windows it is open: a background job that adds and removes a filter in a loop gets a try at each of hotl's git calls (about ten per sub-agent worktree).
- **The credential read-deny is `$HOME`-relative and path-shaped.** A credential store somewhere else (a custom `AWS_CONFIG_FILE`, a keyring daemon, a mounted secret) is not covered, and neither is the container-credential path class.
- **Native tool output is not sanitized.** bash/read results enter context verbatim; only MCP output passes the sanitizer chokepoint. Post-edit diagnostics output is closing-delimiter defanged (so it cannot forge its own envelope's end) but is not otherwise sanitized or byte-capped, so this gap stands for it too. The system prompt instructs the model to treat tool results as data — an instruction, not an enforcement.
- **`web_fetch`'s name check does not cover a proxy, and a name can change between asks.** With `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` set for hotl's process, the proxy looks up the name and hotl never sees the address. Without a proxy the check runs on the addresses the connection actually uses, so a name cannot pass the check with one answer and connect with another. There is no list of internal names `web_fetch` may reach; an internal site is reached by its address (a protected ask) or through `bash`.
- **The egress proxy credential is not cryptographic.** It separates local processes within one session; it is visible to anything running as the same user, since it rides the child's environment. It is not a defense against that user.
- **A background sub-agent shares the parent's egress proxy credential for its life.** It runs in the same process under the same `[network]` policy, so the credential it carries is the parent's; stopping the child does not rotate it.
- **The permission pipeline has no AST or LLM inspectors.** Command scanning is heuristic (shell-operator detection), not tree-sitter-based; there are no LLM judges voting on calls.
- **No third-party extension trust screens.** Moot today — hooks and settings load only from owner config, never from the repo — but required before any repo-supplied or third-party extension lane ships.
- **Release artifacts are not signed.** `hotl update` verifies a SHA-256 that ships alongside the archive, which is integrity against corruption, not provenance. Closing it means a minisign key held offline and its public half compiled in — and it should raise the installer script at the same time, since signing only the updater hardens the one path that isn't the documented install.
- **Token-shape masking is a prefix list, not a classifier.** A shell trace's `sk-`/`ghp_`/`AKIA`/`xox`/JWT/`Bearer`/PEM shapes are blanked; an unprefixed secret printed to the terminal reaches the model like any other output. The env-named masker still covers anything your shell exports under a secret-shaped name.
- **Browser/WASM profile does not exist** and has no kernel sandbox story yet; it will not ship without compensating controls.

## Standing rules

- Tool descriptions must not promise protections the executor doesn't implement — tested as an invariant.
- Supply chain: pinned deps; SHA-pinned remote installs default ON; lifecycle-script allowlists.
- No telemetry. Secret-scrubbing in logs stays. Crash dumps are local, secret-scrubbed, and only ever shared manually by the user; there is no update check — `hotl update` reaches the network only when you run it.

## Reporting a vulnerability

GitHub private security advisories on the repo, or email the owner (address in the repo README). Coordinated disclosure, 90-day default window. Report before publishing; good-faith research against your own installation is welcome.
