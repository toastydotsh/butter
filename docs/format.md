# Object format

Status: draft, format version 1. This describes how butter encodes and
stores objects, so other implementations, such as a sync server, can read and
write them. `crates/butter-store` is the reference implementation.

## Object IDs

An object ID is the 32-byte BLAKE3 hash of:

```text
<kind name> 0x00 <body>
```

The kind names are `blob`, `tree`, `commit`, `view`, and `operation`.
Including the kind means two objects of different kinds never share an ID.

Object IDs are written as 64 lowercase hex digits. The all-zero ID names the
virtual root commit, which has no stored object.

## Change IDs

A change ID is 16 random bytes. It is written as 32 characters where each hex
digit `0` to `f` becomes a letter from `z` to `k`. For example, hex `0f`
becomes `zk`. The all-zero change ID belongs to the root commit.

## Encoding rules

- Lengths and counts are unsigned LEB128 varints, minimally encoded and at
  most 10 bytes.
- Other integers are big-endian and fixed width: `i16` is 2 bytes, `i64` is
  8 bytes.
- Byte strings are a varint length followed by the bytes. Strings are byte
  strings that must be valid UTF-8.
- IDs are their raw bytes with no length prefix.
- Every body starts with a format version byte, currently `1`.
- A body has exactly one valid encoding. Readers reject anything else,
  including trailing bytes.

## Bodies

A blob's body is the file's contents, or a symlink's target. It has no
version byte.

A **tree** body:

```text
version: u8 = 1
count: varint
count times:
  kind: u8      1 file, 2 executable file, 3 symlink, 4 tree,
                5 large file, 6 large executable file
  name: bytes
  id: 32 bytes
  for kinds 5 and 6 only:
    size: varint      the contents' length in bytes
    sha256: 32 bytes  SHA-256 of the contents
```

A large file's contents aren't a blob in the store: they're kept apart,
uncompressed, and never in a pack. Its entry's ID is the blob ID its
contents would have, so contents are checked by hashing them as a blob's
body. The size lets a client know what a download costs before it starts,
and the SHA-256, of the contents alone, is what Git LFS names a file by, so
a large file converts to a Git LFS pointer without its contents. A reader
checks all three against contents it receives.
`spec/vectors/large-files.json` has an example.

In the store, each large file's contents are at `large/xx/rest`, named like
objects, beside a record `large/xx/rest.meta` holding their size, SHA-256,
and the file's device, inode, ctime, and mtime when they were written. While
those still match, the contents are as they were checked, and aren't read
again to make an entry or before a checkout. The record is a cache: without
one that matches, the contents are read, checked, and recorded again.

A path through a commit's trees, from its root tree to a file, has at most
128 components; readers reject history with a deeper path.

Entries are sorted by name, compared as bytes, with no duplicates. A tree
entry may not point to the empty tree, since empty directories aren't
tracked. A name must
be 1 to 255 bytes, must not be `.` or `..`, must not contain `/` or NUL, and
must not match `.butter`, `.git`, or `.jj`. A name matches if it's equal
ignoring ASCII case after removing the code points HFS+ ignores: U+200C to
U+200F, U+202A to U+202E, U+206A to U+206F, and U+FEFF.

A **commit** body:

```text
version: u8 = 1
tree: 32 bytes
parent count: varint, at least 1
parents: 32 bytes each
change id: 16 bytes
author: signature
committer: signature
description: string
```

A commit whose only parent is the all-zero ID starts from the root commit.
Readers reject a commit that:

- has no parents, or lists a parent twice;
- has the all-zero ID as one of several parents;
- has the all-zero ID as its tree or change ID.

Names, emails, and descriptions are any valid UTF-8, including line breaks;
readers escape them when showing them.

The empty tree, the body `01 00`, has the ID
`599736c95e2824868c9be9d4a0c2edb622269c5d0225e6ec6dbaa8e2b4f191d1`. No stored tree refers to it, but a commit
with no files has it as its tree.

A signature is:

```text
name: string
email: string
time: i64     milliseconds since the Unix epoch
tz offset: i16  minutes east of UTC
```

A **view** body records the repository state after an operation:

```text
version: u8 = 1
head count: varint
heads: 32-byte commit IDs, sorted, no duplicates
workspace count: varint
workspace count times, sorted by name:
  name: string
  working-copy commit: 32 bytes
  path: bytes     the workspace's directory; empty for the default workspace
  agent marker: u8  0 none, 1 followed by an agent
```

An agent is four strings: name, model, harness, and the harness's session
ID.

A view with bookmarks has version `3`, and after the workspaces:

```text
bookmark count: varint
bookmark count times, sorted by name:
  name: string        a bookmark name as protocol.md defines it
  commit: 32 bytes    never the all-zero ID
remote count: varint
remote count times, sorted by name:
  remote: string      named like a workspace
  bookmark count: varint, at least 1, then bookmarks as above
```

