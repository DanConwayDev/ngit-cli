# Publishing releases

`ngit release` publishes NIP-82 Software Application, Software Asset, and
Software Release events linked to the current repository. The default project
manifest is `.ngit/release.yaml` (singular).

## Portable release archives

`.ngit/nix/workflows/archives.yaml` builds the real portable release binaries
only on explicit manual requests or as a dependency of `release-prep.yaml`,
without publishing a release. Ordinary PRs and main pushes run Rust CI without
starting all five archive builds.
Linux providers build the three Linux archives with Zig and Windows MSVC with
cargo-xwin. The Apple Silicon provider builds both macOS slices and combines
them into the universal archive. No ARM Linux or Intel Mac provider is needed.

All five jobs export the archive and a source/target/version/checksum report.
Linux reports identify Zig; Windows reports identify cargo-xwin and the SDK
components. The Windows SDK is pinned to 10.0.26100 and only x86_64 is fetched.
OpenSSL source is a checksum-pinned Nix input, shared with the standalone
release helper; the archive command does not download it at runtime.
The collection job consumes the provider-verified inputs, checks the complete
set, and exports `release` with `SHA256SUMS` and `builds.json`. Internal names
are independent of branch and tag so compatible exact-commit results can be
reused. The tag publisher adds the release tag to the filenames without
rebuilding or repacking their contents.

Use the exact commit's `ngit ci status --json` results to retrieve artifacts.
A passing build establishes packaging and the recorded smoke checks, not full
native Windows or ARM Linux runtime coverage. Windows user acceptance may
follow release; it does not block this migration. No new Windows provider is
required. GitHub Actions does not build or publish binaries on tags.

To request archive builds alone for diagnosis:

```sh
ngit ci trigger <coordinator-npub> HEAD \
  --workflow .ngit/nix/workflows/archives.yaml --json
```

The workflow must exist in the published commit. PR jobs require hardware VM
providers and receive no release secrets. After collection, `publisher-check`
validates publication inputs, then extracts the verified static Linux CLI and
checks its release command without a tag or credentials. Publication uses the
same shipped binary; it does not compile another CLI. Cold archive builds may
need the coordinator timeout budget described under macOS checks.

## Prepare once, then promote the exact commit

`release-prep.yaml` is the manual release-preparation workflow. It runs Linux
Rust CI, Apple Silicon package/unit/CLI/HTTPS checks, all five archive builds,
collection, Cargo crate packaging and the publisher check. Crate packaging
checks archive creation without credentials; the tag publisher still runs
Cargo's package build verification. Its `ready` job validates the release plan
and shipped CLI, then retains an unchanged copy of the archives for publication.
This produces the real release binaries, not disposable rehearsal builds.

Start from current canonical main, incorporating any reviewed feature PRs
before preparation. Create the version/changelog commit on an ordinary
maintainer release branch, not a `pr/` branch. Publishing this ordinary branch
makes the commit reachable and gives the manual run a non-PR execution context;
the coordinator deliberately separates PR execution from release reuse.

```sh
git fetch origin main
git switch -c release-prep/vX.Y.Z origin/main
# Update Cargo.toml, Cargo.lock and CHANGELOG.md, then commit:
git commit -m 'chore: release vX.Y.Z'
git push origin HEAD:refs/heads/release-prep/vX.Y.Z
release_commit=$(git rev-parse HEAD)
ngit ci trigger <coordinator-npub> "$release_commit" \
  --workflow .ngit/nix/workflows/release-prep.yaml \
  --ref refs/heads/release-prep/vX.Y.Z --json
ngit ci status "$release_commit" --json
```

Require a successful result for this exact manual **release-prep workflow**,
including its dependency runs and `ready` artifacts. A published trigger or a
successful standalone archive build is not approval. Do not launch another
archive run alongside prep: prep already requests all its prerequisites.
Standalone macOS and archive workflows remain available for diagnosis.

After prep passes, promote the same commit without creating another commit:

```sh
git fetch origin main
git merge-base --is-ancestor origin/main "$release_commit"
git switch main
git merge --ff-only "$release_commit"
test "$(git rev-parse HEAD)" = "$release_commit"
git tag -a vX.Y.Z "$release_commit" -m 'Release vX.Y.Z'
```

Stop if either ancestry or fast-forward validation fails. Do not use a merge
commit, squash, rebase or force-push to promote a prepared release. Incorporate
required main changes on the preparation branch and run prep on the new commit.
Likewise, any fix or version/changelog edit invalidates the previous approval.
An unchanged commit does not need a second prep run just because its branch
moves to main. The annotated tag has its own object ID, but `reuse: commit`
uses the commit it peels to.

