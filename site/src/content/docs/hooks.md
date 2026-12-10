---
title: 'Hooks — running your own checks on tool calls'
description: "Run your own logic on hotl tool calls: post-edit diagnostics and hooks that block, rewrite, or clean up."
---

Make the `hotl` agent run *your* logic when it uses a tool — block a call, rewrite it, or clean up a result. Two mechanisms: post-edit **diagnostics** (run a check after edits) and **hooks** (intercept any tool call). Assumes a working agent ([quickstart.md](../quickstart/)).

## Post-edit diagnostics (the simple one)

Make the agent see your project's own check output right after it edits a file. In `~/.config/hotl/config.toml`:

```toml
[diagnostics]
rs = "cargo check -q --message-format=short"
py = "ruff check ."
```

After a successful `edit`/`write` to a `.rs` file, `cargo check` runs (under the sandbox floor, 30 s timeout) and up to 30 lines of its output are appended to the tool result — so the agent notices breakage in the same step it caused it. A clean, quiet check adds nothing.

The check runs in the session's working directory: the worktree for a session started with `-w`, and the sub-agent's own worktree for an isolated sub-agent. Esc stops it; the tool result then ends with `(check `<command>` was cancelled; the edit itself was applied)`.

## Post-edit formatters

The twin of diagnostics, run first — format, then check:

```toml
[formatters]
rs = "rustfmt --edition 2021 $FILE"
ts = "prettier --write $FILE"
go = "gofmt -w $FILE"
```

`$FILE` is replaced by the shell-quoted absolute path of the file just written; a command without it runs as-is in the session's working directory (`cargo fmt -q`) — the worktree for a session started with `-w` or an isolated sub-agent. Same sandbox floor, reaper and 30 s timeout as `bash` and the diagnostic. Esc stops it: the file keeps the edit, the check is skipped, and the tool result ends with `(formatter `<command>` was cancelled; the file was written but not formatted or checked)`.

Two rules keep it quiet:

- **Silent on success.** The formatter's output never reaches the model when it succeeds. One exception, which is not command output: when the file's bytes changed, the tool result gains one line — `(formatted by `rustfmt …` — re-read before editing it again)` — because a silent reformat would make the model's next `old_string` miss, which costs a whole sample. For an `edit`, the `→ result:` lines would show the text from before formatting, so they are left out and the line says so: `(formatted by `rustfmt …`; the result lines are not shown because the formatter changed the file — re-read before editing it again)`.
- **The head on failure.** A non-zero exit or a timeout appends `FAILED — `<command>`` and up to 30 lines, wrapped in `<formatter>…</formatter>` with the same defang every untrusted path gets.

Off unless configured. Sub-agents format what they edit the way their parent does.

## Hooks (intercept tool calls, prompts, and turn-end)

hotl deliberately supports eight events — not Claude's ~35 — each with a concrete consumer:

| `event` | Fires when | Can do |
|---|---|---|
| `pre_tool` | before a tool call | allow, block, or rewrite it |
| `post_tool` | after a tool succeeds | replace the result |
| `user_prompt` | a prompt is admitted, before the turn samples | inject `additionalContext` |
| `notification` | the agent blocks on you, goes idle, or finishes | fire-and-forget (ring a bell, `tmux display-message`, push a phone notification) |
| `stop` | the model just finished replying with no tool calls | veto turn-end once, with a reason (bounded — see below) |
| `session_end` | the session actor shuts down | fire-and-forget cleanup |
| `pre_compact` | just before context compaction folds history | pin tool results that must survive verbatim |
| `post_compact` | just after a fold | fire-and-forget; sees the digest the model will read |

In `~/.config/hotl/config.toml`:

```toml
[[hook]]
event = "pre_tool"
command = "/usr/local/bin/guard"
matcher = "bash,write"      # exact tool names, comma-separated; "*" or omitted = every tool
env = { LOG_LEVEL = "warn" } # optional extra env for the command (see identity env, below)
on_failure = "deny"         # pre_tool only: "deny" (the default) or "allow" — what a failing hook means

[[hook]]
event = "post_tool"
command = "/usr/local/bin/scrub"

[[hook]]
event = "user_prompt"
command = "/usr/local/bin/remind"

[[hook]]
event = "notification"
command = "/usr/local/bin/notify"

[[hook]]
event = "stop"
command = "/usr/local/bin/gate"

[[hook]]
event = "session_end"
command = "/usr/local/bin/cleanup"
```