A view without bookmarks is still written as version 1, and a version 3
view has at least one bookmark. Bookmarked commits stay visible. Views never
leave a machine; this is for readers of a local repository.

An **operation** body:

```text
version: u8 = 1
parent count: varint
parents: 32-byte operation IDs
view: 32 bytes
time: i64, tz offset: i16
user: string
host: string
workspace: string   the workspace the operation ran in
description: string
revert marker: u8   0 none,
                    1 an undo, followed by the 32-byte ID of the undone operation,
                    2 a redo, followed by the 32-byte ID of the undo it reverses
```

## Storage

An object is stored as a zstd frame that decompresses to one kind byte
followed by the body. The kind bytes are 1 blob, 2 tree, 3 commit, 4 view,
and 5 operation.

Objects live at `.butter/store/objects/<first two hex digits>/<other 62>`.
Readers check that the decompressed contents hash to the object's ID.

New objects are written to `.butter/store/tmp/`, made durable, and then
renamed into `objects/`, so a file in `objects/` is always complete.

### Local packs

A fetch that brings many objects stores them together instead, in a local
pack: two files, `.butter/store/packs/<name>.pack` and `<name>.idx`. An
object may be in `objects/`, in a pack, or both; a reader looks in both, and
prefers the file in `objects/`. Packs never travel: the sync protocol's packs
are a different format.

A `.pack` file is:

```text
magic: 8 bytes        "BTRLPCK" followed by 0x01
chunks, one after another, each a zstd frame
```

A chunk decompresses to objects one after another, each one kind byte
followed by the body, as in an object's own file. Every object in a chunk
has the same kind, so a reader that only wants an object's kind reads the
chunk's first byte. A writer groups objects by kind, in the order they
arrived, into chunks of about 4 MiB before compression, so versions of a
file that arrive together compress together;
an object larger than that has a chunk to itself. Objects of 1 GiB or more
aren't packed.

An `.idx` file is:

```text
magic: 8 bytes        "BTRLIDX" followed by 0x01
count: u64            how many objects the pack holds
fanout: 256 times u64 fanout[b] is how many objects have a first ID byte of
                      b or less
count times, sorted by ID:
  id: 32 bytes
  chunk offset: u64   where the object's chunk starts in the .pack file
  chunk length: u32   the chunk's compressed length
  offset: u32         where the object starts in the decompressed chunk
  length: u32         its length there, kind byte included
checksum: 32 bytes    the BLAKE3 hash of every byte before it
```

Integers are big-endian. A reader finds an object by its ID's first byte in
the fanout, searches that range, decompresses the chunk, and checks that the
contents hash to the ID, as for any stored object.

A pack is written in `.butter/store/tmp/`, made durable, and renamed into
`packs/`, the `.pack` file first: a pack is found by its index, so a `.pack`
without an `.idx` is ignored, and deleted once it's an hour old. Packs are
never changed. Deleting an object from one writes a new pack without it,
then deletes the old index and the old pack.

## Timelines

Timelines aren't objects. Each change's timeline is a journal file,
`.butter/timelines/<change ID>`, so an event can be redacted by rewriting the
file and a timeline dropped by deleting it. The directory is mode 0700 and
each file 0600.

A journal is a sequence of records:

```text
length: u32, big-endian   the length of the event
checksum: 16 bytes        the start of the event's BLAKE3 hash
event: length bytes
```

Readers stop at the first record that's incomplete or whose checksum doesn't
match. An event is:

```text
version: u8 = 2
time: i64, tz offset: i16
actor: u8           1 a person, followed by name and email strings
                    2 an agent, followed by an agent
kind: u8, then:
  1 prompt          text: string
  2 reply           text: string
  3 tool call       tool: string, input: string (JSON)
  4 edit            before tree: 32 bytes, after tree: 32 bytes
  5 marker          label: string
  6 summary         text: string
  7 redaction       event: u64, statement: string
  8 unredaction     event: u64, statement: string
finding count: u64
finding count times:
  rule: string
  start: u64
  end: u64
```

Here `u64` is 8 bytes, big-endian, unlike lengths, which are varints.

An event's **text** is a prompt's, reply's, or summary's text, a tool call's
input, or a marker's label; other kinds have none. Findings are secrets the
scanner found in the text, as byte ranges with `start <= end <= text length`.
Readers reject events whose findings fall outside the text. Version 1 events,
from before findings, have no finding count and decode with none.

Redaction and unredaction events record a reviewer's signed statement about
the event at position `event` in the same timeline, counting from zero. The
statement is the text below followed by an SSH signature, in the namespace
`butter-redact` or `butter-unredact`:

```text
butter redaction v1
change <change ID letters>
event <position>
reviewer <name>
time <milliseconds since the Unix epoch>
```

