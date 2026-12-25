# Releasing Kairn

The release unit is the whole workspace: the app, the `kairn` CLI, and kairn-core share
one version, set once in the root `Cargo.toml` under `[workspace.package]`. The vendored
gpui-terminal fork is versioned independently and is not released on its own.

## Branches

`main` is always the latest release. Work happens on the long-lived `dev` branch; a
release merges `dev` into `main` and tags the `release: <version>` commit.

## During development

User-facing changes are drafted in `release-notes/UNRELEASED.md` as they land, following
the copy rules at the top of that file. Commits are the raw ledger; the unreleased file
is the curated one.

## Cutting a release

1. Run `scripts/check.sh` on `dev` and go on only when it passes. It checks that the tree
   is clean and level with `origin/dev`, runs every test, searches for text that must not
   be public, and checks that the version agrees everywhere it is written.
2. Curate `release-notes/UNRELEASED.md`: rewrite to the copy rules, drop empty sections.
3. Bump `version` in the root `Cargo.toml` (`[workspace.package]`) and run
   `cargo build` so `Cargo.lock` picks it up.
4. Move the curated notes to `release-notes/<version>.md` and reset `UNRELEASED.md` to
   its empty template.
5. Prepend the same notes to `CHANGELOG.md` under a `## <version> (YYYY-MM-DD)` heading.
6. Build the artifacts (see Packaging below).
7. Commit as `release: <version>` on `dev`, merge `dev` into `main`, tag that commit
   `v<version>`, and push `main`, `dev`, and the tag.
8. Create a GitHub release from the tag with the notes as the body, attaching the
   `.dmg`, `.AppImage`, and `.deb`.

Versions are semver-shaped but pre-1.0: each release normally bumps the patch digit by
one; the minor digit moves only for a deliberate milestone.

## Packaging

Artifacts are built with [cargo-packager](https://github.com/crabnebula-dev/cargo-packager)
(`cargo install cargo-packager`); config lives in `crates/kairn-app/Cargo.toml` under
`[package.metadata.packager]`. Each build first runs `scripts/prep-binaries.sh`, which on
macOS produces a universal (Apple Silicon + Intel) binary and on Linux a native one.

**macOS** — `./scripts/package-macos.sh` builds `dist/Kairn-<version>.dmg`, signed with a
Developer ID identity and notarized + stapled. It needs a `Developer ID Application`
certificate and a notarytool keychain profile (override `SIGN_IDENTITY` / `NOTARY_PROFILE`,
or run `SIGN=0 NOTARIZE=0 ./scripts/package-macos.sh` to build an unsigned bundle). Verify
with `spctl -a -vvv dist/Kairn.app` and `xcrun stapler validate dist/Kairn-<version>.dmg`.

**Linux** — run `./scripts/package-linux.sh` on a Linux machine (no cross-compiling from
macOS) to build the `.deb` and `.AppImage` into `dist/`. No signing is involved. The build
needs the dev headers listed in the README.