For a stable release, fast-forward `stable` to this tag as described in
AGENTS.md, then push `main`, `stable` and the annotated tag to both release
remotes. Release candidates push only `main` and the tag and leave `stable`
unchanged. Keep the prep result and artifacts available until publication has
completed. A successful run is reusable only under compatible coordinator,
trust, selection-policy and dependency-attempt bindings, as described below.

## Tag publication on ngit-ci

`.ngit/nix/workflows/binary-release.yaml` runs on `v*` tag pushes. It requires
`release-prep.yaml` at the exact tag commit and consumes its `prep.ready`
archive set. The coordinator reuses the compatible retained manual release prep
and its exact dependency attempts; no release rebuild or repacking is needed.
The NIP-82 `publish` job runs first, followed by GitHub `mirror`, then
`update-gh-setup` and `update-docs` independently. These are separate jobs so
each stage can be retried.

The prep workflow's approval job refuses automatic or tag-context execution.
Without a compatible green pre-tag prep, automatic dependency admission
may run checks/builds, but cannot approve them and cannot publish a release.
Reuse requires the same coordinator, commit, workflow bytes, trust/selection
policy and dependency attempts. A changed policy, newer prerequisite attempt,
or lost coordinator history requires a fresh manual branch prep. PR-context
results cannot substitute for a maintainer branch prep run, even at the same
commit. Use the ordinary release branch above; its approved commit can be
fast-forwarded to main without changing the execution identity. If a tag run
already bound to a failed prep run, rerunning it retains that failure; it
cannot adopt a later prep run. Confirm approval before creating the tag.
Do not force-move or recreate a product tag, or manually trigger the whole
publication graph: fresh manual triggers rerun dependencies in tag context,
which the pre-tag approval guard deliberately rejects.

The NIP-82 job checks the package version, all five archives, source commit,
checksums and changelog before reading credentials. Provider checkouts omit
tags, so it fetches the named tag with a bounded timeout, requires an annotated
tag and verifies its peeled commit against the allocated commit and checkout.
It preserves the tag date and prerelease channel when publishing through
`.ngit/release.yaml`. Canonical assets are uploaded to Blossom; the manifest
does not depend on a GitHub mirror being available.

Configure `NGIT_PUBLISHER_NBUNKSEC` as a repository secret in ngit-ci, using
the established release publisher session previously used on GitHub. Grant it
only to the intended publication provider. After validating the complete set,
the job extracts its static x86-64 Linux CLI and Git helper into a temporary
directory. It checks the release command, uses those binaries for tag fetching
and publication, then removes them. No separate compiler or Cargo dependency
realization is required in the publication job.
Credentials remain runtime secret files, outside Nix derivations and caches.
The GitHub mirror has a separate secret and concurrency group, so its failure
does not block or undo NIP-82 publication. Crates.io publication remains a
separate tag workflow.

Push the release refs to both `origin` and `github` as described below. The
mirror verifies the GitHub tag; if that ref has not arrived yet, rerun only the
mirror job against the same release run and dependency bindings. Likewise,
retry a failed NIP-82 publisher with the existing dependency bindings rather
than rebuilding archives. Restarts use a manual trigger with the original
tag context; the publisher accepts that context and repeats all tag and
artifact checks. Branch/PR contexts remain rejected. Check for partial
publication before retrying.
Never substitute different bytes for an already published version: issue a
patch release for corrected binaries.

The release manifest lists `https://relay.ngit.dev` first for Blossom
publication, followed by Primal, Ditto and Haven as replication targets.
The first confirmed server supplies the signed asset download URL.

## Automatic setup-ngit promotion

After the canonical publisher and GitHub mirror both succeed, the tag workflow
runs `update-gh-setup`. For final `vX.Y.Z` releases it clones setup-ngit's canonical
Nostr `main`, runs its signed-release sync verifier and offline tests, and
smoke-tests the static Linux installer in an isolated tool cache. It checks the
canonical product tag against this job's archive commit before and after
validation. Prereleases skip this job's work without reading secrets.

The job commits only `manifest.txt`, publishes setup-ngit `main` to Nostr and
GitHub, verifies both refs, then advances the matching floating action tag
(`v3`, for example) using explicit leases. Concurrent changes stop promotion;
retries can finish missing mirror/tag pushes. Existing pins, downgrades and
major-version crossings remain protected by setup-ngit's sync verifier. A
new major still requires a reviewed promotion plan.

Deploy setup-ngit's Blossom-only metadata compatibility change before enabling
this job. Its canonical repository remains on Nostr; GitHub serves the action
for `uses: DanConwayDev/setup-ngit@v3`. This job is not a general dependency
update or a replacement for testing the installer on other operating systems.