```text
butter unredaction v1
change <change ID letters>
event <position>
rule <rule ID>
hash <64 lowercase hex digits>
reviewer <name>
time <milliseconds since the Unix epoch>
```

A redacted event's text is replaced by `[redacted]`, and a redacted tool
call's tool name too. An unredaction's `hash` is the BLAKE3 hash, in
derive-key mode with the context `butter 2026 unredaction v1`, of the bytes
the finding matched in the event's text as stored: for a tool call, the raw
bytes of its JSON input, escapes included; the finding is shown again only where its rule matches
text with that hash. Both count only if signed by a trusted reviewer.

## Removals

A reviewer can delete a file's contents, a blob, that only timeline edit
events refer to. Each removal is a file in `.butter/removed/<blob ID>`, the
ID in lowercase hex, holding a statement and an SSH signature in the
namespace `butter-remove`, joined as for reviews below:

```text
butter removal v1
repository <the repository's ID, from .butter/repo_id>
object <blob ID, 64 lowercase hex digits>
reviewer <name>
time <milliseconds since the Unix epoch>
```

A removal only explains why a blob is missing: a blob that's present is
always used. It counts only if signed by a trusted reviewer for this
repository and this blob, and only while no visible commit holds the blob:
a blob a visible commit needs is damage when it's missing, whatever any
record says, and so is a blob missing without a record that counts.
Removals are local and never pushed.

## Release records

A release names a commit for good. Each is a file in
`.butter/releases/<hash>`, where `<hash>` is the BLAKE3 hash, in derive-key
mode with the context `butter 2026 release name v1`, of the release's name,
in lowercase hex. The file is the record below, optionally followed by an
SSH signature over it in the namespace `butter-release`, joined as for
reviews:

```text
butter release v1
name <release name>
commit <commit ID, 64 lowercase hex digits>
author <name>
email <email>
time <milliseconds since the Unix epoch>
message <the message as a JSON string>
```

A release's name follows the rules for bookmark names, doesn't start with
`butter-upload/`, and isn't all hexadecimal digits or all letters from `k`
to `z`, so it never reads as a commit or change ID. The commit isn't the
root commit, and the time is in its shortest decimal form. The message is
at most 16 KiB, written as JSON writes a string, with `\"`, `\\`, `\b`,
`\t`, `\n`, `\f`, `\r`, and `\u00xx` in lowercase hex for other characters
below 0x20, and every other character, `/`, `<`, `>`, `&`, and U+2028
included, as it is, so a record has one form; `spec/vectors/releases.json`
has examples. The record is at most 32 KiB and the file at most 64 KiB.
Names and emails can't hold line breaks. A signature counts only if it's a
trusted reviewer's. A signature binds the record, not the repository or
when it was made: a record signed once verifies anywhere its commit is.

## Review attestations

Each review is a file in `.butter/reviews/<changes>/<hash>`, where `<changes>`
is the changes ID below in lowercase hex and `<hash>` is the BLAKE3 hash of
the file in hex. A file is written once and never changes.

The file is a payload followed by an SSH signature over it, as made by
`ssh-keygen -Y sign -n butter-review`:

```text
butter review v1
change <change ID letters>
changes <changes ID, 64 lowercase hex digits>
base <first parent's tree ID, 64 lowercase hex digits>
commit <commit ID, 64 lowercase hex digits>
reviewer <name>
email <email>
time <milliseconds since the Unix epoch>
-----BEGIN SSH SIGNATURE-----
...
-----END SSH SIGNATURE-----
```

A statement and its signature are joined by putting the SSH signature, as
`ssh-keygen -Y sign` armors it, right after the statement's last newline,
followed by one newline.

Every payload line ends with a newline, and the payload is exactly those
lines in that order, with numbers in their shortest form, so one review has
exactly one signed form. Names and emails can't contain line breaks.

The changes ID is a BLAKE3 hash in derive-key mode, with the context
`butter 2026 review changes v1`, over the commit's changes to its first
parent's tree (the empty tree for a commit on the root), sorted by path. For
each changed file it hashes:

- The path's length as a u64, then the path.
- For the file before and after: `0` if it doesn't exist, or `1`, the entry
  kind byte, and the 32-byte object ID.

A review counts for a commit when:

- its signature verifies against a trusted reviewer key, and the signature's
  algorithm matches the key's;
- for a security key (`sk-ssh-ed25519` or `sk-ecdsa-sha2-nistp256`), its
  application starts with `ssh:` and the signature's flags byte has the
  user-presence bit (`0x01`) set; for a reviewer marked
  `signer = "system-password"` in the root-owned system config, the key is a
  plain `ssh-ed25519` key and has no flags;
- the payload's change ID and changes ID both match the commit.

If the commit's first parent's tree differs from `base`, the review counts
but is shown as made before a rebase.
