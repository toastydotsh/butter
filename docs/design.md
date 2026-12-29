# Butter design

Status: draft. Numbers marked "draft" are starting points to tune once we can
measure.

Butter is a version control system for codebases where people and AI agents
work at the same time. Git and jj assume one person, one working copy, and
occasional commits. Agent work breaks each of those assumptions: several agents
write at once, each makes hundreds of small edits, and someone has to review
what they produced.

## Goals

1. Speed and robustness come first. Local commands should feel instant, and no
   crash, kill, or power loss may corrupt a repository or lose working-copy
   data.
2. Concurrent agents and people each get an isolated working copy that never
   goes stale.
3. Every commit records who or what produced it and how, and keeps that record
   until a person reviews it.
4. Review is part of the system. Only a person can mark work as reviewed, and
   butter can prove it.
5. Butter pushes to and fetches from hosts using an open spec over HTTPS.
   toasty.sh will be the reference host, and any other host can implement it.
6. `butter import git` and `butter export git` convert a repository's
   history from and to Git, so a project can move between them.

## Non-goals

- Using Git as the storage format, or syncing with Git hosts such as GitHub
  and GitLab.
- Restricting what agents may edit. The one enforced rule is that agents
  cannot mark work as reviewed.

## Data model

Butter stores content-addressed objects hashed with BLAKE3:

- **Blob.** File contents.
- **Tree.** A directory listing of names, modes, and object IDs.
- **Commit.** A tree, its parents, a message, and a stable change ID.
- **Timeline.** The ordered events that produced a change. Butter stores it
  apart from the commit, so syncing and cloning never need it.
- **Review attestation.** A signed statement that a person reviewed one
  version of a commit's changes.

A commit keeps its change ID when it is rewritten, as in jj. Squash, split,
and rebase create new commit objects with the same change ID where that makes
sense.

Conflicts are meant to be data: a commit that can contain unresolved
conflicts, so no command stops to make anyone resolve them, and agents
resolve them when it suits them. Butter can't record a conflict yet, so a
rewrite whose merge conflicts refuses and changes nothing, as Known gaps
says.

### Rewriting commits

`butter edit`, `squash`, `absorb`, `rebase`, and `abandon` rewrite commits
as jj's do, and `describe` takes a description from `-m`, standard input,
or an editor. Each one writes new versions of the commits it names and
rebases every visible descendant onto them, so a commit's own changes,
from its first parent to its tree, stay on top of whatever its parent
becomes. Rebasing merges three ways: each file both sides changed is
merged line by line, and changes to the same lines, an insertion beside
the other side's change, or a binary or large file both changed, conflict.
Commits another workspace is built on stay on the old versions until that
workspace moves itself, and another workspace's working copy can't be
named at all. A commit a remote's bookmark is on, or built on, is
published, and is refused without `--ignore-immutable`.

After `butter edit REV`, snapshots go into `REV` and rebase its
descendants each time. A descendant whose rebase would conflict stays on
the earlier version, with a warning, rather than stopping the snapshot. A
working copy that's a head has no descendants, so the usual snapshot
doesn't look for any.

`butter squash` moves a commit's changes, or the changes to some paths,
into its parent or `--into` another commit, and drops the commit if that
leaves it empty, passing its description along. `butter absorb` moves each
hunk into the commit below that wrote every line it replaces, among the
commit's first parents that can be rewritten; hunks that only add lines,
or replace lines several commits wrote, stay. `butter abandon` drops
commits, moving their bookmarks to their parents, and starts a new working
copy where a dropped one was.

An operation log records every change to the repository's state, so any
operation can be undone.

The log, and every view in it, keeps every version of the files ever
recorded, including files an agent made and deleted mid-turn. `butter gc`
keeps the newest operations, 1,024 at most and by default, or fewer with
`--keep`. It deletes every object that nothing kept refers to: no kept
operation's view, no working copy's state or unfinished checkout, no
timeline's edits, and no push that still owes the host. Undo and redo can't
go back past the operations kept, and `.butter/op_horizon` records the
oldest one, so walks of the log stop there. It runs only when asked.

Collecting holds the operation lock, and it changes `.butter/gc` before it
deletes anything and again once it's done. A command can find an object
already stored and refer to it a moment later without writing it again, so
an operation from a command that started before or during a collection
fails and asks to be run again. After a collection that stopped partway,
some stored objects may have lost what they refer to, so nothing is
recorded until `butter gc` is run again to finish it. Edit events and sync
state, which name objects too, are recorded under the operation lock with
the same check.

### Bookmarks

Butter uses bookmarks, as jj does: named pointers to commits that people and
agents create when they want to share or track a line of work. A workspace
doesn't need a bookmark, because butter already tracks each workspace's head.

The trunk, as in jj, is the remote bookmark the project's work lands on:
`trunk` under `[revisions]`, which a shared `.butter.toml` may set, or else
the first of `main`, `master`, and `trunk` on `origin`, `upstream`, and the
other remotes by name. `trunk` names it as a revision. By default `butter log`
shows what the trunk isn't built on, the trunk itself, the commits the rest
branch off it, and every working copy, drawn as a graph; `--all` shows
everything. Published commits, which a remote's bookmark is on or built on,
are drawn as `◆`, as the commits rewrites refuse without
`--ignore-immutable`. `butter log --json` gives each commit's full fields
and the graph's prefixes, for tools that draw the log themselves.

### Releases

A release names a commit for good, like an annotated Git tag: `butter
release create v1.0 -m "..."` records the commit with a message, who made
it, and when. With `--sign`, a reviewer signs it, as they would a review,
so a release says who vouched for it, and `butter release list` shows
whether the signature checks out against the trusted reviewers. A release's
name works anywhere a revision does, after bookmarks. Making a release of a
name that exists is refused, and a host never lets a pushed release change;
`butter release delete` only deletes it here. `butter fetch` records the
host's releases, keeping a different local release of the same name, and
`butter push --release v1.0` sends one once its commit is on the host.
A release names its commit only by name, so names that read as commit
or change IDs are refused. Fetching adds a signature a trusted reviewer
made since to a release here that was unsigned, and says when the host's
copy is signed and the one here isn't. Garbage collection keeps every
release's commit.

### Large files