The existing `NGIT_PUBLISHER_NBUNKSEC` signer must have push authority in
setup-ngit. Scope `GH_RELEASE_TOKEN` to both `DanConwayDev/ngit-cli` and
`DanConwayDev/setup-ngit` with Contents write and Workflows write (Git pushes
may include workflow changes). Credentials are used from secret files and an
isolated disposable account directory, never embedded in clone URLs. A failure
after release publication leaves the release available; rerun the failed job
to finish updating the action. Do not create another release tag to retry it.
Automation explicitly sets both Git author and committer to
`ngit Release Bot <release-bot@ngit.dev>`; the bunker authorizes the push,
not the Git author identity.

## Automatic documentation and installer promotion

The separate `update-docs` job also waits for the GitHub mirror. Final releases
sync the exact stable tag into canonical ngit-docs, verify the installer and
source promotion records against the release commit, and run `nsite:build`.
It commits only generated documentation, stable imports and installer records,
using the same release-bot identity. Concurrent main changes stop the push.
Prereleases do not change the public stable installers or documentation.

Merge the ngit-docs prebuilt-exporter companion PR before enabling this job.
The docs sync receives the verified release CLI and its provenance commit,
avoiding another Rust/Nix build. Ordinary manual docs syncs still build from
the pinned source. The existing publisher bunker needs ngit-docs push authority;
this job does not need the GitHub token or a new site-publishing credential.

The push triggers ngit-docs' own validation and nsite publication workflow.
The job waits up to ten minutes for its exact-commit, maintainer-directed
publication success and matching live `/install.sh` and `/install.ps1` hashes.
If publication is slow or fails, the release and docs commit remain intact;
rerun `update-docs` to finish verification. A push alone is not deployment.

Both tagged installer templates try the signed primary Blossom URL first
(normally relay.ngit.dev for new releases), then relay.ngit.dev, Primal, Ditto
and Haven replicas without duplicate requests, and finally the versioned
GitHub asset. Every attempt must match the same signed SHA-256 before extraction.
The stable docs sync renders these templates from the release tag; existing
published installers do not change until that downstream deployment succeeds.


## GitHub release mirror

After successful NIP-82 publication, the separate `mirror` job uploads the
same archives to a draft GitHub release, verifies GitHub's asset SHA-256
digests, then publishes it. Retries skip exact copies and reject conflicting
assets. Existing public releases retain their metadata and assets; a newer
stable version advances Latest, while prereleases and older retries do not.

`GH_RELEASE_TOKEN` supplies GitHub authentication. The GitHub product tag must
already exist and peel to the exact artifact commit. No GitHub Actions runner
or `GITHUB_TOKEN` participates in normal publication.

Use the completed **binary-release workflow result** from `ngit ci status`:

```sh
# Retry GitHub and its downstream setup-ngit promotion.
ngit ci rerun <coordinator-npub> <completed-result> --job mirror --json
# Or retry only setup-ngit after both publishers succeeded.
ngit ci rerun <coordinator-npub> <completed-result> --job update-gh-setup --json
# Retry only the docs sync/publication verification.
ngit ci rerun <coordinator-npub> <completed-result> --job update-docs --json
# Retry NIP-82 and all downstream publication jobs if needed.
ngit ci rerun <coordinator-npub> <completed-result> --job publish --json
```

Job reruns preserve the exact external prep binding and archive bytes.
There is no separate mirror-recovery workflow. Do not rebuild over an existing
release or substitute different bytes for the same version. Historical releases
are not deleted by this migration.

## Repair a post-release job with newer code

An ordinary `ci rerun --job` executes the original workflow code and retains
its dependency artifacts. Use it for transient failures. It cannot pick up a
fix committed after the release. For code fixes, use the separate manual
post-release rehearsal and apply workflows. They never build binaries, publish
NIP-82 events, create a product tag, or move an existing product tag.

1. Create a repair PR containing the job fix. Set `.ngit/post-release.json` to
   the **existing** release version, its canonical source commit, exact signed
   NIP-82 release-event ID, and selected operation names. Native manual triggers
   do not currently have arbitrary form inputs, so this file is the reviewed
   recovery request, frozen with the repair commit. Its default empty values
   deliberately fail before any side effects.
2. Trigger `post-release-rehearsal.yaml` at that repair commit. Review its
   `proposal` artifacts: GitHub's proposed actions, setup-ngit's manifest and
   patch, and the docs patch and rendered installers. The jobs run the real
   verification, preparation, tests and installer/site checks, then stop before
   login, commits or pushes. GitHub requests are GET-only; Git pushes are guarded
   against rehearsal use. These checks cannot prove write permissions.
3. Merge the reviewed fix and request, then manually trigger
   `post-release-apply.yaml` at the current canonical main commit. Apply rejects
   PR/other-ref contexts or a main commit that advanced while the job queued.
   Selected operations run with the configured publication secrets; unselected
   jobs emit a skipped-operation report. Setup-ngit and docs follow the mirror
   job if it is selected. If it is not selected, they can be repaired separately.
4. Check the exact run's final results. Job-level reruns within this recovery
   run reuse its verified release input. A further code fix needs another
   rehearsal and fresh apply invocation, not a rerun of obsolete code.

