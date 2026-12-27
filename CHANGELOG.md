# Changelog

All notable changes to ngit will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [3.3.1] - 2026-12-27

This security update checks who signed PR updates and patch revisions before
using them to determine which proposals a push applied. It also prevents
profile names from closing issues, fixes PR updates after a merge and
restores remote signing through relays that require authentication.

### Security

- Ignore profile names when scanning merge messages for issue resolutions,
  and keep a name that contains a line break or an issue directive out of
  the merge message. A contributor's display name could make a maintainer
  resolve an issue on push (reported by jozanek).

- A closed patch proposal now takes the status of a PR that replaces it only
  when the patch author or a confirmed maintainer signed that PR. Any PR
  naming the patch could previously make it appear open again.

- A proposal that cannot be read no longer stops a push from publishing the
  applied statuses of the other proposals it merged. Anyone could publish
  such a proposal claiming a commit that was about to land.

- When pushing, count PR updates and patch revisions toward an applied status
  only when the original author or a confirmed maintainer signed them. An
  unrelated signer could cause another proposal to be marked applied
  (reported by jozanek).

- An invitation alone no longer allows someone to supply code for another
  author’s proposal. PR updates and patch revisions are read only from the
  original author and confirmed maintainers (reported by jozanek).

### Changed

- Upgrade to libgit2 2.0.0 and Rust git2 0.22.0. ngit can now read Git
  branches stored in reftables. Pushes to servers that end their capability
  list with `object-format=sha1` no longer need a retry through system Git.
  Repositories still need SHA-1 object IDs.
  On Windows, libgit2 no longer reads the legacy ProgramData config level.

- ngit now handles Git credential prompts directly, replacing `auth-git2`.
  It strips trailing carriage returns and newlines from askpass responses.
  Terminal prompts now include the repository URL or SSH key path on the
  same line as the prompt.

### Fixed

- Pushing a merged patch revision now records that revision and its patches
  in the applied status. The status previously named no commits.

- When a pushed commit belongs to several revisions of a patch proposal, the
  applied status names the revision that ends at that commit, or else the
  newest, regardless of the order events were cached in.

- Recognize the patch `root`, `revision-root` and `cover-letter` markers
  only in `t` tags. The same value in another tag, such as a branch name,
  no longer changes how a patch is threaded.

- After merging the target branch into a PR, a fast-forward update now
  records the new common ancestor in `merge-base`. Both `git push` and
  `ngit send` keep unpublished local target changes out of that calculation
  and preserve unlanded stack bases. A target branch pushed together with
  a PR update counts toward its new base.

- `ngit send` uses the end of a requested range to determine the PR base
  and reports repository state cache errors. Follow-up updates can include
  PR commits that predate the merged target. The first update that includes
  the merge still counts merged target commits toward the ten-commit limit
  for non-interactive sends without `--force`.

- PR titles and descriptions supplied with `git push -o title=…` and
  `-o description=…` now preserve Unicode characters. Previously Git's
  default quoting could turn `→` into `342206222`.

- PR pushes keep the full branch name and refuse ambiguous updates, even
  with `--force`. A display alias, a possibly truncated 60-character tag,
  duplicate names or a closed or applied PR in the cache can block an
  update. Pushing two refs to the same PR in one batch is rejected. Use
  `ngit send --in-reply-to <PR-ID>` for a specific open PR.

- A force push of your own `pr/` branch updates its PR also when the branch
  name contains characters such as `_` or `.`, or is longer than 60
  characters. Previously ngit compared the pushed branch only with a name in
  which these characters had become `-` and which was cut to 60 characters,
  found no PR, and opened a second one.

- Remote signing works through signer relays that require NIP-42
  authentication for NIP-46 traffic, such as `wss://auth.nostr1.com` and
  `nak serve --auth`. ngit authenticates to the relays in the bunker URI with
  its local client key, the key the signer's replies are addressed to, and
  only after a relay rejects a request with `auth-required`. Previously the
  response subscription was dropped and the request timed out.

- Private relay fetches report an authentication failure when the relay rejects
  AUTH and disconnects before ngit observes that the connection was ready.

- A new PR takes its name from the pushed `pr/` branch, also when that branch
  is not checked out: for example from a detached `HEAD`, as in a `jj`
  repository, or while another branch is checked out. Previously the PR took
  the name of the checked-out branch, or `HEAD`. A later force push of the same
  `pr/` branch then opened a second PR instead of a PR update, and `ngit pr
  merge` could compare the PR with an unrelated local branch.

## [3.3.0] - 2026-12-05

Add experimental `grasp://` remotes and live CI watching, support the revised
local signer protocol, and fix remote signing failures during manifest publication.
This release also updates security-sensitive dependencies and the ngit-grasp
integration fixture.

### Security

- Update Rustls to 0.23.47 for upstream TLS 1.3 early-data and QUIC
  handshake checks. ngit continues to use the Ring provider.

- Update Nostr dependencies for upstream fixes to NIP-46 signer response
  and signature verification, authorization URLs and NIP-05 address
  validation. Refresh the test relay for its NIP-42 authentication fix.

- Build downloadable Unix archives with OpenSSL 3.5.10 LTS, which includes
  upstream security fixes from the November and December advisories.

- Update the locked URL parser to 2.5.9 for the upstream stack overflow
  in origin calculation (RUSTSEC-2026-0592).

### Added

- Add experimental `grasp://` Git remotes. Git uses only the repository’s
  advertised Grasp HTTP(S) endpoints, with anonymous access or Nostr
  authentication. Proposal branches use Git-backed PRs. Use `nostr://`
  for patch proposals, ordinary mirrors or Git credentials.
- Follow a commit or PR through CI with `ngit ci watch <target>`. After
  `ci trigger` or `ci rerun`, ngit prints the watch command for that
  repository and commit. Use `ci status` for a snapshot or keep using
  `ci status --watch` to follow updates.

### Changed

- Run integration tests against the ngit-grasp 3.2.0 release-preparation
  commit. Its dependency updates include the patched URL parser.

- Refresh the Nix build inputs. Linux and Apple Silicon packages now use
  zlib 1.4.

- Speak the revised NIP-5F local signer protocol, where signers have no
  default account. Log in with `ngit account login --socket [npub]`: the
  signer asks you to pick an account and ngit saves it as the login. Without
  a login, ngit no longer signs as the signer's active account. ngit keeps
  the client secret a signer gives it in a user-only file, checks saved
  socket logins with a non-interactive ping and requires a valid pong before
  using them. It logs out of an account in the signer
  when its last selection here is removed, warning when the signer is
  unreachable or does not confirm revocation. A locked signer stops ordinary
  logout of a bare npub before ngit deletes a stored credential.
  Global login, account reactivation, and logout use the global socket even
  inside a repository with its own socket. Socket discovery honors both user
  Git config files and system settings before the environment fallback.
  Named socket login reports unreadable profile data before requesting access.
  A removed profile's old Git alias no longer keeps its socket grant alive.
  `--signer <npub>` and `account login <npub>` ask the signer to log in when
  neither it nor stored credentials have the account; status and inventory
  lookups never do. ngit
  also finds the socket at `$NOSTR_SIGNER_SOCKET`. Signers on the earlier
  draft need updating, and existing socket logins need logging in again.

### Fixed

- Remote signing keeps waiting when a malformed NIP-46 notification cannot
  be tied to the pending request. A malformed reply carrying the request ID
  fails immediately.
- An empty remote signing result for an nsite manifest or other event now
  identifies the event kind and distinguishes an explicit rejection from a
  missing signature.

- Update ZIP parsing for APK metadata and self-update archives to pick up
  corrected file-header lengths and handling of multi-disk directories.

- Update the HTTP/2 transport to honor sensitive-header marking when a
  header value already appears in the compression table.

- Global login and logout edit the file that holds the active login when both
  user Git configs exist. A new selection follows Git’s global write path.
  If another global login would mask a direct replacement or its npub, ngit explains
  how to select the new account by profile before changing the login.
  Direct key logins save their verified npub alongside the key or its pointer.
  An explicitly selected account can use its matching Git credential from
  either user file.

- Cached repository info and offline release, application, and asset reads
  identify the selected account without contacting a signer or asking for a grant.
- Keep Windows builds working with the revised Unix socket signer protocol.
- Reusing private GRASP relays across repositories skips encryption, signing,
  and publication of an unchanged private Git relay list. On Unix, ngit caches
  the plaintext of a newly published list before verifying it.

## [3.2.0] - 2026-11-19

Secure remote signer pairing, add local signer socket support, show CI
concurrency blockers, and let contributors remove their own labels.

### Security