Large files are kept outside the object store, so the history stays small
and a clone downloads only the large files it checks out. Files of 8 MiB
up to `max_mib`, 4 GiB by default, are large files, as are paths matching
`patterns`, in `.gitignore`'s syntax, whatever their size, under
`[large_files]`, which the project's `.butter.toml` can set;
`threshold_mib = 0` turns off the size rule. A change to `.butter.toml`
makes the next snapshot look at every file again. A tree's entry for one has
its own kind, the blob ID its contents would have, their size, and their
SHA-256, so a client knows what a download costs before it starts and a
large file converts to a Git LFS pointer without its contents. Both hashes
come from the one read that stores the file. The contents are in the
store's `large/` directory, beside a record of their size, SHA-256, and
the file's inode and times, so a file butter stored and nothing touched
since isn't read again before a checkout. A push uploads the ones the host
lacks before it sends anything else, uploading again, once, any the host
says it dropped by the time of the push, and `butter clone` downloads the
ones it checks out, refusing before it starts if they'd come to more than
`[sync] max_fetch_gib`. A checkout that needs one that isn't here stops before
changing anything, and `butter large fetch [-r REV]` downloads them;
`butter large list` says how large each is and which are here. `butter
diff` says a large file changed, with its sizes, without comparing it, and
`butter verify` reads every large file that's here and checks its ID, size,
and SHA-256, but not having one isn't damage. Garbage collection keeps the
ones the kept history refers to, and `butter remove-file` removes one a
timeline left like any other file. Every transfer with a host must keep up
8 KiB/s over each minute spent waiting on the host, so a host that sends a
byte at a time can't hold a download open; time the client spends on what
it read doesn't count.

### Ignored files

Butter reads `.gitignore` and `.butterignore` files, which use the same
syntax. Where they disagree, `.butterignore` wins. A file that is already
tracked stays tracked when an ignore rule later matches it.

Butter never tracks `.butter`, `.git`, or `.jj` directories, or the
repository's `.butter.override.toml`. `butter init` writes a `.gitignore`
of `*` into `.butter`, so a Git repository in the same directory never
tracks it either.

### Timelines

A timeline is a list of events in time order, each with a time and the
person or agent behind it:

- Prompts a person sent an agent.
- Replies and reasoning from the agent, as the harness exposes them.
- Tool calls, with the tool's input but not its output, which is large and
  often holds secrets or logs.
- Edits: the trees before and after a snapshot that changed files.
- Summaries written by an agent or a person, with `butter note`.
- Markers that group events. Harness hooks add a "turn" marker at each
  prompt, and `butter mark` adds others.

Timelines belong to changes, not commits, so rewording or snapshotting a
commit keeps its timeline. Locally, each change's timeline is an append-only
journal file outside the object store and the operation log. Prompts and tool
input can hold secrets, so redacting an event must be able to rewrite the
file, which content-addressed objects referenced from old operations wouldn't
allow. The
form that sync pushes is built from the redacted journal. Recording an event
isn't an operation, so undo and redo never touch timelines: a timeline is a
record of what happened, including edits that were later undone. Each
event's text is capped at 64 KiB, and a tool's input at 16 KiB.

Markers are optional. The review UI groups events by marker when there are
any and shows a flat timeline when there are none. Events belong to a
change, so they stay with it when it's rewritten; `squash`, `absorb`, and
`abandon` don't move them with the hunks they produced yet, as Known gaps
says.

### Recording agents

Agents don't need to know about butter. Each harness's hooks run
`butter hook`, which snapshots the workspace and records the event in one
operation, so edits land between the tool calls that made them:

- `butter hook claude-code` and `butter hook codex` read the hook JSON those
  harnesses send for prompts, tool calls, and replies.
- `butter hook event` reads butter's own JSON, which the OpenCode plugin and
  Pi extension send.
- `butter hook setup <harness>` prints the configuration or plugin to add.

A hook never fails: problems go to standard error, the command exits
successfully, and outside a butter repository it does nothing. Edits found
when a prompt arrives are credited to the person, because the agent was
idle. Edits found after a tool call are credited to the agent.

### The filesystem watcher

Each workspace can have a watcher: a background `butter watch serve`
process that listens for file changes through the operating system, using
inotify on Linux and FSEvents on macOS. It has two jobs:

- **Faster snapshots.** A snapshot asks the watcher what changed since the
  token it saved last time, and looks only at those paths and everything
  under them, instead of every file. The watcher creates a cookie file and
  waits for its event before answering, so every change made before the
  question is in the answer. When it can't vouch for an answer, because it
  started after the token, saw an ignore file change, or saw too much
  change to list, it asks for a full scan. After lost events or a watch
  error it exits, since some directories may have lost their watches, and
  the next command starts a new one. A directory it can't read, such as a
  root-owned volume, is listed in every answer instead. A snapshot also
  scans everything when the last full scan was five minutes ago or more,
  since some writes, such as through a memory map, make no event. An edit
  to a hard-linked file is checked under its other tracked names too.
- **Edits without a hook.** Once changes pause for two seconds, or after 30
  seconds of steady change, the watcher snapshots the workspace, so edits
  from a harness without a hook still land in the timeline. They're
  credited to the workspace's agent, or to the person in a workspace
  without one, since nothing says who made them. It skips a snapshot while
  a command is using the workspace and tries again later, and leaves
  recording to a harness's hooks for an hour after one last ran, since they
  know who edited.

The first command in a workspace starts its watcher, which exits after an
hour with no changes and no commands, or when the workspace is removed.
`butter watch` shows, starts, and stops it. Only the global config can
turn it off, with `[watch] enabled = false`, since a project or an agent
that could would also stop edits being recorded. Without a watcher, or when
it fails, snapshots scan everything as before.

Commands reach the watcher over a Unix socket in the workspace's private
`.butter/watch-1` directory, numbered so a watcher left by an older butter
doesn't block a newer one, through `/proc/self/fd` on Linux when the path is
too long for a socket. On macOS such a workspace uses a private `butter`
directory in `$TMPDIR`. A watcher that doesn't answer within a second isn't
asked again for a minute, and a watcher that starts clears that. It watches changes, not reads, never follows
symlinks, and never writes its files through a symlink.

