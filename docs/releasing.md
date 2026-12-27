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

## Make the packages

Run the **Release** workflow manually (`workflow_dispatch`) on the commit to release. It
builds and tests all five target triples, signs and notarizes the macOS archives, starts
them on the oldest supported macOS, verifies checksums and the manifest, and generates the
release title and text. It publishes nothing.

**These are the files that people get.** Download the artifact `release-assets` and try it
before tagging. The tag builds nothing: it publishes the files of the one successful manual
run on its commit. If there are two, nobody can tell which was tried, and the tag stops
until the other run is deleted. GitHub keeps the artifact for 90 days.

This run doesn't check `https://docs.cortexkit.io/fusiform/`, so it passes before the docs
site answers there. Check the title and text on the run's Summary page. A missing change
file for a version after `0.1.0` fails this run too, so write it first.

## Rehearse publishing

Once the packages are there and the commit has landed with a green CI run, start the
workflow again on the same commit with `rehearse_publishing`. It does everything that a tag
does, up to a complete draft release, compares the uploaded files, and deletes the draft.
Only the check of the docs page and making the draft public are left out.

## Publish a tag

Push a tag `v<version>` that matches the `fusiform-module` crate version:

```sh
git tag v0.1.0 <commit-on-master>
git push origin v0.1.0
```

Publishing runs only for tag pushes (`push` to `v*` with `github.ref_type == 'tag'`).
Before that, `verify` requires `FUSIFORM_REQUIRES_CORE` to be set
(`assets.py check-floor`), requires the tagged commit to be an ancestor of
`origin/master`, and requires a green push `ci.yml` run on `master` or a
`train/*` branch whose `Test (ubuntu)` job succeeded. `assets.py tested-run` finds the
manual run, and `assets.py check-release` checks its files, page and manifest against the
commit.

Each release also publishes `causes-fusiform.json` (exactly the bytes from
`ck-fusiform --causes`) and `causes-fusiform.json.sha256`. Before publishing,
the workflow copies the causes list from the newest published release and runs
the Rust compatibility test against that copy. The copy is refreshed on each
publish attempt; the check passes if the latest release has no list yet.
To run it locally with a downloaded list, set `FUSIFORM_RELEASED_CAUSES` to the
copy's path and run
`cargo test --locked -p fusiform-module --test causes released_causes_stay_compatible`.

The release title and text are written by the shared
`cortexkit/commons/.github/actions/release-text` step after
`release-manifest.json` is there, and passed to `gh release create`:

- The heading of `docs/module/fusiform.md` gives the plain name (`Model Catalog`),
  and the first sentence of its opening paragraph says what the module does.
- `requires_core` in `release-assets/release-manifest.json` gives the minimum
  CortexKit version.
- `restore` in `release-manifest.json` sits beside `stores` and is always written:
  `{"how": "copy"}` tells CortexKit's Backup and Restore that `store.db` can be put
  back by copying the backed-up file over the module's database (with the module
  stopped and its old SQLite sidecar files removed). Released readers pass over
  manifest members they do not know; putting backups back this way takes effect
  when the service reads the member.
- The text links to `https://docs.cortexkit.io/fusiform/`. A tag run fails unless
  that address answers HTTP 200 then. The docs site takes
  `module-fusiform.md` from the module's newest release.
- For `0.1.0` the text ends with the docs link. For every later version it adds
  `## What's new` from `.cortexkit/release-notes/v<version>.md`; a missing or
  empty file stops the release.

`publish` creates a draft release from the files in `release-assets/`. It then
downloads the draft's assets to compare them byte-for-byte with `release-assets/`,
checks that the tag still points at the verified commit, and only then marks the
release published and `--latest`. A tag run that stopped halfway can be started again: it
replaces its own draft, and refuses if the version is published already.
