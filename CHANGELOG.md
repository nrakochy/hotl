# Changelog

Notable changes to hotl. Pre-1.0, breaking changes land at every 0.x minor;
the internal library crates version in lockstep with the binary and carry no
semver promise of their own.

## [Unreleased]

### Removed

- `read` and `edit` no longer take `minified: true`, and the `[minify]`
  section is gone. In a 12-run benchmark on DeepSWE the model made no
  minified read when it was offered (0 of 78 whole-file reads) and 2 of 61
  when its prompt asked for them, and it made no minified edits, so the
  feature saved nothing in practice. A model that still sends
  `minified: true` gets a plain read or edit. A config file that still has
  a `[minify]` section starts hotl with one warning: `[minify] is no longer
  supported and is ignored; remove the section.` The tree-sitter grammars
  went with it, so every build of hotl is pure Rust and the `minify` cargo
  feature no longer exists.

## [0.38.0] - 2026-12-15

### Fixed

- v0.37.0 was tagged but never published: its release notes were too long
  for the release step to start. This release publishes everything listed
  under 0.37.0 below. Long release notes no longer stop a release.

## [0.37.0] - 2026-12-14

### Added

- `[concurrency] worker_threads` (or `HOTL_CONCURRENCY_WORKER_THREADS`) now
  does something. A number runs the console on the main thread and the
  engine on that many worker threads; `0` runs everything on one thread, as
  before. Setting it no longer prints a warning that it has no effect.
- With the debug log on and `worker_threads` above 0, a held-up main thread
  is written as a `stall` named `main`, and a worker seen busy for more than
  50 milliseconds without a rest as a `stall` named `worker.<n>`. Only the
  time the watcher saw the worker still busy counts, so a busy machine that
  slows the watcher does not make a short task look like a stall. The console
  also writes a `tui.frames` note every 10 seconds with how many frames it
  drew, the slowest, and how many took over 16 and over 50 milliseconds.
- With the debug log on, hotl writes a `runtime` note when it starts:
  `main thread and 3 worker threads`, or `one thread` with
  `worker_threads = 0`. The console, `hotl -p`, `hotl acp` and background
  sessions all write it, so the log shows how each one ran.
- New keys for a new line in the composer: `Ctrl-J`, and `\` at the end of
  a line followed by `Enter` (the `\` is removed). `Alt-B` and `Alt-F` move
  by word (so `Option-←` and `Option-→` work in Mac terminals), `Alt-D` and
  `Alt-Backspace` delete a word, and `Ctrl-←` and `Ctrl-→` move by word.
  When it starts, hotl now asks the terminal whether it reports keys like
  `Shift-Enter` (a terminal that answers nothing costs up to 2 seconds), turns
  that on when it does and turns it off again on exit, and the help overlay
  names `shift-enter` only then; otherwise it names `alt-enter or ctrl-j`.
- `/permissions` lists what is allowed in this session: the mode and plan
  state, the allow and deny rules (admin rules marked `(admin)`), the
  session passes given with `a`, numbered, and the hosts allowed or denied
  at a network ask. `/permissions forget <n>`, `/permissions forget <host>`
  and `/permissions forget all` take a pass or a host answer back, so the
  next call or connection asks again. It works while a turn runs, and
  `/status` now ends with `· /permissions /cost /context for more`. ACP
  clients get the same through `_hotl/session/permissions` and
  `_hotl/session/permissions/forget`.
- `[sandbox].writable` takes a single file as well as a directory, for
  example `writable = ["~/.ssh/known_hosts"]`. Sandboxed commands may change
  what is in that file and nothing else in its folder: they cannot delete
  it, rename it, or create a file beside it, so a tool that saves by
  writing a new copy and renaming it (`sed -i`, `ssh-keygen -R`) still
  needs the folder listed. A link or a folder later put at a listed file's
  name gets no grant. A listed file inside a folder sandboxed commands
  may not read, such as `~/.ssh`, is readable as well, and start-up says
  so. Any file under `~/.ssh`, `known_hosts` included, also gets the
  start-up warning that it is a file that runs or grants access later.
  With `file_tools = "writable"`, `write` and `edit` change a listed file
  in place, without a temporary copy, so a crash mid-write can leave it
  half-written, and they refuse the file if its folder has been swapped
  for a link since start-up. `hotl doctor` prints listed files after the directories,
  as `· files: …`, and when a sandboxed command is refused a write, the
  note the model gets says to add that directory, or that one file. The
  sandbox line on a shell command ask counts listed files with the listed
  directories (`and N more from [sandbox].writable`). A session pass (`a`)
  on a `write` or `edit` of a listed file covers later edits to that file;
  a listed file whose name runs later, such as `~/.ssh/authorized_keys`,
  is never offered a pass or covered by one. Under `ask`, `dontask` and
  plan mode a `write` or `edit` of it asks every time; under `bypass` it
  runs with a ⚑ notice and no question, as any write to a runs-later path
  does there.

- An ACP client that opted in to hotl's extras can send
  `"hotl.dev/frames": "only"` in `clientCapabilities._meta` to get each event
  as one `_hotl/session/update` holding hotl's frame alone, without the
  standard ACP copy beside it.
- `hotl -p` on a terminal shows it is still working. When stderr is a
  terminal and `--json` is off, 10 seconds with nothing printed brings one
  stderr line, repeated every 10 seconds until something else prints:
  `  … thinking (20s)`, `  … still running: <tool summary> (40s)` or
  `  … folding history (10s)`. stdout is unchanged, and with stderr going
  to a file or a pipe nothing changes.
- A debug log, off by default. `HOTL_LOG=1` or `[debug] log = true` writes
  one file per run under `<data dir>/logs/`, readable only by you;
  `HOTL_LOG=<path>` writes to that file. Each line is one JSON record of a
  wait, retry, started program, hook run, stall, set-aside error or note.
  Prompts, model text, tool input and output, file contents, headers and
  environment values are never written, and secret values are masked.
  Files older than 14 days are removed when a new log opens, and
  `hotl doctor` says whether the log is on and where it goes.
- The debug log records each request to the model and each retry, each
  MCP server start, call and restart, each hook run with its exit code and
  whether it timed out, each program the model runs (as its first word and
  length), the key helper and the sandbox check, with how long each took
  and why it was retried or restarted. It also records a `stall` each time
  hotl itself is held up for more than 50 milliseconds, and an
  `ignored_error` when the plan file, a workflow's `result.json` or the
  `$EDITOR` draft could not be written or read.
- `HOTL_TIMING=1` prints, on stderr when the run ends, how many milliseconds
  after start each start-up step finished, and how often `config.toml` was
  read, programs were started and the session log was synced to disk on the
  way. `hotl -p` covers everything up to the model's first reply; the
  console prints it after you quit. Unset, nothing changes.
- A `notice` event carries a plain message for things hotl must tell you
  that belong to no tool call and no turn end. The console shows it as a
  notice line, `hotl attach` prints `· ` and the message, headless prints it
  on stderr, `--json` emits a `notice` frame with `message`, and ACP clients
  get a standard notice.
- A `/model` switch that waited for the turn to end and was then refused is
  now its own `model_switch_skipped` event, with `reason`. `--json` emits a
  `model_switch_skipped` frame, where before such a switch came as a
  `fold_skipped` frame; a reader that matched `fold_skipped` for it should
  match the new frame.
- `[minify] prompt = true`, together with `enable = true`, adds one line to
  the end of the system prompt that asks the model to read and edit whole
  source files with `minified: true`. It is off by default and does nothing
  unless `enable` is also true; with it off the system prompt does not change.
- `/copy` puts the last answer on the clipboard exactly as the model wrote
  it, and `/copy code` puts that answer's last code block there, without the
  fence lines. A code block still being written is skipped. It goes by the
  same routes a drag copy uses, and the hint below the input says how many
  lines were copied. With no answer yet the notice says `nothing to copy
  yet`; with no finished code block it says `no code block in the last
  answer`.
- The console and `hotl watch` draw with as many colours as the terminal
  shows. They pick 24-bit, 256, 16 or no colour from `HOTL_COLOR`,
  `NO_COLOR`, `COLORTERM` and `TERM`, and turn each palette colour into the
  nearest one the terminal has. With no colour, anything that had a
  background is drawn in reverse video, and a drag selection over it turns
  the reverse video off so the selection still shows. A `TERM` with `256color` and no
  `COLORTERM=truecolor` now gets 256 colours where it used to get 24-bit,
  and a `TERM` with neither `256color` nor `direct` and no `COLORTERM` now
  gets the 16 named colours. That includes terminals that show 24-bit
  colour but whose `COLORTERM` is lost over SSH or `sudo`, such as kitty
  (`xterm-kitty`), Alacritty, foot and Ghostty (`xterm-ghostty`). Set
  `HOTL_COLOR=truecolor` to keep the old look. `hotl doctor` names the
  level and the rule that picked it. `TERM=dumb`, or no `TERM` outside
  Windows, now stops the console and `hotl watch` with exit code 2 and a
  pointer to `hotl -p`.
- `[behavior] bell_on_ask = true` rings the terminal bell once each time the
  console starts waiting on you: a permission ask, a question, or a network
  prompt. It is off by default, and `/reload` picks it up.
- `hotl --version` names the commit and the target it was built for:
  `hotl 0.36.0 (2bd82c2a, aarch64-apple-darwin)`. The line still starts
  `hotl <version>`. A build made outside a git checkout of hotl shows
  `unknown` for the commit, unless `HOTL_BUILD_COMMIT` is set when it is
  built.
- `hotl config show` prints each setting in force and where it came from:
  `default`, `config.toml`, `env <NAME>`, or `build` for a security-enforced
  build. `--json` prints the same as one JSON object. It never prints a key,
  only whether one is set. `hotl config path` prints where hotl reads
  `config.toml`.
- `hotl sessions` lists saved sessions, newest first: id, name or title,
  folder, worktree branch, age, and `running` for a background session.
  `--here` keeps the ones started in this folder, `-n N` or `--all` sets how
  many, and `--json` prints one object per line. `hotl sessions rm <session>`
  deletes one session and its saved files, after listing them and asking on
  a terminal; it needs `--yes` off one, refuses a running session, and
  refuses a session that others continue from unless `--with-descendants` is
  given. `--dry-run` only lists.
- Tab completion in zsh, bash and fish now offers `-w`/`--worktree`,
  `--no-worktree`, `--sandbox` and `--shell-trace`.
- A permission ask for a shell command, or for a write or edit to a file,
  can now be allowed for the rest of the session with `a`: the same exact
  command, or edits to the same file, then run without asking until hotl
  exits. The card says what `a` would allow (`a allows: this exact command,
  until hotl exits`), and the transcript notes what was allowed. It is never
  offered for a protected path, a job that outlives the session, a file
  change in plan mode, or any other tool; deny rules still win; in
  `dontask` mode a call no rule covers is still refused, pass or not;
  nothing is written to `config.toml`, and resume, `/reload` and sub-agents
  start without it. ACP clients see it as the `allow_session` option, with the
  words in the ask's `sessionGrant` field.

### Changed

- hotl now runs the console on the main thread and the engine on 3 worker
  threads unless `[concurrency] worker_threads` says otherwise, so slow work
  in the engine no longer freezes the screen. `hotl doctor` has a `runtime`
  row and `hotl config show` a `concurrency.worker_threads` row, each saying
  what is in force and where it came from. If hotl hangs, skips a reply or
  shows a garbled screen, start it with `HOTL_CONCURRENCY_WORKER_THREADS=0`
  to go back to one thread, and please report it with the debug log.
  `HOTL_CONCURRENCY_WORKER_THREADS` is now a stable switch. When that
  variable is not a whole number, both say it was ignored, and the doctor
  row is a warning.
- `notification` hooks now see a session's notifications one at a time, in
  the order they happened, so a hook that writes the session's state for a
  status bar or `hotl watch` ends on `idle`, not `done`. Before, each
  notification ran on its own and with worker threads `idle` could arrive
  before `done`. A slow notifier now holds back the ones behind it, each by
  at most its 10 second limit; the turn still never waits for it. When
  `hotl -p` ends, it waits for the notifications still queued, up to 10
  seconds for each and 30 seconds in all, so a slow `done` no longer cuts
  off the `idle` behind it.
- When the console or `hotl attach` gets an update it cannot read, such as
  one with a field of the wrong type or of a kind this version does not
  know, it shows one line, `could not read the <kind> update the engine
  sent`, instead of showing empty values or nothing. The `/context`,
  `/workflows`, `/jobs`, `/agents` and `/permissions` answers use the same
  words when their report cannot be read. Most fields an older background
  session leaves out still read as they did; one that does not: a tool
  result with no `ok` field now shows `hotl attach`'s tool error line.
- The help overlay is titled `help`. After the keys it lists every command
  with what it does, names `!cmd`, the plan card's `tab`, `a` and `r` and
  every key an ask takes, and ends with the address of these docs.
- `/mode <name>` says what the mode means (`mode bypass — tool calls now run
  without asking`), and a bare `/mode` names the mode in use. `/exit` leaves
  the console like `/quit`, and `/color random` picks a color.
- A `[sandbox].writable` entry, file or directory, that is or sits inside
  a path a `[[deny]]` rule makes unreadable is now refused with a warning.
  Before, a directory entry there was honored, and on Linux it made the
  denied path readable again to sandboxed commands. If your config has such
  an entry, it now gives no grant, and a missing one ending in `/` is not
  created there, even when it reaches the path through a link.

- A `[sandbox].writable` entry that does not exist is created as a
  directory only when it ends in `/`. Before, every missing entry was made
  a directory, which turned a file entry such as `~/.ssh/known_hosts` on a
  fresh machine into a folder and broke `ssh`. A missing entry without the
  `/` is now skipped with the warning ``does not exist — create the file,
  or end the entry with `/` to have hotl create it as a directory``, and
  gives no grant. If your config lists a cache folder that may be missing,
  such as `"~/.cache"`, write it as `"~/.cache/"`. A missing entry that
  contains `..` is skipped with a warning and nothing is created for it.

- Start-up runs the slow steps side by side. The `api_key_helper` command
  runs while hotl reads your rules, skills, plugins and MCP settings, and
  the `git` reads about your folder start as soon as hotl knows the folder
  and are picked up when the session opens if they are under 5 seconds
  old; older ones are read again. A `git` read still running
  after 1.5 seconds is stopped instead of left running. The console keeps
  drawing and reading keys while a session opens. A new session's first
  entries reach the disk with one wait instead of one wait each.

- `config.toml` is read once when hotl starts, and again only on `/reload`.
  `/model`, `/model default` and a new session opened from the console now
  use the file as it was at start or at the last `/reload`; before, each
  read the file again. The sandbox check starts only for commands that open
  a session, after the file is read: `hotl attach`, `hotl approve` and
  `hotl update` no longer start it.

- hotl no longer reads every stored session log on every start. The check
  for earlier logs that hold today's secret values runs at most once a day,
  and reads only what each log gained since the last check; a change in the
  names of your secret variables makes it run at once. The `[retention]`
  prune at start also runs at most once a day. Both times, and a hash of the
  secret names checked (never their values), are kept in
  `<data dir>/housekeeping.json`. `hotl doctor` still checks every log each
  time it runs.

- A `[[retrieval]]` backend is set up once when hotl starts, and every
  session in that run shares it, the way `[[mcp]]` servers already were.
  Before, each new session started its own copy of the backend's program.
  The `[diagnostics]` and `[formatters]` tables are also read once at
  start, not again for each session and sub-agent.

- The console's "preparing" line counts a tool call past a gigabyte in GB,
  the way `hotl gc` and `hotl sessions` already did, instead of in thousands
  of MB.

- A workflow's elapsed time reads the way every other time in hotl does:
  `1m 5s` and `1h 02m` instead of `1m05s` and `62m05s`, both in the
  console's workflow rows and in the result line the model gets.

- An external agent's `state_dirs:` entry of a bare `~` no longer opens your
  whole home folder to it; only `~/` followed by a folder is read against
  your home, the way every other path in hotl's settings already was.

### Fixed

- `hotl gc` looks at a session's lock for up to a fifth of a second before it keeps the session as open in another hotl process, so a log closed a moment before, or briefly held by a program hotl was just starting, is no longer kept by mistake.
- A background sub-agent's result could be lost when a `wait` on it ran out
  of time, or was cancelled, at the moment the sub-agent finished. The model
  was told the sub-agent would notify it, and no notification came. The
  `wait` now takes a result that arrives as it gives up and returns it.

- A sub-agent given its own worktree, or a workflow step, could start from a
  copy of your files taken while another sub-agent's changes were still
  being written back, so it began with a mix of old and new files and its
  own changes could then fail to apply. A new worktree is now copied only
  while no sub-agent is writing its changes back.

- When `hotl -p` ended, the `idle` notification hook could run beside a
  slow `done` hook instead of after it, or be cut off when hotl exited. A
  notification raised while hotl is waiting for the others now joins the
  same line, and hotl waits once more for any raised as the session shut
  down.

- When hotl exited while a local MCP server or an external agent it had
  started was being shut down, and that program had already exited, a
  program it had started in turn could be left running. hotl now stops the
  whole group of programs before it lets go of the one it started.

- A network prompt could appear a second time for a host you had answered
  a moment before, when a new connection to that host started just as you
  answered. The answer is now checked again before a new prompt is shown.

- A background session (`hotl bg`) could fail to start with `cannot bind
  session ...: No such file or directory`, more often on a busy machine. The
  start-up tidy-up, which runs beside the session's own start, could take
  the socket the session had made a moment before for one a stopped session
  left behind, and remove it. Socket, token and status files are now left
  alone until they have not changed for a minute.

- A session that started while `hotl gc` (or hotl's own retention
  clean-up) was checking whether its log was in use could start without its
  in-use mark. A later `hotl gc` could then count the running session as
  finished and delete it, or delete the temp folder of a running
  `--ephemeral` session. On Windows the check let go of the mark only by
  closing the file, which Windows may do late; it now lets go at once. And a
  new session waited only about a tenth of a second for the check to end,
  too short on a busy machine; it now waits up to a second.

- With `worker_threads` above 0, the notes a session sends itself (a
  finished background job, "keep going", "the turn ended" after Esc, and the
  answers of side calls such as `/btw`, the title and the goal check) are
  handled in the order they were sent, and before the next prompt or command
  from outside. Before, each went through its own short task, and on worker
  threads those tasks could arrive in any order.
- With `worker_threads` above 0, the engine is set up on a worker thread
  when the console starts, so a slow step while it starts no longer stops
  the first screen from drawing or the composer from taking keys. A start
  that fails still leaves the screen and prints why, and hotl exits with 1.
- With `worker_threads` above 0, starting identical sub-agents side by side
  no longer can crash hotl, and a sub-agent held back until its first sibling
  answers now starts as soon as that sibling answers, not after the full wait.
  The first sibling's second "done" no longer clears the place of a newer
  first sibling either, which let the next one start without waiting.
- A fault inside hotl on any thread but the console's own (a worker thread
  when `worker_threads` is above 0, or a helper thread such as the one that
  reads keys) no longer gives the screen back to your shell, which with
  worker threads could happen in the middle of drawing and leave pieces of
  the console on the shell's screen. The console keeps
  the screen and shows `an internal task failed: …` with the file and line
  where it happened, and with the debug log on the same text is a `note`
  named `panic`. A fault on the console's own thread puts the terminal back
  and prints the message, as before. When the console stops before it could
  show the fault, or stops because of it (the thread that reads keys failed),
  it prints the fault after it gives the screen back, and `hotl watch` does
  the same.
- With `worker_threads` above 0, two sessions that start at the same moment
  in one hotl now always agree on `[behavior] sandbox` and on
  `container-sandbox`, and neither is told to restart when its setting
  already matches. Every session that agrees with the choice made at start
  now gets the same messages the first one got: the `container-sandbox`
  warnings, the note that it was ignored, or the refusal.
- When one hotl runs more than one session (after `/reload`, or a second ACP
  session), a host on screen in a call you approved in one session no longer
  lets another session's commands reach it without asking. Each session now
  skips the network ask only for hosts shown in its own approved calls.
- On Windows, `hotl attach` to a background session no longer fails at
  random with the session hanging up on it at once. When the session woke
  for something else (a change of state, a waiting ask, its timed check) at
  the moment `hotl attach` connected, it closed the connection it had just
  been handed.

- A `bash` deny rule (for example one that refuses `curl`) can no longer be
  walked past with a here-document whose end line is split by a `\` at the
  end of a line, followed by a `<<` inside `(( ))`: hotl read the rest of
  the command as part of the here-document, while bash ends the
  here-document there and runs what follows. Such a command is now refused
  while a deny rule is in force.

- Starting a sub-agent (`spawn`, or an agent in a `workflow`) no longer
  freezes the screen for a moment. Writing the sub-agent's brief file and
  creating its session log (which waits for the disk to confirm the write)
  ran on the thread that draws the screen and reads keys: about 10 to 40 ms
  on a quiet Mac, and 100 ms or more while the disk is busy, for example
  during a build. Both now run on a helper thread.

- Starting and ending a `workflow` no longer holds the engine's thread while
  it reads and writes its files. Loading a saved recipe, reading the earlier
  run of a `resume`, writing `plan.json` and `result.json`, opening the
  journal, and reading each agent's definition now run on a helper thread.
  On a busy disk these held the thread for a tenth of a second or more.

- `oai/` and `openai/` now mean the same provider everywhere. With the model
  set as `oai/<model>`, `/model openai/<other>` keeps the running provider
  instead of building a new one, and a fallback model written `openai/<name>`
  (or `oai/<name>` under `openai/`) is kept instead of being dropped as
  another provider.

- On Windows, `/remember` no longer fails with "the process cannot access
  the file because it is being used by another process" when two sessions
  save a note to a project for the first time at the same moment; the
  second one waits its turn as it does on macOS and Linux.

- On Windows, saving a file hotl replaces whole (`MEMORY.md`, `config.toml`,
  `history.jsonl`, the plan and state files) no longer fails at once when
  another program has the file open at that moment: hotl tries the
  replacement again for up to about 200 ms before it reports the error.

- On Windows, an edit made through the minified view (`minified: true`)
  works again; since the 1 MB limit on minified edits it failed every time
  with "Could not open … Access is denied", because hotl still held the file
  open when it put the new version in its place.

- ACP clients that do not read hotl's extras see the session option as
  "Allow this exact call for this session" instead of "Allow for this
  session", so the name says what it covers.

- The `a` line on a shell command ask now reads `a allows: this exact
  command text, whatever it runs, until hotl exits`, and the permissions
  page no longer says a session pass covers only what you read: a file pass
  covers later edits to that file, and a pass for `make test` or `./run.sh`
  runs whatever those files contain later.

- A letter typed with `Ctrl`, `Alt` or `Cmd` held (`Alt-y`, `Ctrl-a`, …)
  no longer answers a permission ask, a network ask or the plan card; only
  the plain letter does.

- A session pass for `make test` no longer also covers `make test` with a
  no-break space or another unusual space before or after it, which the
  shell reads as part of a word: only plain spaces, tabs and line breaks
  at the ends are set aside.

- A session pass (`a`) for a shell command is no longer offered or used
  while shell commands run without the sandbox (no sandbox on the machine,
  `HOTL_SANDBOX=off`, `[behavior] sandbox = false`, a network limit that is
  not enforced or a reachable container socket), unless the container
  backend is in use. Before, `a` there let the same command run again with
  no ask and nothing confining it, although allow rules and `bypass` both
  refuse that. A pass given while the sandbox was on stops working if it is
  lost. File passes are unchanged.

- An approval card no longer hides text the shell runs. Escape
  sequences, carriage returns, other control characters, zero-width and
  direction-changing characters and spaces that are not plain spaces used
  to be removed from the command card, the one-line summary, diff rows and
  the host on a network ask, so `echo ok <ESC>]; touch x ;<BEL>` showed as
  `echo ok ` while `touch x` ran. They are now shown as escapes such as
  `\x1b`, `\x0d` or `\u{202e}`. Ordinary letters in any script, and emoji,
  are shown as they are. ACP clients get the same in the ask detail's
  `command` and `diff`.

- Security: a `[sandbox].readable` entry for one file or folder inside
  `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure` or another credential
  folder made the whole folder readable to sandboxed commands, private keys
  included. If you had such an entry, your keys were readable. Now the
  folder stays unreadable and `hotl doctor` lists the entry under it as
  `readable inside it`. An entry that is the folder, or holds it, still
  lifts all of it. A link later put at the lifted path, or in a folder
  above it, gets no read grant on either system, so a command that can
  write near it cannot re-point it at a key beside it. An entry inside one of those folders that does not
  exist yet, such as `~/.ssh/known_hosts` before the first `ssh`
  connection, now warns that it stays unreadable when it is made, and to
  create it and restart hotl, instead of calling the entry a no-op.

- Two hotl processes saving the status file of one run at the same moment
  no longer fail; each now writes its own temporary file. The status file
  is also flushed to disk before it replaces the old one, so a power cut
  cannot leave it empty.

- A background job's exit code file is flushed to disk before it is put
  in place, so a power cut cannot leave it empty.

- A temporary file that a killed hotl left beside one of its files (the
  prompt history, a run's status file, a job's exit code file,
  `config.toml`, a memory file or the MCP approval file) is now removed the
  next time hotl writes that file. Before, only the plan files cleaned up
  after a crash, and the other leftovers stayed for good.

- The file where hotl notes when it last cleaned up old sessions
  (`housekeeping.json`) is now written the same way as hotl's other files:
  flushed to disk before it replaces the old one, and a temporary file a
  killed hotl left beside it is removed on the next write.

- On Windows, a file or folder name longer than 32,767 characters is
  refused. The name used to be cut short without a word, so a write could
  land on a different file whose name was the start of the one asked for.

- On Windows, a file moved to a longer path at the moment hotl reads its
  full path no longer stops hotl; it reads the path again.

- On Windows, when hotl rewrites one of its private files and cannot then
  make it readable only by you, it closes the file before it reports the
  error. The file used to stay open until hotl quit.

- On Windows, a private file or folder path that holds a NUL character is
  refused. Windows used to read the path only up to the NUL, so hotl made
  or changed a different file.

- When a crash elsewhere in hotl happens while it holds the `api_key_helper`
  key, later requests still get the key and can refresh it, instead of
  failing on every call.

- A session worktree whose lock file names a process number too large to
  exist no longer counts as open in another hotl: on Unix that number used
  to be read as "every process", so the session could not be resumed.

- On Unix, hotl no longer sends a kill to a program's process group after
  it has collected that program's exit, when the number could already
  belong to someone else. An MCP server or ACP agent that exits on its own
  still has the programs it left behind stopped: hotl now stops them
  before it collects the exit, not after.

- The `/` command list, the modal boxes and the status chips size
  themselves correctly when a line in them is wider than 65,535 columns,
  such as a skill with a very long description; the size used to wrap
  around to a small number.

- When a workflow's `result.json` cannot be written, the workflow's reply
  now says so in a note, the way it already did for `plan.json`, instead
  of pointing at a file that is not there.

- A sub-agent worktree whose `.git` file was deleted is no longer read
  back: hotl keeps the folder and says why, instead of letting git fall
  back to the main checkout and stage its files.

- A repo's `apply.whitespace = fix` no longer strips trailing spaces from
  the changes hotl copies into a sub-agent's worktree and back: hotl's own
  git calls set `apply.whitespace=nowarn` and `apply.ignoreWhitespace=no`.

- A start-up `git status` that misses its 1.5-second limit or fails now
  reaches the model as `branch: main (status could not be read)` instead of
  `branch: main (clean)`.

- A `--plan` run that started in a git repository and ends with `.git`
  gone now exits 3 (the check could not run) instead of 0 with "not a git
  repository", also when the check at the start had failed.

- The `--plan` check's git calls stop after 60 seconds. A repo whose
  `git status` never finishes used to hold the run open forever; now the
  check counts as not run and the run exits 3.

- A repo whose `.git/config` sets `core.worktree` to another folder no
  longer moves hotl's own git calls there: the plan-mode check and the
  start-up status read the folder that holds `.git`, so a headless plan-mode
  run that changed files exits 3 again and the model is not shown another
  folder's file names.

- hotl's own git calls on a repository no longer take `GIT_ALLOW_PROTOCOL`
  from your environment, which on git older than 2.45 undid their rule
  never to fetch, nor the SSH, proxy, password, editor, diff-option, index
  and object-store variables. `GIT_EXTERNAL_DIFF` and `GIT_PAGER` are
  cleared on every git call hotl makes, and so are Git for Windows'
  `GIT_REDIRECT_*`; the shallow, graft, replace and attribute-source
  variables are cleared on repository calls. `docs/SECURITY.md` lists these
  variables and the ones hotl keeps.

- A repo's `diff.srcPrefix`, `diff.dstPrefix` or `diff.relative` no longer
  changes the patch hotl copies into a sub-agent's worktree: hotl's own git
  calls set them back to `a/`, `b/` and off.

- A `[[deny]] bash` rule reads the command the way the shell does in nine
  more places: a no-break space, carriage return or vertical tab no longer
  ends a word (so `a<no-break space># ; curl …` is not taken as a comment),
  `<<<` is a here-string and not a here-document, a here-document word in
  quotes may hold a space or `;`, and a backslash at the end of a line
  inside that word joins the lines, as it does inside a here-document's
  text and before a `#` comment. A `<<` inside `(( ))` is refused while a
  bash deny rule is set. A plain here-string such as `cat <<<hello` is no
  longer refused.

- A `[[deny]] bash` rule also sets comments and here-document bodies aside
  inside the command given to `sh -c "…"` (and the other shell wrappers), so
  a quote in a comment there no longer hides the command after it, and a
  quote or here-document left open inside that command is refused. Only
  the command given to a shell (`sh -c`, `bash -c`, …) or `eval` is read
  that way: a quoted argument to `timeout`, `xargs`, `env` and the other
  wrappers is plain text, so `timeout 5 git commit -m "don't break"` is not
  refused. A shell started three levels deep, or behind `find -exec`, is
  read or refused too.

- `status.showUntrackedFiles = no` in a repo no longer hides a new file from
  `hotl -p --plan`'s check or the start-up summary, and `diff.noprefix` or
  `color.diff = always` no longer spoil the patch hotl copies into a
  sub-agent's worktree: hotl's own git calls pin those settings.
- hotl's own git calls on a repository never fetch. A repo marked as a
  partial clone with a missing object made hotl's `status` at start-up, the
  plan check, and a sub-agent's worktree `diff` and `reset` start a fetch,
  which ran the `uploadpack` or `core.sshCommand` the repo's config names,
  outside the sandbox. hotl now sets `GIT_NO_LAZY_FETCH=1` and allows no
  transport on those calls; such a call fails with git's missing-object
  error instead. `docs/SECURITY.md` has a table of the git settings a repo
  could use to start a program and what hotl does about each.
- `hotl config show` also lists `sandbox.pass_env`,
  `diagnostics.run_unsandboxed` and `formatters.run_unsandboxed`.
- The docs match the console again: the quickstart's first ask shows the
  `a allow for this session` key, the plan card in the permissions page needs
  `Tab` before `a` or `r`, an unknown command stays in the input, `Esc` on a
  question stops the turn, and the hint rows read as the console draws them.
- Nine new tmux smoke scenarios drive the real binary through the new ask and
  input rules: typing through an ask, a long shell command, a tall diff, the
  session pass and `/permissions forget`, a plan reply starting with `a`,
  `Ctrl-C` and `Esc` with a draft, `Ctrl-J` and `Alt-Enter`, and a prompt
  that starts with a path.
- A prompt that starts with a path, such as `/etc/hosts has a duplicate
  entry`, is sent as a prompt instead of being refused as an unknown
  command. A mistyped command keeps what you typed in the input and names
  the nearest command (`did you mean /exit?`), and `/color` with a name it
  does not know changes nothing instead of picking a color at random.
- `Option-←`, `Alt-d` and other `Alt` + letter keys no longer type a stray
  letter into the composer; a letter typed with `AltGr` on Windows is still
  typed, and so is a letter typed with `Ctrl` and `Alt` together on a
  terminal that reports both, which used to be swallowed.
- With the help table open, `Ctrl-T` and `Ctrl-O` unfold the reasoning and
  the tool cards behind it instead of closing it. While the help table or
  the colour picker is open, an ask waiting underneath is not drawn; it
  shows as soon as you close them.
- `Ctrl-C` with nothing running no longer quits on the first press, so a
  draft is not lost to a stray key. With a draft in the input it clears the
  draft (`↑` brings it back) and the hint row reads
  `draft cleared (↑ brings it back) · ctrl-c again to quit`; with the input
  empty it reads `ctrl-c again to quit`. A second `Ctrl-C` within 2 seconds
  quits, and any other key cancels it. `/quit` still quits at once.
- `Esc` during a turn interrupts it with a draft in the input too, and the
  draft stays. Before, the hint row said `esc interrupt` while `Esc` did
  nothing until the input was empty. The hint row now names only keys that
  work: `esc interrupt · enter steer · alt-enter newline` while you type
  during a turn, `enter send · alt-enter newline · ctrl-c clear` while you
  type with nothing running. Taking control back with a second `Esc` says
  `control is yours · the turn is abandoned · edits already made are kept`,
  and adds `· a stop was sent to the running command` when a shell command
  from that turn was running. Vim mode is unchanged.
- A permission ask for a long write or edit can show the whole change. The
  card still opens with the first 40 rows of the diff and used to stop
  there with `[+N more lines]`, so most of a large write was never seen
  before you said yes. Now the row after them reads
  `[+N more lines · d shows all]`, the key line reads
  `y allow once · d whole diff · n deny · type a reason after n`, and `d`
  shows up to 2,000 rows, scrolled with `PgUp`/`PgDn`; `d` again goes back
  to the first 40. ACP clients that opted in to hotl's extras get up to
  2,000 rows in the `hotl.dev/ask` `diff`. `hotl watch` sees the new key
  line as a pane waiting on you.
- A shell command ask in the console shows the whole command. It used to
  show only the first 120 characters on one line, so anything after that,
  or after the first line break, was never on screen when you said yes. The
  card now reads `run this shell command?`, then a plain line saying what
  the sandbox limits (for example `sandbox on: writes limited to this
  folder and the temp folder · secret-looking variables hidden · network
  off`), then every line of the command on its own row,
  scrolled with `PgUp`/`PgDn`. A line wider than the box wraps onto the
  rows below it, each starting with `↳`, so no part of it is cut off. The one-line summary in the transcript,
  `hotl attach`, headless runs and the session log still shows the
  command with line breaks turned into spaces, and now ends
  `… (+N more characters)` when it leaves part of the command out. ACP
  clients that opted in to hotl's extras get the command lines and the
  sandbox line as `command` and `sandboxNote` in the `hotl.dev/ask` detail.
- A permission ask with a diff taller than the screen always shows its keys.
  The summary and the `⚠` warning stay at the top and the key line stays at
  the bottom while the diff between them scrolls; the diff's last row reads
  `… N more rows · pgdn` and, once paged down, its first row reads
  `… N rows above · pgup`. On a very short terminal the summary is cut
  before the keys. The hint row reads `pgup/pgdn scroll · esc stop the turn
  · ctrl-c stop, again to quit` on a tool ask and `esc stop the turn ·
  ctrl-c stop, again to quit` on a network ask, with `esc deny` in place of
  `esc stop the turn` when the ask came while nothing was running.
- A reply to a plan that starts with `a` or `r` no longer approves or
  dismisses the plan on its first letter. Press `Tab` on an empty draft to
  move to the plan card, then `a` to approve and start or `r` to revise;
  `Esc` or any other key moves back and types nothing. Without `Tab`, `a`
  and `r` are typed like any letter, and in vim Normal mode `a` appends
  again. The card reads `tab to answer · or just say what to change`, and
  the hint row reads `tab answer the plan` while a plan waits.
- A key typed for something else can no longer answer an ask. A new
  permission ask, network ask or question ignores keys until you have
  stopped typing for half a second, and each ignored key starts the wait
  again; the box says `hold on · keys are ignored until you stop typing for
  a moment` until then. Ignored keys are dropped, not typed into the draft.
  `Ctrl-C`, `PgUp`, `PgDn`, `↑` and `↓` always work. The next ask in line
  waits the same way. The keys read `y allow once · n deny`, and `Y`, `N`
  and `S` work like `y`, `n` and `s`.
- A paste while an ask is on screen no longer lands in the hidden draft
  under it. With a question open it goes into your typed answer, and while
  you type a reason after `n` it goes into the reason, line breaks turned
  into spaces. On the yes/no state of a permission ask, on a network ask,
  in the help table and in the colour picker it is dropped. The mouse wheel
  scrolls the open ask or the help table instead of the transcript behind
  it, and the text cursor sits at the end of the reason or answer you are
  typing instead of blinking in the hidden draft.
- A permission ask, a network ask or a question no longer vanishes from the
  console while it is still waiting. A tool finishing, the model writing or
  a second ask arriving used to clear the box on screen, and the waiting
  call then got no answer. Open asks now wait in line: the first one is on
  screen, and its title says how many are waiting, as in
  `waiting on you (1 of 3)`. When a turn ends, its own tool asks and
  questions are cleared; a network ask stays until you answer it, even one
  that came during the turn, since a background job may be waiting on it.
