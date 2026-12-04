---
title: 'Updating hotl'
description: How `hotl update` works, what it verifies, and what it refuses to touch.
---

```
hotl update                  # install the latest release
hotl update --check          # look, don't touch
hotl update --version 0.8.0  # install a specific release (including older)
hotl update -y               # don't ask before replacing the binary
hotl update --allow-unattested  # skip the build attestation check (old releases)
```

hotl contacts the release feed **only when you run this command**. There is no
background check, no startup probe, and nothing to turn off.

Before replacing anything it asks, showing the path and both versions. There is
no prompt to answer when there is nothing to do — an already-current install
just says so. Without a terminal on stdin (a script, CI) it will not guess:
pass `-y`, or it stops and tells you to.

## It replaces only what it installed

A self-replacing update is right for a binary that was dropped on disk with no
bookkeeping. It is wrong everywhere else — overwriting a `cargo install`ed
binary leaves `~/.cargo/.crates.toml` claiming the old version, and the next
`cargo install` silently reverts you.

So `hotl update` works out how this copy got here and acts accordingly:

| Installed via | `hotl update` does |
|---|---|
| the installer script, or a tarball you unpacked | replaces the binary in place |
| `cargo install hotl` | prints `cargo install --locked hotl` |
| `nix profile install` | prints `nix profile upgrade hotl` |
| Homebrew | prints `brew upgrade hotl` |
| a source build (`target/release/hotl`) | prints `git pull && cargo build --release` |

The installer script and `cargo install` both put the binary in
`~/.cargo/bin/hotl`, so the path alone can't separate them — hotl checks
whether cargo's own `.crates.toml` records `hotl`.

`--check` works the same everywhere: it reports the available version whatever
installed this copy, and never writes.

## What it verifies

1. Reads `dist-manifest.json` from the release over HTTPS. That names the
   version, the archive for your platform, and its SHA-256.
2. Downloads the archive and checks that SHA-256 **in process, before
   decompressing anything**. The gzip and tar readers only ever see bytes that
   already matched.
3. Checks the archive's **build attestation** (below) before unpacking it.
4. Unpacks only the executable, refusing absolute or `..` paths.
5. Writes it beside the current binary, runs `--version` on it, and requires
   the expected version before going further. A truncated or wrong-architecture
   download is caught here, while your working binary is still in place.
6. Renames the new file over the old one. The rename is atomic and safe while
   hotl is running — the live process keeps its own copy open.

Any failure leaves the original binary untouched.

### The build attestation

The checksum travels in the same document, from the same host, over the same
TLS connection as the archive. It catches a corrupted or truncated download,
but anyone who could replace the archive could replace the hash next to it.

So hotl also checks who built the archive. Every release archive gets a
GitHub build attestation: a statement, signed during the release run, that
names the archive's SHA-256. `hotl update` fetches it from `api.github.com`
and checks it inside hotl, with no other tool needed:

- the signature is valid and its certificate comes from Sigstore (the roots
  are built into hotl);
- the statement names the hash of the bytes just downloaded;
- it was signed in the `nrakochy/hotl` repository by the release workflow
  (`.github/workflows/release.yml`) for the tag being installed.

Someone who controls only the download host cannot make such an attestation.
If the check fails, nothing is installed:

```
update refused: the download has no valid build attestation from nrakochy/hotl (none published). Nothing was installed.
```

The reason in brackets is one of `none published`, `signature not valid`,
`signed by a different repository or workflow`, or
`could not reach api.github.com: <error>`.

Releases made before attestations started have none, so updating to one of
them needs `--allow-unattested`. That installs on the checksum alone and says
so:

```
WARNING — installing without a build attestation; only the checksum was checked.
```

There is no config setting for it; it applies to the one run.

What this does not cover: someone who takes over the repository's release
workflow can still sign a release. A key kept offline would cover that, and
it is not shipped. If Sigstore changes its roots, updates are refused until a
hotl release carries the new ones; `--allow-unattested` gets you to it.

## Refusals

- **`security-enforced` builds.** The published binaries are ordinary builds.
  Replacing an enforced binary with one would quietly drop the enforced
  posture, so hotl refuses and tells you to rebuild.
- **Platforms with no published binary.** Releases cover macOS (arm64, x86_64)
  and Linux glibc (arm64, x86_64). On musl or anything else, build from source.
- **Releases before the `.tar.gz` switch.** Archives up to v0.7.1 were
  `.tar.xz`, which this build does not decode. `hotl update --version 0.7.0`
  says so and points at the installer script.
- **An unwritable install directory.** hotl reports which directory needs to be
  writable. It never escalates privileges on its own.
- **A download with no valid build attestation.** See above; `--allow-unattested`
  overrides it for one run.

## Notes

- `hotl update` does not consult `[network].egress`. That setting governs what
  the *agent* may reach; this is a command you typed.
- A plain `hotl update` never moves you onto a prerelease. `--version` does.
- The binary is replaced, not your config or session data. To remove those, see
  [uninstall](../uninstall/).
