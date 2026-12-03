# Contributing to hotl

Thanks for looking. hotl is a **personal-first, owner-operator** tool published for other owner-operators — not a platform chasing feature breadth. That shapes what belongs here.

## Scope

hotl is deliberately small, and every feature is an explicit decision. **Before a PR that adds a feature, open an issue proposing it** so scope is agreed before code. This isn't bureaucracy; it's how a small tool stays small. A PR that adds an un-agreed feature will be asked to start with that discussion.

Things deliberately **not** in scope: telemetry, a plugin marketplace, hosted/enterprise config, RAG memory, a leader daemon. Please don't PR these.

## The bar for code

Run these before you push. CI runs them on every push and reports the result, and a
release is refused unless the required jobs (listed below) are green on the exact commit
being tagged.

```
scripts/check.sh                         # all of the below except cargo audit, in order
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace --locked   # the suite; cargo test --workspace --locked runs the same tests, slower
cargo test --manifest-path conformance/acp/Cargo.toml --locked   # the ACP conformance suite
cargo audit                              # dependency vulnerabilities
```

The conformance suite drives a built `hotl` and the fake Anthropic server, so build them
first (`cargo build -p hotl --bin hotl` and `cargo build -p hotl-testkit --example
fake_anthropic`; `scripts/check.sh` does this). It finds them through `HOTL_BIN` and
`FAKE_ANTHROPIC_BIN` when set, then in `CARGO_TARGET_DIR`, then in `target/debug`.

To run the fmt and clippy checks on every `git push`, opt in once with
`git config core.hooksPath scripts/hooks`. Nothing in the repo turns this on for you.

**You need:** `rg`, `git`, `tmux`, `perl` or `python3`, `zsh`, `cargo-nextest` and
`cargo-audit`. To cut a release you also need `gh`, `jq` and Docker. `nix develop` gives
you all but `perl`, `python3`, `zsh` and Docker.

**Driving the real binary without credentials.** `cargo run -p hotl-testkit --example
fake_anthropic -- script.jsonl` starts a scripted Anthropic SSE server on loopback and
prints its URL (one JSON reply per line; see the example's header for the shapes). Point a
real `hotl` at it with `ANTHROPIC_API_KEY=x HOTL_ANTHROPIC_BASE_URL=http://127.0.0.1:PORT`
and a throwaway `XDG_CONFIG_HOME`/`XDG_DATA_HOME`/`HOME`, in a detached tmux
(`tmux -L x -f /dev/null new-session -d -x 80 -y 24 …`, then `capture-pane -p`). The
terminal-level scenarios in `crates/hotl/tests/tmux_smoke.rs` do exactly that; they skip
with a printed reason where tmux is absent, and `HOTL_TMUX_SMOKE=required` (the Linux CI
leg) turns a skip into a failure, so run it that way to prove the smoke really ran.

**The Rust version is pinned.** `rust-toolchain.toml` names the exact Rust release CI
and rustup use. Nix ignores that file and takes rustc from `flake.lock`, so the two move
together: a change that bumps one bumps the other to the same version. The `msrv` CI job
is the one exception; it checks the build at the `rust-version` in `Cargo.toml`.

CI is also the release gate: a version tag is not created until CI is green on
the exact commit being tagged, and the crates.io publish re-checks it. The jobs that
must be green (or skipped because nothing they test changed) are `fmt`, `changes`,
`watch`, `harness`, `harness-variants`, `harness-windows`, `harness-macos`, `msrv`, `docs`
and `audit`;
`scripts/wait-for-ci.sh` holds the list. The `nix` legs are not part of the gate.
`audit` also runs every day from `nightly.yml`, under the same job name, so an advisory
published after the push still stops the tag. The scheduled runs live in their own file so
they never add a second `changes` result to the commit.

Local conventions on top of that:
- **No function over ~60 lines.** Long functions get split; the codebase holds to this.
- **Errors are prompts.** Every error string a model can see must instruct it what to do next (a tested invariant).
- **No string-sniffing for provenance.** Injected items carry a `SyntheticReason`; never parse text to learn where something came from.
- **Forward-compat serde on anything persisted** (`#[serde(other)] Unknown`, default + skip-when-none).
- **Rust practices** — idiomatic and warning-clean; no `unsafe` without a written justification.
- **Terminal-level claims go in `crates/hotl/tests/tmux_smoke.rs`.** Wait-for-substring is the assertion; a full-frame golden is evidence only for a frame at rest (the strip's resting wave). Moving parts are masked by `hotl_testkit::tmux::normalize_rows`.
- **Tests are golden and deterministic.** The engine is tested by driving the real actor/turn/persistence stack with a scripted provider (`hotl-testkit`) and asserting on the normalized log. Add a scenario there for behavior changes. The engine's integration tests live in `crates/hotl-testkit/tests/it/`, not under `hotl-engine`: `hotl-engine` cannot list `hotl-testkit` as a dev-dependency, because the testkit depends on the engine and that loop sends `nix flake check` into infinite recursion.
- **Where test equipment lives.** Equipment that needs only a crate's public surface lives in `hotl-testkit`. Equipment that needs a crate's insides lives in that crate behind a feature named `testing`, off by default and turned on only from `[dev-dependencies]` and from `hotl-testkit`. Nothing test-only is reachable in a default build: the `harness` job fails if `cargo tree -p hotl -e normal,features` shows a `testing` feature, and `nix flake check` fails (the `hotl-no-testing-feature` check) if the Nix build of `hotl` turns one on.

## Comments that assert a guarantee

A comment claiming a behavioural or safety property must say which of two things it is:

```rust
// INVARIANT: <property>. Enforced by <test name>.
// INVARIANT (unimplemented — see <plan>): <property>.
```

A bare prose guarantee with neither marker nor a named test is a defect. Name the test after the mechanism, not the aspiration — a test named for a property the code cannot have is worse than no test, because it stops the next reader from checking.

The change that implements a deferred property retires its `(unimplemented …)` marker in the same commit, replacing it with the enforced form naming the test. An unretired marker is a stale claim and gets fixed like one.

## Security-relevant changes

Read [docs/SECURITY.md](docs/SECURITY.md) first. Anything touching the permission gate, the sandbox, allow-rules, the untrusted-content envelope, or data-at-rest needs its routing-table row updated in the same PR. "Defaults are the safety design" — a change that weakens a default needs an explicit rationale.

## Reporting a vulnerability

Do **not** open a public issue for a security bug. Use GitHub private security advisories on the repo, or email the owner (address in the README once public). Coordinated disclosure, 90-day default window. Good-faith research against your own installation is welcome.

## Commits and PRs

Scoped, revertible commits with a clear subject (`feat(engine): …`, `fix(tools): …`, `docs: …`). When you make a design call, write the rationale into the PR — decisions count only once written down.
