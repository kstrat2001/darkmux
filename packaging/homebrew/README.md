# Homebrew packaging

This directory holds darkmux's Homebrew formula and its companion wrapper
script. They live here in the main repo as the **source of truth** — the
actual operator-facing tap (`kstrat2001/homebrew-tap`) is a thin repo
that pulls these files in.

Tracking: [#618](https://github.com/kstrat2001/darkmux/issues/618).

## Files

- **`darkmux.rb`** — the formula. Pinned to the latest stable release (url, sha256 and
  `DARKMUX_COMMIT`) with a `head` block for `--HEAD` installs from main. `brew style`-clean.
- **`darkmux-serve-wrapped`** — keychain-aware wrapper for
  `brew services start darkmux`. Reads `DARKMUX_REDIS_URL` from macOS
  Keychain at process-start so the password never lives in the launchd
  plist. Falls back to single-machine mode (no Redis URL) if the keychain
  item doesn't exist.

## Operator install path

The tap exists at [kstrat2001/homebrew-tap](https://github.com/kstrat2001/homebrew-tap)
(created 2026-06-04):

```bash
brew tap kstrat2001/tap
brew install darkmux                  # stable release (or --HEAD for latest main)
brew services start darkmux           # optional — runs serve under launchd
```

See the [always-on hub guide](../../docs/guide/always-on-hub.html) for the
full hub-posture setup (Redis hardening, audit substrate, log rotation,
daily integrity check) that composes on top of the brew-managed service.

The tap-side README, LICENSE, and BOOTSTRAP docs (source-of-truth for what
gets pushed into the tap repo) live at `tap-bootstrap/` in this directory.

## Keeping the tap in sync with the main repo

The source-of-truth formula is here at `packaging/homebrew/darkmux.rb`; the
tap is downstream and PULLS it. Nothing in this repo writes to the tap, and the
pull needs no stored credential: it reads a public file, and the tap's own
`GITHUB_TOKEN` opens the PR.

**A. The tap's own workflow** (default): `sync-from-upstream.yml` in
`kstrat2001/homebrew-tap` compares its formula with the one on this repo's
`main` every 6 hours and opens a PR in the tap when they differ. To sync now
instead of at the next poll, start it by hand, then merge the PR it opens:

```bash
gh workflow run sync-from-upstream.yml --repo kstrat2001/homebrew-tap
gh pr list --repo kstrat2001/homebrew-tap
```

After the merge, `brew upgrade darkmux` installs the new release. Check what the
tap serves with `python3 scripts/verify-tap-pin.py --tag v<version>`.

**B. Manual fallback** (when the workflow fails): copy the file and open a PR in
the tap repo.

```bash
cd /path/to/homebrew-tap           # or wherever you've cloned the tap
git checkout -b sync-formula
cp /path/to/darkmux-public/packaging/homebrew/darkmux.rb Formula/darkmux.rb
git diff Formula/darkmux.rb            # sanity check
git commit -am "sync: formula pulled from darkmux@<sha>"
git push -u origin sync-formula && gh pr create --fill
```

## Future: bottling per release

Track in [#618](https://github.com/kstrat2001/darkmux/issues/618) item 3.
The bottling workflow lives IN THE TAP REPO (not here) per Homebrew
convention — once Cargo.toml ships a real semver tag and the tap gains a
release-tag workflow that builds bottles for `arm64_monterey`, `ventura`,
`sonoma`, `sequoia` and uploads to the tap's GitHub releases, operators
can drop `--HEAD` and install pre-compiled binaries in ~5 seconds. See
[Homebrew's bottle-building guide](https://docs.brew.sh/Bottles) for the
template; the `Homebrew/actions/setup-homebrew` action is the starting
point.

## Updating the formula

When the formula needs changes (new dependencies, service block tweaks,
caveat updates, etc.):

1. Edit `darkmux.rb` in this directory.
2. Test locally:
   ```bash
   # Create a local tap if you don't already have one
   brew tap-new --no-git kstrat2001/tap
   TAP_DIR=$(brew --repository)/Library/Taps/kstrat2001/homebrew-tap
   mkdir -p "$TAP_DIR/Formula"

   # Copy your edits into the tap
   cp packaging/homebrew/darkmux.rb "$TAP_DIR/Formula/"

   # Audit
   brew audit --strict kstrat2001/tap/darkmux

   # Install + verify
   brew uninstall darkmux 2>/dev/null || true
   brew install --HEAD --build-from-source kstrat2001/tap/darkmux
   brew services info darkmux         # confirm plist generated correctly
   /opt/homebrew/bin/darkmux --version
   ```
3. Once verified, merge the change to `main` in this repo. The tap picks it up as
   described above.

## What this DOESN'T solve

The hub guide [always-on-hub.html](../../docs/guide/always-on-hub.html)
spells these out in detail — repeated here so the formula's scope is
explicit:

- **`DARKMUX_AUDIT_DIR`** — opt-in hash-chained audit sink; operator runs the
  `/darkmux-enable-audit` skill.
- **Log rotation** (newsyslog) — formula sets log paths under
  `var/log/darkmux/` but rotation policy is operator preference.
- **Daily integrity-check launchd plist** — too specific to the audit
  substrate posture to live in a public formula.
- **Redis hardening** (AOF, memory cap, bind decision, requirepass) — the
  formula's caveats point at the guide; the operator runs the hardening.