Example request (replace all identity fields from the verified release):

```json
{
  "schema": 1,
  "version": "3.0.6",
  "commit": "<original 40-character release commit>",
  "release_event": "<original 64-character signed release event ID>",
  "operations": ["mirror", "update-gh-setup", "update-docs"]
}
```

```sh
ngit release view 3.0.6 --verify --json
ngit ci trigger <coordinator-npub> <repair-pr-commit> \
  --workflow .ngit/nix/workflows/post-release-rehearsal.yaml \
  --ref refs/heads/pr/release-repair --json
# After review and merge, use the new canonical main commit:
ngit ci trigger <coordinator-npub> <repair-main-commit> \
  --workflow .ngit/nix/workflows/post-release-apply.yaml \
  --ref refs/heads/main --json
```

The verification job fetches the original annotated tag, verifies the pinned
NIP-82 event's author/application/source and all five bodies, downloads the
signed content-addressed assets, then checks the tag again. It bootstraps with
a checksum-pinned released CLI (`tools/release/recovery-cli.json`), without a
Rust rebuild. Consumers recheck artifact hashes and refuse pins that differ
from the selected release. Their exporter and installer use the original CLI;
the job logic comes from the repair checkout. Reports record both commits.

Stable setup-ngit and docs promotions still reject downgrades. For prereleases,
only `mirror` is supported. A missing or conflicting GitHub product tag requires
syncing the correct immutable ref separately. This recovery path cannot repair
an unpublished NIP-82 release: retry that publication in its original tag run.

## Emergency GitHub fallback builds

`.github/workflows/fallback-binaries.yml` is manual only. It has read-only
repository permissions and no release signing credential. It never creates
GitHub Releases, uploads release assets, or publishes NIP-82 events. Normal
release downloads therefore contain the ngit-ci-built binaries only.

If a platform regression needs an urgent alternative, open GitHub Actions,
choose **Emergency fallback binaries (no release publication)**, and select
**Run workflow** from the branch containing this workflow. Set `source_ref` to
the affected release tag or a full commit SHA containing a proposed fix. The
fallback retains the previous Linux cross-build and native macOS/Windows
build paths. One failed target does not cancel the others.

Download the affected target's `github-fallback-<run>-<attempt>-<target>`
workflow artifact. It contains a conspicuously named fallback archive,
`fallback-build.json` (origin, source commit, requested ref, target, toolchain,
and run URL), and `SHA256SUMS`. Workflow artifacts expire after seven days.
They are not normal release downloads or automatic update candidates; share
an alternative deliberately with affected users and retain its provenance.

For reports, ask for the archive SHA-256 and the fallback report/run URL when
applicable, as well as `ngit --version`. The version string alone cannot
distinguish two builds of the same source version. Do not replace normal
release assets with a fallback build under the same version. Once the issue
is understood, fix the ngit-ci build and issue a patch release.

## Publishing the ngit crate

Nostr CI publishes `ngit` to crates.io after the existing lint, formatting and
test job passes for a `v*` tag push in `.ngit/nix/workflows/release.yaml`.
The tag must exactly match `v` followed by the package version in `Cargo.toml`, including any prerelease suffix. Branch
pushes and pull requests do not publish crates.

Configure the repository's `CARGO_REGISTRY_TOKEN` secret in ngit-ci with a
crates.io token scoped to publishing `ngit`. The token is read from the
publication job's private secret file and supplied only to Cargo through its
environment; Cargo does not write a login credential file. The workflow
uses `cargo publish --locked --registry crates-io --package ngit`, including
Cargo's package verification. It fails if the token is missing or the version
is already published; it does not overwrite or automatically bump releases.

This runs independently of the platform archive/NIP-82 release workflow and
requires no GitHub registry authentication. The workflow must be included in
the tagged commit; adding it does not backfill existing tags.

## Nix CI checks

Branch pushes, PRs and manual requests run `.ngit/nix/workflows/ci.yaml`.
Its Rust job reports dependency, test-server, format, compile, lint and test steps.
The compile step restores Nix-cached third-party objects and builds the current
source and test binaries; lint and tests share the same writable target tree.
The dependency cache includes the pinned toolchain, formatter, vendored crate
sources and native build tools as well as dev-profile objects. Compile, lint
and tests use Cargo's offline mode, so they do not contact the crate registry.
The next build step caches the pinned Grasp integration-test server separately,
keeping heavy builds sequential and giving each its own timing and cache checkpoint.
No secrets enter these builds or cached outputs.

The Rust and crate-publication jobs require at least 5 GiB of guest RAM,
leaving headroom for compilation and parallel test fixtures. This is a
provider-selection minimum, not a memory cap; publication also compiles
the packaged crate during Cargo verification.

