# Downstream maintenance

`sakiori-oss/fff` is a downstream fork of
[fff](https://github.com/dmtrKovalenko/fff) that follows upstream's releases. This
file holds the maintenance rules the repository does not show. The Node
package is documented in `packages/fff-node/README.md`.

## Merging into `main`

`main` changes only through merge requests and is never force-pushed or
rewritten. Merges fast-forward; _Squash commits_ is ticked by default.

- A downstream change is one merge request from a branch off `main` with one
  logical change. It lands as one squashed commit: the title is its subject, a
  Conventional Commit such as `fix(watch): …`, the description its body, saying
  what changed and why. Do not squash or rewrite the branch by hand; a merged
  branch is not reused.
- A change to what a release ships carries a changeset
  ([Releases](#releases)); the `cutwater-check` job asks for it.
- Verify the change against the current `main` before queuing it, and update
  [Downstream changes](#downstream-changes) when it adds or removes one.
- Only a Maintainer queues it, leaving _Squash commits_ ticked:
  `glab mr update <id> --ready --assignee sakiori-merge`. The bot rebases each
  queued merge request onto `main`, waits for its pipeline and merges it, one
  at a time.
- Never merge a merge request or set auto-merge on one yourself, and never
  rebase a queued one; the next two bullets are the only exceptions. One the
  bot cannot merge is assigned back with a comment that says why; after a
  conflict, rebase it onto `main`, the only rewrite allowed, and queue it
  again.
- A merge request from a fork outside the group stays out of the queue: a
  Maintainer unassigns the queued ones, pushes its commits rebased onto `main`
  to a branch here, merges that branch's merge request once its pipeline
  passes, then queues the held ones again.
- The upstream update (`git-intake/update`) stays out of the queue and lands
  **without squashing or rebasing**: its merge commit carries upstream's
  history and git intake's sync record, so leave _Squash commits_ unticked.
  Land it with `git intake land` (`GITLAB_TOKEN`: a Maintainer's token, `api`
  scope): it waits for the pipeline and, when `main` moved, pauses the queue
  while it catches the update up. `git intake land --resume` only ends a pause
  that an interrupted run left.

The release merge request (_Release_, from `cutwater/release`) is queued like a
downstream change; `cutwater-mr` leaves it as it is while it is queued.

The native suite and `make test-node` run on macOS only after the merge, in
`main`'s pipeline; a failure there is fixed forward on `main`.

## Upstream updates

[git intake](https://gitlab.com/sakiori-oss/git-intake) 0.7.2 or later takes
upstream in, as `.git-intake.toml` configures: its newest release `v<x.y.z>`, not
the tip of its `main`. The daily `git-intake-sync` job opens the update's merge
request or catches it up with `main`. A conflict fails the job; resolve it in a
clone, against the intended behavior of both sides:

```bash
git intake sync       # meets the conflict in an update worktree
git intake continue   # after resolving and staging it
git intake verify     # optional: the install and checks of .git-intake.toml
git intake finish     # pushes the update to its merge request
```

The update commits its own changeset, `.changeset/fff-<version>.md`, with
upstream's changes and the bump of its version: an upstream release outside the
caret range of the one before, as 0.12.0 is after 0.11.0, is `major`. It writes
none when the upstream commit it takes, or the one the update before it took, is
no release `v<x.y.z>` of upstream's, as the `Intake-Tag` of the last sync merge
tells. Then `cutwater-check` fails: write the file by hand on
`git-intake/update`, by the same rule from the release `fff-mcp --version` names.

An upstream commit that cannot wait for a release is taken by name, with
`git intake start fff=<commit>` in place of `sync`; the commits before it on
upstream's `main` come with it.

An update whose pipeline fails, on a test of upstream's too, does not land until
someone pushes a fix to `git-intake/update`, or a change that leaves the test
out and says why.

The pipeline runs on the shared CI flow of
[sakiori-oss/ci](https://gitlab.com/sakiori-oss/ci), at the version every
`include` line of the flow in `.gitlab-ci.yml` names; its README says what each component
does and what it relies on. That version pins the job images and every tool
the jobs run but bun ([TypeScript checks](#typescript-checks)) and cutwater, whose
own `include` line pins it, Rust, Zig and Node.js among them, through the flow's list of tool versions (`mise.toml` of
`sakiori-oss/ci` at that version). The group's Renovate
bot opens the merge request that raises it, in all lines together, by the rules
of the project that runs it, and moves nothing else. The merge request brings
the copy of the flow's tasks, the tool versions of `mise.toml` and the Rust of
`rust-toolchain.toml` to the new version; what it could not write, a note on it
names. `docs/upgrading.md` there says what else a given
version asks.

The workspace follows the flow's Rust standard, which the `rust-standard` job
checks: `.mise/tasks/sakiori-ci-rust.toml` is the flow's copy of its tasks, and
`.config/nextest.toml` holds its nextest settings. The `msrv` job builds the
workspace with the `rust-version` of `fff-service`, the only crate that names
one, so upstream's manifests stay as they are; when an update needs a newer
Rust, raise it there.

The standard changes upstream's files in these places; keep them when an update
touches the files:

- The root `Cargo.toml` turns debug information off in `[profile.dev]`, which
  the standard requires, so a debugger and a backtrace show no source lines;
  `CARGO_PROFILE_DEV_DEBUG=true` before a command brings them back for that
  run. The table `[workspace.metadata.sakiori-ci]` after it belongs to
  [Dependency checks](#dependency-checks).
- `crates/fff-core/build.rs` turns rescan accounting on in builds with debug
  assertions, where upstream asks for debug information, which the standard
  turns off. A build of the `prof` profile has debug assertions off, so it
  carries the accounting only with `--features rescan-stats`.
- In `crates/fff-core/src/rescan_stats.rs`, the fork's
  `include_the_watcher_s` is compiled only with the accounting
  (`#[cfg(rescan_stats)]`), like its one caller, so a build without the
  accounting finds no dead code.
- `crates/fff-mcp/Cargo.toml` no longer depends on `rayon`, which `shear`
  requires: upstream uses it in `file_search.rs` and `server.rs`, which the
  fork removed. When an update brings a new use of it, the dependency returns
  with it.
- `publish = false` ends the `[package]` table of `fff-search` and of the crates
  that depend on it, `fff-c`, `fff-mcp`, `fff-nvim` and `fff-python`: they build
  only with the fork's copy of `notify` (below), which a published crate cannot
  name, and `package` skips a crate marked so. The fork publishes npm packages
  and no crate; the crates of these names on crates.io are upstream's. A new
  crate that depends on `fff-search` needs the line too. They go with the copy.

The flow's `fmt`, `clippy`, `test`, `msrv`, `deny`, `advisories`, `shear` and
`package` run on the whole workspace with its default features. The fork's own
Rust checks beside them, `clippy-zlob` (upstream's Clippy, with zlob) and
`fff-service` (Clippy for Windows), are tasks of `mise.toml`. Each job runs
its mise task; `mise run rust:check` runs the flow's on a machine. They need
rustup and the tools of `mise.toml` (`mise install`); `rust:msrv` downloads the
Rust release that `rust-version` names, and `fff-service` the Windows target.
The flow's `test` and the fork's `native-tests` and `macos-tests` test with the
OS file watchers, the last two with zlob.

`git intake verify` runs `mise run rust:check`, then the fork's two, then
[`packages-check`](#typescript-checks), then the tests with polling watchers
(`make test-rust` and `make test-mcp`). `rust:check` runs the suite with the OS
file watchers of the machine; the pipeline does so on Linux in merge requests and
on macOS for `main`. `verify` alone runs a failed test again, and
only the tests that the profile `verify` of `.config/nextest.toml` names, with
the reason: they fail when FSEvents loses their one change, or tells next to
nothing for minutes.

On a loaded Mac, FSEvents holds every client's deliveries back at once, 15 s and
more, tells a stream of old changes, those made before it started too, and loses
some changes, for one stream or for all, without saying so. The tests tell such
a loss from one of the index's own through
`crates/fff-core/tests/support/fsevents.rs`: a stream beside the index says what
FSEvents told, a change it was not told of is made again, and one it was told of
has to reach the index. Upstream's `dir_index_consistency_test.rs`,
`fs_delete_handler_test.rs`, `git_status_pause_test.rs`,
`new_directory_watcher_test.rs` and `watch_subscription_test.rs` in
`crates/fff-core/tests/` differ in taking their limits from it, and the last in
its tests of native renames and refs. Keep that when an update touches them, and
use it in a new test of native watchers.

`rust-toolchain.toml` pins the flow's Rust where upstream asks for `stable`;
keep the pin when an update touches the file, and move it in the merge request
that raises the flow's version, whose jobs fail at their first `cargo` until it
names the new release. `mise.toml` pins the Zig of upstream's workflows and
`flake.nix`, which the `zig-pin` job checks, and the flow's
`sakiori-ci-tool-versions` job checks that it is the flow's Zig. When upstream
moves Zig, its update fails one of the two until a version of the flow carries
upstream's release: raise the flow's version and change `mise.toml` in the
update.

The fork's own crate, `fff-service`, keeps its lints in its own
manifest rather than the workspace's, which upstream's crates inherit.

`notify` and `notify-debouncer-full` in the root `Cargo.toml` are ahead of
upstream's until an update brings upstream's own move to notify 9; take
upstream's lines then, at 9.0.1 or later. An older notify tells a path's changes
from before it was watched as new.

`[patch.crates-io]` there takes `notify` and `notify-types` from the fork's copy,
`sakiori-oss/notify`: the tag `notify-9.0.1` with two changes. One is the fix of
notify-rs/notify#1143, without which the process crashes when FSEvents refuses a
stream. The other is `Config::with_fsevent_watch_root`, which creates a stream
that takes no file descriptors (see the two streams of an index below). All that
is published is built from this workspace, so with it. Cargo applies a patch only
in the workspace that names it: without the same patch of its own, a workspace
that takes `fff-search` as a dependency does not build. Remove the patch, the
source in `deny.toml` and the `publish = false` lines once a release of notify
holds both.

On a conflict in `Cargo.lock`, take upstream's file, then run
`cargo update -p <crate>` for each crate the `deny` or `advisories` job names
and commit the result with the update.

### Dependency checks

`deny.toml` checks every dependency in two of the flow's jobs. `deny`, for
licences, bans and sources, blocks: only a change of the dependencies or of
`deny.toml` fails it. `advisories`, for RustSec advisories and yanked
releases, runs in merge requests, pipelines started by hand and the daily schedule and may
fail without blocking, because `Cargo.lock` is upstream's and a new advisory can
turn any pipeline orange, the merge queue's and the upstream update's included,
without a change of its own. `advisories-may-fail` in
`[workspace.metadata.sakiori-ci]` at the end of the root `Cargo.toml` says so,
and the flow's task `rust:advisories` reads it, so a machine treats an advisory
as the pipeline does: `mise run rust:check` and `git intake verify` print what
was found, say that the failure is allowed, and go on to the next checks. A
yanked version that a `Cargo.toml` requires exactly counts as an advisory; an
index or advisory database that cannot be read still fails the check.

When `advisories` turns orange, a Maintainer reads the advisory and lands a
merge request that either updates the crate (`cargo update -p <crate>`) or,
when no fixed release can be used, adds the advisory to `ignore` with a reason
a reader can check.

### TypeScript checks

Two jobs run the checks upstream has for `packages/`:

- `packages-check` runs `.gitlab/scripts/packages-check.sh`, the checks of
  upstream's `oxc.yml`. oxfmt and oxlint look only at the files that differ from
  the upstream commit the fork stands on, the `Intake-Target` of the newest sync
  merge: a file that is upstream's as it came is not the fork's to correct, and
  one the fork changed has to pass whole. `tsc` checks every package. The script
  needs the full history and `npm ci --ignore-scripts` in `packages/`, and sees
  a new file once git tracks it.
- `node-tests` runs upstream's `make test-bun` and `make test-bun-compile` after
  the Node package's own tests, with the `libfff_c` the job has built.
  `.gitlab/scripts/bun` pins the bun the job installs, which neither the flow's
  list nor Renovate covers: a Maintainer raises it when an update's tests need a
  newer one, with `npm install --package-lock-only --save-exact --force
  @oven/bun-linux-x64@<version>` in that directory.

`pi-fff` imports `@ff-labs/fff-node`, upstream's package. Its `tsconfig.json`
takes that package's types from `packages/fff-node`, where the fork's
`@sakiori/fff-node` with another API stands, so the script checks `pi-fff` in a
copy beside upstream's `fff-node` of the same upstream commit.

`binary.ts`, `ffi.ts`, `finder.ts` and `platform.ts` in `packages/fff-node/src/`,
which upstream has too, are formatted by oxfmt: run `npx oxfmt fff-node` in
`packages/` after a conflict.

### Upstream changes to the index

The fork replaced how the index keeps itself current. Upstream code under
`crates/fff-core/src/` in `watcher/`, `walk/`, `scan.rs`, `shared.rs`,
`file_picker.rs` or `rescan_*.rs` no longer fits by text, and a clean merge
there proves nothing. For each upstream commit that touches them:

- Name the behavior it changes and carry it into the fork's model. Never add a
  second path beside the fork's, or bring back what the fork removed: a full
  rescan for lost events, a changed ignore file or a large batch, the rescan
  throttle that drops requests, and a `rescan` event sent when a rescan
  starts.
- Keep the invariants:
  - One loop per index (`index_loop.rs`), reached only through its
    `IndexWriter`, owns its scans, changed paths and rescans. Only the loop
    applies changes of the tree to the index, starts a scan, and replaces or
    removes the index; a message for another index or scan is dropped.
  - Every change, also one made during a scan, becomes an entry of one
    changed-path set (`intake.rs`, `changed_paths.rs`) and is checked again
    where it happened (`reconcile.rs`). A full rescan follows only a program's
    request, a change the index could not take in, or a recovery from a panic
    or a lost watcher; requests join the one pending rescan.
  - A full rescan sends subscribers one `rescan` event, once the rebuilt index
    is in place; a first scan sends none.
  - Only the watcher's own thread starts, changes and stops its streams. A
    scan that installs a watcher walks once the watcher is installed, and a
    stopped watcher stays stopped for its index.
  - An index has two FSEvents streams (`Tapped`, `rescan_tap.rs`), however many
    repositories it holds: one for its tree, whose paths never change, and one
    for all git dirs outside the tree. Every change of paths starts a stream
    again, and it may lose what changes meanwhile. So a repository outside the
    tree is one path there, its common dir with all it holds, and after a start
    the watcher tells of each repository that no longer looks as it did when its
    listeners last heard of it (`GitDirs::look_again`), and of no other. Its state
    and its refs are told apart, so each is recorded only when it is told.
  - The stream of the tree has FSEvents watch the directories above it too
    (`kFSEventStreamCreateFlagWatchRoot`), as the index has to hear when one of
    them is renamed. That takes a file descriptor for each part of the path, and
    FSEvents refuses a stream there are too few for: with several paths it can
    then close descriptor 0 of the process. The stream outside the tree goes
    without the flag, so it takes no descriptors and only its limit of 4096 paths,
    one for each repository, is left. Never give it the flag, or the tree's stream
    a second path.
  - Without the flag nothing tells that a directory above a repository outside the
    tree was renamed. The links in the repository's worktrees then lead nowhere,
    so the index tells nothing more of the repository, and a full rescan does not
    mend it. Once the directory has its old name again, or `git worktree repair`
    has corrected the links, the repository is followed on without a rescan.
  - A stream the system refuses is an error, logged as it came. Both are asked for
    again after a pause that grows from a second to an hour
    (`pause_after_refusals`), as a refusal can cost the process a descriptor. An
    index whose tree is not watched reads `Failed` and answers from its last scan.
    Its first scan walks the tree all the same; after that it does not walk before
    it is watched, unless a program asks for a rescan, as a walk without
    descriptors misses directories. Then its rebuild tells what changed. Where the
    stream outside the tree is refused, the index stays `Ready`, and what changed
    there is told by how each repository looks. notify tells of one failure only:
    where a path fails with the stream, a held path is watched again, which starts
    the stream or says why not.
  - The git status is compared with the commit of the ref HEAD names, so
    `git_dirs.rs` follows that ref of each repository, by a watch of the
    directory it lies in where no recursive watch covers it. The watch moves
    with HEAD, and what is watched for a repository is taken back with it.
    `logs/HEAD` stands for no change: git writes it before the ref moves, and
    not at all for some changes.
  - Whatever makes a repository known, a walk or a change of its git state, has
    it watched and then announced (`WatchRepositories`): the next to meet it
    takes it for watched, and its watch of before may be taken back by then.
  - A rename's two names may come in batches of their own, or behind an older
    event of the file, and nothing waits for them. Where the platform does not
    pair them, on macOS, `other_names.rs` finds the other name by the file's
    inode and device: a file about to leave the index is looked up in the file
    system, a new one in the index. It does so on APFS and HFS+ alone, as FAT
    gives a new file the inode of a deleted one. The entry of a file in
    upstream's `types.rs` holds 40 bits of the inode for this and stays at 64
    bytes.
  - Events lost for the whole tree may have been those of its git state, so the
    git status is read again and every repository announced with the walk.
  - Watch callbacks and repository and ref listeners run on one thread of
    their own, never on the loop, a walk or the watcher's thread.
  - The ref watches' state is a leaf lock: nothing else, the picker's lock
    included, is locked while it is held. An index, a watcher or a listener is
    dropped only outside every lock.
- When upstream fixes what the fork fixed another way, keep the fork's fix and
  take upstream's tests where they apply.
- When a behavior cannot be carried without a design change, stop and report
  it; do not land the update.
- Before landing: `git intake verify`; `make test-rust` and `make test-mcp`
  on macOS without `FFF_TEST_POLL_WATCHER_MS`, so FSEvents runs (the merge
  request's `native-tests` job covers Linux); and an independent review of the
  update's diff in these paths.

## Releases

[cutwater](https://gitlab.com/sakiori-oss/cutwater) releases the fork, as
`.cutwater/config.toml` configures: the archives of `fff-mcp` and the npm
packages `@sakiori/fff-node` and `@sakiori/fff-bin-*` together, at one version
and under one tag, `v<x.y.z>`. The version is a semantic version of the fork's
own. `.cutwater/versions.toml` holds the last released one, and only cutwater
changes it, with the `version` of the packages' `package.json`. The crates keep
upstream's versions, and `fff-mcp --version` shows both, upstream's as build
metadata: `1.3.0+fff-0.11.0`.

**Asking for a release.** A change that users of the archives or packages would
notice carries a changeset, a file in `.changeset/` with the bump and the text of
the release notes:

```bash
cutwater add --unit fff-mcp:minor --message "The service …"
```

- `major` breaks a user, `minor` adds something, `patch` corrects something.
  Any package of the group will do: all are released at the highest bump.
- `cutwater-check` asks for one when a file changes that a release is built from;
  `.cutwater/config.toml` names them. When users would notice nothing,
  `cutwater add --empty` says so.
- The checks of `git intake verify` do not include it: `cutwater check --base
  origin/main` runs it on a machine.

**Making a release.** While changesets are pending, `cutwater-mr` keeps the merge
request _Release_ open, with the next version and the notes. A Maintainer reads
them, sees its pipeline pass and queues it; nothing else releases, neither the
schedule nor a tag. Its pipeline builds every platform and lays the files into the
packages (`stage-npm`), so it shows a broken build, on macOS too, before anything
is published; whether a package or an archive is complete, `cutwater-publish`
checks before its first publication. When it lands, `main`'s pipeline runs the native tests on macOS, builds
again, and `cutwater-publish` signs `SHA256SUMS`, publishes the npm packages,
the platform packages before `@sakiori/fff-node`, uploads the archives, and only
then creates the tag and the GitLab Release.

**Finishing a release that stopped.** Retry the failed job in the pipeline of the
release commit; no other pipeline publishes it. `cutwater-publish` skips what is
published and goes on with the rest. Do not run the builds again while their
artifacts exist (30 days): a file that is uploaded already and was built anew to
other bytes stops the job. What cannot be finished, because the commit itself is
at fault, is left: fix it on `main` with a changeset, and the next release takes
its place.

**Taking a release back.** Neither npm nor the project replaces a published
version. Revert the change on `main` with a changeset and release again.

**Files.** The release links `fff-mcp-v<x.y.z>-<target>.tar.gz` for four targets,
`SHA256SUMS`, and its Sigstore bundle `SHA256SUMS.sigstore.json`, whose
certificate names `main`'s pipeline; `README.md`, _Verifying a download_, shows the
check. A tag never moves, and tags of releases before cutwater stay.

### Macs on Intel, until 2.0.0

The next major release, 2.0.0, is the first without a package and an archive for
Macs on Intel; every 1.x release has both. The merge request that brings the
`major` changeset of 2.0.0 removes, and says so in a changeset:

- in `.cutwater/config.toml`, the unit `@sakiori/fff-bin-darwin-x64`, its line in
  the group, and the asset `x86_64-apple-darwin` of `fff-mcp`;
- the directory `packages/fff-bin-darwin-x64`;
- the target `x86_64-apple-darwin` in `.gitlab-ci.yml` (`build-darwin`),
  `.gitlab/scripts/build-release.sh`, with its run through Rosetta, and
  `.gitlab/scripts/stage-npm.sh`, and the package in the test of `npm-trust.mjs`;
- Macs on x64 in `README.md`, `packages/fff-node/README.md` and
  `packages/fff-node/src/platform.ts`.

### npm versions

`@sakiori/fff-node` names the platform packages as optional dependencies at
exactly its own version. The committed manifest leaves them out, because a
release's packages are not on npm yet when its commit lands and `npm ci` would
fail on them; `stage-npm` adds them for the release. A version above npm's
`latest` goes to `latest`, a lower one to `superseded`.

The package's contract is its public API, reported by API Extractor into
`packages/fff-node/etc/fff-node.api.md`, plus the manifest's `exports`,
`engines`, `os` and `cpu`. After changing public types, run `make node-api` and
commit the report; `make node-api-check` fails while it is stale. API Extractor
and TypeScript are pinned exactly; update either in its own merge request and
review the report diff.

cutwater runs `.gitlab/scripts/contract-check.mjs` in `cutwater-check` and
`cutwater-goal`. It compares the contract with that of the last release, and the
bump the pending changesets lead to with the smallest one the difference allows:
`major` for a removed or changed declaration, `minor` for any other difference, a
changed manifest field included. A member moved to another declaration counts as
removed. When it fails, add a changeset with the bump it names, also in the
upstream update, beside the one the update wrote. Whether an `engines`, `os` or
`cpu` change breaks consumers is the author's call: mark it `major` when it does.
The check needs the full history and Node.js. The `node-contract` job runs
`make sync-js-api-check`, `make node-api-check` and `make test-ci-scripts` in every
merge request.

npm takes the packages through trusted publishing: it trusts this project's
`.gitlab-ci.yml` with the environment `npm`, and the packages carry provenance. A
pipeline started by hand on `main` asks npm for each package whether it does, in
the job `npm-trust`, and publishes nothing. Run one after a change of a package's
settings on npmjs.com.

### New npm packages

npm takes a trusted publisher only for an existing package, so a new package's
first version is published with a token:

1. On npmjs.com, create a granular token: _Bypass two-factor authentication_
   checked, _Read and write_ on the `@sakiori` scope (publish and stage),
   expiring within days.
2. Store it as `NPM_TOKEN`: protected, masked and hidden, environment `npm`.
3. List the package in `.cutwater/config.toml`, in the group too, and in
   `.gitlab/scripts/stage-npm.sh`, with a changeset, and release.
4. In each new package's settings, add a GitLab CI/CD trusted publisher:
   namespace `sakiori-oss`, project `fff`, CI file `.gitlab-ci.yml`,
   environment `npm`, _Allowed actions_ `npm publish`; under _Publishing
   access_, _Require two-factor authentication and disallow bypass 2fa tokens_.
5. Delete `NPM_TOKEN` and revoke the token.
6. Release again within two days, or the unused trusted publisher expires and
   has to be added again. `npm view <package>@<version> _npmUser` then names the
   publisher, not the token's account.

## Project settings

- _Fast-forward merge_; _Squash commits when merging_ _Encourage_ (git intake
  refuses _Require_); squash template `%{title}`, blank line, `%{description}`;
  _Pipelines must succeed_ on; _Skipped pipelines are considered successful_,
  automatic rebase and merge trains off.
- `main` protected: push No one, merge Maintainers. `cutwater/release` protected:
  push Maintainers with force push, merge No one. Nothing protects
  `git-intake/update`.
- Merge request pipelines may use protected variables and runners, which GitLab
  gives them only where both branches are protected: the release merge request
  alone.
- Tags `v*` protected, created by Maintainers, never moved or deleted.
- The resource groups `cutwater-mr` and `cutwater-publish` process the oldest
  pipeline first (`process_mode=oldest_first`, which only the API sets).
- Package registry visible to everyone; pipeline variables allowed to no one;
  the group refuses duplicate generic packages.
- Pipelines of forks do not run in this project
  (`ci_allow_fork_pipelines_to_run_in_parent_project` off, which only the API
  changes).
- No CI/CD variable named `LINUX_RUNNER`, `GIT_STRATEGY`, `RUST_IMAGE`,
  `GO_IMAGE` or `NODE_IMAGE` in the project or group: each would override the
  flow's choice of runner, Git strategy or job image.
- `GITLAB_TOKEN`: the group release bot's personal access token (`api`,
  `write_repository`), environment `git-intake`. `CUTWATER_GITLAB_TOKEN`: a
  personal access token (`api`) of a bot with the Maintainer role here, which
  creates the tags `v*`; once for the environment `cutwater-mr` and once for
  `npm`, where `cutwater-publish` runs. All protected, masked and hidden; replace
  them before they expire.
- One daily pipeline schedule on `main`, owned by the release bot.
- Who may push a branch here could publish to npm: its trusted publisher binds the
  project, `.gitlab-ci.yml` and the environment `npm`, not a protected ref. So only
  Maintainers and the group's bots are members, the Renovate bot as a Developer.
- Instance runners stay on for `cutwater-publish` and `npm-trust` alone, as trusted
  publishing accepts only GitLab.com's shared runners. `cutwater-publish` runs in
  every pipeline of `main`, about a minute each. When the group's compute minutes
  run out, it fails; retry it once there are minutes again.

## Runners

All Linux runners are unprivileged.

- `linux`: protected refs only (`main`, the schedule's pipelines included, and the
  release merge request), a fresh clone per job.
- `linux-intake`: the pipelines of upstream updates, whose merge requests come
  from `git-intake/` branches, ahead of every other unprotected pipeline;
  unprotected.
- `linux-queue`: the merge queue's pipelines, on slots of their own;
  unprotected.
- `linux-check`: every other pipeline; it holds no credentials other than the
  compile cache's.
- `sakiori-oss-macos`: the darwin builds and macOS tests, for pushes to `main` and
  the release merge request only; set up as
  [docs/macos-runner.md](https://gitlab.com/sakiori-oss/ci/-/blob/main/docs/macos-runner.md)
  of the shared CI flow describes. `macos-tests` needs its two-hour maximum job
  timeout.

Every job of a Linux runner finds the configuration of kache, the compile
cache, and a key for its object store (`KACHE_CONFIG`,
`AWS_SHARED_CREDENTIALS_FILE`). The group has one store for all its projects;
which pipelines write it, and what a job that reads it shares with merge
requests, is the CI flow's README's rule (_What the separation of merge
requests and releases relies on_). The release builds do not compile through
it.

A merge request from a fork outside the group finds no runner, and pipelines
of forks may not run in this project: a member with at least the Developer
role reads the change and pushes its commits to a branch here, whose merge
request runs the pipeline.

## Downstream changes

- A shared index service: the MCP clients of one user that search the same
  directory share one index (`fff-mcp --help` lists the options). Programs use
  it through the `fff-service` library, the C library's
  `fff_create_service_instance` and `@sakiori/fff-node`.
- Watch subscriptions report file changes and, on request, repository refs,
  the HEADs of linked worktrees included.
- `fff-mcp` makes no upstream update check.
- The index follows directories rewalked or replaced while it watches them,
  and reports rewalked directories exactly.
- The git status follows every move of the ref HEAD names, also by another
  worktree, without a reflog, or a while after the reflog is written.
- On macOS a rename inside the index is reported as one `renamed` event,
  whichever of its names FSEvents tells first and however far apart, where the
  file system gives no inode twice.
- One writer per index applies its changes in order. Watcher events, reported
  changes, lost events and changed ignore rules are checked again where they
  happened, by Git's stat data, instead of rescanning the index. A change
  below a directory the index never saw walks that directory whole.
- A full rescan waits for the running scan and, when the watcher asks for it,
  a fixed interval after the last full scan; it sends one `rescan` event once
  the rebuilt index is in place. A first scan sends none.
- A lost watcher is replaced by a rebuild, at once or one interval after the
  last such rebuild started; until the rebuild is in place it reads as
  starting and its subscriptions stay open. A stopped watcher stays stopped
  for its index.

The repository is MIT-licensed; keep upstream's `LICENSE` unchanged.