- Answering a network ask or a question while nothing was running no longer
  makes the console say it is working, and the next line you send starts a
  turn instead of going in as a steer. `Esc` on such a network ask denies
  the host, as `n` does, instead of trying to stop a turn.
  On such a question `Esc` dismisses it with no answer, and the hint row
  reads `esc clear/dismiss` instead of `esc clear/interrupt`.
- The console scrolls by screen rows, not by transcript items. The first
  wheel notch up from the bottom moves three rows back instead of showing a
  mostly empty screen, a scrolled-back pane is always full, every row of an
  answer taller than the screen can be reached, and a run of folded tool
  cards no longer costs a keypress per hidden card. `PageUp`/`PageDown` move
  a screen less one row. A sub-agent's stream scrolls the same way.
- Tabs are drawn. They used to vanish, so tab-indented code, Makefiles,
  `!` output and the diff in a permission ask lost their indent. The
  transcript now draws a tab as spaces up to the next multiple of 4 columns.
  A tab in the draft is still sent as a tab and is drawn 4 columns wide.
- Dragging to copy gives back the text as it was written. A line the screen
  wrapped used to come back as several lines, a long link cut across rows
  came back broken, Chinese, Japanese and emoji came back with a space after
  each character, and tool-card rows came back with a leading space.
- A crash inside one of hotl's background tasks no longer leaves the console
  drawing on a broken screen. The console takes the screen back and shows
  `an internal task failed: <what went wrong> — this session may not
  respond; quit and resume it`. `hotl watch` now prints its crash message on
  the normal screen, where you can read it after it exits.
