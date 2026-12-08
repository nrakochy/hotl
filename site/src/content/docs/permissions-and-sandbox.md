---
title: 'Permissions & the sandbox — what the guardrails do'
description: What hotl's permission gate, protected paths, allow-rules, and kernel sandbox actually protect — and what they deliberately do not.
---

The *why* behind hotl's safety model: what the y/N gate, protected paths, allow-rules, and the kernel sandbox actually protect — and, just as important, what they do **not**. For exact syntax see [configuration.md](../configuration/); for a first run see [quickstart.md](../quickstart/). Opinions here are marked as such.

## The one control that matters: you choose when to approve

Permissions have **two independent axes**. The *mode* says how a call is
handled; *plan mode* says what posture you're in. Both route through the same
evaluation pipeline, and deny rules and the protected-path floor apply
identically no matter where you set them.

### The mode: how a call is handled

**`bypass` (the default): tool calls run without asking — and never block on
a prompt.** The floor still holds, but it *notifies* instead of asking:
`bash` runs inside the kernel sandbox; a write to an execute-later path (git
hooks, Makefiles, shell rc, agent-instruction files) inside the session root
runs with a loud **⚑ notice** in the transcript and a running `⚑ flags: N`
chip on the status line; a read outside the session root runs with the same
notice; a **write outside the session root is refused** with a notice, no
prompt — mirroring the kernel sandbox, which already lets `bash` read outside
the working directory and denies it writes there. Writes into hotl's own
config/data dirs and fetches of cloud-metadata addresses are refused with a
notice too. Deny rules still refuse outright and every silenced prompt appears
in the transcript. Two prompts survive
in bypass, deliberately: the **first-use trust screen** for an MCP or
retrieval server (a recorded, once-per-binary grant — auto-trusting a changed
server binary would be a supply-chain hole) and **`bash` when the kernel
sandbox isn't live** (kernel enforcement is what substitutes for prompting).
It's named for what it does to the gate — it bypasses it — because that's a
trust decision, not a convenience.

Absolute paths that resolve under the session root count as *inside* it — in
every mode, not just bypass — so a model spelling an in-session path
absolutely no longer trips the "outside the working directory" ask.

**`ask`: every mutating or executing call asks y/N first** — set
`[permissions] mode = "ask"` (or `HOTL_PERMISSIONS=ask`) if you want the human
on every loop. When there's no human — headless `-p`, sub-agents, a timed-out
interactive prompt — an ask becomes an automatic **no**, in every mode.

**`dontask`: never wait for input.** Anything that would normally prompt is
denied instead of asked — allow-rules and read-only tools still run, but
nothing pauses for a human who isn't there. This is the right posture for CI:
a script that hits an unapproved action should fail loudly, not hang waiting
on a prompt nobody will answer.

`dontask` is strictly stricter than `ask` — it only ever *denies more* than
the default pipeline would, never less — so a `security-enforced` build (which
forces `bypass` back to `ask`) leaves it alone.

> `auto` was the old name for `bypass`. It still parses, in config files and
> in session logs, and always will.

### Plan mode: the other axis

**`plan` puts `write` and `edit` on the same footing as a protected path:
always ask, never auto.** Everything else — `bash`, MCP servers, `web_fetch`,
`web_search` — takes the mode exactly as it would without plan on. So the
agent can shell out, hit your issue tracker, and read a docs page while it
works out what to propose, and still stops before it changes a file.

**The model is told, and it cannot see the edit tools.** Turning plan on
drops `write` and `edit` from the tool list the model is offered and appends
one reminder to the transcript saying what is unavailable and what a finished
plan looks like — numbered steps naming the files to change and the command
that verifies each. Turning plan off restores both tools and says so. The
switch itself takes effect at once; the reminder waits until the model's
current reply and any tool calls it is running have finished, so it never
sits between a tool call and its result. Turning plan on and back off before
then sends no reminder at all. A
session that *starts* in plan (`--plan`, `HOTL_PLAN`, `[permissions] plan`,
ACP `session/new`) carries the same reminder in its opening context. Before
this the overlay was silent: the model was offered tools it would then be
refused, and spent turns discovering the wall.