On Linux each directory gets its own inotify watch, and only directories a
scan would walk are watched, so ignored ones such as `target` and
`node_modules` take none and a build in them doesn't wake the watcher. On a
project with 25,000 ignored directories that's about 1,000 watches instead
of 26,000. The directories leading to tracked files that an ignore rule now
covers are watched too, if each is a real directory rather than a symlink
out of the workspace. A directory that appears is watched once the ignore
rules allow it. Then it's listed again and anything new under it watched,
until nothing is, since what's created between listing and watching makes
no event, and it's reported as changed, so a scan looks at what's in it.
The whole set is worked out again, at most ten times a second, when an
ignore file changes, a watched directory is renamed, or a checkout writes
a new working-copy state, and the watcher answers only once that's done.
What's watched is taken from inotify's side each time, since a directory
removed or renamed loses its watch there. On macOS, FSEvents watches the whole
workspace at once, which is cheap there.

### Provenance

`butter timeline` lists everyone who contributed to a change, derived from
its events:

- People, by their configured name and email.
- Agents, with name, model, harness, and the harness's session ID. A
  workspace's recorded agent fills in fields its harness doesn't send.

A change made by several agents lists all of them. Summaries from
`butter note` hold context that doesn't belong in a commit message.

## Identity and configuration

People identify themselves with a name and email, as in Git:

```toml
[user]
name = "Mohammad"
email = "mohammad@example.com"
```

`butter setup` asks for these, and for the rest of a person's setup: which
agent harnesses to add butter's hooks to, shell integration and
completions, and the SSH key to sign in with. It merges hooks into a
harness's settings without touching what else is there, and keeps a copy
of each file it changes beside it, as `NAME.before-butter`.

Butter reads config from these files, in order. Later files override earlier
ones:

1. `~/.config/butter/butter.toml`, the global config.
2. `.butter.toml` in any directory above the repository. For example,
   `~/dev/.butter.toml` can set a personal email and `~/work/.butter.toml` a
   work email. The nearest one wins.
3. `.butter.toml` at the repository root. This holds shared project settings,
   such as the team's secret-scanning rules, and is tracked like any other
   file.
4. `.butter.override.toml` at the repository root. This holds one person's
   overrides for the project. Butter never tracks it.

A tracked `.butter.toml` can't set personal settings: `[user]` and trust.
Butter ignores those keys there, so a project can't change who you are or
what you trust.

Butter resolves config from the repository's main directory, not from the
workspace directory. Workspaces live under `~/.butter`, outside `~/dev` or
`~/work`, so looking upward from a workspace would miss those files.

Signing in to a host takes an SSH key, set by `[sync] key`, or a
remote's own: a key file, the public key itself, or the `SHA256:`
fingerprint of a key in the agent. A key the agent holds is signed with
through it, so keys kept in a password manager such as 1Password work
without a key file. Without one, butter takes `~/.ssh/id_ed25519` if the
agent holds it, else the agent's only key, else that file, since a
password manager's keys are only in the agent. `[sync] agent` names the
agent's socket, and `[sync] program` a signer that takes `ssh-keygen -Y
sign`'s arguments; only the global config can set them, since butter runs
the program. `butter remote key` shows which key and signer a remote gets.

Name and email are claims, as in Git, and anyone can set them. The review key
is what proves a person reviewed something. The host links each review key to
an account.

## Workspaces

Each agent or person works in a workspace. A workspace owns its own head and
its own directory, and nothing outside the workspace rewrites that head. When
trunk moves, the workspace stays on its old base until it rebases itself or
someone asks it to. Working copies never go stale, so butter has no command to
repair them.

Workspace directories live at:

```text
~/.butter/workspaces/<repo-name>-<repo-id>/<workspace-name>/
```

`<repo-id>` is a short ID for the repository, so two repositories with the
same name never share a directory.

`butter workspace cd <name>`, or `butter w cd <name>`, moves the shell into a
workspace. A program can't change its parent shell's directory, so this needs
shell integration, as tools like zoxide do. `butter shell init <shell>` prints
a function for zsh, bash, fish, or nushell that wraps the `cd` subcommand.
Without it, `butter w path <name>` prints the path.

Butter creates workspace directories with copy-on-write clones where the
filesystem supports them (reflinks on Btrfs, XFS, and APFS) and falls back to
copying. Reflinks only work within one filesystem, so `~/.butter` and the
repository need to share one for workspaces to be cheap.

Agents don't need to know about butter. Hooks or plugins for each harness
(Claude Code, OpenCode, Codex, and others) record edits, reasoning, and turn
boundaries. A filesystem watcher records edits from harnesses without a hook.

When someone rewrites a commit that another workspace builds on, such as
by describing it, that workspace stays on the old version until it rebases
itself. Until then, `butter log` can show both versions of the change. No
command rewrites another workspace's working-copy commit.

`butter workspace add NAME` starts the new workspace from the current
workspace's files by default. To do that without one workspace building on
the other's working copy, it finishes the current commit, `@`: the current
workspace moves to a new empty commit on top of it, and the new workspace
starts from a new commit on top of it too. If `@` has no changes, both build
on its parent instead.

Undo and redo work per workspace. `butter undo` reverses the latest operation
made in the current workspace, applied on top of whatever other workspaces
did since. It refuses if a later operation changed the same workspace.
`butter redo` reapplies the latest undo, until new work happens in the
workspace.

Anyone can inspect a workspace without moving into it.
`butter peek <workspace>` shows its live diff, files, and current turn by
reading snapshots already in the store. The TUI and the web UI show the same
view.

### Agent hunk index (experimental)

The agent hunk index lists each active workspace with its agent, the agent's
harness session ID, the files and hunks it is changing, and a short summary of
its current work. Agents query it with `butter agents --json` to see what
other agents are changing. Later, agents could message each other about
overlapping hunks.

The index is off by default. It can only be turned on in the global config:

```toml
[experimental]
agent_index = true
```

## Review

A commit is unreviewed until a person signs a review attestation for it. The
attestation names the reviewer, the commit, and the time.

After review, the timeline is no longer needed for day-to-day work, and
prompts are more sensitive than code, so it leaves the host: the next push
asks the host to delete it, and stops uploading it. The client it was pushed
from keeps its own copy, so the person who did the work can still open it.

`butter blame` shows the reviewer for each line, for example "reviewed by
Mohammad". That tells the team who to ask about the code.

Agents can push unreviewed commits. Their timelines go with them, so any
collaborator can review them. For example, Essam pushes unreviewed work,
Mohammad reviews it and pushes the review, and Mohammad's push deletes the
timeline from the host. Essam's client keeps its copy.

### Edits after review

An attestation covers the exact changes it was signed for, so any edit to a
reviewed commit's changes makes it unreviewed again. The new version has the
same change ID and a new timeline that starts from the reviewed version.

The reviewer doesn't have to read everything again. The review UI shows only
what changed since the last reviewed version. In blame, untouched lines keep
their reviewer, and edited lines show as unreviewed until someone signs a new
attestation.

A rebase that leaves the commit's own changes intact keeps the review. The
attestation covers each changed path with its contents before and after, so
moving a commit onto a newer trunk keeps the review unless the trunk changed
one of the same files. A rebase that changes them, including resolving a
conflict, does not.

### Proving a person reviewed

An agent can run the same CLI as the person it works for, so butter can't
trust a local "reviewed" flag. A review counts only when it is signed with an
SSH security key (`ed25519-sk` or `ecdsa-sk`), and the signature says the
person touched the key. `butter review` signs with `ssh-keygen -Y sign` in the
`butter-review` namespace; butter verifies signatures itself, so showing
reviews in `butter log` doesn't start a process per commit.

A plain SSH key, even one loaded with `ssh-add -c`, does not count. Any
process running as the user can sign with a key on disk, and butter can't
tell whether a confirmation happened.

Passkeys and post-quantum signatures come later. OpenSSH has a hybrid
post-quantum key type, `ssh-mldsa44-ed25519`, but no security key supports
it yet, and a key on disk proves nothing about a person. Butter will accept
post-quantum security keys once OpenSSH supports them.

Not everyone has a hardware key, so each desktop OS's own way of checking
it's you counts too:

- **macOS 26 or later:** the Secure Enclave with Touch ID, through OpenSSH's
  security key provider. Create a key with
  `sc_auth create-ctk-identity -l butter -k p-256-ne -t bio`, export its
  handle with `ssh-keygen -K -w /usr/lib/ssh-keychain.dylib -N ""`, and set
  `provider = "/usr/lib/ssh-keychain.dylib"` in `[review]`. It signs as an
  `sk-ecdsa` key.
- **Linux:** your system password, through polkit. `butter-review-signer`
  keeps each person's key in `/var/lib/butter-review-keys`, where only root
  can read it, and runs through `pkexec`. Each kind of statement, a review, a
  trust grant, a redaction, or an unredaction, is its own polkit action, and
  the helper's arguments name what's signed, such as the change, so the
  password prompt shows it and the helper refuses a statement that doesn't
  match. The actions ask for your own password every time, never remember
  it, and work only in an active local session; a rules file that sorts
  before every other keeps a rule such as "admins can do anything" from
  skipping the prompt. butter runs `pkexec` by the path in the system config
  and never lets it ask on a terminal. On NixOS, set
  `programs.butter.systemSigner = true` from this repository's
  `nixosModules.default`; elsewhere, install the package's
  `share/polkit-1/actions/dev.butter.review-sign.policy` and
  `share/polkit-1/rules.d/00-butter.rules`, and name the helper and pkexec
  in `/etc/butter/butter.toml` with `[review] helper = "..."` and
  `pkexec = "..."`. Then run `butter review --setup` to make your key and
  print its reviewer entry, which says `signer = "system-password"`. The
  rules file needs polkit 0.106 or later; older systems only get the
  action's defaults. Such
  entries count only in the root-owned system config, since only root can
  vouch that the key is out of your reach. Setting up PAM to accept a
  fingerprint through fprintd makes this stronger, since a fingerprint can't
  be replayed like a password. TPM-backed authenticators such as tpm-fido2
  or Keepsake also work, as security keys.
- **Windows:** Windows Hello makes `ecdsa-sk` keys through Win32-OpenSSH,
  which fit the security key path. Butter doesn't run on Windows yet.

Whose reviews count is set in `/etc/butter/butter.toml`, which must be owned
by root and writable only by root, along with its directory. A symlink, such
as NixOS's `environment.etc` makes, counts if the file it points to and every
directory on the way are root's; sticky directories like `/nix/store` are
fine. An agent
running as you can't change that file, so it can't add a key it controls.
List everyone, including yourself:

```toml
[[review.reviewers]]
name = "Mohammad"
key = "sk-ssh-ed25519@openssh.com AAAA..."
grants = true