- Fix remote signer spoofing during client-initiated NIP-46 pairing. ngit now
  requires the signer to return the secret from the pairing URI before saving
  its identity. This applies the
  [upstream fix](https://github.com/nostrdevkit/nostr/security/advisories/GHSA-5wwx-wf9g-8c69)
  to ngit's own client and updates `nostr-connect` to 0.45.3 and `nostr` to
  0.45.7. Signers that only return `ack` can pair via a signer-provided
  `bunker://` URI.

### Added

- Show CI concurrency blockers with the owner run and job. Exact-event
  inspection follows owner workflow evidence within the same repository and
  coordinator, including cached evidence with `--offline`.

- Sign through a local signer daemon, such as nostrd or Amber Desktop, over
  the draft NIP-5F socket protocol. Npub selections prefer the socket for that
  identity; named profiles retain their backend. Save a pinned socket profile
  with `account login --socket --profile NAME [npub]`. Without a selected
  login, use the daemon's active account. Account reporting and logout
  distinguish saved logins from external signer availability; disable socket
  signing with `nostr.signer-socket=false`. Account inventory shares socket
  probe results and a two-second socket budget across all profiles.

- Remove your own issue and PR label assignments with `--remove-label`,
  preserving other labels from the same assignment. Other authors' assignments
  and labels embedded in the original issue or PR remain unchanged.

### Fixed

- List, fetch and push HTTP(S) onion Git servers through the configured Tor
  SOCKS5 proxy using system Git. Failed listings include the transport error.

- Offer an exact-event lookup for CI blockers in filtered inspection instead
  of reporting owner evidence missing before looking it up.

- Accept additive CI tag metadata without discarding otherwise valid events,
  service advertisements or secret inboxes. Known fields, duplicate identities
  and execution policies remain validated.

- Honor label deletion requests during online refreshes, including when the
  assignment and deletion are fetched from different repository relays.

- Remove an obsolete agent-skill symlink that prevented crates.io packaging,
  and check Cargo archive creation during release prep before tagging.

- Include file comparison tools in documentation release jobs so site
  validation can finish before publishing installer updates.

### Changed

- Refresh Cargo dependencies used for TLS certificate verification, ZIP
  archives, YAML configuration, CLI argument parsing, and relay sync.

- Rename the macOS release validation workflow and its Nix commands to
  `macos-checks`.

## [3.1.0] - 2026-11-14

Expand CI controls and live status, simplify signer and agent workflows, and
improve release delivery, PR handling and security.

### Documentation

- CI watch help explains that provider capacity refusals are automatically
  retried allocation attempts, and directs JSON stream consumers to the
  coordinator workflow outcome before treating a run as failed.

### Added

- Release assets support an optional `software_target` manifest field and
  `release asset add --software-target` option, emitted as a `T` tag and shown
  in asset output. Use it only when clients need to distinguish assets sharing
  a platform and MIME type; most assets should leave it unset.

- ngit's own release pipeline supports rehearsing its post-release GitHub,
  setup-ngit and documentation updates without publishing, and applying
  reviewed repair code to an existing signed ngit release without rebuilding
  or replacing its binaries.

- Standalone shell and Windows installers retry other Blossom servers and
  the versioned GitHub mirror when a download fails or its checksum differs,
  verifying the signed hash before extracting any archive.

- ngit's own tagged releases are now built and published through ngit-ci to
  Nostr/Blossom, with the same verified archives mirrored to GitHub Releases.
  GitHub-built alternatives
  are available only through a manual emergency workflow, with explicit
  fallback names, checksums and build provenance; they are never published
  automatically as releases. New stable mirrors advance GitHub's latest
  release pointer without letting older retries displace them. Maintainer
  restarts retain tag validation and the original artifact bindings. The
  publisher and its secret-free rehearsal use the verified static Linux
  binary from the release set, avoiding a separate CLI build at publication.
  New releases prefer relay.ngit.dev for Blossom downloads, retaining the
  existing replication servers. Stable releases then update setup-ngit on
  Nostr and GitHub, verifying its pins and installer before advancing the
  floating action tag. Publication requires exact-commit manual release prep
  covering Linux Rust CI, macOS tests and all archives. Promote the prepared commit unchanged
  to main and an annotated tag; publication reuses its archive bytes and runs
  NIP-82 then GitHub before independent setup-ngit and docs updates. Generated
  downstream commits use an explicit release-bot identity;
  docs promotion verifies the deployed site and live installer hashes.

- ngit's release pipeline builds and collects its five portable archives on
  Nostr CI before tagging, including Linux-hosted Windows MSVC
  cross-compilation.
  OpenSSL source is fetched as a pinned Nix input rather than downloaded
  by the archive command inside the build guest.

- `ngit pr applied <ID> --reason ...` records acceptance after a missed status
  publication, cherry-pick, or equivalent change without merging or touching
  Git state. Existing status authorization applies; repeated use is a no-op.
- `ngit skill install` and `upgrade` accept `--global` to install the skill
  for your user account (`~/.agents/skills/ngit` and `~/.claude/skills/ngit`)
  and `--system` to install it for every user of the machine, in the
  directories agents document reading: `/etc/codex/skills/ngit` and, on
  Linux, `/etc/claude-code/.claude/skills/ngit`. `NGIT_SYSTEM_SKILLS_DIR`
  names a single directory to use instead. Interactive runs (`-i`) ask which
  scope to use; non-interactive runs keep the repository scope. A first
  repository install asks interactively before adding the ngit instruction
  to existing `AGENTS.md`/`CLAUDE.md` files, and `--no-agent-file` declines
  without prompting. `ngit skill status --json` reports every scope in a
  `scopes` object, and install results name their `scope`. Thanks to
  hzrd149.
- An optional manual macOS pre-release workflow builds ngit's Apple Silicon
  Nix package and checks its startup, unit tests, and rejection of untrusted Git
  HTTPS certificates before a release is tagged. Trusted Git HTTPS fixture
  checks run on Linux; macOS SecureTransport requires system trust rather than
  the fixture's process-local CA file. Rejection checks require the TLS
  server to select the fixture certificate, not merely a failed clone.

- `--help` adds concise, version-matched workflow guidance across ngit's
  commands, written to be token-efficient for AI agents and complement the
  expanded guides in ngit-docs. The bundled skill directs agents to this
  installed guidance instead of carrying separate reference content.
  A top-level task map routes agents to command
  workflows, with shared conventions for JSON, identifiers, signers and
  repository selection. Command help covers rules, pitfalls and copyable
  examples, including plain Git steps; the CLI reference export includes
  these notes too. Help uses compact option listings, 80-column prose and
  colour-terminal styling, while `-h` stays a short summary. Global options
  and `--version` are listed at the top level; `--json` stays visible on
  every command. Piped output, `NO_COLOR` and JSON mode remain plain text.

- `--json` streams compact signer and relay progress as JSON Lines on stderr,
  with immediate waits, retries and failures, aggregate relay outcomes and
  throttled count samples. Shared diagnostics are structured and redundant human
  result summaries are suppressed. Explicit signer pairing emits an actionable
  URI record even with `--quiet`. Final stdout results remain unchanged; Git
  and external-process output are not yet fully structured.

- `ci status --watch` monitors workflow and job progress in an inline terminal
  view without taking over the screen. It exits after all observed workflows
  conclude and 10 seconds pass without updates; pending work or missing evidence
  keeps it open. `--follow` watches indefinitely. Stopping observation does not
  cancel execution.
- `ci status --watch --json` streams compact snapshots and changes with short
  run/allocation references and full identities in initial snapshots.
  Unchanged renewals are suppressed; `--full-events` retains complete decoded
  events. Redirected human output receives snapshots when events arrive.
- `ci inspect` shows detailed CI for HEAD or an explicit `--target`, including
  steps, logs, artifacts and coordinator trust. An event ID selects exact
  evidence; decoded or raw signed JSON and filters support protocol diagnosis.
  `--artifacts` retrieves and verifies manifests without downloading their files.
- `ci service status` shows repository coordinators, observed runs from the last
  30 days, latest outcomes and dated maintainer request/stop history. Requested
  coordinators remain visible without recent runs. Verified domain identities
  label coordinators; service claims, advertised availability and run
  authorization remain distinct, with supporting evidence in JSON.
- `ci rerun COORDINATOR RESULT [--job JOB]` requests a new native attempt from a
  completed result while retaining external dependency bindings. Native trigger
  and rerun requests support per-job environment pins and resource requirements.
- `ci cancel COORDINATOR RUN-ID` lets confirmed maintainers request cancellation
  of an exact workflow attempt. `--force` bypasses job grace periods or escalates
  an earlier request. Publication is not confirmation of termination.
- `ci secrets` sends encrypted atomic set/remove updates to a coordinator inbox
  and waits for inventory confirmation. Output distinguishes accepted updates
  from pending confirmation; `--confirmation-timeout` controls the wait
  (90 seconds by default, zero for publication only).
- CI supports issue-open/reopen/close and release-publication triggers, keeping
  distinct activity contexts separate even when they share a Git commit.
- `account login --nostrconnect` supports URI-based pairing without QR codes or
  terminal input, including named profiles, explicit signer relays and JSON.
  `--profile NAME --no-activate` saves a signer without changing the active login.
- `account logout --all` removes all known saved profiles and credentials and
  clears current-repository and non-local Git login configuration, including
  conditional includes and Windows ProgramData configuration. It does not scan
  other repositories or revoke access at remote signers. `--keep-credentials`
  clears selections without accessing saved secrets, including locked keyrings.
  Cleanup follows Git include paths, including symlink-relative paths, without
  modifying unrelated configuration files.
- Configure relay timeouts through `nostr.relay-timeout-secs` and
  `nostr.relay-connect-timeout-secs`, or `NGIT_RELAY_TIMEOUT_SECS` and
  `NGIT_RELAY_CONNECT_TIMEOUT_SECS`. Defaults remain 45 seconds and the smaller
  of 7 seconds and the long timeout; an explicit connect override is independent.
  `ngit --customize` documents precedence and scope.

### Changed

- Release archives build only on explicit requests and as part of manual
  `release-prep`, instead of on every PR or main push. Prepare a release once
  on a maintainer branch, then fast-forward main and tag the exact approved
  commit to publish its existing archives without another build.

- `ngit nsite publish --json` uses format version 3: successful uploads are
  summarized with replication totals and actionable per-server problems.
  Use `--verbose` for the full `result.blossom.blobs` array from version 2.
  Identical preflight warnings are deduplicated.

- Build containers with Rust 1.99 on supported Alpine 3.24 and use matching
  OpenSSL development and static libraries plus an explicit runtime CA bundle.

- Update the isolated Grasp integration-test fixture to v3.1.1, including
  upstream server security fixes. This does not update deployed relays.

- Refresh Nix package and toolchain inputs, retaining the supported Intel
  macOS package set and pinned formatter. Declare libgit2 explicitly in
  package, development, and CI environments as required by current Nixpkgs.

- Refresh `openssl-sys` to 0.9.118. Downloadable archives still require the
  separately pinned OpenSSL build because its source-crate constraint is
  unchanged.

- `ngit release` subcommands no longer define their own `--json` beside the
  global one. The flag is accepted at the same positions and produces the
  same output; these commands now read the global JSON mode, so warnings and
  progress follow it wherever the flag is written.
- The bundled agent skill (version 1.30) is now a short bootstrap. It tells
  agents to use ngit in repositories with a `nostr://` remote, which its
  description also names as Grasp repositories, and to read the
  workflow guidance in the installed `ngit --help`, including before opening
  or updating a PR with `git push`, instead of repeating commands and feature
  details that change between releases. The reference files are no longer
  bundled: `ngit skill install` writes only `SKILL.md`, and `ngit skill
  upgrade` (or `install` over an existing skill) removes the whole
  `reference/` directory left beside it by earlier versions and leaves the
  deletion uncommitted for review. An agent whose ngit predates workflow help is told
  to update it.
- The recommended way to tell coding agents a repository uses ngit is now a
  short instruction in the root `AGENTS.md` or `CLAUDE.md` that sends them to
  `ngit --help`, with the repository skill as an option. `ngit skill --help`
  shows the instruction to copy and reword. The maintainer reminder, including
  after `ngit init`, points there rather than to `ngit skill install`, and
  stops once one of those files mentions both `ngit --help` and
  `ngit.dev/install` or the skill is installed. The upgrade reminder for an
  outdated skill mentions the instruction until a file carries it.
  `ngit skill status` reports
  the detection as `help_instruction`. `ngit skill install` appends this
  instruction, in place of a pointer to the skill file, to existing
  instruction files that do not mention ngit; it still creates none.

- Credential-store failures include recovery guidance and the underlying cause.
  Login reports missing profiles before incompatible relay options and shows
  how to supply credentials for the named profile.
- Accept an explicit default branch in `ngit send --target-branch` and Git
  push `target-branch=` options, retaining it as the PR target.
- PRs and PR updates now send the signed event to the selected hint's GRASP
  relay before pushing its Git data. If either step fails, ngit tries the next
  candidate with a newly signed event and its clone hint. Once the hint works,
  a second stage sends the same event to all remaining Nostr relays, including
  GRASP relays, before replicating Git to accepting GRASPs and ordinary Git
  servers. Ordinary relays no longer wait for replica Git pushes. This lets
  overloaded GRASP servers reject unaccepted pushes cheaply and apply publisher
  Web-of-Trust policy before receiving a pack. Server selection, one clone hint,
  serial Git transfers and first-success GRASP-06 fallback are preserved.
  Failover updates are strictly newer than earlier attempts. Cached NIP-11
  capability information selects Git-first ordering for older GRASP servers
  without purgatory support, such as Pyramid. Repository-only routing and
  relay fallback policy also apply to PR admission.
  Parallel repository-GRASP pushes without an explicit hint are future work.
  Publication still waits for auth-required before authenticating, unless
  proactive authentication was explicitly enabled. Public-repository
  AUTH signing is bounded by the configured relay timeout (45 seconds by default)
  and a timeout skips that destination; private/GRASP-08 repositories retain the
  signer's native approval window. Network waits remain bounded in both cases;
  read connections retain their existing demand-auth policy.

- Bring `ngit ci` up to date with the forthcoming ngit-ci event shapes and
  controls. Status shows workflow, job and live step progress with readable
  timings, short run IDs and ages. Failed jobs include a direct full-log link
  and a muted `└` preview of the last three lines. Inspection adds full execution,
  artifact and trust details with copyable log sections.
- CI counters use signed job starts and step offsets when available, with
  measured completed-step durations and labelled lower bounds for older events.
  Explicit pending/running states are supported; verified workflow definitions
  supply expected work without predicting conditional outcomes. Workflow headers
  show a ticking duration while running, then age and duration after completion.
- Current CI stays separate from earlier attempts and previous commits. Earlier
  attempts retain inspection links; only the newest related previous tip appears,
  as a concise workflow summary, when current-tip CI is absent. Shared commits
  alone do not establish a published PR association. Reused results and distinct
  executions such as matrix instances remain identifiable. Coordinator-selected
  retries stay current, with rejected allocations retained as previous attempts.
- CI trust uses relevant signed evidence without unnecessary identity lookups
  when authorization is already established. Routine relay-refresh and optional
  identity diagnostics stay in verbose output and JSON. Missing authorization
  evidence and integrity problems remain visible.
- Standing CI controls are now `ci service request` and `ci service stop`;
  the old commands remain as deprecated aliases. Native manual triggers rerun
  dependency graphs without emitting the obsolete `rerun` tag;
  `--rerun-dependencies` is accepted as a compatibility alias.
- Relay authentication is deferred until a request receives `auth-required:`,
  avoiding signer prompts for public reads. Gated requests authenticate and
  retry; `--proactive-auth`, `nostr.proactive-auth`, or `NGIT_PROACTIVE_AUTH`
  restores immediate authentication for eligible relays.
- Remote signer requests retry automatically with three sends two minutes apart,
  then time out two minutes after the last send. Direct terminal users can press
  `r` or `R` to resend and restart the window. JSON, headless and Git-helper
  operations retain automatic recovery without reading recovery keys. Refusals
  stop immediately; initial pairing and waits behind another signer operation
  are bounded to two minutes. Pairing failures retain their causes.
- Signer progress distinguishes pairing, public-key approval and request delivery,
  shows per-relay connection state and recovery guidance, and retains reminders
  for a second approval. Concurrent requests keep separate reports. JSON and
  redirected progress use
  append-only stderr messages across relay, Git, signer and Blossom operations. Verbose mode retains
  detailed diagnostics; JSON stdout remains structured command output or the
  explicit CI watch stream.
- Name reusable signer configurations with `account login --profile NAME`.
  The old `--alias` spelling, stored bindings and JSON fields remain compatible.
  Login prompts clarify scope and profile replacement; `account whoami`
  distinguishes active signers, repository overrides and saved accounts.
- Ordinary logout removes the selected connection and saved profile. Use
  `--keep-credentials` to sign out without deleting credentials; identity-key
  deletion requires `--forget`. Locked or unreachable OS stores block deletion,
  and deletion failures leave saved profiles intact. These safeguards also
  apply to `--all`.
  Repository overrides take precedence over defaults, with explicit `--local`
  and `--global` scope controls. Removing shared credentials affects other
  repositories that use them.
- An explicit npub in `account logout` or `account forget-keys` selects all known
  credentials and profiles for that identity; named-profile and credential-entry
  targets remain selective. Saved credentials can be removed without contacting
  a signer. Legacy Git-config connections that cannot be retained automatically
  must be exported before using `--keep-credentials`.

### Fixed

- `ngit send` configures upstream tracking after publishing a full local
  `pr/` branch tip. Tracking uses the selected Nostr remote and its advertised
  PR name, including after local renames; existing tracking is preserved.
  Patches, partial ranges and ordinary branches do not acquire an upstream.
- CI trigger reachability warnings describe only locally available signed
  state, without predicting rejection of PR-only commits or telling users
  to repush them. Coordinator policy and object availability decide acceptance.
- Issue auto-resolution requires a reference immediately after the closing
  verb and stops at prose, so incidental wording in PR cover notes cannot
  close unrelated follow-up issues later on the same line.
- PR merges refuse behind or diverged local default targets before changing
  refs or saving work, checking published repository state and the selected
  remote. Locally ahead targets remain mergeable.
- Correct the spelling of "public key" in the NIP-05 lookup progress message.
- `ngit release publish`, `ngit nsite deploy` and `ngit container` now print
  plain Blossom upload progress lines when stderr is not a terminal (log files,
  CI, scripts, coding agents). With `--json`, these updates are structured JSON
  Lines on stderr; other diagnostics remain text. Each asset and server
  reports when it starts, how many bytes have been sent (at 10% steps or on
  the next byte event after 15 seconds), retries, and when it finishes or fails.
  Previously the upload was silent until the final replication summary, so it looked like a
  stalled signer. Interactive terminals keep the existing progress bars, and
  `--json` stdout is unchanged.

- Concurrent account imports and deletions preserve unrelated credentials and
  public-index updates in JSON storage.
- Refuse to reassign a known signer alias/profile to another identity while its
  OS credential store is inaccessible, preventing an unexpected identity switch
  when the keyring unlocks. New profiles still support file fallback.
- Reject unused `account login --signer-relay` options when selecting saved
  credentials or importing a bunker URL, with guidance for fresh pairing.
- Resolve abbreviated local commit IDs in `--base` and Git push `base=`
  options before interpreting them as PR event prefixes.
- Named remote-signer profiles can use JSON storage when the OS credential store
  is unavailable, without losing the new connection or binding it to an existing
  default signer. Fresh login replaces the identity's default remote session
  while preserving independent profiles and keys. Failed authentication or
  storage leaves the working selection intact; global login preserves local
  overrides.
- Incomplete local login selections block signing rather than silently using the
  global identity. Account inventory reports unavailable selections accurately.
- File-store logout works on headless Unix systems without a session bus or
  installed Secret Service.
- Bare clone/fetch consumers, including Nix source caches, can load existing
  signers and discover proposal refs. Automatic PR branch visibility remains
  opt-in; this does not provide full bare-repository command or publishing support.
- Repository state ignores names such as `refs/tagsevil` rather than treating
  them as genuine `refs/tags/` entries.

### Security

- Refresh bundled Mozilla certificate roots to 1.0.12, removing the two
  Buypass roots, DigiCert Trusted Root G4, QuoVadis Root CA 1 G3 and 3 G3,
  and Certigna Root CA in line with upstream trust-store policy. This also
  updates the explicit Android HTTP certificate bundle.

- Update `apk-info` to 1.1.1 for upstream malformed-metadata allocation
  and parsing fixes used when inspecting APK release assets. Upstream also
  fixes extraction traversal; ngit does not use that extraction API, and
  this update is not evidence of exploitation in ngit.

- Update `libssh2-sys` to 0.3.4 for upstream bounds checks before
  encrypt-then-MAC SSH packet decryption, avoiding a local source backport.

- Update `rustix` to 1.1.6 for the upstream extended-attribute buffer
  soundness fix (RUSTSEC-2026-0486).

- Update `libz-sys` to 1.1.33 for the upstream build environment disclosure
  fix (RUSTSEC-2026-0418) and bundled zlib 1.4. The previously locked `cc`
  version predates the environment-copying behavior required by the advisory;
  this update is not evidence that ngit build secrets were disclosed.

- Update nostr/nostr-sdk to 0.45.6 for an upstream signature-verification cache
  fix. ngit ingests relay events through this path, so clients should update.
- `ngit release publish` rejects manifest file paths outside the repository root,
  including absolute paths, `..` escapes and escaping symlinks, before opening or
  uploading them. This covers assets, source, notes, icons and images. Explicit
  CLI paths such as `--manifest` and `--notes-file` remain allowed to be absolute.
- Verify signatures of cached update metadata before using it, preventing a
  tampered local cache from directing `ngit update` to an unrelated release.
- Cargo-based updates and the standalone installer run from the detected Cargo
  installation root, avoiding repository-local `.cargo/config.toml` settings
  such as compiler wrappers, linkers and source replacements. User-level Cargo
  configuration still applies.

## [3.0.5] - 2026-10-28

Repair bundled OpenSSL in Unix release archives and avoid unnecessary
repository-history downloads when listing Git-server refs.

### Changed

- Update the pinned ngit-grasp integration-test fixture from 3.0.9 to 3.0.10
  so development and Nix CI use the current server release.

### Security

- Build downloadable Unix release archives with statically linked OpenSSL 3.5.9
  LTS instead of the 3.6.3 supplied by `openssl-src` 300.x. This includes the
  crafted-certificate memory allocation fix for Git HTTPS
  ([CVE-2026-35189](https://openssl-library.org/news/vulnerabilities/#CVE-2026-35189))
  and the other upstream fixes through September 2026. Verify the embedded
  version in packaged binaries before NIP-82 publication. These are upstream
  fixes, not evidence of exploitation against ngit. Source builds using Cargo's
  `vendored-openssl` feature alone still require a patched external static
  OpenSSL until a compatible fixed `openssl-src` is available.

### Fixed

- List Git-server refs without downloading repository history. Server checks
  previously fetched HEAD from each server into the same object database,
  causing unnecessary transfers and 60-second timeouts when cloning repositories
  such as Amber. Proposal pushes fetch missing destination history explicitly
  when calculating their base. Private-repository HTTP authorization is preserved.

## [3.0.4] - 2026-10-27

Update certificate trust and dependencies, improve interactive workflows and
diagnostics, and clarify handling of conflicting installations.

### Security

- Reject compromised eMudhra/emSign intermediate certificates with
  rustls-webpki 0.103.16 and remove the affected root from bundled certificate
  stores with roots 1.0.11. This addresses the risk of TLS endpoint impersonation,
  including relay connections and Android HTTPS. These three advisories cover
  the same CA incident ([RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382.html),
  [0381](https://rustsec.org/advisories/RUSTSEC-2026-0381.html),
  [0383](https://rustsec.org/advisories/RUSTSEC-2026-0383.html)).

### Changed

- Update the pinned ngit-grasp integration-test fixture from 3.0.7 to 3.0.9
  so compatibility checks exercise the current server release.
- Refresh the pinned nixpkgs, rust-overlay, and crane inputs for Nix builds
  and development. The development toolchain moves to Rust 1.99.1; the Nix
  Linux package uses OpenSSL 3.5.9 LTS. Keep Intel macOS on the supported
  nixpkgs 26.05 branch after unstable dropped that platform.
  The native OpenSSL update also includes the crafted-certificate allocation
  fix ([CVE-2026-35189](https://openssl-library.org/news/vulnerabilities/#CVE-2026-35189))
  for Nix-installed ngit; downloadable archives use a separate vendored version.
- Refresh Rustls, ZIP, Negentropy, ctutils, faster-hex, and Tokio, including
  upstream security and safety fixes for which no affected production path was
  identified in ngit. Adapt APK filename decoding to ZIP 9.
- Replace deprecated serde_yaml and its unmaintained unsafe-libyaml dependency
  with serde-saphyr 2.0.0 for release manifests, container manifests, and legacy
  maintainers.yaml files. Preserve tested parsing and configuration round-trip
  behavior, including strict booleans and literal merge keys, without adding
  source snippets to error messages.
- Refresh serde_json to 1.0.154, passwords to 3.1.19, tokio-util to 0.7.20,
  tokio-rustls to 0.26.6, libc to 0.2.191, hyper to 1.12.0, and hyper-util to
  0.1.21 within the existing dependency requirements.
- Refresh mailparse, zeroize, and rstest alongside the security dependency updates.

### Fixed

- Prompt for missing account names, comment bodies, labels, subjects and cover
  notes with `--interactive`. Preserve supplied values and reject missing or
  blank required input before creating accounts or publishing edits.

- Set up remote tracking after interactive patch checkouts. Interactive PR
  checkout now shares the ordinary checkout logic for updates and protection
  of unpublished commits.

- Honor status and label filters and offline mode in the interactive PR menu.
  Show the requested PR when an ID is supplied instead of opening the menu.

- Make `ngit issue create --interactive` prompt for missing subject, body and
  labels instead of rejecting the subject or publishing an empty body without
  asking. Preserve explicit values and use `--subject` in missing-input errors.
  Correct the global help text: interactive prompts are opt-in where supported.

- Shorten error messages to focused recovery steps while retaining source
  details, grouped relay results and underlying causes. Repository-selection
  guidance now includes both `nostr.repo` and Git remotes.

- Keep related-repository lookup diagnostics explicit about unavailable
  search history instead of claiming that no Nostr relays were searched.

- Include paths and access guidance when Git repositories or signing-key
  files cannot be opened, while preserving the underlying filesystem error.

- Retain Git server and connection-method failures when fetching commits.
  Explain relay timeouts, incomplete searches and publication failures in
  plain language, including the possibility of partially accepted updates.

- Use consistent account and signing-key guidance for missing passwords,
  invalid keys and account mismatches. Explain rejected remote signatures
  without requiring knowledge of Nostr key or event terminology.

- Give issue, PR and comment lookup failures consistent guidance for finding
  the ID, checking the selected repository and refreshing offline data.

- Explain how to correct repository selection and malformed `nostr.repo`
  settings. Retain the actual resolution failure for explicit remote names
  and Nostr URLs instead of reporting every failure as invalid input.

- Apply source-aware repository lookup diagnostics across commands, including
  offline reads, repository membership, sync and publishing. Preserve lookup
  categories and per-relay outcomes in JSON errors.

- Make `ngit init` lookup errors show the selected repository source and Nostr
  relay outcomes instead of calling the repository name a coordinate. Keep
  the warning about creating an announcement with `ngit init --force`.
- Make repository lookup errors identify the Git remote, URL, `nostr.repo`
  setting or `--repo` value to check. Group Nostr relays by whether they
  responded without the repository, returned unusable data, or could not be
  checked, with reasons for failed searches. When no search completes, report
  that the repository could not be checked rather than implying it is missing.
- Explain when Git uses a different ngit helper, including an older copy in
  Git's own executable directory, even when `ngit update` says ngit is current.
  A conflicting copy still needs cleanup through its original installation
  method unless both copies are complete, verified standalone installations
  with installer receipts. Only those copies can be consolidated automatically.
  If Git lookup is unavailable, ordinary installs and updates continue with a
  warning; automatic cleanup remains disabled.
  On Windows, unresponsive version checks time out instead of hanging the installer.

## [3.0.3] - 2026-09-21

Fix proposal base selection for PR pushes and draft patches, refresh dependencies,
and clarify agent guidance for repository data refreshes.

### Changed

- Refresh Rust dependencies and the lockfile, including Nostr SDK 0.45.4,
  Reqwest 0.13.5, Rustls 0.23.45, apk-info 1.0.13, mailparse 0.17.0,
  keyring 4.2.0, and the test harness dependencies. Relevant upstream fixes:
  - Rustls rejects TLS 1.3 handshake messages received at the wrong encryption
    level ([GHSA-2mjx-qc3c-rqvc](https://github.com/rustls/rustls/releases/tag/v%2F0.23.45)).
  - Reqwest selects the correct credentials when multiple proxies match a URL
    and recognizes timeouts wrapped in response-body decoding errors
    ([release notes](https://github.com/seanmonstar/reqwest/releases/tag/v0.13.5)).
  - APK analysis can continue when the resource table is corrupt, resolves
    sparse resource entries correctly, and reads ZIP entries lazily to reduce
    memory use with large archives
    ([release notes](https://github.com/delvinru/apk-info/blob/master/CHANGELOG.md#1013---2026-09-10)).
  - The Nostr SDK's local relay, used by the test harness, closes subscriptions
    when their live-event buffer overflows so clients can detect missing events
    ([crate changelog](https://docs.rs/crate/nostr-sdk/0.45.4/source/CHANGELOG.md)).
- Clarify the agent skill's shared repository-data refresh behavior across git
  and ngit commands, and when to reuse cached data with `--offline` to avoid
  redundant relay fetching.

### Fixed

- Fix PR pushes when changes are already on your local default branch or
  another remote but have not been accepted by the Nostr destination.
  A PR that points to the same commit as local `main` or `master` works too.
- Support maintainers who build PRs on a newer local default branch. For a new
  PR sharing local commits that have not been published to Nostr, explain how
  `-o base=<commit-or-ref>` chooses where the proposed changes start. Earlier
  commits remain in Git history. Local changes outside the PR need no confirmation.
- Keep `ngit send` working for drafts made directly on `main` or `master`.
  Rejection messages explain how `--base <commit-or-ref>` lets you choose
  which earlier commits to exclude. Remote names such as `origin` or `github`
  do not establish ownership or accepted history.

## [3.0.2] - 2026-09-18

Fix flaky tests and improve updates, cache recovery, push consistency, relay publishing, and Android TLS compatibility.

### Changed

- Make rapid updates to replaceable events, such as Git state announcements,
  more robust by preferring IDs that are easier to replace again. The extra
  work adapts to recent activity and replacement difficulty and stays bounded.
- Publish updated nsites without waiting for the clock to advance, consistent
  with PR and patch revisions. Manifest timestamps advance past the previous
  version, including when that version is future-dated. Previously, manifests
  more than five seconds ahead were refused; updates now advance past them
  and may be rejected by relays that limit future timestamps.

### Fixed

- Freeze push source objects before planning and publication so concurrent local
  branch or tag changes cannot make repository state and Git server pushes
  refer to different objects within the same ngit push.
- Prevent HTTPS requests, including Nostr web address resolution, from panicking
  in standalone Android and Termux builds. Use bundled CA roots on Android
  while retaining certificate and hostname verification.
- Recover corrupt or incompatible repository and global event caches, including
  queries failing with `Not found`. Keep damaged files for diagnosis, coordinate
  recovery across ngit processes, and restart online fetch planning after a
  reset. Permission, disk-space and other operational errors do not trigger
  cache replacement.
- Return a nonzero exit status and JSON error when no relay accepts a command's
  publication, including account creation and issue or PR edits. Errors include
  the failed relay URLs and reasons; publication still succeeds when at least
  one relay accepts the complete batch.
- Cache outgoing issue and PR subject, cover-note, and label edits only after
  a relay accepts them, so undelivered edits no longer change local views.
  New-account profiles and relay lists likewise enter the cache only after
  relay acceptance.
- Include the relay's rejection reason when a GRASP server is skipped because
  its relay did not accept the state event. Quiet and non-interactive runs
  previously reported only that the event failed to reach the relay.
- Ignore unauthorized status events when ordering issue and PR status changes,
  including merge statuses. An outsider's future-dated event can no longer
  force a legitimate update to adopt a timestamp that relays may reject.
- Ensure rapid metadata and status updates supersede earlier events, including
  PR subject and cover-note edits, automatic issue resolution, and statuses
  that close patches upgraded to PRs. These writers now apply the same
  ordering and permission checks as their readers.
- Align the public GRASP-list library writer and reader on event ordering.
  This writer is not currently exposed through a CLI command.
- The one-line installer now works with older ngit versions that do not have
  `ngit update`.
- If you installed ngit with Cargo, `ngit update` and the one-line installer
  now upgrade it automatically using Cargo's default registry and default
  features. This keeps your installation location, not custom source or feature
  selections.
  You can still choose downloaded binaries with `--method standalone`; the
  installer warns if your terminal is still using the old copy.
- Make installation and repair safer on Unix and Windows: check downloaded
  programs before replacing existing files, recover from failed replacements,
  and require explicit permission to install an older version.
- Fix `ngit update` failing when ngit's Git integration tool
  (`git-remote-nostr`) is missing.
- Try hinted relays alongside cached decrypted private relay lists first
  when cloning a `nostr://` repository;
  only request private-list decryption if a known-private repository's
  announcement is still missing. Public and unclassified discovery failures
  no longer trigger decryption. Explicitly public clones skip private relay
  caches, and unrelated cached relay failures cannot veto a found announcement.
  Follow discovered announcements to their repository relays for canonical refs
  and proposals, even when the announcement came from a separate URL hint.
- Keep usable accounts visible in `ngit account whoami` when a stale inventory
  entry cannot resolve its credentials. Report unavailable candidates separately
  in human and JSON output, with backend-specific lookup diagnostics.
- Prevent fast profile and indexer responses from prematurely timing out
  repository-history fetches. Repository completion thresholds now count only
  repository requests in the current discovery round. Keep deadlines within
  their original budget and report actual elapsed time in timeout errors.
- Reject incomplete relay queries that disconnect or expire before EOSE
  instead of reporting partial history as a successful fetch.

## [3.0.1] - 2026-09-10

### Changed

- `ngit skill install` and `upgrade` now leave managed files uncommitted so each
  repository can apply its own validation and commit workflow, with exact
  non-ignored changed paths available in both human and JSON output.
- The bundled skill uses conservative CommonMark formatting to reduce avoidable
  formatter churn without imposing formatter configuration on consuming
  repositories.

## [3.0.0] - 2026-09-08

### Release overview

ngit v3 is its biggest release yet. With CI, private repositories, software
releases, and plenty more, ngit, powered by GRASP, is quickly becoming a fully
fledged development solution. It launches in tandem with ngit-grasp v3,
GitWorkshop v4, and the new ngit-ci 0.1 as one coordinated release across the
ngit family of tools. These are the changes that define the release. [Read the
full launch story](https://ngit.dev/v3) to see how all four releases fit
together; the detailed entries below record every feature, compatibility
change, and fix.

- **CI is here:** One of the biggest gaps holding projects back from ngit is
  now closed. Discover maintainer-selected coordinators, request, trigger, and
  stop runs, follow workflows down to individual job logs and trust evidence,
  and optionally require a trusted CI result before merging.
- **Private repositories without surrendering identity:** Clone, fetch, push,
  and collaborate on GRASP-08 private repositories using scoped Nostr and Git
  authentication. The repository remains a signed Nostr identity instead of
  becoming an account owned by its server. Basic Buzz support extends clone,
  pull-request, and lifecycle-status workflows to Buzz repositories.
- **Maintainers and repository authority:** Introduce an explicit lead,
  role history, and non-maintainer moderators, with clearer invitations,
  handovers, departures, roster changes, and historical authorization. These
  substantial improvements are backwards compatible for existing repositories
  and confirmed maintainer relationships. The one narrow breaking change is
  that an invited maintainer has no Git-state authority until they accept. That
  pending-invitation boundary is the SemVer reason for the v3 major version
  bump.
- **Pull requests that fit real projects:** Target non-default branches, build
  inferred or explicit pull-request stacks, check out contributor branches on
  demand, record issue-resolution provenance, and merge with stronger safety
  checks.
- **Software releases without the platform:** Think GitHub Releases without
  GitHub, made resilient through Blossom replication. Publish signed NIP-82
  applications, releases, and assets with Zapstore-compatible metadata, then
  update ngit itself from its verified releases.

#### Additional ngit highlights

- **Credential protection:** Move `nsec` and bunker credentials out of Git
  config by default and into the OS credential store, with an ngit-specific,
  user-only file as fallback. This reflects a changed threat model: coding
  agents and other tools now routinely read Git config, making inadvertent
  disclosure much more likely.
- **Nsite and container publishing:** Publish nsites and OCI container images
  through Nostr and Blossom.
- **Accounts and automation:** Add portable local and remote signer selection,
  deliberate credential export, global JSON output and repository selection,
  plus a versioned agent skill installer and upgrader.
- **Repository addresses:** Resolve path-scoped NIP-AD mappings from memorable
  bare domains, with NIP-65 relay discovery when the repository announcement is
  not already cached.
- **Everyday Git compatibility:** Support guarded force pushes with
  `--force-with-lease`, raw object IDs in refspecs, no-op pushes, Git-managed
  tracking refs, and installed remote helpers for additional server protocols.
- **Safer upgrades and recovery:** Update from exact signed NIP-82 releases,
  preserve staged, unstaged, and untracked work through merges, and provide an
  actionable merge recipe when synchronized refs have diverged.
- **Private-network access:** Connect opportunistically to `.onion` relays and
  clone URLs through Tor, and optionally trust host-installed certificate
  authorities for private or development infrastructure.

### Added

- Bare-domain `nostr://` repository URLs can resolve path-scoped NIP-AD
  mappings, including protocol and SSH-key prefixes. NIP-AD mappings and the
  existing hint-less `nostr://<npub>/<identifier>` form now bootstrap missing
  repository announcements through the author's NIP-65 write relays.
- `ngit release publish` can derive its version and source commit from one
  exact Git tag, so tagged CI builds need no positional arguments. Schema-1
  manifests accept Zapstore-compatible local APK `release_source`; ngit
  extracts package/version, SDK, certificate, and ABI metadata from the stable
  Blossom snapshot and rejects conflicts with declarative assertions.
- Schema-1 release manifests can declare Zapstore-style application metadata.
  Tracked local icons and screenshots publish through Blossom, while existing
  HTTP(S) image URLs remain direct references and are never downloaded.
- Add `ngit update`, `ngit update --check`, and exact-version selection backed
  by ngit's signed repository state and trusted NIP-82 release assets. Only
  receipted standalone Unix installations are replaced automatically; Nix,
  Cargo, and unreceipted installations receive non-mutating guidance. The
  canonical website installer template now shares this update path.
- Release manifests can set `release_notes: CHANGELOG.md` to publish the
  matching Keep a Changelog version section. Missing, duplicate, and empty
  sections fail rather than falling back to the complete changelog.
- Add `ngit nsite publish <DIRECTORY>` for publishing an already-built static
  site as a root or named NIP-5A manifest. The command snapshots files
  deterministically, confirms every unique blob on every selected Blossom
  server with batched BUD-11 authorization, then signs and publishes the
  manifest with local or remote signers. Blossom servers may be supplied
  explicitly, read with site metadata, fallback routing, and relay hints from
  nsyte's `.nsite/config.json`, or discovered from the account's kind-10063
  server list.
- Add `ngit container publish <OCI_LAYOUT>` for publishing verified OCI image
  layouts through Blossom and repository-bound Nostr kind-30624 state. The
  command uploads every reachable blob, preserves existing remote tags by
  default, publishes through repository relays, and supports NIP-42 and
  structured CI output.
- **Private repositories via GRASP-08**: discover private repositories through
  encrypted kind-10318 relay lists, then clone, fetch, push, and collaborate
  using NIP-42 relay authentication and repository-scoped NIP-98 Git HTTP
  credentials. Private repository events stay on repository relays instead of
  leaking through indexers, fallback relays, or account relay fanout. Copied
  repository URLs can also be classified as private from GRASP-08 NIP-11
  metadata before discovery begins.
- **Basic Buzz support**: clone Buzz repositories, view pull requests and their
  lifecycle status, and push new or updated pull requests and status changes
  through authenticated Buzz relay and Git transport. Normal branch and tag
  pushes are not supported, and Buzz pull-request comments cannot be viewed or
  published because Buzz uses kind 1 while ngit uses NIP-22 kind 1111.
- Stored accounts can be selected for one ngit command with global
  `--signer <npub|alias|profile-name>`, or for one Git command with
  `git -c nostr.signer=<account>`, without changing the configured login.
  `ngit account login <account>` reactivates retained credentials and
  `--alias` adds a portable signer name. An explicit selector that is missing,
  invalid, or ambiguous fails closed.
- Add portable one-shot and export paths for both signer types:
  `--nsec-file` reads a local key, while interoperable `--nbunksec` and
  `--nbunksec-file` reuse an established NIP-46 session. Secret-file targets
  must be small regular files and, on Unix, use mode `0400` or `0600`.
  `ngit account export-keys` returns the selected account's npub plus `nsec`
  for a local signer or `nbunksec` for a remote signer.
- `--json` is now a global option for all ngit commands. Machine-readable
  results are written to stdout only after command completion, diagnostics and
  progress stay on stderr, and mutating commands return useful event IDs and
  metadata. JSON output cannot be combined with interactive mode.
- Pull requests can target a non-default branch with `git push -o target-branch=<branch>` or `ngit send --target-branch <branch>`. Root PR events expose the target as an indexed `b` tag, and listing, viewing, updating, merging, and applied-status detection honor the immutable target; omitting the option retains default-branch behavior. `ngit merge` resolves an explicit target against the latest Nostr repository state, fetching the target commit without mutating tracking refs, so a stale local clone cannot merge onto old target history.
- Pull requests automatically select the unique most-advanced tip of the author's other open or draft PRs when it is in the new proposal's history and ahead of the target branch. Existing children follow later authorized parent updates after they are rebased, while stale children and ambiguous unrelated parents fail closed. `git push -o base=<commit|branch|event>` and `ngit send --base <commit|branch|event>` override inference for that publication; PR roots select their latest authorized update, specific PR-update events select their historical commit, and unique event-ID prefixes are accepted. Repeat an explicit historical base on later child updates to keep that deliberate pin instead of following the open parent lineage.
- Issue-resolution status events now identify the triggering commit and, when
  attribution is unambiguous, the proposal and merge commit that caused the
  status change.
- Add a multi-stage `Containerfile` for building a minimal Alpine-based ngit image, plus a CI smoke test that builds the image and runs `ngit --version`.
- Add an opt-in `native-tls-roots` build feature that trusts certificate authorities installed on the host alongside WebPKI roots, enabling WSS connections to relays and GRASP servers using private, corporate, or development CAs.
- `ngit repo --json` now exposes `selected_maintainer`, `confirmed_maintainers`, `invited_maintainers`, `lead_maintainer`, and the directional `maintainer_edges` alongside the backward-compatible full `maintainers` set.
- Add `ngit skill install`, `upgrade`, and `status` commands plus local and global reminder opt-outs for repository-managed coding-agent guidance. Installs add a slim versioned `SKILL.md` and eight on-demand `reference/*.md` guides to both Codex and Claude discovery paths, including static-site publication with `ngit nsite`, and append a compact pointer only to existing `AGENTS.md` or `CLAUDE.md` files that do not already mention ngit. Installs and upgrades preserve supported symlinks, protect modified or newer copies unless forced, and create distinct guidance-only commits; non-maintainers are advised to push the commit as a pull request, while `ngit init` leaves installation as an explicit suggested follow-up.
- Expand `--repo-relay-only` to all ngit commands that publish nostr events.
- Git server clone URLs can use installed `git-remote-<scheme>` helpers for listing, fetching, and pushing. Installing a helper is treated as consent for signed repository announcements to invoke it, subject to Git's protocol policy; recursive `nostr`, internal `fd`, and GRASP-reserved `ws`/`wss` schemes are not delegated.
- Global `--repo <REMOTE|NADDR|NOSTR-URL>` argument selects the target repository for repo-scoped operations (`send`, `issue`, `pr`, `repo`, `sync`, and every other command that resolves a repository coordinate). Available at any command position (`ngit --repo upstream issue create`, `ngit issue --repo upstream create`, `ngit issue create --repo upstream`). Value is first matched against configured remote names, then parsed as an naddr, then as a `nostr://` URL.
- Repo-coordinate resolution now prints a `target repository: <naddr> (source: ...)` diagnostic when publishing repo-scoped events, so an incorrect target is visible before the event is signed.
- Opportunistic Tor support for `.onion` relays and clone URLs. ngit uses an available SOCKS5 proxy from `NGIT_TOR_PROXY` or probes the common system Tor and Tor Browser ports (`127.0.0.1:9050` and `127.0.0.1:9150`). Unavailable onion entries fail immediately so they do not delay clearnet alternatives. See `docs/onion.md`.

### Changed

- The bundled coding-agent skill is rewritten around the guides published at
  https://ngit.dev. `SKILL.md` keeps the rules agents get wrong and points each
  task slice at its bundled reference, the matching guide, and
  `ngit <command> --help`; the reference files drop material the guides cover
  better, describe capabilities instead of choosing workflow policy, and gain a
  rule to preserve choices the user or repository already made. The skill now
  states that it documents ngit v3 and how to install or update an older host,
  merges `reference/repo-settings.md` into `reference/repositories.md`, and
  corrects the `setup-ngit` action tag (`v3`), the issue auto-resolution
  keywords, and the canonical `ngit pr merge` behaviour.
- `ngit skill install` and `upgrade` delete reference files that a later ngit
  no longer bundles, resolving the same canonical symlinks as bundled files,
  and stage the deletion in the guidance commit. A lingering retired file is
  reconciled even when the skill version is already current.
- The top-level `ngit merge` command is now a compatibility alias for the
  canonical `ngit pr merge` command. Both spellings create the same local
  no-ff merge on the PR's declared target (or repository default), share
  conflict handling and options, and refuse closed or already-applied PRs
  before changing Git state. Preparing the local merge no longer requires a
  maintainer identity; the later Git push enforces repository authority and
  publishes the Nostr applied status. Ungated JSON keeps the PR `id`, `entity`,
  and `action` (`merged` or `conflicted`) while omitting the unrequested CI
  projection and unpublished event.
- JSON command-result envelopes now use top-level `command_status: "ok" |
  "error"` instead of the ambiguous `status` field or `ok` boolean. Nested
  fields continue to describe domain results, so a successful `ci status`
  query can pair `command_status: "ok"` with `ci.conclusion: "failure"`.
  Release, nsite, and container publication envelopes advance to format
  version 2 for this breaking schema change.
- `ngit merge` now accepts `--require-ci-trust`, matching `ngit pr merge`.
- Repository hosting flags now distinguish grasp-derived infrastructure from
  deliberate additions. `ngit init` uses `--additional-relay` and
  `--additional-clone`; `ngit repo edit` replaces whole-list
  `--grasp-server`, `--relay`, `--clone`, and `--hashtag` flags with repeatable
  `--add-*` and `--remove-*` actions. Repository identifiers can no longer be
  changed through `repo edit` because doing so creates a new coordinate.
- GRASP service URLs may include a non-root base path. Repository announcements, `nostr://` relay hints, Git push/fetch, and explicit GRASP-06 PR endpoints preserve the configured path.
- `ngit account whoami` now inventories every usable stored account from local, global, and system Git config, `credentials.json`, and the OS credential store; groups identities by npub; lists distinct local-key and remote-signer connections with their npub/alias selectors and connection-specific scope badges; and prints shared guidance for one-shot ngit or Git use, local/global activation, alias creation, and removing a local override. `ngit account list` is a visible alias, while `ngit account login <account>` adds a concise activation form alongside the existing `--signer` spelling. A non-secret account index makes newly stored OS-keyring identities discoverable without relying on platform-specific keyring enumeration.
- Logged-in accounts answer NIP-42 authentication challenges from repository
  relays, and from the account's inbox or outbox relays while publishing, but
  decline challenges from unrelated relays such as indexers and fallbacks.
- Now that ngit-grasp repository-relay synchronization has matured, repository state and collaboration events are fetched exclusively from relays declared by the repository. This makes repository relays the authoritative collaboration view and allows grasp servers to provide moderation in the future without filtered events being restored from user relays. URL hints, fallback relays, and announcement indexers are limited to repository announcements; user relays are limited to profile metadata, relay lists, and user GRASP lists. Publishing still fans out to relevant user relays unless `--repo-relay-only` or `nostr.repo-relay-only` is set.
- Open and draft PRs from other users are no longer downloaded as branches by
  default. `ngit pr checkout` opts an individual PR back in with its familiar
  shorthand-suffixed branch name and keeps later fetch, pull, and push tracking
  intact. The new default applies to fresh and existing clones; existing clones
  keep previously downloaded tracking refs until `git fetch --prune`. Set
  `nostr.auto-pr-branches=true` explicitly to restore automatic downloading.
- Global event caching now falls back to an in-memory cache when persistent storage is unavailable, allowing ngit to operate in restricted or sandboxed environments. Set `NGIT_CACHE_DIR` to select a writable persistent cache directory; repository caches remain strict and require the Git common directory to be writable.
- Upgrade NostrDevKit dependencies from the `0.45.0-alpha.2` prerelease series to the stable `0.45.0` release.
- Align maintainer terminology with gitworkshop: every pubkey in the directional maintainer graph has maintainer rights, while "invited" identifies an unreciprocated relationship rather than reduced authority. Reciprocal graph membership confirms co-maintainers, and a unique highest-listed confirmed maintainer is shown as a coordination-only lead. `ngit repo` describes whom each confirmed maintainer lists and, when informative, who invited an unconfirmed maintainer. Acceptance defaults now reciprocate the sole confirmed maintainer or unique lead, retaining the selected maintainer only for ambiguous non-interactive cases.
- Accepting co-maintainership (`ngit repo accept`, and the auto-accept that runs during push and status commands) no longer rewrites `nostr.repo` or the `origin` remote to point at the accepter's own coordinate. The coordinate a repository resolves from is the root of trust; re-rooting it on your own announcement — which always lists you as a maintainer — would make it impossible to observe the inviter removing you later. Resolution stays on the inviter's coordinate, so a removal surfaces naturally (for example as a refused push); only `ngit repo edit` / `ngit init` change the resolved coordinate deliberately. When `origin` is not a `nostr://` remote, `ngit repo accept` now prints how to add a nostr remote for the inviter's coordinate instead of claiming pushes will work.
- `ngit account login` and `ngit account create` now store local keys and typed remote-signer records in the OS credential store, falling back to a user-only file store in ngit's data directory when no OS store is available. With credential-backed storage, Git config keeps only public account-selection and alias metadata. Plaintext values in Git config remain supported indefinitely and are never rewritten by reads; run `ngit account login` to move an existing plaintext login into a credential store. The `nostr.secret-storage` Git config item, `NGIT_SECRET_STORAGE` env var, or `--secret-storage` flag on `ngit account login` / `create` selects `auto` (OS store then file store), `file`, or `git-config` (plaintext, the previous behaviour); when a secret cannot be stored, login fails with guidance instead of silently saving plaintext. `ngit account logout` keeps the stored secret — the store may hold the only copy of the key — and prints the `ngit account forget-keys <entry>` command that removes it; `ngit account logout --forget` does both in one step. Generated keys are no longer printed by `ngit account create`; use `ngit account export-keys` when the secret needs to be revealed deliberately. See `docs/credential-storage.md`.
- Repository-coordinate resolution now follows a documented priority: (1) explicit `--repo`, (2) `git config nostr.repo`, (3) current branch's tracked upstream if a `nostr://` remote, (4) `origin` if a `nostr://` remote, (5) sole remaining distinct nostr coordinate. When multiple distinct coordinates remain and none of the earlier rules match, ngit errors by default and prints how to disambiguate, instead of silently picking one at HashMap-iteration random. Interactive selection is offered only when `-i` is explicitly requested and uses deterministic (name-sorted) ordering.
- `ngit init` first-time use now recreates the existing `origin` as a remote named after the git server's domain (e.g. `github` for github.com; deeper hosts drop the public suffix and dash-join the rest, like `git-fiatjaf` for git.fiatjaf.com; name collisions get a numeric suffix) instead of discarding its URL entirely when `origin` is repointed at the nostr URL. Branch upstreams and existing tracking refs are untouched.
- `ngit init` now pushes git data and publishes the repository state in-process instead of spawning `git push` / `ngit sync` subprocesses. The state is cached and broadcast only after a Git server accepts the data and a relay accepts the event. A failure while pushing or establishing the state is a real error that reports that the announcement was already published and names the follow-up command (`git push -u origin <branch>` or `ngit sync`), instead of being downgraded to a warning.
- Repeat `ngit init` on a repository that already has a state event republishes it as a fresh event (identical refs, new event id) through the same acceptance-gated flow as a push, so relays and git servers newly added to the announcement receive the repository state immediately instead of only on the next `git push`. Establishing the state during init now requires at least one reachable git server.
- `ngit init` on a repository with a pre-existing reachable `origin` now records `refs/remotes/origin/*` remote-tracking refs for the branches covered by the published state, so ahead/behind reporting against the repointed nostr `origin` is correct before the first push.
- The remote helper no longer creates, updates or deletes `refs/remotes/<remote>/*` tracking refs itself: git's own transport layer performs those updates for every ref the helper reports `ok`, mapping the destination through `remote.<name>.fetch`. The helper's only remaining local ref bookkeeping is deleting legacy tag tracking refs written by old ngit versions. Two behaviours deliberately change to match vanilla git semantics: a remote whose `remote.<name>.fetch` refspec has been narrowed no longer receives tracking refs for pushed branches outside that refspec, and `git push <nostr-url>` with no configured remote now completes without the helper's previous bookkeeping error, writing no tracking refs.

### Removed

- Remove the former `ngit pr merge --squash` option so the canonical command
  and its top-level alias expose one identical no-ff merge interface. Use Git's
  manual squash workflow when a single-parent result is desired.

### Fixed

- Invalid repository self-`defer` role records are now author-scoped health
  problems instead of repository-wide failures. A strictly later signed
  self-role restores current authority without rewriting the malformed
  history; otherwise only that signer is gated and can explicitly repair the
  record with `ngit repo edit --repair-self-defer` or accept a fresh role. A
  numeric repair now merges a same-role successor into one multi-interval
  record so the signed replacement does not retain a duplicate-role conflict.
- Unparseable repository role records, including records with non-hex
  subjects, no longer abort repository parsing or read as a signed departure.
  They remain byte-for-byte on the source announcement but never grant
  authority or enter copied history. An author whose own role records are
  exclusively malformed is blocked —
  excluded from authority as an author-scoped health problem that gates only
  that signer's announcement edits (no automated repair exists yet) — while
  the repository stays readable through the selected coordinate instead of
  suggesting a follow-lead redirect that cannot resolve. A valid numeric
  departure still departs, and still redirects, even beside malformed tags.
- The `nostr://` Git remote helper now accepts raw commit object IDs on the
  source side of push refspecs, matching Git's normal behavior for commands
  such as `git push origin <oid>:refs/heads/recovery`. Branch and lightweight
  tag destinations are recorded in repository state without requiring a
  temporary local ref.
- Blossom presence checks and upload responses now treat a server's MIME type
  as representation metadata rather than blob identity. Content-addressed bytes
  can be reused by files with different media types, so an existing empty blob
  labelled `inode/x-empty` no longer blocks publication of an empty CSS file;
  hash, size, and descriptor URL validation remain strict.
- `ngit update` now recognizes signed prerelease events whose NIP-82 channel
  matches the first SemVer prerelease identifier (`rc.7` uses `rc`, `beta.2`
  uses `beta`) for both automatic and exact-version updates, while continuing
  to accept backward-compatible `main`-channel events. Stable releases remain
  restricted to `main`, and pending-release warnings now use the correct
  singular or plural verb.
- Remote-signer login no longer overwrites a different NIP-46 connection for
  the same npub before failing to persist Git config. A bare npub retains its
  default signer, while `--alias <name>` stores and selects additional signer
  sessions independently for login, push, and `account export-keys`.
  Credential-store alias values remain raw npubs so older ngit versions can
  continue reading them. If only one session remains and it was stored for an
  alias, either the npub or alias can still select it; multiple sessions with
  no default require an alias.
- `ngit account export-keys --secret` prints only the selected account's nsec
  or nbunksec, providing a direct human-readable export without a JSON wrapper
  or interactive menu.
- `ngit repo edit` now refreshes the maintainer's current announcement from
  every NIP-65 write relay before deriving a replacement. A cold cache can no
  longer let a stale indexer announcement make a targeted `--add-*` edit drop
  existing grasp servers, relays, clone URLs, hashtags, or membership data;
  incomplete account-relay reads fail before anything is signed or published.
- `ngit merge` now preserves staged, unstaged, and untracked changes across
  the merge commit and branch switch, including the staged/unstaged boundary.
  If those changes conflict with the merged target, ngit rolls the merge back
  and restores the original branch and worktree. Linked worktrees are
  supported when the command runs from the worktree that owns the target
  branch; if another worktree owns it, ngit refuses before changing either
  worktree or the shared target ref.
- `ngit init --defaults` no longer drops grasp hosting when `--additional-clone`
  or `--additional-relay` is supplied. Additional infrastructure supplements the
  account's preferred grasp servers (or ngit's defaults) instead of silently
  replacing them, so the announcement keeps its grasp-derived clone URLs and
  relays. Publishing without any grasp server is now stated explicitly with an
  empty value, `--grasp-server ""`, which also requires an additional relay and
  clone URL of its own. Republishing an announcement that genuinely declares no
  grasp servers no longer grafts the defaults onto it.
- `ngit init` and `ngit repo edit` refuse to publish a repository announcement
  whose relay or clone field would be empty, naming `--grasp-server`,
  `--additional-relay` and `--additional-clone` as the ways to supply the
  missing half. The check runs on the resolved announcement before anything is
  signed, so it covers every flag shape and repository configuration, including
  a metadata-only edit of an announcement that already lacks hosting — which
  previously republished the unusable announcement and then failed while
  pushing git data with no git server to connect to.
- Prevent TLS client initialization from panicking after Reqwest 0.13 selected
  AWS-LC alongside rust-nostr's Ring provider. Reqwest remains
  provider-neutral while ngit explicitly installs Ring before constructing
  either its application or library HTTP clients.
- Repository-conditioned global signer identities, aliases, and secret-storage
  policies selected through Git `includeIf` `gitdir` conditions are now
  resolved in repository context. Conditional signers work for
  `ngit account whoami` and ordinary signed commands, while
  `nostr.secret-storage` and legacy `nostr.credential-store` settings control
  login storage and plaintext hints.
- ngit now honours `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM` and `GIT_CONFIG_NOSYSTEM` when resolving Git config scopes outside the repository. libgit2 does not apply these to the config ngit opens, so a login stored, read or removed with `--global` (or any global-scope read, such as the secret-storage policy) previously went to `~/.gitconfig` regardless of the redirect, silently overwriting the real global login of anyone who sandboxes ngit with the documented variables.
- Keep `--json` output parseable by sending relay-fetch summaries such as `no updates` and `updates: ...` to stderr instead of stdout.
- `git push --force-with-lease` now works with `nostr://` remotes: matching leases authorize guarded non-fast-forward updates, while stale leases reject the push before a conflicting repository state can be published.
- `git push` of a `pr/` branch alongside branch or tag changes now reports the proposal ref as failed when no git server accepts the pushed git data, matching the branch/tag refs. Proposal events are broadcast to the repository and user relays only after a git server accepts the pushed data; previously the helper told git `ok` and recorded a `refs/remotes/<remote>/pr/<branch>` tracking ref in that total-failure case even though the proposal events were never broadcast.
- `git push` to a nostr remote now treats a git server that already has every requested change as a successful push target, so no-op pushes (re-pushing a tag that is already present, deleting an already-deleted branch) succeed instead of erroring, including under `nostr.nostate`. Git data is no longer pushed to a GRASP server whose paired relay did not accept the staged state event, and the locally cached repository state is only updated after a git server accepted the pushed data and a relay accepted the state event, so a failed or interrupted push leaves the previous state authoritative instead of caching an unpublished replacement.
- Git pushes that encounter libgit2's internal protocol assertion now retry
  through the system Git transport, allowing affected SSH servers such as
  tangled.org to accept the same push.
- Make ahead/behind commit walks topology-complete so merged side-branch commits with equal timestamps are not skipped, restoring every issue-resolution status generated from a multi-merge push.
- Fast successive repository and proposal updates now order reliably despite Nostr's whole-second timestamps. Repository state, announcements, and statuses use bounded nonce grinding with a timestamp fallback; GRASP now honors the lower-event-ID tie-break for same-second state replacements. Patch revisions and pull-request upgrades or updates remain strictly ordered by timestamp.
- `ngit init` first-time use no longer fails to publish git data for existing `origin` refs that were never downloaded locally (e.g. tags after a `--no-tags` or single-branch clone): the missing objects are now fetched from the origin by ref name before the repository state is signed, and refs whose objects still cannot be obtained are excluded from the state event instead of being advertised as oids no git server holds.
- Fix silent mis-targeting of repo-scoped events (`ngit send`, `ngit issue create`, `ngit pr *`, `ngit repo`, etc.) when a repository had multiple `nostr://` remotes with disagreeing coordinates. Previously the resolver iterated a `HashMap` and picked the first key it saw, ignored `nostr.repo`, and printed no diagnostic; the effect was that PRs and issues could be published against the wrong repository coordinate without warning. See the documented priority under "Changed".
- `ngit merge` run with no argument on a bare `pr/<name>` branch now falls back to matching the branch's tip commit against the published tips of open and draft PRs when the logged-in-author mapping finds zero or several candidates. A maintainer merging a contributor's PR from a hand-made bare branch, and a logged-out user merging their own, now resolve the PR instead of erroring; when several open PRs share both the branch name and the tip commit, merge still asks for an explicit event-id.

## [3.0.0-rc.8] - 2026-09-04

- Eighth v3 release candidate, hardening malformed maintainer-role recovery,
  accepting raw object IDs in push refspecs, recognizing prerelease update
  channels, adding canonical bootstrap installers, and reusing identical
  Blossom blobs across MIME representations.

## [3.0.0-rc.7] - 2026-09-03

- Seventh v3 release candidate, preserving backward-compatible signer records,
  distinguishing multiple remote-signer connections for one identity, adding
  direct credential export, and publishing ngit's complete cross-platform
  release through NIP-82 from the GitHub release workflow.

## [3.0.0-rc.6] - 2026-09-03

- Sixth v3 release candidate, unifying resilient Blossom publication and
  compact progress reporting across releases, nsites, and containers; adding
  shared quiet output and CI-trust-gated merges; preserving dirty worktrees;
  and hardening repository hosting and patch validation.

## [3.0.0-rc.5] - 2026-09-01

- Fifth v3 release candidate, making automatic PR branch downloads opt-in,
  exposing issue edit history, improving release publication feedback and
  compatibility, hardening Windows credential writes, and avoiding private
  discovery requests for already-resolved public repositories.

## [3.0.0-rc.4] - 2026-08-31

- Fourth v3 release candidate, adding release-aware self-updates, project
  container manifests, changelog-derived release notes, and Zapstore-compatible
  application and APK metadata, with hardened Blossom placement verification
  and clearer viewer-relative CI trust labels.

## [3.0.0-rc.3] - 2026-08-29

- Third v3 release candidate, adding NIP-5A static-site and OCI container
  publishing and fixing maintainer state handoff and TLS provider selection.

## [3.0.0-rc.2] - 2026-08-29

- Second v3 release candidate, fixing the TLS initialization regression in
  rc.1.

## [3.0.0-rc.1] - 2026-08-29

- First v3 release candidate for upgrade, compatibility, and cross-platform
  packaging validation. Detailed v3 changes remain under Unreleased until the
  final 3.0.0 release.

## [2.6.3] - 2026-07-10

### Fixed

- `ngit init` now promptly reports actionable account setup guidance when no signer is configured, instead of repeatedly trying to prompt for an nsec.

## [2.6.2] - 2026-07-07

### Fixed

- `git push` to the default branch now never publishes duplicate PR merge/applied status events for PRs that are already marked applied; also improved merge detection now using the pre-push nostr repo state rather than git internals

## [2.6.1] - 2026-06-29

### Fixed

- Remove accidental extra relay calls to check for new ngit versions; version checks now only use update relays when already connected to them.

## [2.6.0] - 2026-06-26

### Added

- `ngit merge` merges a PR into the default branch as a no-ff merge commit (recording the PR nevent and author in the commit message) without pushing
- `ngit pr` and `ngit issue` commands that accept a PR/issue event ID now accept unique hex prefixes, with or without a leading `#`; ambiguous prefixes fail with the matching items listed
- `ngit init -u ...` / `--u ...` / `--upstream ...` publishes the informational NIP-34 `u` tag for subordinate forks, and `ngit repo` now displays/serializes existing `u` metadata without ever inventing it by default
- `ngit account connect` as an alias for `ngit account login -i` (interactive nostr connect login) [hzd149]
- Pushing commits that include issue-closing keywords (e.g. `fixes` / `resolves`) followed by #<hex-event-id-or-8-char-prefix> or nostr:nevent123 now auto-resolves referenced issues
- Added env-var and git-config options to increase libgit2 HTTP connect and per-socket I/O timeouts, helpful for large pushes with git servers that may be silent for longer than the default timeout; `NGIT_HTTP_CONNECT_TIMEOUT_MS` / `NGIT_HTTP_IO_TIMEOUT_MS` override `nostr.http-connect-timeout-ms` / `nostr.http-io-timeout-ms` for one-off commands — thanks to new contributor mstrofnone
- warn when newer ngit version available

### Changed

- Use git index relays along side relay hints to find repositories during cloning
- Bump dependencies: updated to rust-nostr v0.45.0-alpha.2 (required significant internal refactoring); semver-compatible lockfile updates across the board; dev-dependencies rstest 0.23 → 0.26 and mockall 0.13 → 0.14
- The interactive remote-signer login menu now has a single "bunker" option that shows the QR code and the nostrconnect:// connection string together while it waits for the signer to connect, and concurrently offers options to manually paste a `bunker://` url, change the signer relays, or cancel; previously these were separate menu entries gated behind ctrl+c [hzd149]

### Fixed

- Merge status detection now handles updated PRs correctly
- Better default branch and merge-base detection when force-pushing PRs
- `cargo install ngit` was failing to build due to an upstream dependency picking up an incompatible `git2` version
- Pushing a tag through a `nostr://` remote wrote a stray ref at `refs/remotes/<remote>/<tagname>` — git's remote-tracking branch namespace — so tags appeared as remote branches in `git branch -r`, IDE listings, completion, etc. The remote helper no longer writes a per-remote tracking ref for tags (the local `refs/tags/<name>` is git's single source of truth), and `ngit sync` sources tag push refspecs directly from the nostr state event oid. On the next push or `ngit sync`, any stray legacy entries are deleted automatically.
- Invited co-maintainers auto-accept maintainership during push and auto-update the remote to reflect their npub. This no longer breaks the push.
- `ngit send --in-reply-to` now errors before publishing an update to an existing PR when the signer is neither the proposal author nor a repository maintainer.
- Push reporting no longer returns `ok` before any git server has successfully received the git data.
- State events are no longer broadcast before the git data is successfully pushed: ngit now publishes the state event to GRASP servers using their purgatory support, pushes the git data, then only broadcasts to additional relays after at least one git server succeeds, so `ok` requires the latest state on at least one relay and the git data on at least one git server.
- `.onion` hosts supplied as a relay-hint segment in a `nostr://<npub>/<host>/<repo>` URL no longer get a stray `wss://` prefix, which previously made onion relays unreachable. Same fix applies to the `?relay=` query-string form.

### Removed

- NIP-05 signer-URL lookup removed from the remote-signer login flow; it was unused and added an extra step before reaching the bunker / QR-code screen

## [2.5.0] - 2026-05-26

### Changed

- `git push pr/<branch>` and `ngit send` now default to PR kind for new proposals when the repository has at least one GRASP server; previously only oversized commits (>60 KB) or those containing submodules triggered PR kind automatically
- When a PR cannot be pushed to the repository's GRASP servers, ngit uses GRASP-06 instead of creating a new personal-fork announcement; `ngit send --git-server` or `git push -o git-server=<url>` lets contributors target a custom git URL or GRASP server explicitly
- `ngit init` republishes now preserve unknown tags from the existing announcement instead of silently stripping them, so tags added by a future ngit version or third-party tool are never lost on republish; a yellow warning lists the carried-over tag names and `--clean` will remove them
- `ngit pr apply`, `ngit pr checkout`, and `ngit pr list` now consult git servers lazily — only when the needed commit is not already present locally — and share a single fetch helper; previously each command had its own near-duplicate fetch logic, and `checkout` fetched unconditionally even when the commit was already local — thanks to m0wer for the contribution
- `ngit pr checkout` (and the interactive path in `ngit pr list`) now tries the submitter-supplied clone URLs from the PR event as a fallback when the repo's declared git servers don't carry the PR tip, matching the existing behaviour in `ngit pr apply`; this fallback is disabled for passive `git clone`/`git fetch` paths to prevent a malicious submitter slowing down every repo operation
- Integration test harness completely rewritten for greater reliability and speed

### Fixed

- Force-pushing a rebased `pr/<branch>` produced a PR update event with a stale `merge-base` tag; the remote helper was forwarding the original stored tag instead of recomputing from the actual git topology; the merge-base is now always recomputed from `git merge-base` for every push type
- `ngit pr checkout` correctly checked out the PR as a local branch but left the working directory at its previous state
- `ngit pr checkout --force` on a patch-kind proposal failed with "failed to find parent commit" when the new revision depended on a commit not yet in the local repo; the fetcher now retrieves the parent from the git servers before applying
- `ngit send --in-reply-to <hex_event_id>` for a non-root reference (e.g. an issue mention) emitted an `["e", ...]` tag instead of the NIP-21 `["q", ...]` quote tag; hex and bech32 inputs now produce the same tag

## [2.4.4] - 2026-05-16

### Added

- `ngit sync --trust-server` (`-t`): when a git server is fast-forward ahead of nostr state, sync reports the affected refs and requires `--trust-server` to sign and publish an updated state event reflecting the server's commits; in non-interactive mode the update is auto-accepted
- `nostr.trust-server-domains` git config setting: semicolon-separated list of git-server hostnames that `ngit sync` automatically trusts when they are fast-forward ahead of nostr state, without requiring `--trust-server`; the new commits are also pushed to any other git servers; can be set globally (`git config --global nostr.trust-server-domains 'github.com;codeberg.org'`) or per-repository
- Diverged-branch detection in `ngit sync`: branches where the git server and nostr state have each made commits the other lacks are always reported with a concrete recovery command (`git fetch <url> <branch> && git push <nostr-remote> +<branch>`) and cannot be resolved with `--trust-server`

### Fixed

- fast-forward push to a `pr/` branch backed by a PR event (kind 1618) or PR update event (kind 1619) failed with "event is not a patch"; these events store the tip commit in a `"c"` tag rather than a `"commit"` tag, so `get_commit_id_from_patch` now checks the `"c"` tag for PR/PR-update events before falling back to the mbox content heuristic
- fast-forward push to a `pr/` branch that is based on an existing PR event produced a PR update event with an incorrect `merge-base` tag; the previous tip of the PR was used as the merge-base instead of the original branch divergence point; the fix reads the `merge-base` tag from the root PR event and forwards it unchanged into the PR update event
- patches containing submodule entries (mode 160000) now return an error from `create_commit_from_patch` instead of crashing the `git-remote-nostr` process with signal 11 (SIGSEGV); libgit2's `apply_to_tree` dereferences a null pointer on such entries rather than reporting an error, so the submodule diff is detected before calling into libgit2 and the proposal is skipped gracefully; `ngit send` and the `pr/` branch push path in `git-remote-nostr` now also detect submodule entries up-front and automatically use PR mode so the commits are pushed directly rather than sent as patch events

### Documentation

- strengthen `pr/` branch prefix requirement in ngit skill: add a mandatory key rule bullet and a CRITICAL callout in the PR workflow to prevent LLMs from omitting the prefix
- document in ngit skill that omitting `-o title=` / `-o description=` when pushing a single-commit PR is preferred — ngit uses the commit subject and body automatically
- clarify newline handling in ngit skill: `git push -o 'description=...'` requires literal `\n\n` (ngit's push-option parser converts them); `ngit send --description` requires `$'...\n\n...'` ANSI-C quoting since the shell passes the argument verbatim and does not interpret `\n` in double-quoted strings

## [2.4.3] - 2026-05-01

### Fixed

- when a repo has multiple `nostr://` remotes sharing the same identifier, relays could return state events authored by maintainers of the _other_ remote; without filtering, the newest event won regardless of author, pointing refs at the wrong commits; state event candidates in `run_list` are now filtered to maintainers of the current remote's repo announcement

## [2.4.2] - 2026-04-28

### Fixed

- when submitting a PR (via `--force-pr` or when the existing proposal is already a PR kind), repository GRASP servers were never tried when pushing proposal refs; a URL normalisation mismatch (`repo_grasps` holds normalised hostnames but the comparison was made against full clone URLs) meant the candidate server list was always empty, so every submission fell through to the fork-creation / personal GRASP server fallback path instead of pushing directly to the repository's own GRASP servers

## [2.4.1] - 2026-04-22

### Fixed

- `fatal` errors during clone/fetch when an open PR's git data isn't available on the repository's specified git servers

## [2.4.0] - 2026-04-10

### Added

- git worktree support (a3b0bf6) - thanks to new contributor m0wer

### Fixed

- more robust patch parsing and gracefully handle errors (7a36aed, e1dd109, 6a2245d)
- panic when cloning a bare `nostr://npub/identifier` URL with no relay hints (f3a6ae8)
- repository identifiers containing reserved characters (e.g. spaces, emoji) are now percent-encoded in `nostr://` clone URLs and GRASP HTTP paths, per [NIP-34](https://github.com/nostr-protocol/nips/pull/2312)
- gracefully handle errors identifying potential PR merges on push (3daf61e)

## [2.3.0] - 2026-03-05

### Added

- **Issue management**: new `ngit issue` subcommand group (`list`, `view`, `create`, `close`, `resolved`, `reopen`, `comment`, `label`) for creating and viewing NIP-34 issues and posting NIP-22 comments
- **PR comments and viewing**: `ngit pr view` shows full PR details with all comments in chronological order; `ngit pr comment` posts a NIP-22 comment
- **NIP-32 labels**: apply hashtag labels to issues and PRs via `ngit issue label` / `ngit pr label`; labels from kind-1985 events are merged with inline `t` tags (author and maintainer only)
- **Set subject**: `ngit pr set-subject` / `ngit issue set-subject` — update the displayed title of a PR or issue after the fact via a NIP-32 kind-1985 `#subject` label event (author or maintainer only)
- **Cover notes** (kind 1624, experimental): attach a summary or context note to a PR or issue via `ngit pr set-cover-note` / `ngit issue set-cover-note`; displayed in place of the description in `view` output; designed to be pinned to the top of long threads
- **Repo-only relays**: new `nostr.repo-relay-only` git config key; when `true`, nostr events are sent only to the repository's own relays, skipping personal write and default relays; enable with `git config nostr.repo-relay-only true` or `ngit init --repo-relay-only`
- **`ngit account whoami`**: show the currently logged-in account(s); improved detection of credentials set at the system git config level (`/etc/gitconfig`)
- **SKILL.md**: AI agent skill file for working with ngit repositories

### Fixed

- `ngit pr checkout` now requires `--force` when the local branch has diverged from the proposal branch
- `ngit issue list` missing `--comments` flag added
- NIP-22 comment compliance fixes; `--reply-to` flag added for threaded replies on issues and PRs
- Login local config takes precedence correctly when posting comments

## [2.2.3] - 2026-02-27

### Fixed

- Regression introduced in 28ad5440: `ngit sync` crashed with "invalid refspec refs/remotes/origin/v1.4.4^{}:refs/tags/v1.4.4^{}" on repos with annotated tags; `RepoState::try_from` now retains `^{}` peeled-tag entries in state, but the sync refspec builder did not skip them; fixed by guarding all three iteration sites in sync.rs and `identify_remote_sync_issues` in list.rs; also corrected the always-false logic bug in `invalid_nostr_state_ref`

## [2.2.2] - 2026-02-27 [YANKED]

### Added

- `ngit sync --force` now republishes the state event with a fresh timestamp even when no refs have changed, allowing users to repair repos with a corrupt or incomplete state event (e.g. missing `^{}` peeled refs for annotated tags) without needing to push a new ref
- git server push option passthrough, enabling `-o secret-scanning.skip` for grasp servers
- `ngit sync` now publishes the current state event to grasp server relays that are missing it or have a stale version before attempting git pushes, preventing rejections; per-relay state visibility is captured during the nostr fetch and surfaced via `FetchReport::state_per_relay`
- Fetch filters now request kind-5 deletion events for cached state and repo announcement events by `#e` tag (NIP-09), in addition to the existing `#a`-tagged filter; ensures deletions of these events are received even from clients that do not embed a repo coordinate in their deletion event
- `KIND_PULL_REQUEST` (kind 1618) event IDs are now included in `proposal_ids` when building fetch filters, so kind-5 deletion events that only `#e`-tag a PR Kind event (without an `#a` repo coordinate tag) are fetched and applied; previously deleted PR Kind events remained in the local cache and continued to appear as remote refs
- `FetchReport` now tracks and displays a count of kind-5 deletion events received (e.g. `"1 deletion"` in the fetch summary)
- `ngit account login` nostrconnect flow now shows current signer relays and allows changing them
- `ngit account login --bunker-url` - specify bunker URL for non-interactive nostrconnect login

### Fixed

- Annotated tags missing from `git-remote-nostr` list output; peeled `^{}` refs were stripped when parsing the nostr state event, so git could not resolve the tag to a commit and `git fetch --prune` deleted it; existing repos with affected state events are self-healed on the next push
- Fallback signer relays updated: replaced `nsec.app` with `bucket.coracle.social` and `nos.lol` for nostrconnect resilience
- `merge-base` tag in PR events generated by `git push` of a `pr/` branch was set to the parent of the PR tip instead of the actual base commit; multi-commit PRs showed only 1 commit when applied via `ngit apply`
- `git-remote-nostr` list now advertises the newest state event whose OIDs are all confirmed present on a git server or locally, rather than unconditionally using the latest nostr state event; this prevents catastrophic fetch/clone failures when a state event was published before the corresponding git push completed
- Tag tracking refs written with wrong path (`refs/remotes/origin/refs/tags/v1.0.0` instead of `refs/remotes/origin/v1.0.0`) after a push via `git-remote-nostr`, causing `ngit sync` to fail with "src refspec does not match any existing object" when syncing tags
- Annotated tag tracking refs stored with the peeled commit OID instead of the tag object OID after a push via `git-remote-nostr`; this caused `ngit sync` to push the wrong object to grasp servers, which rejected it because the nostr state event referenced the tag object OID
- `ngit sync --verbose` detailed per-relay view not shown; `--verbose` flag was ignored due to a logic error in `send_events`
- `ngit sync` using wrong refspec source (`refs/remotes/origin/refs/heads/master` instead of `refs/remotes/origin/master`), causing sync to fail with "src refspec does not match any existing object"
- State event publish failures silently swallowed during push; summary now shows `"Published to X/N relays (failed: relay1 relay2)"` instead of unconditional success message
- Grasp servers whose internal relay did not receive the state event are now skipped during push, with a clear warning; push fails with an error message when no servers remain
- New state event is now removed from the local cache and the previous state restored when a push fails entirely, so retries start from a clean baseline

## [2.2.1] - 2026-02-25

### Fixed

- IPv6 connection failures with Happy Eyeballs (RFC 8305)

## [2.2.0] - 2026-02-20

### Changed

- **AI-friendly commands** all non-interactive by default
  - Add `--defaults/-d` flag for sensible defaults
  - Add `--force/-f` flag to bypass safety guards
  - Add `--interactive/-i` flag to enable prompts
- **Simplify CLI output**
  - Add `--verbose/-v` flag for detailed output
  - show fetch/publish report if taking longer than 5s
- **Default relay updates**: replace `nos.lol` with `relay.ditto.pub` (nos.lol requires NIP-42 auth even for reads); add `relay.ditto.pub` as second default signer relay for nostrconnect resilience
- **Grasp server readiness**: poll grasp servers for readiness instead of a fixed 5-second wait

### Added

- **`ngit repo` subcommand group**: new command group for repository management operations
- **Auto-accept co-maintainership on push**: when pushing to a repo where you are listed as a maintainer but have not yet published an announcement, ngit now automatically publishes your announcement (using your grasp servers or the trusted maintainer's as fallback) and provisions your grasp server instead of failing
- `ngit account login --signer-relay` - specify custom relays for nostrconnect (auto-prefixes with `wss://` if no scheme)
- `ngit checkout <id>` - checkout a proposal branch by event-id or nevent
- `ngit apply <id>` - apply proposal patches to current branch; supports both patch and PR-format proposals
- `ngit account create` - create a new nostr account
- `ngit list --json` - output proposals as JSON
- `ngit list --status` - filter by status (open,draft,closed,applied)
- `ngit list --offline` / `ngit checkout --offline` / `ngit apply --offline` - skip relay fetching and use local cache
- `ngit init --hashtag` - specify repository hashtag
- Push options for PR title/description: `git push --push-option=title="..." --push-option=description="..."`
  - Multiline support: use `\n` for newlines in values (e.g. `--push-option=description='line1\n\nline2'`). Use single quotes to prevent shell interpretation. Use `\\n` for a literal backslash-n.
- `ngit list` output improvements: show active filter, 'To view' hint, and yellow hint lines

### Removed

- `--blossoms` flag from `ngit init` (removed from GRASP spec)
- `relay.nostr.band` from default relays (relay is now offline)

### Fixed

- Compatibility with clients that omit optional patch tags
- Branch tracking setup when checking out proposals (c85ca81)
- Handle existing local branch that is behind when checking out PR (1be46b4)
- Preserve progress bars on relay errors during clone (b8716ed)
- Show help menu when `ngit` is run without arguments (972e220)
- Various output formatting and wording improvements

## [2.1.0] - 2025-11-18

### Added

- **Adaptive relay timeouts**: Relay timeout is now 45 seconds initially, then 7 seconds based on successful connections for faster operations
- **Async git list refs operation**: Made git ref list async and include sync report inline for better visibility
- **Improved fetch reporting**: Fetch report now shows even when successful in git remote helper for better transparency

### Fixed

- **CLI output improvements**:
  - Fixed line deletion during fetch operations
  - Fixed dim coloring in CLI output
  - Fixed out of sync grasp server CLI output
- **Tag handling**: Don't attempt to fetch annotated tags that are already available locally
- **Fetch reporting**: Fixed cached profile events being incorrectly shown as new

### Changed

- Updated to rust-nostr v0.44

## [2.0.1] - Fix Account Creation on NixOS

### Fixed

- **NIP-46 bunker url privacy** tag bunker pubkey rather than user pubkey to communicate with bunker
- **Create account** show nsec for manually setting nostr.nsec git config when not able to set global git config

## [2.0.0] - Pull Request support

### Breaking Changes

- **SSH Key Authentication in nostr:// URLs**: The user field in nostr git URLs (e.g., `nym1@ssh/npub123/identifier`) is now treated as an SSH key file location rather than an SSH user. SSH key can be specified as a file within `~/.ssh` (e.g., `~/.ssh/nym1`) or as a full/relative path. Most git servers expect the SSH user to be 'git', so specifying a different SSH key is the idiomatic way to use different credentials.

### Added

- **Pull Requests Support**: Introduced complete PR functionality for large contributions that would be too big for relays as patches:
  - Generate PR events for oversized patches automatically
  - Support PR updates and PR as patch revision
  - List open/draft proposals on repo relays/servers as `pr/*` branches and all proposals as `refs/pr/*` and `refs/pr/pr-by-id/head`
  - Push PRs to custom clone URLs with auto-fork creation fallback
  - Add `--force-pr` and `--force-patch` flags for manual control
  - Full NIP-34 compliance with `merge-base` tags

- **NIP-22 Status Events Support**: Read and process NIP-22 style status events for proposals and PRs

- **ngit sync command**: New command to synchronize git servers with nostr state
  - Optional `--force` flag for forced synchronization eg deleting refs on non-GRASP servers
  - `--ref-name` parameter to limit sync to a single reference

- **ngit init improvements** (simple model for non-grasp servers):
  - Use user's grasp list for defaults instead of hardcoded options
  - List and allow selection/deselection of non-grasp servers
  - Check and fetch origin refs when missing locally
  - Publish state event and sync when existing origin matches tip

- Allow specifying non-default SSH key in `nostr://` address

### Fixed

- **Git server timeouts**: More robust timeout enforcement in both ngit binary and remote helper
- **Annotated and lightweight tags**: Proper handling and pushing of all tag types
- **nostr:// URLs with NIP-05**:
  - Fixed URLs with NIP-05 addresses without local part
  - Allow NIP-05 domain without `_@` prefix
- **Sync and fetch improvements**:
  - Don't fetch tags already available locally
  - Fetch refs missing locally before sync, fail gracefully
  - Include all valid nostr state (was incorrectly filtering)
- **Repository state**: Only use state and announcements from authorized maintainers
- **Status events**: Only use status events from author and maintainers
- **Grasp server detection**: Fix to ensure no SSH fallback when not needed
- **NIP compliance updates**:
  - Fix `t` tag: `revision-root` → `root-revision` (NIP-34)
  - Fix mention marker → `q` tag (NIP-10 update)
- **Error handling**: Capture more errors when updating refs
- Suppress warnings for poorly formatted proposals (only show to maintainers/author)

### Changed

- Updated to latest rust-nostr v0.43
- Updated gitworkshop.dev URL format (now uses nevent)
- Removed blossom from grasp server detection (removed from grasp spec)
- Print event description before publishing for clearer terminal UI

## [1.7.4] - 2025-07-16

### Fixed

- Apply nip46 breaking changes as remote signers remove nip04 support
- Apply relay connection timeout once, instead of per request batch
- Add git server timeouts
- Bump all dependencies

## [1.7.3] - 2025-06-20

### Changed

- Rename ngit-relay to grasp

### Fixed

- Always include HEAD in state event

## [1.7.2] - 2025-06-18

### Fixed

- Fix clone when HEAD isn't in nostr state event

## [1.7.1] - 2025-06-17

### Fixed

- Add support for `git://` clone urls

## [1.7.0] - 2025-06-03

### Added

- Quality-of-life features for ngit-relay users
  - Detect ngit-relays and only attempt using unauthenticated http protocols
  - Better sync and less errors as nostr is the only way to push
- Overhaul `ngit init`
  - Add simple / advanced mode
  - Add support for ngit-relays
  - Specify blossom servers
  - Sensible defaults
- Add resiliency - push to all maintainer's relays and git servers
- Require additional maintainers to publish announcements before pushing
- Allow users to specify fallback relays see `ngit --customize`
- Add show npub command

### Fixed

- Use newest state event found, rather than oldest
- More resilient builds for platforms and distros

## [1.6.3] - 2025-05-12

### Fixed

- Fallback to http protocol if ssh is unavailable

## [1.6.2] - 2025-05-06

### Added

- Add event description for remote signing process

### Fixed

- Fix custom ports use for git servers

### Changed

- Bump all dependencies to latest major versions

## [1.6.1] - 2025-04-02

### Changed

- Build binaries for more OSes

## [1.6.0] - 2024-12-20

### Added

- Overhaul and simplify login experience
- Add `account` api with `login`, `logout` and `export-keys` commands
- Add sign up feature targeted at users new to nostr
- Support nip05 addresses in nostr git urls (e.g., `nostr://dan@gitworkshop.dev/ngit`)
- Rework `ngit init` to make on-boarding more intuitive with simpler questions and more guidance
- Expand merge types that automatically update PR status when pushed

### Changed

- Don't create `maintainers.yaml` for new repos but continue to support it for existing projects
- Remove ngit `pull`, `push` and `fetch` api to nudge users to use native git commands with git plugin
- Bump dependencies (e.g., rust-nostr to v0.37)

### Fixed

- Fix `ngit account login` from outside of a git repository
- Add QR code border
- Make `ngit list` prompts more intuitive

## [1.5.3] - 2024-11-12

### Fixed

- Fix remote signing as nip46 update has breaking changes
- Auth to relays on requests
- Fix `pr/` branch name prefix issue
- Fix `ngit init` error when remote added before initiation
- Don't blast initiation events as munity blaster is no more
- When git-remote-nostr called directly show help instead of error

### Changed

- Bump rust-nostr to v0.36
- Replace sqlite with lmdb due to rust-nostr deprecation

## [1.5.2] - 2024-09-24

### Added

- Login via nip46 QR code
- Enable login directly in git plugin
- Add resilience to git plugin so that a poorly formatted PR will gracefully fail

## [1.5.1] - 2024-09-20

### Changed

- Git plugin reports on event broadcasting

## [1.5.0] - 2024-09-18

### Added

- New nostr url format that works better for MacOS users: `nostr://<*protocol>/<npub123>/<*relay-hint>/<identifier>` (\*optional)
- Status updates during clone, push and fetch
- Intelligent protocol selection and fallback
  - Unless unusual protocol specified in clone url it will try in this order:
    - fetch: https unauth, ssh, https
    - push: ssh, https auth
  - Save successful protocol in git config so it is tried first next time
  - Enable override from nostr url (will only use this protocol)
- Enable building binaries via nix

### Changed

- Refactor into lib and bin structure
- Bump dependencies

## [1.4.6] - 2024-09-13

### Fixed

- Fix `ngit push` and `ngit pull` when on a pr branch not in the format `pr/<branch-name>(<8-chars-from-id>)`

## [1.4.5] - 2024-08-30

### Added

- When clone url is ssh use auth for `list` and `fetch` as they are required
- When clone url is ssh, fallback to https so read events don't always require auth

### Fixed

- Stop asking for git server credentials when pushing `pr/` branch
- Fix `no repo events at specified coordinates` error via rust-nostr v0.34.1 upgrade

## [1.4.4] - 2024-08-27

### Added

- Include git plugin in release zip

## [1.4.3] - 2024-08-27

### Fixed

- Fix clone using nostr url

## [1.4.2] - 2024-08-20

### Fixed

- Only maintainers can push normal branches / tags

## [1.4.1] - 2024-08-20

### Fixed

- Fix pushing tags in git-remote-nostr

## [1.4.0] - 2024-08-20

### Added

- Add git-remote-nostr binary

## [1.3.1] - 2024-07-25

### Fixed

- Fix(init): update maintainers.yaml if identifier or relays have changed

## [1.3.0] - 2024-07-24

### Added

- NIP-46 remote signing (from Amber, etc)
- `list` breaks down proposals by status
- Local cache in `.git` to enable viewing proposals offline and reuse by other git clients
- Introduced `fetch` to download recent proposals
- Improved repo selection and handling of multiple maintainers
- Unique branch names for proposals to prevent name conflicts
- Login to different npubs for different repositories
- Store login details in git config so they can be reused by other git clients ran locally
- Add NIP-31 alt tags to events
- Add euc marker per NIP-34 tweak

### Fixed

- Ensure repo events of all maintainers are tagged in proposals
- Stop filtering out very large patches

## [1.3-beta1] - 2024-07-05

### Added

- Beta release for testing

## [1.2.1] - 2024-05-14

### Fixed

- Fix ngit init support for multiple maintainers

## [1.2.0] - 2024-05-14

### Added

- `ngit send --in-reply-to` tag any nostr notes and npubs in proposals
- `ngit send` link to proposal on gitworkshop

### Changed

- Remove unreliable relay.f7z.io from default relay set

## [1.1.2] - 2024-04-16

### Added

- Improve relay timeout behaviour
- Improve reliability via dependency upgrade
- Build via nix in ci

### Fixed

- Various reliability improvements

## [1.1.1] - 2024-03-08

### Fixed

- Fix stack overflow bug when origin remote doesn't exist

## [1.1.0] - 2024-03-08

### Added

- ngit send - improve proposal commit

## [1.0.0] - 2024-02-29

### Changed

- Major version to indicate breaking changes, not stability

## [0.1.2] - 2024-01-31

### Added

- Early release improvements

## [0.1.1] - 2024-01-26

### Added

- Early release improvements

## [0.1.0] - 2024-01-23

### Added

- Initial minor release

## [0.0.2] - 2023-05-23

### Added

- Early development release

## [0.0.1] - 2023-05-21

### Added

- Initial release
