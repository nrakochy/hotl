---
title: 'The console: hotl'
description: "Drive the hotl agent from a full-screen terminal console: streaming transcript, activity strip, modal permission asks, vim-style input."
---

Drive the agent from a full-screen terminal console — streaming transcript, a loop-motif activity strip, modal permission asks, and a vim-style input editor. Assumes a working agent ([quickstart.md](../quickstart/)).

## Launch

```
hotl                  # new session
hotl <id-prefix>      # continue a specific earlier session
hotl --resume         # pick from recent sessions (numbered list, newest first)
hotl resume [id]      # same thing, spelled as a subcommand
hotl --fork-from <id> # NEW session seeded with that one's history (--keep-turns N for a prefix)
```

In the `--resume` list, type a row's number and press enter. A number that is
not on the list says `type a number from 1 to <N>, or press enter to cancel`
and asks again; after three wrong entries hotl exits with code 2. Enter on an
empty line prints `hotl: no session picked` and exits with code 0.

Resume continues a conversation; fork branches a new one from it, leaving the
original free to keep running. A resumed session opens showing its last 20
turns, with a first line naming `hotl export <id>` when there are more. See
[sessions.md](../sessions/) for the full semantics and for phase pipelines.

Bare `hotl` **is** the console (the `tui` subcommand and the old line-based REPL are gone). It needs a real terminal: piped stdin/stdout exits with a pointer at `hotl -p "prompt"`, the headless path for scripts and CI. So does a terminal that cannot draw a full screen: `TERM=dumb`, or no `TERM` at all outside Windows. Both exit with code 2. `hotl watch` refuses the same terminals the same way.

The console is a pure ACP client of the same engine `-p` headless uses — same permission gate, same session logs.

### What the terminal is told

Three things, all for the terminal's own chrome:

