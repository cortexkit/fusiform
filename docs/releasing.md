# Releasing Fusiform

This page covers GitHub releases of the `ck-fusiform` and `ck-models` binaries,
driven by `.github/workflows/release.yml`. Signed catalog releases served from
`https://models.cortexkit.io` are separate (see `architecture.md`), and
`fusiform-protocol` has its own crates.io workflow (`fusiform-protocol-v*` tags).

## Before tagging

1. Set `version` for `fusiform-module` in `crates/fusiform-module/Cargo.toml`
   (and the matching entry in `Cargo.lock`) to the version being released. On a
   tag push, the tag must be `v<version>` with that exact version.
2. Set `FUSIFORM_REQUIRES_CORE` in `.github/workflows/release.yml` to the
   confirmed `MAJOR.MINOR.PATCH` core floor. `scripts/release/assets.py` writes
   it into `release-manifest.json` as `requires_core`, and the release text says
   the module needs that core version or newer. The macOS app needs core
   0.25.37 or newer, so the floor never goes below that.
3. Write the change file for every version after `0.1.0`:
   `.cortexkit/release-notes/v<version>.md` (for example
   `.cortexkit/release-notes/v0.2.0.md` for version `0.2.0`). Use a few Markdown
   lines for people who use Model Catalog, not a list of commits. A first-level
   heading on the first line is dropped because the release text supplies its
   own `## What's new` heading. The file must be non-empty. `0.1.0` is the first
   public version and needs no change file; leave `first-version` at `0.1.0` in
   the workflow. Because `.gitignore` ignores `.cortexkit/*` for agent working
   files, stage this file with `git add -f`; `scripts/check-cortexkit-layout.sh`
   explicitly allows `.cortexkit/release-notes/` paths.
4. Land the commit on `master` and wait for a green push run of `ci.yml` on that
   exact commit (including `Test (ubuntu)`).

## Release ZIPs

`ck-fusiform-darwin-arm64.zip` contains only the signed and notarized
`Model Catalog.app`. Its executable is `Contents/MacOS/ck-fusiform` and its
`THIRD-PARTY-NOTICES.md` is under `Contents/Resources/` inside the app. Keep the
bundle intact when running the signed executable. The macOS `ck-models` ZIP
and all Linux and Windows ZIPs still contain a standalone executable and
`THIRD-PARTY-NOTICES.md` at the root. ZIP and `.sha256` filenames are unchanged.

A program whose `--version` says `trial` is refused. It was built with the feature
`trial-key-list`, trusts a public test key and is for test computers only
([`scripts/trial-key-list/`](../scripts/trial-key-list/README.md)).

## Rehearse without publishing

Run the **Release** workflow manually (`workflow_dispatch`) from GitHub Actions.
A rehearsal builds and tests all five target triples, signs and notarizes the
macOS archives, verifies checksums and the manifest, and generates the release
title and text. It does not publish a GitHub release.

A rehearsal skips the HTTP check of `https://docs.cortexkit.io/fusiform/`, so it
passes before the docs site answers there. The text needs `requires_core` in the
manifest in a rehearsal, too. Check
the generated title and text on the run's Summary page (written by the
`assemble` job), or download the `release-text` artifact (`title.txt` and
`text.md`). A missing change file for a version after `0.1.0` fails the rehearsal
too, so write it first.

## Publish a tag

Push a tag `v<version>` that matches the `fusiform-module` crate version:

```sh
git tag v0.1.0 <commit-on-master>
git push origin v0.1.0
```

Publishing runs only for tag pushes (`push` to `v*` with `github.ref_type == 'tag'`).
Before creating a release, `verify` requires `FUSIFORM_REQUIRES_CORE` to be set
(`assets.py check-floor`), requires the tagged commit to be an ancestor of
`origin/master`, and requires a green push `ci.yml` run on `master` or a
`train/*` branch whose `Test (ubuntu)` job succeeded. The `assemble` job checks
the full archive and checksum inventory and verifies `release-manifest.json`.

The release title and text are written by the shared
`cortexkit/commons/.github/actions/release-text` step after
`release-manifest.json` is generated, and passed to `gh release create` from the
`release-text` artifact:

- The heading of `docs/module/fusiform.md` gives the plain name (`Model Catalog`),
  and the first sentence of its opening paragraph says what the module does.
- `requires_core` in `release-assets/release-manifest.json` gives the minimum
  CortexKit version.
- The text links to `https://docs.cortexkit.io/fusiform/`. A tag run fails unless
  that address answers HTTP 200 when `assemble` runs. The docs site takes
  `module-fusiform.md` from the module's newest release.
- For `0.1.0` the text ends with the docs link. For every later version it adds
  `## What's new` from `.cortexkit/release-notes/v<version>.md`; a missing or
  empty file stops the release.

`publish` creates a draft release from the files in `release-assets/`, using the
generated title and notes from `release-text/`. It then
downloads the draft's assets to compare them byte-for-byte with `release-assets/`,
checks that the tag still points at the verified commit, and only then marks the
release published and `--latest`. If publication is withheld for Windows via
`FUSIFORM_PUBLISH_WINDOWS`, the Windows archives are still built and verified
and simply left out of `release-assets/`.
