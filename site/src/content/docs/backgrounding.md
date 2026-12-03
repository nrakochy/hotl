---
title: 'Backgrounding a session'
description: Run a hotl agent detached from your terminal with hotl bg, then reconnect from anywhere with hotl attach.
---

Run a `hotl` agent detached from your terminal, then reconnect to it later — without tmux. Assumes a working agent ([quickstart.md](../quickstart/)).

## Background jobs are not background sessions

Three different things share the word:

| | What it is | Verb |
|---|---|---|
| **Background job** | One shell command the *agent* started with `bash {background: true}` — a test suite, a build, a dev server — that keeps running while the session goes on. The agent is told when it ends; you see `⚙ N` on the strip and list them with `/jobs`. Jobs die with their session unless started with `detach: true`. See [configuration.md](../configuration/#built-in-tools) and [tui.md](../tui/). | `bash` tool, `/jobs` |
| **Background sub-agent** | A child session the *agent* started with `spawn {background: true}` and kept working beside. Its typed result comes back as a notification; its row stays in the agent band until it finishes; `/agents` lists them. Children die with their session. See [agents.md](../agents/#background-sub-agents-wait-send-resume). | `spawn`/`wait`/`send`/`resume`, `/agents` |
| **Background session** | The whole *hotl process* detached from your terminal, driven over a socket from any shell you attach from. This page. | `hotl bg`, `hotl attach` |

A background session can of course run background jobs and sub-agents; they end with it like any other session's.

## The model

`hotl bg` starts the session as its **own background process** that listens on a unix socket and outlives the shell you launched it from. You `hotl attach` to drive it, disconnect whenever you like, and reattach later — from any terminal. It is not a tmux session and not a `&` job; it's a real detached process you connect to on demand.

The key property: when the agent needs a permission decision **while you're detached**, the ask is **parked** and re-issued the instant you reattach. So a backgrounded session can keep working and only waits for you at the moments it needs approval.

## Start one

```
hotl bg "refactor the parser and run the tests"
```

`hotl bg` waits until the background session is up (at most 10 seconds)
and then prints what to type next:

```
started background session bg-k3x9q2
  session: 01JDX3Q8M2K7T9V4B6N1C5R0FZ
  attach:  hotl attach bg-k3x9q2
  answer:  hotl approve bg-k3x9q2
  stop:    type /stop while attached
  log:     /Users/you/.local/share/hotl/run/bg-k3x9q2.log
```

The first id (`bg-` and six random letters and digits) names the running
process; `session:` is the stored session it writes to, the id `hotl resume`
takes later. If the session fails to start, for example because no API key
is set or the `--resume` session does not exist, `hotl bg` says so, prints
the last 20 lines of the log and exits with the failed process's exit code
(1 when that code is 0 or above 125). If it is still starting after 10
seconds, `hotl bg` says so, names the log and exits 0. Each background
session writes its own log in the `run` folder under hotl's data folder, and
an existing log is added to, never emptied.

To reopen a stored session in the background instead of starting a new one,
name it the way `hotl -p --resume` does: an id or the start of one, a
session name, or `@last` for the newest session:
`hotl bg --resume <session> [prompt]` (not together with `-w`). If the
stored session stopped in the middle of a task, it carries on with it. The opening prompt is optional — `hotl bg` alone starts an idle session you prompt after attaching. The background session inherits the provider env (`HOTL_MODEL` + key) from the shell you run `hotl bg` in — run it where `hotl doctor` passes.

A background session is opened the way a console session is. One started
with no name gets a title after its first turn (unless `[behavior] auto_title`
is `false`), and one started with `-w <name>` files its plan and its memory
note under the worktree's project, not the main checkout's.

## List and attach

```
hotl attach            # list live backgrounded sessions
hotl attach bg-k3x9q2  # connect to one (an id prefix works)
hotl attach --json     # one JSON line per live session, for scripts
```

The start of an id works when it matches one live session. When it matches
more than one, `hotl attach` and `hotl approve` list them and exit 2:

```
hotl attach: `bg-k3` matches 2 live sessions: bg-k3x9q2, bg-k3zz01 — type more of the id
```

`--json` prints each live session's run id, stored session id, process
number, folder, name, hotl version, start time and state (`idle`, `running`
or `waiting`). The fields are described in
[Driving hotl from another program](../embedding/).

Once attached, it behaves like a line console: type to prompt, type mid-turn to steer, answer `y`/`N` when it asks. Anything that happened while you were detached is in the session log (the live view starts from when you attach).

The model's answer prints on stdout. Everything else (`attached to …`,
`[running !…]`, `(detached …)`, `(session closed)`, tool lines and asks)
prints on stderr, so `hotl attach <id> > answer.txt` keeps only the answer.

When the agent asks you a question, it shows on stderr with numbered
choices:

```
question #4: Scope: How far should this go?
  1. MVP
  2. Full
answer with a number, or type your own answer:
```

The next line you type answers it. A number picks that choice; when the
question allows several choices, type numbers separated by commas (`1,3`).
Any other text is sent as your own answer, and an empty line shows the
question again.

## Detach, reattach, stop

- **Detach:** `Ctrl-D` — the session keeps running; reattach anytime with `hotl attach <id>`.
- **Reattach:** `hotl attach <id>` — any parked permission ask or question is shown again immediately.
- **Stop the session:** type `/stop` while attached — ends the background process and removes its socket.
- **Stop it from outside:** `kill <pid>` (SIGTERM) or a hangup (SIGHUP) stops it the same way. A `hotl serve` you start yourself under `nohup` keeps ignoring hangups. The pid is the `pid` field of `<id>.status.json`, next to the session's socket. Either way the `session_end` hook runs first, then the socket, the token file and the status file are removed, and the process exits 0.

## Attaching from another ACP client

The socket speaks ACP v1, the same JSON-RPC lines `hotl acp` speaks on stdio, so any ACP client can attach. Open with `initialize` and put the session token (the `<id>.token` file next to the socket) in `params._meta["hotl.dev/socketToken"]`; a missing or wrong token closes the connection with no reply. Then send `session/resume` with the session id: there is no history replay, and any parked ask arrives as a `session/request_permission` right after the reply. `session/new` and `session/load` are refused because the session already exists. `session/close`, or just hanging up, detaches and leaves the session running; `_hotl/session/stop` ends it.

## Answering asks without staying attached

A backgrounded session parks asks and questions while nobody is attached, so you can `hotl bg` a task, walk away, and answer when you next attach. You can also answer from any terminal without attaching:

```
hotl approve bg-k3x9q2                       # list what it is waiting on
hotl approve bg-k3x9q2 --ask 2 allow         # a permission ask: allow or deny
hotl approve bg-k3x9q2 --egress 3 deny       # a network ask: allow or deny
hotl approve bg-k3x9q2 --question 5 ship     # a question: the option to pick
```

The listing shows one line per waiting item, with the flag that answers it, for example `#3 egress — example.com (--egress 3 allow|deny)`. `hotl approve` does not take over the session: whoever is attached stays attached, and when you answer an item they were also shown, they see `ask #2 was answered from another terminal` (or `question #5 …`). Their `hotl attach` stops waiting for that answer, so the next line they type is a new request, not an answer. The same happens when an item expires (see below). A session started by a hotl too old to answer `hotl approve` this way is reported as `hotl approve: <id> did not answer in 3 s — is it an older hotl? attach to it instead`, with exit code 1.

 A parked item waits up to `[behavior] ask_expiry_secs` (one hour by default; `0` waits forever). After that, an ask is denied and a question is left unanswered, the way a headless `-p` run treats them, and an attached client sees `<n> parked item(s) expired after <s> s with no human: asks were denied, questions were left unanswered`. (The console's ask modal waits until you answer.)

## Limits

- **One attacher at a time.** A second `hotl attach` takes over: the first client is disconnected and the session carries on with the new one. `hotl approve` does not count: it never disconnects the attached client.
- **Not restart-durable.** A backgrounded session lives in a running process — it does **not** survive a machine reboot or the process being killed. Its full history is in the session log, so `hotl resume <id>` reconstructs the conversation into a fresh session, but a mid-turn ask that was parked in memory is lost across a reboot. (Log-backed asks that survive a restart are planned.)
- **Fire-and-forget without attaching** is also possible for pre-authorized tasks: `hotl -p "…" &` with allow-rules covering what it needs (headless denies anything not pre-approved).