- **The title.** `hotl · <name> — working` / `— waiting on you`, or bare
  `hotl` when idle. The name is the session's `-n`/`/rename` name, else its
  generated title ([sessions.md](../sessions/#resuming)). A `/color` adds
  ` ● <color>` after the name. `hotl watch` reads the name, color and branch
  from it. On quit hotl puts back the title the window had before it
  started.
- **OSC 7501 program status.** `working`, `blocked` (with `kind=permission`
  or `kind=question`), `done`, `error`, `idle`, and `clear` on quit — the
  vocabulary Ghostty's proposal, Pi and Claude Code share, so a terminal that
  implements it can show whether hotl needs you without the pane being
  visible. The message is the session's name or title only, never prompt or
  model text. Written blind (an unknown OSC is ignored) and only outside
  tmux and screen, which swallow it; `HOTL_PROGRAM_STATUS=1` forces it on,
  `=0` turns it off. `hotl watch` still finds the console by its title and
  pane text under tmux.
- **A bell, if you ask for one.** With `[behavior] bell_on_ask = true`, hotl
  rings the terminal bell once each time it starts waiting on you: a
  permission ask, a question, or a network prompt. It is off by default.

Tool-card paths are plain text; OSC 8 hyperlinks are not emitted (tracker row).

## Theming

The console wears the same palette as `hotl watch`, from the same `[settings.theme]` table in `~/.config/hotl/config.toml`:

```toml
[settings.theme]
preset = "warm"       # tokyo-night (the default) | warm | catppuccin | gruvbox | nord | dracula
accent = "#88c0d0"    # optional per-slot #rrggbb overrides
```

### Picking a palette

The first time you open the console with no `[settings.theme]` table in your `config.toml`, hotl shows a picker called "Pick a color palette". It lists the six palettes: `tokyo-night` (the default), `catppuccin`, `gruvbox`, `nord`, `dracula` and `warm`. It opens over the normal screen while the session starts behind it. Moving the cursor repaints the whole screen in that palette, so you see the real thing before you choose.

| Key | Effect |
|---|---|
| `↑` / `↓`, `j` / `k` | Move the cursor. It wraps around. |
| `1`–`6` | Jump to that palette. |
| `Enter` | Choose the highlighted palette and save it. |
| `Esc` | On the first-run screen: keep `tokyo-night` and save it. From `/theme`: put the old palette back and save nothing. |
| `Ctrl-C` | Quit hotl. Nothing is saved. |

The screen is asked once per machine. hotl writes a file named `palette-asked` in its data directory (`<xdg-data>/hotl/`) when you close the screen with a key (`Enter`, `Esc` or `Ctrl-C`), so quitting with `Ctrl-C` does not bring it back. If hotl stops before you close the screen, for example because the session could not start, it asks again next time. `Enter` and `Esc` also save the palette in `config.toml`, so the screen stays away even when hotl cannot write `palette-asked`. A config that already has a `[settings.theme]` table never sees the screen. It is not shown for `hotl -p`, `hotl watch` or `hotl attach`.

Choosing a palette sets `preset` under `[settings.theme]` in `config.toml`, adding that table if it is not there. Your comments and other keys stay as they were, and any per-slot colors you set still apply on top of the palette. If the save fails (for example the file is read-only), the palette still applies for this session and a notice says it was not saved and why.

To change it later, type `/theme` to open the same picker, or `/theme <name>` to switch straight to a palette. A name that is not one of the six changes nothing and lists the valid names. Both save the choice. `hotl watch` reads the same setting, so it wears the palette you chose.

`hotl setup` after a first-run pick still writes the starter file and keeps your palette. This works only when your `config.toml` holds nothing but `[settings]`. See [configuration.md](../configuration/).

### Palette slots

Eight slots: `active` (working), `blocked` (waiting on you), `idle` (settled), `ink`/`muted`/`faint` (text tiers), `accent`, and `band` (the strip background). An unknown preset or invalid color falls back with a one-line warning — the console always launches.

### Making it warmer

Two knobs, one in each table:

- **`preset = "warm"`** — a deliberately low-blue palette (paper-white ink, amber accent, terracotta) instead of the cool blue-grey default.
- **`[settings] density = "comfortable"`** (the default) or `"spacious"` — more room between turns and a wider gutter. `"compact"` is the old edge-to-edge look. See [configuration.md](../configuration/).

**Font size and family are your terminal's job, not hotl's** — like `vim` or `htop`, the app draws onto whatever grid the emulator gives it and can't set the point size or typeface. To go bigger or warmer there, change it in your terminal: Ghostty (`font-size`, `font-family` in `~/.config/ghostty/config`), iTerm2 (Preferences → Profiles → Text), Kitty (`font_size`, `font_family` in `kitty.conf`), Alacritty (`font` in `alacritty.toml`). A warm monospace face — Berkeley Mono, Comic Code, IBM Plex Mono — pairs well with the `warm` preset.

### Colours and terminals

The palettes are written in 24-bit colour. Not every terminal shows 24-bit colour, so hotl works out at start-up how many colours your terminal has and turns each colour into the nearest one it can show. Both the console and `hotl watch` do this. The first rule that matches wins:

1. `HOTL_COLOR` set to `truecolor`, `256`, `16` or `none` picks that level. Any other value is ignored, with one warning at start-up.
2. `NO_COLOR` set to anything but an empty value: no colour.
3. `COLORTERM` set to `truecolor` or `24bit`: 24-bit colour.
4. Windows: 24-bit colour.
5. `TERM` containing `direct`: 24-bit colour.
6. `TERM` containing `256color`: 256 colours.
7. Anything else: the 16 basic colours.

At 256 colours hotl uses only the colour cube and the grey ramp, never the first 16 colours, which many people set to their own scheme. At no colour, all colour is dropped and anything that had a background colour, such as the status strip and its mode badge, is drawn in reverse video instead. A drag selection over such a cell turns the reverse video off, so the selection still shows. Bold, dim and italic text stay as they are.

`hotl doctor` prints the level hotl picked and the rule that picked it. If your terminal shows 24-bit colour but hotl picked 256 (common over SSH, or under a tmux that does not pass `COLORTERM` through), set `HOTL_COLOR=truecolor`.

## The screen

Top to bottom:

1. **Transcript** — every turn carries a marker in the left gutter, so you can see the shape of the conversation by scanning straight down: `❯` your prompts, `●` the assistant (with a `│` bar down a long answer), `✓ ✗ ⊘` tool cards (`✓ bash  cargo test · 2s`), `⤷` steers, `·` dim notices (retries, fallbacks, compaction). In the default `comfortable` density a blank row falls only where the *speaker* changes — you, the model, the harness — so a run of tool cards reads as one block and an answer follows the work it came from without a gap; `spacious` puts one between every item. A session shorter than the screen sits against the strip, so your first prompt appears where the newest row will always be. Inside an assistant answer, headings, bullets, and code get light styling so a long reply is scannable. On a wide terminal prose wraps at `[settings] measure` (110 columns by default) so lines stay readable; cards, code and reports keep the full width. A tab is drawn as spaces up to the next multiple of 4 columns, so tab-indented code, `!` output and the diff in a permission ask keep their columns. With the input empty and no agent band showing, vim Normal `j`/`k` scroll it one row at a time; it snaps back to following the bottom on your next prompt. When the session refuses something a command asked for (a mode change, `/compact`, `/goal`, a rename, a color), a notice names the request and the reason, for example `` `session/set_mode` was refused: … ``.
2. **Activity strip** — one line that tells you what the turn is doing, animated as a loop drawing itself:

   | You see | It means |
   |---|---|
   | `· ─ ·` resting | idle — your move (after a turn it also shows real token usage; before the first turn, a bare `N% ctx` — the context the session already occupies at open, which a resumed session inherits) |
   | the loop drawing itself, then turning · "thinking" | the model is reasoning |
   | the loop turning · "writing · ~N tok" | the reply is streaming (`~N tok` is a chars/4 approximation; exact usage arrives at the end of the turn) |
   | a dot orbiting the loop · tool name | a tool is running |
   | **the loop halted with a gap** · "waiting on you" | a permission ask — the gap is you; nothing moves until you answer |
   | the loop coiling up · "folding history…" | context compaction |

   With `[behavior] max_cost_usd` set, the strip carries a spend meter
   (`$3.20/$5`) from the first threshold crossed — muted below 80% of the
   budget, amber at or past it. No cap, or nothing near it, and the meter is
   not drawn: the strip has one line, and a budget nobody is close to is not
   news. Each threshold (50%, 80%, 100%) also gets one transcript notice, once
   per session.

   When the model has an active `todo_write` checklist, the strip also
   carries a compact `done/total` count — and, while one item is
   `in_progress`, that item's own label (e.g. `2/5 wiring the gate`) — so you
   can see plan progress at a glance without opening the transcript. An
   empty or never-started list shows nothing extra. A step the model marked
   `failed` gets a third number (`3/7 ·1!`): it is neither done nor still
   ahead, and it is the one count worth acting on.

   Steps are typed plan nodes, not bare lines. Each one can carry a stable
   id (`n1`, `n2`, …), the ids of the steps it depends on, a `validate_cmd`
   (the exact command that proves it) or a one-sentence `acceptance`, and
   `replan` for a step whose result is expected to change the rest of the
   plan. Beyond `pending` / `in_progress` / `completed`, a step can be
   `failed` (tried, did not work) or `needs_more_steps` (bigger than one
   step). The model sees the same list back as `[x] [~] [ ] [!] [?]` marks
   with `→ verify: <cmd>` and `⇐ after n1` suffixes.

3. **Input** — a bordered editor sitting on the gutter, its text aligned with your `❯` prompts; on terminals of 30 rows or more a blank row separates it from the strip. The draft grows to a third of the screen before it scrolls. With vim mode on, the title shows `-- INSERT --` / `-- NORMAL --`. A tab in the draft (from a paste, say) is sent to the model as a tab and drawn 4 columns wide.
4. **Agent band** — appears below the input while the turn has sub-agents
   *running* (background `bash` jobs are not band rows: they have no stream,
   only a log file and the `⚙ N` chip — see `/jobs`): `● main` plus one
   summary row per running spawn — `●` marks
   the stream you are watching. A spawn drops off the band the moment it
   settles (the one you are viewing or pointing at stays until you leave
   it), and the band disappears when nothing runs. It is navigated in place:
   `↑`/`↓` (any mode without vim; Normal mode with vim) or `j`/`k` (vim
   Normal) move a highlight over the rows, `Enter` opens the highlighted
   agent's stream — the whole region above the strip swaps to that agent's
   own tool stream — or returns to `main`, and `Esc` backs out. See
   [Navigating the agent band](#navigating-the-agent-band).
5. **Hint row** — the keys that matter right now.

### The plan card

In plan mode the model hands you a plan through `present_plan`, which renders
as a `◆` card: the summary, the numbered steps with the command that verifies
each, and where it was saved. Its last line reads `tab to answer · or just
say what to change`. With an empty draft, press `Tab` to move to the card (in
vim mode, from Insert or Normal with no command half typed); the line and the
hint row then read `a approve and start · r revise · esc back`. `a` approves —
plan mode turns off and the model starts implementing, one step at a time,
verifying each — and `r` dismisses the card so you can say what to change.
`Esc` or any other key moves you back to the draft and types nothing. Without
`Tab`, `a` and `r` are ordinary letters, so a reply such as `add tests too` is
typed, not taken as an answer. Sending a message answers the card too, so a
revision is just the next thing you send. A second plan supersedes the first,
and an answered card keeps the plan but drops its keys.

### Tool cards that stay readable

Consecutive same-tool calls on the same target absorb into one accumulating
card — four paged reads of one file render `✓ read ~/…/app.rs · ×4 · 3s`, not
four rows — and long paths middle-elide in the card (permission asks always
show the full path). A `spawn` card stays one calm line whether running or
settled: a `· N calls` count plus — while it runs — its newest child call as
a muted trailing detail (`spawn  survey · 3 calls · 12s · read src/app.rs`).
The full call list lives in the drill-in: highlight the agent in the band
and press `Enter`.

### Scrolling

| Key | Effect |
|---|---|
| `PageUp` / `PageDown` | Scroll the transcript a screen, less one row so you keep your place |
| `Ctrl-Home` / `Ctrl-End` | Jump to the top / back to following the newest |
| mouse wheel | Scroll three rows a notch |
| `j` / `k` | Move the agent-band highlight (vim Normal, input empty); scroll the transcript one row when no band is shown |

Scrolling moves by screen rows, so every row of an answer taller than the
screen can be reached, and a scrolled-back pane is always full. Scrolling down
to the last screen goes back to following the newest.

`Home` and `End` on their own are line motions in the input, which is why the
document-level jumps are the `Ctrl` pair.

### Navigating the agent band

While the band is showing and the input is empty, `↑`/`↓` move a highlight
over its rows — `main` first, then each running spawn or
[workflow](../workflows/) — clamped at both ends. A workflow is one row
however many agents it runs; its drill-in lists them with a token count
beside each settled one.
Without vim that is any time the band shows; with `vim_mode = true` the
arrows move the highlight from Normal mode only (Insert keeps them for
history recall), and `j`/`k` move it too. The first press engages the
highlight on the row you are watching and moves from there, so `↓` from
`main` lands on the first spawn in one press.

`Enter` on a spawn row opens that agent's live stream; `Enter` on `main`
returns to the transcript. The highlight stays put after `Enter`, so `●`
(the stream you are watching) and the highlight (where you are pointing) are
two independent things that usually coincide. Typing drops the highlight and
lands in the prompt. The wheel and `PageUp`/`PageDown` scroll whichever
stream is shown, by screen rows, and never touch the band.

A spawn you are viewing or pointing at stays listed after it settles (with
its `✓`) until you move off it or back out; a spawn settling *above* the
highlight never shifts it onto another agent. A spawn started with
`background: true` settles the moment its child starts, but its row stays in
the band — wanderer walking, drill-in streaming — across idle, until the
child finishes; then a notice says `sub-agent <id> finished · completed · …`
and the row leaves. `/agents` lists them, `/agents stop <id>` interrupts one.

`Esc` walks back one rung per press: an open agent stream returns to main
(highlight kept), an engaged highlight disengages, and only then does it
interrupt the running turn — with or without a draft in the input, and under
vim from Normal mode.

### Selecting and copying

Drag with the left mouse button and the region highlights; let go and it is on
your clipboard. The hint row confirms with `copied N lines`, and the next key
you press clears both the highlight and the notice.

What you see is what you get. Dragging a transcript line from the left edge
copies the prose without the gutter pad or the role glyph, so pasting a reply
elsewhere gives you the text and nothing else. Start the drag partway into a
line and you get exactly the span you dragged. The input box and hint row have
no spine and copy verbatim.

The copy is the text as it was written, not as the screen broke it. A line
that wrapped onto several rows comes back as one line, with one space where
the screen broke it. A long link cut in the middle comes back whole. Wide
characters such as Chinese, Japanese and emoji come back without a space after
each one, and tool-card rows come back without a leading space.

Selection is a region of the *screen*, not of the conversation, so it cannot
reach above the top of the window — scroll first, then drag. To copy a whole
answer, however long, type `/copy`; `/copy code` copies its last code block.

The copy travels as an [OSC 52][osc52] escape, which needs no helper process
and works over SSH. Two caveats worth knowing:

- Inside tmux it needs `set -g set-clipboard on`.
- A few terminals disable OSC 52 by default as a security measure. There is no
  reply to check, so a refused copy is silent.

Mouse capture is what makes the wheel and the drag work, and it costs you the
terminal's own drag-select. Hold `Shift` to bypass capture on most emulators
and get the real thing back for one drag. To turn things off for good:

| Setting | Effect |
|---|---|
| `[behavior] copy_on_select = false` | Drag does nothing; the wheel still scrolls |
| `[behavior] mouse = false` | No capture at all — the terminal owns the mouse again |
| `HOTL_MOUSE=0` | Same as above, per-run; overrides the config key |

[osc52]: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html#h3-Operating-System-Commands

### Pasting

Multi-line paste works: the terminal hands the whole payload over at once. It
does not submit — press `Enter` when you are ready. (Before bracketed paste, a
ten-line paste arrived as ten `Enter` presses and fired ten turns.)

A paste of three or more lines, or of more than 2,048 bytes however many lines
it has, compacts to a `[Pasted text #1 +N lines]` token instead of flooding
the input box; the full text is held aside and reaches the model verbatim
when you submit. The transcript keeps the token — what you see
is what you typed, not a wall of paste.

While a question is on screen, a paste goes into your typed answer; while
you type a reason after `n` on a permission ask, it goes into the reason.
Line breaks become spaces there. A paste on a permission ask waiting for
`y` or `n`, on a network ask, in the help table or in the colour picker is
dropped, so nothing lands in the draft hidden under it. The mouse wheel
scrolls the open ask or the help table the same way.

Drag an image file onto the terminal and the pasted path becomes an
`[Image #1]` token the same way. On submit, hotl reads the file and sends it
to the model as a real image (png, jpg/jpeg, gif, webp — case-insensitive;
5MB per image, 8 images per prompt, 16MB decoded total per prompt). The
console enforces those same caps itself before sending, so a path that no
longer resolves, an image over a cap, an empty file, or a prompt over the
total all degrade to an inline note on that one attachment — never an error,
and the rest of the prompt still sends. Models whose catalog entry cannot
take images get the text with a one-line omission note instead.

An `@[path]` token in a prompt is replaced, on submit, by that file's
contents, the same as in the shell integration. Only regular files are read,
256 KB per file and 1 MB per prompt; anything else stays in the prompt with a
note saying why, and the rest of the prompt still sends. The files are read
beside the console, so it keeps drawing while they load. If the disk has not
answered in 5 seconds, each token is sent with
`(not read: the disk did not answer in 5 s)`.

`Ctrl-V` pastes the system clipboard directly. A copied screenshot — a
bitmap, not a file — is written to a temp PNG and lands as `[Image #1]`
exactly like a dropped file; copied text inserts as an ordinary paste;
nothing pastable leaves a one-line notice. Linux needs X11 or Wayland.
Terminals that own `Ctrl-V` themselves (Windows Terminal) still deliver text
as a bracketed paste but never an image. The clipboard is read beside the
console, so keys you type while a large screenshot is saved are handled at
once, and the paste lands wherever the cursor is when it is ready. Pasted
PNGs go in one temp folder per console, removed when you quit, so a pasted
image recalled from history in a later session is sent as a note that the
file could not be attached.

Images and `@[path]` files load beside the console when you submit, so the
console keeps drawing and taking keys while they do. Messages still leave in
the order you sent them: one sent while an earlier one is loading waits for
it. Your answer to a permission question is not held behind them. Images
that the disk has not handed over within 5 seconds of submitting are left
out, each with the note `could not be attached: the disk did not answer in
5 s`, and the rest of the message still sends.

Past roughly 24MB of base64 (~18MB of image data) alive in the session's
live context, hotl folds older history to make room.

Tokens are ordinary text, and `Backspace` only swallows one whole while a
live attachment backs it — the same bracketed text typed by hand deletes one
character, like anywhere else. Editing inside a real token turns it back
into literal text (its held content is dropped at submit). Recall (`↑`/`↓`)
and prompt history both replay the expanded text — the path, not
`[Image #1]` — so a recalled entry is self-contained.

### Model thinking

When the provider returns reasoning, it renders dimmed under a faint spine,
collapsed to the first three lines with a `[+N lines · ctrl-t]` trailer.
`Ctrl-T` toggles the full text. `HOTL_THINKING=0` turns extended thinking off
at the engine, which is what you want if you are not reading it — it is billed
either way.

A thinking block that goes quiet for two minutes while the connection keeps
pinging is dropped and the sample retried (`retrying (attempt 1) — thinking
block stalled for 120s`). The reasoning that already streamed stays on
screen — it is still true — and a second block follows. `[provider]
thinking_stall_secs` changes the number.

By default the console makes no sound; what needs you is shown, not rung. `hotl watch` is the thing that pings across panes. To hear a bell when hotl starts waiting on you, set `[behavior] bell_on_ask = true` (see [What the terminal is told](#what-the-terminal-is-told)).

## Prompting and steering

Type and press `Enter` to prompt. **Typing while a turn runs is steering**: submit and it becomes a pinned `⤷` chip — dim while queued, and the engine folds it in at the next step. To start a new line instead of sending, press `Alt-Enter` or `Ctrl-J`, or end the line with `\` and press `Enter` (the `\` is removed). `Shift-Enter` works too when the terminal reports it: hotl asks the terminal at start-up, and the help overlay (`?`) names `shift-enter` only when the answer was yes. Terminal.app, default iTerm2 and tmux usually do not report it; see [troubleshooting](../troubleshooting/#colours-and-the-terminal).

### Editing the prompt

The input is a real line editor whether or not [vim keys](#vim-keys) are on:

| Key | Effect |
|---|---|
| `←` `→` / `Home` `End` | Move one character (across line breaks) / to the line's ends |
| `Alt-←` / `Alt-→`, `Ctrl-←` / `Ctrl-→`, `Alt-B` / `Alt-F` | Move by one word (`Option-←` / `Option-→` on a Mac terminal arrive as `Alt-B` / `Alt-F`) |
| `Alt-D` / `Alt-Backspace` | Delete the word after / before the cursor |
| `Alt-Enter`, `Ctrl-J`, `\` then `Enter` | New line; `Shift-Enter` too when the terminal reports it |
| `Ctrl-A` / `Ctrl-E` | Line start / line end, as in readline |
| `Ctrl-K` / `Ctrl-U` | Delete to the end / to the start of the line |
| `Ctrl-W` | Delete the word before the cursor |
| `Delete` | Delete forward — a whole `[Image #N]` / `[Pasted text …]` token when one starts at the cursor, as `Backspace` does behind one |
| `Ctrl-G` | Open the input in `$EDITOR` (see [below](#the-editor-escape-hatch)) |
| `Ctrl-V` | Paste the system clipboard — an image lands as `[Image #N]` (see [Pasting](#pasting)) |

Any other `Alt` + letter does nothing, so it never types a stray letter. A character typed with `AltGr` (which Windows reports as `Ctrl` + `Alt`) is typed as usual. A `\` before `Enter` starts a new line only when it is the last character of the line and the cursor is right after it; anywhere else `Enter` sends.

There is no kill ring: `Ctrl-K`/`Ctrl-U`/`Ctrl-W` discard what they delete. Vim mode's registers are the power path. Under a tmux `Ctrl-A` prefix the terminal eats line-start; `Home` remains.

## History recall

Your submitted prompts are remembered across sessions (shell-style), stored under `[history]` in `config.toml` ([configuration.md](../configuration/)).

- **`↑` / `↓`** — walk previous prompts. Recall triggers only at the buffer's edge: `↑` from the **first** line steps to an older prompt, `↓` from the **last** line steps to a newer one; anywhere else the arrows just move the cursor between lines. What's on the line when you start walking becomes a **prefix filter** — type `git ` then `↑` and you only cycle prompts that began with `git `. An empty line walks everything. Your in-progress text is saved and comes back when you press `↓` past the newest match; editing a recalled prompt keeps it and drops you out of recall. While the agent band is showing and the input is empty, `↑`/`↓` move the band highlight instead (with `vim_mode = true` only from Normal mode — Insert always recalls).
- **`Ctrl-R`** — reverse-incremental search. The input line becomes `(reverse-i-search)'query': match`; each character narrows to the most recent prompt containing it, and pressing `Ctrl-R` again steps to the next older match. `Enter` drops the match into the input to edit or send; `Esc` cancels and restores what you had.

Only prompts that start a turn are saved to disk — steers and `/slash` commands aren't, though the running session still recalls everything you typed. Consecutive duplicates are collapsed, and the file is size-bounded (see `[history]`). Vim `k`/`j` remain pure cursor/scroll motion — recall is on the arrows.

## Slash commands

A line starting with `/` is handled locally and never becomes a prompt on its
own when its first word, without the slash, is a command, a skill or a saved
workflow. When the first word has another `/` in it, as in
`/etc/hosts has a duplicate entry`, the line is a path and is sent as an
ordinary prompt (and kept in prompt history like one). Any other word is an
unknown command: nothing is sent, the line stays in the input to fix, and the
notice names the nearest command when one is a typo or two away or starts
with the word:
`unknown command /exti — did you mean /exit? (/help lists commands)`.

| Command | Effect |
|---|---|
| `/rename <name>` | Rename the session (1–64 chars, no `●` or `⎇`); the badge and terminal title follow. |
| `/color [name\|default]` | Color this session's input border, so side-by-side sessions are easy to tell apart: `red`, `blue`, `green`, `yellow`, `purple`, `orange`, `pink` or `cyan`; `default` resets it; `random` picks one. Bare `/color` lists them and leaves `/color ` in the input to finish; a word that is none of them changes nothing and reads `no color "<word>" — /color lists them`. Saved with the session, so a resume keeps it, and `hotl watch` shows it as a dot. |
| `/plan [on\|off\|<task>]` | Toggle plan mode: `write`/`edit` always ask, everything else follows the mode (see [permissions-and-sandbox.md](../permissions-and-sandbox/)). Bare `/plan` toggles; `on`/`off` are for scripted input. `/plan <task>` turns plan mode on and sends `<task>` as your prompt (queued if a turn is running). |
| `/theme [name]` | Pick the color palette: `tokyo-night`, `catppuccin`, `gruvbox`, `nord`, `dracula` or `warm`. Bare `/theme` opens the picker with a live preview (`Esc` puts the old palette back). `/theme <name>` switches at once. A palette you choose is saved to `[settings.theme] preset` in `config.toml`; `Esc` saves nothing. See [Picking a palette](#picking-a-palette). |
| `/mode [ask\|bypass\|dontask]` | Switch to that permission mode; the notice says what it means, such as `mode bypass — tool calls now run without asking`. Bare `/mode` names the mode in use. An unknown name prints usage and changes nothing; `/mode plan` points you at `/plan`. |
| `/effort [level]` | Set the reasoning depth: `low` \| `medium` \| `high` \| `xhigh` \| `max`, or `default` to hand it back to the provider. Bare `/effort` reports the current rung rather than cycling — five rungs are not a toggle. Recorded durably, so `hotl resume` keeps it. See [configuration.md](../configuration/#reasoning-effort-provider-effort). |
| `/goal [condition]` | Run until a condition is met. **Checks the harness can decide itself, it decides itself** — no model, no tokens: `tests_green("<command>")` (an observed run of that exact command that exited 0 *after* the last edit — text saying the tests passed never counts), `file_exists("<path>")`, `output_matches("<command>", "<glob>")` (what that run actually printed), `no_edits_since_verify`, and `turns <= N`, combined with `and` / `or` / parentheses (`and` binds tighter). Outside a check's parentheses an apostrophe is just a letter (`don't stop`), and a double-quoted phrase keeps its words together, `and` and `or` included, as long as a closing double quote follows. A false check settles the turn on the spot; anything else in the condition is ordinary prose, and only that remainder goes to the evaluator. A condition that is entirely prose behaves exactly as it always did. For the prose half, a small fast evaluator judges the condition against the conversation — *not yet* and the agent keeps going with the verdict's reason as guidance, *met* or *impossible* and the goal clears with a transcript notice. The evaluator works to a rubric — a claim without a command result is not evidence — and it reads the harness's own record of what each plan step's `validate_cmd` did, not the transcript's account of it. **It cannot say met while a validation is red, stale or never run**: the harness overrides that verdict and names the command. Both the agent and the evaluator see where the loop stands (`turn 3 · 12m elapsed · 41.2k in / 3.1k out`), so a turn or time bound written into the condition is judged against real numbers. Setting a goal while idle starts the turn at once, with the condition itself as the prompt; setting one mid-turn only arms the check for when that turn ends. `◎ /goal active · Nm` rides the status strip meanwhile. `Esc` while the evaluator runs ends the turn as stopped, with no verdict, and the goal stays set. `/context` still answers while the evaluator runs. Eight consecutive turns in which no tool ran pause the loop — the goal stays set, and your next prompt re-arms it; a turn that ran a tool resets the count, so a goal making progress is never cut short. An error only you can fix (a revoked key, a 401/403, a context window compaction can no longer make room in) clears the goal instead of retrying against it; a rate limit or an outage leaves it armed. Bare `/goal` reports the condition, elapsed time, turns taken, what the loop has spent (the evaluator's own calls included) the evaluator's last reason, and what the harness saw each `validate_cmd` do — and, once nothing is active, the goal that resolved last. `/goal clear` (or `stop`/`off`/`reset`/`none`/`cancel`) ends it early and echoes what it ended. There is no built-in cap on turns that make progress — bound that in the condition itself ("…or stop after 20 turns"). An active goal survives `hotl resume` (counters restart); an achieved, errored or cleared one does not. Headless: `hotl --goal "<condition>"` runs the loop in one invocation with the condition as the prompt; add `-p "<prompt>"` to open with a different first prompt. |
| `/reload` | Re-read `config.toml` without losing the session (see [Reloading config](#reloading-config)). |
| `/help` | Open the help overlay. `?` only works from an empty input; this works whatever you have typed. The overlay is generated from the live command table and the keymap: the keys, then every command with what it does, and last the address of these docs. It shows vim keys only when `vim_mode` is on; `PgUp` / `PgDn` scroll it on a short terminal. |
| `/model [provider/model\|default]` | Switch the session model. Lands when the turn ends — queued while a turn runs, never mid-turn and never at a fold inside a turn — and is recorded durably, so `hotl resume` keeps it. A bare name means `anthropic/`; `default` returns to the configured model. The strip changes only when the engine has switched, and the notice says the prefix cache is cold: the next turn re-writes the whole context. Effort and mode are untouched. A switch to another dialect drops the other dialect's thinking at the wire and keeps it in the log, so switching back restores it. Sub-agents keep the model they started on. A model whose window cannot hold the current context is refused — `/compact` first. A queued switch is checked again when the turn ends; if the context no longer fits, the notice reads `model not switched: …` and the model stays as it was. Bare `/model` names the running model. See [configuration.md](../configuration/#switching-models-model-provider-fallback_models). |
| `/status` | What this session is running: name, model, permission mode and plan state, reasoning effort, context window, todo count. It ends with `· /permissions /cost /context for more`. |
| `/context` | What is *filling* the window, by source (see [The context report](#the-context-report)). Safe to run mid-turn. |
| `/remember [note]` | Keep one note for every future session in this project. With a note: only while idle and only under `[memory] mode = "read-write"`; the same y/n modal a tool ask uses confirms it, then the line is appended to the project's `MEMORY.md` in the data dir and the notice says `remembered — loads next session`. Bare `/remember` lists the notes, the file, its size against the 16 KiB cap and the dial — any time. See [configuration.md](../configuration/#memory-memory). |
| `/compact [focus]` | Fold earlier history into the typed summary now, instead of waiting for the 80% rung. With a focus, the summary keeps everything about it in full. Runs when the current turn ends if one is running; the strip reads `folding history…` while it works and the notice says what it cost. `Esc` while it works stops it before anything is folded (`compaction stopped`); once the summary is back, the fold finishes. While it works, `/context` still answers, from the history before the fold, and a prompt you send runs after the fold, in the order sent. See [Folding on purpose](#folding-on-purpose). |
| `/jobs [stop <id>]` | Background `bash` jobs in this session: id, state, elapsed time and command, one row each. Every running job is listed, plus the 32 most recently finished; older finished jobs leave the list, and their files stay on disk; `/jobs stop <id>` kills a job's whole process tree (the `rc` file then reads `killed:SIGKILL`). While jobs run the strip shows `⚙ N`; when one ends a notice says `job <id> ended · exit 0 · 4m 12s`. Jobs are not agent-band rows — a job has no stream to drill into; its log is a file (`read` it, or `tail -n 50`). |
| `/agents [stop <id>]` | This session's sub-agents (`spawn`), running and finished: id, agent type, state, elapsed time and brief, one row each; `/agents stop <id>` interrupts a running one or closes a finished one. A background child's row also lives in the agent band until it finishes. See [agents.md](../agents/#background-sub-agents-wait-send-resume). |
| `/workflows` | Every run of the `workflow` tool this process has started, with per-phase progress, tokens and elapsed time — live, so safe mid-run. See [workflows.md](../workflows/#watching-it). |
| `/cost` | Session token totals and, when the provider reports one, cost. |
| `/permissions [forget <n>\|<host>\|all]` | What is allowed in this session: the permission mode and plan state, the allow and deny rules from `config.toml` (rules from the admin file read `(admin)`), the session passes you gave with `a`, numbered, and the hosts you allowed or denied at a network ask. An empty group reads `none`. `/permissions forget <n>` removes session pass `n` (`forgot session pass 1 (bash cargo test -p hotl-tui)`); `/permissions forget <host>` removes your answer for that host, so the next connection asks again (`forgot "example.com" — it will ask again`); `/permissions forget all` removes every session pass and every host answer (`forgot 2 session passes and 2 hosts`). Anything else reads `nothing matches "<what you typed>"`. Works while a turn runs. Rules in `config.toml` are not changed here; edit the file and `/reload`. See [permissions-and-sandbox](../permissions-and-sandbox/#lasting-rules-are-a-file-you-edit-a-session-pass-is-one-key). |
| `/copy [code]` | Put the last answer on the clipboard exactly as the model wrote it, markdown included. `/copy code` copies that answer's last code block instead, without the ```` ``` ```` lines around it; a block still being written does not count. It uses the same routes as a drag copy (see [Selecting and copying](#selecting-and-copying)), and the hint below the input says how many lines it copied. With no answer yet the notice reads `nothing to copy yet`; with no finished code block in the last answer, `no code block in the last answer`. |
| `/btw <question>` | A side question the model answers but will not remember: one extra sample, on the model the session is using now, over the same cached prefix the turn uses (cache-read prices for the whole history), the answer as a muted `?` card, nothing in the transcript or the log beyond the spend. Works mid-turn. A tool call the aside wanted is reported, never run. |
| `/review [target]` | Spawn the built-in read-only reviewer on a file, a diff, a commit range, or (bare) the working tree, and relay its findings. A built-in, so a skill named `review` is shadowed — rename the skill. See [agents.md](../agents/#reviewing-with-review). |
| `/clear` | Clear the **transcript view**. The session log and the model's context are untouched. |
| `/resume [n\|id\|name]` | Switch this console to another saved session — `hotl -r` without leaving. Bare `/resume` lists the 20 newest (`/resume --search <text>` only those mentioning the text); `/resume <number>` picks a listed row, and an id prefix or a session name works as with `-r`. Idle only: the session you leave is interrupted and stays on disk. The view shows the last 20 turns of the session you switched to, as `-r` does ([sessions.md](../sessions/#resuming)); the strip, title, mode and todos follow it. |
| `/quit` | Leave the console (the session log is already on disk). `/exit` does the same. |
| `/<skill> [args]` | Load one of your skills by name and follow it, with the rest of the line passed as arguments — they fill the body's `$ARGUMENTS` / `$1` placeholders at load ([skills.md](../skills/#forcing-one-yourself)) — and any attached images ride along too. |
| `/<workflow> [args]` | Run a saved workflow recipe (`~/.config/hotl/workflows/<name>.toml`) with the rest of the line as its arguments. Names resolve builtin → skill → workflow, so a recipe named like a skill is unreachable here (and hidden from completion); rename it. |
| `!<command>` | Run a shell command in the session's folder, as you, outside the sandbox and with no permission prompt. Stops after 120 seconds; `Esc` cancels it. While it runs the card counts up: `running… 12s`. Color codes are removed, and output over 50 KB keeps its first 10 KB and last 40 KB with a line saying how much was left out. The output shows as a card in the transcript and is shared with the model as context for your next message. It never starts a turn, and it works while a turn is running. |

Typing `/` opens a menu of every command and skill, filtered as you keep
typing: `↑` / `↓` pick, `Tab` completes the highlighted name, `Enter` runs
it, `Esc` dismisses. The descriptions beside each skill come from its
roster entry and cost nothing by default: the always-sent tool description
omits them, and the model only sees one if it explicitly queries the skill
tool for it.

Built-ins are matched first, so a skill named `rename` cannot shadow
`/rename`. Any other name is looked up in your skill roster — bare
(`/brainstorming`) or qualified (`/superpowers:brainstorming`). A name that
matches nothing stays in the input, prints the unknown-command notice and
costs you no turn.

`/<skill>` exists because the agent is shown a compact index rather than every
skill's description ([skills.md](../skills/)); when it doesn't
reach for the skill you had in mind, this is how you hand it over directly.

### The context report

`/context` answers "what is filling my context window, and how much room is
left?" It prints into the scrollback rather than taking over the screen, and
it is a **read**: it appends nothing to the session and starts no turn, so
unlike `/reload` it is safe to run while a turn is running.

```
· Context Usage — claude-opus-5 · 1.0M window
·
·   ▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁
·
·   reported     241.3k / 1.0M  (24%)  last turn
·   estimated    262.8k / 1.0M  (26%)  rows below
·
·   ▣ system prompt    5.3k   (0.5%)
·   ▣ tool schemas    14.4k   (1.4%)
·   ◆ memory           1.8k   (0.2%)
·   ▪ messages       102.4k  (10.2%)
·   ▪ tool results   138.8k  (13.9%)
·   ▫ free space     737.2k  (73.7%)
```

**Two totals, on purpose.** `reported` is the provider's exact figure for the
last turn — accurate, but a single number with no breakdown. `estimated` is
hotl's own per-item accounting, the same ruler that decides when to fold
history, and it deliberately overcounts so that estimation error causes an
early fold rather than an overflow. Showing both means the gap between them is
visible: that gap *is* the overcount margin. Free space is computed from
whichever total is larger, so the report may understate your remaining room
but never overstates it. Before the first turn there is no `reported` line.

**The rows** cover everything in the window exactly once — every item lands in
one row, and the rows sum to the estimate. Zero rows are hidden.

| Group | Rows |
|---|---|
| `▣` stable prefix | system prompt, tool schemas, skills roster, agents roster |
| `◆` session preamble | project instructions, memory, todos |
| `▪` conversation | messages, tool results, folded history, harness injections, images |
| `▫` free space | turns red below 15% |

The shape carries the grouping and the color separates rows within a group, so
the table still reads on a monochrome terminal. `skills roster` and `agents
roster` get their own rows because the `skill` and `spawn` tools carry their
whole roster inside the schema hotl sends every turn — they are often the
largest single line in the prefix. `harness injections` is where system
reminders, doom-loop nudges, retry feedback and sub-agent results land;
a large sub-agent result is the single biggest surprise a session can hit,
which is why it is not folded into `messages`.

The meter is the same numbers as one row, colored per row in table order. On a
terminal narrower than about 24 content columns it is dropped rather than
rendered as a misleading two-cell bar.

`/context` is TUI-only. It describes a live session's assembled context, and
`hotl -p` builds one, runs it and exits — there is no session left to measure.
Under `hotl acp` the same thing is a `_hotl/session/context` call. The reply is
the `context_report` itself.

### Reloading config

`/reload` picks up `config.toml` edits without ending the session. It re-reads
the file, rebuilds the engine from it, and re-opens your session onto the new
one — the transcript stays on screen, and the model keeps its context, todos,
name and permission mode. Everything the engine owns reloads: `[provider]
model`, `[[allow]]` rules, `[[mcp]]` servers, `[[hook]]`, the skill roster,
`system-prompt.md`, `[context]`. So do the console's own settings: theme,
density, `vim_mode`, `mouse`, `copy_on_select`, `bell_on_ask`.

It reports what it got — `config reloaded — model … · mode … · N skill(s)` —
and any warnings the reload produced. If the file does not parse, or the
provider it names cannot be selected, **nothing changes**: the running engine
keeps serving and the notice says the previous config is still live.

Two things it deliberately does not do:

- **It refuses while a turn is running.** Rebuilding replaces the session, and
  the reply in flight would go with it. Let the turn finish, or press `Esc`
  twice to take control back, then reload. Abandoning work stays your call.
- **It does not override a posture you chose.** `/mode` and `/plan` are both
  logged with the session, so a session running `dontask` because you asked for
  `dontask` still runs it after a reload, and a session you put in plan mode
  stays there — the same inheritance `hotl resume` gives you. A session that
  never set either has none of its own, so it picks up the reloaded
  `[permissions]` values. Either way the notice and the badge name what you
  ended up with; the badge is always what the engine is actually enforcing.

Some settings are fixed for the life of the process and a reload will not move
them. Restart hotl to change these:

| Setting | Why |
|---|---|
| `[sandbox]` extras | Installed once, before the first tool can run |
| `[network]` egress | Same — and widening egress mid-process would be a hole, not a feature |
| `[behavior] sandbox` | The confinement probe has already run |
| `[concurrency] worker_threads` / `blocking_threads` | Resolved before the async runtime exists |
| `[history]` | The recall ring is loaded at startup; re-reading it would drop prompts submitted since |

Under `hotl acp` the same thing is a `_hotl/session/reload_config` call, so an editor
or orchestrator embedding hotl gets it too. Likewise `/compact` is
`_hotl/session/fold` with an optional `focus`; it answers `{"queued": true}` when a
turn is running. `/model` is the standard `session/set_config_option` with
`configId: "model"`. The switch waits for the turn boundary, and a
`config_option_update` tells every client when it lands. `/effort` and `/plan`
are the `effort` and `plan` options of the same call, and `/mode` is the
standard `session/set_mode`.
`/color` is `_hotl/session/set_color` with a `color` name or `null`; an unknown name
is an error (the console resolves its random pick before it sends), and the
open reply carries the session's `color` when it has one.
`/remember` is `_hotl/session/remember`: with a `note` the confirm arrives as the
ordinary `session/request_permission` while the request is in flight and the
reply is `{"ok": true}` or the refusal; without one the reply is the
`memory_report`.

### Folding on purpose

The ladder folds for the window, at 80%. `/compact` folds for the work: before
a phase switch, before a long pause, before handing the session to a cheaper
model. It runs the same typed summary the ladder does — nothing new is folded,
and there is still no `compact` tool the model can call (a model that could
fold its own history would fold away the corrections it dislikes).

A focus — `/compact the auth refactor` — adds one paragraph to the summarize
prompt asking the digest to carry everything about it through STATE,
DECISIONS, FILES and NEXT in full. The focus is recorded on the log entry and
never becomes part of the conversation. If a turn is running, the fold waits
for it to end and runs before the next queued prompt; it never interrupts, and
a `/goal` loop's continuation is not a boundary — the fold waits for the loop
to pause or finish. A second `/compact` before the first ran replaces it.

The notice names the focus and the digest's cost (`history folded · focus: … ·
digest 2.1k in / 420 out`); the strip adds `folded 2.5k · rewrite ~41k` — what
the next turn will write back into the cache — and the ctx chip drops to the
engine's estimate at once. The digest's spend joins the totals at the next
turn's result, so `/cost` lags one turn. When nothing can fold (a fresh
session), the notice says so.

### The permission-mode badge

The strip **always** shows the session's permission mode, next to the session
name. Read it before you walk away from a run.

The mode it shows is the one the engine is actually enforcing: it arrives from
the server when the session opens and again whenever it changes, so it is never
a guess. If a build coerces your request — a `security-enforced` build forces
`bypass` back to `ask` — the badge shows what you got, not what you asked for.
`bypass` and `dontask` wear the blocked color, because in those modes nobody is
being consulted before a tool runs.

Plan mode is the other half of the posture, so the badge carries both: with it
on the chip reads `plan · bypass` and takes the accent color, because plan is
something you deliberately chose rather than a default you inherited.

**`hotl setup` writes `mode = "bypass"`.** If you took the setup default, your
sessions approve mutating tool calls without asking. `/mode ask` switches back,
and `/plan` narrows just the file edits without giving up the shell.

Switching either axis never starts a turn — it's session bookkeeping, and both
are durable (`hotl resume` restores the posture you left the session in).

## Permission asks

An ask freezes the loop (the gap glyph) and opens a modal with the tool summary — and a loud `⚠` line when a protected path is involved. The last line of the box names the keys: `y allow once · n deny · type a reason after n` on a tool ask, `y allow once · s allow + credential reads (this command only) · n deny` on a shell command that may read credential files (with `a allow for this session` before `n deny` when the session pass below is offered), and `y allow this host for the session · n deny` on a network ask. `y` allows at once, with no `Enter`. Capital `Y`, `N` and `S` work too; a letter typed with `Ctrl`, `Alt` or `Cmd` held does nothing on the card. `n` starts a deny: type an optional reason, `Enter` sends it (the reason goes to the model verbatim; `Esc` backs out of the deny). The modal sizes itself to its content; a long diff line clips at its edge with `…` rather than wrapping. A write or edit ask shows the first 40 rows of its diff; when there are more, the next row reads `[+N more lines · d shows all]` and the keys read `y allow once · d whole diff · n deny · type a reason after n`. `d` (or `D`) shows the whole diff, up to 2,000 rows, and `d` again goes back to the first 40. A shell command ask shows the whole command, not a shortened summary: its title reads `run this shell command?` (`run this shell command in the background?` for a background job), the line under it says in plain words what the sandbox limits, such as `sandbox on: writes limited to this folder and the temp folder · secret-looking variables hidden` (with `and N more from [sandbox].writable` when you listed extra folders or files, and `secret-looking variables passed (HOTL_SCRUB_ENV_STRICT=0)` when you turned the hiding off), `NO SANDBOX on this machine: this command can change anything you can` or `· network off`, and below that each line of the command is its own row, in order. A line wider than the box wraps onto the rows below it, each starting with `↳`, so every character of it can be read and one line of the script still reads as one line; a line longer than 2,000 characters is cut there with `…`, and a script longer than 400 lines ends with `[+N more lines]`. Characters a terminal would act on or not draw are shown as escapes, never removed: an escape character reads `\x1b`, a carriage return `\x0d`, a zero-width or direction-changing character such as U+202E `\u{202e}`, and a space that is not a plain space (a no-break space, for example) `\u{a0}`. The same goes for the one-line summary, the rows of a diff and the host on a network ask. The title, the sandbox line and the `⚠` line stay at the top and the keys stay at the bottom; only the diff or the command between them scrolls. When it is taller than the box, its last row reads `… N more rows · pgdn` and, once you have paged down, its first row reads `… N rows above · pgup`. `PgUp`/`PgDn` page through it. Paging stops at the last screen, so one `PgUp` always moves back. On a very short terminal the summary is cut before the keys are. The hint row under the input names what the other keys do: `pgup/pgdn scroll · esc stop the turn · ctrl-c stop, again to quit` on a tool ask and `esc stop the turn · ctrl-c stop, again to quit` on a network ask. When the ask came while nothing was running, `Esc` denies it instead, and the row reads `pgup/pgdn scroll · esc deny · ctrl-c stop, again to quit` (`esc deny · ctrl-c stop, again to quit` on a network ask).

When an ask can be allowed for the rest of the session (a shell command, or a write or edit to a file, that is not a protected path), a faint row above the keys says what that would cover, such as `a allows: this exact command text, whatever it runs, until hotl exits` or `a allows: edits to src/lib.rs, until hotl exits`, and the keys read `y allow once · a allow for this session · n deny · type a reason after n`. `a` (or `A`) allows the call and lets the same command, or edits to the same file, run again without asking until hotl exits; the transcript notes `allowed for this session: <what> · /permissions lists and removes these`. Nothing is written to your config, and resuming the session does not bring it back. On an ask that does not offer it, `a` does nothing. See [permissions-and-sandbox](../permissions-and-sandbox/#lasting-rules-are-a-file-you-edit-a-session-pass-is-one-key) for exactly what it covers.

A new ask ignores keys until you have stopped typing for half a second, so a `y` typed into your next message cannot approve a command you have not read; each ignored key starts the half second again, and the box reads `hold on · keys are ignored until you stop typing for a moment` until it takes keys. `Ctrl-C`, `PgUp`, `PgDn`, `↑` and `↓` always work, and the same wait applies to a network ask, to a question, and to the next ask in line when you answer one.

Asks wait in line. If a second one arrives (a network ask while a tool ask is open, or two hosts reached close together), the first stays on screen and the second appears after you answer it; the box title shows how many are waiting, as in `waiting on you (1 of 3)`. A tool finishing or the model writing never clears an open ask. When a turn ends or you take control back with a second `Esc`, the tool asks and questions that belonged to that turn are cleared. A network ask always stays until you answer it, even one that came while a turn was running, because a background job may be the one waiting on it; answering it leaves the console idle, and once nothing is running `Esc` on it denies the host for the session, as `n` does. If the connection that asked has already given up, your answer changes nothing.

## Questions

The agent can also ask a **structured question** (`ask_user`) — a header, a prompt, and 2–4 numbered options — when it hits a genuine ambiguity instead of guessing. It freezes the loop the same way a permission ask does (same gap glyph, same "waiting on you" strip), but **it is not a permission ask**: answering it never authorizes any tool, it only supplies text the model reads on its next turn.

Press a digit (`1`–`4`) to pick that option, or move the `›` cursor with `↑`/`↓` and press `Enter` — either submits immediately, no confirm step. To answer with something not listed, just start typing: the modal switches to free text, `Enter` submits it, `Esc` clears it back to the picker. `Esc` on the picker itself stops the turn, as on a permission ask; when the question came while nothing was running, it dismisses the question with no answer. The hint row reads `↑↓ or 1-9 pick · enter choose · type for free text · esc clear/interrupt`, or `… esc clear/dismiss` when the question came while nothing was running.

In headless (`-p`) or JSON mode there is no one to ask, so the question resolves immediately to a documented "no human available" answer and the model proceeds on its own judgment — it never hangs a scripted run.

## Interrupting

- `Esc` — interrupt the running turn. It works with a draft in the input
  too, and the draft stays where it is. The hint row then reads
  `esc again takes control back · ctrl-c quits`. A second `Esc` gives you
  the prompt back without waiting for the turn to wind down, and the
  transcript says `control is yours · the turn is abandoned · edits already
  made are kept`: files the turn already changed stay changed. When a shell
  command from the model was running in that turn, the line ends
  `· a stop was sent to the running command`: the interrupt asks that
  command to stop.
  With `vim_mode = true` the interrupt fires from **Normal** mode only —
  `Esc` in Insert just changes mode (so it is `Esc Esc` from a fresh
  prompt), and a shown agent stream or a band highlight backs out first,
  one rung per press.
- `Ctrl-C` — while a turn runs, interrupt it; a second press quits.
  With nothing running it never quits on the first press. With a draft in
  the input, it clears the draft and its pasted attachments, and the hint
  row reads `draft cleared (↑ brings it back) · ctrl-c again to quit`;
  `↑` brings the draft back. With the input empty, the hint row reads
  `ctrl-c again to quit`, and a second `Ctrl-C` within 2 seconds quits. Any
  other key, or 2 seconds passing, cancels it. `/quit` quits at once.

While a turn runs, the hint row reads
`esc interrupt · enter steer · ctrl-t thinking · ctrl-o tools · ? help`, or
`esc interrupt · enter steer · alt-enter newline` once you type. With nothing
running and a draft in the input it reads
`enter send · alt-enter newline · ctrl-c clear`, and with the input empty
`? help · / commands · ↑↓ history · ctrl-r search · ctrl-g editor`.

## Vim keys

**Off by default** — the input editor is a plain insert-mode field unless you ask for more. Opt in with `vim_mode = true` under `[behavior]` in `config.toml` ([configuration.md](../configuration/)). Note that turning it on gives `Esc` its Normal-mode meaning: `Esc` in Insert never interrupts a turn — the interrupt is `Esc` again from Normal, or `Ctrl-C` from anywhere.

(`hotl watch`'s own `[settings] vim_mode` is a separate key and stays **on**: there the vim letters are additive over a read-only list, and arrows/`enter`/`q`/`r` work either way.)

| Keys | Do |
|---|---|
| `Esc` / `i a I A o O` | Normal mode / back to Insert (with the usual cursor placement) |
| `h l 0 $ w b e` | Motions, with counts (`3w`) |
| `d c y` + motion | Delete / change / yank; `dd cc yy` for the whole line |
| `x p u` | Delete char · paste · undo (one level) |
| `j k` | Move the agent-band highlight when the input is empty (scroll the transcript one row when no band); move lines otherwise |
| `↑ ↓` | Recall prompt history at the buffer's edges (see [History recall](#history-recall)); `Ctrl-R` searches it; move the agent-band highlight from Normal with the input empty |
| `/` then `↑ ↓` | Pick from the command menu; `Tab` completes, `Enter` runs it, `Esc` dismisses |
| `Enter` | Submit (either mode) |
| arrows, `Ctrl-A/E/K/U/W` | The [line-editor keys](#editing-the-prompt) work in both modes |

## The `$EDITOR` escape hatch

`Ctrl-G` (any mode) or `:e` (normal mode) suspends the console and opens the current input in `$EDITOR` (falls back to `vi`). Save and quit to bring the text back into the input; quit without saving to leave it unchanged. A turn that is running keeps running while the editor is open, and nothing times out because of it; the console shows everything that arrived meanwhile when you come back. Every key you press goes to the editor, none to the console. (`Ctrl-E` used to do this; it is end-of-line now, as in readline.)
