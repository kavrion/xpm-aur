# xpm-aur

A Rust AUR helper for X (Kavrion). It queries the AUR, resolves dependencies,
builds source packages with `makepkg`, and performs every package transaction
through **xpm** instead of pacman.

`xpm-aur` is a companion to xpm, not a replacement for pacman. `makepkg` still
comes from the pacman package when source builds are needed (optional build
tool, not a transaction backend), and builds still execute the PKGBUILD as
bash.
What changes is the transaction backend: xpm owns installs, removals and the
package database, and AUR metadata lives in a small, explicit sidecar.

> Status: MVP. The common daily workflows are implemented and tested. AUR
> signature/attestation policy and a public binary cache are future work.

## Features

- Combined official + AUR search and package information (`--aur`/`--repo` to restrict).
- Recursive dependency resolution across official repositories and AUR.
- `provides`, version constraints, conflicts, replacements and split packages.
- Build order for AUR package bases; independent bases build in parallel while
  xpm installs and state updates stay sequential.
- Builds through `xpm build` in clean chroots prepared with `xpm bootstrap` and
  entered with `arch-chroot`. One shared `base-devel` template is reused per
  architecture; each build gets a cheap disposable copy (btrfs snapshot,
  reflink or overlayfs) and shares xpm's package cache and sync database.
- xpm installs the resulting packages.
- Installs, removes and upgrades through xpm.
- Records `origin=aur` in xpm's native local database and tracks the AUR base,
  version, git commit, PKGBUILD/.SRCINFO hashes, source pins/checksums,
  built-artifact hashes and a reviewable PKGBUILD snapshot in the state
  sidecar (`$XDG_STATE_HOME/xpm-aur/state.json`).
- Kavrion-aware resolution: when the host opted into Kavrion, blocked Arch
  kernel candidates are hidden and the configured kernel provider is preferred
  for `linux` dependencies; `xpm-aur kavrion [--json]` reports the active
  profile/provider. Transactions always go through xpm's native DB.
- `--devel` rebuilds VCS packages when HEAD changes.
- `adopt` imports AUR packages installed by yay or another helper.
- `getpkgbuild` clones/updates AUR PKGBUILDs for inspection.
- Foreign/installed queries (`-Qm`) and `--nocheck`.
- yay/pacman-style command forms: `-S`, `-Syu`, `-Ss`, `-Si`, `-Rns`, `-Qm`, `-Sc`.

### Progress bars

xpm-aur has its own phase bars, separate from xpm's package progress:

- `sync` and `resolve` → cross fill `[xxxxxxxxxx----------]`;
- `checkout`, `building` and `installing` → slash fill
  `[//////////----------]`.

Downloads performed through xpm use xpm's own cross-fill download bars. There
is no combined progress line.

## Install

From source:

```bash
cargo build --release
sudo install -Dm755 target/release/xpm-aur /usr/local/bin/xpm-aur
```

From the X repository:

```bash
xpm install xpm-aur
```

Runtime requirements: current `xpm` (with clean-chroot `xpm build` support and
JSON build output), `git`, `base-devel`, `arch-install-scripts` (for
`arch-chroot`), and a normal user for building. xpm-aur invokes the configured
sudo command (`[commands] sudo`) for xpm transactions and for `xpm build`
chroot setup when the caller is not root; an empty sudo setting disables sudo,
and non-root mutating commands are rejected (except `--print`).

Run xpm-aur as a normal user. AUR builds run through `xpm build --chroot` in
clean chroots prepared with `xpm bootstrap` and entered with `arch-chroot`.
Root execution of builds is allowed only with chroot builds enabled; when
chroot builds are disabled (`--no-chroot` or `chroot = false`), root execution
is rejected instead of failing later in makepkg.

## Usage

```bash
xpm-aur search yay
xpm-aur info yay

xpm-aur install yay
xpm-aur install --print yay          # resolve and print the plan only
xpm-aur install --aur --rebuild foo-git
xpm-aur install --remove-conflicts foo-git
xpm-aur install -j 4 a b c            # build up to four bases at once

xpm-aur upgrade                      # xpm upgrade + AUR updates
xpm-aur upgrade --aur --devel        # AUR only, VCS HEAD checks

xpm-aur remove foo
xpm-aur remove -s foo                # recursive
xpm-aur remove -n foo                # purge config files

xpm-aur query
xpm-aur query --quiet
xpm-aur adopt                        # import yay-installed AUR packages
xpm-aur clean --all
```

Compatibility forms are accepted as well:

```bash
xpm-aur -S foo
xpm-aur -Syu --noconfirm
xpm-aur -Ss yay
xpm-aur -Si yay
xpm-aur -Rns foo
xpm-aur -Qm
xpm-aur -Sc
```

## How it works

1. `xpm sync` refreshes the sync databases.
2. The resolver reads installed packages from xpm's local database and official
   metadata from xpm's sync DB. Pacman's databases are read only with
   `--compat-pacman-db` or `[database] compat_pacman = true`.
3. Official packages are installed by xpm as one batch.
4. AUR package bases are cloned/updated and built with `xpm build` in clean
   chroots. Independent bases build concurrently (default: up to 2, or
   `--jobs`); dependency levels still build only after their prerequisites.
   Each finished base is installed with `xpm install` serially, so package
   transactions never overlap.
