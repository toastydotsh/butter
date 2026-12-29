# butter

butter is a version control system for codebases where people and AI agents
work at the same time. See [the design](docs/design.md) for how it works and
what's planned.

butter is early. Milestone 1, the local core, is in progress.

## Install

On Linux or macOS:

```sh
curl -fsSL https://butter-vcs.com/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://butter-vcs.com/install.ps1 | iex
```

Or download an archive from the
[releases](https://github.com/toastydotsh/butter/releases). There are builds
for Linux and Windows on x86_64 and ARM64, and for macOS on Apple silicon.

## Build and run

You need a Rust toolchain, version 1.89 or later.

```sh
cargo build --release
./target/release/butter --help
```

butter runs on Linux, macOS, and Windows. On Windows there's no filesystem
watcher yet, so each command scans the working copy; files keep the
executable bit they were recorded with; and checking out a symlink needs
Developer Mode.

On Linux, butter's development setup links with [mold](https://github.com/rui314/mold)
for faster builds. It's optional; see [Linking with mold](#linking-with-mold).

## Usage

`butter` is also installed as `btr`, because all cool tools need to fit
within 3 characters.

Run `butter setup` to set butter up on your machine. It asks for your name
and email, which agent harnesses you use (Claude Code, Codex, OpenCode, or
Pi [[open a PR or Issue](https://github.com/toastydotsh/butter/issues/new) if
you want to see yours listed!]) and whether to add butter's hooks, also which
shells to add integration and completions to.

| Command | Action |
| --- | --- |
| `butter init [PATH]` | Create a repository |
| `butter import git [PATH]` | Create a repository from a Git repository, beside its `.git` |
| `butter export git [PATH]` | Write bookmarks and releases to Git as branches and tags |
| `butter git index` | With `[git] index = true`, list butter's files in `.git/index` for tools such as Nix |
| `butter status` | Show the working copy's changes and its parent |
| `butter diff [-r REV] [--summary]` | Show the changes a commit made |
| `butter describe [REV] [-m MESSAGE \| --stdin]` | Set a commit's description; without `-m` or `--stdin`, in `$BUTTER_EDITOR`, `$VISUAL`, or `$EDITOR` |
| `butter new [-m MESSAGE] [-r REV]` | Start a new commit on top of `@`, or of `REV`, checking out its files |
| `butter edit REV` | Check out a commit to change it; its descendants follow each change |
| `butter squash [-r REV] [--into REV] [PATHS]` | Move a commit's changes, or some files', into its parent or another commit |
| `butter absorb [-r REV] [PATHS]` | Move each hunk into the commit below that wrote the lines it replaces |
| `butter rebase [-r REV \| -s REV \| -b REV] -d REV` | Move a commit, a commit and its descendants, or a branch onto another commit |
| `butter abandon [REV...]` | Drop commits; what's built on them goes onto their parents |
| `butter log [-n N \| --all] [--json]` | Show the commit graph: the latest 16 commits off the trunk, or every commit with `--all` |
| `butter op log [-n N]` | Show the operation log |
| `butter undo` | Undo the latest operation in this workspace; repeat to go further back |
| `butter redo` | Redo the latest undo in this workspace |
| `butter workspace add NAME [-r REV]` | Add a workspace for an agent or a task |
| `butter workspace list` | List workspaces |
| `butter workspace path [NAME]` | Print a workspace's directory |
| `butter workspace cd NAME` | Change to a workspace's directory (needs shell integration) |
| `butter workspace forget NAME [--delete]` | Remove a workspace, optionally deleting its directory |
| `butter peek NAME [--diff]` | Show what another workspace is changing |
| `butter agents [--json]` | Experimental: list every workspace's changed lines |
| `butter setup` | Set up your name and email, agent harnesses' hooks, shell integration, and sign-in key |
| `butter shell init SHELL` | Print shell integration and completions for bash, zsh, fish, or nu |
| `butter shell completions SHELL [--name NAME]` | Print only the completions, for packaging |
| `butter release create NAME [-r REV] -m MSG [--sign]` | Name a commit as a release, which never moves, optionally signed |
| `butter release list` / `show NAME` / `delete NAME` | List, show, or delete releases here |
| `butter large list [-r REV]` / `fetch [-r REV]` | List a commit's large files and their sizes, or download the ones that aren't here |
| `butter verify` | Check that every object is intact and nothing is missing |
| `butter gc [--keep N]` | Forget all but the last N operations (at most 1,024), and delete what nothing refers to |
| `butter timeline [-r REV] [--diff \| --json]` | Show the prompts, tool calls, replies, and edits behind a change; `--diff` shows what each edit changed |
| `butter note TEXT` / `butter mark LABEL` | Add a summary or a marker to the timeline |
| `butter hook setup HARNESS` | Print how to record Claude Code, Codex, OpenCode, or Pi sessions |

Common commands have short names:

| Short | Command |
| --- | --- |
| `s` | `status` |
| `d`, `desc` | `describe` |
| `n` | `new` |
| `e` | `edit` |
| `sq` | `squash` |
| `abs` | `absorb` |
| `a` | `abandon` |
| `u` | `undo` |
| `U` | `redo` |
| `w` | `workspace` |
| `p` | `peek` |
| `tl` | `timeline` |
| `tag`, `rel` | `release` |

### Workspaces

A workspace is a separate directory with its own working-copy commit, so
several agents and people can work at once without disturbing each other.
`butter workspace add NAME` creates a new workspace in
`~/.butter/workspaces/<repository>-<id>/NAME`.

No command changes another workspace's working copy. If you rewrite a commit
another workspace builds on, that workspace stays on the old version until it
moves itself. Undo and redo only affect the workspace you run them in.

`butter setup` adds the shell integration that makes `butter w cd NAME` work,
for the shells you choose. To add it yourself instead:

```sh
eval "$(butter shell init zsh)"     # zsh; use bash for bash
butter shell init fish | source     # fish
```

For nushell, save `butter shell init nu` to a file and `source` it from your
config.

Every command takes `-R PATH` to work on the repository containing `PATH`
instead of the current directory.

### Agent timelines

butter records what agents do in each revision's timeline: your prompts, their
tool calls (without the output), their replies, and the edits in between.
`butter setup` adds the hooks for you. Or run `butter hook setup
claude-code` (or `codex`, `opencode`, `pi`) and add
what it prints to that tool's configuration. `butter timeline` shows the
timeline (go figure) of a revision. Secrets found in them, such as API keys,
are shown as `[auto-redacted: <rule>]`, and `butter push` sends timelines with
those secrets already redacted.

### Reviews

`butter review` signs a review of a commit, and `butter log` shows who
reviewed it. Signing needs proof that a person, not an agent, approved it:

- **A security key** or the Mac's Secure Enclave: set
  `[review] key = "~/.ssh/id_ed25519_sk"` in your global config.
- **Your system password** on Linux: enable the system signer (on NixOS,
  `programs.butter.systemSigner = true` from this flake's
  `nixosModules.default`), then run `butter review --setup`.

The people whose reviews count are listed in `/etc/butter/butter.toml`,
which only root can change. `butter trust add <agent>` lets an agent's work
skip review. See `docs/design.md` for the details.

### Moving between Git and butter

`butter import git` creates a butter repository from the Git repository
it's run in: branches become bookmarks, tags become releases, and changes
Git hasn't committed land in the working copy. `butter export git` goes
the other way, writing bookmarks as branches and releases as tags. Both
need `git` installed, and both are one way: nothing keeps the two in sync.

An export is lossy. Git has no change IDs, timelines, reviews, or trust
grants, commits no bookmark or release leads to are left out, and Git's
branches and tags of the same names are replaced. Once either finishes, it
asks whether to delete the old `.git` or `.butter`; the answer defaults to
no.

### Bookmarks and sync

Bookmarks name commits: `butter bookmark set main` points `main` at the
working copy, and `main` works anywhere a revision does.

The trunk is where the project's work lands: the first of `main`, `master`,
and `trunk` on `origin`, `upstream`, or another remote, and `trunk` names it
as a revision. `butter log` leaves out the trunk's history, showing the trunk
and the commits your work branches off it, and draws published commits, the
ones a remote's bookmark is on or built on, as `◆`. To choose another trunk,
set it in `.butter.toml`:

```toml
[revisions]
trunk = "main@github"
```

butter syncs with hosts that implement [docs/protocol.md](docs/protocol.md):

```sh
butter clone https://toasty.sh/essam/project   # a new copy, on the host's default bookmark
butter remote add origin https://toasty.sh/essam/project
butter fetch            # updates main@origin, and main if it was on the same commit
butter push -b main     # sends main, its reviews, and redacted timelines
butter push --force -b main  # replaces main there, dropping commits yours lacks
butter push --release v1.0   # sends a release, once its commit is on the host
```

Every commit you push needs changes and a description; `butter push` lists any
that don't have them and sends nothing.

Pushing signs in with an SSH key. Without one configured, butter uses
`~/.ssh/id_ed25519` if your SSH agent holds it, else the agent's only key,
else the `~/.ssh/id_ed25519` file; `butter remote key` shows which. To
choose, set it in `~/.config/butter/butter.toml`:

```toml
[sync]
# A key file, the public key itself as a password manager shows it, or the
# SHA256: fingerprint of a key in the agent.
key = "SHA256:hlQd..."
# The agent to ask, if not $SSH_AUTH_SOCK, such as 1Password's.
agent = "~/.1password/agent.sock"
# A signer that takes ssh-keygen's arguments, such as 1Password's.
program = "/opt/1Password/op-ssh-sign"
```

Only the global config can set `agent` and `program`. A signer such as
`op-ssh-sign` talks to its app, not to the agent, but a key named by its
fingerprint, or chosen by default, is still looked up in the agent; give
the key's text, or set `agent`, too.

Fetching moves your own bookmark along with the remote's if both were on the
same commit: `main` follows `main@origin`. A bookmark that was anywhere else
stays where it is, as does one the remote deleted, and working copies never
move. `butter undo` moves them back.

Once a change is reviewed, the next push deletes its timeline from the host;
your machine keeps its copy.

## Development

| Task | Command |
| --- | --- |
| Run the CLI from source | `cargo run -p butter-cli -- ARGS` |
| Test | `cargo test --workspace` |
| Lint | `cargo clippy --workspace --all-targets -- --deny warnings` |
| Format | `cargo fmt --all` |

### With Nix

The repository includes a Nix flake for Linux (x86_64, aarch64) and Apple
silicon Macs. It provides the toolchain, mold, and these commands, which work
from any directory in the checkout:

| Command | Action |
| --- | --- |
| `nix run . -- ARGS` | Build and run the packaged `butter` |
| `nix build` | Build the package into `./result` and run its tests |
| `nix run .#dev -- ARGS` | Build `butter` from source and run it; use `-R PATH` to point it at a test repository |
| `nix run .#build -- ARGS` | `cargo build --release` |
| `nix run .#test -- ARGS` | `cargo test`, passing extra arguments such as a test filter |
| `nix run .#lint` | Clippy with warnings as errors |
| `nix run .#fmt` | Format Rust and Nix files |
| `nix run .#fmt-check` | Check formatting without changing files |
| `nix run .#check` | `fmt-check`, `lint`, and `test` |
| `nix flake check` | Build, test, lint, and check formatting in the Nix sandbox |
| `nix develop` | Enter a shell with the toolchain |

With [direnv](https://direnv.net) and
[nix-direnv](https://github.com/nix-community/nix-direnv), run `direnv allow`
once in the checkout to load the shell automatically.

### Linking with mold

Without Nix, install mold and add this to your environment on Linux:

```sh
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
```

Use `AARCH64` in the variable name on ARM.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.