- Quitting the console puts back the window title it had before hotl
  started. It used to keep hotl's last title, such as `hotl — waiting on
  you`, until something else set one.
- When the status line below the transcript is too narrow and has to be cut,
  it keeps its last character before the `…`. It used to lose one.
- A resumed session opens showing its last 20 turns, with `-r` and with
  `/resume`. It used to open with an empty transcript. Prompts, answers,
  one finished card per tool call and `!` commands come back; tool output
  and thinking do not. When there are more turns, the first line says how
  many are not shown and names `hotl export <id>`. ACP clients ask for this
  with `replayTurns` in `_meta["hotl.dev/open"]` on `session/resume` and get
  four new `_hotl/session/update` frames: `replay_gap`, `user_replay`,
  `assistant_replay` and `tool_replay`.
- Paging or arrowing down in a permission ask, a question or the help box
  stops at the last screen. Keys pressed past the end used to pile up, so
  coming back needed as many `PgUp` presses.
- A background sub-agent's card keeps its clock and spinner moving while
  no turn runs, and a running `!` command's card counts up (`running…
  12s`). Both used to stand still until the next turn started. While hotl
  waits on you with nothing running, the console no longer redraws 30 times
  a second; it draws when a key or a message arrives. A goal's clock counts
  only while hotl works on a turn. Time spent waiting on you, at a
  permission ask, a question or a network prompt, used to count and no
  longer does.
- Keys that arrive faster than the console draws, such as fast typing over a
  slow link or a paste the terminal sends as keys, are all applied before the
  next frame, up to 257 at a time. The console used to draw once per key, so
  5,000 keys drew 5,000 frames; now they draw 20.
- A very long line with no line breaks, in an answer, a tool card or the
  input box, no longer slows the console down. Wrapping a 200 KB line took
  about 30-40 ms and grew with the square of the line's length; it now
  takes under 1 ms. The input box also wraps its text once per frame
  instead of twice, so a frame with 200 KB in the input box went from about
  25 ms to about 1 ms.
- A long session no longer makes each frame slower. The console used to
  look at every item of the session on every frame, so a frame with 10,000
  items took about 2 ms; it now looks again only at the current turn, at
  cards still running and at items that changed, and a frame with 10,000
  items takes about 0.3 ms on a 200×60 screen.
- `hotl doctor` runs the key helper once. When a `base_url` was set it ran
  the helper a second time to check the gateway.
- A workflow's agent updates no longer pile up without limit when the
  screen falls behind. At most 256 wait to be shown; past that the workflow
  waits for the screen before it starts or settles another agent.
- A fault inside hotl that ends a session is now reported. The session's
  last word is a failed turn saying `the session stopped unexpectedly:` and
  the reason, and with the debug log on the same text is a `note` named
  `actor`. Before, the session just stopped answering.
- Writing the plan file no longer holds up the session. `todo_write` and a
  presented plan hand the file to a writer beside the session, which always
  writes the newest plan; when several come close together the ones in
  between are skipped. `/remember` and the memory report read and write
  `MEMORY.md` beside the session too.
- The session keeps answering while history is being folded or a `/goal`
  is being checked. `/context`, the job list, the sub-agent list and the
  memory report answer at once, from the state before the fold. A prompt
  or a steer sent meanwhile runs after the fold, in the order sent, and a
  `/model` switch waits for the turn to end as it does during a turn.
  `Esc` still stops the fold before anything is written.
- `hotl watch` no longer freezes while it looks at tmux. The look runs
  beside the dashboard, only one runs at a time, and a key is handled
  within a tenth of a second even when tmux is slow to answer.
- `@[path]` in a prompt now reads only regular files, at most 256 KB each
  and 1 MB per prompt. A folder, pipe or device, a file over the limit, or
  a file past the prompt's total stays in the prompt with a note saying
  why, instead of the prompt waiting on a pipe or carrying a huge file.
  In the console and `hotl attach` the files are read beside the console,
  which keeps drawing, and a disk that has not answered in 5 seconds
  leaves each token with a note.
- `Ctrl-V` with a large screenshot on the clipboard, or sending a prompt
  with images attached, no longer freezes the console: the clipboard is read
  and the images are loaded beside it, and keys typed meanwhile are handled.
  A paste lands wherever the cursor is when it is ready, and messages still
  leave in the order you sent them; an answer to a permission question is
  not held behind them. Images the disk has not handed over within 5
  seconds are left out with a note, and the message still sends. Pasted PNGs now go in one temp folder
  per console, removed when you quit, instead of staying in the temp folder
  for good.
- Opening `$EDITOR` with `Ctrl-G` or `:e` no longer stops a running turn.
  The model's reply keeps arriving while you type, and the console shows
  all of it when the editor closes. The console also stops reading keys
  before the editor starts, so the editor no longer loses its first key
  presses.
- hotl no longer stops responding while it makes, merges back or removes a
  sub-agent's or workflow agent's git worktree: that work now runs beside
  the console, and Esc cancels a `spawn` that is still waiting for its
  worktree. Each of hotl's own `git` calls has a time limit (120 s to make a
  worktree, 60 s to copy changes in or apply them back, 30 s to remove one,
  5 s for quick checks) and is stopped when it runs past it. A worktree
  that cannot be made, in time or at all, now fails the `spawn` call with
  `Could not start sub-agent:` and the reason, for example `git worktree
  add did not finish in 120 s`, instead of quietly running the child in
  your working directory. `git --version` is now asked once per run; an
  answer that does not come in 5 s fails that `spawn` the same way and is
  asked again next time, and only a `git` that is missing or answers with
  an error is remembered as no git. When `hotl -w` runs past the limit
  making its worktree, the half-made worktree is removed, and so is the
  branch if `hotl -w` had just made it. The debug log records each `git` call with its arguments, time and
  exit code.
- `read`, `write` and `edit` no longer freeze the console while the disk is
  slow, and `recall` no longer freezes it while it searches a long session
  log: that work now runs beside the console. Esc stops a `read`, `write` or
  `edit` at once. If the disk has not answered in 30 seconds the tool ends
  with ``Could not read `X`: the disk did not answer in 30 s.`` (or
  `write`); a `write` or `edit` stopped this way may still land when the
  disk answers. Results are otherwise unchanged.
- The debug log records each external sub-agent (`backend: acp`) hotl
  starts, with its program and process id.
- A `read` or `edit` with `minified: true` now reads and writes the file
  beside the console too, with the same 30-second limit, and Esc stops an
  `edit` with `minified: true` at once.
- An MCP call no longer freezes the console while hotl checks the
  server's program. hotl used to read the whole program (and every script
  named in its arguments) twice on every call; it now reads a file again
  only when its size, modified time or, on macOS and Linux, its change
  time or file number on disk differ from the last read, and it does that
  read beside the console. The program of each local server is first read
  when the `mcp` tool is set up. A program swapped during a session is
  still refused on the next call with the same message as before. On
  Windows only size and modified time are compared.
- hotl no longer prints over the console. Warnings found while starting,
  on `/reload` and on `/model` (a bad `agents/*.md` file, an unknown
  effort level or `[agents] isolation` value, a non-loopback `http://`
  `base_url`) are shown once, as console notices or, for `hotl -p`, as
  `hotl:` lines before the run. The line for each host decision in the
  network ask (`egress: allowed …`, `egress: denied …`), a hook evicted
  after three failures, a sub-agent's denied host and an unwritable
  sub-agent brief file now go to the debug log as `note` records instead
  of stderr. In `hotl -p`, the warning about earlier session logs that
  hold secrets is printed when the run ends, if that check has finished by
  then, and `hotl doctor` shows the cleartext `base_url` warning on its
  provider row.
- The warning that a non-loopback `http://` base URL sends your key or your
  prompts unencrypted now prints once per run. The console printed it twice,
  once for the key check before the screen and once more while starting.
- The docs' `hotl doctor` sample, the `-p` exit codes, the `--json` frame
  types and outcome kinds, and the engine defaults are now written from the
  code and checked by a test, as are the commands, flags and console
  commands the pages name. The quickstart no longer promises a rollback, a
  banner or a `[y/N]` line, and the engine defaults read 100 steps and
  64000 output tokens, as the code has. The quickstart's `hotl doctor`
  sample uses the OpenAI-compatible setup its step 2 shows, and the
  headless section says a run with nobody present denies only calls that
  would ask: in the default bypass mode nothing asks.
- `hotl doctor` prints its rows in a fixed order: the `shell` row now comes
  after every `sandbox` row, and the list of paths shell commands cannot
  read starts with `sandbox:`.
- `hotl skills add`, `hotl plugins add` and their `update` pass a git source
  to `git clone` after `--`, so a source that starts with `-` is read as a
  repository and never as a git option.
- A sub-agent that was stopped mid-turn and then resumed returns the answer
  of its new turn. Before, `resume` could return the stopped turn's
  "cancelled" result at once and leave the new answer unread.
- A sub-agent that can edit files can now resume its own sub-agent that can
  edit files. Before, that `resume` waited forever for the lock its parent
  already held. A `resume` still waiting for that lock stops when the turn
  is cancelled and leaves the sub-agent parked.
- A sub-agent whose definition names its own `model` records that model in
  its session log, so `hotl stats` prices its tokens at the right rate.
  Before, the log named the parent's model.
- `hotl export` masks each secret before it escapes the text, so a secret
  holding `&`, `<`, `>` or a quote is masked in the HTML page and inside a
  tool call's JSON too. Each Markdown code fence is one backtick longer than
  the longest run of backticks inside it, so a body holding four or more
  backticks stays inside its block.
- A turn, sub-agent or workflow agent that stops early now says why in a
  plain sentence, such as `the turn did not complete: interrupted` or
  ``The sub-agent did not finish: stopped — `bash` failed too many times in
  a row``, where before it printed hotl's internal names like `Cancelled`
  or `Error { message: … }`. Notification hooks get the same sentence.
- An unknown provider in the model setting names the setting, where it can
  come from and the providers to use: ``unknown provider `<p>` in the model
  setting `<p>/<model>` (from HOTL_MODEL or [provider] model)``.
- A wrong `--sandbox` value says what its one value does, and `--search`
  without a bare `-r` shows the command to type:
  `hotl -r --search <text>`.
- `hotl mcp add` names the real path of `config.toml` on this machine,
  where before it always said `~/.config/hotl/config.toml`.
- `hotl workflows list` prints its warnings about saved files that do not
  load on stderr, so the list on stdout is only the recipes.
- The `hotl --resume` list asks again after a wrong entry, saying
  `type a number from 1 to <N>, or press enter to cancel`, and gives up with
  exit 2 after three. Enter on an empty line prints `hotl: no session picked`
  and exits 0, where before both ended the run with exit 2.
- A mistyped command is no longer looked up as a session id. `hotl docter`
  says ``did you mean `hotl doctor`?``, `hotl "fix the bug"` says it looks
  like a prompt and shows `hotl -p`, another lower-case word is an unknown
  command, and an id that matches nothing says
  ``no session id starts with `<id>` ``. All exit 2. A prefix that fits
  several sessions lists up to ten with name and age, for `hotl <prefix>`
  and `-r` alike.
- With no API key, the console no longer takes the screen and then fails.
  It checks first, prints `no API key for <provider>/<model>.` with lines
  to copy for Anthropic, OpenAI and a local server, adds the first-run hint
  when there is no config, and exits 1. `-p` and `hotl acp` print the same
  message. The editor error no longer says to run `hotl setup`, which
  cannot store a key; it names `ANTHROPIC_API_KEY` and `hotl doctor`.
- The first-run palette screen is marked as shown when you close it with a
  key, not when it opens, so a start that fails with the screen up shows it
  again next time.
- A first console start with no config now says, after the first-run hint,
  that the permission mode is `bypass` and that `/mode ask` turns prompts
  on, then `type a request, or / for commands`.
- `hotl approve` no longer disconnects the person attached to the session.
  It connects on the side, lists or answers one item, and leaves; the
  attached person sees `<ask|question> #<id> was answered from another
  terminal`, and their `hotl attach` stops waiting for that answer, so the
  next line they type is sent as a new request instead of being lost as a
  late answer. The same holds when a held item expires. Both notices carry
  the closed ids in `_meta["hotl.dev/closed"]`, and the extensions schema
  lists it. It now waits for the
  session to say it has sent everything instead of a fixed 1.5 s, and a
  session too old to do that is reported after 3 s with exit 1. Network
  asks can be answered too: `hotl approve <id> --egress <n> allow|deny`.
  Sockets take a new `initialize` key for this,
  `clientCapabilities._meta["hotl.dev/side"]`, and the extensions schema
  lists it.
- `hotl serve`, which runs every `hotl bg` session, now stops cleanly on
  SIGTERM (`kill <pid>`) or SIGHUP: it removes its socket, token file and
  status file and exits 0. Before, it died at once and left all three
  behind. The `session_end` hook now gets up to 10 s to finish however a
  session ends: `/stop`, a signal, a client closing `hotl acp`, or quitting
  the console.
- `hotl attach` shows the agent's questions. A question prints on stderr
  with numbered choices; type a number to pick one (numbers separated by
  commas when several are allowed), any other text to send your own
  answer, or an empty line to see it again. Before, attach dropped
  questions and the turn waited. A question parked in a background session
  now expires after `[behavior] ask_expiry_secs` like an ask, and is left
  unanswered the way a headless run leaves it; the notice reads
  `<n> parked item(s) expired after <s> s with no human: asks were denied,
  questions were left unanswered`. This includes a workflow's
  `human_input` step in a background session: it now ends with no answer
  after `ask_expiry_secs` (one hour by default) even when its own
  `timeout_secs` is longer. When the start of an id matches more
  than one live session, `hotl attach` and `hotl approve` list the matches
  and exit 2 instead of picking the first. Attach's compacted and todo
  lines now read as headless ones do.
- `hotl bg` waits up to 10 s for the background session to come up before
  it reports. When the session starts it prints the stored session id and
  how to attach, answer asks and stop. When it fails (no API key, a bad
  `--resume`), `hotl bg` prints the last 20 lines of its log and exits with
  the failed process's code instead of saying `started`. Background ids are
  now `bg-` and six random letters and digits instead of the launcher's
  process number, an id already in use is never reused, and a log is added
  to instead of emptied. `hotl bg --resume` takes what `hotl -p --resume`
  takes: the start of an id, a session name, or `@last`, and its usage line
  and its error for a missing value say so.
- Headless output and exit. `hotl -p` ends its answer with a newline when
  the model's last words have none. When stdout closes early
  (`hotl -p … | head -1`), the run stops the turn, prints nothing more, runs
  `SessionEnd` hooks and exits 141 instead of crashing. `SIGTERM` and `SIGHUP`
  stop the turn, wait up to 2 s for it, run `SessionEnd` hooks and exit 143.
  A run or `hotl serve` started with SIGHUP ignored, as `nohup` does, keeps
  ignoring it, so closing the terminal still leaves it running. A
  second `Ctrl-C` now exits at once rather than waiting up to 20 s for hooks.
  `--json` runs send the model the same "do not retry bash" text a text run
  does, and `--json-schema` runs now do too. The first denied ask in a run
  says how to allow it, and the denial-spiral stop names the last denied call
  and the permission mode. A prompt that starts with `-` goes after `--`
  (`hotl -p -- "- [ ] finish the list"`), and one read as a flag says so.
  `--shell-trace` leaves a file that is not a shell trace in place instead of
  deleting it. A runtime that cannot start prints `hotl: could not start:` and
  exits 1 instead of crashing.
- `hotl -p --plan` no longer exits 3 because files were already changed or
  untracked before the run. It notes what `git status` lists before the
  prompt and blames the run only for files that are new to that list or
  whose status, size or modified time changed, or that the run took off
  the list by deleting them or throwing away their edits. The plan copy that
  `[plan] repo_dir` writes never counts.
- `hotl --resume <session> -p "…"` now runs the model the session was
  switched to with `/model`, as the console does. When this machine cannot
  serve that model, stderr says so and the run uses the configured model. A
  session saved while plan was still a mode keeps plan on when resumed
  headless. With `-w <name>`, a headless run files its plan and memory note
  under the worktree's project, and `--plan -w <name>` checks the worktree for
  changed files instead of the main checkout. A headless run's log now records
  its folder, mode, plan, effort and model the way a console session's does.
- A `hotl bg` session started with no name now gets a title after its first
  turn, as a console session does, and `hotl bg -w <name>` files its plan and
  memory note under the worktree's project instead of the main checkout's.
  `--json-schema --plan` now starts the run with the plan-mode note.
- The `[retention]` prune and the check for secrets in older session logs
  now run for every way of opening a session — the console, `hotl acp`,
  `hotl serve`, `hotl bg` — not only for `-p`, in the background, once per
  process. A prune that could not delete something is tried again at the
  next start, and the secrets check reads everything again weekly. Its
  warning now shows at the next start, on every surface, until a check finds
  nothing. The log of a stopped background session is now removed once it
  is a week old, with that session's leftover socket, token and status files.
- A headless plan-mode run inside a git repository now exits 3 when hotl
  could not check whether it changed files, with the reason on stderr.
  Before this it exited 0, as if the tree were clean.
- `HOTL_SCRUB_ENV_STRICT=0`, `HOTL_PROXY_AUTH=off` and
  `HOTL_WEB_ALLOW_METADATA=1` now each print a warning line at start. Before
  this, each turned a protection off and only `hotl doctor` said so.
- A model call that never finished now counts toward `max_cost_usd` and the
  session totals. On Anthropic models, a call you cancel, a call sent again
  after it broke off, and a call sent ahead and then thrown away are counted
  from the prompt size the provider reported when the call started; a call
  that finishes is counted once, at its final figure. A compaction summary
  that was stopped or given up on, or whose fold could not be saved, is
  counted the same way in the session totals, but like every summary it
  does not yet count toward `max_cost_usd`. A cache keep-alive call
  still running when its tool ends gets up to 200 ms to report before it is
  stopped. The OpenAI dialects report nothing until a call finishes, so
  there such calls are still not counted.

- The list of prompts waiting behind a running turn can no longer grow
  without limit. Past 64 waiting prompts a new one joins the last waiting
  prompt of its own kind, but prompts of two kinds sent in turn (an editor's
  prompts and hotl's own follow-ups) kept adding new entries. Now, with 128
  waiting, a prompt that cannot join the last one is not queued, and hotl
  shows `prompt not queued: 128 prompts are already waiting. Wait for the
  current turn, or press Esc to stop it.` An ACP client gets that text back
  as the error answer to its `session/prompt`, with the new code `-32004`,
  instead of waiting forever.
- A message you send while a turn runs is no longer lost without a word
  when the session log can no longer be written. Before this, the message
  was held until the next step and then quietly dropped. Now hotl shows
  `your message was not saved: the session log is sealed`, or `N messages
  were not saved: …` when several were waiting.
- Three error messages now say what happened. A reply from the model that
  stops with no finish signal says `the model's reply ended early with no
  finish signal. Send the prompt again.` instead of `stream ended without
  completion`; a turn whose session ended before the model was asked says
  `the session ended before the model could be called` instead of `session
  closed`; and a step that could not be prepared for saving says `could not
  save this step (internal error)` instead of claiming the session was
  shutting down.
- A todo list or presented plan that could not be saved to the session log
  is no longer shown or used. Before this, the new list replaced the old
  one in the session, its plan file was written and the screen updated,
  even though the log never recorded it. Now the old list stays.
- The reminder "the last two calls failed the same way" now needs the same
  error twice. Before this, the same call failing twice with two different
  errors, for example a missing file and then a permission error, was
  called the same failure. Numbers and temporary folder paths are ignored
  when comparing, so a test run that fails the same way twice with
  different timings still counts as the same failure.
- Two sessions saving the plan file for the same project at once no longer
  share one scratch file, and the JSON and Markdown copies no longer share
  one either. Before this, both wrote to `current.tmp`, so one could rename
  the other's half-written file into place. Each save now uses its own
  scratch file and flushes it to disk before putting it in place, and a
  save removes scratch files left by hotl processes that are no longer
  running.
- Folding a session that wrote large files no longer falls back to the
  "history dropped" placeholder. Before this, the text sent to write the
  summary cut tool results short but kept every tool call's input whole, so
  a few large `write` calls could make it nearly as big as the whole
  context window, and the summary failed. Now each tool call's input is cut
  to the same length as its result (600 bytes, or 2 KB for the most recent
  calls), and each note hotl added to the conversation to 2 KB, with
  `… [N more bytes]` where text was cut. Your own messages (including ones
  sent while a turn was running), the model's replies, the summary from an
  earlier fold, and instruction and memory files are never cut. The `/goal`
  check reads the same shortened text.
  A fold also no longer keeps a stretch of history that opens on two or
  more of your messages sent while tools were running, which left their
  results with no call in front of them, and a model whose catalog entry
  counts more than 3.5 characters per token is now counted as 3.5, so its
  fold starts a little earlier instead of too late.
- A `post_tool` hook that answers with the result it was shown no longer
  cuts a large result down. Before this, the hook saw only the first 2 KB of
  a long result, and whatever it sent back replaced the whole thing, so a
  hook that simply passed its input back left the model 2 KB of a long file.
  Now an answer equal to what the hook was shown changes nothing, and the
  hook's input carries `"result_truncated": true` when it was shown only
  part of the result. Any other answer still replaces the whole result.
  With several `post_tool` hooks, each answer is compared with what that
  hook itself was shown, so a later hook cannot undo an earlier hook's
  replacement by accident.
- `Esc` now works in every wait a turn can sit in. Before this, `Esc`
  pressed while a `user_prompt` hook ran was lost, and the turn went on to
  ask the model anyway; a `stop` hook and a tool call waiting for a free
  process slot ignored it until they finished on their own; and `Esc` while
  `/goal` judged the condition was reported as `goal evaluation returned no
  verdict`. Now each of them stops at once: a stopped prompt hook asks the
  model nothing, a stopped `stop` hook ends the turn, a call still waiting
  for a slot is not run, and a stopped goal check ends the turn as stopped
  with the goal still set. In a batch of calls, a call reached after `Esc`
  is no longer started, and a call stopped while it waited for a free slot
  is shown as not run instead of staying queued. A network ask from a
  background job after an interrupted turn, after `Esc` with nothing
  running, or after a `/compact` stopped with `Esc` now reaches you, where
  before it was refused at once.
- `Esc` now stops a turn even when the screen or client reading its output
  has fallen behind. Before this, a reader that stopped reading left the
  turn waiting to hand over its next piece of output, where `Esc` was never
  seen, so the turn kept running. Now a stopped turn drops output nobody
  has taken and ends. A one-shot `hotl` run now keeps reading the last
  output while it shuts down, so a full output buffer can no longer make it
  skip the `session_end` hook.
- A prediction the model makes about a `bash` or `grep` result is now
  checked against the command's full output. Before this, it was checked
  after a long output had been cut down to its start and end, or after a
  `post_tool` hook had rewritten it, so a right guess could count as wrong
  and the rest of the calls in that batch were skipped. When the same call
  appears twice in one batch, the note about a wrong guess now names the
  call that was wrong, where before it could name a different one. A call
  that never ran, because it was refused, blocked by a hook, named a tool
  that does not exist or was stopped, no longer counts as a wrong guess in
  `turn_done`'s `mispredictions`.
- `Esc` during a fold can no longer leave the session log and the history in
  memory telling two different stories. Before this, a stop that landed
  while the fold's entry was being written could leave the entry on disk
  while the session went on with the old history, so a resume saw a
  different conversation from the one that ran. Now `Esc` stops a fold only
  while the `pre_compact` hook or the summary is still running; once the
  entry is being written, the fold finishes and then the turn stops. A
  `/compact` you started yourself now stops on `Esc` too, with the notice
  `compaction stopped`, where before it ran to the end.
- A `/model` switch made while a turn is running now waits for that turn to
  end. Before this, a fold or a clear in the middle of a long turn counted as
  the end, so the rest of the turn could jump to the new model, use the wrong
  model, or crash when the turn had already fallen back to a backup model and
  the switch was to another provider. A switch that is refused when the turn
  ends now says `model not switched:` and the reason, instead of passing as a
  fold message. `/btw` now asks the model the session is using now, not the
  one it started with.
- Folding a long session no longer summarizes away the project instruction
  file and memory. Before this, the first fold folded them into the summary
  with the rest of the history, so the model lost their exact words and the
  cached start of every request had to be paid for again. Now the
  environment line, the worktree line, memory and the project instruction
  file stay word for word at the start through every fold.
- A tool call that the model's reply cut off part way through, most often at
  the output-token limit, is no longer run. Before this, hotl closed the
  unfinished input and ran it, so a `write` could save half a file and a shell
  command could run with a shortened path. Now that call gets an error result
  that tells the model to send it again in full, calls after it in the same
  reply are not run, and calls before it run as before. If the reply was
  refused or simply ended instead, nothing in it runs and the turn ends as it
  would have. Four cut-off calls in one turn end the turn with a message that
  says why.
- A permission prompt no longer hides the part of a command that comes after
  a broken terminal escape code. Before this, `echo ok` followed by an
  unfinished escape and `; rm -rf ~` was shown as just `echo ok`. Now only the
  escape's first two characters are taken out, the rest of the text is shown,
  and the prompt shows `␛` wherever an escape code was removed.
- Turning plan mode on or off while a tool was running no longer breaks the
  session. Before this, the note that tells the model about the change landed
  between the tool call and its result, and every later request was refused
  until the session was resumed. Now the note waits until the tool results
  are in, or until the model's current reply has finished, and turning plan
  mode on and back off in that time sends no note at all. Turning it on when
  it is already on no longer sends the same note twice.
- A `[formatters]` or `[diagnostics]` entry whose value is not a text
  command is now reported as a start-up warning instead of being skipped
  without a word.
- A skill whose `description:` is a block (`>`, `>-`, `|` or `|-`
  followed by indented lines) now shows the whole text, joined into one
  line, instead of `>`. A skill file that cannot be read or is not UTF-8
  text is named in the skill warnings instead of vanishing. Two skill
  folders with the same name resolve the same way every run (the folder
  name that sorts first wins). Finding skills reads only the first 8 KB of
  each file, and loading a skill returns at most 200 KB with a note telling
  the agent how to read the rest.
- `glob` now matches a pattern that starts with `./` (`./src/*.rs`) or
  is an absolute path inside `path`; before, both matched nothing. An
  absolute pattern anywhere else is refused with a note that patterns are
  relative to `path`. The `bash` note that blames the sandbox for a refusal
  now appears only when the refusal names a path outside the workspace, the
  temp directory and `[sandbox].writable` (a relative path such as
  `../sibling/out.txt` counts from the workspace), so an SSH key refusal or
  a locked file inside the project no longer sends the model to the sandbox
  settings.
- A `recall` search of the session log now shows the part of a long item
  where the text matched: the excerpt starts up to 1,000 bytes before the
  match and marks how many bytes were left out before and after it. Before,
  a match past the first 4,000 bytes of a tool result came back as an
  excerpt that did not contain it. The search reads the log from its end and
  stops once it has enough hits, instead of loading the whole file; the
  console's `hotl -r --search` gets the same excerpts.
- A background job killed by `SIGPIPE`, `SIGQUIT`, `SIGILL`, `SIGFPE` or
  `SIGALRM` now writes the signal's name to `rc` (for example
  `killed:SIGPIPE`) instead of `killed:signal 13`. The job's completion note
  reads only the end of its log instead of loading the whole file. A session
  keeps every running job and the 32 most recently finished ones in `/jobs`;
  older finished jobs leave the list, and their files stay on disk. Two jobs
  started at the same moment can no longer both slip past `max_jobs`.
- An `edit` whose `old_string` matches more than once now names the lines
  it matched (the first five, then how many more), so the model can add the
  right surrounding lines. An edit whose `old_string` and `new_string` are the
  same, or a whitespace-tolerant edit that would leave the file as it was, now
  fails with a message saying so instead of reporting success; the file is not
  written and no formatter or check runs. An edit of a file that is not UTF-8
  now says so and points at `bash`, instead of an unclear read error.
- The `[formatters]` and `[diagnostics]` commands now run in the session's
  working directory, so a session started with `-w`, or an isolated
  sub-agent, formats and checks its own worktree instead of the folder hotl
  was started in. Esc now stops either command: a cancelled formatter leaves
  the edit in place, says it was not formatted, and skips the check; a
  cancelled check says the edit was still applied. When the formatter changed
  the file, an `edit` result no longer shows its `→ result:` lines, which
  showed the text from before formatting; the note asks for a re-read
  instead.
- `web_fetch` no longer flattens a page into one long line. Headings,
  paragraphs, table rows and list items start their own lines, list items
  start with `- `, and code blocks keep their line breaks and spacing. A link
  now shows where it goes, as `text (https://…)`, with relative links made
  full against the page address and one space before the target; links to a
  spot on the same page, `javascript:`, `mailto:`, `tel:` and `data:` links,
  and links whose text is already the address show the text only. A `>` inside a quoted attribute no longer cuts
  a tag short, comments and the page head are dropped, and dashes, curly
  quotes, `&hellip;`, `&copy;` and every numbered character such as `&#8212;`
  are turned back into their characters.
- `grep` no longer throws away its matches when ripgrep cannot read one
  folder or file. The matches come back with a note naming up to three paths
  it could not read, and a search that found nothing says which paths it
  could not read instead of telling the model to check its pattern. Paths
  are now printed relative to the working directory (`src/x.rs:12:text`, the
  same form `glob` prints) instead of starting with the full folder path. The
  search now stops once it has 50 KB of results, ending at a whole line,
  instead of walking the rest of the tree, and stops after 20 seconds with
  whatever it found so far.
- `read` now always ends. A file with no line break for 1 MB after a line
  was clipped at 8 KB (minified or binary data) shows the clipped line and a
  note saying to use `bash` (`head -c`, `cut -c`) instead of scanning the
  whole file. A file whose first 8 KB holds a zero byte is refused as binary,
  with its size. Outside the working directory, a folder, a device such as
  `/dev/zero`, a pipe or a socket is refused before it is opened, so the call
  no longer hangs; a folder's message points to `glob`. Esc now stops a long
  `read`. A read whose `limit` ends on the last line of the file no longer
  says the output was truncated.
- `write` no longer empties a file before writing it. Inside the working
  directory or a granted writable folder, the new contents go to a temporary
  file that then replaces the old one in one step, as `edit` already did, so
  a crash or a full disk leaves the old file whole, and the file keeps its
  permissions. Because the file is replaced, not rewritten: a second hard
  link to it keeps the old contents; a read-only file in a folder hotl can
  write to is replaced (and stays read-only), so `chmod a-w` no longer stops
  `write`, as it already did not stop `edit`; and the file is a new file on
  disk after every `write`, so a tool watching the old one loses it and a
  file mounted on its own into a container cannot be written. A `write` over an existing file in a folder hotl cannot add
  files to now fails instead of overwriting it in place. Outside those
  folders, `write` and `edit` still write in place but now flush the file to
  disk before they report success.
- `web_fetch` no longer loads a whole page into memory before cutting it.
  It reads at most 2 MB of a page, turns HTML into text, and then keeps the
  first 100 KB of that text. Before this, it cut the raw HTML at 100 KB, so
  a page with a large header of styles or scripts came back with no article
  text at all. The note at the end now counts page text
  (`[truncated: showing the first 100KB of 240KB of page text]`), and a
  second note says when the 2 MB limit stopped the download. A server that
  announces more than 20 MB is refused before anything is read, and a PDF,
  image, archive or other page that is not text is refused with its type and
  size instead of being shown as garbled text. A page sent with a generic
  label (`application/octet-stream`, a YAML, TOML or shell script type) is
  read like a page with no label: it is shown unless its first 8 KB hold a
  zero byte. When a page redirects to
  another host, the result is labelled with the host it ended on and says
  which host it was redirected from. Esc now stops `web_search` and a
  `web_fetch` that is waiting on a network question, and a long URL in the
  approval prompt counts the characters it left out, not bytes.
- Long `bash` output now keeps its end. Output over 50 KB shows the first
  10 KB and the last 40 KB, cut at line breaks, with a line in between that
  says how many bytes were left out. Before this, only the first 50 KB was
  kept, so the error summary at the end of a long build was lost. Terminal
  color codes are now removed before the model sees the output, and a line
  redrawn in place (a progress bar) shows only its last state. A `!` command
  is cut the same way.
- A `bash` call that runs past its time limit, or that you cancel, now
  returns what the command printed before it was stopped, followed by the
  reason (`[timed out after 30s; the command and its child processes were
  killed]` or `[cancelled by the user; …]`). Before this, everything it had
  printed was thrown away. A `timeout_ms` below 100 now counts as 100, so
  `timeout_ms: 0` no longer stops the command before it starts.
- An `edit` whose text matched only after hotl allowed for different
  indentation no longer leaves an extra blank line when the text ends in a
  newline, and deleting a line that way now removes the whole line. A file
  with Windows line endings (`\r\n`) keeps them on every line the edit writes,
  and a file that did not end in a newline still does not. A blank line at
  the end of `old_string` now has to match a blank line in the file.
- A repository cloned over SSH and the same one cloned over HTTPS are now
  one project, so they share project memory and the plan file. The origin
  URL is read as `host/path` before it names the project, so the project's
  name changes once for every repository that has a remote. The project
  `MEMORY.md` and the saved plan kept under the old name are moved to the
  new one the first time a session or `hotl doctor` runs there.
- A new session log's folder is now saved to disk right after the log is
  created, so a power cut cannot lose a session whose first lines were
  already reported as saved. A folder that cannot be synced, as on some network
  drives, does not stop the session, and `/remember` no longer reports a
  saved note as failed when only that last folder sync went wrong.
- Masking secrets in the session log now changes only text. A secret that
  equals a field name, a run of digits, or a word the log uses such as
  `tool_use` can no longer damage a log line, and a secret's name with a
  quote in it is written safely. `SSH_AUTH_SOCK`, `XAUTHORITY`,
  `PASSWORD_STORE_DIR`, `GPG_AGENT_INFO`, `GIT_AUTHOR_*`, `GIT_COMMITTER_*`
  and names ending in `_SOCK`, `_DIR` or `_PATH` are no longer treated as
  secrets. A `-----BEGIN` in ordinary text no longer blanks the rest of it.
- A sub-agent's worktree no longer leaves out a nested git repository
  without saying so. A folder inside the project that is its own repository
  is still not copied, and the sub-agent is now told, with
  `<path>: nested repository not copied`.
- `hotl -w` now works when started from a git worktree you made yourself;
  the new worktree goes under the main repository's `.git/hotl-worktrees/`
  instead of failing.
- A session worktree's lock now has one owner. `hotl -w` or `hotl -r` on a
  worktree another running session holds is refused with `worktree <path> is
  in use by session <id> (pid <n>)` instead of taking the lock away, a lock
  whose process is gone is taken over, and a lock hotl did not write is left
  alone with a message saying how to unlock it. `/reload`, or an editor
  loading or forking the session it has open, hands the lock from the open
  session to the new one. Exiting no longer unlocks a lock that another
  session took in the meantime.
- Sub-agent worktrees now say whose they are. A running sub-agent's worktree
  is locked with its session and is never offered by `hotl gc`; once its
  process is gone, `hotl gc` asks with `left by a sub-agent of session <id>,
  which is no longer running`, and a worktree kept after a merge conflict
  asks with `kept after a merge conflict in session <id>`. A worktree with no
  lock now says `no owner recorded`, and one locked by something else says
  `locked by something other than hotl (<reason>)`. When isolation cannot be used, the
  sub-agent result says why.
- A workflow that a `human_input` step sends back to an earlier phase no
  longer shows that phase's agents as running forever. Each visit's agents
  now get their own ids, ending `@2`, `@3` and so on. Cancelling a run that
  is waiting on a `human_input` step with no `timeout_secs` now stops it at
  once instead of waiting for an answer, and the question is taken back so
  the next resume does not warn about an unanswered question. A phase that would go over
  `max_agents` now fails before any of its agents start, and when one agent's
  prompt names a value that is not there, the other agents of that phase are
  stopped instead of running to the end.
- Resuming a workflow now replays each stored answer once. Before this, three
  votes on the same question all replayed the last stored vote, and the rounds
  of an `until_quiet` phase all replayed the last round, so a resumed run could
  flip a vote or lose everything earlier rounds found. A call with no stored
  answer left runs for real, replayed calls no longer count against
  `max_agents`, and a journal whose last line was cut inside an accented letter
  or emoji keeps every line before it, and the first answer recorded after
  that cut line is no longer lost on the next resume. Journals written by
  earlier versions still replay.
- Two sessions that `/remember` a note at the same moment no longer lose one
  of the notes or fail with a missing-file error. Each write now waits its turn
  on a `MEMORY.md.lock` file beside the memory file, and after two seconds of
  waiting it is refused with `another hotl session is writing the memory file;
  try again in a moment`. The write goes through a temp file with its own name
  and is flushed to disk before it replaces the memory file. On a drive that
  does not support file locks the note is written without waiting.
- Opening, resuming or forking a session now stops with `could not write …
  to the session log: …` when hotl cannot record the session's name, title,
  working directory, permission mode, plan mode, model, effort level, goal,
  worktree or opening context. Before this the failure was ignored and the
  session ran on: a resume could fall back to the default permission mode, a
  worktree session could run in the main checkout on the next resume, and no
  later turn could be saved anyway. When the worktree was already made, the
  message names its folder and branch and says to remove it with `hotl gc`.
- `hotl gc` no longer deletes a session that is open in another hotl process,
  or any session that one was resumed from. Each running session now holds a
  lock on its log, and `hotl gc` and the startup prune keep any session whose
  lock they cannot take, and say how many. A session is now deleted log last,
  so a delete that fails partway leaves the log for the next run and is
  reported as not fully deleted instead of counted as pruned. `hotl gc` also
  removes `.blobs` and `.jobs` folders that have no session log, and temp
  folders left behind by `--ephemeral` runs that crashed; a temp folder
  whose log changed in the last ten seconds is left for a later run.
- `hotl gc --days N` or `--keep N` typed at a terminal now lists what it would
  delete and asks `delete {n} session(s) ({size})? [y/N]` first; `--yes` (or
  `-y`) skips the question. A policy from `config.toml`, a script or cron line
  with no terminal, and `--dry-run` never ask. With no policy set, `hotl gc`
  now says how many sessions the store holds and how much space they take.
- When an earlier session of a resumed conversation is left out (its log is
  missing or damaged, its history loops, or the conversation was resumed more
  than 32 times), the newer sessions now keep the right part of their history.
  Before this, a summary or rewind in a newer session could keep the wrong
  messages, and could start with a tool result whose call was gone, so the
  provider refused the next request. A tool result whose call was in the
  left-out session is now dropped with a warning that says how many. New
  session logs record how many messages they inherited; older hotl versions
  ignore that.
- A session whose log has a line in the middle that cannot be read now loads
  everything before that line, with a warning that names the line and how many
  lines after it were left out. Before this, that session and every session
  resumed from it failed to load. When the damaged log belongs to an earlier
  session the conversation was resumed from, that session and everything
  older are left out with a warning that says the session is damaged; before
  this, a damaged first line was reported as `most likely removed by hotl gc`.
- A session whose log was cut off in the middle of an accented letter or an
  emoji, because hotl was killed while writing, now loads. The cut line is
  dropped with a warning and everything before it is kept, as for any other
  cut-off last line. Before this, that session and every session resumed
  from it failed to load with `stream did not contain valid UTF-8`.
- A program that connects to a `hotl serve` session and sends nothing no
  longer holds up the client that is attached. hotl checks up to 8 new
  connections at a time while it keeps serving the attached client, drops
  one that has not sent its token within 5 seconds, and closes a ninth at
  once.
- A value from a remote MCP server's `headers` that is 8 or more characters
  long is now shown as `[redacted]` when the server quotes it back in an
  error, as the token already was. The `DELETE` that ends the session now
  carries the configured headers and the MCP version, so a server that
  checks them frees the session.
- A byte that is not valid text in a remote MCP server's event stream no
  longer makes hotl drop the start of the next event, and a large event
  that arrives in many small pieces is read once instead of once per
  piece.
- When a call to a remote MCP server times out or is cancelled, hotl now
  closes that call's connection, and closing the server's connection
  closes all of them. Before this each call's connection stayed open until
  the server ended it, however long that took. A notice hotl sends to the
  server gets 30 seconds.
- When a remote MCP server ends its reply without answering the call, the
  call now fails at once with
  `` `<name>` closed the reply stream before answering ``. Before this the
  call waited 30 seconds, or 10 minutes for a tool call.
- An error status from a remote MCP server, such as `503`, now fails only
  the call it answered, with
  `` `<name>` answered <status>: <start of the reply> ``, and the next call
  works. An error status in reply to a notice hotl sent is ignored. Before
  this any error status closed the connection, and every call after it
  failed until hotl reconnected. `401`, `403`, redirects and a `404` for a
  forgotten session still close the connection.
- A remote MCP server's reply is now measured while it arrives. A reply
  that grows past 8 MiB is stopped there with the usual "too large" error,
  and only the first 4 KiB of an error reply is read. Before this hotl read
  the whole reply first, so a server that never stopped sending held the
  call and kept filling memory.
- The console no longer stops handling keys while it sends a large prompt
  to a session that is still writing to it. What it sends is queued and the
  console keeps reading. Before this, a prompt with an image sent while a
  turn was streaming could leave the console and the session waiting on
  each other for ever.
- When the session refuses a request the console sent, such as a mode
  change, `/compact`, `/goal`, a rename or a color, the transcript now shows
  `` `<request>` was refused: <reason> ``. Before this the refusal was
  dropped without a word.
- When its standard input closes, `hotl acp` now stops the running turn and
  gives the session up to 10 seconds to finish before it exits with code 0,
  so a `session_end` hook runs. Before this it exited at once and the hook
  did not run.
- A `session/prompt` is now always answered. If the session behind it has
  ended, the client gets error `-32603` with
  `session/prompt: the session is gone`, both for a prompt sent after the
  end and for every prompt still waiting when it ended. Permission asks,
  questions and network asks still open at that moment get their usual
  default answer (deny, no human, no answer). Before this the client waited
  for ever.
- `hotl acp`, `hotl serve` and the console keep reading requests while the
  other side is not reading what hotl writes. Before this, a client that
  sent a large message while not reading could leave both sides waiting on
  each other for ever. A reply is queued and the next request is read at
  once; the running turn's text waits once 64 of its lines are queued.
- `hotl acp` stops when its client has not read its output for 120 seconds:
  it stops the running turn, prints
  `hotl acp: the client has not read hotl's output for 120 s; stopping.`
  on standard error and exits with code 1. Before this it waited for ever
  with the turn frozen. If more than 128 MiB of replies pile up unread, it
  stops the same way and says
  `hotl acp: the client left more than 128 MiB of hotl's replies unread; stopping.`
- A very long answer from an external agent run as a sub-agent no longer
  grows hotl's memory without limit. hotl keeps the last 1 MiB of each
  answer, which still holds the agent's closing report block.
- An external agent run as a sub-agent can no longer make hotl work on an
  unlimited number of its permission requests at once. hotl decides at most
  16 at a time; the rest wait their turn, and the agent's text keeps
  arriving while they wait.
- A request from an MCP server whose id is a string of digits, null, or
  something other than a number or string is now answered with that id
  exactly as the server sent it. Before this, hotl answered `"7"` as `7`,
  and did not answer at all when the id was null or a list, so the server
  could wait for ever. A reply that carries `error` but no `result` now
  counts as a refusal even when `error` is not an object.
- An external agent run as a sub-agent is stopped the same way as an MCP
  server: after its grace it is asked to stop, then given the grace once
  more before it and everything it started are stopped. If hotl cannot set
  up control of the agent's process tree, it now says so instead of staying
  silent. When the agent cannot be started, the message names the agent you
  configured and, if the sandbox runs it through another program such as
  `sandbox-exec` or `bwrap`, that program too:
  ``could not start `my-agent` (through `bwrap`): …``.
- An MCP server that hotl started is now stopped the way the MCP spec asks:
  hotl closes its input, waits 2 seconds, asks it to stop, waits 2 more
  seconds, then stops it and every program it started. Before this, hotl
  stopped only the server itself, at once, and anything the server had
  started kept running. Each server now runs in its own process group, apart
  from hotl's terminal. When hotl itself exits it does not wait: each server
  and every program it started are stopped at once.
- hotl now checks the MCP version a server answers with when it connects.
  It accepts 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05; any other
  version stops the connect with "`<name>` speaks MCP <version>; hotl speaks
  2025-06-18". A server that does not say it has tools is no longer asked
  for its tool list; listing it says "(this server did not say it has
  tools, so hotl did not ask it for a list)" instead of showing no tools.
- Pressing Esc during an MCP tool call now stops waiting at once, even when
  the server has stopped reading what hotl sends. Before this, hotl first
  waited up to 20 seconds to hand the server the cancel notice.
- An MCP tool result with no text no longer reaches the model as an empty
  result. Each image, audio clip, resource link or embedded resource now
  shows as one line in its place, such as
  `[image, image/png, 48 KiB, not shown]`, and a result that carries only
  `structuredContent` is passed on as that JSON.
- An MCP server that hands out its tool list in pages now has every page
  read. Before this, hotl kept only the first page, so the model never saw
  the rest of the server's tools. hotl reads at most 50 pages; past that the
  listing ends with "(tool list cut off after 50 pages)".
- A `ping` from an MCP server is now answered with an empty result, as the
  MCP spec asks. Before this, hotl answered it with "hotl does not serve
  requests", and a server that checks the connection that way could decide
  hotl was gone. Every other request from a server still gets that answer.
- `hotl acp` and `hotl serve` no longer stop reading at one byte that is not
  UTF-8. Before this, `hotl acp` quietly exited with code 0 and a program
  attached to `hotl serve` was detached. A line hotl cannot read is now
  answered with a JSON-RPC error with `"id": null` (`-32700` for a line that
  is not JSON, `-32600` for a batch, for a value that is not an object, or
  for a line over 64 MiB), and the next line is read as usual.
- `session/cancel` sent with an `id` is now answered with `"result": null`
  after the cancel. Sent as a notification, as editors do, it still gets no
  answer.
- An MCP server or an external agent that writes a byte that is not UTF-8 to
  its error output no longer stalls. Before this, hotl stopped reading that
  output, the pipe filled, and the server hung until hotl gave up on the call
  30 s or 10 minutes later.
- A long session that uses MCP tools or `recall` no longer starts dropping
  every result with "budget exhausted" after about 80 calls. Each result now
  counts only its own size against the session's 4 MiB limit for outside
  content. Before this, every call counted as 50 KiB however small it was.
  A result larger than what is left is cut to fit, and an empty result
  costs nothing.
- An MCP server that crashes on every call is now restarted three times and
  then left stopped for the rest of the session. Every later call to it says
  ``"`<name>` has crashed 4 times this session; hotl stopped restarting it"``.
  Before this, the call after each refusal started it again, so a broken
  server was restarted for ever. A remote server that answers that it no
  longer knows the session is reconnected and not counted as a crash.
- A provider's `Retry-After` is now a minimum. Before this, hotl could
  re-send after as little as half the wait it asked for, and `Retry-After: 0` or a date in the
  past re-sent at once. Now a `Retry-After: 30` waits 30 to 30.5 seconds,
  and a zero or past value waits the ordinary half to one second. A
  `Retry-After` over 60 seconds ends the request at once with
  `rate limited by the provider (HTTP 429): … it asked hotl to wait <N>s, longer than hotl waits on its own (60s)`
  (a 5xx opens with its own words, such as `the provider is overloaded (HTTP 529)`)
  instead of sleeping 30 to 60 seconds and re-sending early.
- Provider errors now say what happened and what to do next. A 401 reads
  `the provider rejected the API key (HTTP 401): … — check ANTHROPIC_API_KEY or [provider] api_key_helper`,
  with no key to check under `auth = "subscription"`, where hotl sends none,
  a 403 is told apart from it (`the provider refused this request (HTTP 403): …`),
  and rate limits, overloads, server errors and refused requests each have
  their own opening words. A failure that used up all five tries ends with
  `— gave up after 5 tries; wait a minute and send again, or switch model with /model`,
  or with `; gave up after 5 tries` when the error already says what to check.
  The old `authentication failed:`, `HTTP <n>:`, `transport error:` and
  `stream parse error:` openings are gone, and so is the
  `stream interrupted:` opening on the notice for a reply that is sampled
  again after it broke off.
- A network failure no longer prints the provider's whole address. Before
  this, a `base_url` holding a password or a key in its query string was
  shown in the retry notice, the error and the session log. Now the message
  names the host and port only, with the reason the operating system gave:
  `could not reach <host>: <cause> — check your network, VPN or proxy, or [provider] base_url`,
  `could not reach <host>: no connection within 10s — …`, or, once the reply
  has started, `the connection to <host> dropped mid-reply: <cause>`.
- A key with spaces or a line break at either end now works: hotl trims it
  before sending. A key with a line break inside it is not sent at all and
  ends at once with `no usable API key: the key has a line break or another character that cannot go in an HTTP header — check …`.
  Before this, it was retried five times as a network error.
- A reply that a proxy or gateway ends cleanly before the provider's last
  event is now sampled again, like a reply cut by a reset. Before this, it
  ended the turn as an unreadable reply. It reads
  `the reply was cut off before it finished (…) — hotl retries this on its own; …`.
- A 413 from the provider now counts as a request that is too long, so hotl
  compacts the history and tries again, as it already did for a 400 that says so.
- An error sent inside the stream by the Anthropic or Responses API now
  carries the request id of the reply it came in.
- An OpenAI-compatible chat endpoint that sends an error inside the reply
  now ends the sample with that error, `in-stream error: <what the provider said>`,
  with the status the error names (429 for a rate limit, 529 for an
  overload, 500 or the 5xx code for a server error, otherwise 400), so a
  rate limit or overload is re-sent and can move to a fallback model.
  Before this, the error chunk was skipped and the reply looked cut off.
- Tool calls from an OpenAI-compatible chat endpoint no longer run
  together. Two calls sent without an `index`, or a second call that reuses
  an `index` with a new `id`, now stay two calls; a name sent again on every
  chunk is no longer doubled (`readread`); and a call that never got an `id`
  is shown as it starts and is given `call_hotl_<n>`, the same on every
  later request. Before this, such calls merged into one broken call.
- A refusal from an OpenAI-compatible chat endpoint is now shown as the
  answer text and the turn stops as a refusal. Before this, the refusal text
  was dropped and the turn ended with an empty answer.
- An older OpenAI-compatible server that refuses `max_completion_tokens` is
  now asked once per session. Before this, every sample sent the new
  spelling, got the 400 and was sent again with `max_tokens`.
- An Anthropic 400 that says `format` about something else, such as
  `invalid base64 format` or `invalid tool_use id format`, is now shown as
  it is. Before this, hotl took it for a refusal of structured output,
  re-sent without `output_config.format` and left it off for the session.
  Only a 400 that names `output_config` or `json_schema` counts now.
- A provider that accepts the request and then sends nothing is re-sent once,
  not four times. After the second wait of `[provider] headers_secs` the
  request ends with `<host> accepted the request but sent nothing for <N>s, twice — giving up`.
  At the default that is 20 minutes, not 50. Refused and reset connections
  are still tried five times. This error, and the one for a `Retry-After`
  over 60 seconds, carry no HTTP `status` field on the JSON stream or ACP;
  the `Retry-After` one names the status in its text.

- `hotl doctor` now prints a `posture` section with every security setting
  hotl read from the environment at start, and a table of what the sandbox
  does not cover on this system (protected sub-paths outside macOS, a
  reachable container socket, UDP without the Linux filter, any host on the
  proxy's port under a Linux allowlist, hard links where untested). The first
  `bash` ask of a session shows the same list in one line. These settings are
  now read once when hotl starts, not each time they are used.

- Start-up now says so when the sandbox is weaker than it looks. On a host
  where the probe finds shell commands can still read credential folders,
  hotl prints `WARNING — this host cannot block reads of credential folders;
  shell commands can read ~/.ssh and the like.` Under
  `HOTL_SANDBOX=best-effort` on an older Linux kernel it prints
  `WARNING — HOTL_SANDBOX=best-effort: on this kernel a command can empty
  files outside the working folder.` Before this, only the ask label hinted
  at either.

- The network allowlist warning at start now also says
  `An allowed CDN host can front for other sites on the same CDN.`, and it is
  printed on every system whenever an allowlist is set, not only on Linux.

- On Windows, if hotl cannot stop acting as a program that connected to its
  session pipe after checking who that program is, hotl now stops at once
  with a message. Before this, the failure was ignored and hotl could keep
  running under the other program's identity.

- The first-use prompt for an MCP server started by a launcher (`npx`,
  `uvx`, `bunx`, `node`, `deno`, `python -m`) now says
  `This check covers <launcher> only, not the package it loads.` The hash it
  shows is of the launcher, not of the package fetched by name.

- `--plan` and `--sandbox container-sandbox` no longer write `HOTL_PLAN` and
  `HOTL_SANDBOX` into hotl's own environment after it has started. Writing
  the environment while other threads read it can crash the process. hotl
  now keeps the two flags as values, so shell commands and MCP servers no
  longer see those variables unless you set them yourself.

- An `[[allow]]` rule's `path_prefix` now matches whole folder names. Before
  this, `path_prefix = "src"` also auto-approved writes to `src-private/x`,
  and `~/work` covered `~/work-secrets/x`, because the prefix was compared as
  text. Now those ask.

- A shell command that changes `.git/config`, `.git/config.worktree` or a
  file in `.git/hooks` is now pointed out. Before this, on Linux and
  anywhere the sandbox does not deny those files, such a change went by
  without a word. Now the result ends with `[notice] this command changed
  <file>. hotl's own git calls ignore repo hooks and config-run programs;
  git commands you run yourself will use them.` and the call gets the same
  ⚑ notice a protected write gets. hotl compares the files' contents, not
  only their size and time, so a change that puts the old time back is seen
  too. The command is not stopped. Background jobs, and files that
  `.git/config` includes, are not checked.

- The `read` and `edit` tools can no longer reach hotl's own folders through
  a hard link. Before this, a second name for the session token made
  anywhere, inside the working folder or outside it, was read, because the
  check looked only at the name. Now `read`, and `edit` when it reads the file
  it is about to change (and for the preview in its ask), open the file
  first, check where
  the opened file really is, and when the file has more than one name,
  looks for another name inside hotl's own folders and refuses on a match,
  and also when a folder in there or the file's own details cannot be read.
  A name swapped between the check and the open is caught the same way.
  Shell commands could not make such a link on macOS or Linux; tests now
  keep it that way.

- On macOS a shell command can no longer reach `.git/hooks` or
  `.github/workflows` by renaming the folder around them. Before this,
  `mv .git .g && echo x > .g/hooks/pre-commit; mv .g .git` planted a hook,
  because the sandbox guarded the paths inside `.git` and `.github` but not
  the folders themselves. Now renaming or deleting `.git` or `.github` at
  the top of the working folder is refused; commits and `git worktree add`
  still work.

- `@[path]` in a prompt now follows the read rules. It is expanded only in
  text a person typed: a `-p` argument, the console, or `hotl attach`. A
  prompt piped in with `hotl -p -` keeps its `@[…]` tokens as plain text.
  A typed token that names hotl's own folders, a credential file, or a path
  a `[[deny]] read` rule covers is not read and reads
  `@[path] (not read: <reason>)` instead; a symlink is checked at both ends.
  When hotl cannot load your config or its rules at that moment, no token is
  read, since the deny rules cannot be checked. Before this, every `@[…]` token was read, wherever it came from and
  whatever it named.

- The network prompt now belongs to a session. Before this, the first
  session in a process kept the prompt for good: after `/reload`, or with a
  second ACP session in the same process, every host outside
  `[network].allow` was refused with no prompt, and a host allowed in one
  session stayed allowed in the next. Now each session asks for its own
  commands and forgets its answers when it ends. A sub-agent's blocked host
  is asked in the session that started it. The proxy URL handed to commands
  now reads `http://hotl-<session id>:<token>@127.0.0.1:<port>`.

- `web_fetch` now checks what a name points to. When it looks up a host
  name, on the first request or on a redirect, it drops every private,
  loopback or cloud-metadata address and connects only to a public one. If
  none is left it refuses and tells the model to fetch the address itself,
  which shows in the approval prompt. `[::]` and the `::a.b.c.d` spelling of
  a private address are no longer treated as public. Before this, a public
  name that pointed at `127.0.0.1` or `169.254.169.254` was fetched like any
  other site. When hotl runs behind an HTTP proxy the proxy looks up the
  name and this check does not apply.

- An MCP server no longer inherits hotl's provider keys. `ANTHROPIC_API_KEY`,
  `OPENAI_API_KEY` and the other names hotl already removes from `bash` and
  hooks are now removed from a server's environment too. An MCP server gets
  a provider key only if its `env` table names it. Before this, every
  server you started could read the key hotl was using. A `[[retrieval]]`
  MCP backend is started the same way, and now also gets its own `env` and
  `cwd` settings, which it used to ignore.

- `grep` and `glob` now leave out what a deny rule covers. `grep` drops every
  match in a file that a `[[deny]]` path rule for `grep` or `read` covers, and
  `glob` drops every file a `[[deny]]` path rule for `glob` covers without
  walking into a folder such a rule covers. When a deny rule covers any part
  of the search, the result ends with one fixed line,
  `(a deny rule covers part of this search; files it covers are never shown)`,
  whether or not anything there matched, and only the lines `grep` will show
  count toward its 50 KB output cap, so the reply does not tell whether a
  covered file holds the pattern: lines from covered files are dropped as
  ripgrep prints them, so no limit counts them. `glob`'s limit
  on how many entries it walks does not count covered files either. Before
  this, only the `path` you searched was checked, so `grep TOKEN` over the
  whole project printed the lines of a `.env` that `read` was not allowed to
  open.

- A bash `[[allow]]` rule's `args_must_not_contain` now reads the command as
  the shell will. `cargo test --con"fig" x` and `cargo test --conf\ig x` are
  `--config` to the shell, so they now ask like `--config` does, and so does
  a command with an unquoted wildcard in a word (`--confi?`), which the shell
  could turn into `--config` if such a file exists. Before this,
  quotes or a backslash inside an excluded argument got it past the check and
  the command ran without asking.

- Linux: under `egress = "off"` or `"allowlist"`, shell commands can no
  longer send UDP. A system call filter now lets a command open only plain
  TCP connections, unix sockets and netlink sockets (which `ip` and name
  lookups use to read the machine's own addresses), so DNS lookups it makes
  itself, DNS tunnels and HTTP/3 are blocked, and so is every other kind of
  socket, such as SMC, VSOCK or packet sockets; `io_uring` is blocked too. hotl checks the
  filter once at start; where it cannot work, the label reads
  `net:off(tcp-only)` and `hotl doctor` says why. The allowlist label now
  reads `net:allow(N,any-host-on-proxy-port)` on Linux, and start-up prints a
  warning: the kernel there can limit ports but not hosts, so a command that
  skips the proxy can reach any host on the proxy's port. Before this the
  labels said `net:off` and `net:allow(N)` while UDP went out freely.

- Linux: when you can open a Docker or podman socket, shell commands now ask
  first in every mode, `bypass` included, and a headless run refuses them.
  The Linux sandbox cannot block these sockets, and a command that reaches one
  can start a container that changes any file on the machine. hotl prints a
  warning at start naming the socket, every ask says `unix:daemon-reachable`,
  and `hotl doctor` shows a `container socket:` row. Leave the socket's group,
  or set `HOTL_UNIX_SOCKETS=open` to accept the risk and get the old
  behaviour back. The sockets checked now include rootless podman and Docker
  under `$XDG_RUNTIME_DIR`, a `unix://` path in `DOCKER_HOST` or
  `CONTAINER_HOST`, and the per-user sockets of Docker Desktop, Rancher
  Desktop, colima, lima and podman machine in your home folder. A socket named
  only in a docker context, a daemon reached over TCP or SSH, and a daemon
  started after hotl are not detected. Before this,
  the label said `sandboxed:landlock` with no mark and `bash` kept
  auto-approving.

- hotl's own git calls no longer run programs the repo's own config names.
  At start-up, for the plan-mode check, for `remote get-url` and for every
  step of a sub-agent's worktree, hotl turns off the repo's hooks, fsmonitor,
  pager, external diff and the filters defined in `.git/config`. A sub-agent's
  worktree is checked out without `post-checkout`. Before this, a hook or
  filter written into `.git/` (by a shell command, or shipped in an unpacked
  repo) ran with no sandbox the next time hotl called git. Filters in your own
  `~/.gitconfig`, such as Git LFS, still run. hotl's status and diff calls
  skip submodules, so a filter set in a submodule's own config does not run
  either, and a filter whose name holds `=` is turned off like any other on
  git 2.31 or newer (older git cannot be told about such a name). hotl reads
  the filter names as raw bytes from `.git/config`, from `config.worktree`
  when the repo turns that file on, and from the files they include, so a
  name that is not valid UTF-8, or an empty name, is turned off too. A new
  worktree is added empty and then filled by a git call inside it, so a
  filter included only for linked worktrees or only on the new branch is
  turned off as well. When hotl cannot read that
  list, it does not run the git command and says why; at start that is one
  notice line, and the session starts without the git summary. hotl's git calls no
  longer get your provider keys in their environment. A filter added to
  `.git/config` in the moment between hotl reading that list and git
  starting still runs once; `docs/SECURITY.md` says when that can happen.
  hotl's git calls never stop to ask for a password, so `hotl plugins add` and
  `hotl skills add` of a private HTTPS repo now fail unless a git credential
  helper answers for it; use an SSH URL or set up a helper.

- `spawn`'s `validate_cmd` is now checked like a `bash` call before the
  child starts. A `[[deny]] bash` rule, a pre-tool hook that blocks `bash`,
  and the protected-write check now apply to it, and when `bash` would ask it
  runs only if you approved that `spawn` yourself. One that writes a
  protected path is refused even then, in every mode. Before this it ran as a
  plain shell command with none of those checks, and under `bypass` on a host
  with no sandbox it ran with no prompt at all. A refused `spawn` tells the
  model to call it again without `validate_cmd` and run the check with `bash`.

- `[[deny]] bash` rules now catch plain respellings of a command. `c\url`,
  `eval curl …`, `exec`, `time`, `builtin` and `ionice` in front,
  `find … -exec curl`, `env git push`, `timeout 5 git push`, `git pus?` and
  a redirection written before the command name (`>/dev/null curl …`,
  `2>&1 curl …`, also when a quoted word in front holds `;`, `|` or `&`, as
  in `>";" curl …` or `X=";" curl …`, and when a quote sits in a comment or
  a here-document on an earlier line) are refused by the rule they spell.
  While a bash deny rule is set, a command with a quote or a here-document
  that is never closed is refused, since what would run cannot be checked. While any `bash` deny rule is set, a
  command whose name is a wildcard (`/usr/bin/cur? x`), or that holds a brace
  list (`{curl,x}`), is refused and the model is asked for the plain command
  name, or to write each name of a brace list out; wildcards in arguments
  (`ls *.rs`) still run. The check for writes to protected files reads
  redirects with the same quoting rules. `hotl doctor`, and start-up each
  time, now say what these rules are: they stop the plain spelling of a
  command, and a script file, an interpreter one-liner or a copied binary
  gets past them.

- A spend, tool-call or step cap variable that is set but empty
  (`HOTL_MAX_COST_USD=$BUDGET` with `BUDGET` unset) now stops hotl before it
  starts, like any other cap value it cannot read. Before this, an empty
  value counted as not set, so the session ran with no cap and no message.
  To keep the default, leave the variable out.
- `hotl bg` no longer says `started background session` for a session that
  then refuses to start. It now checks, before it starts anything, the same
  settings the background session would refuse: a `[[deny]]` or `[[hook]]`
  entry that cannot be read, a refused admin rules file, and a spend,
  tool-call or step cap that cannot be read. It prints the reason and exits
  with code 1. Before this, the reason was only in the log file.
- A `[[deny]]` entry that could never match now stops hotl before it starts:
  one with a misspelled key (`prefx = "curl "`) or with neither `prefix` nor
  `path_prefix`. The message names the entry and the key, and `hotl doctor`
  shows it as a `FAIL` row. The same goes for a `[[deny]]` entry in the admin
  rules file. Before this, such an entry loaded with one warning line and
  blocked nothing. A dead `[[allow]]` entry still only warns.
- The README, quickstart, configuration page, starter `config.toml`, `hotl doctor`
  and `hotl --help` no longer say protected paths always ask. Under `ask`,
  `dontask` and plan mode they do; under the default `bypass` nothing asks, and
  those paths run or are refused with a ⚑ notice. The `allow rules: none` row in
  `hotl doctor` now names your mode, and `hotl setup` is described as writing a
  starter config rather than "safe defaults".
- The config directory, `config.toml` and the prompt history file are now
  created readable only by you, and a `config.toml` that hotl rewrites
  (`hotl setup`, `hotl skills add`, `hotl plugins add`, the first-run palette
  pick) becomes private. A directory or file that already exists is left as
  it is. `hotl doctor` has a new row: `warn` when other users can read
  `config.toml`, `FAIL` when they can write it, with the fix. Before this,
  the file could hold tokens and rules under default permissions.
- `hotl setup --force` now keeps your old `config.toml` as
  `config.toml.bak-<date>-<time>` before writing the starter file, and says
  where the copy is. If the copy cannot be made, nothing is changed. Before
  this, `--force` overwrote the file with no way back.
- A `pre_tool` hook that fails now blocks the call instead of letting it
  through. A non-zero exit, no answer within 10 seconds, a command that
  cannot start, or more than 64 KB of output each refuse the call with a
  message naming the hook and the cause, and the hook is never dropped.
  Before this, a failing guard allowed the call and was dropped for the
  session after three failures. `on_failure = "allow"` on a `[[hook]]` entry
  keeps the old behaviour for that hook. A `pre_tool` hook now sees the whole
  call; before, any field longer than 2048 bytes was cut, so a guard could
  miss what came after. A `[[hook]]` entry that cannot be read, has a key
  hotl does not know, or names an unknown `event` now stops hotl before it
  starts, and `hotl doctor` shows it as a `FAIL` row; before, it was
  skipped without a word.
- The admin rules file can no longer be dropped by the user it binds. When
  `/etc/hotl/preapproved.toml` exists, `HOTL_PREAPPROVED` is ignored with a
  warning instead of replacing it, and a security-enforced build always
  ignores the variable. An admin file that is there but refused (wrong owner
  or mode, unreadable, or does not parse) now stops hotl before it starts,
  and `hotl doctor` shows it as a `FAIL` row. Before this, the file was
  skipped with one warning line and its deny rules were not applied.
- `[behavior] sandbox = false` in `config.toml` now switches off the shell
  sandbox as documented. Before this, the sandbox check ran before the
  setting was read, so the setting did nothing. Each `bash` ask is marked
  `UNSANDBOXED(by [behavior] sandbox = false)` and `hotl doctor` names the
  setting. `HOTL_SANDBOX`, when set, still wins, and a reload that changes
  the setting says to restart.
- Unknown or misspelled names in `config.toml` are reported instead of
  silently skipped. An unknown section (`[permission]` for `[permissions]`)
  or an unknown key in `[permissions]`, `[network]` or `[sandbox]` stops hotl
  before it starts and suggests the nearest name; an unknown key in any other
  section is a warning, also shown by `hotl doctor`. Before this,
  `[permission] mode = "ask"` ran in bypass without a word.
- A spend, tool-call or step cap that cannot be read now stops hotl before it
  starts. Before this, `HOTL_MAX_COST_USD=$5`, `HOTL_MAX_TOOL_CALLS=ten` or a
  negative or `nan` `max_cost_usd` silently meant no cap. `0` still means no
  cap. Other number variables (eviction, output tokens, concurrency, helper
  lifetime) still run, but now warn about a value they ignore. The warning
  for a spend cap on a model hotl has no price for is now one plain line, and
  it also shows on a `/model` switch and for each fallback model.
- A `config.toml` that cannot be read, has a syntax error, or has a value of
  the wrong type now stops hotl before it starts, with the file, the line and
  the reason, and exit code 2. Before this, hotl ran on its defaults, so a
  typo could silently drop a setting such as `mode = "ask"`. `hotl doctor`
  and `hotl setup` still run while the file is broken.
- One bad `[[allow]]` entry in `config.toml` no longer switches off every
  `[[deny]]` rule. The two sections now load separately: a bad `[[allow]]`
  section is ignored with a warning while every deny rule still applies, and
  a `[[deny]]` section that cannot be read stops hotl before it starts.
  `hotl doctor` shows a bad `[[deny]]` as a `FAIL` row.
- No subcommand acts on `--help`, an unknown flag or a bad value any more.
  Before this, `hotl gc --help` pruned sessions, `hotl bg --help` started a
  background session, `hotl setup --help` wrote a config, and a mistyped flag
  such as `hotl gc --dryrun` ran the real prune. Now `-h`/`--help` after any
  subcommand prints its usage and exits 0, and an unknown argument, a second
  prompt to `hotl bg`, or a flag with a missing or non-numeric value prints
  the usage and exits 2 before anything is done. Headless `--json-schema` and
  `--shell-trace` with no value are usage errors too. This covers every
  subcommand, including `hotl resume`, `hotl approve` and the verbs of
  `hotl mcp`, `plugins`, `skills` and `workflows`, which no longer ignore a
  word they have no use for.
- `hotl doctor` now reads `config.toml` instead of only checking that it
  exists. A file that does not load shows as `FAIL config: ... not loaded`
  with the reason, and doctor exits with code 1.
- Models on an OpenAI-compatible endpoint that send their thinking as text
  (DeepSeek, GLM, Kimi, Qwen and similar) no longer lose it between tool
  calls. hotl now shows that thinking as it streams, keeps it in the session
  log, and sends it back to the model for the rest of the current turn. Before
  this, such a model had to work its plan out again on every call, which made
  long tasks slow, expensive and prone to going in circles.
- After a session reaches the main screen, a palette picked in the first-run
  picker is saved before the picker closes on screen.
- Starting hotl in a subfolder of a repo now loads the repo root's
  `AGENTS.md` or `CLAUDE.md`, then the subfolder's own file if it has one,
  and the session is reported as inside a git repo. Before, only the
  starting folder was looked at. When a tool touches a file several folders
  down, every instruction file on the way is added, outermost first, not only
  the deepest one. A path that leaves the starting folder through `..` or a
  symbolic link no longer loads an instruction file from outside it, and a
  very large instruction file is no longer read whole before it is cut.
  An `AGENTS.md` or `CLAUDE.md` at the repo root or in the starting folder
  that is a link to a file outside the repo is no longer read. Before, a
  cloned repo could point it at a file such as `~/.aws/credentials` and hotl
  would send that file to the model without asking. Now hotl skips it and
  says once at start which file was skipped and where it points. A link to
  another file inside the repo still loads.
- An apostrophe in a `/goal` condition no longer hides the checks after it.
  `don't stop and tests_green("cargo test")` used to read as one piece of
  prose, so the test run was never checked by hotl itself. Outside a
  check's parentheses an apostrophe is now just a letter; a double-quoted
  phrase still keeps its words, `and` and `or` included, together when a
  closing double quote follows. The record of commands a goal reads
  also keeps only the newest run of each command instead of every run in
  the session.
- Choosing where to fold a long history no longer re-counts the kept part
  once for every place it could start. hotl now counts each kept item once,
  and picks the same place as before. A history of 20,000 short items that
  took over two minutes to plan now takes a moment.
- A minified read no longer adds spaces inside strings: `"a\nb"` was shown as
  `"a\n b"`, and an edit that copied it wrote the space into the file. Strings,
  characters, regular expressions and template strings are now shown exactly
  as they are in the file. Code inside a template string or an f-string is
  shown as it is too, not minified.
- A minified edit no longer writes the view's made-up spacing into the file.
  In Python, an edit that copied a line with its one-space view indent added
  that space on top of the file's own indent, which broke the file or moved
  the line into the block above it. Now spacing the view made up at the start
  or end of `old_string` is left out of `new_string` when both have it, and a
  Python edit whose `new_string` would change a line's indentation is refused
  with nothing written. The same applies in every language, so `let a=2`
  copied from the view no longer becomes `let  a=2`. Only made-up spaces and
  line breaks are left out: a `;` the view made up in JavaScript or
  TypeScript is written when `new_string` has it, so `;(f)()` copied from the
  view does not join onto the line above.
- A minified edit is now refused when the file would read differently from
  the view after it. In JavaScript or TypeScript, the view shows a `;` where
  the file has only a line break; replacing `bar()` after it with
  `(baz||bar)()` wrote `foo\n(baz||bar)()`, which runs as one call
  `foo(baz||bar)()`. In Python, an edit that dropped a line's view indent
  reported success while the line kept its place in the file. Both are now
  refused with nothing written. A `new_string` that ends in a `//` or `#`
  comment, such as `let a=1; // why`, still lands: the comparison ends the
  comment at its line break as the file does.
- A minified edit no longer deletes a comment the view did not show. With
  `keep_comments = false`, an edit whose match ran across a hidden comment
  replaced the comment along with the code, without a word. Now such an edit
  is refused with nothing written, and the message quotes the start of the
  comment. An edit beside a hidden comment still lands.
- A minified read of a file over 1 MB (1,048,576 bytes) now serves the plain
  paged view at once, with a note giving the file's size and the limit, and a
  minified edit of such a file is refused, asking for a plain edit. Before
  this, the whole file was read and parsed first, which could hold the session
  up for about a second on a 5 MB file. With `enable = false` or a file type
  that has no grammar, a big file gets that note, not the size note. The
  limit holds even when a file reports the wrong size, such as a pipe, or
  grows while it is read: no more than 1 MB is ever read for a view.
- JavaScript and TypeScript names that start with or hold a `$` (`$0`,
  `$el`) no longer make a minified read fall back to the plain view. The view
  keeps the space in `return $0`, which it used to drop.
- A minified edit no longer says "the file's formatting was preserved". It
  now says `new_string` was written as given, which is what happens: hotl
  does not tidy it, so new code lands in whatever style the model typed. A
  `[formatters]` command, if you set one, runs as after any edit. The `edit`
  description says the same.
- A minified read of a file with a zero byte in its first 8 KB is now refused
  as binary, the same way a plain read refuses it. Before, a source file with
  a zero byte inside a string was shown with the zero byte in the view.
- A minified edit whose `new_string` adds lines to a file with `\r\n` line
  endings now writes `\r\n` for them too, as a whitespace-tolerant plain edit
  does. Before, the added lines ended in a bare `\n`, mixing two kinds of line
  ending in one file.
- A connection to the provider now stays open through ten minutes of quiet
  instead of ninety seconds. Before this, the first request after a pause of
  over ninety seconds (reading a reply, thinking about the next prompt) paid
  for a fresh connection and TLS handshake.
- The connection hotl opens ahead of the first request is now the one that
  request uses. Before this, when the provider's answer to the warm-up came
  in two pieces, the warm-up connection was thrown away and the first
  request opened another.
- hotl now works behind a company proxy that re-signs HTTPS. Set
  `HOTL_CA_FILE` or `[network] ca_file` to a PEM file holding the proxy's
  root certificate, and hotl trusts it for model provider connections on top
  of its own list. Before this, no setting made hotl reach the provider
  there. A certificate failure now reads
  `could not reach <host>: the server's certificate is not trusted (<cause>) — if a company proxy re-signs HTTPS, set HOTL_CA_FILE to its root certificate`
  and is not retried.
- A single streamed event line can now be as long as a whole event, 4 MiB.
  Before this, a line over 1 MiB, such as a large tool input sent in one
  piece, ended the reply with `SSE line exceeded 1048576 bytes without a newline`
  even though the event limit allowed it.
- With the OpenAI Responses provider, a reasoning summary in several parts
  now shows a blank line between the parts. Before this, the end of one
  part ran straight into the start of the next.
- `[provider] api_key_helper` now runs once when several requests need the
  key at the same moment, such as a sub-agent starting with the main
  session. Before this, each of them ran the helper, which could mean
  several password prompts or several sign-ins at once.
- `hotl watch` scrolls its list to keep the selected agent on screen. With
  more agents than the pane has rows, moving down used to leave the
  highlight below the bottom edge. The footer now names the keys that move
  the selection: `↑↓` normally and `j/k` with `vim_mode` on. When the
  selected agent goes away, the selection stays on the same row, or the
  last one if the list got shorter, instead of jumping to the top.
- The console writes every elapsed time one way. `/jobs`, `/agents` and the
  notice when a job ends used to say `4m12s` while the turn summary said
  `4m 12s`; all of them now say `4m 12s`, and `1h 02m` past an hour.
- Chinese, Japanese and emoji count as two columns where `hotl watch` cuts
  an agent's status line and where the console shortens its key hints, the
  status strip, the sub-agent list and a running tool's newest output line.
  Text with them used to run past the edge or be cut short.

### Changed

- The console now asks hotl for its own event frames only, with
  `"hotl.dev/frames": "only"` in `initialize`, and no longer receives the
  standard ACP copy of each event it threw away. A turn that writes a
  204,000-byte file sent the console about 422,000 bytes and now sends about
  5,300; a sub-agent streaming 2,000 pieces of text sent about 317,000 bytes
  and now sends about 41,000. Other ACP clients get what they got before,
  except as below.
- For ACP clients, a sub-agent's text on its spawn call is refreshed at most
  once every 100 ms instead of on every piece. Text held back is sent with
  the sub-agent's next tool call, or with the spawn call's final update, so
  a sentence written just before a long tool is not held until that tool
  ends. Before, each piece re-sent up to 8 KiB.
- A paste longer than 2,048 bytes becomes a `[Pasted text #1 +N lines]`
  token even when it has only one or two lines, the same as a paste of
  three or more lines. Before, it went into the input box as text.
- `hotl --help` fits in 80 columns, with one line per command. It now lists
  `--no-worktree`, `--print` and `--plan`, the `-p` exit codes (including
  141 and 143) and a few examples, names `HOTL_PROVIDER_BASE_URL` instead of
  `HOTL_OPENAI_BASE_URL`, and says `hotl setup` writes a config in `bypass`
  mode. A command's own flags are in `hotl <command> --help`.
- `hotl fleet` prints `hotl fleet is not built yet.` (still exit 2).
- `hotl attach` prints its status lines (`attached to …`, `[running !…]`,
  `(detached …)`, `(session closed)`) on stderr instead of stdout, so stdout
  holds only the model's answer and `!` command output. The line break that
  ends an ask or the `❯` prompt goes to stderr too, so `hotl attach <id> >
  answer.txt` gets no stray blank lines. A script that reads attach's stdout
  for `attached to` should read stderr.
- For programs that use hotl's library crates: `Hooks::post_tool` takes a
  fourth argument, `truncated`, true when the result the hook is shown was
  cut short. `hotl_context::project_instructions` returns the loaded files
  and a list of skipped-file notices, and `nested_instructions` returns a
  list. `PreparedEntry::into_parts` returns its item as an
  `Option<Arc<Item>>`, and `Snapshot` has a new public field,
  `durable_image_bytes`.
- Each tool call does less copying. A large tool result or a long prompt is
  copied three or four fewer times on its way into the session (a 1 MiB
  result went from 13 large copies to 10), the tool lists are built once per
  session instead of once per turn, a folder's instruction file already in
  the conversation is not read again on every later call under that folder,
  and the image size check no longer walks the whole conversation on every
  step. Nothing the model sees changes.
- Listing sessions (`-r`, `/resume`, an editor's session list, shell
  completion) no longer reads every log from the start each time. hotl keeps
  what it has read in `sessions/catalog.json`, readable only by you, and reads
  only what a log gained since. The first listing after an upgrade reads every
  log once. Deleting the file is safe.
- The check at start-up and in `hotl doctor` for secrets saved in older
  session logs no longer reads every log each time. hotl keeps what it has
  checked in `sessions/audit.json`, readable only by you, and reads only what
  a log gained since, unless your secrets changed. The file holds no secret,
  only a salted fingerprint of them. Saved tool output in `<id>.blobs/` is now
  checked too, once, and reported under its session's log.
- The `hotl` binary no longer contains the session log's test switches (fault
  injection, skipped syncs, held acks). They are in `hotl-store` only behind
  its `test-seams` feature, which nothing but tests turns on.
- The ids of the requests hotl sends to an ACP client (permission asks,
  questions and network asks) now count up from 1 for the whole connection
  instead of starting at large numbers such as 1000001. Answer each request
  with the id it came with; do not rely on its value.
- With `[behavior] max_cost_usd` set, hotl no longer starts when it has no
  price for the session model or a fallback model. Before this it warned and
  ran with a cap that could not stop anything. Now it stops with
  ``hotl: [behavior] max_cost_usd is set, but hotl has no price for `<model>`, so the cap could not stop anything. Add a [[provider.prices]] entry for it, or remove max_cost_usd ([behavior] max_tool_calls still caps a session).``
  A new `[[provider.prices]]` table gives a model its price (`model`,
  `input`, `output`, and optional `cache_read` and `cache_write`, in US
  dollars per million tokens); it wins over the built-in catalog, matches
  with or without a leading `anthropic/`, `openai/`, `oai/` or
  `openai-responses/`, and a
  missing cache price is charged at the input price. A `/model` switch or a
  sub-agent on a model with no price says so once per model, as
  ``hotl has no price for `<model>`; what it spends is not counted towards max_cost_usd``,
  and the JSON stream carries it as a new `unpriced_model` frame. The
  `usage.cost_usd` on `turn_done` (JSON stream and ACP) uses the same prices;
  `hotl stats` still uses the catalog only.
- Each release archive now carries a GitHub build record. Check a
  downloaded archive with `gh attestation verify <file> -R nrakochy/hotl`.
  The PowerShell installer still does not check the archive it downloads;
  the install docs say how to check it with `sha256.sum` or the build record.
  The release workflow no longer runs on pull requests, and only the job
  that creates the GitHub Release can write to the repository.
- A release now publishes to crates.io last. The crates.io upload waits until
  every build has passed and the GitHub Release exists, so a failed build no
  longer leaves a version on crates.io with no binaries. If the upload fails,
  re-run it alone from the release run, or start "Publish to crates.io" by
  hand from the tag; it carries on from the crates already uploaded. The
  upload runs in the `crates-io` environment; it waits for the owner's
  approval and takes only `v*` tags once the owner turns those rules on in
  the repository settings.
- For anyone using the library crates: `hotl_retrieval::testing` is no
  longer public, and `hotl_store::Masker::from_vars` builds a masker from a
  list of name and value pairs instead of the process environment.

- Secret-looking variables no longer reach shell commands. A variable whose
  name contains `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`
  or `AUTH`, with a value of 8 or more characters (counted the same way
  when the value is not valid UTF-8), is now removed from every
  command, hook, check and MCP server hotl starts, so `GITHUB_TOKEN` and
  `AWS_SECRET_ACCESS_KEY` are no longer one `env` away. This breaks `gh`,
  `cargo publish` and `npm publish` until you list the name under
  `[sandbox] pass_env = ["GITHUB_TOKEN"]`. Start-up names what was hidden,
  never the values, and `hotl doctor` lists it. Provider keys are removed
  even when listed. `SSH_AUTH_SOCK` and `XAUTHORITY` are kept.
  `HOTL_SCRUB_ENV_STRICT=0` goes back to the old behaviour for one run.

- Shell commands can no longer read more credential files: `~/.config/gh`,
  `~/.config/op`, `~/.gnupg/private-keys-v1.d`, `~/.git-credentials`,
  `~/.kube/config`, `~/.docker/config.json`, `~/.cargo/credentials.toml`,
  `~/.cargo/credentials` and `~/.terraform.d/credentials.tfrc.json`.
  `kubectl`, `docker push` and `cargo publish` need the "allow with secret
  reads" answer at the ask, or the path under `[sandbox] readable`. Signing
  commits through `gpg-agent` keeps working. Writes to these files now ask
  with the credentials warning.

- Post-edit checks (`[diagnostics]`) and formatters (`[formatters]`) no
  longer run on a host with no kernel sandbox: native Windows, Linux without
  Landlock, or `HOTL_SANDBOX=off`. They run after every edit without asking,
  and a check like `cargo check` runs code the agent just wrote, so without a
  sandbox nothing held it back. hotl says so once at start, and the first
  skipped command in a session adds one line to the edit's result. They are
  off too where `bash` asks first because the sandbox cannot hold a command
  back: on Linux with a Docker or podman socket open to you, or with a
  `[network]` limit the kernel cannot enforce. Add `run_unsandboxed = true`
  under `[diagnostics]` or `[formatters]` to run them anyway. A
  `run_unsandboxed` that is not `true` or `false` is ignored with a start-up
  warning.

- Settings that used to warn, or pass without a word, now stop hotl before it
  starts, with a message that names the file, line or variable and the
  reason. Check these before you upgrade:
  - a `config.toml` that cannot be read, has a syntax error or has a value of
    the wrong type (exit code 2);
  - an unknown section, or an unknown key inside `[permissions]`, `[network]`
    or `[sandbox]`;
  - a `[[deny]]` or `[[hook]]` entry that cannot be read, including one with
    a key hotl does not know, and a `[[deny]]` entry with neither `prefix` nor
    `path_prefix`;
  - an admin rules file (`/etc/hotl/preapproved.toml`) that is there but
    refused;
  - `HOTL_MAX_COST_USD`, `HOTL_MAX_TOOL_CALLS`, `HOTL_MAX_TURNS` or
    `[behavior] max_cost_usd` with a value hotl cannot read, or a cap
    variable that is set but empty.

  `hotl doctor` and `hotl setup` still run. Other changes you may notice: a
  `pre_tool` hook that fails now blocks the call unless its entry says
  `on_failure = "allow"`. A config that already has `[behavior] sandbox =
  false`, which used to do nothing, now runs without the shell sandbox, so
  the console asks before every shell command and `hotl -p` refuses them.
  `hotl workflows show --mermaid <name>` must now be written
  `hotl workflows show <name> --mermaid`. When `config.toml` is a link to a
  file that does not exist, hotl refuses to write it instead of replacing
  the link with a new file.
- Minified reads and edits are now off by default. Turn them on with
  `[minify] enable = true`; until then `read` and `edit` do not offer the
  `minified` argument at all. A minified read is now one header line and the
  view, with no "tokens saved" line: that figure was a byte count divided by
  three and overstated the saving two to three times. The read description no
  longer claims a percentage. The configuration page now gives savings
  measured with three named tokenizers (none of them one a current Claude
  model uses).
- The reminder about repeated edits to one file now counts failed edits only,
  and fires at three. It no longer fires on a run of successful edits, which
  is ordinary work in a long headless turn.
- When `edit` cannot find `old_string`, the error now shows the numbered lines
  of the file around the closest matching line, so the model can copy the
  real text without another read.
- The numbered lines `edit` shows back, after an edit and when `old_string`
  is not found, now use the same form as `read`: the number, a tab, then the
  text. Before, a space came after the number, so the model saw two
  spellings. `read`'s description now says that each line starts with its
  number and a tab, and that the prefix is not part of `old_string`.
- New experimental `HOTL_READ_LINE_NUMBERS` sets the line-number column on
  `read` and `edit`: `padded` (the default, unchanged), `compact` (no
  padding) or `off` (no number; a cut-off read still names the lines shown
  and where to continue). Any other value stops hotl before it starts. It
  exists to measure what the column costs in tokens.
- When an OpenAI endpoint refuses an optional field and hotl sends the request
  again without it (`max_completion_tokens`, the prompt-cache fields, or
  returned reasoning text), the retry notice now shows the HTTP status and
  request id of the refused request, as the Anthropic dialect already did.
- With `auth = "subscription"`, a 401 or 403 from the endpoint is now shown
  as it is. Before this, hotl ran `api_key_helper` once and sent the request
  again, though in this mode the key it makes is never sent.

### Crate API

For programs that use hotl's crates as a library. Nothing here changes what
hotl does.

- `hotl_store::replay` and `replay_chain` return `Result<_, ReplayError>`
  instead of `Result<_, String>`, and `SessionLog::append`, `append_all`,
  `append_acked`, `append_tiered`, `append_prepared`, `forward_prepared` and
  `forward_group` return `Result<_, AppendError>` instead of
  `std::io::Result<_>`. Both errors print the same text as before, and
  `From<ReplayError> for String` and `From<AppendError> for std::io::Error`
  keep `?` working in code that still returns the old types.
- `hotl_platform::git::local_command` and `hotl_platform::git::status` now
  return `std::io::Result<Command>`: an error when the repo's filter list
  could not be read, in which case no git command should run.
- New `hotl_platform::PROVIDER_CREDENTIAL_VARS`, the names of the provider
  keys hotl keeps from every program it starts, git included.
- New crate `hotl-provider-http` holds the HTTP code the three provider
  crates had each copied: the client builder (`http_client`,
  `ClientOptions`, which has a `roots` field for extra root certificates),
  the sorting of a failed send into retry or fail, the connection warm-up,
  and the one attempt loop. A provider describes its wire with the `Dialect`
  trait and hands it to `HttpTransport::stream`, which fetches the key,
  waits for the response, retries, refreshes the key once, re-sends a
  request a server rejected for an optional field, and reads the reply.
  `AttemptObserver` hears about each attempt and each wait; it is given the
  host name and port only, never the path, query, key or body. `HttpTransport::arm`
  does nothing when no async runtime is running, where before the warm-up
  stopped the program. Also new: `network_cause`, `host_of`, `read_ca_file`
  and `trust_ca_file`.
- The `Warmable` trait is gone from `hotl-provider`; call `Provider::arm`
  instead, which every provider already had.
- `hotl_provider::ProviderError::Auth` is now a struct variant,
  `Auth { status, message, request_id }`: `status` is the HTTP status for a
  refused key and `None` when no key could be found or sent.
- New variant `hotl_provider::ProviderError::Truncated` for a reply cut off
  before its last event; `retry::classify` retries it and
  `retry::is_availability` counts it.
- `hotl_provider::retry::Decision::Retry` now carries `floor`, the provider's
  `Retry-After`, beside `delay`, the ladder's own wait. `classify` no longer
  panics when given attempt 0.
- New: `hotl_provider::retry::sleep_for(delay, floor)`,
  `retry::HEADER_TIMEOUT_RESENDS` and `retry::gave_up(err, tries)`.
- New: `hotl_provider::catalog::PriceBook` and `catalog::Prices`. A price
  book looks a model up in the user's own prices first and the built-in
  table second. `hotl_engine::EngineConfig` has a new `prices` field,
  `SessionHandle::prices()` returns it, and `EngineEvent::UnpricedModel` is
  new.
- `hotl_provider::ScriptedProvider`, the fake provider that plays back
  scripted replies in tests, is no longer in the default `hotl-provider`
  library. Turn on the new `testing` feature
  (`hotl-provider = { …, features = ["testing"] }`, usually as a
  dev-dependency) to use it; `hotl-testkit` turns it on for you.
- `hotl_provider_openai_responses::body_for`, which returned a
  `serde_json::Value`, is replaced by `wire_body(req, explicit)`, which
  returns the request as a `String`, the same name and shape the Anthropic
  crate uses; parse it if you need a tree. Both OpenAI dialects now write
  the request straight to bytes; the bytes sent are the same as before.
- New module `hotl_provider::openai_wire` holds the pieces both OpenAI
  dialects share: the `[tool_error] ` prefix, the image data URL, the cache
  marker and the check for whether to send cache markers.
- New: `hotl_provider::bounded_index(raw, what)`, the one check every
  dialect uses to keep a block number the provider sends under
  `MAX_BLOCK_INDEX`.
- `hotl_provider::SSE_MAX_BUFFER` now equals `SSE_MAX_EVENT` (4 MiB), and
  `drive_sse` shows a byte-stream error as it is, without a
  `stream interrupted:` opening.
- `hotl_engine::SessionHandle::drain_notifications` is gone; call
  `SessionHandle::finish`, which already waits for the same notification
  tasks.
- `hotl_store::SessionLog::write_blob` and `SessionLog::is_sealed` now exist
  only in the crate's own tests. Use `write_blob_acked`, which waits for the
  write without blocking a thread, and `seal_reason`, which is `Some` when
  the log is sealed.
- `hotl_provider::catalog::is_cacheable_prefix` now exists only in the
  crate's own tests. Use `min_cacheable_prefix(model)`: a prefix is cached
  when it is at least that many tokens, or when it returns `None`.
- `hotl_mcp::client::Client::call_tool` now exists only in the crate's own
  tests. Use `call_tool_cancellable`, which takes a `CancellationToken`.
- `hotl_context::tokens::estimate_item` is no longer public. Use
  `estimate_item_with(item, &TokenProfile::CONSERVATIVE)`, which gives the
  same number.
- New in `hotl-platform`: `atomic_write(path, bytes, AtomicOptions)` writes
  a file owner-only through a temporary file beside it, flushes it, renames
  it into place and flushes the folder; `AtomicOptions` has no choices yet.
  `atomic::temp_owner` reads the process number out of one of its temporary
  file names, and `atomic::remove_stale_temps` removes the ones a dead
  process left, which `atomic_write` does before each write. Also new:
  `now_ms`, `paths::expand_home` and, on Unix,
  `process::has_exited(&child)`.
- New in `hotl-types`: the `text` module with `clip_bytes`, `tail_bytes`, `ellipsize`,
  `human_bytes` and `elapsed`, and in `sanitize`: `defang`, `defang_tags`
  and `Envelope`, the one wrapper for text hotl did not write.
  `hotl_context::defang` is now the same function, so it still works.
- New in `hotl-mcp`: `trust::approved_and_unchanged` and
  `trust::RetryWords`, the one check that an MCP server's command is still
  the one you approved before hotl starts it.
- Small plain types now live in `hotl-types`, so a crate can use them without
  pulling in the tools or a provider: `ShellEnd` and `USER_SHELL_TIMEOUT`
  (and, on Unix, `signal_name`), the `permission` module with
  `PermissionMode`, `is_legacy_plan_word` and `secret_read_grant_applies`,
  the `effort` module with `Effort`, `EFFORT_LEVELS` and the rest of the
  effort ladder, `ToolDef`, and the `tokens` module with `TokenProfile`,
  `estimate_text` and `estimate_text_with`. The old paths in `hotl-tools`,
  `hotl-provider`, `hotl-context` and `hotl-workflow` still name the same
  items for one release.
- `Phase` and `PhaseDeltaSummary`, the loop ledger's stage names and
  timings, now live in `hotl_types::ledger`, so the `--json` stream frames
  can name them without the engine. `hotl_engine::Phase` and
  `hotl_engine::PhaseDeltaSummary` still name the same items for one
  release.
- New crate `hotl-wire` holds the shapes hotl sends and reads, as plain
  data types: `hotl_wire::acp` (the ACP v1 messages), `hotl_wire::ext`
  (hotl's `_hotl/` replies and updates and the `hotl.dev/` keys),
  `hotl_wire::stream` (the `-p --json` frames) and `hotl_wire::diff` (the
  rows of an ask's diff). Before, they were inside the `hotl` program, so
  no other crate could name them.
- hotl's ACP client, which runs an outside agent as a sub-agent, now sends
  and reads most ACP messages through the same `hotl_wire::acp` types as
  hotl's ACP server, instead of a second copy of each. The ACP protocol
  version is a `u16` on both sides: an agent that names a larger number is
  refused with that number in the message, as before. What hotl sends an
  agent is byte for byte the same.
- The `hotl_wire` stream, replay and report frames can be read as well as
  written. A field an older server leaves out reads as its default, or as
  `None` where leaving it out means something (tool counts, the retry limit
  and delay, usage, the context window, the permissions mode and plan), so
  those fields are `Option` in the types; what the server writes and the
  published schemas are unchanged. Each frame has `kind()`, and the job
  and sub-agent state words have `JobState` and `ChildState`.
- `hotl-tui` reads every update through these types, as
  `hotl_tui::frame::Update`, and `Msg::Update` and `ServerMsg::Update` hold
  one instead of JSON. `hotl_tui::app::JobRow` and `ChildRow` are now the
  `hotl_wire::ext` rows, `DiffLine` is `hotl_wire::diff::DiffLine`, and
  `DiffOp` is another name for `hotl_wire::diff::Op`, kept for one release
  (its `from_wire` is now `parse`); use `hotl_wire::diff::Op`.
- `hotl-tui` no longer depends on `hotl-tools` and has no `minify` feature;
  drop `hotl-tui/minify` from any feature list that names it.
  `hotl-tools` and `hotl-workflow` no longer depend on `hotl-provider`.
- The Windows download is now `hotl-x86_64-pc-windows-msvc.tar.gz`, not
  `hotl-x86_64-pc-windows-msvc.zip`, the same kind of file as the macOS and
  Linux downloads. The PowerShell install line works as before. If you
  download the Windows file by name, change the name; the ACP registry entry
  already points at the `.tar.gz` file, which until now did not exist.

## [0.36.0] - 2026-12-02

### Added

- `HOTL_SANDBOX=container-sandbox`, or `--sandbox container-sandbox`, tells
  hotl that a disposable container is the sandbox. In bypass mode, shell
  commands then run with no kernel sandbox, so headless hotl works on hosts
  where the sandbox cannot start (older Linux kernels, some container
  runtimes, CI). It cannot be set from `config.toml`. It is ignored outside
  bypass mode, and refused in a security-enforced build, when an
  administrator's rules file is present, or together with a network
  restriction. In this state the `write` and `edit` tools may also change
  files outside the working folder, with a notice. Do not use it on your own
  machine.

### Changed

- A headless run on a host with no kernel sandbox now says at start that
  shell commands will be refused, and the model is told to stop retrying
  them instead of looping.

## [0.35.0] - 2026-11-23

### Added

- The first time you open the console with no `[settings.theme]` in your
  config, a picker offers the six color palettes and shows each one on the
  real screen as you move. It asks once per machine. Your choice is saved as
  `settings.theme.preset`; comments and other keys in `config.toml` are kept.
- `/theme` opens the same picker any time. `/theme <name>` switches to a
  palette directly. If the save fails, the palette still applies for the
  session and a notice says why.

### Changed

- `hotl setup` now fills in the defaults around a `config.toml` that holds
  only `[settings]`, and keeps your palette.
- A prompt you send while a `!` command is still running now waits for that
  command to finish, so the model sees the output first. The same goes for
  approving a plan and for `/goal`.
- `!` cards show the last 20 lines of output, with a count of the earlier
  ones. Colour codes and progress-bar redraws are stripped from what you see
  and from what the model gets.
- A `!` card says how the command ended: `[exit N]`, `[killed by SIGTERM]`,
  `[could not start]`, `[timed out after 120s]` or `[cancelled]`.
- `/plan <task>` lines are kept in your prompt history, `/plan` also accepts
  `yes`/`no`/`enable`/`disable`, and the task is sent with its spacing intact.
- In `hotl attach`, the session's output keeps printing while a `!` command
  runs; its result prints when it finishes. A `!` line no longer answers a
  waiting approval prompt.
- In `hotl attach`, a line you type while a `!` command runs waits for it and
  is sent right after its output, so the model sees the output first. Typing
  a second line replaces the first, and attach says so.
- In `hotl attach`, pressing Ctrl-D while a `!` command runs now waits for the
  command, prints its result and shares it with the model before detaching.
- `_hotl/session/shell_note` takes an optional `end` (how the command ended:
  `exited`, `signaled`, `timed_out`, `cancelled` or `failed`) and replies
  `{"ok": true}`. Extension clients see both.

### Fixed

- Ctrl-C in `hotl attach` now stops a running `!` command (and everything it
  started) before detaching, instead of leaving it running in the
  background. A message waiting on that command is reported as not sent.

- Loading a saved session with `session/load` from a client that speaks
  hotl's extensions now replays earlier `!` results as shell cards instead of
  dropping them. (The TUI resumes sessions without replaying history, as
  before.)
- If hotl can't hand a `!` result to the model, the TUI now says so.
- Switching sessions with `/resume` while a message waits on a `!` command no
  longer drops it: it goes back into the editor (or, if you had started typing
  something else, a notice shows the message that was not sent).
- A `!` command whose output passes the size limit always says it was cut,
  even when stripping colour codes leaves the rest short.
- A message you type mid-turn can no longer be swallowed into a background
  agent's notice.

## [0.34.0] - 2026-11-23

### Added

- `/plan <task>` turns plan mode on and sends `<task>` as your prompt in one
  step (queued if a turn is running). Bare `/plan` still toggles, and
  `/plan on|off` now accepts any case.
- `!<command>` in the TUI and in `hotl attach` runs the command right where
  you are (your folder, as you, outside the sandbox; 120 s limit, Esc
  cancels in the TUI), shows its output, and hands that output to the model
  as context for your next message. It never starts a model turn on its own.
- `[provider] headers_secs` (default 600): how long a sent request may wait
  for the provider to start replying before it is re-sent.

### Fixed

- Long silences with providers that think before replying (Gemini, reasoning
  gateways): a request is no longer abandoned and restarted after 120 s
  without headers, and the engine no longer runs its own retry round on top
  of the provider's when the provider never answered.
- A message typed while the model was finishing its reply is now answered
  instead of sitting in the log, and its chip no longer reads `queued`
  forever.
- A Bash command that leaves a background process running (`cmd &`, git
  credential helpers) returns as soon as its shell exits instead of waiting
  until the timeout.
- The status line says `waiting on the model Ns` before a reply starts,
  instead of promising a `retry at 90s` that did not apply.

## [0.33.0] - 2026-11-21

### Changed (breaking)

- `hotl acp` now speaks standard [ACP](https://agentclientprotocol.com) v1,
  so ACP editors such as Zed can run hotl: add
  `{"type": "custom", "command": "hotl", "args": ["acp"]}` under
  `agent_servers` in Zed's settings. The old hotl dialect (`protocolVersion:
  "0.1"`) is gone with no fallback, and scripts written for it must move.
  `initialize` now answers `protocolVersion: 1`. Updates use the standard
  `sessionUpdate` kinds and no longer carry `schemaVersion`. Errors use real
  JSON-RPC codes: `-32601` unknown method, `-32602` bad params, `-32000` no
  API key, `-32002` unknown session, `-32603` internal.

  | Old (0.1 dialect) | Now (ACP v1) |
  |---|---|
  | `session/new {name, worktree}` | `session/new {cwd, mcpServers}`; `name`, `worktree` in `_meta["hotl.dev/open"]` |
  | `session/load {sessionId, name, noWorktree}` | `session/load` (replays the history first) or `session/resume` (no replay); `name`, `noWorktree` in `_meta["hotl.dev/open"]` |
  | `session/load {fork: true, keepItems, keepTurns, worktree}` | `_hotl/session/fork` |
  | `session/prompt {text, images}` | `session/prompt {prompt: [content blocks]}`, answered with `{stopReason}` |
  | `session/cancel` (a request) | `session/cancel` (a notification, no reply) |
  | `session/set_mode {mode}` | `session/set_mode {modeId}` |
  | `session/set_model`, `session/set_effort`, `session/set_plan` | `session/set_config_option` with `configId` `model`, `effort` or `plan` |
  | `session/rename`, `set_color`, `set_goal`, `steer`, `fold`, `aside`, `jobs/stop`, `children/stop`, `remember` with a `note` | `_hotl/session/<same name>`, same params and results |
  | `session/context`, `workflows`, `jobs`, `children`, `remember` without a `note` | `_hotl/session/<same name>`, same params. The reply is now the report itself. Before, the reply was `{"ok": true}` and the report came after it as a `session/update`. A script that waited for that update must read the reply instead. |
  | `session/reload_config` | `_hotl/session/reload_config`, same params. On success the reply now also carries `type`, `skills` and `workflows`, and no separate `config_reloaded` update follows. On failure there is no `config_reload_failed` update; the error's `data` holds it instead. With a session open and no API key found, it now fails with `-32000` instead of re-opening the session. |
  | `session/request_permission {summary, protectedWhy}` | `session/request_permission {toolCall, options}` |
  | `session/request_egress {host}` | `session/request_permission` with `toolCall.kind: "fetch"` |
  | `session/request_question` | `elicitation/create` (a form) when the client supports forms, else `_hotl/session/request_question` |

  Removed outright: `session/request_egress`, the old `session/request_permission`
  shape and its free-form replies, and `schemaVersion` on ACP updates (the
  `-p --json` stream keeps its `schema_version`).
- hotl-only features are extensions now: `_hotl/` methods and `hotl.dev/`
  `_meta` keys. hotl sends them only to a client that opts in with
  `clientCapabilities._meta["hotl.dev/extensions"]: 1`. The console and
  `hotl attach` opt in. A turn's outcome, usage and cost ride
  `_meta["hotl.dev/turn"]` on the prompt result, or inside `error.data` when
  the turn ends in an error.
- `hotl serve` and `hotl attach` speak ACP v1 on the session socket instead
  of their own framing. Put the socket token in
  `initialize`'s `params._meta["hotl.dev/socketToken"]`, then `session/resume`.
  The new `_hotl/session/stop` ends the session (and, on `hotl serve`, the
  background process).
- `session/cancel` drops only the prompts the client queued. Work hotl queued
  itself, such as a retry for structured output, still runs.
- `hotl schema acp` prints only hotl's extensions, published as
  `acp-hotl-extensions.schema.json`; standard messages follow the ACP v1
  schema. The old `acp-v1.schema.json` stays published, frozen, and describes
  only the removed 0.1 dialect.

### Added

- `authenticate` (method `hotl-key`; a client that can run terminal sign-in
  also gets `hotl-setup`), `session/list`, `session/resume`, `session/close`.
  A keyless `hotl acp` still answers `initialize`, so an editor can show the
  sign-in.
- One `hotl acp` process hosts one session at a time. Opening another
  session on the same connection (`session/new`, `session/load` or
  `session/resume`) ends the first one: its running turn stops and its open
  prompts are answered `cancelled`. An editor that runs a second thread on the
  same process (Zed may) ends the first thread this way.
- `conformance/acp/`: the official ACP Rust SDK drives the built `hotl acp`
  and fails if any message hotl writes does not decode through its types.
  Run it with `cargo build -p hotl -p hotl-testkit --bins --examples` then
  `cargo test --manifest-path conformance/acp/Cargo.toml`. CI runs it.
- Another program can now start, find, drive and restart hotl sessions. The
  new page [Driving hotl from another program](site/src/content/docs/embedding.md)
  walks through it. hotl stays one process per session on one machine; the
  program that drives it owns the list of processes.
  - **Find running sessions.** Each background session keeps a small status
    file beside its socket, and `hotl attach --json` prints one JSON line per
    live session: run id, session id, pid, folder, name, version, start time
    and `state` (`idle`, `running`, or `waiting` when it needs a person's
    answer). `hotl gc` now also removes a dead session's status file and
    access key.
  - **Restart on stored history.** `hotl serve --resume <session-id>` and
    `hotl bg --resume <session-id> [prompt]` reopen a stored session and
    carry on an unfinished turn. A session that is already running elsewhere
    is refused with the run id that holds it. `--resume` with no id, or with
    `--worktree`, exits 2.
  - **Ask for a JSON answer.** Put a JSON Schema in
    `_meta["hotl.dev/outputSchema"]` on `session/prompt`; the reply carries
    the checked value in `_meta["hotl.dev/output"]`. An answer that does not
    fit is retried up to twice, and after that the request fails with the new
    error code `-32003`. A schema that is not valid is refused with `-32602`
    before any model call. Any client may use this.
  - **Throwaway sessions.** `session/new` with
    `_meta["hotl.dev/open"].ephemeral: true` opens a session whose log is
    never stored. It cannot be listed, loaded, resumed or forked, and cannot
    own a worktree. Memory notes and plan files are still written.
  - For clients that opted in to hotl's extensions: each `session/list` row
    carries `_meta["hotl.dev/session"]` with `parentId` (the listed session it
    was forked from) and `runId` (the live background run holding it), and
    each retry notice carries `_meta["hotl.dev/retry"]` (`attempt`, `max`,
    `status`, `delayMs`, `scope`) so a program can pace its own launches.

### Fixed

- `hotl serve --id` with a run id that is already live is refused before the
  session is opened. Before, it wrote a session log and started its tools
  first.

## [0.32.0] - 2026-11-17

### Added

- `/resume` in the TUI: switch to another saved session without leaving the
  console. Bare lists the 20 newest (`--search <text>` filters them);
  `/resume <number|id-prefix|name>` picks one, as `hotl -r` does.
- `/color` in the TUI: give a session one of eight accent colors (`red`,
  `blue`, `green`, `yellow`, `purple`, `orange`, `pink`, `cyan`) so sessions
  running side by side are easy to tell apart. The color draws the input
  box's border, rides the terminal title as ` ● <color>`, and shows as a
  colored dot on the session's row in `hotl watch`. It is saved with the
  session: a resume or a fork keeps it, however long the resume chain.
  Bare `/color` lists the names and leaves `/color ` in the input for you to
  finish; `default` resets; any other word picks one at random. ACP clients
  get `session/set_color` (a name or `null`; an unknown name is an error)
  and a `color` key on the open reply.

### Changed

- `hotl watch` labels a hotl pane with its session name (or, for an unnamed
  session, its generated title) beside the project folder:
  `fix-auth · proj ⎇ feat`. Rows used to show only the folder, so several
  sessions in one repository looked identical. A session with neither a
  name nor a title still shows just the folder. Watch reads the name from
  the pane title, the same place it reads the branch and color.
- Session names may no longer contain `●` or `⎇`. Both are markers in the
  terminal title that `hotl watch` reads, and a name carrying one could fake
  a color or a branch. Generated titles follow the same rule.

### Fixed

- `hotl -r` titles the terminal as soon as the session opens. The name,
  branch and color used to appear only after the first prompt, so
  `hotl watch` could not label a freshly resumed session.
- A Claude plugin skill whose `SKILL.md` says `name: <plugin>:<skill>` loads
  as `<skill>` (and `<plugin>:<skill>`) instead of warning and falling back
  to its directory name.
- The TUI shows startup warnings as transcript notices. They were printed
  over the screen it had already drawn; a startup failure now prints its
  own message after the screen is restored.

## [0.31.0] - 2026-10-23

### Fixed

- The TUI's `/<skill> args` prompt names the skill call with its keys in a
  fixed order, whatever features a dependency switches on in `serde_json`.

### Internal

- `nix flake check` builds each crate as its own Nix step (crate2nix) and
  runs its tests; CI caches finished steps with Hestia, so a push rebuilds
  only the crates it touched. The package Nix users install is unchanged.

## [0.30.0] - 2026-10-23

### Fixed

- **0.29.0 shipped no binaries and nothing to crates.io.** Its release page
  held only `dist-manifest.json`, so the installers had nothing to download.
  This release carries everything listed under 0.29.0, built and published.
  A release now requires its builds to succeed.

### Internal

- Crates publish with `cargo publish --workspace`, and CI skips jobs whose
  inputs have not changed since the last green run.
- Integration tests build as one test binary per crate instead of one per
  file (110 test binaries → 42), roughly halving the test compile. A few stay
  separate on purpose: tests of process-wide, set-once state and the timing
  gates.

## [0.29.0] - 2026-10-23

### Internal

- The testkit gained a scripted Anthropic SSE server (`hotl_testkit::fake_anthropic`,
  with a hand-run `fake_anthropic` example) and a thin tmux driver
  (`hotl_testkit::tmux`); `crates/hotl/tests/tmux_smoke.rs` drives the real binary
  under a private tmux against it, so the owed live checks for the strip, the tool
  cards, the agent band, the composer and the layout run as tests. Not user-facing.

### Added

- **Published wire schemas.** The `-p --json` stream and the `hotl acp`
  payloads now have JSON Schemas generated from the code that writes them:
  `json-stream-v2.schema.json` and `acp-v1.schema.json`, published with the
  docs and printed by `hotl schema json-stream|acp`. A test keeps them in step
  with the code, and every pinned frame is validated against them.
- **`hotl features` and feature stages.** Every switch — environment variables
  and the newer config keys — is listed with its stage (experimental, beta,
  stable, deprecated) and the release that added it; `--md` prints the table
  the docs page shows. `hotl doctor` warns for each non-stable switch you have
  turned on, and is one `ok` line otherwise.
- **`hotl acp` says what it speaks.** `initialize` now carries `agentInfo` and,
  under `agentCapabilities._meta.hotl`, the dialect (`0.1`), the upstream ACP
  schema it was checked against, and every method it answers. hotl's dialect
  is still not ACP v1; a ready ACP Registry entry sits in `.acp-registry/` but
  is not filed.
- **External agents as sub-agents over ACP.** An agent def with
  `backend: acp` and `command:` runs any agent binary that speaks the Agent
  Client Protocol (Gemini CLI, OpenCode and Goose speak it themselves; Codex
  and Claude Code through the `@agentclientprotocol` adapters you install and
  authenticate yourself) as a sub-agent. hotl answers its permission requests
  with your rules, runs it in the child's worktree under the sandbox floor
  with hotl's own keys stripped, streams its work into the agent band, names
  the program in the spawn ask, and requires the same typed result (a fenced
  JSON block, checked like `report_result`). It is never the main model, and
  its spend is not counted against `max_cost_usd` — the card and the result
  say so; `timeout:` bounds it instead. Such a def loads only from your own
  `agents/` directory.
- **`: why did that fail` now carries the failure.** The zsh plugin remembers
  the last command, its exit status and its duration, and inside tmux the last
  200 lines it printed; a `: ` prompt attaches them as `--shell-trace FILE`
  on `hotl -p`. The attachment is masked twice (secret-named environment
  values, then common token shapes: `sk-…`, `ghp_…`, `AKIA…`, `xox…`, JWTs,
  `Bearer …`, PEM blocks), marked untrusted, and appended after your prompt.
  Outside tmux the command, status and duration still ride along and the block
  says so. `HOTL_SHELL_TRACE=0` turns it off; `HOTL_TRACE_LINES` and
  `HOTL_TRACE_MAX_AGE` bound it.
- **`hotl doctor --args [--days N]`** replays recent sessions and counts the
  tool calls whose arguments do not fit their schema (a quoted number, a
  scalar for an array, double-encoded JSON, `null` on an optional) and the
  turns a tool body ended unparsed. A number, not a fix: it is how the owner
  decides whether argument coercion is worth building.
- **The prompt cache is kept alive while a long tool runs.** When a session is
  on the 5-minute cache and a tool call (a long test run, a sub-agent, a
  background job) is about to outlive it, hotl sends one tiny cache-read
  request so the next sample reads the history instead of rewriting it. It
  only fires when the saving is at least $0.05 by the model's own prices,
  never while idle, never on the 1-hour cache that interactive sessions use,
  and never on a model hotl cannot price. The spend counts toward the session
  cap and shows on `/cost` as `cache kept warm N×`; `-p` prints one line per
  ping and `--json` carries a `cache_warm` frame. `[provider] cache_warming =
  false` (or `HOTL_CACHE_WARMING=0`) turns it off.
- **`--json-schema` retries ask Anthropic for the schema directly.** On a
  validation miss the retry turn carries `output_config.format` with the
  schema, so the corrected answer is grammar-constrained; the first attempt is
  byte-for-byte unchanged, the client-side check still runs against the full
  schema (the API gets a copy with `additionalProperties: false` and the
  numeric/string constraints stripped), and an endpoint that rejects the
  field is probed once and left alone. Anthropic models that support
  structured outputs only; other dialects keep the retry loop as it was.
- **`hotl -w [name]` works in a git worktree.** The session gets its own
  worktree on branch `name` (or `hotl/<session id>`), cut from your local
  `HEAD` under `<repo>/.git/hotl-worktrees/`, so two sessions on one repo
  stop stepping on each other. File tools and `bash` start there, the model's
  orientation shows the branch, sub-agents merge back into it, the title and
  `hotl watch` carry `⎇ <branch>`, and `hotl -r` reopens it (recreating a
  deleted directory from its branch; `--no-worktree` returns to the main
  checkout). Works for the console, `-p`, and `hotl bg`. Uncommitted changes
  stay in the main checkout; worktrees are kept on exit and locked while a
  session has them open. `hotl gc`, run inside the repo, sweeps them: live
  ones are kept, clean orphans go, everything else asks (default no).
- **Sub-agents can run in the background.** `spawn {…, background: true}`
  returns at once with the child's id and the model keeps working; the
  child's typed result arrives as a notification — the same text the
  blocking call returns — that never interrupts a tool batch and starts a
  turn when the session is idle. Three tools go with it: `wait` blocks for a
  result (the first to finish, or one by id, with a timeout), `send` steers a
  running child, `resume` continues a finished one with its whole context
  intact. Esc leaves children running; the session's end stops them. Only
  read-only or worktree-isolated children background: one that could edit
  the shared tree while you keep working is refused with both ways out
  named. `[agents] max_children` (8) bounds running plus finished children.
  The agent band keeps a background child's row until it finishes, `/agents`
  lists them, `/agents stop <id>` interrupts one; `--json` gains the `agent`
  row's start frame; `hotl acp` gains `session/children` and
  `session/children/stop`. Headless `-p` still ends at the turn.
- **Sub-agent depth is a knob.** `[agents] max_depth` (default 1, at most 3)
  says how deep children may nest. A child carries `spawn` only below the
  knob and only when its roster allows it (`tools: all`, or a list naming
  `spawn`; never `read-only`); `workflow` never nests; every level is forced
  `dontask`, inherits your rules and never your `bypass`, and runs your hooks
  under `child:<a>/<b>`. A grandchild's spend reaches your caps. `0` and `4`
  are refused at startup with the reason.
- **`bash` can run a command in the background.** `background: true` starts
  it as a job under the same sandbox and the same permission decision as a
  foreground call and returns at once with the job's files — `log`, `rc`,
  `pid` under `<session>.jobs/<id>/` — and the literal line that stops it. No
  timeout once backgrounded unless you set one; `[behavior] max_jobs` (8)
  caps how many run. When the job ends the model is told through a small
  notification (exit, wall time, the last 8 KiB of the log) that never
  interrupts a tool batch; if the session is idle it starts a turn. Esc leaves
  jobs running; quitting kills them, unless the call said `detach: true` (a
  server that must outlive hotl — asks like a protected write). The strip
  shows `⚙ N`, `/jobs` lists, `/jobs stop <id>` kills; `--json` gains
  `job_started`/`job_done`; `hotl acp` gains `session/jobs` and
  `session/jobs/stop`. The goal loop waits for a running job before it judges.
  `hotl gc` prunes a session's job files with it.
- **Remote MCP servers over HTTP.** A `[[mcp]]` entry may name a `url`
  instead of a program, with a bearer token read from an environment
  variable you name (`bearer_token_env`) — never from the config file. The
  first use shows the server's address and header names, and changing either
  asks again. Remote servers obey `[network] egress` like `web_fetch` does,
  follow no redirects, and what a server says about itself never reaches the
  prompt. Plugins may declare `streamable-http` servers. `hotl mcp add <name>
  --url …`, `hotl mcp list/show/test` and `hotl doctor` understand them. An
  invalid `[[mcp]]` entry now warns by name instead of silently loading
  nothing. OAuth login is not in this release.
- **`/remember <note>` keeps a note for future sessions.** Off unless
  `[memory] mode = "read-write"`; every write is confirmed with the same y/n a
  tool ask uses, appended as one dated line to a per-project `MEMORY.md` in
  the data dir, and recorded in the session log (`memory_appended`). The
  line loads next session under its own 16 KiB cap, beside your per-user
  `memory/MEMORY.md`, which is untouched. Bare `/remember` lists the notes,
  the file and the dial. The model gets a `remember` tool under the same
  rule — its gate *is* the confirm, and under `bypass` it is refused with the
  ⚑ notice rather than auto-allowed. `session/remember` under `hotl acp`; a
  `memory_changed` frame on every surface. A file at its cap refuses the
  write and says so; nothing rolls or clips. `-p` never writes memory.
- **A repo can carry its own skills.** `.agents/skills/<name>/SKILL.md` and
  `.claude/skills/<name>/SKILL.md` load from the working directory up to the
  repo root, nearest first, shown as `project` and always addressable as
  `project:<name>`; `~/.agents/skills` — the directory Codex, Gemini, Goose
  and friends read — loads too. Your own `~/.config/hotl/skills` still wins
  every bare name, so a cloned repo cannot redirect `/deploy`. `[skills]
  project = false` and `agents = false` switch the new roots off.
- **A skill with `paths:` follows the files.** It stays out of the always-sent
  index; the first time a tool touches a matching path, one harness-written
  line names it (`Skill \`rusty\` applies to \`src/lib.rs\` …`), once per
  skill per session. Globs are relative to the working directory.
- **`disable-model-invocation` and `user-invocable` are honored.** The first
  hides a skill from the model's index, listing and search (it still loads
  by exact name, so `/<skill>` works); the second takes it out of the `/`
  menu. `argument-hint` is read too.
- **`/<skill> args` fills the body's `$ARGUMENTS`.** `$ARGUMENTS`/`$@`, `$1`…`$9`
  and `${N:-default}` are substituted at load — always for your flat files,
  for a `SKILL.md` only when it declares `argument-hint`. The `skill` tool
  gained an `arguments` input.
- **The skill index has a budget.** `[skills] catalog_tokens` (default 2 % of
  the window, 400..10,000) caps the always-sent index; over it, sources
  collapse one rung at a time, lowest root first, and your own flat root
  never moves. `hotl skills list` prints the budget and each rung taken;
  `hotl doctor` warns when any was.
- **`/model <provider/model>` switches the session model.** Also
  `session/set_model` under `hotl acp`. The switch lands on the turn
  boundary — queued while a turn runs, never mid-turn — and is written to the
  log, so `hotl resume` runs the last model you switched to. Every assistant
  item now records the model that produced it (`hotl export` can tell which
  model wrote what); an unswitched session's log is byte-identical to before.
  Switching across dialects swaps the provider under the session and never
  strips history: the other dialect's thinking stays in the log and is
  dropped only at the wire, so switching back restores it. Housekeeping
  (compaction digests, `/goal` verdicts) follows the session model after a
  cross-dialect switch; sub-agents keep their startup model; effort and mode
  are untouched. A model whose window cannot hold the current context is
  refused — `/compact` first. The notice names the cache cost: the next
  turn re-writes the whole context. `-p --json` gains an additive
  `model_changed` frame.
- **`[provider] fallback_models` is now configurable.** The availability
  chain (retried on 529s and timeouts, never on auth or billing errors) was
  wired but had no config key. At most two entries on the session's
  provider; a longer list, another provider's prefix, an uncatalogued entry
  or a narrower window warns at startup, and nothing refuses to start. Config
  only — there is no environment variable.
- **`/compact [focus]` folds history when you say so.** The same typed
  summary the 80% rung writes, run on demand — before a phase switch, a long
  pause, or a model change. A focus (`/compact the auth refactor`) keeps
  everything about it in full. If a turn is running the fold waits for it to
  end and runs before the next queued prompt; it never interrupts. The
  notice says what the summary cost and the strip shows what the next turn
  will re-write into the cache. Under `hotl acp` the same thing is
  `session/fold`. The `compacted` frame gains `focus`, `usage` and
  `estimate`; a new `fold_skipped` frame says why nothing folded.
  `pre_compact` hooks see the focus. There is still no `compact` tool the
  model can call.
- **`hotl -p --ephemeral` runs a prompt and keeps no session.** The log lives
  in a temp dir for the run and is removed at exit. Sub-agents of that run
  vanish with it.
- **Headless `--resume <session>`.** `hotl -p "…" --resume nightly-gc` (or
  `hotl resume nightly-gc -p "…"`) continues a session from a script the way
  `hotl -r` does from the console: the chain's name, mode, plan, effort, todos
  and goal carry over, and each run adds one log to the chain. Takes an id, a
  name, or `@last`; list numbers stay console-only. The docs carry a cron
  recipe built on it.
- **`hotl export <session> [--md|--html]`** prints a past session's
  transcript — what the model saw, in order — as Markdown (default) or a
  self-contained HTML page, with secrets masked.
- **`hotl stats [--days N] [--json]`**: sessions, turns, tool calls, tokens
  and cost across every saved session, by model and by day. Cost reads `—`
  when any session's model is not in the price catalog, never a partial sum.
- **`hotl -r --search <text>`** shows only the sessions whose transcript
  mentions the text, with a one-line excerpt, before you pick.
- **Tab completion.** `hotl init zsh` now also installs completions; `hotl
  init bash` and `hotl init fish` print completion scripts for those shells.
  Session ids and names complete after `-r`, `--resume`, `--fork-from` and
  `export`.
- **Instruction files are capped at 32 KB.** `AGENTS.md`/`CLAUDE.md` (root
  and nested) and `memory/MEMORY.md` over the cap are cut at a line; the model
  is told where the cut is, and a startup notice says so to you. `[context]
  instructions_max_bytes` changes the cap; `0` lifts it.
- **A built-in `review` sub-agent** (read-only, fresh context): findings
  with `path:line` and severity, never an edit. `[agents] review_model` gives
  it a stronger model than the session's.
- **`/review [target]` in the console** spawns the built-in reviewer on a
  file, a diff, a commit range, or the working tree, and relays its findings.
  It is a built-in, so a skill named `review` is shadowed — rename the skill.

- **Provider request ids on retries and errors.** A `retrying` notice and
  frame now name the failed attempt's request id (`request-id` or
  `x-request-id`), an HTTP error's text ends with `(request-id …)`, and each
  sample's `usage` log entry records the id — what a support ticket wants.

- **The console reports its state to the terminal (OSC 7501).** Working,
  blocked on a permission or a question, done, error, idle — the vocabulary
  Ghostty's proposal, Pi and Claude Code use — so a terminal that implements
  it can show whether hotl needs you. Written only outside tmux/screen (they
  swallow it); `HOTL_PROGRAM_STATUS=1` forces it, `=0` turns it off.
- **`/btw <question>`: a side question that is not remembered.** The model
  answers over the same cached prefix the turn uses (one extra sample at
  cache-read prices), the answer lands as a muted card, and nothing enters
  the transcript or the log beyond the spend. Works mid-turn; a tool call
  the aside wanted is reported, never run. ACP: `session/aside`.
- **Auto session titles.** After the first completed turn of an unnamed
  console session, a ~50-token call on the utility model names it in at most
  six words. The `-r` picker shows it as `<title> (auto)`, the badge and
  terminal title use it until you `/rename`, and `-r <name>` never matches a
  title. `[behavior] auto_title = false` turns it off; `-p` runs never title.
- **`[formatters]`: run a formatter after every `edit`/`write`.** The twin
  of `[diagnostics]`: extension → command, `$FILE` is the shell-quoted path
  (`rs = "rustfmt --edition 2021 $FILE"`), it runs before the check command.
  Its output never reaches the model on success; when the file changed, one
  line says so, so the next edit re-reads first. Off unless configured.
- **A thinking-block stall watchdog.** A thinking block that goes quiet for
  120 s while the socket keeps pinging is dropped and the sample retried
  (same ceiling as a mid-stream disconnect); the reasoning that streamed
  stays on screen. `[provider] thinking_stall_secs` changes the number.

### Changed

- **Sub-agent spend counts against your caps.** A child's tokens, priced at
  its model, now charge `max_cost_usd`, and its tool calls count toward
  `max_tool_calls` — when a blocking `spawn` returns, or when a background
  child's notification is admitted. Before, every child carried its own copy
  of the caps and nothing charged the parent. Context fullness is
  unchanged: a child's tokens never count toward your window.
- **A skill name collision is warned, not silent.** Two roots offering the
  same name used to drop the loser without a word; now `hotl skills list`,
  `hotl doctor` and the startup warnings name both paths. A frontmatter
  `name:` that fails the name grammar falls back to the directory name with
  a warning, and a write under `.agents/` is an execute-later path like
  `.claude/`.
- **The stream idle watchdog is 90 s, not 300 s.** Anthropic pings every
  10–15 s, so 90 s of silence is a dead socket, not a thinking model.
  `[provider] stream_idle_secs` overrides it (floor 15 s).
- **The strip says `stalled`.** After a minute without a wire frame the
  `quiet Ns` segment becomes `stalled Ns · retry at 90s`, naming the number
  the engine will act on.
- **Headless exit codes tell the stops apart (breaking for scripts).** `4` =
  a cap you set stopped it (`max_turns`, `max_tool_calls`, `max_cost_usd`),
  `5` = a harness brake stopped it (doom loop, tool-failure budget, denial
  spiral, a stalled `--goal`), `1` = it failed or the model refused (and an
  `impossible` goal). `0`, `2`, `3` and `130` are unchanged. A script that
  tested `$? -eq 1` for a turn limit must test `4`.

- **`HOTL_OPENAI_BASE_URL` and `HOTL_ANTHROPIC_BASE_URL` are called
  deprecated** (they still work): `HOTL_PROVIDER_BASE_URL` replaces both.

- **A compaction summary's `FILES:` section is computed, not recalled.** hotl
  lists every path a `read`, `edit` or `write` touched in the folded span
  (failed calls excluded, last operation wins, first-touch order) and hands
  the list to the summarizer as authoritative; a summary that drops a path has
  its section replaced by the list.

### Fixed

- **A background job or sub-agent that finished in the last instant of a turn
  was never answered.** Its notice was released by the commit that landed
  just after the turn ended, and nothing asked for the follow-up turn; the
  session sat idle with the result in context. The release now asks for the
  continuation itself.
- **An isolated sub-agent spawned inside a linked worktree no longer silently
  runs shared-cwd.** Its worktree is now cut under the repository's common
  `.git` dir, and a spawn from below the repository root degrades to
  shared-cwd on purpose instead of landing outside the sandbox floor.
- **A background job that ended behind the turn's last sample was never
  answered.** Its notification landed in the context, but no turn followed;
  the model now gets one, like a notification released at turn end.
- **A shell command that needs longer than one call has an honest shape.**
  0.17.0 recorded the limit that a `cmd &` is reaped with the call; `bash
  {background: true}` is the way to keep it running.
- **`hotl update` no longer fails with "Text file busy" on Linux.** When
  another process was starting at the moment the new binary was written, the
  `--version` check could not run it and the update gave up. It now retries
  briefly before deciding the download is bad.
- **The worktree note uses `/` on Windows too:** `working in worktree
  .git/hotl-worktrees/fix-auth`, the same text on every platform.

### Security

- **Dependencies updated for the October advisories:** rustls 0.23.46,
  rustls-webpki 0.103.16, webpki-roots 1.0.11 (distrusted emSign
  intermediates), quinn-proto 0.11.19 and tokio 1.54.1
  (RUSTSEC-2026-0338 to -0342, -0346 to -0349, -0381, -0382, -0386). clipboard-win moves off
  a yanked 5.4.1.

## [0.28.0] - 2026-09-28

### Added

- **The strip shows a tool call being written.** While the model streams a
  `write` or `edit` argument the strip reads `preparing 1 call · 4.2 KB · 3s`
  instead of `thinking`, and the quiet alarm no longer fires on a busy turn.
  A new `tool_input_progress` frame on `--json`; `-p` output is unchanged.

### Fixed

- **Sub-agent prose no longer repaints the screen per chunk.** It rides the
  same 30 Hz tick as everything else and folds per agent before it is sent.
- **A busy screen no longer drops half a message.** The console's line reader
  keeps a partly read line when the screen redraws in the middle of it, so a
  finished-tool message under heavy output cannot vanish.
- **Ctrl-t and agent drill-in re-wrap only what changed**, not the whole
  transcript, and a streaming answer keeps its place.

- **Entry ids minted in one process now strictly increase**, even within a
  single millisecond. A plain ULID orders same-millisecond ids by its random
  half, so a log span could read as running backwards on a fast machine — the
  nix leg of CI caught it in the fold-span test.

## [0.27.0] - 2026-09-10

### Changed

- **The transcript is quieter, and work reads as a second voice** (plan 0061).
  Tool cards sit a column in from prose, muted, wearing a title-cased verb
  (`Bash`, `Read`, `Wrote`) and a quiet `→` on success — only failure (`✗`) and
  denial (`⊘`) stay loud. A settled card moves its clock to a faint result row
  that also says how much came back (`└ 1,204 lines · 8s`). A `bash` card
  elides the `cd …&&` prefix to the directory it lands in
  (`hotl ❯ cargo test`). A closed run of settled, successful cards folds into
  one line — `→ ran 2 shell commands, read 1 file · 3s` — and **Ctrl-O**
  unfolds every rollup, the way Ctrl-T unfolds reasoning. A sub-agent card is
  now a two-row block under a bar: the brief on top, `N calls · 43s ·
  Read c5.rs · ↑↓ agents` beneath it. Every turn closes with one faint line
  saying what it cost: `✻ 2m 14s · 6 calls · done 10:27`.
- **Assistant prose renders inline `code` and `**bold**`** (plan 0061), and
  `1.` numbered lists take the accent the way bullets do. Themes gain a ninth
  role, `strong`, for emphasis — set it under `[theme]` like any other slot.

### Added

- **The console says what it is waiting for** (plan 0061). A running `bash`
  shows its newest output line on one faint row, with a live line count on the
  card and on the strip; ten seconds of silence reads `quiet 12s` in the
  blocked color, on the card and on the strip alike. A call queued behind the
  subprocess budget parks a hollow card that says how many are ahead of it.
  Esc now shows: the strip reads `interrupting · 3s` and the hint names the
  second press. A provider backoff shows its countdown — `retrying 2/5 ·
  HTTP 429 · 4s left` — with the wave at rest, because nothing is computing.
  A history fold says `folding history…` for the whole time the actor is
  blocked on it, and a goal evaluation says `◎ evaluating`. A paused goal
  finally reads `◎ /goal paused` instead of `active`.
- **`thinking` counts thinking** (plan 0061). Reasoning deltas no longer flip
  the strip to `writing · ~0 tok`; the phase stays `thinking` and reports the
  tokens it actually thought.
- **New stream frames**, all additive (plan 0061): `tool_progress` (a running
  bash's newest line and raw counts, never persisted), `tool_queued`,
  `compacting`, `goal_evaluating`; `tool_done` gained `lines`/`bytes`, and
  `retrying` gained `delay_ms`, `max`, `status` and `scope` — so the digest's
  and the goal evaluator's own retries are reported instead of swallowed.
  `hotl attach` renders each of them; `hotl -p` output is unchanged.

### Fixed

- **A dead session server said nothing** (plan 0061). The console exited with a
  bare code; it now prints one line — `hotl: the session server closed the
  connection` — after the screen is restored. A failed write to the server is
  treated the same way instead of being discarded.
- **The echo of what you typed waited behind image loading** (plan 0061). The
  frame is painted before the command queue drains, so a dropped 4MB image no
  longer holds your own prompt off the screen.
- **A running sub-agent call showed no elapsed time** in the drill-in (plan
  0061) — the one place a stuck child could hide. It now reads on the parent's
  clock.

## [0.26.0] - 2026-09-10

### Removed

- **`hotl undo` and the shadow-git snapshot store** (plan 0054). Session
  close waited up to 2s for queued snapshots to drain — the one place the
  feature still sat on a user-visible path — and the store kept a second,
  history-retaining copy of workspace files under the data dir. Both are
  gone: no per-session `shadow/<ulid>.git`, no `undoStatus` on the prompt
  reply (an additive field; clients that read it see it absent, as they
  already did for sessions without git), no `undo` strip chip, no doctor
  undo check. Revert the agent's edits with your own VCS. `hotl gc` and
  `[retention]` still sweep legacy `shadow/` dirs from earlier releases.
  The always-on safety floor is now: kernel sandbox, protected-path
  escalations, deny rules, secret masking, transcript visibility.

### Added

- **Sub-agents return a typed result** (plan 0058). Every child gets
  `report_result` and answers through it, not through prose: an outcome, a
  bounded summary, the files it touched, commits, and `path:line` citations.
  Its brief now arrives twice — inline and as a `TASK.md` it is told to read
  first — carrying the parent's decisions whole plus only the plan steps the
  brief names, so a child knows what was already settled without being invited
  to overstep. A child that stops without reporting is nudged twice, then its
  last words become `{"outcome": "unverifiable"}`. The parent always gets a
  shape.
- **A running sub-agent is watchable** (plan 0058). A child's own prose
  streams to the parent (`child_text`), and one `agent` frame carries its whole
  token bill, instead of a stalled card.
- **A per-turn `delegation` frame** (plan 0058): how many sub-agents ran, how
  many paths more than one of them touched, and how many claimed `completed`
  while the caller's own optional `validate_cmd` disagreed. That command is
  named in the spawn approval, so nothing runs you did not see.
- **Workflows can stop and ask you** (plan 0058). A `human_input` phase
  collects its fields, puts its actions to a person, and routes the run by what
  they choose — including back to an earlier phase. `hotl approve <session>`
  answers what a backgrounded session is waiting on, from a second terminal,
  without taking the session over.
- **`workflow {resume: "<run_id>"}`** (plan 0058) replays the agent calls whose
  content is unchanged and re-runs from the first that differs. A run that died
  on its fourth phase no longer re-runs three.
- `[agents] prefix_stagger_ms`, `child_idle_secs`, `completion_grace_secs`
  (plan 0058).

- **`[provider] effort` also takes a per-phase table** (plan 0059) — `effort =
  { plan = "xhigh", implement = "high", verify = "xhigh" }` — applied once at
  turn start, so every sample in a turn is billed at one depth. `plan` when
  plan mode is on or the plan has open steps and none is in progress, `verify`
  when the previous turn's last batch ran a test runner and edited nothing
  (`[behavior] verify_commands` extends the built-in table), else `implement`.
  `/effort <rung>` pins the session and stops the schedule; a bare `/effort`
  names the schedule while it governs.
- **`[provider] utility_model`** (`HOTL_UTILITY_MODEL`, plan 0059): the model
  for one-off calls you pay for and never see — compaction digests and
  `/goal` evaluations. Resolves `utility_model` → `fast_model` → the session
  model, from one place, so the two cannot drift onto different models.
- **`[behavior] max_tool_calls` and `max_cost_usd`** (`HOTL_MAX_TOOL_CALLS`,
  `HOTL_MAX_COST_USD`, plan 0059): session-level caps, not per-turn. The cost
  cap is checked before each sample goes out, priced at that sample's worst
  case; an uncatalogued model has no price and is never refused (hotl warns
  once at startup instead of guessing). Crossing 50%, 80% or 100% raises one
  notice each, and the console strip carries a spend meter that turns amber at
  80%.
- **`[behavior] ask_expiry_secs`** (default 3600, plan 0059): a permission ask
  parked while no client is attached is denied after this long, the denial is
  recorded in the session log, and the turn carries on. `0` restores the old
  wait-forever behaviour.

- **Typed plan steps** (plan 0056). A `todo_write` item is a plan node now: a
  stable id, the ids of the steps it depends on (resolved and cycle-checked
  when you send them), an `acceptance` sentence, the exact `validate_cmd` that
  proves it, and a `replan` flag. Two new statuses — `failed` and
  `needs_more_steps` — join the three you had. The strip shows a failed step
  as its own number (`3/7 ·1!`).
- **The plan outlives the session** (plan 0056). Every `todo_write` writes
  `<xdg-data>/hotl/plans/<project-id>/current.json` and `current.md`, filed by
  the repo's `origin` remote (so two worktrees share one plan) or the working
  directory. A fresh session in a project whose plan still has open steps gets
  one reminder naming the file. `[plan] repo_dir` mirrors the markdown into
  your repo as `hotl-plan.md`. Compaction summaries read the live plan and its
  decisions, so a fold cannot lose the plan it was working to.
- **A decisions log** (plan 0056). `todo_write` takes `decisions` — what you
  chose and why — which append rather than replace, and ride the plan
  artifact.
- **`present_plan`** (plan 0056). In plan mode the model gets one extra tool:
  the only way a plan reaches you. The TUI shows a card — press `a` to approve
  (plan mode drops and the model implements one step at a time) or `r` to say
  what to change. ACP clients approve with `session/set_plan`; `-p --plan`
  prints the summary and the numbered steps, and exits 3 naming the paths if
  the tree changed anyway.
- **`/goal` conditions the harness decides itself** (plan 0056), with no model
  and no tokens: `tests_green("<cmd>")`, `file_exists("<path>")`,
  `output_matches("<cmd>", "<glob>")`, `no_edits_since_verify`, `turns <= N`,
  joined with `and`/`or` and parentheses. A false check settles the turn on the
  spot; only the prose remainder reaches the evaluator. A wholly prose
  condition behaves as before.

- **A context ladder: hotl reclaims cheapest-first before it summarizes**
  (plan 0057). At 60% of the window, tool results older than the last four
  user turns become one-line `<cleared tool_use_id="…"/>` stubs — no model
  call, no history lost, the session log still holds every byte — and only
  if that isn't enough does the 80% fold pay for a summary. Clearing never
  touches the last four turns, the turn in flight, or a `skill` result, and
  happens at most once per prompt. `[context] keep_results` tunes the window
  (`0` turns the rung off). The strip says `cleared N results`.
- **`recall` is always available, over your own session history** (plan
  0057). A built-in `session-log` backend indexes the session log — this
  session's and every session it was resumed from — so the model can go and
  look at what it can no longer see: a result the ladder cleared, a detail a
  summary flattened, the exact words you used fifty turns ago. Hits are
  reported as `session:<id>#<entry-id>` and carry one clause the model is
  meant to act on: they are historical and untrusted, true when written, so
  verify against the workspace first. Nothing is configured and nothing
  leaves your machine. **If you had configured a `[[retrieval]]` backend you
  now have two, so `recall` calls must name one with `backend`.**
- **`PreCompact` and `PostCompact` hooks** (plan 0057). A `pre_compact` hook
  is told which tool results are about to be folded away
  (`{"foldedIds":[…],"keptFrom":…,"estimatePct":…}`) and answers
  `{"pin":["t7"]}` to keep them verbatim through the fold; `post_compact`
  receives the digest the model will read from then on. A hook can pin,
  never veto — a fold the window needs is not a hook's to refuse — and a
  hung one folds with no pins. See [hooks.md](https://hotl.dev/hooks/).

- **`/goal` pauses instead of spinning, and gives up when only you can fix
  it** (plan 0051). Eight consecutive goal turns in which no tool ran now end
  the loop with `◎ goal paused …` — the goal stays set, and your next prompt
  re-arms it with a full budget. The brake caps *idle* turns, not turns: a
  turn that ran a tool resets the count, so a goal making progress is still
  unbounded and the condition text remains the way to bound it. A denied or
  hook-blocked call is not progress, so plan mode and a `dontask` session
  stall out cleanly rather than burning tokens on talk. Separately, an error
  only you can clear — a revoked key, a 401/402/403/404, a context window
  compaction can no longer make room in — now clears the goal with
  "run /goal again to continue" instead of leaving the loop armed against a
  dead credential across a resume. A rate limit or an outage still leaves it
  armed, because retrying is what fixes those.

- **`bash` and `grep` take an optional `expect`** (plan 0050). State what you
  predict a call returns — `{"exit": "zero"}`, `{"contains": "…"}`,
  `{"empty": true}`, or `{"matches": "some"|"none"}` for `grep` — and a
  result that misses the prediction stops the rest of that batch instead of
  running every remaining call against a belief that is already wrong. The
  surprising call keeps its real result plus an `[expectation failed: …]`
  trailer; the calls after it report which call surprised the model; one
  reminder says so in the transcript, and the turn carries on. A batch
  without `expect` behaves exactly as before. Expectations are stated by the
  model, never assumed by hotl — running tests to reproduce a failure is
  routine, and a guessed "should pass" there would stop work you meant to
  do. `turn_done` gains a `mispredictions` count (omitted when zero).

### Fixed

- **A `/goal` loop that folds or clears no longer under-reports its own
  spend.** The compaction summarizer's tokens, the segment a respawn ended,
  and a clear's abandoned digest now reach `GoalState::spent`, so the progress
  line and `goal_verdict.usage` match the turn's reported total. The session
  cost cap is unchanged — its meter still reads the turn's own samples.

- **A sub-agent could hang forever** (plan 0058). Two clocks bound one now, and
  neither discards an answer: a silent child ends `unverifiable`; a child that
  reported and then hung is reaped and its result kept. A child out of turns
  gets one wrap-up prompt whose only tools are reads and `report_result`.
- **`ask_user` questions raised while nothing was attached were answered by
  nobody and never re-issued** (plan 0058). They now park and re-issue on
  attach exactly like permission asks. Inside a sub-agent, `ask_user` no longer
  says "proceed with your best judgment" — nobody is reachable from there, so
  it says to finish with `report_result {outcome: "needs_input"}`.

- **A model with a denser tokenizer was budgeted as if it were ASCII** (plan
  0057, tech-debt #63). The per-model chars-per-token ratio from the model
  catalog now drives every estimate hotl makes — the compaction trigger, the
  clear trigger, the spill threshold and `/context` — so the fullness number
  you see and the number that folds your history read the same ruler. No
  fold point moves for the models where the catalog agreed with the old
  fixed ratio; models the catalog rates as denser-per-character now fold
  slightly later rather than slightly early.

- **A parallel tool batch no longer forks a child per call** (plan 0055). The
  concurrency budget's `subprocs` limit existed but nothing drew on it: a
  12-call batch of parallel-safe calls forked 12 children at once, and four
  sub-agents doing the same forked 48. Every executed call now takes one
  permit from the session's share of the one process-wide budget, so a wide
  batch queues instead of stampeding — parent and children draw from the same
  pool. Parallelism is unchanged up to the budget (`[concurrency] subprocs`,
  default 8); gating stays serial and results still pair in source order.
  Tools that block on a nested session (`spawn`, `workflow`) take no permit:
  holding one across a child's own tool calls would deadlock a small budget.

- **The prompt-cache marker budget is enforced in release builds** (plan
  0055). The Anthropic four-breakpoint cap was a debug assertion, so a release
  build that planned a fifth `cache_control` shipped it and the API answered
  400. The bound is structural now (the anchor plan is truncated to the
  newest two) with a runtime check behind it, and CI runs the provider's tests
  under `--release` — the only build that exercises it.

- **1M-window models were compacting at 160K** (plan 0050). The model
  catalog knew every model's context window and nothing ever asked it: a
  session with no explicit `[context] window` got a hardcoded 200,000
  regardless of the model, so Opus 4.8 folded its history at a sixth of the
  window it actually had — and an 8K local model overflowed on turn two.
  The catalog now decides, `HOTL_CONTEXT_WINDOW` and `[context] window`
  still win outright, and a model the catalog does not know says so at
  startup instead of guessing in silence.

- **Plan mode was invisible to the model** (plan 0050). Plan put `write` and
  `edit` behind an ask and told the model nothing, so it kept proposing
  edits it could not make and burned turns discovering the wall. Turning
  plan on now drops those two tools from the roster the model is offered and
  says, in one reminder, what is unavailable and what a finished plan looks
  like; turning it off restores both and says that too. Sessions started
  with `--plan`, `HOTL_PLAN`, `[permissions] plan` or an ACP
  `session/new` get the same reminder in their opening context. `bash` keeps
  its existing ask.

- **A provider stream that died mid-answer ended the turn** (plan 0050). The
  retry ladder only covered the request *before* the first byte arrived, so
  an overloaded provider (529) or a proxy dropping a live connection one
  paragraph in cost the whole turn — the most expensive failure a long turn
  can take. The sample is now re-sent against the same snapshot, at most
  twice, with the partial answer taken back off the screen; a stream that
  had already sealed a tool call is never re-sampled, and auth failures
  still fail immediately.

- **Dropped and pasted images land as `[Image #N]` on Windows** (tracker
  #108). The drop classifier only knew POSIX path shapes (`/`, `~`, `./`,
  `../`), so a Windows Terminal drag-and-drop and the temp PNG that `Ctrl-V`
  writes under `%TEMP%` both inserted as literal text, and the bare-path
  unescape would have eaten their backslashes. Drive-letter paths
  (`C:\…`, bare or quoted, backslashes kept as separators) now compact like
  any other drop; drive-relative and UNC forms still insert literally.

### Changed

- **A sub-agent no longer inherits `bypass`** (plan 0058). Your allow and deny
  rules still apply inside children; the mode is forced to `dontask`, so a
  mutating call in a child runs only if one of your own rules already covered
  it. A def's `tools:` now intersects with what the spawning session could do
  rather than replacing it. A child's tool-call and cost budgets are its own,
  so a wide fan-out cannot end the parent's turn.
- **Your hooks run inside sub-agents** (plan 0058). Every hook envelope carries
  `actor`: `"main"` or `"child:<id>"` — including `pre_compact` and
  `post_compact`, so a hook can tell whose context is folding. A policy that
  stopped applying the moment work was delegated was not one.
- **Identical sub-agents fanned out together stagger** (plan 0058): the first
  goes, the rest wait for its first response byte, so their shared prefix is
  cached once instead of N times.
- **On macOS the sandbox now denies writes to `.git/config`** as well as
  `.git/hooks` (plan 0058). An isolated child can still commit in its worktree;
  it cannot install a hook or set `core.pager` to run something later. On Linux
  neither is denied — Landlock cannot carve a path back out of the
  working-directory grant, and `permissions-and-sandbox.md` says so.
- **`spawn` refuses past `agents × 4` queued children**, naming both numbers,
  instead of queueing silently (plan 0058). A workflow's `each` phase over
  `args` now reports its real width before you approve it. Cancelling a
  workflow drains: agents in flight settle, agents never admitted are recorded
  `skipped`, and the summary accounts for all of them.

- **The model sees its step budget once it is nearly spent** (plan 0059). The
  ephemeral turn-context block carries `turn_budget="80/100"` and `elapsed_s`,
  and past 80% of `max_turns` a fixed sentence saying not to finish early
  because the budget is low. Nothing appears below that threshold, and none of
  it reaches the durable, cached history.
- **Repeated identical failures, unproductive A-B-A-B cycles and four edits to
  one file are each named once per turn** as a system reminder (plan 0059).
  These are nudges, not stops — the doom-loop detector remains the hard stop,
  and fires only on identical results.
- **Three denied tool calls in a row, or twenty in one turn, end the turn**
  with a `denial_spiral` outcome naming both counts (plan 0059). A denial has
  never drawn down the per-tool failure budget and still does not.
- The JSON stream gains `budget_notice` frames and `denial_spiral`/`budget`
  turn outcomes (plan 0059). All additive; the schema version is unchanged.

- **The `/goal` evaluator cannot approve work the validations refute** (plan
  0056). It works to a rubric — results not intent, a claim without a command
  result is not evidence — and reads the harness's own record of what each
  step's `validate_cmd` did. A `met` verdict any evidence line contradicts is
  downgraded to *not yet*, naming the command. `goal_verdict` carries those
  lines, and bare `/goal` shows them.
- **A step marked `needs_more_steps` counts as open work** (plan 0056). The
  todo gate treats `[?]` as unfinished — the model said the step needs
  splitting, and splitting it is the next action. A `failed` step does not:
  it was attempted and reported, and sending the model back at a step it just
  said did not work is how a bounded gate becomes a loop.

- **`bash` and `grep` results spill at 6,000 tokens** (plan 0057), rather
  than the session-wide `[context] evict_tokens`: their output is a haystack
  you wanted one needle out of, unlike a `read`, which is a file you asked
  for in full. `[context] evict_tokens_per_tool = { bash = 12000 }` merges
  over those defaults. A spilled result now keeps its first 1,536 *and* last
  512 characters with the gap marked, so a build log's verdict and a stack
  trace's cause survive alongside the command that produced them — and the
  pointer names the line offset to `read` from.
- **Compaction summaries copy your constraints and decisions verbatim**
  (plan 0057). The summarizer works from two explicit lists: things to
  reproduce word for word — your corrections and constraints (anything
  spelled MUST, never, always, only), the plan's decisions, validation
  results still open, every path created or modified — and things to
  compress. The digest gains a `CONSTRAINTS` section, the newest eight tool
  results are read at 2,048 bytes instead of 600, and each fold records the
  log span it covers so `recall` can fetch it back.

- **The goal loop says where it stands, and counts what it costs**
  (plan 0051). Both the agent's guidance and the evaluator's prompt now carry
  `turn 3 · 12m elapsed · 41.2k in / 3.1k out`, so a turn or time bound
  written into the condition is judged against real numbers instead of a
  guess. The condition itself moved out of the harness's system-reminder
  voice into its own `<goal-condition>` tag, quoted as data like every other
  untrusted input. The evaluator is no longer free: its tokens fold into the
  goal's running spend, into the turn's final `turn_done`, and onto the
  `goal_verdict` frame (new additive `usage` field) — and the same fix makes
  the compaction summarizer report its own spend, inline and speculative
  alike. Bare `/goal` now shows condition, elapsed, turns, spend and the
  evaluator's last reason; with nothing active it shows the goal that
  resolved last; `/goal clear` echoes what it ended.

- CI's harness job now runs `hotl-provider-openai-responses` and
  `hotl-retrieval`, neither of which had ever been in the PR gate.

## [0.25.0] - 2026-09-03

### Added

- **`/goal` starts working the moment you set it** (plan 0048). Typing
  `/goal <condition>` while idle submits the condition as the prompt — the
  Claude Code and Codex reading of "the condition itself as the directive" —
  so a goal no longer waits for a second message. Set mid-turn, it only arms
  the check for when that turn ends, as before. Headless, `hotl --goal
  "<condition>"` now runs with no `-p`: the condition is the prompt, and an
  explicit `-p` still wins.

### Changed

- **The console grid has rules of its own** (plan 0049, the UX redesign's
  layout phase). The activity strip is three zones with a drop order: the
  phase and its elapsed on the left, the todo count in the middle, and a
  chip cluster on the right (session name, mode, context share, `⚑ N`).
  When width runs out, the todo label folds to its count, then usage
  detail, the name and the model drop — the mode, context and flag chips
  never do, and nothing is ever painted over the text, so the flag count
  no longer vanishes under a long usage line and `esc to interrupt` has
  left the strip for the hint row. The strip now reports the *state*, not
  the last event: while any card runs it lists them (`spawn ×2 · 41s`) on
  the oldest one's clock, says `thinking` once none does, and says
  `writing` only when text actually streams — before this a sibling
  finishing read `writing · ~0 tok` over cards still running. In the
  default `comfortable` density a blank row falls only where the speaker
  changes (you, the model, the harness) and before every prompt, so a run
  of tool cards is one block; `spacious` keeps a blank between every item.
  The input box sits on the gutter with its text under your `❯` prompts, a
  gap row separates it from the strip on terminals of 30 rows or more, and
  the draft grows to a third of the screen. A session shorter than the
  screen anchors to the strip, so the first prompt appears where the
  newest row always will and the first overflow moves nothing. Prose wraps
  at a new `[settings] measure` (110 columns; `0` = full width) while
  cards, code and reports keep the width. Modals size themselves to their
  content (60–90% of the frame) with a cell of padding, clip commands and
  diff lines with `…` instead of wrapping them, and scroll with
  `PgUp`/`PgDn`; the `ask_user` modal lists its options with a `›` cursor
  that `↑`/`↓` move and `Enter` picks. `?` is a labeled table that fits
  80×24 with vim off and scrolls when it must. Denied cards wear a
  one-cell `⊘` instead of the two-cell `⛔` that pushed them out of line;
  the idle hint no longer says `esc interrupt`, and every hint cuts at a
  separator on a narrow terminal; a queued steer reads `· queued`; one
  child call is `1 call`.
- **A turn can be told "keep going" eight times per prompt, not three**
  (plan 0048). The shared budget the `stop` hook's `block` and hotl's own
  todo-list nudge draw from (`TURN_EXTENSION_MAX`) now matches Claude
  Code's Stop-hook block cap. The todo nudge keeps its own bound of two
  within it; `max_turns`, the doom-loop detector and the tool failure
  budget are unchanged.
- **`Ctrl-E` no longer opens `$EDITOR` — `Ctrl-G` does** (plan 0047 P0, the
  UX redesign's table-stakes phase). `Ctrl-E` takes its readline meaning,
  end of line, so the whole readline vocabulary reads the same in hotl as
  in your shell; `Ctrl-G` is the editor chord Codex, opencode and Droid
  converged on. `:e` in vim Normal is unchanged. Muscle memory on the old
  chord now parks the cursor at the end of the line instead of suspending
  the console.
- **The composer is a real line editor in the default (non-vim) mode**
  (plan 0047 P0). `←`/`→` move, across line breaks; `Delete` deletes
  forward — a whole `[Image #N]` token when one starts at the cursor, as
  `Backspace` already did behind one; `Alt-←`/`Alt-→` move by word; and
  `Ctrl-A`/`Ctrl-E`/`Ctrl-K`/`Ctrl-U`/`Ctrl-W` do what they do in readline,
  in both vim modes. No kill ring: killed text is gone. Before this the
  arrows and `Delete` were dead keys and every `Ctrl` chord but two was
  silently swallowed.
- **`Ctrl-V` pastes the system clipboard, images included** (plan 0047 P0;
  tracker #39). A copied screenshot — a bitmap, not a file — is written to
  a temp PNG and lands as `[Image #N]` through the path a dropped file
  already takes; copied text inserts as an ordinary paste; an empty
  clipboard leaves a one-line notice. New dependency `arboard` (pure Rust
  on every platform: X11 + Wayland, AppKit, Win32). Terminals that own
  `Ctrl-V` themselves keep delivering text as a bracketed paste but never
  an image.
- **`/effort` is offered by the `/` completion popup** (plan 0047 P0). It
  was dispatched but never listed, so the docs were the only way to find it.
- **The `?` help overlay is generated from the command table and the
  keymap** (plan 0047 P0), so it can no longer drift: it lists every
  builtin (`/goal` and `/workflows` were missing), shows vim keys only when
  `vim_mode` is on, and names `ctrl-g` for the editor.
- **The `ask_user` question modal no longer dresses as a permission ask**
  (plan 0047 P0): its own title, `a question for you`, and the accent
  border instead of the blocked color. Blocked + `waiting on you` are now
  exclusive to prompts where your key grants authority; the strip's phase
  text is untouched — the turn is halted either way.

## [0.24.0] - 2026-08-20

### Fixed

- **OpenAI prompt caching on GPT-5.6: explicit cache breakpoints, so the
  prefix is read instead of rewritten every sample** (plan 0046; the routing
  half was 0045). GPT-5.6 and later cache only at *breakpoints*, place an
  implicit one at the latest user or tool message, no longer fall back to the
  longest matching unmarked prefix, and bill cache writes at 1.25× the input
  rate. hotl ends every request with a per-sample user message (the
  `<turn-context>` block, preceded by the todo reminder), so on GPT-5.6 the
  implicit breakpoint always landed on bytes the cache had never seen: zero
  reads, and the whole history written again at 1.25× on every sample — which
  is what a `163k in · 33k cached · 17% hit` strip at 18% context was
  showing, *with* `prompt_cache_key` already on the wire. Both OpenAI dialects
  now send `prompt_cache_options: {mode: "explicit"}` and put a
  `prompt_cache_breakpoint` on the last content block of every durable user
  message and on the last result of every tool-result batch; the todo
  reminder and turn context ride after the last marker, where they can change
  freely. Placement is append-stable by construction (a marker is only ever
  decided while walking the durable items), so sample N+1 re-presents sample
  N's newest marker over the same bytes and the read hits before any write.
  The markers are gated on the model name (`gpt-5.6`, `gpt-5.7-mini`,
  `gpt-6`, a `gpt-5.6-sol` gateway alias — anything at or past 5.6; unknown
  names fail closed to today's implicit wire), overridable either way with
  `[provider] cache_breakpoints = true | false`, and guarded by a one-shot
  probe: an endpoint that 400s on a prompt-cache field gets the same sample
  re-sent without the fields behind a `Retrying` notice, and the provider
  stays on the implicit wire for the rest of the session. Pre-5.6 models,
  OpenAI-compatible servers and `CachePolicy::Off` bodies are byte-identical
  to before. Separately, OpenAI's `cache_write_tokens` now lands in
  `cache_creation_input_tokens` and is carved out of the input figure like
  `cached_tokens` already was, so `hit` stops hiding the writes inside `in`;
  `/cost` prints a `written` total and the strip shows one once it is
  nonzero — the figure OpenAI's own troubleshooting says to watch, and just as
  telling on a write-heavy Anthropic session.

## [0.23.0] - 2026-08-20

### Fixed

- **OpenAI prompt caching: the session id now rides as `prompt_cache_key`,
  and cached tokens are no longer double-counted** (plan 0045). OpenAI
  routes a request to a cache shard by `prompt_cache_key` first and the
  prompt-prefix hash second, and throttles any one key past ~15 requests a
  minute; hotl sent no key, so every sample of every session — org-wide
  behind a shared gateway — collapsed onto the same routing key (the shared
  system-prompt head) and mostly missed, which is what a `4% hit` strip on
  `gpt-5.6-sol` was showing. Both OpenAI dialects now send the session's
  ULID as `prompt_cache_key` (stable across resume, distinct per fork,
  shared by speculative samples); one-shot calls — compaction summaries and
  `/goal` evaluation — stay keyless. The chat-completions dialect sends it
  unconditionally: a documented OpenAI parameter that Ollama, llama.cpp and
  vLLM ignore, and a deliberate exception to the byte-conservatism rule
  that guards `reasoning_effort` — if a strict gateway rejects the key, that
  is the field to look at. Separately, OpenAI's `input_tokens` /
  `prompt_tokens` *include* `cached_tokens`, while hotl's `TokenUsage`
  counts cached tokens outside the input figure (Anthropic semantics); both
  dialects now subtract at parse time, so on OpenAI the strip's `in` and
  `ctx %` stop over-reporting, `hit` stops under-reporting, and a catalogued
  model would no longer be over-billed.

## [0.22.0] - 2026-08-20

### Added

- **`workflow`: many sub-agents from one declarative plan** (plan 0044,
  hotl's answer to `/workflows`). The model hands hotl a plan — phases of
  agents run all at once, a pipeline per selected item with no barrier
  between stages, majority `votes`, and `until_quiet` rounds that stop when
  nothing new turns up — or names a saved recipe from
  `~/.config/hotl/workflows/*.toml`, and hotl runs it: bounded by a
  process-wide `[workflows] concurrency` gate (default 8) that a plan can
  lower but never raise, capped at `max_agents` (default 1000, a run error
  rather than a silent truncation), every schema-shaped answer validated
  with two retries, and every agent a `spawn`-shaped child (asks
  default-deny, no `spawn`/`workflow`/MCP in its registry, mutating agents
  serialised on the shared-tree lock unless `isolation = "worktree"`). One
  ask covers the whole run and names its phases and an upper bound on agent
  count; `[[allow]] tool = "workflow"` can whitelist a saved name only. The
  run is one row in the agent band, its agents in the drill-in with token
  counts; `/workflows` lists every run this process started with per-phase
  progress; `/<recipe> [args]` invokes a saved one (after built-ins and
  skills). The result comes back as JSON inside
  `<workflow-result trust="untrusted">`, cut at 64 KiB in context with the
  full JSON at `~/.local/share/hotl/workflows/<run_id>/`. `hotl workflows
  list | show <name> [--mermaid] | check <file>` inspects recipes from the
  shell; `--mermaid` draws a plan as a flowchart. The plan is data, not
  code — no script engine, so `cargo install hotl` stays pure Rust. Agent
  defs gained a `max_turns:` field along the way, and `child_tool` done
  frames now carry the child's `tokens`. New crate `hotl-workflow` holds
  the runner; see the new [workflows guide](site/src/content/docs/workflows.md).

### Changed

- **Sub-agent navigation moved into the agent band, and finished spawns
  leave it** (plan 0043, the 0042 follow-up). The band below the input used
  to list every spawn the session ever produced, settled or not, so it only
  ever grew; it now lists the spawns still *running* (plus the one you are
  viewing or pointing at, pinned until you leave it) and collapses to
  nothing when nothing runs. Navigation happens in the band, not the
  transcript: with the input empty, `↑`/`↓` move a highlight over
  `main` and the running spawns — without vim whenever the band shows, with
  `vim_mode = true` from Normal mode only (Insert keeps the arrows for
  history recall) — and vim Normal `j`/`k` move it too. `Enter` on a spawn
  opens its live stream, `Enter` on `main` returns, and `Esc` backs out one
  rung per press (stream → highlight → interrupt). The 0042 transcript
  cursor is deleted rather than rebound: with no band, vim `j`/`k` go back
  to scrolling the transcript one item. Non-vim users now have a keyboard
  path into the drill-in for the first time.

## [0.21.0] - 2026-08-19

### Changed

- **Sub-agent streams are vim-navigable, and spawn cards stay one line**
  (plan 0042, the 0039 follow-up). The `ctrl-o` selector is gone — it
  required a vim Normal mode that was unreachable mid-turn, so j/k never
  worked. In its place: with `vim_mode = true`, an empty input and Normal
  mode, `j`/`k` walk a highlighted **transcript cursor** over items and
  `Enter` on a spawn card opens that agent's live stream. `Esc` gets a
  predictable ladder — in Insert it only enters Normal (it never interrupts
  the turn); in Normal it backs out one rung per press: stream → main,
  cursor → follow-tail, then interrupt. A running spawn card no longer
  churns a three-row child tail at tick rate: it stays one calm line
  (`spawn  survey · N calls · Ns · <latest child call>`), with the full call
  list in the drill-in. The band below the input is now a passive per-agent
  summary. With `vim_mode = false` (the default) nothing changes; note the
  drill-in currently has no non-vim path (mouse selection remains out of
  scope).

- **`nix flake check` no longer pays thin-LTO link costs for test binaries**
  (plan 0041). The check derivation's checkPhase compiles ~70 test binaries
  in release mode, so the thin-LTO + `codegen-units = 1` profile v0.16.0
  added for shipped-binary parity turned it into ~28 minutes of link work
  for tests that run in seconds — the critical path of every master push.
  The check build now disables both knobs via `CARGO_PROFILE_RELEASE_*` env
  overrides (measured locally: the full darwin check drops from ~28 to ~3.5
  minutes); the shipped package, `cargo install`, and nixpkgs-style builds
  keep the LTO'd release profile untouched.

## [0.20.0] - 2026-08-19

### Added

- **The status strip is true at session open** (plan 0040). The
  `session/new`/`session/load` reply now carries the at-open reality the
  strip used to leave blank — all additive keys, old clients and servers
  interoperate: `contextTokens` (the engine's estimate of what already
  fills the window, so the strip shows a bare `N% ctx` before the first
  turn — a resumed session's inherited fullness, a fresh session's seed),
  `todos` (a resumed checklist shows immediately instead of after the next
  `todo_write`), `effort` (a resumed session's inherited level — `/effort`
  and `/status` no longer report the config default while the engine runs
  the inherited one), and `previousModel` (when the configured model
  changed since the session last ran, a one-line transcript notice names
  the switch instead of swapping silently; fires on fork too). Usage
  counters and cost still start at zero on resume — only the context gauge
  carries over, and the at-open estimate yields to the real usage line the
  moment a turn completes.
- **Sub-agent streams** (plan 0039). A `spawn` card is no longer opaque for
  its whole lifetime: the child's tool lifecycle is forwarded on the parent
  stream as a new `child_tool` frame (additive — the stream schema version
  stands) carrying the spawn call's `parent_id`, a `phase` of `start`/`done`,
  and `ok` on done frames only. A running spawn card shows its last three
  child calls indented inline with an `… +N earlier` line; a settled one
  collapses to a `· N calls` detail. `hotl attach` shows `↳` child lines and
  headless `-p` prints them to stderr; `-p --json` emits the frames.
- **Agent selector** (plan 0039). Once a turn spawns sub-agents, a selector
  strip appears below the input: `● main` plus one row per spawn. `Ctrl-O`
  focuses it; `↑`/`↓` (and `j`/`k` under vim Normal) move the selection and
  the whole region above the strip swaps to the chosen agent's own stream —
  live, following its tail, scrollable. `Esc` returns to main; any other key
  drops straight back into the prompt while the chosen stream stays up.

### Changed

- **Consecutive same-target tool calls merge into one accumulating card**
  (plan 0039). Four paged reads of one file render
  `✓ read ~/…/app.rs · ×4 · 3s`, not four rows. Merging never crosses another
  transcript item, never touches `spawn` cards, and never absorbs into a
  failed card — a retry after a failure starts fresh, and a merged card with
  any failed call settles ✗.
- **Long paths middle-elide on tool cards** (plan 0039). The display summary
  abbreviates your home directory to `~` and elides the middle of a long path
  so the filename and page details survive the card width. Display only:
  permission asks and ⚑ notices always carry the full verbatim path.

## [0.19.0] - 2026-08-19

### Changed

- **The running tool card's marker is now the braille wanderer from
  `hotl watch`** (plan 0038), replacing the ◐◓◑◒ circle spinner — the same
  organism everywhere hotl shows work. Same 8 fps cadence as before (one
  full wander every 2 s, matching watch's 125 ms twin); finished cards keep
  their `✓`/`✗`/`⛔` markers unchanged.
- **Tool calls have identity end-to-end** (plan 0037). Every tool lifecycle
  event now carries the provider's `tool_use` id (additive `"id"` field on
  `tool_start`/`tool_done`/`tool_denied`/`tool_auto_allowed`/`tool_flagged`
  frames; the stream schema version stands), and the TUI settles each card by
  id instead of "newest card with that name" — a turn that fans out N
  concurrent same-name calls (paged reads of one big file, typically) no
  longer strands N−1 cards on a frozen `0s` spinner while the last card shows
  whichever status arrived last. Every running card's elapsed time now ticks,
  not just the newest, and paged reads name their page:
  `read notes.vtt · from line 2001 · 500 lines` on cards, asks, and ⚑ notices
  alike (whole-file reads render exactly as before).
- **⚑ flag notices coalesce per turn** (plan 0036 follow-up, plan 0037). The
  bypass floor still evaluates and resolves every call, but the notification
  now fires once per distinct (tool, class, path, allowed/refused) decision
  per prompt on every surface at once — six page reads of one outside file
  are one notice and `flags: 1`, not six. A new prompt re-flags, so nothing
  stays buried across a long session, and a flagged refusal is never
  swallowed by an earlier allow-notice on the same file. The strip's `flags`
  chip therefore counts decisions a human can actually review.
- **Identical read-only calls in one batch run once** (plan 0037). Calls in a
  single assistant batch with byte-identical name and input, whose tool is
  read-only and parallel-safe, execute once and every duplicate still gets
  its own result on the wire. Mutating duplicates are exempt and still run
  each time — they are the model's to own and the doom guard's to catch.

## [0.18.0] - 2026-08-18

### Changed

- **Bypass mode no longer prompts — it notifies** (plan 0036). A session in
  the default `bypass` mode never blocks on a permission prompt: the
  protected floor now maps each class to a non-blocking disposition,
  surfaced as a loud ⚑ notice in the transcript (`tool_flagged` on the wire)
  and a running `⚑ flags: N` chip on the console strip. Execute-later writes
  inside the session root, reads outside it, and private-network fetches
  **run with a notice**; writes outside the session root, writes into hotl's
  own config/data dirs, and cloud-metadata fetches are **refused with a
  notice** — mirroring the kernel sandbox, which already lets `bash` read
  outside the tree and denies it writes there. Two prompts survive in
  bypass, deliberately: the MCP/retrieval first-use trust screen (a
  recorded, once-per-binary grant) and `bash` without a live kernel sandbox.
  The `ask`/`dontask`/plan floors are unchanged, deny rules and the plan
  overlay still outrank bypass, and `security-enforced` builds cannot reach
  any of it. `hotl doctor`'s permissions line states the new meaning.
- **Absolute paths under the session root are in-session — in every mode**
  (plan 0036). `read`/`write`/`edit`/`glob`/`grep` re-anchor an absolute
  path that resolves under their root (through the macOS `/var` alias or an
  in-root symlink) instead of classifying it "outside the working
  directory", so a model spelling an in-session path absolutely — as models
  constantly do, e.g. under `~/sources/worktrees/…` in a `~/sources` session
  — no longer trips a false outside-the-workspace prompt. Absolute in-root
  `glob`/`grep` search roots now work too. Containment is still decided on
  the file descriptor, never the name.

## [0.17.0] - 2026-08-17

### Changed

- **Shadow snapshots are now invisible** (plan 0035). The first mutating tool
  call no longer stalls behind an awaited pre-batch snapshot — on a large
  repo that wait was ~60s of `git add` hashing the whole workspace before the
  tool could run, and every later mutating batch paid a further stat walk
  (0033 already detached the post-batch half; this finishes the thought).
  Snapshots now happen at quiet windows — session open, and each mutating
  batch's end — on a dedicated background worker the turn path never waits
  for: dispatch and turn-done latency are independent of repo size and
  snapshotter speed, enforced by a regression test. A capture that raced a
  mutation is committed under a `tainted` label and never restored; the only
  remaining user-visible cost is a bounded (2s) drain at session close.
  `hotl undo` semantics sharpen with the model: it restores the newest
  *clean* snapshot — the agent's last completed checkpoint (batch-end state,
  not dispatch-time state) — refuses when the agent made no mutations that
  session instead of trampling edits that were only yours, explains a locked
  shadow index instead of guessing, and no longer misclaims that files
  created after the snapshot are kept (they are removed; the pre-undo
  checkpoint retains them). `hotl doctor` reports the undo point (ready /
  warming / no agent mutations), and the console strip and `/status` carry an
  `undo` chip off a new additive `undoStatus` field on the prompt reply.
  Snapshots of git workspaces also borrow the workspace's own object store
  (`alternates`) and enable git's many-files levers, shrinking capture cost;
  `core.fsmonitor` was measured to deadlock under the shadow's bare-gitdir
  shape and stays off. Known limit: a backgrounded process (`cmd &`) that
  writes after its batch ends mutates outside any snapshot window — same as
  the old design.

### Added

- **`/goal` — run until a condition is met** (plan 0034). Set a completion
  condition (`/goal all tests pass and the change is committed`); after each
  turn a small fast evaluator (the compaction summarizer's model) judges it
  against the conversation. *Not yet met* and the agent takes another turn
  with the verdict's reason as guidance — with no intermediate turn-done, so
  the console stays in "working", attached surfaces stay parked, and the one
  final result reports the cumulative token spend. *Met* or *impossible* and
  the goal clears with a transcript notice. Bare `/goal` reports condition,
  elapsed time and turns; `/goal clear` ends it early; the status strip shows
  `◎ /goal active · Nm` meanwhile. The evaluator fails open (a timeout,
  garbage verdict, or Esc during the check ends the turn with the goal
  intact — it can never trap the run in a loop), a queued prompt outranks
  the continuation, and there is deliberately no built-in turn cap — bound
  it in the condition text. An active goal survives `hotl resume` (turn
  count and timer restart); an achieved/cleared one never comes back, and a
  fork never inherits one. Headless parity: `hotl -p --goal "<condition>"
  "<prompt>"` runs the whole loop in one invocation, and ACP clients get
  `session/set_goal` plus `goal_changed`/`goal_verdict` updates (additive —
  no schema-version bump).

## [0.16.0] - 2026-08-14

### Changed

- **The client hot path sheds its avoidable milliseconds** (plan 0033). What
  you can see: streamed text now coalesces delta bursts and draws on the
  existing 30 Hz tick instead of paying a full render per delta, the
  transcript re-renders only what actually grew (a long answer no longer
  re-wraps from the top on every delta), and `hotl` paints a live composer
  immediately — session hydration (skills walk, sandbox probe, git
  orientation) runs behind it, a prompt typed during that window fires the
  moment the session opens, and the orientation's git reads run in parallel
  under a 1.5s cap so a wedged repo can't hold the first turn hostage. What
  you can't see: the projection stops deep-copying the whole history on
  every commit (`Arc<Item>` elements), the Anthropic request body serializes
  in one borrowed pass (byte-identical to the old builder, differentially
  tested; the OpenAI dialects keep the old build for now — tracker #81), the
  pre-anchor context estimate is an O(1) running sum instead of a per-char
  walk of the session, the post-batch shadow-git snapshot no longer gates
  the next sample, and prompt admission rides the same ticket pipeline as
  every other commit, so the first request's build-and-send overlaps the
  prompt's fsync instead of waiting behind it (gated off automatically for
  `Sync` sessions, `UserPromptSubmit` hooks, and held steers). Per-phase
  client spans now ride the `-p --json` stream (`ledger_report.phase_deltas`,
  additive) and `scripts/ab-wallclock.sh` prints them — the before/after A/B
  against a pre-0033 binary still needs a live-credential run and is owed.
- **`cargo install hotl` now builds the same optimized binary the published
  artifacts ship** (thin LTO, one codegen unit in the release profile) —
  parity hygiene worth single-digit-% CPU, paid in build time, not runtime.

Open question for a future release (0033 Task 8): the workspace-orientation
item sits at durable index 1 with live `git status` inside it, which keeps a
brand-new session in the same repo from reusing another session's cache
prefix (resumes are unaffected). Moving it after the stable start items
would warm new sessions at the price of prefix-layout churn now.

## [0.15.0] - 2026-08-14

### Changed

- **Sessions spend fewer round trips — and cheaper ones — on the same task.**
  Four levers, all aimed at wall-clock parity with other harnesses on the
  identical model: a bash command that fails on a sandbox write-denial now
  says so in the result, naming `[sandbox].writable` as the remedy instead of
  leaving the model to diagnose a bare "Operation not permitted" (the docs
  carry a ready-to-paste block for the common toolchain caches — `~/.cargo`,
  `~/.npm`, `~/.cache` and friends; the confined-by-default posture is
  unchanged); a successful `edit` echoes the edited region in its new form
  (numbered, ±3 lines, capped at 40) so verifying the splice no longer costs
  a follow-up read; session start hands the model the orientation it used to
  re-derive every time — branch and dirt count, recent commit subjects,
  porcelain status, top-level listing — as one untrusted-enveloped item
  (repo-derived text can never authorize tool use); and the default system
  prompt now says when to fan investigation out to parallel explore agents
  instead of leaving delegation to chance.
- **Compaction digests default to Haiku on catalogued Anthropic models.** An
  unset `fast_model` ran every digest — including the speculative one racing
  the live turn for rate limit — on the main model at full price. Haiku
  sessions keep Haiku, uncatalogued and OpenAI-compat sessions keep the
  session model, and `HOTL_FAST_MODEL` / `[provider] fast_model` still win.

### Added

- **Agent Plugins 1.0.0 is hotl's primary extension package.** One directory
  bundling skills and MCP servers under a `plugin.json` manifest, in the
  portable [Agent Plugins](https://github.com/agentplugins/agent-plugins-spec)
  format — a plugin written for any conformant client loads in hotl
  unchanged. Register packages in `[plugins.sources]` and manage them with
  the new `hotl plugins list/add/update/remove` (git runs only on explicit
  add/update; `add` validates the fresh checkout and prints its reports, so
  a broken plugin is visible at install time; `remove` always preserves the
  plugin's data directory). Plugin skills slot in right after your own flat
  skills — ahead of marketplaces and the Claude roots — and are always also
  addressable as `<plugin>:<skill>`; plugin MCP servers register as
  `<plugin>:<server>` beside `[[mcp]]` entries and pass through the same
  first-use trust screen. Spec conformance (path containment, per-component
  failure isolation, `${PLUGIN_ROOT}`/`${PLUGIN_DATA}` expansion, the
  reserved-variable overlay order) is pinned by a per-checklist-row
  conformance suite. Remote (`streamable-http`/`sse`) server entries are
  validated but skipped as unsupported transports for now. The existing
  marketplace and Claude-cache lanes keep working unchanged.
- **`[[mcp]]` servers can now set `env` and `cwd`.** An ordered
  `env = [["KEY", "value"], …]` overlays the inherited environment (later
  duplicates win) and `cwd` sets the working directory — what plugin servers
  use under the hood, and available to hand-configured servers too.
- **`/cost` shows recent cache health.** A new `cache N% last turn` segment
  reports the last completed turn's read split, overwritten each turn — so a
  cache-bust regression (the single biggest latency multiplier available)
  shows up immediately instead of hiding inside the ever-growing cumulative
  counter.
- **`scripts/ab-wallclock.sh` profiles a `hotl -p` run** — wall-clock, sample
  count, per-sample cache hit %, inter-sample gaps, tool calls, and
  denial-smelling results from the session log. Run it once per binary to A/B
  a change's round-trip behavior.

### Security

- **A server's `env` and `cwd` are part of its trust fingerprint.** A
  configured environment reaches code execution through variables like
  `NODE_OPTIONS`, `PYTHONPATH`, or `LD_PRELOAD`, so both fields now fold
  into the MCP trust key (new `fp3:` scheme) and render on the approval
  screen — shown equals recorded. **Existing MCP trust grants re-screen
  once** after this update; approve the same server again and the new grant
  sticks.

### Fixed

- The shell installer no longer puts `hotl-sbx` — the Windows write-floor
  launcher, a stub that refuses to run everywhere else — on Unix machines. A
  per-target `binaries` override confines it to the Windows archive; the four
  Unix archives now ship `hotl` alone. `hotl update` was never affected (it
  extracts only the `hotl` executable), so an install from an earlier release
  just deletes `~/.cargo/bin/hotl-sbx`.
- Unit tests that spawn scripted child sessions no longer write their logs
  into the real `~/.local/share/hotl/sessions` store — the child store is
  injected, and the test builder points it at a tempdir.

## [0.14.0] - 2026-08-14

### Changed

- **hotl now works noticeably deeper per prompt on the same model.** On the
  default Anthropic models, sessions had been producing fewer agent steps and
  shallower work than other harnesses give the identical model — not one bug
  but a stack of defaults that all leaned toward stopping early. All of them
  flipped: the default system prompt now carries the persistence, tool-choice,
  todo-discipline, and verify-before-done guidance Opus-class models are tuned
  to expect (your `~/.config/hotl/system-prompt.md` override still wins);
  unconfigured sessions on catalogued Anthropic models with effort support run
  at `xhigh` (Haiku and every uncatalogued model keep the provider default,
  and `/effort`/`HOTL_EFFORT`/`[provider] effort` still override); the
  context-fullness percentage is no longer broadcast to the model each sample
  (it measurably induces premature wrap-up — opt back in with `[context]
  show_used_pct = true`); the per-sample output cap doubled to 64K tokens and
  became configurable (`[provider] max_tokens` / `HOTL_MAX_TOKENS`, always
  clamped to the model's catalogued maximum); and tool descriptions steer
  proactively instead of listing caps, with the shrinking `<retry
  attempts_left>` countdown on failed tools replaced by a single last-chance
  hint. Each lever reverts independently without rebuilding if you preferred
  the old behavior.
- **A bare `/effort` (and `/status`) now reports the effort the session
  actually runs at** — `effort xhigh (default)` when the seeded default
  governs — instead of the word "default". Note the asymmetry `/effort
  default` creates on purpose: clearing selects the *provider's* own default
  (`high` on Anthropic today), not the `xhigh` session default, and the clear
  notice says so.

### Added

- **The model now knows where it is running.** A byte-stable `<env platform
  arch is_git_repo model date/>` block rides first in session-start context,
  so the model can pick GNU vs BSD flag spellings, reach for git only where
  there is a repo, and date-stamp what it writes — facts that previously
  never crossed the wire.
- **A third provider dialect: `HOTL_MODEL=openai-responses/<model>` speaks
  the OpenAI Responses API.** OpenAI's current reasoning models refuse
  `reasoning_effort` next to function tools on `/v1/chat/completions`
  ("Please use /v1/responses instead"), and every hotl request carries tools
  — so setting an effort level on them was a dead end. The new dialect fixes
  exactly that: it reuses the `openai/` door's configuration untouched
  (`OPENAI_API_KEY`, `HOTL_OPENAI_BASE_URL`, the api-key helper, both auth
  modes), maps all five effort rungs 1:1, streams reasoning summaries live
  as thinking, and replays encrypted reasoning items verbatim so multi-step
  tool loops hold with `store: false` on every request — nothing is kept
  server-side. `openai/` stays the documented door for every
  OpenAI-compatible endpoint, and the one 400 the new dialect fixes now
  carries a hint naming `HOTL_MODEL=openai-responses/<model>`. Reasoning
  items never leak across dialects: the other two providers drop them from
  replayed history, exactly as signed Claude thinking never crosses the
  other way.

### Fixed

- **A response truncated at the output-token cap is no longer silently
  accepted as the answer.** The turn loop now recognizes the truncation stop
  reason: complete tool calls still run, otherwise the model is told it was
  cut off and asked to continue (bounded at three continues per prompt,
  surviving compaction folds); a truncated trailing thinking block is pruned
  before it can poison the next request. Server-side `pause_turn` similarly
  resumes instead of ending the turn.
- **Legitimate polling no longer trips the doom-loop brake.** Three identical
  tool calls only end the turn when their results were also identical — "same
  call, same answer, no progress". Repeating a status check whose output
  keeps changing is now recognized as progress; a genuine no-progress loop
  still stops, at most one round-trip later than before.
- **The OpenAI-compatible dialect no longer sends `reasoning_effort` values
  real servers reject** — `xhigh`/`max` clamp to `high` on that wire (the
  `openai-responses/` dialect keeps all five rungs).
- **Quitting no longer needs a second ctrl-c after a bash descendant escaped
  its process group.** A command whose descendant left the process group (a
  daemonizing tool: gpg-agent, an ssh ControlMaster, sccache, …) keeps the
  merged output pipe open, which parks the drain thread on tokio's blocking
  pool for the rest of the session — an accepted trade. What was not accepted:
  dropping the runtime on exit waited on that thread *forever*, after the
  terminal guard had already restored the screen, so ctrl-c looked like it quit
  while the process sat there until a second ctrl-c (a real SIGINT once raw
  mode is off) killed it. Runtime shutdown is now bounded (500ms grace);
  pending async tasks still drop and flush, only stuck blocking threads are
  abandoned on the way out.

## [0.13.0] - 2026-08-11

### Changed

- **The activity snake rears up to glance between travels.** While a turn is
  working, the status-strip snake now swims one way for ten seconds, springs its
  head up in the middle to glance right then left, swims back, and glances in the
  inverse order — a cycle that restarts at the start of each working turn. It is
  driven by a new per-turn work-tick clock that advances across the
  thinking/writing/tool sub-phases and pauses while a prompt is blocked, so every
  frame stays a pure function of the tick count and remains golden-testable.

### Fixed

- **A turn that crashed mid-batch bricked every later resume.** A turn that died
  after committing its `tool_use` calls but before their results left an
  unanswered assistant batch in the log; on resume the provider rejected the
  request with HTTP 400 (`tool_calls must be followed by tool messages`), and
  because the log is append-only it failed on *every* resume forever — the old
  repair only closed the tail, so a prompt typed after resume stranded the
  dangling call mid-history. Resume now synthesizes an error result for every
  unanswered batch, in memory only (the log is never rewritten) and idempotently.
  Two UI companions land with it: an outright turn failure renders as a loud
  `Error` item (blocked color, ✗) instead of a muted notice, and a requested
  `/<skill>` that finishes a turn without ever loading now warns.

- **A dropped image path with spaces in the filename is recognized again.** A
  terminal that delivers a drag-and-drop as a bracketed paste (iTerm2, tmux, and
  others) sends the path with literal spaces, not shell-escaped ones, so a name
  like `Screenshot 2026-08-10 at 11.52.46 AM.png` failed the path-shape gate and
  was inserted as plain text instead of compacting to an `[Image #N]` token.
  Literal interior spaces are kept now; a space immediately before a `/` still
  keeps a multi-path paste (`/a/b.png /a/c.png`) literal.

- **Windows: a worktree-isolated child could not write to its own floor.**
  fsguard's NT-namespace `open_root` built a backslash-only `\??\<path>`, but
  `git rev-parse --show-toplevel` reports forward slashes, so every
  worktree-isolated child write failed with `ERROR_PATH_NOT_FOUND`. Separators
  are normalized before the NT prefix now. Surfaced while repairing the seven
  harness tests that never passed on the Windows leg — backslashes escaping in a
  TOML hook `command`, `core.autocrlf` rewriting seeded worktrees, an exclusive
  log write handle blocking an mtime backdate, and separator-keyed assertions.

- **The release gate now covers the Windows suite.** `wait-for-ci.sh` checks a
  named allowlist of jobs rather than CI's overall conclusion, and
  `harness-windows` — added to `ci.yml` after the gate's `REQUIRED` set was
  written — was missing from it, which is how v0.12.0 published to crates.io with
  the Windows suite red. It is in `REQUIRED` now. Maintainer tooling; no change to
  installed behavior.

## [0.12.0] - 2026-08-11

### Added

- **A reasoning-effort ladder.** One provider-neutral set of rungs —
  `low | medium | high | xhigh | max` — that each dialect spells its own way:
  `output_config.effort` on Anthropic, a flattened top-level `reasoning_effort`
  on OpenAI-compatible endpoints. Four surfaces set it: `[provider] effort` in
  `config.toml`, `HOTL_EFFORT`, an `effort:` line in an agent def (which
  replaces the parent's for that child only), and `/effort` in the console —
  the last recorded durably, so `hotl resume` keeps it. ACP clients get
  `session/set_effort`, whose change is broadcast to every attached surface.

  A model that accepts fewer rungs **clamps to its nearest one** rather than
  erroring, and ties clamp downward, toward the cheaper rung. A model with no
  effort support (`claude-haiku-4-5` today) gets no field; a model hotl does not
  recognize is never refused one, because hotl allowlists no model names.
  Compaction is pinned off regardless of the session's setting.

  **An unconfigured session's requests are unchanged, byte for byte.** Unset
  emits no field on either wire — no warm prompt cache invalidated on upgrade,
  and no unknown key sent to a local server that might reject it. `thinking`
  stays its own independent off-switch.

- **A provider-neutral endpoint env var: `HOTL_PROVIDER_BASE_URL`.** It mirrors
  `[provider].base_url` and pairs with `HOTL_PROVIDER_AUTH`, so the endpoint knob
  no longer names a vendor. The vendor-specific `HOTL_OPENAI_BASE_URL` and
  `HOTL_ANTHROPIC_BASE_URL` remain honored as legacy aliases and still win when
  both are set (specific beats general), so nothing breaks. The
  `auth = "subscription"` "requires base_url" error now names the neutral var.

- **Native Windows builds, runs, and is tested.** The whole workspace compiles
  for `x86_64-pc-windows-msvc` with no warnings, and the harness suite runs on
  `windows-latest` in CI. The file tools, the session server, the process
  reaper, `hotl bg`/`attach`, and the `bash` tool all work.

  It is **not yet a confined platform**. The `win-writerestricted` write floor
  is implemented but has never been executed on real hardware, so `probe()`
  reports `Unavailable` and native Windows behaves exactly like an old Linux
  kernel: every exec individually human-gated, `UNSANDBOXED` in the ask, no
  allow-rule persistence. WSL2 remains the confined Windows path. See
  `docs/SECURITY.md` for what the designed floor can and cannot express — in
  particular that the read carve is **absent** there rather than degraded.

- **`hotl-platform` grew capability traits**, one adapter per platform:
  `PrivateFs`, `KnownPaths`, `Entropy`, `DirHandle`, `ProcessControl`, `Ipc`,
  `ConsoleControl`. Statically dispatched, so nothing lands on the hot path of
  a bash call. `ARCHITECTURE.md`'s claim that core crates sit behind platform
  traits is now most of the way to true.

- **The `bash` tool resolves a POSIX shell, or leaves the registry.** With no
  `sh` on Windows the tool is absent and the model is told why, rather than
  being handed `cmd` or PowerShell — neither of whose grammar the deny rules
  can analyze, so a rule would silently stop applying.

### Fixed

- **A deny path rule now matches case-insensitively where the filesystem
  does.** `deny_path_matches` compared bytes while its two siblings folded
  case, so on default APFS — and on NTFS — `~/.SSH/id_rsa` walked straight
  past a `~/.ssh` deny rule. The rule matched a spelling rather than a file.
  Linux behavior is unchanged.

- **The file tools refuse filenames Windows resolves differently from every
  path matcher**: alternate data streams (`AGENTS.md:evil`), trailing dots and
  spaces, and reserved device names (`CON`, `NUL`, `COM1`). Refused on
  **create** as well as read, and on every platform — these are names where
  Win32 opens one file while a deny rule, a glob and the write classifier all
  match another.

## [0.11.0] - 2026-08-10

### Added

- **`/context` — what is filling the context window, by source.** A twelve-row
  breakdown in the scrollback: system prompt, tool schemas, skills roster,
  agents roster, project instructions, memory, todos, folded history, messages,
  tool results, harness injections, images — plus free space, a per-row meter
  and two totals. Every item in the window lands in exactly one row and the
  rows sum to the estimate, so nothing is dropped or double-counted (images in
  particular are lifted out of their owning message rather than billed twice).

  Both totals are shown and labelled: `reported` is the provider's exact figure
  for the last turn, `estimated` is hotl's own per-item accounting — the same
  ruler that decides when to fold history, which deliberately overcounts. Free
  space is computed from whichever is larger, so the report may understate your
  remaining room and never overstates it. The gap between the two lines is the
  overcount margin, visible for the first time.

  Shape carries the grouping (`▣` stable prefix, `◆` session preamble, `▪`
  conversation, `▫` free space) so the table reads on a monochrome terminal;
  color separates rows *within* a group and is derived from the theme palette,
  never hardcoded. Free space turns to the `blocked` slot below 15%.

  It is a read — no log entry, no projection advance — so unlike `/reload` it
  is safe to run mid-turn. Over `hotl acp` it is `session/context`: a thin
  `{"ok": true}` ack plus a `context_report` `session/update` broadcast, so
  every attached surface gets the report. Additive: the update schema version
  is unchanged.

- **The model config resolved to is now on the summary line**, on both
  surfaces: the TUI's idle strip (`⠐⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠂ claude-opus-5 · 120 in · 45
  out · 0% ctx`) and the per-turn footer headless runs print (`[claude-opus-5
  · in 120 out 45 cache-read 0]`). A model comes from `config.toml`,
  `HOTL_MODEL` or a flag, and until now the only way to see which one won was
  `/status`. The `provider/` prefix is trimmed for width; a mid-session
  fallback re-seeds the strip, so the name shown is the model the next turn
  will use.

### Changed

- **The activity strip is a braille snake now, at 30fps, gradient-lit from the
  theme.** The loop motif (`╭─╮╰─╯` and friends, 8 frames/sec) is gone. In its
  place a snake swims a fixed wave across 12 cells — two dots thick at the
  head, thinning to one at the tail, advancing one sub-column per tick, so it
  crosses the strip in about four fifths of a second. At rest it lies flat
  (`⠐⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠂`), which is the old resting line in the new alphabet.

  Phase is now carried by **color rather than shape**: one motion everywhere,
  lit by a two-slot gradient the theme owns. Idle rests on `faint → idle`,
  thinking climbs `faint → accent`, writing runs `accent → ink`, a tool warms
  `accent → active`, and anything waiting on you lands on `faint → blocked`.
  Every endpoint is a palette slot, so a preset or a single-slot override in
  `[theme]` recolors the animation along with everything else.

  Phases that are not running a turn show the **resting** shape rather than a
  frozen frame of the animation: idle still schedules no wakeups at all, and a
  permission prompt that kept moving would read as progress when the point is
  that nothing happens until you answer.

  Every frame is integer arithmetic on the tick count — no floats — so the
  animation is bit-identical on every platform and its frames can be pinned in
  tests. The rate lives in one place (`hotl_tui::anim::TICK_HZ`); the ticker
  interval and both elapsed-seconds displays derive from it.

- **The running-tool card's spinner is pinned to 8fps.** It used to be indexed
  by the raw tick, so raising the strip to 30fps would have spun this 4-frame
  glyph seven times a second — a strobe. It keeps the rate it always had.

- **The transcript is wrapped once per change instead of once per frame.**
  Wrapping the session is the most expensive thing the view does, and at 30fps
  it was being redone 30 times a second so an animation could move. Rows are
  now memoized per item, keyed by a hash of what actually reaches the screen,
  and re-wrapped only for items that changed — during a turn that is exactly
  one: the assistant text growing, or the tool card ticking. Scrolling reuses
  the rows it already has; a resize, a density change, `ctrl-t`, or a new theme
  drops the memo wholesale. Measured on a 601-item / 326KB session: 1.99ms →
  0.16ms per frame.

## [0.10.0] - 2026-08-10

### Added

- **`egress = "allowlist"` is usable now: it starts with a list, and a blocked
  host asks instead of 403ing.** Two things kept anyone from turning egress
  restriction on. The list started empty, so the first ten minutes of a real
  session were a wall of failures; and a blocked host produced a flat 403 whose
  only recourse was to stop the session, edit `config.toml`, restart, and
  re-prompt. Both are fixed. The default is unchanged — egress is still `open`
  — but the restricted mode is now something you could plausibly live in.

  **An allowlist starts from a curated list** of 19 exact hosts: the package
  registries (crates.io, npm, PyPI, Go, RubyGems), their CDNs, and the git
  forges a build reaches without anyone deciding to reach them. Your `allow`
  entries are added to it; `defaults = false` under `[network]` drops it.
  `hotl doctor` now prints the egress posture and the effective list split by
  source, and `configuration.md` enumerates the starter list inline — a default
  nobody can enumerate is a default nobody can audit, which is also why every
  entry is an exact host and a test refuses wildcards there.

  It is **not** an anti-exfiltration control and does not claim to be. It
  bounds accidents and drive-by fetches. `github.com` is on it and is
  bidirectional: a gist push leaves through it.

  **A host outside the list now prompts** on the console TUI, `hotl attach`,
  and ACP (`session/request_egress`): `y` allows it for the session, `n` denies
  it for the session. Both stick, symmetrically — remembering the deny is what
  stops a retrying command from using you as a rate limiter. Neither writes
  `config.toml`; a permanent grant stays a deliberate edit, and the prompt
  prints the line to paste. One `y` covers every connection to that host for
  the session, which is a larger grant than one prompt suggests.

  **The prompt is deliberately rare, and that is the security property.** A
  prompt you clear reflexively is not a control. So the ask does not fire for a
  host you were already shown: approve `curl https://docs.example.com/x` and
  the connection it opens does not ask again. What still asks is the surprise —
  a redirect, a CDN, a transitive dep, or a host that only appeared because an
  `[[allow]]` rule approved the command without showing it to you. *A rule is
  not a human*, so a rule-approved `curl` to an unlisted host still prompts.
  Two sharp edges: a URL carrying userinfo (`https://good.com@evil.com/`) shows
  you nothing, because your eye lands on one host while the connection goes to
  another; and editing a command at the ask makes its summary stale, so it
  shows nothing either.

  Everything that is not a live human `y` refuses. Headless (`-p`, `--schema`)
  never installs the prompt at all, so it denies by construction rather than by
  a flag; sub-agents deny with a message their model can act on; a cancelled
  turn, a two-minute deadline, a malformed reply, a dropped event all refuse. A
  deadline records nothing — a timeout is not a decision, so the next attempt
  asks again. `egress = "off"` has no prompt and cannot: the kernel refuses the
  connection with no proxy in the path to intercept. The 403 body an existing
  deployment sees is byte-for-byte what it was.

  `web_fetch`/`web_search` share the same session decision table as bash's
  proxy, so one answer covers both. Full threat model and limits:
  [SECURITY.md](docs/SECURITY.md) §Network egress.

- **Per-sub-agent worktree isolation: `isolation: worktree`.** An isolated
  sub-agent works in its own `git worktree` instead of your working
  directory, and its changes are applied back when it finishes. Turn it on
  per def (`isolation: worktree` in `agents/*.md` frontmatter — a field that
  has parsed and been ignored since M4) or for every mutating child
  (`[agents] isolation = "worktree"`). The def's own setting wins; read-only
  defs like `explore` are never isolated.

  **Isolated children run in parallel.** Two mutating children sharing one
  working tree would corrupt each other, so hotl has serialized them for a
  child's entire lifetime. Worktrees make that collision physically
  impossible, so isolated children now run at the full `[concurrency].agents`
  width and take a lock only for the duration of one `git apply`. A mutating
  child *without* a worktree is serialized exactly as before.

  Three things worth knowing before turning it on:

  - The child starts from a copy of your **current working tree** —
    uncommitted and untracked files included, so it reads what you are
    actually looking at rather than the last commit. **Gitignored files are
    not copied**: that is what keeps `target/` free, and it also means a
    child cannot read your `.env` and a child that builds pays a cold build.
  - Its changes are applied **whole or not at all**, and **never staged**.
    On conflict nothing is written, and the child's worktree is left in place
    with its path and diff reported — its work is never destroyed. Two
    isolated children can also conflict with each other; the second to finish
    loses and reports.
  - Isolation confines the **file tools**, not `bash`. hotl's kernel write
    floor is process-wide, so a child's `bash` can `cd ..` and write to your
    tree. This is isolation against accidental collision, not containment of
    a hostile child.

  Without git — or in a directory that is not a git worktree — the child runs
  in your working directory as before and the `spawn` result says so.

### Changed

- **A `[[deny]]` rule over a path now also denies the read to shell commands.
  Tightening, opt-in by writing the rule.** A path deny governed only hotl's own
  file tools: it stopped `read {"path": "/Volumes/secrets/k"}` and did nothing
  at all about `bash {"command": "cat /Volumes/secrets/k"}`. You wrote down an
  intent and half of it was enforced. A deny rule naming an existing directory
  by an **absolute** or **`~/`-rooted** `path_prefix` is now projected onto the
  kernel read-deny as a third tier, alongside hotl's own dirs and the credential
  class. It is unliftable — a deny is a "never" in-process, and `s` at a bash
  ask lifts only the credential tier.

  Projection is conservative and says what it skipped. A **floating relative**
  prefix (`.ssh/`, which matches at any depth) has no kernel expression, and
  neither does a command-subject rule (`bash prefix = "curl "`); both are still
  enforced in full in-process, and `hotl doctor` lists them under
  `not reaching shell commands` with the form to write instead. A path inside a
  write root cannot be denied at all (Landlock unions rights across ancestors)
  and is dropped with a warning rather than reported as live.
  `path_prefix = "/"` and `""` are refused at the kernel, each with its own
  message. `[[allow]]` rules move the kernel floor in neither direction.

  `hotl doctor` grows a `containment` section naming what put each denied path
  there — built-in, hotl default, or the rule text itself.

- **`~/` in `path_prefix` now expands on the deny side. Tightening.**
  `path_prefix = "~/.ssh"` matched only a literal `~/…` tool input, so it missed
  `/Users/you/.ssh/id_ed25519` — the form a model actually writes. It expands
  against `$HOME` and anchors at the root; the literal form keeps matching too.

- **`~/` in `path_prefix` also expands on the allow side. Loosening.** An
  `[[allow]]` rule with `path_prefix = "~/x"` auto-approved nothing before;
  it now auto-approves writes under `$HOME/x`. That is plainly what the rule was
  written to mean, and the alternative ships a config language where the same
  syntax works in one section and silently fails in the other — but it is an
  auto-approval that did not exist, in the tier that skips the human. Check any
  `~/`-rooted allow rule you already have.

- **The kernel sandbox denies a fixed set of reads. Default on, behavior
  change.** The floor confined writes; reads were wholly open, which left two
  live holes. The session token under the data dir is mode 0600 in a 0700
  directory — but a sandboxed `bash` runs as the *same uid*, so DAC does not
  stop it, and reading that token lets a command drive hotl's own control
  socket, which is a complete bypass of the permission gate. And `~/.ssh` /
  `~/.aws` were readable with egress open by default.

  Two tiers are now denied to every sandboxed child — the `bash` tool,
  `grep`'s ripgrep, post-edit diagnostics, and shell hooks alike. Three of
  those four have no y/N prompt, which is why the config lever below exists
  and is not merely a convenience.

  - **Tier A — hotl's config dir and data dir. Never liftable**, by config or
    by prompt. The `read`, `write` and `edit` tools refuse those paths
    outright too, in every mode, on the resolved target — a kernel rule cannot
    reach in-process tools, and an `AskProtected` a human can approve is an
    approval of the gate's own removal. The cost is deliberate: the agent
    cannot read your `config.toml` for you either.
  - **Tier B — `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, and
    `.netrc` / `.npmrc` / `.pypirc` / `.dockercfg`.** Sourced from the same
    constant as the execute-later *write* classification, so the read set and
    the write set cannot drift.

  **Agent-run `git push` is unaffected when your keys are in `ssh-agent`** —
  the profile deliberately keeps the agent socket reachable, and `ssh` never
  opens a key file in that case. It *does* break with no agent loaded, no
  cached cloud session, or a private-registry `npm install`. Two ways out:
  `[sandbox].readable = ["~/.aws"]` is standing (it reaches hooks and
  diagnostics, and needs a session restart), or press `s` instead of `y` at a
  `bash` ask to lift Tier B for **that one command only** — scoped around the
  single tool call, and unreachable headless or from a sub-agent.

  **Contents are denied, not existence:** `ls ~` and `ls -la ~` keep working.
  macOS denies `file-read-data` rather than `file-read*`, because denying
  metadata breaks `ls -la` (it stats every child). Landlock has no sub-path
  carve-out and its rights union across ancestors, so the denial is expressed
  by not granting read on any ancestor and re-granting every sibling. One
  measured asymmetry, documented rather than papered over: `ls ~/.ssh` still
  lists filenames on Linux where macOS hides them. File contents are denied on
  both.

  The startup probe now tests the carve in the same spawn it already used for
  the write test — one child per process, still. A host that confines writes
  but cannot narrow reads stays `Enforced` and is labeled `reads:open`;
  demoting it would revoke `bash` auto-approval for a restriction nobody
  opted into. `hotl doctor` prints the resolved deny set and the verdict.

  **Still not covered, and the docs say so:** secrets *inside* the working
  tree (`.env`), which cannot be carved without breaking the agent's job; MCP
  servers and `api_key_helper`, both spawned outside this floor; and your own
  shell, which is never confined. Egress is still open by default. This is
  confinement, not exfiltration prevention.

- **`hotl doctor` reports the read carve** — the resolved Tier A/Tier B paths,
  whether the probe certified it, and any directory the carve could not open
  (fail-closed, but worth naming).

- **Releases are gated on green CI for the exact commit being tagged.**
  `scripts/release.sh` now pushes the release commit, waits for CI, and only
  then creates the tag; `publish.yml` re-checks the same evidence before
  publishing. There is no override — no flag or env var tags without green CI,
  so a red build cannot reach crates.io, the GitHub Release, or the installer.
  `scripts/release.sh --tag-only` finishes a release whose CI went red on the
  first attempt. Maintainer tooling — no change to installed behavior.

### Fixed

- **A `[[deny]]` rule in `config.toml` never loaded at all. Tightening.** Only
  the `[[allow]]` section was lifted out of `config.toml` before the rules were
  parsed, so every user-written `[[deny]]` was dropped on the floor — it governed
  nothing, and said nothing about it. Only `/etc/hotl/preapproved.toml` could
  deny. Both sections load now, which means a deny rule already sitting in your
  config starts refusing what it always said it would.

- **`Rules::lint` had no caller.** It reports rules that can never match — an
  unknown key from a typo, a rule with no predicate, an allow rule over a tool
  with no declared subject — and nothing printed it, so a silently dead
  permission rule stayed silent. Startup and `hotl doctor` both print it now,
  along with the kernel-reach notes above.

- **The loop ledger's first phase stamp could be silently overwritten.**
  `now_nanos` reads elapsed time from an epoch initialized on its own first
  call, so the first caller in a process read `0` — which `stamp` and `width`
  both use to mean "never stamped". A real reading is now floored at 1ns, so
  `0` is only ever the sentinel. Visible as a ~1-in-5 flaky
  `first_stamp_wins`; in a real session it could drop the earliest phase
  boundary from a profile.
- **The `nix (macos-latest)` CI leg is green again.** Its darwin skip list had
  fallen behind the code by three tests that need a subprocess to run through
  the sandbox floor — impossible inside nix's own Seatbelt builder. Red since
  v0.8.0.

## [0.9.1] - 2026-07-30

### Added

- **`read` and `edit` gained a `minified` mode: a token-stream view of source
  code, and edits that match against it without ever writing it to disk.**
  Reading source is usually an agent's largest token expense, and much of a
  source file is typography — indentation, blank lines, alignment. `read` with
  `minified: true` parses the file with a tree-sitter grammar and re-joins its
  leaf tokens with the smallest separators that preserve meaning.

  Measured on hotl's own source: **20–26% fewer bytes with comments kept,
  44–59% with them stripped.** Comment-light or small files save less (10–18%
  kept). It is not a uniform win, so every minified read carries a trailer
  reporting the real figure for that file rather than a headline. Two honesty
  notes, stated in the docs as well: these are *byte* savings run through
  hotl's flat ~3 chars/token estimator, and a real tokenizer encodes a
  newline-plus-indent run as roughly one token — so the token saving is
  smaller. A JSX-heavy `.tsx` saves only on its non-JSX portion, because JSX
  whitespace is renderer-visible and is copied through untouched.

  Languages: Rust, Go, Python, JavaScript, TypeScript, TSX/JSX. Anything else
  serves the plain view.

  **`keep_comments` defaults to `true`**, because comments are meaning and
  stripping them is the lossy mode. Set `[minify] keep_comments = false` for
  the larger saving and accept that the model reads code with the *why*
  removed.

  This is not whitespace-stripping. Some languages are whitespace-*sensitive*:
  Python's indentation is syntax, and Go and JS/TS insert implicit semicolons
  at line breaks. So Python keeps one logical line per line with indentation
  renormalized to one space per level, and Go and JS/TS get explicit `;` at the
  statement boundaries where the source relied on automatic insertion — read
  from the parse tree, not guessed from a lexical trigger table, because
  `let a = b\n(c)` is one call expression while `a\n++b` is two statements and
  the token pair at the line break is identical in both. Every view is then
  re-parsed *and* its named-node structure compared against the source's; a
  mismatch is a refusal, not a warning. That check is the load-bearing one: a
  bare re-parse passes on output that means something else.

  **Every failure serves the plain view with a note saying why** — no grammar
  for the extension, a file that does not parse, a view over the 200KB cap,
  `enable = false`. The feature can cost you savings; it cannot cost you
  access. The note is as important as the fallback: it is how a stale grammar
  becomes diagnosable from the transcript instead of just producing zero
  savings forever.

  `offset`/`limit` are **refused** in minified mode rather than reinterpreted.
  They are raw-file line numbers, and the minified view has no lines the model
  can count, so paging in that coordinate system would ask the model to name
  positions it cannot see. The error names the plain read.

  **Editing.** Text quoted from a minified read will not match a plain `edit` —
  the whitespace differs. Pass `minified: true` there too: `old_string` is
  matched in the minified view, the match is projected back to exact source
  byte offsets, and only those bytes are replaced. **The file on disk keeps all
  its comments, indentation, and formatting; it is never written in minified
  form.** What makes that safe rather than clever is the position map's
  invariant — a segment's minified bytes are a verbatim copy of its source
  bytes, so the projection is arithmetic. Matching is exact and must be unique
  in that view (the domain is already whitespace-normalized, so tolerant
  matching would only blur uniqueness). Two guards refuse rather than risk the
  file: a multi-line `new_string` in Python, which would land at a source
  column the view never showed, and any splice that would leave the file no
  longer parsing — checked *before* the write, so nothing is written.

  One caveat: `new_string` lands in the file in the spelling you wrote it, so a
  minified-style replacement stays minified-style in that one spot. `cargo fmt`
  heals Rust at commit time.

  Configuration is one section, both keys defaulting on:

  ```toml
  [minify]
  # enable = true          # false makes minified:true serve the plain view
  # keep_comments = true   # false strips comments (lossy)
  ```

  **Build footprint.** The tree-sitter grammars compile C, which the workspace
  had avoided on purpose. They sit behind a default-on `minify` cargo feature,
  so `cargo install hotl --no-default-features` is still a pure-Rust build with
  no C toolchain required; in that build the `minified` argument is not
  advertised in the tool schema at all, so the model never sees an option the
  binary cannot honor.

## [0.9.0] - 2026-07-29

### Changed

- **Plan mode is an overlay, not a fourth mode.** Plan meant "pure reads
  only": every tool that wasn't `read`/`glob`/`grep` was denied outright, and
  nothing could widen it — plan's block sat above the allow tiers on purpose.
  That made it useless for the thing it should be best at. An agent asked to
  *plan* a change couldn't reach an issue tracker, fetch a doc page, or run
  `git log` to work out what to propose.

  Permissions now have two independent axes. The **mode** (`ask` | `bypass` |
  `dontask`) decides how a call is handled; **plan** decides what posture the
  session is in. Plan's entire permission effect is to put `write` and `edit`
  on the same footing as a protected path — always ask, never auto, not even
  via an `[[allow]]` rule. Every other tool takes the mode untouched:

  | | `ask` | `bypass` | `dontask` |
  |---|---|---|---|
  | **plan off** | prompt per mutating call | run without prompting | allow-rule or refuse |
  | **plan on** | same as `ask` | shell and network run freely, **file edits stop and ask** | **file edits refused** |

  Internally this needed no new mechanism. `Rules::evaluate` already had a
  tier meaning "always ask, never auto" that sits above the allow rules — the
  protected-path floor. Plan is that tier applied to two more tools, selected
  by a new `Tool::edits_files`. `read_only()` is untouched, so `dontask` and
  `ToolScope::ReadOnly` sub-agents behave exactly as before.

  Turning it on: `/plan` (or `/plan on|off`), the new `--plan` flag,
  `[permissions] plan = true`, `HOTL_PLAN=1`, or `session/set_plan` over ACP.
  The toggle is durable in its own `plan_set` log entry, independent of
  `mode_set`, so `hotl resume` restores both axes. The TUI badge carries both:
  `plan · bypass`, in the accent color.

  **Plan is a posture, not an enforcement boundary, and the docs now say so.**
  Because `bash` follows the mode, a shell redirect (`printf … > src/main.rs`)
  changes a file without ever touching the `write` tool. What plan buys is
  that the agent's *natural* mutation path stops for a human, and that a shell
  doing it instead is conspicuous in the transcript. The previous claim that
  `hotl -p --plan` "can't mutate anything, sandbox or no sandbox" is gone from
  `SECURITY.md` and `permissions-and-sandbox.md`. The unattended can't-mutate
  posture is `dontask` with no allow-rules.

- **`auto` is renamed `bypass`.** It is the mode that bypasses the gate, and
  that is a trust decision rather than a convenience — the old name read like
  the latter. `hotl setup` now writes `mode = "bypass"`, and `hotl doctor`,
  the TUI badge, `/status`, the ACP frames, and the auto-allow rule string
  (`permissions.mode=bypass`) all follow.

### Migration

Nothing to do for most users; both old spellings keep working.

- `mode = "auto"` still parses, permanently, in `config.toml`,
  `HOTL_PERMISSIONS`, ACP `session/set_mode`, and session logs. It resolves to
  `bypass`. Only the canonical output changed — new logs say `bypass`.
- `mode = "plan"` turns the overlay on and leaves the mode at your configured
  default, rather than failing closed as a typo would. This applies to
  `config.toml`, `HOTL_PERMISSIONS`, ACP, and replayed session logs alike.
- **A session logged as `plan` gains the shell and the network on its next
  `hotl resume`**, because the mode axis falls back to your default (`bypass`
  out of the box). This is the intended change, but it is the one behavior
  shift that arrives without you asking for it.
- `/mode plan` now points you at `/plan` instead of switching modes.
- ACP clients: `session/new`, `session/load`, `initialize`, and
  `session/reload_config` gained `plan` / `defaultPlan` fields, and a new
  `plan_changed` notification joins `mode_changed`. All additive, so
  `UPDATE_SCHEMA_VERSION` stands. A client still sending
  `set_mode {"mode": "plan"}` is routed to the overlay and acked, not errored.

### Fixed

- **`--plan` now exists.** `permissions-and-sandbox.md` had advertised
  `hotl -p --plan "audit X"` since the flag was documented, while `parse_args`
  rejected it with exit 2. It works now, interactively and headless.
- **`dontask` is no longer described as "the `-p`/CI posture".** Five doc
  locations said so; headless `-p` actually resolves to the configured
  default, and being headless only changes what an *ask* does (it denies).
  The prose is corrected rather than the behavior — changing `-p`'s default
  mode is a separate decision, deliberately not taken here.
- **`recall` is no longer listed as a plan-mode read-only tool.**
  `permissions-and-sandbox.md` named it alongside `read`/`glob`/`grep`, but a
  recall backend can spawn an arbitrary configured program, and a test has
  asserted `read_only() == false` for it since it left that class.
- **`scripts/release.sh` now bumps `llms.txt`.** Its version line was two
  releases stale (0.6.2) because nothing kept it in step.

## [0.8.0] - 2026-07-29

### Added

- **`hotl mcp`.** Nothing outside a live turn could say which MCP servers were
  configured, whether they were trusted, or what fingerprint the approval
  screen would show; a broken server was discoverable only mid-turn, and a
  grant could only be revoked by hand-editing `trust.toml`. `hotl mcp list`
  gives the roster with a trust state per server — trusted, screens on first
  use, unreadable binary, or session-only (a workspace script, never persisted
  by design). `show` prints the exact screen text without starting anything,
  `test` starts a server and lists its tools, `untrust` revokes.

  The command is read-mostly on purpose. `add` **prints** a `[[mcp]]` block to
  paste rather than writing `config.toml`: a CLI that edited config would be a
  path `bash -c 'hotl mcp add …'` could take, and hotl's bash analysis reads
  redirects, `tee`, and `dd` — not a program that writes config as a side
  effect. And there is no verb that *grants* trust, because that would be the
  "always allow" the permission model omits everywhere else. `untrust` is the
  one mutation, since revocation only ever reduces privilege; `test` screens
  with the same fingerprint text, refuses without a TTY, and records nothing.

- **`hotl doctor` reports MCP trust.** How many servers are configured and how
  many the gate will screen, a warning per server whose binary cannot be read,
  and a warning per grant whose server has left the config. This is also where
  `trust.toml`'s parse warnings finally surface — `load_reporting` was built to
  produce them, but the registry loads the store with `load`, which drops them,
  so a corrupt `trust.toml` previously showed up only as an unexplained wave of
  re-prompts.

- **`/reload` — pick up `config.toml` changes mid-session.** `config.toml` was
  read exactly once per process, so a new model, a new `[[allow]]` rule, a new
  MCP server or a different theme cost you the session to try. `/reload` now
  re-reads it, rebuilds the engine, and re-opens the session onto the new one
  through the ordinary resume path — the transcript stays on screen, and the
  model keeps its context, todos, name and mode. It reports what it got, plus
  any warnings the reload produced.

  Everything a scaffold owns reloads: `[provider]`, `[[allow]]`, `[[mcp]]`,
  `[[hook]]`, the skill roster, `system-prompt.md`, `[context]`. So do the
  console's own settings — theme, density, `vim_mode`, `mouse`,
  `copy_on_select`. What does not is process-wide set-once state: `[sandbox]`
  extras, `[network]` egress, the thread pools, and the prompt-history ring.
  Those are named in the notice and documented, not silently ignored — a
  reload that could widen the write floor or egress mid-process would be a
  hole, not a feature.

  Two deliberate limits. It **refuses while a turn is running** (rebuilding
  replaces the session, and the reply in flight would go with it — abandoning
  work stays the esc ladder's job), and it **does not override a mode you
  chose**: `/mode` is logged with the session and survives the reload, the same
  inheritance `hotl resume` gives you. A session that never set one has no mode
  of its own and picks up the reloaded `[permissions] mode`; either way the
  notice and the badge name what you ended up with.

  A `config.toml` that does not parse, or names a provider that cannot be
  selected, changes nothing: the running engine keeps serving and the notice
  says the previous config is still live.

  New ACP method `session/reload_config`, so an editor or orchestrator
  embedding `hotl acp` gets it too, plus additive `config_reloaded` /
  `config_reload_failed` `session/update` notifications (no schema bump). A
  connection served without a reload hook answers the method with an explicit
  error rather than a silent no-op.

- **Drag to copy.** Selecting a region of the console with the left mouse
  button copies it to the clipboard on release, giving back what mouse
  capture took away. The selection is a region of the screen, so what is
  highlighted is exactly what is copied — but dragging a transcript line from
  the left edge trims the gutter and role glyph, so pasted prose arrives
  clean. Transport is OSC 52: no clipboard dependency, and it works over SSH
  (tmux needs `set-clipboard on`). The hint row confirms with `copied N
  lines` until the next keypress. `[behavior] copy_on_select = false` turns
  it off.

- **`[behavior] mouse`.** Mouse capture is now a config key, not just the
  `HOTL_MOUSE` environment variable — which still wins when set, per the
  env > config > default precedence. Retires a documented TODO.

- **`hotl update` installs the latest release.** It reads the release's
  `dist-manifest.json`, verifies the archive's SHA-256 in process *before*
  decompressing it, unpacks only the executable (refusing absolute or `..`
  paths), runs `--version` on the result to prove it works, and only then
  renames it over the running binary — atomically, and safely while hotl is
  running. Any failure leaves the original untouched. `--check` looks without
  writing, `--version X.Y.Z` installs a specific release including an older
  one, `-y` skips the prompt.

  It replaces only installs it can own: the installer script and hand-unpacked
  tarballs. `cargo install`, Nix, Homebrew, and source builds are detected and
  told the right command instead — overwriting a cargo-installed binary would
  leave `.crates.toml` stale and be reverted by the next `cargo install`. The
  installer and `cargo install` share `~/.cargo/bin`, so the two are separated
  by cargo's own `.crates.toml` record rather than by path.

  hotl contacts the feed **only** when you run the command; there is still no
  background check. What the checksum does and does not prove is stated in the
  docs: it catches a corrupt download, not a replaced release. That is the same
  trust every existing install path already places in GitHub over TLS, and
  signing is the separate change that would raise it.

  A `security-enforced` build refuses to update, because the published binaries
  are ordinary builds and swapping one in would silently drop the enforced
  posture.

- **Image input.** Drag an image onto the console and the pasted path
  compacts to an `[Image #1]` token; on submit hotl reads the file and sends
  it to the model as a real image content block — provider-neutral
  (Anthropic base64 source blocks, OpenAI-compatible `image_url` data URLs),
  gated per model by the catalog's `images` capability, and persisted inline
  in the session log so resume and speculation byte-identity hold. png,
  jpg/jpeg, gif, webp; capped at 5MB per image, 8 per prompt, 16MB decoded
  total per prompt — an image past any cap is dropped with an inline note
  rather than failing the whole prompt, all validated at the wire before
  anything durable is written. `session/prompt` and `session/steer` accept
  an optional `images` array; the open result advertises `"images": true`
  for feature detection. Steers carry images too, and so does `/skill`.
  Recalling a prompt (`↑`) replays the image itself rather than a dead
  token, and `Backspace` swallows an attachment's token whole only while
  that attachment is still live. Past roughly 24MB of base64 image bytes
  alive in the context, the session folds older history to make room.

- **Long pastes compact.** A paste of three or more lines becomes a
  `[Pasted text #1 +N lines]` token in the composer instead of flooding it;
  the full text reaches the model on submit and the transcript keeps the
  token. `Backspace` right after a token deletes it whole; editing inside
  one turns it back into literal text. Prompt history stores the expanded
  bytes, so recalled entries stay self-contained.

### Changed

- **Release archives are `.tar.gz`, not `.tar.xz`.** `hotl update` decodes the
  archive in process, and the pure-Rust xz decoders are far narrower crates
  than `flate2`; keeping xz would have meant a C toolchain on the
  `cargo install` path. Costs a few MB per download. Assets from v0.7.1 and
  earlier stay `.tar.xz` and `hotl update --version` refuses them by name.

- **`hotl update <version>` no longer takes a positional version.** It existed
  only because nothing could fetch the real one; `hotl update` now looks it up.
  Use `--version X.Y.Z` to pin a release.

### Security

- **The protected execute-later floor is airtight, and now covers bash.**
  Writes to the execute-later class (`.git/hooks/`, `.github/workflows/`,
  `Makefile`, `build.rs`, `.envrc`, shell rc files, …) are classified on the
  filesystem-normalized path and case-folded, so a doubled separator
  (`.github//workflows/x`) or a case variant (`MAKEFILE`) can no longer slip a
  silent write past the raw-string check. `bash` is held to the same floor: a
  command that *writes* an execute-later path escalates to the protected ask
  instead of running unprompted, and on macOS the sandbox additionally denies
  those writes at the kernel. Reads and ordinary build/git flows are unchanged
  — the default stays low-friction.

- **The `hotl serve` control socket is authenticated.** A backgrounded
  session's unix socket now requires a per-session token (from the OS CSPRNG,
  written `0600` next to the socket) plus a same-uid peer check before a client
  is promoted; the run dir is `0700` and the socket `0600`. An unauthenticated
  connection is refused *without* evicting the attached client — closing a path
  by which any local process could take over a session, answer its permission
  asks, or steer other live sessions. `hotl attach` authenticates
  transparently.

- **Sandboxed tool processes no longer share hotl's controlling terminal.**
  `bash`, `grep`, and diagnostic children start their own session (`setsid`)
  rather than only a new process group, so a confined command can no longer
  inject keystrokes into — or paint spoofed UI over — the human's approval
  prompt through the shared terminal. Process-group termination is unchanged.

- **MCP server trust covers the script, not just the interpreter.** The
  first-use approval fingerprint now hashes the contents of any argument that
  resolves to a local file (the `server.js` a `node`/`python` command runs), so
  editing a trusted server's script re-raises the approval screen instead of
  silently reusing the grant. A server whose script lives inside the workspace
  is never trusted durably.

- **Deny rules apply everywhere they should.** A `[[deny]]` on a read-only tool
  (`read`, `grep`, `glob`) is now enforced — those calls previously bypassed
  rule evaluation entirely — and a `bash` deny can no longer be walked past by
  piping the command into a shell (`echo '…' | sh`), a here-string, or by
  casing the command name (`cUrl`).

- **Model-authored approval summaries are sanitized.** Every permission
  prompt's summary is flattened to a single control-character-free line at one
  engine chokepoint, so a tool argument carrying terminal escapes (a `\r`-and-
  erase sequence, a bidi override) can no longer spoof what the human is
  approving. Previously only MCP and recall summaries were scrubbed.

## [0.7.1] - 2026-07-27

### Fixed

- **A second Esc takes control back; Ctrl-C escalates to quit.** The two keys
  now share one interrupt ladder: the first press cancels the turn, the
  second stops waiting for the server. Esc detaches — the phase returns to
  Idle unconditionally, and everything the dead turn still emits is absorbed
  (usage folds into session totals; stray deltas, asks, and the late prompt
  result cannot reclaim the screen). Esc also works in the ask/question
  pickers, where it was a dead key. Ctrl-C quits: immediately when idle, on
  the second press when busy, and it is no longer swallowed by the help
  overlay. Headless `-p` gets the same second rung — a turn that ignores its
  cancel no longer leaves the process unkillable; a second Ctrl-C force-quits
  with exit code 130.

- **The Nix build's test phase passes again.** `nix flake check` — and any
  nixpkgs-style build with tests on — carried three latent failure classes,
  each hidden behind the previous by cargo's fail-fast: three
  `#[should_panic]` tests drove `debug_assert!`s that release builds compile
  out (now dev-build-only); the loop-overhead perf gates compared a
  real-hardware baseline against the builder's scratch filesystem, where
  `sync_data()` is nearly free (now skipped in the checkPhase); and the Linux
  builder has no writable path outside the sandbox floor — `/var/tmp` does
  not exist there — so the eight tests that must witness a write outside the
  floor are skipped on Linux, as the darwin floor list (now extended with the
  0.7.0 `[sandbox]` tests) always was. Every skipped test still runs on the
  raw CI runners, where the coverage is real.

### Changed

- **CI is faster.** Pushes that touch no build inputs (docs, changelog, site)
  skip the two ~8-minute cold Nix legs; the audit job restores a cached
  `cargo-audit` binary (~3 minutes → ~15 seconds) while still fetching
  current advisories on every run; the MCP client suite dropped a 20-second
  timeout sleep to 2 seconds under `cfg(test)`; and the Linux clippy gate is
  clean again after the `[sandbox]` refactor left an orphaned Landlock
  wrapper behind.

- The site's quickstart and uninstall pages document the Nix install path.

## [0.7.0] - 2026-07-27

### Fixed

- **A crashed MCP server's stderr now reaches the error on every disconnect
  path.** When the server process died before a request could be written to
  it, the failure surfaced as a bare `server pipe closed: Broken pipe` — the
  EPIPE write path skipped the grace-and-compose step the EOF read path
  already had, so the server's own diagnostics (usually the one line that
  explains the crash) were dropped. Both paths now append the stderr tail.
  This race is also what intermittently failed the release test gate from
  v0.5.2 on.

### Added

- **`[sandbox].writable` — owner-configured writable directories.** The kernel
  write floor (working directory, temp, `/dev`) can now be widened with
  directories listed in config.toml, for every sandboxed spawn — bash, grep,
  diagnostics, hooks — so tools that keep caches outside the workspace (bazel,
  ccache) work under the floor instead of dying on their first write. Missing
  directories are created at startup; entries are canonicalized and validated
  fail-closed, one by one. An entry that is, contains, or sits inside hotl's
  own config or data dir is refused — a writable config dir would let a
  sandboxed command rewrite the allow-rules and hooks that govern it — which
  is also what keeps `~` and `/` unlistable. Risky system roots (`/etc`,
  `/usr`, …) are honored with a loud warning. The startup probe picks its
  outside-the-floor target outside the *widened* set, so `sandboxed:` still
  means proven, and `hotl doctor` prints the resolved list plus every
  validation warning.
- **`[sandbox].file_tools = "writable"`** separately opts the `write`/`edit`
  tools into those same directories. A write there becomes an ordinary ask
  (the tier `mode = "auto"` approves) instead of the protected one, and runs
  through the same symlink-refusing fd-descent guard as workspace writes,
  anchored at the extra root. Protected filenames still escalate — the grant
  widens *where* the tools may write, never what kind of write is waved
  through. The default `"workspace"` keeps file tools workspace-only, and an
  unknown value fails closed to it with a warning.

## [0.6.2] - 2026-07-27

First release to reach crates.io since 0.4.1. v0.5.0 through v0.6.1 were
tagged and pushed but never published; those versions are skipped rather than
backfilled, so 0.4.1 upgrades straight to this one. The `hotl subscribe`
webhook bridge is deliberately not in this release — it stays unreleased on
master.

### Fixed

- **Releases reach crates.io again.** The publish workflow ran the test suite
  without installing ripgrep, while `ci.yml` has installed it since the `grep`
  tool landed. `grep` spawns `rg`, and its test asserts real ripgrep exit-code
  semantics rather than skipping when the binary is absent — so every tag from
  v0.5.0 on went green in CI and then died in its release job, one step before
  publishing. Only the release path was affected; a missing `rg` at runtime has
  always degraded to a tool error telling the agent to fall back to `bash`.
- **`hotl watch` no longer lists hotl's own utility processes as agents.** Pane
  discovery skips the non-agent subcommands, so a `watch`, `gc` or `doctor`
  pane stops appearing in the dashboard as something you could steer.

### Added

- **`hotl watch` shows what a blocked agent is waiting on.** A pane in the
  Blocked state carries its pending question through to the dashboard instead
  of only reporting that it is blocked, so the list says what the agent needs
  rather than just that it needs something. Observations also carry the
  originating prompt and the raw pane tail.

### Changed

- **Skills get a dedicated docs page**, covering the grouped index, search over
  collapsed sources, and why there is deliberately no index database. The
  landing page now leads with how the context window is spent — including that
  skills are indexed and lazily loaded rather than preloaded.

## [0.6.1] - 2026-07-26

### Fixed

- **The cache marker no longer lands on the todo reminder.** The `<todos>`
  reminder was the last user-role item in the projection, so it took the cache
  breakpoint — and its text changes on every todo edit, so that breakpoint
  wrote a cache entry nothing ever read and re-billed the whole history at full
  price on every sample the list was active, which is to say the default
  workflow. The per-sample ephemeral suffix is now a separate channel the
  breakpoint chooser never sees, so a marker on ephemeral content is
  unrepresentable rather than merely avoided.

### Added

- **Rolling cache anchors keep tool-heavy turns inside the API's lookback.** A
  breakpoint's cache lookup walks at most ~20 content blocks back, so one wide
  batch used to push the previous entry out of reach and full-miss every sample
  after it. Extra breakpoints now land at deterministic stride crossings —
  including *inside* a wide tool batch — computed as a pure function of the
  durable items, so the marker one sample writes is the marker the next sample
  reads and the speculative and sequential build paths still agree byte for
  byte.
- **A one-hour cache TTL for interactive sessions.** `hotl tui`, `hotl acp` and
  `hotl bg`/attach ask for 1h on the prefix and anchor breakpoints — the
  sessions that pay for a multi-minute human pause. Headless `-p` and sub-agent
  children stay at five minutes. The latest breakpoint always stays at five
  minutes: its segment is rewritten every sample, so a longer-lived write
  premium there recurs per turn and buys nothing.
- **`cost_usd` in usage frames**, priced per bucket from the model catalog and
  surfaced in the TUI, `--json` stream and ACP wire. One-hour cache writes bill
  at 2× input, five-minute at 1.25×, reads at 0.1×; the per-TTL split is read
  from the wire when the provider reports one and never guessed when it does
  not.

### Changed

- **Fork seeds no longer commit the todo reminder into child logs.** `fork`
  takes the durable projection only, so an ephemeral item can no longer stop
  being ephemeral by being written into a child's canon.

## [0.6.0] - 2026-07-26

### Added

- **Loop overhead is now a measured, CI-gated number.** A `LoopLedger` stamps
  ten fixed phases per sample and flushes one telemetry report per turn (never
  a transcript entry), including max-RSS; a testkit gate compares the loop's
  own overhead — everything that is not the provider round-trip or the tools'
  work — against a committed baseline with tolerance bands, and a permanent
  teeth-check proves the gate still catches a real regression. Measured on the
  reference machine the steady-state loop reads p50 ≈ 175µs per sample, inside
  the design budget.
- **Cache telemetry is visible everywhere usage is.** Prompt-cache read and
  creation tokens now surface with a hit-ratio percentage in the TUI, `--json`
  stream, and ACP wire, derived at one shared site instead of three renderers.

### Changed

- **The committer no longer serializes or masks anything a turn can prepare.**
  Turn-originated entries arrive at the actor pre-serialized and pre-masked
  (`MaskedBytes` — unmaskable bytes are unrepresentable by construction); the
  actor validates, mints the id, splices the envelope through the same serde
  path, and forwards. A 60KB tool result no longer stalls every other session
  command behind the sole committer, and log bytes are provably unchanged.
- **The stream no longer waits on the disk per entry.** Intra-turn commits are
  pipelined behind a bounded ack window with three hard barriers (before any
  tool runs, before the sample-boundary refresh, at turn end), and the writer
  drains its queue into one `write_all` + one `sync_data` — windowless group
  commit, no timer, no new loss window. fsync-before-ack and
  projection-advances-only-on-ack hold verbatim; kill-between-enqueue-and-sync
  is a golden scenario.
- **A sample boundary costs one fsync, not two.** The Completed pair
  (assistant item + usage) commits as one causally-atomic group — one writer
  message, one sync, one ack.
- **The next request is built and sent while the boundary settles.** At each
  sample boundary the commit, the snapshot refresh, and the next provider
  request fire concurrently; the in-flight stream is adopted only if the
  refreshed head proves nothing intervened, else it is cancelled and rebuilt
  sequentially — transcripts are byte-identical either way. A mispredict
  (e.g. a steer landing at that exact boundary) costs one cancelled request;
  its billed usage is currently *not* folded into reported usage — a recorded
  follow-up. Snapshot delivery itself moved from a mailbox round-trip to an
  epoch-fenced watch channel published by the actor only after durability.
- **Connections are warm before the first token needs them.** The HTTP client
  now negotiates HTTP/2 with keep-alives (the workspace was HTTP/1.1-only),
  and the pool is armed — one lightweight, credential-free handshake request —
  at `hotl -p` startup and TUI session open, moving DNS+TCP+TLS off the
  critical path after every idle window. Arming is failure-invisible and
  RAII-scoped; idle sessions hold nothing.
- **Small loop diets.** Single-tool batches (the majority case) execute inline
  in the turn task instead of through the parallel-chunk machinery; doom-loop
  signatures fold as results arrive instead of in a batch pass; the builtin
  tool registry is memoized instead of rebuilt per spawn-gate check; and hook
  dispatch is gated on a live per-event mask, so a session with no hook for an
  event pays one atomic load instead of payload construction and cap copies.

## [0.5.2] - 2026-07-25

### Fixed

- **`sandboxed:` in an ask now means the sandbox was proven on this host**, not
  that the mechanism exists on disk. `probe()` used to answer "enforced" the
  moment it saw `/usr/bin/sandbox-exec`, and that one boolean is the sole gate
  on `bash` allow-rules auto-approving without a human — so a profile that
  failed to apply meant silent auto-approval of *unconfined* shell commands. It
  now spawns a real sandboxed child that tries to write outside the
  confinement, and reports `Enforced` only if that write fails and leaves
  nothing behind. One spawn per process, bounded at 2s, and a host that cannot
  demonstrate confinement degrades to the loud `UNSANDBOXED` posture instead of
  claiming one. If neither `/var/tmp` nor `$HOME` is writable, set
  `HOTL_SANDBOX_PROBE_DIR` to somewhere outside the working directory and
  outside `TMPDIR`.
- **Linux: `truncate(2)` by path escaped the floor on every kernel.** The
  Landlock ruleset was pinned to ABI v2, and Landlock only restricts rights it
  is asked to *handle* — so `LANDLOCK_ACCESS_FS_TRUNCATE` (ABI v3, Linux 6.2)
  was never requested and an approved command could zero any file on the host.
  The handled set is now v3. Note this is not reachable via `truncate -s 0` or
  `> file`, which open the file for writing first and were already denied; it
  took a raw `truncate(2)`, which is why it survived.
- **Provider credentials no longer reach child processes.** `bash`, `grep`'s
  `rg`, diagnostics and owner shell hooks inherited the full environment, so
  `ANTHROPIC_API_KEY` was one `env` away from any auto-approved command. The
  scrub is deliberately narrow — provider keys only — because the obvious
  broad heuristic would also strip `GITHUB_TOKEN` / `CARGO_REGISTRY_TOKEN` /
  `NPM_TOKEN` and silently break `gh`, `cargo publish` and `npm publish`.
- **`web_fetch` shows you the whole URL.** The ask read `web_fetch:
  pastebin.com` while its own code comment noted that a fetch exfiltrates via
  the URL itself — so the one thing you needed to see (`?d=<your ssh key>`) was
  the one thing hidden. The ask now carries the full URL, elided only with an
  explicit remaining-character count.
- **`web_fetch` no longer follows a redirect off the public web into your
  private network**, and refuses cloud instance-metadata addresses
  (`169.254.169.254` and friends) on every hop including the first. An allowed
  public host could previously 302 into the metadata service and hand instance
  credentials to the model, having been approved as `web_fetch: example.com`.
  A chain that *starts* private still works — "fetch my dev server" is a real
  workflow, and you saw and approved that target.
- **A failed HTTP client build is reported instead of silently downgraded.**
  `web_fetch`/`web_search` fell back to a bare client with **no redirect policy
  and no timeout**, quietly deleting the per-hop egress re-check and letting a
  hung origin hold a request permit forever. A panicked fetch task is also no
  longer reported as "cancelled".
- **The egress proxy is bounded, capped and authenticated.** An unfinished
  request head pinned a task and a socket for the life of the process (now a
  10s timeout), accepts were unbounded (now 64 live connections, then 503), the
  loopback proxy was unauthenticated so any local process could spend your
  allowlist, and a request carrying two `Host:` headers had the policy check
  one value while the upstream honored the other — that is refused now, not
  resolved first-wins.
- **Post-edit diagnostics output is defanged.** A compiler error quoting a file
  the model just wrote could carry a forged `</diagnostics>` and reclaim the
  surrounding context. Every other untrusted path in the workspace already did
  this; diagnostics was the one that did not.

- **The transcript scrolls without vim mode.** `PageUp`/`PageDown`,
  `Ctrl-Home`/`Ctrl-End`, and the mouse wheel now scroll; previously scroll
  was reachable only from vim Normal mode, which `[behavior] vim_mode`
  (default `false`) makes unreachable. Set `HOTL_MOUSE=0` to keep terminal
  text selection. Bare `Home`/`End` became real line motions in the input.
- **Bracketed paste.** A multi-line paste is inserted as text. It used to
  arrive as one `Enter` per line and submit one turn per line.
- **The permission badge shows the real mode.** The session's effective mode
  now travels on the wire (`session/new` result and a `mode_changed`
  notification) and is always displayed. The badge previously read `ask`
  unconditionally while `hotl setup` writes `mode = "auto"` — so the shipped
  default auto-approved mutating tool calls while the UI rendered exactly as
  if it were prompting per-action.
- **The hint row no longer advertises dead keys** while a permission ask is
  open during a `Ctrl-R` search, and a modal now clears the live search
  (tech-debt #13).
- **`hotl watch` restores every terminal mode it set**, and the signal-path
  restore now disables mouse reporting and bracketed paste too — a killed TUI
  no longer leaves your shell emitting escape sequences on mouse movement.
- **Library code no longer writes to stderr mid-TUI.** `build_registry`
  returns its warnings; one caller, outside the terminal guard, prints them
  (T3-23, the half this crate owns).

### Changed

Four hardening changes below can break a workflow that used to work. Each has
a named opt-out, and every opt-out is **labeled in the ask** — there is no
silent way to run with the denial lifted.

- **Linux kernels 5.13–6.1 lose `bash` auto-allow by default.** Those kernels
  have Landlock but not the truncate right (see above), so the floor is
  genuinely partial and hotl no longer certifies it. RHEL 9 (5.14) and Ubuntu
  22.04 (5.15) are the common cases. `HOTL_SANDBOX=best-effort` accepts the
  partial floor and labels every ask `sandboxed:landlock(partial)`; upgrading
  the kernel is the other answer.
- **macOS: the container-daemon socket class is denied.** `docker.sock`,
  `podman.sock`, `containerd`, `crio` — a unix-socket connect is a *network*
  operation, not a file write, so the write floor never covered it, and the
  Docker API is a complete escape (mount the host root, write anywhere). It
  survived `egress = "off"` too. `HOTL_UNIX_SOCKETS=open` restores
  docker-in-the-loop workflows and marks every ask `unix:open`.
  `ssh-agent`/`gpg-agent` stay reachable, so `git push` over SSH is unaffected.
  **On Linux this is not enforceable at all** — Landlock has no rule covering
  `connect(2)` to a pathname socket at any ABI — and hotl makes no claim there.
- **macOS: Apple Events from a confined command are denied.** `osascript -e
  'tell application "Terminal" to do script …'` runs its payload in a process
  that is *not* a descendant of the sandbox. Plain AppleScript still works;
  only the cross-application event send is refused.
  `HOTL_MACOS_AUTOMATION=allow` restores Apple-Event-driven Xcode/Simulator/
  Instruments flows and marks every ask `automation:allow`.
- **`HTTP_PROXY` under `egress = "allowlist"` now carries a credential**
  (`http://hotl:<token>@127.0.0.1:<port>`). curl, git-over-HTTP, pip and cargo
  all forward it as `Proxy-Authorization` and are unaffected — verified end to
  end. A client that honors the proxy host but drops proxy credentials gets a
  `407`; `HOTL_PROXY_AUTH=off` restores the previous behavior. The token is
  explicitly *not* cryptographic: it separates local processes for one session
  and is visible to anything running as you, which is exactly the boundary it
  does not claim to defend.

- **A `web_fetch` at a private, loopback, or cloud-metadata address is now a
  *protected* ask** — the same escalation `write`/`edit` give an execute-later
  path, so it prompts in every mode including the default `auto`. Public hosts
  are an ordinary ask, unchanged.
- **`-p --json` schema version 2.** `turn_done.outcome` is now the tagged
  object `{"kind": …}` instead of a Rust `Debug` string, and
  `thinking_delta` carries `text`. Consumers pinned to v1 must update. The
  frame schema is now pinned by a test — nothing pinned it before, which is
  how the `Debug` string survived inside a stream documented as a contract.
- **`hotl attach` renders every update type**, not the four it handled
  before (it silently dropped denials, auto-allow rules, retries, fallbacks,
  queued prompts, todos, and thinking).

### Added

- Model thinking renders collapsed in the transcript (`ctrl-t` expands);
  `HOTL_THINKING=0` disables it.
- Cache reads, session token totals, and context fullness on the status strip.
- `/help`, `/status`, `/cost`, `/clear`, `/quit`.
- `hotl -p -` reads the prompt from stdin; `@[file]` works in the console too.
- **TUI command completion.** Typing `/` opens a filtering popup of every
  built-in command and loadable skill: `↑↓` picks, `tab` completes, `enter`
  runs, `esc` dismisses. `initialize`'s `skills` field now carries
  `{name, description}` objects instead of bare strings; compatibility runs
  one way — a newer TUI still reads the old bare-string shape from an older
  engine, but a client parsing the documented bare-string shape needs
  updating to read this one. Descriptions cost nothing by default: the
  always-sent tool description omits them, and the model only sees one if
  it explicitly queries the skill tool.

## [0.5.1] - 2026-07-24

### Changed

- **The console's vim input editor is now opt-in.** `[behavior] vim_mode`
  defaults to `false`: the input is a plain insert-mode field, and `Esc` on an
  empty input keeps its "interrupt the turn" meaning. A modal editor ambushes
  anyone without the muscle memory — one stray `Esc` and typing stops
  inserting — so it now waits to be asked for. Set `[behavior] vim_mode = true`
  to get motions, operators, counts, and `Ctrl-e`/`:e` back. `hotl watch`'s
  separate `[settings] vim_mode` is unaffected and stays **on**: there the
  letter keys are additive over a read-only list, and arrows, `enter`, `q`, and
  `r` work either way.

### Fixed

- **`hotl watch` never pinged for hotl's own console.** The detector knew only
  the plain-CLI ask (`allow …? [y/N]`), so a console TUI sitting on a
  permission card — or an `ask_user` question — read as *unknown* rather than
  *blocked*: no ping, no color, nothing to jump to. The one agent watch should
  know best was the one it couldn't see. It now reads the phase the console
  already publishes in its terminal title (`— waiting on you` / `— working`),
  which tmux records per pane, with the card's own hint row as a backstop. The
  title is what survives a long session, where the card sits too far up the
  screen for the captured tail to reach.

## [0.5.0] - 2026-07-24

### Added

- **`recall` — a pluggable retrieval seam.** Configure `[[retrieval]]`
  backends (any stdio MCP server exposing a search tool) and the model gains
  one `recall` tool for conceptual search over your notes/docs corpora.
  Results arrive as provenance-tagged, untrusted-enveloped tool results;
  first use of a backend raises the same protected trust screen as MCP.
  Nothing is configured by default, and no built-in backend touches the
  network. (Design: agentic search stays the default; `recall` is for
  corpora that outgrow grep.)

### Fixed

- **Steering while a tool ran could break the rest of the session.** The steer
  was appended the moment it arrived, which put it between the assistant turn
  that called the tools and the results answering them. The provider then saw
  the results as a turn whose predecessor made no tool calls at all, and
  rejected every later request — on Bedrock-style endpoints as *"the number of
  toolResult blocks … exceeds the number of toolUse blocks of previous turn"*.
  Steers that arrive mid-batch are now held until the results land (the model
  still sees them at the same point — the next sample happens after the batch
  closes), a turn that dies mid-batch closes the calls it left open, and
  sessions already written this way are repaired as they resume.
- **Provider errors read as a sentence instead of a JSON dump.** The full
  response body used to be printed verbatim; the message is now pulled out of
  whichever shape the provider uses (`error.message`, `message`, an
  `x-amzn-errortype` header), rendered as `HTTP 400 ValidationException: …`,
  and clipped rather than dumped when it runs long.
- **A signal no longer leaves your terminal wedged.** Both TUIs restored the
  screen only when their guard dropped, so anything that killed the process
  outright — a real `SIGINT`, a `SIGTERM`, closing the window (`SIGHUP`) —
  left the terminal in raw mode inside the alternate screen: no echo, no
  cursor, the shell prompt drawn invisibly over the dashboard, and a second
  Ctrl-C needed before the terminal was usable. Ctrl-C normally reaches the
  console as a key, so this only showed up once something restored sane tty
  modes underneath it. The restore now also runs from a signal handler and a
  panic hook, and the process exits `128+signo`.

## [0.4.1] - 2026-07-23

### Changed

- **The console transcript is easier to read at a glance.** Every turn now
  carries a fixed marker in the left gutter — `❯` you, `●` the assistant
  (with a `│` bar down multi-line answers), `✓`/`✗`/`⛔` tools, `⤷` steer,
  `·` notice — each in its role color, so the shape of the conversation is
  visible by scanning down. Assistant answers also get light structure:
  `#` headings bold, `-`/`*` bullets with a `•` marker, and fenced or
  indented code on a muted band. Tool cards drop the `[name]` brackets; the
  glyph moved to the gutter and the name keeps its status color.
- The transcript now defaults to **comfortable** spacing — a blank line
  between turns and a small left gutter. Set `[settings] density = "compact"`
  for the previous edge-to-edge look, or `"spacious"` for more.

### Added

- **`[settings] density`** — `compact` | `comfortable` | `spacious`, the
  console transcript's vertical spacing and gutter width. Unknown values
  warn and fall back to comfortable.
- **`warm` theme preset** — a low-blue palette (paper-white ink, amber
  accent, terracotta) for a less clinical console. Opt in with
  `[settings.theme] preset = "warm"`; the default stays `tokyo-night`.
  Note that font size and family are set in your terminal, not hotl — see
  the docs' "Making it warmer".

## [0.4.0] - 2026-07-23

### Changed

- **Skills load lazily.** The `skill` tool used to advertise every skill
  name *and* a 150-character description on every single request — about
  980 tokens for a 24-skill roster, whether or not a skill was ever used,
  and growing with each one added. The always-sent index is now grouped by
  source with descriptions dropped, and any source over 12 skills
  collapses to a few names plus a count, so the cost grows per source
  rather than per skill: registering a 300-skill marketplace adds one
  line, not 300 names. On that same roster it measures 149 tokens against
  978 — an 85% cut.

  Because collapsed skills are no longer named up front, the tool gained
  two ways to find them: `{"query": "…"}` ranks every skill — collapsed
  ones included — against its full description and returns the best
  matches, and `{"source": "…"}` lists one source outright. Loading by
  `{"name"}` is unchanged, as is `hotl skills`, which still prints the
  whole roster with full descriptions.

### Added

- `/<skill>` in the console TUI loads a skill by name and follows it,
  with the rest of the line passed as arguments
  (`/brainstorming redesign the parser`). Built-in commands like `/rename`
  are matched first; an unrecognised name prints a notice and costs no
  turn. This is the manual override for a skill the agent doesn't think to
  search for. ACP `initialize` now returns the skill names so any front
  end can offer the same thing.

- Endpoints that authenticate for you: `[provider] auth = "subscription"`
  (env `HOTL_PROVIDER_AUTH`) runs hotl with no credential of its own, for
  operator-provisioned endpoints — corporate gateways that terminate auth at
  the edge, internal proxies fronting Bedrock or Vertex. It is not a way to
  spend a personal Claude subscription, which Anthropic's terms restrict to
  Claude Code and claude.ai; the gateway guide says so plainly, since the
  wrong route is easy to find. The setting is provider-neutral —
  identical for `anthropic/…` and `openai/…`. Requires `base_url`, and
  fails at startup without one rather than as a mid-session 401. Any API
  key in the environment is discarded rather than forwarded, so a local
  endpoint never receives a production credential by accident.
- `[provider] base_url` now applies to the `anthropic` provider too (env
  `HOTL_ANTHROPIC_BASE_URL`), so any Anthropic-shaped endpoint is
  reachable. Both `https://host/v1` and the bare `https://host` resolve.
  `hotl doctor`'s gateway check follows the active provider instead of
  only ever probing the OpenAI base URL.

### Fixed

- The TUI wraps long lines instead of clipping them, in both the
  transcript and the input. A multi-line input buffer showed only the
  cursor's line, the input box was fixed at three rows, and transcript
  output was cut at the right edge. The input now grows to ten rows and
  scrolls to keep the cursor visible.

## [0.3.0] - 2026-07-22

### Added

- Skill marketplaces: register extra skill sources with
  `hotl skills add <name> <git-url|path>` (plus `list` / `update` /
  `remove`) or a `[skills.marketplaces]` map in config.toml. Git sources
  are cloned under `~/.config/hotl/marketplaces/<name>` and touch the
  network only on explicit `add`/`update`. Skills resolve bare or as
  `<marketplace>:<skill>` when a name collides.
- Named sessions: start one with `-n/--name` (TUI, `hotl bg`, headless `-p`),
  rename mid-session with `/rename <name>` — the TUI's first slash command.
  The name shows as a badge above the input, in the terminal tab title, and
  in the resume picker.
- `hotl -r [arg]` resume flag (same path as `hotl resume`): bare lists
  sessions; the arg accepts the picker number, an id-prefix, or a name.

### Fixed

- Interrupts are delivered everywhere they can land: during the compaction
  window (the continuation respawn no longer reuses a token carrying a
  swallowed cancel) and while a permission ask is pending (cancel waits for
  the answer instead of ending the turn). The session actor holds a weak
  sender, so dropping a handle exits the task rather than leaking it — with
  its log fd and projection — per spawned subagent or replaced ACP session.
- ACP `session/new` and `session/load` interrupt the replaced session's
  in-flight turn, which otherwise kept running tools invisibly in the shared
  working directory. `session/load` auto-continues an interrupted turn again.
- Shell hooks: the stdin payload write runs inside the hook timeout, so a
  hook that never drains stdin times out at 10s instead of wedging the turn.
- Anthropic in-stream SSE errors carry their canonical HTTP statuses
  (`overloaded` → 529, `rate_limit` → 429, `api_error` → 500), so the
  fallback chain and retry classifier can see them.
- MCP `tools/call` gets a 600s leash (protocol chatter stays at 30s), and a
  timed-out request sends `notifications/cancelled` so the server stops work
  instead of racing a retry into a duplicate.
- `hotl serve`: a live socket is never stolen (connect-probe before unlink),
  the exit guard only removes the socket it bound, a second `hotl attach`
  takes over cleanly, and accept failures back off instead of busy-spinning.

## [0.2.0] - 2026-07-21

The execute harness ships: hotl is now a human-on-the-loop terminal AI agent,
with the original dashboard aboard as a subcommand.

### Breaking

- Bare `hotl` is now the **agent**; the tmux dashboard moved to `hotl watch`.
- Crate identity swap on crates.io: `hotl-types` and `hotl-tui` now hold the
  harness's conversation types and agent console. The watch-era code they
  shipped through 0.1.5 lives on as `hotl-watch-types` and `hotl-watch-tui`.

### Added

- Agent harness: steering console TUI and `-p` headless mode, against any
  Anthropic or OpenAI-compatible model (`HOTL_MODEL=provider/model`).
- Permission gate on every mutating or executing tool call — `auto` (default)
  or `ask` mode — under a kernel sandbox floor (Seatbelt on macOS, Landlock
  on Linux) confining `bash` writes to the working directory. Writes to
  execute-later paths (git hooks, shell rc, Makefiles, agent-instruction
  files) always ask, in every mode. `--features security-enforced` builds
  make prompting impossible to disable by config.
- Append-only session log with `hotl resume`, `hotl undo` (git snapshots
  around every mutating step), and non-destructive context compaction.
- MCP client (stdio), ACP server (`hotl acp`), background sessions
  (`hotl bg` / attach), `hotl doctor` setup check.
- Theme presets shared by both surfaces (`tokyo-night` default);
  `[settings.theme]` in `~/.config/hotl/config.toml`.
- Fifteen internal library crates first published in lockstep with the
  binary (`hotl-engine`, `hotl-tools`, `hotl-provider*`, `hotl-watch-*`, …).

## [0.1.5] and earlier

Watch-only releases: bare `hotl` was the tmux dashboard that is now
`hotl watch`.