Review the provider summary at the top of the final job log when tuning these
minimums: observed guest RAM includes the guest OS, and swap activity or OOM
kills signal pressure. Compare cold dependency builds with cached runs and
leave headroom; a successful run alone does not measure peak memory.

`.ngit/nix/workflows/default.nix` owns commands scoped by workflow, job and
step (`ci.rust.compile`, `release.publish`). The root flake exposes them as
`ngit-ci.commands`; YAML step names select them without repeated `run:` fields.
For local checks, use the pinned development shell:

```sh
nix develop --command cargo fmt --all -- --check
nix develop --command cargo clippy --workspace --all-targets --locked -- --deny warnings
nix develop --command cargo test --workspace --locked
```

The release workflow depends on the complete CI workflow at the peeled tag
commit, reusing compatible successful checks instead of repeating them. Missing
checks are scheduled; failures block publication. `reuse: never` keeps the
publisher specific to each tag push. Its ten-minute cancellation grace allows
an active `cargo publish` to finish after TERM; cancellation before publication
starts exits immediately. Forced cancellation still bounds the process lifetime.
Cargo's own package verification remains enabled. The separate platform archive
workflow remains responsible for platform release binaries.

## Manual macOS checks

Before tagging a release, a maintainer can request
`.ngit/nix/workflows/macos-checks.yaml` from the repository's coordinator.
It requires an available native `aarch64-darwin` provider with at least 8 GiB
of RAM. Tart providers advertise total disk capacity rather than free scratch
space, so this workflow does not require a `scratch-mib` capability. Check
available disk space on the runner before a cold build. The workflow never
publishes a release. It runs manually or as a required release-prep dependency;
ordinary pushes and pull requests do not independently trigger it. Commit
reuse lets tag publication retain its successful pre-tag test result.

Before the first cold run, check the coordinator's job timeout. Its default
is 1,800 seconds for the entire job, including all builds and tests. A release
LTO build can consume much of that budget. The operator can configure
`--job-timeout-secs` or `NGIT_CI_JOB_TIMEOUT_SECS`; consider 7,200 seconds for
the first run and tune from observed results. This is an initial budget,
not a measured runtime guarantee. There is no workflow YAML timeout override.
The 8 GiB memory requirement matches Tart's default but has not yet been
qualified by a native run of this preflight.

The workflow builds the Apple Silicon Nix package, starts its `ngit` binary,
runs library and CLI unit tests, and exercises the exact packaged binary pair
against a local HTTPS Git server. The library tests include Reqwest certificate
trust and hostname rejection. The Mac Git test checks rejection of an untrusted
certificate and requires the local TLS server to select the fixture certificate
for the client handshake. SecureTransport can close before completing that
handshake, without sending a certificate alert.
Apple SecureTransport does not use the fixture's process-local CA file, so the
trusted Git clone check runs on Linux only. The test does not modify the Mac
user's keychain. Successful trusted Git HTTPS on macOS remains a coverage gap;
do not count this rejection check as that acceptance test. All fixtures are local.

Use the repository's coordinator public key (shown on its existing CI runs
by `ngit ci status --json`) and request the exact candidate commit:

```sh
ngit ci trigger <COORDINATOR> <COMMIT> \
  --workflow .ngit/nix/workflows/macos-checks.yaml
ngit ci status <COMMIT> --json
```

The workflow is read and hashed at that commit; it does not first need to exist
on `main`. However, `ngit ci trigger` emits a commit-context request, not a
PR-context request. The protocol requires that commit to be reachable from the
published repository state. A PR announcement alone is not that guarantee.
Before merging, a maintainer can push the candidate to an ordinary temporary
branch and trigger its commit, for example:

```sh
git push origin HEAD:refs/heads/release-check/dependencies
ngit ci trigger <COORDINATOR> HEAD \
  --workflow .ngit/nix/workflows/macos-checks.yaml \
  --ref refs/heads/release-check/dependencies
```

After merging, triggering the published `main` commit works too. `--ref` sets
run context; it does not publish the ref. Check the specific pre-release
workflow's final result, not merely the trigger command's successful exit.

These checks cover the Nix package and its Nix-provided OpenSSL on Apple
Silicon. They do not qualify the separately built universal macOS archive,
Intel macOS, Windows, Linux archives, or Android. Archive inspection and the
remaining platform runtime checks still apply. A workflow added to a PR is
not evidence of a successful macOS run; retain the candidate SHA and actual
result when a maintainer runs it.

## OpenSSL in downloadable archives

The Unix archive workflow builds checksum-pinned OpenSSL 3.5.10 LTS with
`tools/release/build-openssl.py` and statically links it through
`openssl-sys`'s target-specific `OPENSSL_DIR`, `OPENSSL_STATIC`, and
`OPENSSL_NO_VENDOR` settings. Keep these settings even though Cargo enables
`vendored-openssl`: the compatible `openssl-src` 300.x release still contains
OpenSSL 3.6.3. Updating a Nix library or running Cargo audit does not update
these bundled libraries. Windows uses WinHTTP/WinCNG and does not bundle
OpenSSL with the current dependency features. Remove the separate build only
after a compatible, patched source crate is available and the resulting
archives are verified.