`matcher` only applies to `pre_tool`/`post_tool` (the tool-scoped events); it's ignored elsewhere. `on_failure` is read only on a `pre_tool` hook; on any other event it stops hotl at start-up, as does a value other than `deny` or `allow`, an `event` that is not one of the eight above, or a `[[hook]]` entry that cannot be read (a missing `command`, a number where text belongs, or a key hotl does not know, such as `on_falure` or `envs`). When several hooks match the same event they run **concurrently**, and their results are folded **deterministically in the order they're listed in config.toml** — never by whichever finishes first — so a fast hook can never race a slower, more-restrictive one.

Your command receives the event as JSON on **stdin** and returns a decision as JSON on **stdout**.

Every stdin envelope carries the event **twice**: hotl's own lowercase `event` (unchanged, so an already-shipped `pre_tool`/`post_tool` hook keeps working), and `hookEventName`, Claude's own camelCase name for the same event (`PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Notification`, `Stop`, `SessionEnd`, `PreCompact`, `PostCompact`) — so a `~/.claude`-style hook script that keys on `hookEventName` (the only key it knows for the brand-new `user_prompt`/`notification`/`stop` events) can read hotl's envelope unmodified.

Every envelope also carries **`actor`**: `"main"` for the session you are
talking to, `"child:<id>"` for a sub-agent hotl spawned. Your hooks run inside
children too — a policy that stopped applying the moment work was delegated
would not be one — so key on `actor` if you mean to police only your own
session.

**pre_tool** — stdin `{"event":"pre_tool","hookEventName":"PreToolUse","actor":"main","tool":"bash","input":{...}}`, respond with one of:
```json
{"decision":"continue"}
{"decision":"deny","message":"why the model should not do this"}
{"decision":"rewrite","input":{ ...replacement args... }}
```
The hook sees the whole call: `input` is never cut short, so a long `bash` command or a large `write` reaches your hook in full. A `deny` becomes an error tool result carrying your message. A `rewrite` swaps the arguments and **re-enters the normal permission gate** — a hook cannot push a call past the y/N ask. With several matching hooks, `deny` beats `rewrite` beats `continue`.

**post_tool** — stdin `{"event":"post_tool","hookEventName":"PostToolUse","actor":"main","tool":"read","result":"<up to 2KB>","result_truncated":false}`, respond with `{"result":"replacement"}` to change what the model sees, or anything else to leave it.

A hook never sees more than the first 2 KB of a result. When the result was longer, `result_truncated` is `true` and `result` holds only that first part.

- If the hook answers with exactly the `result` it was shown, or answers nothing, that means "no change": the whole result reaches the model, including the part the hook never saw.
- Any other answer replaces the **whole** result, however long it was.
- So a hook whose job is to hide something (a secret, a token) should send back a replacement whenever `result_truncated` is `true`: the part it did not see might hold what it is meant to hide, and passing the text back unchanged lets all of it through.
- Answering with exactly the text you were shown always means "no change". To cut a long result down to its first 2 KB, answer with something that differs, for example the same text with a note added at the end.
- With several `post_tool` hooks, each one sees what the one before it answered. An answer counts as "no change" when it equals what that hook itself was shown, so a later hook cannot undo an earlier hook's replacement by accident.

**user_prompt** — stdin `{"event":"user_prompt","hookEventName":"UserPromptSubmit","actor":"main","prompt":"..."}`, respond with:
```json
{"hookSpecificOutput":{"additionalContext":"remember: use pnpm, not npm"}}
```
(the same nested shape Claude Code uses, so an existing `additionalContext` hook script ports unmodified). The text becomes one reminder committed right after the prompt it answers — never a system-prompt edit, so the prefix cache stays stable. Several matching hooks' context is concatenated into that one reminder, in the order they're listed. `Esc` while it runs stops the wait: the turn ends as stopped before the model is asked anything, your prompt stays in the history, and the hook's answer is not used.

**notification** — stdin `{"event":"notification","hookEventName":"Notification","actor":"main","kind":"blocked"|"idle"|"done","detail":"..."}`. Fire-and-forget: your command's stdout is ignored, and a slow or hung notifier is spawned detached with its own timeout — it can never stall the agent. This is the seam behind `hotl watch`/desktop notifiers. `blocked` also fires from the structured `ask_user` question surface, not just the permission ask. A session's notifications reach your hooks one at a time, in the order they happened (`blocked`, then `done`, then `idle`), so a slow notifier holds back the ones behind it, each by at most its 10 s limit. When `hotl -p` ends, it waits for the notifications still queued, up to 10 s for each and 30 s in all.