**`present_plan` is how a plan reaches you.** Plan mode adds one tool the
ordinary roster does not carry: `present_plan`, which takes a summary and the
steps and hands them over as a card in the TUI (or a `plan_presented` frame
over `--json`, and over ACP to a client that turned on hotl's extras). It is the only channel from thinking to a plan you
see — prose in the transcript is not a plan — and the steps it carries become
the session's todo list and its plan artifact in the same move. The tool's
reply tells the model to stop and wait for you.

In the TUI, with an empty input, `Tab` moves to the card, and then it takes
two keys: `a` approves — plan mode turns off and the model is told to
implement the plan one step at a time, verifying each — and `r` dismisses the
card so you can say what to change. Without `Tab` both are ordinary letters,
so a reply such as `add tests too` is typed, not taken as an answer. Sending
a message answers the card too; a revision is just the next thing you send. ACP clients
approve by setting the `plan` option to `false` with `session/set_config_option`.

Headless `-p --plan` prints the summary and the numbered steps to stdout and
exits 0 — and exits **3**, naming the paths, if the worktree changed anyway.
Outside a git repo there is nothing to compare against, and hotl says so
rather than claiming a clean tree.

Toggle it with `/plan` (or `/plan on` / `/plan off`), or start a planning
prompt with `/plan <task>`. Other ways: `--plan` on the command line, `[permissions] plan = true`, `HOTL_PLAN=1`, or the `plan` option of
`session/set_config_option` over ACP. It composes with whichever mode you're in:

| | `ask` | `bypass` | `dontask` |
|---|---|---|---|
| **plan off** | prompt per mutating call | run without prompting | allow-rule or refuse |
| **plan on** | same as `ask` | shell and network run freely, **file edits stop and ask** | **file edits refused** (no one to say yes) |

The toggle is a durable log entry, so `hotl resume` restores both axes as you
left them. An `[[allow]]` rule on `write` or `edit` cannot auto-approve while
plan is on — plan's floor sits above the allow tiers, the one thing it keeps
from the days when it was a hard block.

**Plan mode is a posture, not a boundary.** It is not a guarantee that your
tree is untouched: `bash` follows the mode, so under plan+`bypass` a shell
redirect (`printf … > src/main.rs`) changes a file without ever touching the
`write` tool. What plan buys you is that the agent's *natural* path to a
mutation stops for a human first, and that a shell doing it instead is
conspicuous in the transcript. If you need something genuinely unable to
mutate, that's `dontask` with no allow-rules — not plan.

> `/mode plan` was valid before plan became its own axis. It now points you at
> `/plan`, and a session log or config carrying `mode = "plan"` turns the
> overlay on rather than reading as a typo.

Admins who need `ask` guaranteed compile with `--features security-enforced`:
that build ignores the mode key entirely (honestly: it's organizational
control, not DRM — a user with a toolchain can build a permissive binary).
Admins can also pre-approve known tools machine-wide in
`/etc/hotl/preapproved.toml` — same `[[allow]]`/`[[deny]]` syntax as your
config, plus `lock_user_allows = true` to make theirs the only allow tier.
hotl refuses that file unless it is root-owned and not group/world-writable,
and a refused file stops hotl before it starts, since its deny rules would be
missing. `HOTL_PREAPPROVED` cannot replace that file, only add one where
there is none ([configuration.md](../configuration/#admin-preapproved-rules)).

Your `[[allow]]` and `[[deny]]` rules in `config.toml` load separately, so a
mistake in one cannot switch off the other. If `[[deny]]` cannot be read (say
`path_prefix = 5` where a path belongs), hotl does not start: a deny rule that
is not loaded blocks nothing. If `[[allow]]` cannot be read, hotl starts with
a warning, no allow rule is in force, and every `[[deny]]` rule still applies.
`hotl doctor` shows the first as a `FAIL` row and the second as a warning.

Everything else below exists to make that gate trustworthy: to keep an approved action from doing more than you thought, and to give you a way back if you approve something you shouldn't have.

### `ask_user` is not a permission gate

The `ask_user` tool ([configuration.md](../configuration/#built-in-tools)) puts a structured multiple-choice question to you — a header, a prompt, 2–4 options, plus free text. It looks like another y/N moment but it isn't one: **it never authorizes a tool call.** The answer becomes a plain-text tool result, the same shape a `read` returns, and nothing about that text can grant permission for a later mutating call — a model cannot launder an edit or a shell command through a question. That's also why its own permission is `None` and it runs under plan mode: answering a question changes nothing on disk. Like an ordinary ask, a question with no human to answer it — headless `-p`, JSON mode, a sub-agent — never hangs: it resolves immediately to a documented "no human available" default the model can act on.

### Approved work runs concurrently where that's safe

Within one model turn the agent often issues several tool calls at once. hotl runs the read-only ones concurrently — a batch of five file reads doesn't queue behind itself — while anything that mutates or executes (`bash`, `write`, `edit`) runs strictly one at a time, in source order, and never overlaps with anything else. Permission asks are unaffected: every approval is still presented to you one at a time, before the calls it gates run. Sub-agents (`spawn`) count as overlap-safe too: each child runs in its own isolated session, so several approved sub-agents work side by side. Concurrency never changes *what* is allowed — only how long the allowed work takes.

A sub-agent started with `background: true` runs under exactly the same envelope as a blocking one: the same forced `dontask`, the same rules, the same floor, the same ask (with ` (background)` appended, so an allow rule for `spawn` covers both). Two things are stricter. A child whose tools can edit the working tree is refused in the background unless it has its own worktree — the parent keeps working in that tree, and the lifetime lock that serializes mutating children only ever protected them from *each other*. And depth never widens: `[agents] max_depth` (default 1) decides whether a child carries `spawn` at all, and a nested child is forced `dontask` like its parent, never `bypass`.

## The sandbox floor: mostly write-confinement, *not* a security wall

When you approve a `bash` command, it runs inside a kernel sandbox (Seatbelt on macOS, Landlock on Linux; **not yet on native Windows** — see below) that confines **writes** to your working directory, the temp dir, `/dev`, and any extra directories you list in [`[sandbox].writable`](../configuration/#sandbox-write-floor-sandbox). A command can't scribble over files elsewhere on disk.

Since 0.10 it also denies a small, fixed set of **reads** — see [the read carve](#the-read-carve) below. Read this part carefully, because it is the most misunderstood thing about hotl:

> **The sandbox still does not stop a command from reading most of your files, or from using the network.** Two carves aside, reads are open and egress is open, on purpose — the agent legitimately reads your whole tree and fetches dependencies. An approved command cannot read `~/.ssh/id_rsa` any more, but it *can* read a `.env` in your project and send it anywhere.

The sandbox stops the agent **tampering with your filesystem outside the project**, and keeps a short list of credential paths out of its reach. It is **not** a data-loss or exfiltration boundary. The thing standing between the agent and your secrets is *your approval of each command* — not the sandbox. So when a command asks to run, read what it actually does. A plausible "run the tests" command that also `curl`s somewhere will exfiltrate freely once you say yes.

### The read carve

Three tiers are denied to every sandboxed child — the `bash` tool, `grep`'s ripgrep, post-edit diagnostic commands, and your shell hooks alike. Three of those four never show you a prompt, which is why the config lever exists.

| Tier | What | Liftable? |
|---|---|---|
| **A** | hotl's own config dir (`~/.config/hotl`) and data dir (`~/.local/share/hotl`) | **never** |
| **B** | `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.config/op`, `~/.gnupg/private-keys-v1.d`; `.netrc` / `.npmrc` / `.pypirc` / `.dockercfg` in `$HOME`; and the files `~/.git-credentials`, `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml`, `~/.cargo/credentials`, `~/.terraform.d/credentials.tfrc.json` | yes, two ways |
| **C** | directories your own `[[deny]]` rules name | **never** (the rule is a "never") |

Tiers B and C point in opposite directions and neither replaces the other: `[sandbox].readable` *subtracts* from B, and your deny rules *add* C.

Tier A is the important one and the reason there is no override: the session token under the data dir is what drives hotl's own control socket. A sandboxed `bash` runs as *you*, so file permissions do not stop it reading that token — and a command that reads it can approve its own future tool calls. The config dir holds your allow-rules, hooks, and `api_key_helper` for the same reason. The `read`, `write` and `edit` tools refuse those paths outright too, in every mode, with no prompt that unlocks them; `read` and `edit` check the file they actually opened, so a hard link or a symlink swapped at the last moment does not get past it — which does mean the agent can't read your `config.toml` for you either. The one thing written under the data dir on the agent's behalf is the project memory file, and hotl itself writes it, only after your yes to `/remember` or to the `remember` tool's ask; no tool can.

Tier B is the ordinary credential class. **This does not break agent-run `git push` if your keys are in `ssh-agent`** — the agent socket stays reachable, and `ssh` never opens a key file in that case. It *does* break when no agent is loaded, when your cloud session isn't cached, for a private-registry `npm install`, and for commands that read their own login file: `gh`, `kubectl`, `docker push`, `cargo publish`, `terraform`. Only the private keys under `~/.gnupg` are blocked, so signing commits through `gpg-agent` keeps working. Two ways out:

```toml
[sandbox]
readable = ["~/.aws"]   # standing; needs a session restart
```

An entry that is a credential directory lifts all of it. An entry inside one, such as `~/.ssh/known_hosts`, lifts only that file or folder; the keys beside it stay unreadable. An entry that overlaps a `[[deny]]` rule's path is not lifted. A `[sandbox].writable` file inside a credential directory is readable as well as writable, and start-up says so.

…or press **`s`** instead of `y` at a `bash` ask, which lifts Tier B for **that one command only**. The `s` option appears only where it would do something. Once config has lifted the tier, every ask says `reads:open`; the hardened default stays silent.

**Tier C is your own deny rules, enforced at the kernel too.** A `[[deny]]` over
a path used to govern only hotl's own file tools — it stopped
`read {"path": "/Volumes/secrets/k"}` and did nothing at all about
`bash {"command": "cat /Volumes/secrets/k"}`. You wrote down an intent and half
of it was enforced. Now a deny rule that names a real directory becomes a kernel
read-deny as well:

```toml
[[deny]]
tool = "read"
path_prefix = "/Volumes/secrets"   # or "~/Documents/tax"
```

It is unliftable on purpose: a deny rule is a "never" in-process, so a kernel
twin that `s` could lift would be the drift this closes.

**Not every deny rule can reach the kernel, and hotl tells you which.** The
kernel sees paths, not command names or match patterns, so three shapes stay
in-process only:

- `path_prefix = ".ssh/"` — a *floating* prefix, matching at any depth. Expressing that at the kernel would mean enumerating every `.ssh` on the disk at startup and missing any created later, so hotl reports it instead of approximating. Write `path_prefix = "~/.ssh"` to cover shell commands too.
- `[[deny]] tool = "bash" prefix = "curl "` — a command name has no kernel expression, and never will.
- a path that does not exist yet — nothing to deny; it starts reaching the kernel once it exists.

Each of those is still enforced in full for `read`/`write`/`edit`/`glob`/`grep`.
`hotl doctor` lists them under `not reaching shell commands`, with the form to
write instead, and names the rule behind every path it *does* deny. `[[allow]]`
rules never move the kernel floor in either direction.

**`grep` and `glob` leave out what a deny rule covers.** A deny rule on the
`path` you search stops the search, and the results are checked too: `grep`
drops every match in a file that a `[[deny]]` path rule for `grep` or `read`
covers, so `grep TOKEN` over the whole project no longer prints the lines of
a `.env` that `read` may not open. `glob` drops every file a `[[deny]]` path
rule for `glob` covers, and does not walk into a folder such a rule covers.
When a deny rule covers any part of what you searched, the result ends with
`(a deny rule covers part of this search; files it covers are never shown)`,
whether or not anything there matched. The line depends only on your rules
and the `path` searched, never on what the covered files hold. `grep` still
reads a covered file when the kernel sandbox does not block it (a relative
`path_prefix`, or no sandbox); only its results are dropped. Only the lines
`grep` will show count toward its 50 KB output cap: lines from covered files
are dropped as ripgrep prints them and are never counted or kept. One limit
remains, about time rather than any one match: a search that runs past 20
seconds stops and says so, and a large covered file makes a search slower in
the same way any large file does.

**A `bash` deny rule is a filter on spelling.** [[deny]] bash rules stop the plain spelling of a command. A script file, an interpreter one-liner (python -c, awk) or a copied binary gets past them. The kernel sandbox and [network] limits are the boundary.
The rule does catch plain respellings (`c\url`, `/usr/bin/curl`, `env curl`,
`find . -exec curl`, a redirection in front such as `>/dev/null curl`, a quote hidden in a comment or here-document, including a here-document word in quotes or one that holds a space or `;`), and while one is set a command named by a wildcard
(`/usr/bin/cur?`) or holding a brace list (`{curl,x}`), or with a quote or here-document that is never closed (in the command itself or in the command given to `sh -c`, `bash -c` or `eval`), or a `<<` inside `(( ))`, or a shell started inside a shell inside a shell, is refused. A quoted argument to any other command (`timeout 5 git commit -m "don't break"`) is plain text and is not refused for its quotes; see
[deny rules](../configuration/#deny-rules-deny).

**It denies contents, not existence.** `ls ~` and `ls -la ~` keep working — the carve blocks reading file data, not `stat`. One honest platform difference: on Linux `ls ~/.ssh` still lists filenames (Landlock has no sub-path carve-out, so the parent's directory-listing right is hierarchical) where macOS hides them. File contents are denied on both.

*(Opinion:* with the default open egress, the honest rule is: don't run hotl against secrets you wouldn't paste into a terminal command yourself — or close the door: see the next section.*)*

On hosts with no sandbox mechanism (older Linux kernels), or with `HOTL_SANDBOX=off` or `[behavior] sandbox = false` in `config.toml`, the floor is simply absent — every `bash` ask is marked `UNSANDBOXED`, and allow-rules for `bash` stop working. When the floor is switched off, the mark names what switched it off: `UNSANDBOXED(by HOTL_SANDBOX=off)` or `UNSANDBOXED(by [behavior] sandbox = false)`, and `hotl doctor` says the same. The variable wins over the config key: with `HOTL_SANDBOX` set to any value, `sandbox = false` is ignored. The gate still holds; the confinement doesn't.

The floor is the checkout you ran `hotl` in, fixed at startup. A session started with `hotl -w` ([sessions.md](../sessions/#worktrees)) works in a worktree *under* that checkout's `.git/`, so the floor is unchanged: the file tools (`read`/`write`/`edit`/`glob`/`grep`) are rooted in the worktree and cannot name their way out of it, while `bash` starts there but can still `cd` back into the main tree — the same cooperative isolation sub-agent worktrees have.

### `sandboxed:` means it was proven, not that it was configured

At startup hotl spawns one throwaway sandboxed process that tries to write a file outside the confinement, and only reports the floor as enforced if that write **fails**. Until this check existed, "enforced" meant "the sandbox binary is on disk" — and since that single answer is what lets `bash` allow-rules auto-approve without asking you, a profile that failed to apply for any reason meant *unconfined* commands being auto-approved silently. Now a host that can't demonstrate confinement degrades loudly instead of claiming it.

It costs one process spawn per session, capped at two seconds. The probe file is uniquely named and deleted on every path, including the one where it leaks. If neither `/var/tmp` nor `$HOME` is writable, point `HOTL_SANDBOX_PROBE_DIR` at somewhere that is — outside your working directory, outside `TMPDIR`, and outside every `[sandbox].writable` entry, or it proves nothing.

### Running in a container or CI (`container-sandbox`)

A headless run has nobody to answer an ask. So on a host where the kernel sandbox cannot start (Linux kernels older than 6.2, some container runtimes, native Windows), a headless hotl refuses every shell command, and says so on stderr at start.

If hotl is running inside a disposable container, you can tell it the container is the sandbox:

```sh
HOTL_SANDBOX=container-sandbox HOTL_PERMISSIONS=bypass hotl -p "..."
# or
hotl -p "..." --sandbox container-sandbox
```

In this state hotl applies no kernel sandbox of its own and shell commands can write anywhere in the container. The `write` and `edit` tools may also reach outside the working folder, with a notice; hotl's own config and data folders stay refused for them. That includes hotl's own config and session files. The choice is made when hotl starts and lasts until it exits; reloading config does not change it. It only works in bypass mode, it cannot be set from `config.toml`, and it cannot be combined with a `[network]` egress restriction.

A container protects the machine outside it. It does not protect what you mount into it, the secrets inside it, or the network. Do not use this on your own machine. [SECURITY.md](https://github.com/nrakochy/hotl/blob/master/docs/SECURITY.md) has the full list.

### Widening the floor deliberately (`[sandbox].writable`)

Some tools keep their caches outside the workspace — bazel writes `~/Library/Caches/bazel` and `~/.bazel_disk_cache`, ccache has `~/.ccache` — and the default floor refuses those writes. `[sandbox].writable` in `config.toml` re-allows the directories you name, for everything that runs under the floor: `bash`, `grep`, post-edit diagnostics, and shell hooks. An entry can also name one file, such as `~/.ssh/known_hosts`: commands may then change what is in that file, and nothing else in its folder. They cannot delete it, rename it, or create files beside it, so a tool that saves by writing a new copy and renaming it over the old one (`sed -i`, `ssh-keygen -R`) needs the folder listed instead. An entry that does not exist yet must end in `/` to be created as a directory; without the `/` it is skipped with a warning. Full syntax and validation rules: [configuration.md](../configuration/#sandbox-write-floor-sandbox).

The widening cannot be turned against hotl itself: an entry that would expose hotl's own config dir (allow-rules, hooks, the `api_key_helper` command) or data dir (session logs, snapshots) is refused with a warning — which is also why `~` and `/` can never be made writable, since they contain the config dir. Refusal is per-entry; the rest of the list still applies. The startup probe picks its target outside the widened set, so `sandboxed:` still means *proven* — including your extra directories. By default the widening applies only to spawned processes; the `write`/`edit` file tools follow it only if you additionally set `file_tools = "writable"` (next section).

### What each platform can and can't confine

The floor is real on both platforms, but they are not equivalent, and the differences are worth knowing before you rely on one:

- **Native Windows has no enforced floor yet.** hotl builds, runs and is tested there, but its write floor is written and uncertified, so `probe()` reports unavailable and Windows behaves exactly like the sub-6.2 Linux case below: every `bash` call is individually approved, every ask carries the `UNSANDBOXED` banner, and `bash` allow-rules never auto-approve. Reading, searching and editing files are unaffected — a turn that only reads and edits prompts you zero times. **WSL2 is the confined Windows path**, and gets the full Landlock floor. Two things about the designed Windows floor will not change when it is certified: the read carve is **absent** there rather than partial (the mechanism narrows only the *write* access check), and egress is permanently unenforced. [SECURITY.md](https://github.com/nrakochy/hotl/blob/master/docs/SECURITY.md#native-windows) has the full statement.
- **Linux needs kernel ≥ 6.2** for the full floor. Below that (RHEL 9's 5.14, Ubuntu 22.04's 5.15) Landlock exists but lacks the *truncate* right, so an approved command can still zero a file anywhere on the host. hotl refuses to certify that as enforced: those kernels lose `bash` auto-allow unless you set `HOTL_SANDBOX=best-effort`, which accepts the partial floor, labels every ask `sandboxed:landlock(partial)`, and prints a warning at start that a command can empty files outside the working folder. Landlock's network confinement separately needs ≥ 6.7.
- **Unix-domain sockets are a network operation, not a file write**, so the write floor never covered them. On macOS the container-daemon socket class (`docker.sock`, `podman.sock`, `containerd`, `crio`) is denied by default — reaching the Docker API is a complete escape, since it can mount the host root — and `HOTL_UNIX_SOCKETS=open` opts back in, marked `unix:open` in every ask. `ssh-agent`/`gpg-agent` stay reachable so `git push` over SSH keeps working. **On Linux the sandbox cannot block these sockets**: Landlock has no rule covering a connect to a pathname socket at any ABI. So on Linux hotl looks for one you can open for writing: `/var/run/docker.sock`, `/run/docker.sock`, `/run/podman/podman.sock`, `/run/containerd/containerd.sock`, `/run/crio/crio.sock`, `$XDG_RUNTIME_DIR/podman/podman.sock`, `$XDG_RUNTIME_DIR/docker.sock`, the per-user sockets `~/.docker/desktop/docker.sock` (Docker Desktop), `~/.docker/run/docker.sock`, `~/.rd/docker.sock` (Rancher Desktop), `~/.colima/default/docker.sock` and `~/.config/colima/default/docker.sock` (colima), `~/.lima/docker/sock/docker.sock` (lima), `~/.local/share/containers/podman/machine/podman.sock` (podman machine), and the path in `DOCKER_HOST` or podman's `CONTAINER_HOST` when it starts with `unix://`. Not detected: a socket named only in a docker context (`docker context use`, `~/.docker/contexts`), a colima or lima instance with a name other than the default, a daemon reached over TCP or SSH (`tcp://`, `ssh://`), a socket at any other path, and a daemon started after hotl, since the check runs once per process. If it finds one, it prints a warning at start, every ask says `unix:daemon-reachable`, and shell commands ask first in every mode, `bypass` included; allow rules for `bash` stop applying and a headless run refuses shell commands. `hotl doctor` shows what it found in its `container socket:` row. Leave the socket's group to clear it, or set `HOTL_UNIX_SOCKETS=open` to accept the risk: shell commands go back to the usual rules and every ask says `unix:open`.
- **The `.git` carve-out is macOS-only.** On macOS the floor denies writes to `.git/hooks/` and `.git/config` even though both sit inside your working directory, so a command hotl ran — including one from a sub-agent working in its own git worktree — can commit but cannot install a hook or set `core.pager`/`core.fsmonitor`/`core.hooksPath` to run something later. The floor also refuses renaming or deleting the `.git` and `.github` folders themselves, so a command cannot move one aside, write a hook or workflow into it, and move it back. **On Linux neither is denied**: Landlock rights union across ancestors, so carving a path back out of the working-directory grant would mean not granting the working directory at all — which measurably breaks creating any new file at its top. Linux keeps only the permission-layer escalation (the write still prompts, or notices loudly under `bypass`); the kernel is not a second line there. After a shell command in the foreground, hotl also checks whether `.git/config`, `.git/config.worktree` or any file in `.git/hooks` changed, comparing their contents, not only their size and time. If one did, the result ends with a `[notice] this command changed …` line and you see the same ⚑ notice a protected write gets. The command has already run by then; the notice tells you, it does not stop it. Background jobs are not checked. Same statement, same reason, as the read carve above.
- **macOS also denies Apple Events** from a confined command, because `osascript -e 'tell application "Terminal" to do script …'` runs its payload in a process that isn't a descendant of the sandbox — an escape that never touches disk. Plain AppleScript still runs; only the cross-application send is refused. `HOTL_MACOS_AUTOMATION=allow` restores Xcode/Simulator flows that drive tools this way, marked `automation:allow`.

`hotl doctor` puts the gaps that apply to your machine in one table, `not covered · what this sandbox does not cover on this system`: writes to `.git/hooks`, `.git/config`, `.github/workflows`, `.cargo`, `.hotl` and `.claude` (on Linux and Windows), a container socket you can open, UDP when the system call filter could not be set up, any host on the proxy's port under a Linux allowlist, and hard links on a system where hotl has not tested them. With no kernel sandbox the table has one row saying so. The first `bash` ask of a session shows the same list in one line, for example `not covered by the sandbox here: protected sub-paths, UDP (hotl doctor says more)`; later asks leave it out. Above that table, `hotl doctor` prints a `posture` section with every security setting hotl read from the environment at start (`HOTL_SANDBOX`, `HOTL_UNIX_SOCKETS`, `HOTL_MACOS_AUTOMATION`, `HOTL_PROXY_AUTH`, `HOTL_WEB_ALLOW_METADATA`, `HOTL_SCRUB_ENV`, `HOTL_SCRUB_ENV_STRICT`, `HOTL_FSGUARD_FORCE_DESCEND`) and the names in `[sandbox] pass_env`. hotl reads these once when it starts. `HOTL_SCRUB_ENV_STRICT=0`, `HOTL_PROXY_AUTH=off` and `HOTL_WEB_ALLOW_METADATA=1` each also print a warning line at start, since each turns a protection off.

### Secret-looking variables don't reach the commands you approve

Child processes used to inherit hotl's whole environment, so `ANTHROPIC_API_KEY` or `GITHUB_TOKEN` was one `env` away from any auto-approved `bash` call. Now two kinds of variable are removed from every child — `bash`, `grep`'s ripgrep, post-edit checks, your shell hooks and MCP servers alike:

- **Provider keys** (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_ADMIN_KEY`, `OPENAI_API_KEY`, `HOTL_API_KEY_HELPER`). Always.
- **Anything that looks secret**: a name containing `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `AUTH`, with a value of at least 8 characters. `SSH_AUTH_SOCK` is kept, so `git push` over SSH works, and `XAUTHORITY` is kept, so a window program started from `bash` on Linux still opens. The test goes by name, so a variable that only holds a path can be hidden too when its name contains one of those words (`GNOME_KEYRING_CONTROL`, `CARGO_PKG_AUTHORS`); list it under `[sandbox] pass_env` if a command needs it.

At start-up hotl names what it hid, once, and never the values:

```
hotl: 3 secret-looking variables are hidden from shell commands (AWS_SECRET_ACCESS_KEY, GITHUB_TOKEN, NPM_TOKEN). List a name under [sandbox] pass_env to pass it.
```

This breaks `gh`, `cargo publish` and `npm publish` until you pass their token by name:

```toml
[sandbox]
pass_env = ["GITHUB_TOKEN", "CARGO_REGISTRY_TOKEN"]
```

A provider key listed there is still removed. `hotl doctor` lists the hidden names. Add more names with `HOTL_SCRUB_ENV=A,B,C`. `HOTL_SCRUB_ENV_STRICT=0` goes back to the old behaviour for one run (only provider keys and `HOTL_SCRUB_ENV` names are removed); `HOTL_SCRUB_ENV_STRICT=1` is the default.

### Secrets in the session log

Before a session log line is written, hotl replaces the value of every environment variable whose name looks like a secret with `«masked:NAME»`. A name looks like a secret when it contains `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `AUTH`. Some names match that test but hold no secret, and are left alone: `SSH_AUTH_SOCK`, `XAUTHORITY`, `PASSWORD_STORE_DIR`, `GPG_AGENT_INFO`, any name starting with `GIT_AUTHOR_` or `GIT_COMMITTER_`, a name whose only match is `AUTH` in `AUTHOR` or `KEY` in `KEYBOARD`, `KEYMAP` or `MONKEY`, and any name ending in `_SOCK`, `_DIR` or `_PATH`. Values shorter than eight characters are never masked, and neither is a value that is part of a word the log itself uses, such as `tool_use`.

Only text is masked: field names, numbers and the line's own id and time are never changed, so a secret that happens to equal a field name or a run of digits cannot damage the log. Text that starts like a private key (`-----BEGIN`) with no end marker is masked to its end only when a long run of key characters follows; a mention of `-----BEGIN` in prose is kept. Logs written before this change are not rewritten.

### External agents run under the same floor

An external sub-agent (`backend: acp`, see [agents.md](../agents/#external-agents-over-acp-backend-acp)) is started the way `bash` runs a command: under the same floor, in the child's working directory, with hotl's provider keys stripped from its environment like any other sub-process. Its def's `state_dirs:` is the only widening — the agent's own home state, such as `~/.gemini` — and a credential directory is refused there. hotl's rules answer what the agent asks permission for; the floor bounds what it does without asking.

## Opting out of open egress

`[network].egress` in `config.toml` closes the door the previous section describes as open. Set it to `"off"` and an approved command can reach only your own machine — loopback and unix-domain sockets; the kernel refuses everything else. Set it to `"allowlist"` and you add whatever hosts the agent needs beyond the ones hotl already ships:

```toml
[network]
egress = "allowlist"
allow = ["internal.example.com", "*.corp.example.com"]
```

Allowed hosts are reached through a small local proxy, so `cargo fetch` and `git pull` keep working while a `curl` to anywhere else gets a 403 that tells the model exactly which control refused it (`hotl egress: "HOST" is not in [network].allow`). Tools that ignore the proxy environment don't get around anything — they hit the kernel's loopback-only wall and fail. Every bash ask shows the active state: `net:off` or `net:allow(N)`.

The allowlist checks host names, not what sits behind them. An allowed CDN host can front for other sites on the same CDN, so list a shared CDN host only if you accept that. hotl prints a warning saying so at start whenever an allowlist is set.

On Linux there are two more things to know. First, hotl also blocks UDP for every shell command under `off` and `allowlist`: a command can open plain TCP connections and local unix sockets, but not UDP (so it cannot look up names itself, use HTTP/3, or tunnel data through DNS). If this host cannot apply that block, the label reads `net:off(tcp-only)` and `hotl doctor` says why. Second, the allowlist cannot tell hosts apart at the kernel, only ports: a command that skips the proxy can still reach *any* host on the proxy's port number. The label reads `net:allow(N,any-host-on-proxy-port)` and hotl prints a warning at start so you know.

### An allowlist doesn't start empty

Until 0.10 it did, which is the real reason nobody ran `allowlist`: the first ten minutes of any session were a wall of 403s from package registries. An allowlist now starts from a **starter list** hotl ships — the registries, their CDNs, and the forges a build reaches without anyone deciding to reach them — and your `allow` entries are added to it. `hotl doctor` prints the effective list with both sources; [configuration.md](../configuration/#network-egress-network) enumerates it inline. `defaults = false` under `[network]` drops it and gives you a list containing exactly what you wrote.

**It is not an anti-exfiltration control, and it does not claim to be.** It bounds accidents and drive-by fetches. `github.com` is on it and is bidirectional — a gist push leaves through it. Adding to the list is a security review, not a convenience patch, which is why every entry is an exact host and a test refuses wildcards there.

### A blocked host is a question, not a dead end

The other reason nobody ran `allowlist`: the only recourse to a 403 was to stop the session, edit `config.toml`, restart, and re-prompt. Now a host that isn't on the list prompts:

```
  network: reaching "registry.npmjs.org" was not in the approved command
  this host is not in [network].allow
  [y] allow for this session   [n] deny
```

Both answers stick for the rest of the session, and both are session-scoped only — `y` doesn't touch your config, it prints the line to paste if you want it permanently. `/permissions` lists every host answered so far in this session; `/permissions forget <host>` takes one answer back, so a slip on `n` is not stuck until hotl exits and the next connection asks again. Remembering the *deny* matters as much as remembering the allow: without it, a retrying command uses you as a rate limiter. Each session keeps its own answers and forgets them when it ends, so a host you allowed in one session is asked again in the next. When one hotl process runs more than one session (after `/reload`, or a second ACP session), the prompt goes to the session whose command opened the connection.

**The prompt is deliberately rare, and that is the security property, not a nicety.** A prompt you clear reflexively is not a control, and every one you answer without reading makes the next one likelier to go the same way. So three filters sit in front of you: the starter list, the session's own decisions, and — the interesting one — **hosts you already saw**. If you approved `curl https://docs.example.com/x`, you read that host; the connection it opens does not prompt again. That holds only in the session where you approved it: when one hotl runs more than one session, a host on screen in one session's call is still asked about in another. What still prompts is the surprise: a redirect, a CDN, a transitive registry dep, a host that only appeared because a `[[allow]]` rule approved the command without showing it to you. That last case is the point — *a rule is not a human*, so a rule-approved `curl` to an unlisted host still asks.

Two sharp edges worth knowing. A URL carrying userinfo (`https://good.com@evil.com/`) counts as showing you **nothing**, because your eye lands on `good.com` while the connection goes to `evil.com`. And approving an *edited* command shows nothing either — the summary you read is stale the moment you change it.

**What `y` actually grants.** One host, for this session, for every connection to it — not one connection. A `CONNECT` tunnel then carries unbounded bytes in both directions for as long as it lives. That is a bigger grant than the single prompt suggests, which is why it is worth reading the host.

**Where it doesn't ask.** Headless (`-p`, `--json-schema`) never installs the prompt at all — an unlisted host 403s immediately rather than hanging. A sub-agent's blocked host is asked in the session that started it, and shares that session's answers. `egress = "off"` has no prompt either, and cannot: the kernel refuses the connection with no proxy in the path to intercept. If nobody answers within two minutes the connection is refused, but nothing is recorded — a timeout is not a decision, so the next attempt asks again.

Three honest caveats. First, this is **opt-in**: the default stays open because the agent legitimately fetches things, and a silently broken network by default would just teach everyone to turn the feature off. Second, **only HTTP traffic can traverse the proxy** — `git` over an SSH remote (`git@github.com:…`) fails under `off`/`allowlist` no matter what you allow; switch those repos to HTTPS remotes while running restricted. Third, it is **not airtight**: an allowed host is allowed for *everything* (an allowlisted `github.com` can still receive a push of your data), DNS still resolves (macOS resolves names via a local system service; on Linux the network limits need kernel ≥ 6.7, and UDP is blocked only where the system call filter works), so a determined DNS-tunnel can still leak — treat egress restriction as a strong brake on casual exfiltration, not a cleanroom. And if the kernel can't enforce the restriction you configured, hotl says so loudly — `NET:UNENFORCED(reason)` in every bash ask — and `bash` allow-rules stop auto-approving, the same fail-closed posture as an unsandboxed host. The full mechanics and limits live in [SECURITY.md](https://github.com/nrakochy/hotl/blob/master/docs/SECURITY.md).

Two smaller things about the proxy. It is **bounded**: a client that opens a connection and never finishes its request gets ten seconds, and there is a ceiling of 64 live connections before it starts answering `503` — an unfinished request used to pin a socket for the life of the process. And it is **authenticated**: the proxy URL hotl hands your commands carries a per-session credential (`http://hotl-<session id>:<token>@127.0.0.1:<port>`), so another process on the same machine can't quietly spend your allowlist. curl, git-over-HTTP, pip and cargo all forward it and are unaffected; a client that honors the proxy host but discards credentials gets a `407`, and `HOTL_PROXY_AUTH=off` is the escape hatch. The session id in the user name is how the proxy knows which session to ask; a request that arrives without it is asked in the only open session, and refused when more than one is open. The token isn't cryptographic and doesn't pretend to be — it rides your commands' environment, so it separates *processes*, not *users*.

## What `web_fetch` shows you, and where it refuses to go

`web_fetch` always asks, and the ask now carries the **whole URL** — path, query and all. It used to show only the host, which hid precisely the thing worth seeing: a fetch exfiltrates through the URL itself, so `web_fetch: pastebin.com` and `web_fetch: pastebin.com/p?d=<your ssh key>` looked identical at the moment you approved one. Long URLs are elided in the middle with an explicit count of what was cut, never trimmed silently.

Two targets get stricter treatment:

- **Cloud instance-metadata addresses** (`169.254.169.254` and its siblings) are refused outright, on the first hop and on every redirect hop. On a cloud VM that endpoint hands out instance credentials to anything that asks, and nothing legitimate needs an agent to read it. `HOTL_WEB_ALLOW_METADATA=1` exists if you genuinely do.
- **A redirect from the public web into your private network is refused.** You approved hop one; hop two into `10.0.0.5` or `127.0.0.1` is a target you never saw. An allowed public host could otherwise 302 into an internal service and return its response into the model's context. A chain that *starts* private is fine — "fetch `http://localhost:3000` and tell me what's wrong" is a real workflow, and that target was on screen when you approved it.

Fetching a private or loopback address directly still works, but it is **protected**: it prompts under `ask`/`dontask`/plan, and under the default `bypass` it runs with a ⚑ notice instead of a prompt — the same treatment as a write to an execute-later path. A cloud-metadata target under `bypass` is refused with a notice, never fetched.

A **name** that points into your private network is refused too. When `web_fetch` looks up a name — on the first hop or on a redirect — it drops every private, loopback or cloud-metadata address in the answer and connects only to the public ones. If none is left, the fetch stops with:

```
refused: "intranet.example" resolves to 10.0.0.5, a private-network address. Fetch that address directly if you mean it — it will be shown in the approval prompt.
```

So a public-looking name you approved can't quietly reach `127.0.0.1` or the metadata endpoint. To reach an internal site, fetch its address (`http://10.0.0.5/`), which is the protected ask above, or use `bash` with `curl`. `localhost` is not looked up this way; it is already a protected ask.

One limit: if hotl itself runs with `HTTPS_PROXY`, `HTTP_PROXY` or `ALL_PROXY` set, the proxy looks up the name and this check does not apply.

## The workspace boundary: the file tools stay in the project

`read`, `write`, `edit`, `glob`, and `grep` are scoped to the working
directory, and the scope is enforced on the **file descriptor**, not on the
path string. A path counts as inside only if a descent from the
workspace-root descriptor reached it *without traversing a symlink*. Because
the decision is made on the descriptor the tool then uses, there is no name
to re-resolve afterwards and therefore no check/open race to lose. (On Linux
this is a single `openat2(RESOLVE_BENEATH)`; elsewhere it is a
component-by-component `openat` with `O_NOFOLLOW`.)

The practical consequences:

- **A symlink out of the tree is refused, not followed.** `ln -s ~ link`
  followed by `grep --path link` used to search your whole home directory
  with no prompt. It now stops at `link`.
- **An absolute path that resolves under the session root is in-session** —
  in every mode. Models spell in-session paths absolutely all the time, and
  those used to classify as "outside" and prompt. Only paths that actually
  leave the root are outside.
- **`read` outside the working directory is protected.** A `..` escape, an
  absolute path that really leaves the root, or a path that leaves through a
  symlink is never silently ordinary: it prompts under `ask`/`dontask`/plan,
  and under the default `bypass` it runs with a loud ⚑ notice instead of a
  prompt — visible in the transcript and counted on the status line, never
  waved through as if it were in-tree.
- **`write` and `edit` outside the working directory are refused under
  `bypass`** — with a ⚑ notice and no prompt — mirroring the kernel sandbox,
  which already denies `bash` writes outside the tree. Under
  `ask`/`dontask`/plan they prompt as before.
- **`write` and `edit` never follow a symlink**, at any component including
  the last, so a `docs/notes.md` that points at `~/.zshrc` is refused rather
  than quietly rewriting your shell config. Their protected-path
  classification also runs on the *resolved* target, so a symlink can't
  launder a protected write into an ordinary one.

**This is the change most likely to surprise you.** If your workflow has the
agent read `~/notes.md` mid-session, that read prompts under `ask` where it
used to be silent (under the default `bypass` it runs with a ⚑ notice
instead). Approving it works exactly as before — the escalation is a gate,
not a ban, and the prompt shows you where the path really lands, links
resolved.

Benign symlinks *inside* the tree are refused too. Telling "points inside"
from "points outside" would mean resolving a name and comparing the result,
which is precisely the name-based check this design exists to remove. The
refusal tells the model to re-issue with the absolute path and take the ask,
so nothing is unreachable — only gated.

**Opting `write`/`edit` into the widened floor.** By default the workspace
boundary above ignores `[sandbox].writable` — those directories are writable
to *bash*, not to the file tools. `file_tools = "writable"` in `[sandbox]`
is the deliberate, documented step that extends the boundary: a `write` or
`edit` whose path lands under a listed directory, or is exactly a listed
file, becomes an **ordinary** ask
(the same tier as an in-workspace write, so `mode = "bypass"` approves it)
instead of a protected one, and runs through the same fd-descent,
symlink-refusing guard as workspace writes — anchored at that directory. A
listed file is changed in place, with no temporary copy and no rename, so it
stays the file the sandbox grant names; a crash mid-write can leave it
half-written. Two
things never change: a path outside both the workspace and the listed
directories stays a protected ask, and a protected filename (a `Makefile`,
a `.zshrc`) under a listed directory still escalates — the grant widens
*where* the tools may write, never *what kind* of write gets waved through.
An unknown `file_tools` value falls back to `"workspace"` with a warning.
(Under `bypass`, "protected ask" for an outside write means a ⚑ refusal, no
prompt — see the mode descriptions above.)

## Protected paths: some writes are more dangerous than they look

A background `bash` job (`background: true`) runs under the same floor and the same decision as the foreground call would: the ask reads `bash [seatbelt] (background): …`, an allow-rule that covers the command covers it, and the shell is built by the one builder the foreground call uses. `detach: true` — a job meant to outlive the session — is an execute-later path by another name and is treated as one: it asks under `ask`/`dontask`/plan, runs with the ⚑ notice under `bypass`, and allow-rules do not cover it.

Writing a file is usually harmless until *later*. A `.git/hooks/pre-commit`, a `Makefile`, a `build.rs`, your `~/.zshrc`, an `~/.ssh/authorized_keys` — writing these is benign, but the *next* git command, build, shell, or login runs code or grants access you never explicitly approved. This is the "write-now, execute-later" trap.

hotl keeps a list of these **protected paths** and escalates their write ask with a warning that says *why* it's dangerous. A protected path can never be silently auto-approved by an allow-rule, no matter what your `config.toml's [[allow]]` says — it asks under `ask`/`dontask`/plan, and under the default `bypass` it runs with a loud ⚑ notice instead of a prompt (see the mode descriptions at the top). The list covers git hooks/config, build entrypoints (`Makefile`, `build.rs`, `conftest.py`, `setup.py`), toolchain entrypoints that run a command on the next ordinary invocation (`.cargo/config.toml`, `package.json` npm scripts, `.envrc`, `.pre-commit-config.yaml`, compose files, `.vscode/tasks.json` and `launch.json`), CI workflows under `.github/workflows/` (they run on your next push, with the repo's secrets), agent-instruction files (`AGENTS.md`, `CLAUDE.md`), harness settings and project skills (`.hotl/`, `.claude/`, `.agents/` — a skill planted there is read by the next session), the whole shell-startup family (`.profile`, `.bash_profile`, `.bash_login`, `.bash_logout`, `.bashrc`, `.zshrc`, `.zshenv`, `.zprofile`, `.zlogin`), hotl's own config directory (`~/.config/hotl/`, including `config.toml` and its `api_key_helper` command), SSH keys and config, cloud and package-registry credentials (`.aws/`, `.npmrc`, `.pypirc`, `.netrc`, …), and cron/systemd units.

## Lasting rules are a file you edit; a session pass is one key

Approving every `cargo test` gets tedious, and tedium is a security problem: a person mashing `y` to clear prompts will eventually approve something they shouldn't. That's *ask-fatigue*, and it's how well-meaning tools grow an ungoverned "allow everything" habit.

hotl gives you two ways out, and they are deliberately different sizes.

**A lasting rule is a file you edit.** You can pre-approve trusted command families and file scopes, but only by editing the `[[allow]]` section of `~/.config/hotl/config.toml`. There is no key that writes a rule for you: trust that outlives the session should be a considered act with an editor, not a keystroke mid-task.

**A session pass is one key, and it covers more than what you just read.** It repeats the same command text or the same file, not the same effect: a file pass also covers later edits to that file whose content nobody showed you, and a pass for a command that runs files in the project, such as `make test`, `cargo test`, `npm test` or `./run.sh`, runs whatever those files contain by then. The model can change them with an edit an allow rule or a file pass lets through. Give a pass only for a command you would run again whatever the project's files say. When an ask offers it, the card shows `a allows: …` and the key line names `a allow for this session`. Pressing `a` allows this call now and lets the same call run again without asking until hotl exits:

- for `bash`, the exact command text (plain spaces, tabs and line breaks at the start and end aside; any other character, such as a no-break space, makes it a different command) run the same way: a command started in the background is a different call from the same command in the foreground. A changed argument, an added flag or a chained command asks again.
- for `write` and `edit`, the same file, found the way the file tools find it (so `src/lib.rs`, `./src/lib.rs` and its full path are one file). A pass for one file covers both tools on that file and nothing else.

A session pass is never offered for a protected path, for a job that outlives the session (`detach: true`), or for any other tool. A pass for a `bash` command is offered and used only while shell commands run inside the sandbox, or under the container backend: with no sandbox on the machine, `HOTL_SANDBOX=off`, `[behavior] sandbox = false`, a network limit that is not enforced or a container socket a command could reach, every `bash` call is asked about one at a time, as with allow rules, and the card shows no `a`. A file pass does not depend on the sandbox. While plan mode is on it is neither offered nor used for a file change. Deny rules still win over it, and in `dontask` mode a call no rule covers is refused before any pass is looked at. It lives in memory only: it is never written to `config.toml`, it is gone when hotl exits, and resuming a session or `/reload` does not bring it back. A sub-agent starts with none and cannot get one. A call allowed by a session pass is shown as allowed by `session: …` in the transcript, and it counts as allowed by a rule, not by you: when network access is limited, a host the command reaches is asked about as if nobody had read the command. Headless runs (`-p`, `--json`) and `hotl approve` never choose it.

`/permissions` lists your session passes by number, next to the rules from `config.toml` and the hosts you answered. `/permissions forget <n>` removes one pass, so that call asks again; `/permissions forget all` removes every pass and every host answer.

Even then, allow-rules are trust *grants*, not fine scopes, and hotl treats them cautiously:
- A `bash` prefix like `cargo ` is a grant to that command family — so a command that tacks on `; curl … | sh` or `&& rm -rf ~` (any shell chaining/redirection) drops back to asking. The prefix isn't a leash on the rest of the line.
- A `write`/`edit` path prefix is checked after resolving `..`, so `src/../../etc/x` doesn't sneak past a `src/` rule.
- Protected paths ignore allow-rules entirely (above).

## Recovering from a change you didn't want

Approval is a judgment call, and judgment is fallible — but rolling an edit back is your own VCS's job, not hotl's. Every tool call that touches a file is in the transcript, so `git diff` shows exactly what the agent did and `git checkout` puts it back. Commit before you hand the agent a large task; that commit is the checkpoint. (Releases before 0.26 kept a shadow-git snapshot store for a `hotl undo` command. It was removed — it could not restore staged state, and it kept a second, history-retaining copy of your files under hotl's data dir.)

## The honest summary

| Threat | What protects you | What does *not* |
|---|---|---|
| Agent changes a file you didn't intend | the y/N gate | your VCS is what reverses it — hotl keeps no copy |
| Agent writes outside the project | the sandbox floor (bash) | — |
| Agent reads `~/.ssh` / `~/.aws` and exfiltrates it | the read carve (default on, at the kernel) | — |
| Agent reads hotl's session token and approves its own calls | the Tier A carve — kernel for `bash`, flat refusal in the file tools | — |
| Agent reads an in-tree secret (`.env`) and exfiltrates it | **your reading of each approved command**, plus `[network].egress` if you set it | the read carve (in-tree secrets are out of scope) and the default open egress |
| A file tool reading or writing outside the project | the workspace boundary, enforced on the fd — out-of-tree `read` is a protected ask, and no file tool follows a symlink | `bash` — an approved command still reads anything you can read |
| A benign-looking write that runs code later | protected-path escalation | — |
| Ask-fatigue growing a blanket allowlist | lasting allow-rules only by editing the file; the `a` session pass covers one exact command or one file and ends when hotl exits | — |

The gate is the wall. The sandbox and protected paths make the wall livable. None of them replaces you looking at what you approve.

**Source of record:** [docs/SECURITY.md](https://github.com/nrakochy/hotl/blob/master/docs/SECURITY.md) is the authoritative stance and routing table; this file is its user-facing explanation.