Run `python3 -m unittest discover -s tools/release` for the packaging checks.
Inspect each built archive with `tools/release/verify-openssl.py`. On Linux,
`NGIT_TLS_TEST_BIN_DIR=/absolute/path/to/unpacked/archive cargo test --locked
--test git_https` exercises that exact `ngit`/`git-remote-nostr` pair against a
local HTTPS Git server, including rejection with an unrelated trust anchor.
The macOS scan checks each architecture's provider version independently,
since a crypto-only link can omit the full TLS version banner.
The version scan is a packaging guard; it does not replace native platform
builds, dynamic-link inspection, or TLS runtime tests. Repeat inspection on
published downloads before reporting a release vulnerability as resolved.

## Quick start

For one local file, pass its path and every platform supported by those exact
bytes:

```sh
ngit release publish "$VERSION" \
  --file dist/my-app \
  --platform linux-x86_64 \
  --platform linux-aarch64 \
  --json
```

The file is snapshotted once and placement is attempted on every selected
Blossom server. Ngit skips exact copies and directly uploads missing ones with
bounded retries and post-upload verification. It proceeds once the blob is
confirmed on at least one server, warning when the requested replication is
incomplete, and represents the bytes with one asset event carrying two `f`
platform tags. On a repository with no existing NIP-82 events, the same command
creates and publishes the linked application, asset, and release in dependency
order.

For an existing application, a `main` release must cover every application
platform. If the release intentionally introduces a new main-channel platform,
add `--add-application-platforms`; ngit will otherwise fail rather than silently
replace the application. Non-main subsets require `--allow-partial-platforms`.

The compact shorthand remains useful for several files:

```sh
ngit release publish "$VERSION" \
  --file linux-x86_64=dist/my-app-x86_64 \
  --file linux-aarch64=dist/my-app-aarch64 \
  --json
```

Repeating the exact same path merges its platforms into one asset:

```sh
ngit release publish "$VERSION" \
  --file linux-x86_64=dist/my-app-universal \
  --file linux-aarch64=dist/my-app-universal \
  --json
```

Use `--platform-agnostic-file PATH` only for files such as checksums or release
notes which genuinely apply to every platform. A local APK has its Android
platforms inferred from its native ABI directories, but still requires the
Android metadata described below.

## Publishing to the Zapstore catalog relay

Release events normally go to the repository relays and the application
author's NIP-65 write relays. Add `--zapstore-relay` to a release mutation to
also target `wss://relay.zapstore.dev`:

```sh
ngit release publish "$VERSION" \
  --file dist/my-app \
  --platform linux-x86_64 \
  --zapstore-relay \
  --json
```

The flag adds the same publication target as
`--relay wss://relay.zapstore.dev`, but it does not add Zapstore to general
event or Blossom server-list discovery. It does not replace any existing
publication target, select Zapstore's CDN, change the application's Blossom
server list, or perform Zapstore whitelisting and certificate-linking setup.
Relay acceptance is included in the normal human and JSON publication results.

## The release manifest

A manifest is useful when filenames and metadata are stable across releases.
With `.ngit/release.yaml` committed, release creation needs no asset arguments:

```sh
ngit release publish "$VERSION" --json
```

One manifest asset represents one set of bytes. Put every platform for those
bytes in that asset's `platforms` list; do not repeat the file entry:

```yaml
schema: 1
identifier: com.example.my-app
pubkey: npub1expectedpublisher...
name: Example App
summary: A short store listing summary
description: |
  A longer application description.
tags: [nostr, productivity]
license: MIT
website: https://example.com
repository: nostr://npub1maintainer.../example
icon: assets/icon.png
images:
  - assets/screenshot.png
  - https://cdn.example.com/existing-screenshot.png
channel: main
release_notes: CHANGELOG.md
publication:
  blossom_servers:
    - https://blossom.example.com
    - https://mirror.example.com
  relays:
    - wss://releases.example.com
  zapstore_relay: true
assets:
  - file: artifacts/my-app-{version}
    filename: my-app-{version}
    mime: application/octet-stream
    platforms:
      - linux-x86_64
      - linux-aarch64
    commit: 0123456789abcdef0123456789abcdef01234567
  - file: artifacts/checksums.txt
    platform_agnostic: true
```

Relative paths are resolved from the repository root, not the process's current
directory. `{version}` expands to the exact positional VERSION. `{tag}` expands
to `--tag TAG`; supply `--tag` when it differs from VERSION. There is no shell,
environment-variable, glob, or arbitrary template expansion.