5. `xpm-aur` records the AUR base, commit, version, split outputs, source
   pins/hashes, built artifact hashes and curated PKGBUILD snapshot in
   `$XDG_STATE_HOME/xpm-aur/state.json`; xpm's local DB receives `origin=aur`.
6. `xpm-aur kavrion` reports the detected Kavrion profile, provider and blocked
   kernels when the host opted in. Resolution filters blocked Arch kernels and
   prefers the Kavrion provider for `linux` dependencies before handing every
   transaction to xpm.

Build and package caches live in `$XDG_CACHE_HOME/xpm-aur/`:

```text
build/       AUR git checkouts and makepkg work trees
packages/    built .pkg.tar.zst files
sources/     makepkg source cache
pkgbuilds/   reviewed PKGBUILD/.SRCINFO snapshots + provenance.json
```

`xpm-aur clean --all` also removes the shared chroot base at
`/var/lib/archbuild/xpm-aur` (configurable with `paths.chroot`); a plain
`clean` leaves chroots alone.

The chroot template is refreshed automatically after 7 days, when it is
missing or incomplete, or with `xpm build --chroot-refresh`. Build dependencies are
installed inside the disposable root by `xpm`; the host only receives runtime
dependencies in chroot mode.

## Configuration

Optional `~/.config/xpm-aur/config.toml`:

```toml
[aur]
rpc_url = "https://aur.archlinux.org/rpc/v5"
git_url = "https://aur.archlinux.org"

[commands]
xpm = "xpm"
sudo = "sudo"          # empty disables sudo for transactions

[build]
run_checks = true
chroot = true          # makepkg in a clean chroot via `xpm build --chroot`
chroot_refresh = false # force refreshing the shared base-devel template
chroot_ttl = 7         # days before the template is refreshed (0 = always)
chroot_nodeps = true   # xpm installs deps inside the chroot; makepkg --nodeps
extra_args = []
jobs = 2               # parallel AUR bases; 0 = auto (per-build jobs below)

[database]
compat_pacman = false  # also read pacman's local/sync DBs (explicit)
root = "/"             # host root for xpm DB and Kavrion policy (also --root)

[paths]
build = "~/.cache/xpm-aur/build"
packages = "~/.cache/xpm-aur/packages"
sources = "~/.cache/xpm-aur/sources"
cache = "~/.cache/xpm-aur"
chroot = "/var/lib/archbuild/xpm-aur"
state = "~/.local/state/xpm-aur/state.json"
```

Command-line flags override the file; `XPM_AUR_CONFIG`, `XPM_AUR_STATE` and
`XPM_AUR_CACHE` are also honoured.

`jobs` (or `--jobs`/`-j`) controls how many AUR package bases build
concurrently; `0` uses the automatic default. Each clean-chroot `xpm build`
chooses its own internal build jobs from host RAM: `1` below 10 GiB,
`min(CPUs, 4)` below 16 GiB and `min(CPUs, 8)` otherwise. A positive integer
`XPM_BUILD_JOBS` overrides that per-build heuristic. The selected value is
exported to the build as `MAKEFLAGS=-j<jobs>`, `CARGO_BUILD_JOBS` and
`CMAKE_BUILD_PARALLEL_LEVEL`.

## Safety

- AUR PKGBUILDs are untrusted executable bash. Review them before building.
  Builds run in a clean chroot by default (`xpm bootstrap` plus `arch-chroot`),
  but the chroot is not a security sandbox against hostile build scripts.
- `xpm-aur` never runs `makepkg` directly and never calls `pacman` to install.
  AUR builds go through `xpm build` in clean chroots; root execution of builds
  is rejected when chroot builds are disabled (`--no-chroot` or
  `chroot = false`), and non-root runs use the configured sudo command for xpm
  transactions and chroot setup.
- `xpm-aur` does not sign or publish built packages. Use the `xpkg`/`xpm`
  signed repository workflow to publish built artifacts.
- Normal users need root or a configured `sudo` command for xpm transactions;
  xpm-aur also takes a per-user operation lock next to the state file and
  serializes installations on the state lock. xpm's transaction lock uses
  `flock(2)` with a readable lock file, so root-owned locks do not cause
  `Permission denied` for xpm-aur.
- Do not run `xpm-aur` and yay/pacman concurrently when pacman compatibility is
  enabled. In the native flow xpm-aur reads/writes xpm's DB only; explicit
  compatibility mode can take pacman's `db.lck` while mirroring.

## Differences from yay

- Transactions go through xpm; yay uses libalpm.
- `xpm-aur` requires `makepkg` but does not use pacman for install/remove.
- Pacman's databases are opt-in (`--compat-pacman-db`); yay relies on them by
  default. `-Qm`/`adopt` therefore see xpm-managed packages unless compatibility
  mode is enabled.
- The state sidecar is explicit and readable; yay relies on the pacman DB.
- The compatibility layer covers common forms, not every yay flag. Native
  `xpm-aur` subcommands are the source of truth.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The workspace is split into a pure core and adapters; see
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Command compatibility is
documented in [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md).