**stop** — stdin `{"event":"stop","hookEventName":"Stop","outcome":"the model's final reply text"}`, respond with:
```json
{"decision":"block","reason":"tests haven't been run yet"}
```
or `{"decision":"allow"}` (the default for anything else). A `block` injects your `reason` as a reminder and lets the model keep going — **bounded**: `stop` shares one per-prompt budget of eight extensions (Claude Code's Stop-hook cap) with hotl's own todo-list nudge, so a hook that always blocks can never wedge a turn forever. `Esc` while it runs ends the turn at once, as if the hook had answered `allow`.

**session_end** — stdin `{"event":"session_end","hookEventName":"SessionEnd","actor":"main"}`. Runs to completion at actor shutdown (bounded by its own timeout) rather than fire-and-forget — the process waits for it, up to 10 s, however the session ends: a `-p` run finishing, `/stop` on a background session, `kill` or a hangup of `hotl serve`, the client closing `hotl acp`, or quitting the console.

**pre_compact** — stdin `{"event":"pre_compact","hookEventName":"PreCompact","actor":"main","foldedIds":["t7","t8"],"keptFrom":12,"estimatePct":81}` (plus `"focus":"…"` when the fold was asked for one with `/compact <focus>`), respond with:
```json
{"pin":["t7"]}
```
Each pinned `tool_use` id's result is re-appended verbatim right after the digest, so the detail a summary would have flattened survives the fold. `foldedIds` is every result about to be folded away, so a hook can decide by id without parsing anything. **A `pre_compact` hook can pin, never veto** — a fold the window needs is not a hook's to refuse, and a hung one folds with no pins. `Esc` while it runs stops the fold: nothing is folded and the hook's answer is not used. A pin lasts for one fold only: the pinned result survives the fold that pinned it, and the next fold folds it into the summary like anything else unless your hook pins it again then. Keep pins small, since they take room the fold was meant to free.

**post_compact** — stdin `{"event":"post_compact","hookEventName":"PostCompact","actor":"main","digest":"GOAL: …"}`. Fire-and-forget (bounded like `session_end`): the digest is what the model will read from here on, so this is the seam for archiving it.

### Rules hooks live by

- Hook commands run **under the sandbox floor**, like `bash` — they're commands, not trusted-by-position.
- Each hook process draws a permit from the same concurrent-process budget `bash`/`grep` share (`[concurrency].subprocs`, default 8) — a burst of hooks (or a `notification` storm) can't fork-storm the host.
- The result a `post_tool` hook sees is **capped at 2 KB** (`result_truncated` says when it was); injected context (`user_prompt`/`stop`) is capped around 10K characters.
- A `pre_tool` hook that fails — exits with a code other than 0, does not answer within 10 seconds, cannot be started, or prints more than 64 KB — **blocks the call**. The model sees ``A hook blocked this tool call: the pre_tool hook `<command>` exited with code 2, so this call was not run`` (or the matching cause). The hook is never dropped: it is asked again on the next call. A run of three blocked calls ends the turn, like three refusals from you. A `pre_tool` hook that exits 0 with output that is not JSON means "continue".
- To keep a flaky `pre_tool` hook from blocking work, set `on_failure = "allow"` on it: a failure then lets the call go on to the normal permission check, and the hook is dropped for the session after 3 failures.
- Hooks on every other event that fail are skipped, never an auto-approval, and are dropped for the session after 3 failures.
- A hook can **block** a call, or **add context**, but never **grant** anything.
- `env` in a `[[hook]]` entry is applied *before* hotl's own identity env (`HOTL_HOOK_EVENT`) — your config can't spoof which event your own script thinks it's answering.
- `notification` still never blocks the turn, but in one-shot `hotl -p` runs the process waits (briefly, ~10 s) for any still-running `notification` hook before exiting — so a `tmux display-message`/desktop-notifier hook actually fires instead of being silently killed when the process exits right after the turn ends.

## Which to use

Use **diagnostics** for "run my linter/compiler after edits." Use a **pre_tool hook** for tool policy ("never let bash touch production"), a **post_tool hook** to redact or reshape results, **user_prompt** to inject standing context, **notification** to hook up `hotl watch`/a desktop alert, and **stop** for a last-word "are you actually done?" check. Diagnostics are simpler; hooks are general.