Top-level fields are:

- `schema`: required and currently `1`;
- `application`: application identifier, optional when repository discovery is
  unambiguous;
- `identifier`: Zapstore-compatible alias for `application`; the two are
  mutually exclusive;
- application metadata: `pubkey`, `name`, `summary`, `description`, `tags`,
  `license`, `website`, `repository`, `icon`, `images`, and `communities`;
- `supported_nips`: default for assets which do not set their own list;
- `channel`: defaults to `main` on creation;
- `notes`: literal inline release notes;
- `release_notes`: repository-relative or absolute Keep a Changelog file;
- `publication`: stable transport and release-policy defaults for CI;
- `assets`: one or more asset objects.

Application metadata uses the same top-level names as `zapstore.yaml` where
their meanings agree. `pubkey` is an expected-publisher guard, not a secret:
publication fails before upload when it does not match the active signer.
Supplied metadata creates the application on the first release and replaces a
linked application when its declared values change; omitted fields retain an
existing value or use repository metadata during creation.

For `icon` and `images`, an HTTP(S) URL is retained exactly as supplied and is
never downloaded or re-uploaded. Any other value is a repository-relative
local file: it must be tracked by Git, resolve inside the repository, have an
image MIME type, and be no larger than 20 MiB. Local images are snapshotted and
attempted on every selected Blossom server before any NIP-82 event is signed;
each image must be confirmed on at least one server. The application event uses
the first confirmed server's URL. Thus local media is Blossom-first while
existing CDN or Blossom URLs remain usable as references.

`notes` and `release_notes` are mutually exclusive. For `release_notes`, ngit
selects the level-two section matching the exact positional VERSION, allowing
the conventional optional leading `v` in either the VERSION or heading. It
accepts standard headings such as `## [1.2.3] - 2026-08-31` as well as
unbracketed `## 1.2.3`, preserves the section's Markdown, and stops at the next
level-two heading. A missing, duplicate, or empty matching section fails before
publication instead of publishing the entire changelog. Relative paths resolve
from the repository root.

CLI `--notes` and `--notes-file` take precedence over either manifest field.
`--notes-file` remains literal and does not perform changelog extraction.

The optional `publication` block supports:

- `blossom_servers`: ordered replication targets; every missing copy is
  attempted directly and the first confirmed server supplies the asset event
  URL;
- `relays`: additional discovery and publication relays;
- `zapstore_relay`: add `wss://relay.zapstore.dev` as a publication-only
  target;
- `strict_metadata`: fail instead of publishing with metadata warnings;
- `allow_partial_platforms`: allow a non-main release to cover only part of
  the application's platform set;
- `add_application_platforms`: extend the application when a main release
  introduces platforms.

An explicit `--blossom-server` list replaces `publication.blossom_servers`.
Explicit `--relay` values are added to and deduplicated with the manifest
relays. Boolean CLI flags and manifest values are enabling: if either is true,
the policy is enabled. Version, signer credentials, `--released-at`, `--tag`,
`--edit`, and output format remain runtime inputs so a committed manifest
cannot supply secrets, silently replace an event, or freeze per-release data.

All local application media and release assets share one placement plan.
Missing blobs are authorized in BUD-11 batches of up to 20 hashes, and the
missing server placements in each batch run concurrently. Human output labels
the current upload batch and draws a separate live line for each server. A line
changes from byte transfer to
`awaiting server response`, `verifying stored blob`, or `waiting to retry` as
the HTTP operation advances, so a fully sent small request is not presented as
an upload which is still transferring. Headings and server lines include their
elapsed time. Ngit clears this display before invoking a signer and after each
batch. Before each batch authorization it detaches the complete Blossom
progress draw target, then reattaches only after signing returns, so an
interactive signer never competes with a live progress renderer.
An upload attempt can take up to 30 minutes while bytes continue moving, but
fails after 30 seconds without body progress or a server response. Presence and
post-upload verification requests use 15-second attempts with bounded retries.
Initial presence checks have one progress row per server and share the global
concurrency pool. After three consecutive transient failures from one server,
ngit skips its queued initial checks while continuing healthy servers; a `404`
still means that the blob needs uploading. Size or MIME differences and other
initial-check diagnostics remain in live progress and JSON, but do not produce
a final replication warning because no storage operation was attempted. A
genuine upload or post-upload-verification shortfall produces the final
per-server copy warning.

