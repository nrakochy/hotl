---
title: Sub-agents (spawn, agent defs)
description: Delegate self-contained subtasks to fresh, isolated sub-agents — built-in shapes or your own agents/*.md definitions.
---

The `spawn` tool hands a self-contained subtask to a fresh sub-agent: its own
engine, its own session log, its own isolated context. It runs to completion
and returns only its final result — useful for focused, separable work
(research a question, summarize a large file, audit a directory) that would
otherwise crowd the parent's context.

```json
{"agent_type": "explore", "task": "find every place TokenUsage is summed"}
```

One child per call is `spawn`'s whole shape. To run **many** — phases of
agents, a pipeline per item, majority votes, repeat-until-quiet — hand the
`workflow` tool a declarative plan instead; it drives the same agent defs
through the same child builder, with one ask for the whole run. See
[workflows.md](../workflows/).

`spawn` takes `agent_type`, `task`, `fork`, `validate_cmd` and `background`.
By default the call blocks until the child reports; `background: true`
returns at once and the result arrives later — see
[Background sub-agents](#background-sub-agents-wait-send-resume).

`validate_cmd` is a shell command, so it is checked as if the model had
called `bash` with it, before the child starts. Your `[[deny]] bash` rules
apply to it, your pre-tool hooks see it as a `bash` call, and it runs only if
`bash` would run it without asking, or if you approved this `spawn` with a
plain yes (the prompt shows the command). A `validate_cmd` that writes a
protected path (`.git/hooks`, `.github/workflows` and the like) is refused even
then, since your yes to the `spawn` did not show that. Under `bypass` with no sandbox,
where `bash` asks, a `spawn` with a `validate_cmd` is refused and the model is
told to run the check itself with `bash`.

## Choosing an `agent_type`

Four built-in agent types ship with hotl:

| `agent_type` | Tools | Use for |
|---|---|---|
| `general-purpose` *(default)* | Base builtins only: `read`/`edit`/`write`/`bash`/`glob`/`grep` — never the parent's `web_fetch`/`web_search`/MCP/skills/`recall` | Open-ended subtasks: research, implement, summarize. |
| `explore` | Read-only (`read`/`glob`/`grep`) | Fast search — locate code, files, answers. Safe to fan out several at once. |
| `plan` | Read-only | Investigate, then propose a step-by-step plan without touching the workspace. |
| `review` | Read-only | A second opinion on a diff, a file, a commit range, or a question: findings as `path:line — severity — why`, never an edit. `/review` in the console spawns it. |

## Reviewing with `/review`

`/review [target]` in the console asks the model to spawn the built-in
reviewer on the target — a file, a diff, a commit range, or (with no target)
the uncommitted changes in the working tree — and relay its findings without
acting on them. The reviewer runs in a fresh, read-only context: it reads the
target in full, cites `path:line` for every finding, orders them by severity,
separates bugs from style, and ends with a one-line verdict. It has no `bash`,
so a git range it cannot reconstruct from files alone is reviewed by the files
named. `[agents] review_model` gives it a stronger model than the session's;
built-in names win over `agents/*.md`, so a repo cannot replace it with a
rubber stamp. Headless, the same thing is `hotl -p "Use spawn with
agent_type review on …"`. When one reviewer is not enough — several in
parallel, with verification votes — reach for the `review-changes`
[workflow](../workflows/) instead.

Beyond the built-ins, define your own in `agents/*.md` under your config dir
(`~/.config/hotl/agents/`, alongside `skills/`):

```markdown
---
name: reviewer
description: reviews diffs against the house style
tools: read-only
model: claude-haiku-4-5-20251001
---
You are a strict code reviewer. Read the diff, flag correctness and
style issues, and say nothing else.
```

Frontmatter fields:

| Field | Meaning |
|---|---|
| `name` | The `agent_type` string `spawn` matches on. Falls back to the filename if omitted. |
| `description` | Shown to the model alongside the built-ins when it's choosing an `agent_type`. |
| `tools` | `all` (default) \| `read-only` \| a comma list of tool names (`read, grep, bash`). |
| `model` | Override the child's model. Omit to inherit the parent's. |
| `effort` | Reasoning depth for this child: `low` \| `medium` \| `high` \| `xhigh` \| `max`. Replaces the parent's for that child only. Omit to inherit. An unrecognized value warns and the def still loads. |
| `isolation` | `worktree` gives this def's children their own git worktree to work in; `none` (default) shares your working directory. See [Worktree isolation](#worktree-isolation) below. Beats the `[agents] isolation` default. |
| `max_turns` | A ceiling on the child's turns, replacing the engine default for that child only. A non-numeric value warns and the def still loads. |
| `backend` | `hotl` (default) runs the child on hotl's own engine. `acp` runs an external agent binary instead — see [External agents over ACP](#external-agents-over-acp-backend-acp). An unknown value drops the def. |
| `command` | Required with `backend: acp`: the agent's command line, split like a shell would but never run through one (`gemini --acp`). The program is looked up on `PATH` when the child starts. |
| `state_dirs` | With `backend: acp`: a comma list of the agent's own state directories (`~/.gemini`) it may write besides its working directory. Never a credential directory. |
| `timeout` | With `backend: acp`: a wall clock in seconds for each prompt the agent gets (default 900). |
| `mode` | With `backend: acp`: the agent's session mode to switch to after it starts, by the id the agent lists. If the agent does not list it, the spawn fails. |

An `acp` def is honoured only from your own `agents/` directory, never from
`~/.claude/agents` — a cloned repo must not be able to name a program hotl
runs. It may not set `tools`, `model`, `effort` or `max_turns`: hotl cannot
apply them to another program, so a def that sets one is dropped with a
warning rather than letting you believe the roster was narrowed.

A def's `effort` is what makes the depth ladder compose with fan-out: a
read-only searcher can run cheap under a parent thinking hard.

    ---
    name: explore-cheap
    description: Fast read-only search, at the bottom of the ladder.
    tools: read-only
    effort: low
    ---
    Locate the code and report file:line. Do not analyze.

Spawn that from a session at `effort = "high"` and the parent keeps its depth
while every child it fans out runs at `low`. See
[configuration.md](../configuration/#reasoning-effort-provider-effort) for the
ladder itself and how each provider spells it.

The body after the `---` fence is the child's system prompt. Omit it to
inherit the parent's system prompt unchanged (useful for a def that only
narrows the tool set, like a stricter `explore`).

**`~/.claude/agents/*.md` loads too** (Claude Code's own agent format), the
same opt-in-by-default, opt-out convention as skills:

    [agents]
    claude = false

**Built-in names always win.** A user def named `explore` or `plan` is
ignored with a startup warning — never a silent override. This is the same
rule Claude Code's own corpus converges on: user definitions cannot shadow
the built-ins.

## `fork`: continue with your own context

```json
{"agent_type": "general-purpose", "task": "keep going on this from where I left off", "fork": true}
```

A plain `spawn` starts the child with nothing but the task brief. `fork:
true` instead seeds the child with *your own current context* — a
history-inheriting continuation, not a fresh start. Use it when the
sub-agent genuinely needs what you've already learned this session (files
read, decisions made) rather than a self-contained brief it can act on
alone.

When the chosen `agent_type` doesn't change the system prompt or model, the
seed is byte-identical to your own context (verbatim history, brief appended
as the next turn) — the fork's first request can then replay your
provider-side cached prefix instead of paying full input price for a large
session. A def that *does* override the system prompt or model (like the
built-in `explore`/`plan`, which have their own persona) can't reuse that
cache anyway, so `fork` instead wraps your history into an explicit,
labeled background block the child receives as context, not as its own
prior turns.

## Background sub-agents: `wait`, `send`, `resume`

```json
{"agent_type": "explore", "task": "find every place TokenUsage is summed", "background": true}
```

With `background: true` the call returns at once with the child's id and the
parent keeps working:

```
Started sub-agent a1b2c3 (explore) in the background: find every place TokenUsage is summed
You will be told when it finishes. `wait {child: "a1b2c3"}` blocks for its result;
`send {child: "a1b2c3", text}` steers it; `resume` continues it afterwards. Carry on.
```

When the child finishes, its typed result lands in the parent's context as a
harness notification — the same `<subagent-result … typed="true">` text the
blocking call would have returned, with `child="a1b2c3"` and `secs="…"`
added. It never interrupts a tool batch: if the parent is mid-turn it waits
for the next sample boundary; if the parent is idle it starts a turn so the
model can act on it. The notification is cut at 8 KiB (the full text is in
the child's `RESPONSE.json`, and `wait` returns it uncut). A child that errors
out, is cancelled or runs out of budget notifies too, as
`<subagent-result … outcome="error">` with the reason — never an empty
success.

Three tools go with it:

| Tool | What it does | Asks? |
|---|---|---|
| `wait {child?, timeout_ms?}` | Block until that child finishes and return its result. Omit `child` to take whichever finishes first. Times out (default 120 s) with the child still running. A result goes to exactly one reader: if `wait` claims it, no notification follows. | no — it reads a result you already approved producing |
| `send {child, text}` | Steer a running child: the text lands in its context before its next sample, like a user steer. A finished child says to `resume` instead. | no — the child's own rules still bound what it does |
| `resume {child, text, background?}` | Continue a finished child with its whole context intact: the same actor, no replay. Returns a typed result like `spawn`. | yes — `resume sub-agent a1b2c3: <text>`, like `spawn` |

Rules worth knowing:

- **Esc leaves background children running.** Cancelling the turn cancels a
  `wait`, not the child. Children die with the session: `/quit` or `hotl -p`
  ending stops them all.
- **Only read-only or isolated children can run in the background.** A child
  whose tools can edit the working tree, running while you keep working in
  the same tree, would race you; `spawn … background: true` on such a def is
  refused with both ways out named — run it in the foreground, or give it a
  worktree (`isolation: worktree`, `[agents] isolation`).
- **Not resumable: isolated children** — their worktree is spent at
  merge-back. Stopped or evicted children are not either; `spawn` again with
  `fork: true` if you need the context.
- **`[agents] max_children`** (default 8) bounds running plus finished
  (parked) children per session. Past it the oldest *finished* child is
  closed; a ninth concurrent *running* one is a tool error naming the ids.
- **A child's spend counts against your caps.** Its tokens are priced at its
  model and charged to `max_cost_usd`; its tool calls count toward
  `max_tool_calls` — for a blocking call when it returns, for a background
  child when the notification is admitted. Its tokens do not count toward
  your context window.
- **The band shows it.** A background child's row stays in the agent band
  after its own call settled, until the child's done frame; `/agents` lists
  running and finished children and `/agents stop <id>` interrupts one. In
  headless `-p` the run ends at the turn — `wait` before you finish.

## The return contract

A sub-agent gets its brief twice — inline in its first message, and as a file
at `<data dir>/spawn/<id>/TASK.md` it is told to read first. The file is
there because a long brief is recalled better when the child can go back and
re-read it; the inline copy is what makes the first turn actionable without
one.

`TASK.md` also carries a **slice** of your plan, when you have one: every
decision you have recorded, and only the steps the brief names by id plus the
one in progress. Not the whole plan — a child briefed on one file that reads
twenty unrelated steps is being invited to overstep, and a self-contained
subtask is the point. Decisions travel whole because they are short and a
child cannot rediscover them: re-litigating a settled choice is the expensive
failure. The child is told it is *contributing to* those steps, not
completing them, so `completed` keeps meaning "my brief is done".

It answers through a tool, not through prose. Every child carries
`report_result`, registered past whatever `tools:` its def names — it is how
the child speaks at all, so a narrow tool list cannot remove it:

| Field | |
| --- | --- |
| `outcome` | `completed`, `blocked`, `needs_input` or `unverifiable` — required |
| `summary` | what it found or did, at most 6000 characters (≈1,500 tokens); a longer one is **refused**, not truncated |
| `files_touched` | every path it created, edited or deleted |
| `commits` | commit shas it made |
| `citations` | `path:line` for each claim worth checking |
| `question` | required with `needs_input`: the one thing a human must decide |

The parent sees that object, pretty-printed, inside the usual untrusted
envelope — tagged `typed="true"` so a client can tell a shape from prose.

A child that stops without reporting is asked twice more ("Call report_result
now with what you have"). If it still doesn't, the parent writes the result
itself: `{"outcome": "unverifiable", "summary": <the child's last words>}`.
The parent always gets a shape — what it never gets is a claim of success
nobody made.

**Two clocks bound a child**, and neither one throws away an answer. A child
that sends nothing at all for `[agents] child_idle_secs` (default 300s) is
stopped and comes back `{"outcome": "unverifiable", "reason": "idle"}` — a
stuck sub-agent is reported, not waited on. A child that has already reported
and then hangs (an MCP server holding stdout open, say) is reaped after
`completion_grace_secs` (default 20s) **and its result is kept**: the answer
is on disk, and what was being waited for was only the process.

A child that runs out of turns gets exactly one more prompt — "call
report_result now with what you have; do not start new work" — and for that
prompt the only tools it is offered are reads and `report_result`. "Do not
start new work" is the shape of the roster, not just a sentence in a prompt.

`workflow` agents are the exception: they answer against their phase's own
JSON schema, so they are not given `report_result`. Two return contracts in
one roster is just a way to lose the reply.

## The permission envelope

What a sub-agent may do is fixed before it starts, and every axis of it only
ever narrows:

| | Where it comes from | Rule |
| --- | --- | --- |
| Permission mode | forced, never inherited | always `dontask` — a child has no human on the loop, so `ask` would deadlock and `bypass` would let a sub-agent do without a human what you are standing right there to authorize |
| Allow / deny rules | inherited verbatim | your `[[allow]]`/`[[deny]]` apply inside children exactly as they do to you |
| Tool set | the def's `tools:`, intersected with yours | `tools: all` under a read-only parent is read-only; a name you don't have is not one the child gains |
| `spawn` (and `wait`/`send`/`resume`) | only under `[agents] max_depth` | present in a child only when the knob allows another level **and** the def's roster does: `tools: all` → yes, `read-only` → never, a list → only if it names `spawn`. A child's `spawn` still asks, and under its forced `dontask` only your `[[allow]] tool = "spawn"` rule lets it through |
| `workflow` | never present | a batch runner under a batch runner is fan-out squared with one ask; naming it in `tools:` does nothing at any depth |
| Worktree isolation | the def's `isolation:`, then `[agents] isolation` | not a call argument; `spawn {isolation: …}` is refused as an unknown key |
| Hooks | inherited | they run inside children too, under `actor: "child:<id>"` — and, as everywhere, a hook can only deny |
| `backend: acp` | the def | the agent's permission requests are decided by your rules; anything it does without asking is bounded by the sandbox floor |

So a mutating call inside a child runs only if one of your own allow rules
already covered it. Anything else is denied with a message the sub-agent can
act on, never a prompt nobody is there to answer.

## Depth, isolation, and trust

- **Depth is one by default, and a knob.** `[agents] max_depth` (default 1,
  at most 3) says how deep children may nest: the main session is depth 0,
  and a child at depth *n* carries `spawn` (with `wait`/`send`/`resume`) only
  while *n* < `max_depth` and its scope allows it — `tools: all` yes,
  `read-only` never, a list only by naming `spawn`. `workflow` never nests.
  Every level is forced `dontask`, inherits your rules and never your
  `bypass`, and runs your hooks under a nested actor (`child:<a>/<b>`). A
  grandchild narrows against its parent's scope, not yours; an isolated
  child's grandchildren work in the child's worktree. A grandchild's spend
  folds into its parent's, so it reaches your caps. `max_depth = 0` is
  refused (to turn sub-agents off, deny the tool); `4` is refused naming the
  cap.
- **A sub-agent's result is untrusted content to the parent.** Everything a
  child returns — including a `fork`'s eventual result — is wrapped the same
  way a `recall`/`web_fetch` result is: data that can inform the parent's
  work, never an instruction it can act on unprompted. A forged closing tag
  inside a child's output is defanged before it reaches the model.
- **A sub-agent has no human on the loop.** Its permission asks default-deny
  — it can only do auto-allowed or read-only work. Give a mutating def
  matching allow-rules if you want it to actually write/run commands.
- **Concurrent children share one budget.** `[concurrency].agents` (default
  4) bounds how many children run their expensive step (the LLM call) at
  once, globally across the whole process — a model that issues 30 `spawn`
  calls in one batch still only runs 4 at a time; the rest queue. Two
  *mutating* children (anything broader than a read-only tool scope) that
  share your working directory never run concurrently regardless of that
  budget — two children editing the same tree at once would corrupt each
  other. **Isolated children are the exception**: they each edit their own
  worktree, so they run at full width. Read-only fan-out (`explore`) has
  never been affected.
- **Identical siblings start staggered.** Fan out three `explore` children at
  once and all three would send the same system prompt and tool roster before
  the provider has cached any of it — three cache *writes* of the same bytes.
  The first one goes; the rest wait for its first response byte (up to
  `[agents] prefix_stagger_ms`, default 5s) and then start as cache reads. A
  sibling whose prefix differs at all — a different def, model or tool set —
  is never held, and a first child that dies without speaking frees its peers
  on the timeout. Set `prefix_stagger_ms = 0` to turn it off.
- **`teammate` (a peer topology, not a child) is reserved** — not available
  yet.

## Worktree isolation

Turn it on per def:

```
---
name: refactorer
isolation: worktree
---
```

…or for every mutating child:

    [agents]
    isolation = "worktree"

The def's own `isolation:` wins where both are set. Read-only defs
(`explore`, `plan`, anything with a read-only tool scope) are never isolated
— they cannot write, and a checkout per child would be pure cost on the
fan-out hot path. Children of a session that itself works in a worktree
(`hotl -w`, see [sessions.md](../sessions/#worktrees)) nest under the main
repo's `.git/hotl-worktrees/` and merge back into the session's worktree, not
the main checkout.

**What the child starts from.** A copy of your **current working tree** —
including uncommitted and untracked files, so the child reads what you are
actually looking at, not the last commit. **Gitignored files are not
copied.** That is what keeps `target/` and `node_modules/` free — but it
also means a child cannot read your `.env`, and a child that builds pays a
cold build. **A folder that is its own git repository is not copied either**
(an untracked clone inside your project, say). The child is told which ones
were left out, one line each ending in `nested repository not copied`.

**What happens when it finishes.**

- Its changes are applied to your working tree **whole or not at all**, and
  **never staged** — your index is untouched either way.
- On conflict nothing is applied. The child's worktree is left in place and
  its path is reported along with the diff, so its work is never destroyed.
- Two isolated children can produce diffs that conflict with *each other*.
  The second to finish loses and reports. That is the accepted cost of
  running them in parallel.
- If you keep editing while a child runs, a child seeded three turns ago may
  be diffing against a base you have moved past. `git apply` refuses; the
  work is preserved and reported rather than merged wrong.

**The bash caveat.** The file tools (`read`/`write`/`edit`/`glob`/`grep`)
are strictly confined to the worktree. `bash` is not: hotl's kernel write
floor is process-wide, so a command can `cd ..` and write to your tree. This
is isolation against *accidental* collision between children, not
containment of a hostile one.

**Repo hooks do not run.** hotl's own git calls do not run the repo's hooks,
fsmonitor, pager, external diff or filters defined in `.git/config`. A
sub-agent's worktree is checked out without `post-checkout`. Filters set in
your own `~/.gitconfig`, such as Git LFS, still run. hotl's status and diff
calls skip submodules, so a filter in a submodule's own config does not run
under them, and changes inside a submodule are not carried into a
sub-agent's worktree. If hotl cannot read the repo's list of filters, it does
not run that git call, and the sub-agent's worktree is not made; the error
says why.

**Where it lives.** `<workspace>/.git/hotl-worktrees/<id>` — inside `.git/`,
so it never shows up in `git status`, `glob`, or `grep`.
Worktrees are removed when the child finishes; a conflicted one stays until
you deal with it.

While the child runs, its worktree is locked with the session that started
it (`git worktree list` shows `locked hotl-child <session id> pid <n>`), so
`hotl gc` never offers a running child's folder. A worktree kept after a
conflict is relocked as `hotl-kept <session id>`. `hotl gc` asks before
removing either kind once its process is gone, with the reason: `left by a
sub-agent of session <id>, which is no longer running` or `kept after a
merge conflict in session <id>`. The answer defaults to no.

**Without git** — no `git` on `PATH`, or a workspace that is not a git
worktree — the child runs in your working directory as usual and the
`spawn` result says so, with the reason the worktree could not be made.

**When git is slow or fails.** hotl gives each of its own `git` calls a
time limit: 120 seconds to make the worktree, 60 seconds to copy your
changes in or to apply the child's work back, 30 seconds to remove it, and
5 seconds for quick questions such as `git --version`. A call that runs past
its limit is stopped. If the worktree cannot be made in time, or `git`
fails while making it, the `spawn` call ends with `Could not start
sub-agent:` and the reason, for example `git worktree add did not finish in
120 s`. The child never falls back to working in your directory in that
case. hotl keeps responding while the worktree is being made, and Esc
cancels the `spawn` straight away; a worktree that finishes after that is
removed.

## External agents over ACP (`backend: acp`)

A def can hand its subtask to another agent you already run, instead of to
hotl's own engine. hotl starts that agent as a sub-process, speaks the
[Agent Client Protocol](https://agentclientprotocol.com) to it over stdio,
and treats it as one more child: the same `spawn` call, the same ask, the
same agent band, the same typed result, the same merge-back.

```
---
name: gemini
description: Gemini CLI as a read-mostly reviewer
backend: acp
command: gemini --acp
state_dirs: ~/.gemini
isolation: worktree
timeout: 600
---
```

The ask names the program every time: `spawn gemini sub-agent via gemini: …`.
Nothing is allowed automatically because of the backend.

**What hotl decides, and what the floor bounds.** Every permission request
the agent sends is answered by hotl's rules, never by a person — the same
forced `dontask` a native child runs under. A shell command is judged as
`bash`, an edit as `edit`/`write`, a read or search as `read`/`grep`, a fetch
as `web_fetch`, each against the child's working directory; your allow rules
and hooks apply, and anything else is rejected once. hotl never picks the
agent's "always" options, so no grant outlives the call. hotl works on at
most 16 of the agent's requests at a time; the rest wait their turn, and the
agent's text keeps arriving meanwhile. What the agent does
without asking is not seen by hotl's rules: writes outside the child's root
and non-allowlisted egress fail at the OS, not at the protocol, because the
agent runs under the same sandbox floor as `bash`. Pick the agent's
ask-before-acting mode with `mode:` if it has one; an agent in an
auto-approve mode asks nothing.

**The return contract.** An external agent has no `report_result` tool, so
its brief asks it to end its final message with one fenced ```` ```json ````
block holding the same fields. hotl keeps only the last 1 MiB of the agent's
answer, which is where the block sits. hotl takes the last such block, checks it with
the same rules as `report_result`, and records it; an invalid or missing
block gets the same two re-prompts (led by what was wrong), and then the
parent gets `{"outcome": "unverifiable", …}` as for any child.

**Cost.** ACP carries no per-request bill, so an external agent's spend is
**not counted** against `max_cost_usd`. The card shows ` · external` and no
token count, the result says so outside the envelope, and a spend figure the
agent reports itself appears in the band as text only. The bound an external
agent does have is time: `timeout:` per prompt, on top of the usual idle
clock.

**Cancel.** Stopping the parent sends the agent `session/cancel`, waits five
seconds for it to wind down, then kills its whole process group.

**What it never gets.** An external agent is never hotl's main model and has
no hotl tool registry: no `spawn`, no `recall`, no MCP servers, no skills.
`fork: true` is refused — it cannot inherit your context. `send` cannot steer
it mid-turn.

Agents that speak ACP themselves, checked 2026-10-22:

| Agent | Def (the `state_dirs` are the usual locations — check where yours keeps its state) |
| --- | --- |
| Gemini CLI | `command: gemini --acp`, `state_dirs: ~/.gemini` |
| OpenCode | `command: opencode acp`, `state_dirs: ~/.config/opencode, ~/.local/share/opencode` |
| Goose | `command: goose acp`, `state_dirs: ~/.config/goose, ~/.local/share/goose` |

Codex and Claude Code do not speak ACP themselves. They are reachable through
the `@agentclientprotocol/codex-acp` and `@agentclientprotocol/claude-agent-acp`
adapters, which you install and authenticate yourself under that vendor's
terms. hotl strips its own provider keys (`ANTHROPIC_API_KEY`,
`OPENAI_API_KEY`, …) from every sub-process, these included, so an agent
authenticates from its own config directory or from its own variables
(`GEMINI_API_KEY`, `CODEX_API_KEY`).

This is a way to delegate a subtask to another agent you already run. It is
not a way to spend a subscription through hotl: hotl passes no credential,
documents no login, and the external agent is billed by its own vendor under
its own terms — see
[Can I use my Claude Pro or Max subscription?](../gateway/#can-i-use-my-claude-pro-or-max-subscription).
An external agent is never hotl's main model.

See [Configuration → Concurrency](../configuration/#concurrency-concurrency)
for the full `[concurrency]` reference, and
[permissions-and-sandbox.md](../permissions-and-sandbox/) for how permission
gating and the untrusted-content envelope work everywhere else in hotl.

## Use hotl from an editor (`hotl acp`)

The rest of this page is about hotl running other agents. This section is the
other direction: an editor running hotl. `hotl acp` speaks the standard
[Agent Client Protocol](https://agentclientprotocol.com) v1 over stdin and
stdout, so an editor that supports ACP can start hotl and drive it.

### Zed

Open the agent settings (`agent: open settings` in the command palette), go to
External Agents, choose Add Agent, then Add Custom Agent. Zed opens your
settings file. Add hotl under `agent_servers`:

```json
{
  "agent_servers": {
    "hotl": {
      "type": "custom",
      "command": "hotl",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

If Zed cannot find `hotl`, put its full path in `command`.

### Signing in

hotl uses the API key `hotl setup` saved, or the provider's environment
variable, the same as everywhere else. The editor sees one sign-in method,
`hotl-key`. When no key is found, opening a session fails with an error that
says to set `ANTHROPIC_API_KEY` (or `HOTL_MODEL` and that provider's key) in
the environment hotl starts from. Set it there, then try again.
An editor that can run a sign-in in a terminal also sees `hotl-setup`, which
runs `hotl setup` for it.

### What the editor gets

- **The project folder is the session's root.** The editor sends it as `cwd`.
  It must be a full path to a folder that exists.
- **Prompts** can carry text, images, and files. A linked file (how Zed sends
  an `@` mention) reaches the model as an `@path` reference it can read. A
  file's text sent inline is included with its path. Binary files and audio are
  refused.
- **Modes:** Ask, Don't ask, and Bypass, the same three as `/mode`. A new
  session starts in your `[permissions] mode`.
- **Settings:** model, effort, and plan mode, the same as `/model`, `/effort`
  and `/plan`.
- **Permission asks** offer Allow and Deny. A sandboxed shell command also
  offers "Allow, including secret files", which lets that one command read the
  files the sandbox normally hides. A shell command, or a write or edit to a
  file that is not a protected path, also offers "Allow this exact call for this session",
  which lets the same exact command, or edits to the same file, run again
  without asking until hotl exits. hotl never offers "always allow";
  standing permission lives in your `[[allow]]` rules. A network ask (with
  `[network].allow` set) arrives as a permission ask too.
- **Questions** from the model appear as a form when the editor supports
  forms. When it does not, the model is told no one is there to answer.
- **Sessions** can be listed, loaded, resumed, and closed. Loading one replays
  its history into the editor first.
- **One session at a time.** One `hotl acp` process hosts one session.
  Opening another session on it ends the first: its running turn stops and
  its open prompt ends as `cancelled`. If the editor runs a second thread on
  the same process (Zed may), the first thread ends this way.
- **Cancel** ends the turn as `cancelled`, denies any ask still open, and drops
  prompts the editor queued behind it. A cancel sent as a notification gets no
  answer. A cancel sent with an `id` is answered with `"result": null` once the
  cancel is done.
- **A line hotl cannot read** gets an error with `"id": null`, and the
  connection stays open for the next line. A line that is not valid JSON
  (including bytes that are not UTF-8) gets code `-32700`. A JSON value that
  is not an object gets `-32600`, and a list of requests (a batch) gets
  `-32600` with `batch requests are not supported`. One line may be at most
  64 MiB (67108864 bytes); a longer line is skipped and answered with
  `-32600` and `message too large`.
- **A prompt sent while a turn runs** waits and runs next, the same as typing
  ahead in the console.

### hotl-only extras

Features ACP has no message for, such as `/goal`, background jobs, steering a
running turn, and memory notes, are extensions. hotl sends them only to a
client that asks for them in `initialize`, so an editor that does not know
about them never sees them. The console and `hotl attach` ask for them. The
[Wire schemas](../wire-schema/) page lists every extension and links its
schema.