[[review.reviewers]]
name = "Essam"
key = "sk-ecdsa-sha2-nistp256@openssh.com AAAA..."
```

If that file doesn't exist, butter reads `[[review.reviewers]]` from the
global config instead and warns that agents could change it. If it exists
but others can change it, no reviewer is trusted. The key you sign with is
set in the global config, `[review] key = "~/.ssh/id_ed25519_sk"`. A
repository's config can't set `[review]`. Once sync exists, hosts can supply
team keys.

`butter review` lists the files it's about to sign before asking for a
touch, so an agent edit made after you read the diff shows up there. Each
review also names the tree it was reviewed on. A commit later moved onto a
different base keeps its review, shown as "reviewed by Mohammad before a
rebase", since its own changes are unchanged but what they build on isn't.

### Trust settings

A person can tell butter to treat an agent's work as trusted, so it skips
the review requirement. `butter trust add "Docs bot"` signs a grant with the
person's review key, in its own signature namespace so a review can never
pass for a grant, and stores it in `~/.butter/trust`. A grant applies in
every repository. `butter trust list` shows grants, and `butter trust
remove` deletes them.

A grant counts only if a trusted reviewer with `grants = true` signed it,
so someone else's grant copied to your machine doesn't count. Trust also
needs the change's last edit to have produced the commit's tree, so files
that arrived without an edit event aren't trusted. A
commit whose edits were all made by trusted agents shows as "trusted: Docs
bot" in `butter log`, never as reviewed. Agent names come from timeline
events, which any program running as the user can record, so a grant
waives review for work under that name rather than proving who did it.

Grants don't expire. Revoking one deletes its file, so an agent that kept a
copy and puts it back is trusted again until the grant is revoked again.
Once sync exists, the host can keep revocations where agents can't undo
them.

### Secret scanning and redaction

Prompts and reasoning often contain secrets, pasted logs, or private data.
Butter scans timelines for secrets before every push that includes them.
Findings never block a push. Butter redacts each finding automatically, and
the CLI and web UI show it as "Auto-redacted" along with the scanner rule that
matched. The original content stays in the author's local timeline and is
never pushed.

Butter scans each event as it's recorded and stores what it found with the
event. Those findings are only a cache: `butter timeline` scans again with
the current rules and redacts everything either scan found, since older
events have no findings and anyone who can write the journal can remove
them. Push will do the same and send the redacted text with rule names, but
no positions. Tool input is JSON, so its strings are also scanned decoded,
and a secret is found as it would be in the command itself.

`butter unredact <event> <rule>` signs a statement that an auto-redacted
finding isn't a secret, and the timeline shows it again. The statement
names the finding by its rule and a hash of the matched text, so it can't
approve a different secret later put in the same place. When a rule found
several things in an event, `--which` picks one, and the text is shown
before signing. Only the author can
unredact before a push, because only the author's machine has the original.
It needs a reviewer's signature, so an agent can't use it to push a real
secret.

Reviewers can redact anything else while reviewing: `butter redact <event>`
deletes an event's text from the local timeline, and from damaged copies
kept for recovery, and appends a signed redaction, so the timeline shows who
removed something and when. For an event already pushed, `butter redact
--remote origin <event>` signs a host redaction naming where the event is
on the host, and `butter push` says when one is needed. A
redaction or unredaction whose signature doesn't check out is shown as such
and ignored. Event numbers come from `butter timeline`.

Edit events refer to whole trees, so a file an agent made and deleted, or
changed again, before anything was committed stays in the object store.
Those files are never pushed, and nobody reviews them with the commit.
`butter timeline` scans the files a change's edits added or changed whose
contents its commit doesn't have, and warns about any with what may be a
secret, and `butter push` does the same for the events it uploads.
`butter remove-file <event> <path>` deletes
the file's contents, as a reviewer, and keeps a signed record of who did,
so the timeline shows `[removed by <reviewer>]` and `butter verify` knows
the gap is meant. The reviewer sees the contents' size and what the scanner
found before signing. Contents a visible commit holds can't be removed, and
a record never excuses them going missing. Undo and redo refuse to go back
to files whose contents are gone. Removal is local only: a push sends only
what visible commits hold, so hosts never receive these contents.

#### Scanner

Butter has its own scanner, written in Rust, and loads rules in the gitleaks
TOML format. The default rules come from Betterleaks, the MIT-licensed
successor to gitleaks. Each rule has a regex, optional keywords, an optional
entropy threshold, and allowlists.

The scanner runs on every push, so it has to be fast. Like gitleaks, it checks
for each rule's keywords with Aho-Corasick before running any regex, and it
compiles the rules into one multi-pattern matcher with `regex-automata`.

Teams add rules in the project's `.butter.toml`, in the gitleaks format, so
existing gitleaks rules work:

```toml
[[secrets.rules]]
id = "acme-token"
regex = 'acme_[a-z0-9]{12}'
keywords = ["acme_"]
```

Rules from every config file add up. Rules from a repository's files are
named `project:<id>`, so a redaction shows where its rule came from and
they can't replace a default rule; at most 100 are read, with regexes up to
4 KiB. A project rule can only redact more, but a rule like `.+` could hide
a whole timeline from a reviewer, which is why its source is shown. A rule
whose regex doesn't compile is skipped, and `butter timeline` says so.

Turning default rules off (`[secrets] disabled = ["rule-id"]`) and
allowlists (`[[secrets.allowlists]]`) hide findings, like a standing
unredaction. They come from `/etc/butter/butter.toml` when it exists, and
only otherwise from the global config. The toasty.sh server can run
Betterleaks on pushed timelines as a second check, with defaults a client
can't turn off.

Butter never sends a finding to an outside service to check whether it is a
live credential.

## Sync protocol

[protocol.md](protocol.md) specifies syncing with butter hosts: what a host
must accept and return, so a host can be built from it alone. How a host
stores data inside is its own business; this repository has no server code.
The toasty.sh host is written in Go from the spec, and the test vectors in
`spec/vectors/` keep it and the Rust client in agreement.

- **Authentication:** the client signs a challenge with an SSH key, binding
  the host and the repository path, and gets a short session token it never
  writes to disk.
- **Push:** `butter push` sends the bookmarks you name, with their commits,
  reviews, and timeline segments, in one zstd pack. Bookmark updates are an
  atomic compare-and-swap. Views and the operation log never leave the
  machine. A commit with no changes or no description is refused before
  anything is sent, unless the remote already has it. A merge needs only a
  description. So is moving a bookmark to a commit that doesn't descend
  from where the remote has it, unless `--force` is given. A forced push
  asks the host where its bookmarks are first, so it also replaces commits
  that were never fetched. The host's policy still applies.
- **Published:** everything a host sends or accepts is decided by what's
  reachable from its bookmarks, never by what it happens to store, so a
  push can't read objects it wasn't given.
- **Timelines:** pushed as redacted, append-only segments per uploader, which
  the host scans again; fetched only when someone asks; deleted from the host
  once the change is reviewed, while the client keeps its copy. Reviewers can
  redact on the host with a signed request.
- **Fetch:** records the host's bookmarks as `main@origin`. Your own `main`
  moves along if it was where `main@origin` was, even when the host rewrote
  history, and otherwise stays, as it does when the host deletes its
  bookmark. Working copies never move.

## Git conversion

`butter import git` and `butter export git` convert history in place,
beside the other system's directory. Git's own `git fast-export` and
`git fast-import` read and write its objects, and butter reads and writes
only their text stream, so both need `git` on the PATH. Each is one way:
nothing keeps the two in sync afterwards.

- **Import** creates a butter repository beside `.git`. Local branches
  become bookmarks, and tags become releases, an annotated tag's with its
  tagger and message. The working copy starts on the commit `HEAD` names,
  and the files on disk are recorded as they are, so changes Git hasn't
  committed become the working copy's. Git's repository and the files
  aren't changed. Change IDs come from Git's commit IDs, so importing the
  same history again gives the same ones. Files the `[large_files]` rules
  name become large files. What butter can't track is left out with a
  warning: submodules, paths through `.butter`, `.git`, or `.jj`, files
  over `max_mib`, and names butter doesn't allow, and a branch or tag
  butter can't name, whose commits stay visible all the same. Commit and
  tag signatures are dropped. An import stopped partway leaves a marker in
  `.butter`, so no command takes it for a finished repository. When the
  working copy records changes Git doesn't show, as from line-ending
  conversion, filters, or `.git/info/exclude`, the import names them.
- **Export** writes each bookmark as a branch and each release as an
  annotated tag, with the commits they lead to, and creates the Git
  repository if there's none. It's lossy: change IDs, timelines, reviews,
  trust grants, and release signatures have no place in Git, commits no
  bookmark or release leads to are left out, and times lose their
  milliseconds. Branches and tags of the same names are replaced, and refs
  Git can't hold together, such as `a` beside `a/b`, are refused before
  anything is written. Large files are written as ordinary files. When the
  branch Git has checked out moves, Git's index is reset to it, and the
  files are left alone, unless the export made a new repository in an
  empty directory, which gets the files too.

Afterwards, on a terminal, each asks whether to delete the other system's
directory, naming what it holds that wasn't converted. The answer defaults
to no. It isn't asked when anything was left out: after an import, a file,
branch, or tag butter couldn't take, or a `.git` with linked worktrees,
submodules, or Git LFS objects; after an export, commits no bookmark or
release leads to, a bookmark or release Git couldn't name, an export
elsewhere, or other workspaces.

Butter never stores history that Git can't hold:

- File modes are limited to ones Git has: regular, executable, symlink, and
  directory.
- Tree entry names are byte strings without `/` or NUL, as in Git.
- Commits record author and committer name, email, timestamp, and time zone
  offset, and a free-form description.
- Data with no Git equivalent, such as change IDs, timelines, provenance, and
  review attestations, lives in separate fields or objects, which an export
  drops.

So a round trip gives back the same Git commits, where nothing was dropped:
history without signatures, whose messages end in a single line break.

### A file list for Git tools

Some tools ask Git which files belong to a project instead of walking the
directory. A Nix flake in a Git repository is built from the files Git's
index lists, and outside one Nix copies the whole directory, `.butter`
included. With `[git] index = true`, butter keeps a `.git` with no commits
or objects whose index lists exactly the files it tracks, so these tools
see butter's files and nothing else.

- Each snapshot and checkout updates the index when the working copy's
  tree changed, or when Git rewrote the index since. Every command and the
  watcher's snapshots keep it current. `butter git index` updates it now
  and fails if it can't, for scripts that run such a tool next.
- Each entry has the file's Git blob ID, hashed from what butter stored,
  and the metadata butter recorded, so Git and libgit2 don't reread files
  that haven't changed. An entry whose metadata still matches keeps its ID,
  so only changed files are hashed.
- Butter writes the index under Git's `index.lock`, and only into a
  `.git` it made, marked by `.git/butter-index`. A real Git repository is
  never touched: with one there, each command warns instead. `butter
  export git` and `butter import git` refuse butter's `.git`, and its
  `pre-commit` hook refuses commits.
- It's personal, since it writes into the working copy, so a shared
  `.butter.toml` can't turn it on.

Git sees every file as added. A symlink can also show as changed, since
Git checks one it can't vouch for by reading its blob, which this `.git`
doesn't have. Commands that need objects, such as `git diff --cached`,
fail.

## Robustness

- All writes are append-only or atomic: write to a temporary file, fsync, then
  rename.
- Butter snapshots the working copy before any operation that could overwrite
  it.
- Before a checkout changes any file, butter checks that it won't overwrite or
  delete a file it didn't record, and writes a journal. If the checkout
  stops partway, the next command finishes it instead of recording the
  half-updated files as edits.
- An operation that moves the workspace is recorded before the files and
  the working-copy state catch up. If butter stops in between, the next
  command looks at the last operation that moved the workspace. After a
  snapshot, the files on disk are what someone made, and are scanned as
  they are, with the snapshot's edit added to the timeline. After anything
  else, it finishes checking out the new files. If someone edited the files
  in between, and the operation would change them, as an undo or redo
  does, the edits go in a commit of their own, on the one they were made on
  or, if the undo hid that one, on its parents, so its change isn't shown
  twice. The next command says where they went, even if the watcher's
  snapshot was the one to keep them, and undo and redo pass over the
  commit. If the operation wouldn't change the files, as with `new` or
  `describe`, the edits are recorded on the new commit as usual.
- Killing butter at any point leaves a valid repository. The operation log
  makes every operation recoverable.
- Tests include fuzzing, property tests for merge, squash, and split, and
  crash tests that kill butter at random points and check the repository.

## Performance

Benchmarks run in CI and fail the build on regressions past the budget.

Draft budgets, on a warm cache:

| Command | Repository | Budget |
| --- | --- | --- |
| `butter status` | 100,000 files | 10 ms |
| `butter peek <workspace>` | 100,000 files | 20 ms |
| Create a workspace | 100,000 files, reflink filesystem | 100 ms |
| Record an edit event | Any | 1 ms |
| Scan a timeline for secrets | 1 MB of events | 5 ms |

Without a filesystem watcher, a snapshot has to `lstat` every file:
`butter status` with no changes takes about 55 ms on 100,000 files (ext4,
NVMe, 32 cores). With the watcher it takes about 3 ms, and 8 to 9 ms when
a file was edited, created, deleted, or renamed since the last command,
which also records an operation.

That needs the working-copy state, which records each tracked file's
metadata, to be read only where something changed. It's kept as a base, a
sorted table of fixed-width entries that a lookup binary-searches with a few
reads, and a small file holding the commit, the tree, and the entries
changed since the base. A watched snapshot reads the entries under the
changed paths, rewrites only the trees on the way to them, and saves only
the small file. After 4,096 changed entries, a save writes a new base. The
small file also lists the tracked files recorded as hard-linked, so an edit
to one finds its other names without reading the base. The
base carries a hash of its contents, checked whenever it's read whole, and
a full scan with a watcher rebuilds the tree from every file, in case
partial updates ever drift from them. That roughly doubles the full scan,
to about 150 ms on 100,000 files, every five minutes and after an ignore
file changes.

Creating a workspace doesn't use copy-on-write clones yet. It writes every
file from the store and syncs it to disk, which takes about 1.8 seconds for
100,000 files on ext4, against the 100 ms budget for filesystems with
reflinks.

Undo and redo find their target by reading the operation log back from the
newest operation, and stop at the first operation that's still in effect
(for undo) or still undone (for redo). Operations in other workspaces are
passed over, so the cost grows with how far back the target is, not with
the length of the log. `butter op log -n` reads only the operations it
shows.

Each command holds its own workspace's lock for its whole run, and a
repository-wide lock only while it records an operation. Commands that only
read, such as `log`, `diff`, and `status`, let go of the workspace's lock
once they've snapshotted it, so a `butter log` waiting on a pager doesn't
make hooks wait and drop their events. Commands that talk to a host, `fetch`, `push`,
and `remote`, do the same, and take the lock back only for the moment they
record an operation. They may wait for it while holding a remote's lock, so
no command waits for a remote's lock while holding a workspace's. An operation is
applied as a change on top of the latest view, so commands in different
workspaces run at the same time.

## Implementation

- Rust, split into a Cargo workspace of several crates to keep incremental
  builds fast.
- `mold` as the linker on Linux.
- BLAKE3 for hashing, zstd for compression.
- `aho-corasick` and `regex-automata` for the secret scanner.

## Known gaps

Security reviews found these remaining items. Before sync, the store learned
to replace a damaged copy when the same object is received, checkout to
refuse any directory that is `.butter` by identity, not just by name, and
the protocol to never carry views, so another machine's workspace paths
can't arrive. A view's heads can still include commits with visible
descendants, which nothing depends on, since sync uses bookmarks.

- A rewrite whose three-way merge conflicts refuses, since butter can't
  record a conflict in a commit; recording them needs a format change. After
  `butter edit`, a descendant that would conflict stays on the earlier
  version of the commit being edited, so the change has two visible
  versions until it's abandoned, or rebased once its files no longer
  conflict. Rebasing a merge commit onto new
  parents carries only the changes from its first parent, so dropping a
  merge commit that has commits on it, moving a commit out from under a
  merge that has it as a later parent, and squashing a merge are refused.
  Clean merges match `git merge-file` in all but a few cases on repeated
  lines, where two diffs line up differently.
- `squash`, `absorb`, and `abandon` don't move timeline events with the
  hunks they produced: a squashed commit's events stay with its change, and
  a dropped commit's timeline stays in its journal. A rebase changes trees
  without an edit event, so a commit whose timeline made it trusted is no
  longer trusted after one, which fails closed.
- Checkout refuses a tree with two names the filesystem treats as one,
  files or directories, so a tree with `src/A/x` and `src/a/y` can't be
  checked out on macOS. It probes whether the filesystem ignores case and
  whether it ignores Unicode normalization, as APFS does even when it's
  case-sensitive, and folds names the way Unicode's canonical caseless
  matching does, so `ß` matches `SS` and `é` matches `e` with a combining
  accent, and drops the code points HFS+ ignores. A filesystem whose own
  tables differ, such as one that folds less, can see a collision it would
  have allowed, which only refuses the checkout. The probe runs in one
  directory, so a directory elsewhere with its own case folding, as ext4
  allows with `chattr +F`, isn't seen.
- Butter relies on file locks, which network filesystems such as NFS don't
  provide reliably. Repositories and workspaces must be on local disks.
- Undo and redo read back through the operation log only as far as their
  target. With nothing left to undo in a workspace, or nothing to redo and
  no work recorded in it, they read back to the start of the log before
  they can say so.
- Timeline events aren't authenticated. Any local process can run
  `butter hook`, and an edit an agent makes through a shell command between
  hooks can be credited to the person. Review must never treat a person in a
  timeline as proof that the person acted.
- A release signature binds the record, not the repository or when it was
  signed, so a signed release verifies in any copy that has its commit, and
  one a reviewer deleted and signed again leaves two valid records. Locally,
  anything that can write `.butter` can delete a release and make another
  of that name; only a host keeps releases from changing.
- Large files of up to 1 MiB are scanned for secrets like other leftover
  files; larger ones count as unscanned, as other leftover files over 1 MiB
  do.
- A large file's record, which lets butter skip reading it again, guards
  against accidents, not tampering: whatever can write `.butter` can write
  a record that vouches for changed contents, as it could write a tree. A
  record that's wrong, or contents that rot on disk without their inode or
  times changing, or that another process rewrites at the same size within
  one tick of a kernel's coarse timestamps, are found only by the checkout
  that writes the file, after it's recorded, or by `butter verify`, which
  reads every large file. A Git LFS conversion must check the SHA-256
  against the contents rather than trust an entry, since only a host checks
  that on push.
- `butter remove-file` deletes a file's contents but not its name, which
  stays in the timeline's trees. Contents a pushed or otherwise visible
  commit holds can't be removed, here or on a host; that needs rewriting
  history. Checking takes a walk of every visible commit's files, done
  again under the operation lock, stalling other workspaces' commands, if
  an operation happened between planning and removing.
- Before signing a removal, the reviewer is told which other changes'
  timelines hold the same contents, which the removal takes from them too,
  but not old copies of journals kept beside them. The path shown comes
  from the journal, which anyone who can write it can change; what's
  signed is the contents' ID, and the size and findings shown are read
  from those contents.
- A removal names the repository by `.butter/repo_id`, which anyone who
  can write `.butter` can change, so records then stop counting, or start
  counting for a record copied from another repository with the same
  reviewer. Either way they excuse only contents no visible commit holds.
- A leftover file the scanner flags by mistake has no way to be marked as
  not a secret, as `butter unredact` does for timeline text, so
  `butter timeline` and `butter push` keep warning about it until a reviewer
  removes the file.
- `butter timeline` and `butter push` scan leftover files again each time,
  up to 1 MiB each, in parallel: 200 leftover versions of a 270 KB file take
  about 50 ms on 32 cores, and about 490 ms on one. Only files found to hold
  a secret are remembered, in `.butter/leftover_findings/`, per rule set, so
  they aren't scanned again; a cache of clean results anyone can write could
  hide a secret from the warnings. An edit to it can add a false warning,
  but `butter remove-file` scans the file again before a reviewer signs.
- An import reads only local branches and tags. Remote-tracking branches,
  stashes, notes, and Git's config and hooks stay behind, and a release
  records no time zone, so an exported tag's time is in UTC.
- `butter gc` refuses to run while a timeline journal has a damaged record,
  since what the unreadable records refer to can't be told.
- `.butter/op_horizon`, where `butter gc` records the oldest operation it
  kept, can be changed by anything that can write `.butter`. A horizon
  counts only where the operation's parent is really gone, so moving it
  changes nothing; deleting it makes `op log`, deep undo, `verify`, and
  `butter gc` fail at the missing parent. Write the oldest operation `op log`
  showed back into it to recover.
- Anything that can write `.butter` can mark a collection as stopped
  partway, which stops every command from recording until someone runs
  `butter gc`. It loses nothing, and the same access could break the
  repository other ways.
- `butter gc` refuses when a workspace the view lists can't be read, such as
  one on a disk that isn't mounted, since only its files say what it still
  needs; forget the workspace or bring it back. Its live set takes about
  100 bytes per stored object.
- Text is scanned whole before it's cut to fit, the cut never goes through
  a secret, and each secret found is recorded wherever it's left in the
  stored text, even when the cut took what identified it, such as its key
  or a closing quote. A secret spread over several strings of a tool's
  input, such as a key passed as lines, is looked for in each string's
  part. A rule matching only with text past the cut finds nothing to
  record; nothing short of keeping the full text could. Those secrets are
  kept redacted by the findings stored with the event alone, so anyone who
  can rewrite the journal can uncover them. An event with more than 256
  findings is redacted whole. A tool's name has its secrets replaced when
  it's recorded; an agent's name, model, and session aren't scanned.
- Deleting a journal removes the file, but SSDs, copy-on-write filesystems,
  and backups can keep the old data. Butter can't promise secure erasure.
- Hook events follow the agent's current directory, so an agent that changes
  into another repository records its events there.
- The OpenCode plugin and Pi extension follow those harnesses' documented
  APIs but haven't been run against them yet.
- Without `/etc/butter/butter.toml`, trusted reviewer keys come from the
  global config, and `XDG_CONFIG_HOME` chooses which file that is. An agent
  that adds a key it controls can then sign reviews: the key type says
  "security key", but nothing proves a key is hardware.
- A touch proves someone touched the key, not what they meant to approve.
  An agent can start its own `ssh-keygen -Y sign` and wait for the person's
  next touch, such as for an SSH login, to sign a review. Keys made with
  `-O verify-required` also need a PIN, which an agent can't supply, but
  butter doesn't require them.
- With the system signer, a signature can't show that a password was
  asked for; the root-owned config vouches for the key instead. A password
  can be captured and replayed: an agent can show a fake dialog, register
  its own polkit authentication agent for the person's `butter` process,
  sniff X11 keystrokes, or wrap `butter` in the shell's startup files. Any
  way to become root without a password, such as passwordless sudo, a
  cached sudo timestamp, the docker group, or Nix `trusted-users`, lets an
  agent sign as anyone; the NixOS module warns about the last two it can
  see.
- A process in a user namespace can mount its own root, where a
  `/etc/butter/butter.toml` it wrote looks owned by root. Local checks are
  for the person's own commands; any decision that matters, such as whether
  a push may land, must be made by the host with its own reviewer list.
- Redactions and unredactions name events by their position in the
  timeline. Anyone who can rewrite the journal can move events, so a
  `[redacted]` event put at a redacted position shows as removed by that
  reviewer. Sync must decide whether positions match on the host or bind
  marks to something stable.
- `butter redact --remote` finds a pushed event on the host by matching
  each of your segments against your local timeline, by time, author, and
  kind, and redacts every copy, refusing when a match is ambiguous. A
  signed host redaction names a segment and position the host chose, so a
  hostile host could show it beside a different removed event; it could
  delete anything it stores anyway.
- A push larger than the host's `max_push_bytes` goes in parts held by
  temporary `butter-upload/` bookmarks, so the real bookmarks move once.
  A single commit that adds more than the limit can't be pushed. A push
  cut off by the network leaves its parts published under those bookmarks
  until the next push resumes from them or `butter remote clean` deletes
  them; `butter remote remove` only warns about ones left, and changing a
  remote's URL in `remotes.toml` forgets them.
- A push holds its remote's lock while it waits for its workspace's lock to
  record, so a command holding that workspace for long, such as a large
  snapshot, also holds up other workspaces' pushes to the same remote.
- A key in `/var/lib/butter-review-keys` belongs to a user ID. If the user
  is deleted and the ID reused, the new account gets the old key, so delete
  the key with the user.
- `[review] provider` comes from the global config, so an agent could point
  it at a library of its own, which would then see the person's touch. This
  is the same kind of gap as the touch above.
- A review records the base it was made on, but nothing yet checks that a
  reviewed commit's ancestors are reviewed too. A gate for pushing must walk
  every parent.
- `butter review` has only been run against a stand-in for ssh-keygen and
  software-made security key signatures, not a hardware key.
- A snapshot trusts its workspace's watcher about what didn't change. A
  process running as the same user could stand in for the watcher and hide
  an edit from snapshots until a full scan, but it could equally rewrite
  the working-copy state.
- The watcher has only run on Linux. On network filesystems, and in WSL2
  for files on the Windows side, the operating system may not report
  changes, so turn it off there. Past the inotify watch limit it can't
  start, and commands scan everything for an hour before trying again.
- On macOS the watcher sees events in ignored directories too, so a build
  in `target` keeps it awake, though the events cost no watches there.
- Edits through a hard link to a file outside the workspace, and writes
  through a memory map, wait for the first snapshot five minutes after the
  last full scan.
  Checkout refuses to replace a file that differs from what butter
  recorded, so a missed edit is never overwritten.
- The watcher inherits any open files the command that started it didn't
  mark close-on-exec.
- Linking a tracked file that was recorded alone reads the whole table of
  the working-copy state once to find its other names, about 13 ms on
  100,000 files, and so does every edit to a hard-linked file in a
  workspace tracking more than 1,024 of them. An edit through a link made
  and removed between two commands, such as
  `ln a t; echo x >> t; rm t`, waits for the next full scan, since nothing
  left says which file `t` was.

## Milestones

1. **Local core.** Done: `butter init`, a crash-safe object store, working-copy
   snapshots, `status`, `diff`, `describe`, `new`, `log`, and an operation log
   with `undo`. One workspace per repository.
2. **Workspaces.** Done: `butter workspace` and `butter w cd`, `butter peek`,
   per-workspace undo and redo, and the experimental agent hunk index.
3. **Timelines and provenance.** Done: timeline events, harness hooks for
   Claude Code, Codex, OpenCode, and Pi, `butter timeline`, and the
   filesystem watcher.
4. **Review.** Done: signed review attestations, the root-owned
   trust root, platform keychains, trust grants, and secret scanning with
   auto-redaction in `butter timeline`, custom secret rules, signing with
   the system password, and redaction by reviewers.
5. **Sync.** In progress. Done: the protocol spec and test vectors,
   bookmarks, `butter remote`, `fetch`, and `push`, SSH sign-in, and
   deleting reviewed timelines from the host while keeping the local copy,
   and `butter redact --remote` for events already pushed, and splitting pushes
   larger than a host accepts. Left: a first run against the toasty.sh
   host.

## Open questions

- What is the default retention policy for reviewed timelines on the host?
- What does the agent-to-agent messaging in the hunk index look like? This is
  for later.