`--verbose` also retains each per-server outcome and failure message. `--json`
keeps stdout as one final result document and does not draw progress bars.
Blossom progress is flushed as JSON Lines on stderr during release, nsite and
container publication (unless `--quiet` is set). Each record has
`type: "progress"`, `operation: "blossom"`, `schema_version: 1` and an `event`
object with a snake-case `kind` and milestone-specific fields. Placement events
identify `filename` and the full `server` URL; upload requests include `attempt`
and `total_bytes`. Throttled `uploaded_bytes` records contain cumulative
`bytes_sent`, `total_bytes`, `percent` and `attempt`; counters reset for each
request. They are emitted at 10% steps or on the next byte event after 15 seconds,
not as a heartbeat while stalled. `upload_body_finished` means the request body
was sent, not that storage or publication succeeded. `placement_finished` reports
the server outcome; the final stdout result and exit status remain authoritative
for the whole command.

Signer and relay progress also use compact JSON Lines, with separate operation
IDs; shared notices and errors use diagnostic records. See the
[progress contract](architecture/progress-output.md). Git operations and external
processes may still emit text. Consumers should select the envelope above and
tolerate other record types, future fields and remaining plain-text paths.
Keep stdout and stderr separate; do not feed combined output to a single-document
JSON parser. Without `--json`, captured stderr receives plain progress lines.

Each asset has exactly one source:

- `file`: a repository-relative or absolute local path uploaded through
  Blossom; or
- `source`: an existing public HTTP(S) URL which ngit downloads and verifies
  before signing.

Asset metadata fields are:

- `platforms`: every platform supported by this asset;
- `platform_agnostic: true`: explicit alternative to `platforms`;
- `identifier` and `version`: asset identity overrides;
- `filename` and `mime`: published filename and MIME overrides;
- `min_platform_version` and `target_platform_version`;
- `supported_nips`;
- `variant`, `commit`, and `min_allowed_version`;
- `original_url`;
- `android`: Android package metadata.

An APK example is:

```yaml
schema: 1
application: com.example.my-app
assets:
  - file: artifacts/my-app-{version}.apk
    mime: application/vnd.android.package-archive
    android:
      version_code: 10203
      min_allowed_version_code: 10100
      certificate_sha256:
        - aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
```

The APK's platforms are inferred from the immutable snapshot. APKs cannot be
platform agnostic. `android.version_code` and at least one signing-certificate
SHA-256 are required.

Use `--manifest PATH` for a non-default manifest. Existing releases are never
replaced by creation; publication requires `--edit` when editing an addressable
release. See [the release API specification](release-api.md) for platform
policy, application ownership, JSON shapes, recovery behavior, and the complete
command reference. Default-manifest discovery is intentionally limited to
creation without direct asset flags; pass `--manifest` explicitly when mixing a
manifest with CLI assets or when editing.

## Using artifacts from ngit-ci

ngit-ci workflows live in `.ngit/act/workflows/` and use
GitHub Actions-compatible artifact actions. A build job can upload a named
artifact and a later job in the same workflow can download it to the path named
by `.ngit/release.yaml`:

```yaml
name: release
on:
  push:
    tags: ["v*"]

jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: |
          mkdir -p dist
          ./scripts/build-release dist/my-app
      - uses: actions/upload-artifact@v4
        with:
          name: release-binary
          path: dist/my-app

  release:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          name: release-binary
          path: artifacts
      - name: Publish NIP-82 release
        env:
          NOSTR_SECRET_KEY: ${{ secrets.NOSTR_SECRET_KEY }}
        run: |
          VERSION="${GITHUB_REF#refs/tags/v}"
          ngit --nsec "$NOSTR_SECRET_KEY" release publish "$VERSION" --json
```

This expects `.ngit/release.yaml` to use `file: artifacts/my-app`. The release
manifest may also own the ordered Blossom servers, relay targets, and stable
publication policy through its `publication` block, leaving the CI job to
supply only the version, signer, and output mode. The release image must provide
`ngit`, and the secret must belong to both a repository maintainer and the
Software Application author. Restrict release workflows to trusted maintainer
triggers; ngit-ci also withholds configured secrets from third-party pull
requests.

`upload-artifact` does not remove the original build output. When building and
publishing in one job, point `ngit release` directly at that original path and
omit `download-artifact`.

After a job completes, ngit-ci extracts each named artifact and uploads every
contained file as an individual Blossom blob. Its kind-9841 Job Result contains:

```jsonc
["artifact", "<blossom-url>", "<path-within-artifact>", "<artifact-name>"]
```

Those tags are published after the workflow has finished, so they are not a
same-run input. For a completed run, an exact trusted Job Result can be
inspected and its URL passed to `--asset PLATFORM=URL`; avoid selecting an
artifact only by name or by “latest”, because names repeat across runs and
untrusted providers can publish claims for the same repository and commit.

For native Nix workflows, use `needs-workflows` plus explicit job dependencies
to consume verified artifacts across workflow files on the same coordinator;
the archive, NIP-82 and GitHub mirror workflows above use this path. This does
not provide artifact dependencies across independent coordinators. Keep all
platform builds under one coordinator or assemble their outputs separately
from exact, trusted result events. The act example above does not provide
this native cross-workflow input interface.
