# Sync protocol

Status: draft, protocol version 1. This is everything a host needs to sync
with butter: what it must accept and what it must return. How a host stores
repositories, builds packs, or checks permissions inside is up to it. A host
built from this document and [format.md](format.md) alone should work with
the butter client; where it doesn't, this document is wrong and should be
fixed. The test vectors in [`spec/vectors/`](../spec/vectors/) give exact
bytes for the encodings described here.

The words MUST, MUST NOT, SHOULD, and MAY are used as in RFC 2119.

## Overview

A host keeps repositories. Each has:

- **Objects**: blobs, trees, and commits, as in format.md. Views and
  operations never leave a machine; they never appear in this protocol.
- **Bookmarks**: names pointing to commits, such as `main`.
- **Reviews**: signed review attestations, as in format.md.
- **Timelines**: what produced each change, uploaded in segments as changes
  are pushed, fetched only when someone asks, and deleted once the change is
  reviewed.

A client pushes bookmarks, sending the commits they point to and what goes
with them, and fetches bookmarks, receiving the same, except timelines.

### Published

An object is **published** in a repository when it's reachable from one of
the repository's bookmarks: the commit a bookmark points to, its parents,
their parents, and so on, and every commit's tree, every tree's entries, and
so on down. A change is published when a published commit has its change ID.

Everything a host sends or accepts is decided by what's published, never by
what it happens to have stored. Objects a host stores for another
repository, for a deleted bookmark, or from a failed push MUST NOT be
readable, usable in a push, or detectable through this repository.

## Conventions

### Transport

A repository is named by a base URL such as
`https://toasty.sh/essam/project`. Every endpoint is the base URL followed by
the endpoint path, such as `https://toasty.sh/essam/project/butter/v1/info`.

- Clients MUST refuse `http://` URLs, except when the host name is
  `localhost`, `127.0.0.1`, or `[::1]` and every address it resolves to is a
  loopback address. That exception exists for testing.
- A base URL has no user information, query, or fragment, and its path has
  no `%`, no empty, `.`, or `..` segments, and no trailing slash. Clients
  MUST refuse one that doesn't meet these rules, so a repository has one
  spelling and proxies can't rewrite it.
- Clients MUST NOT follow redirects, and report one as an error, so
  credentials never reach another host.
- Requests and responses MUST NOT use `Content-Encoding`. Packs carry their
  own compression.
- Hosts SHOULD support HTTP/1.1 and HTTP/2.

### JSON

Requests and responses with a JSON body use `Content-Type: application/json`
and UTF-8. Both sides MUST:

- match keys case-sensitively;
- reject duplicate keys, invalid UTF-8, a byte order mark, and anything after
  the top-level value;
- write integers without a fraction or exponent;
- treat a required field that's missing as an error, distinct from `null`;
- ignore unknown fields, so later versions can add them.

A JSON request body is at most 1 MiB; a host returns 413 `too_large` for a
larger one.

### IDs

Object IDs are 64 lowercase hex digits. Change IDs are the 32 letters from
`k` to `z` described in format.md. Both sides MUST reject any other form,
including uppercase hex, and MUST reject the all-zero object ID wherever a
commit is expected, since the root commit isn't an object.

### Showing text

Bookmark names, user names, error messages, and timeline text all come from
other people. Clients MUST escape control characters, and SHOULD escape
invisible and direction-changing characters, before printing them.

## Errors

A failed request returns a 4xx or 5xx status and a JSON body:

```json
{"error": {"code": "stale_bookmark", "message": "main moved since you fetched", "bookmarks": {"main": "3f2a..."}}}
```

`message` is for people. Clients act on `code` and the structured fields:

| Status | Code | Meaning |
| --- | --- | --- |
| 400 | `bad_request` | The request is malformed. |
| 400 | `bad_pack` | A pack failed validation; `message` says which check. |
| 401 | `unauthenticated` | The request needs a session, or its session isn't valid. |
| 403 | `forbidden` | The user may read this repository but not do this. |
| 403 | `protected_bookmark` | The host's policy forbids this bookmark update. |
| 404 | `not_found` | It doesn't exist, isn't published, or the user may not read the repository. |
| 409 | `stale_bookmark` | A bookmark's `old` value doesn't match. `bookmarks` maps each requested name to its current target or `null`. |
| 409 | `missing_objects` | The push refers to objects or large files that are neither in it nor published. `missing` lists up to 100 of their IDs, of either. |
| 409 | `not_reviewed` | The change has no review by a reviewer the host trusts. |
| 413 | `too_large` | A limit was exceeded. |
| 429 | `rate_limited` | Try again later; a `Retry-After` header SHOULD say when. |
| 5xx | `internal` | The host failed. |

A 401 response MUST include `WWW-Authenticate: Butter-Session`.

When several errors apply, `unauthenticated`, `not_found`, and `forbidden`
come first, in that order. After those a host returns whichever error it
finds first; it may report `stale_bookmark` or `protected_bookmark` before
reading a whole pack. Clients don't rely on any other order.

### Not revealing repositories

A request without a session to a repository that isn't public, or that
doesn't exist, gets 401 `unauthenticated` either way. A request with a
session to a repository the user may not read, or that doesn't exist, gets
404 `not_found` either way. `info` and `auth/challenge` answer the same for
every path.

## Info

`GET /butter/v1/info`, no session needed:

```json
{
  "protocol": 1,
  "limits": {
    "max_object_bytes": 67108864,
    "max_push_bytes": 2147483648,
    "max_pack_objects": 10000000,
    "max_timeline_bytes": 16777216
  }
}
```

These fields are required. A client MUST stop if `protocol` isn't `1`. The
limits are what the host accepts in a push; a client MUST NOT send more.
The values above are the least a host SHOULD accept. A host answers the same
for every repository path, existing or not.

One more field is optional:

```json
{"features": ["releases", "large-files", "sync", "stripes", "timeline-deletion"]}
```

`features` lists the optional parts of this protocol the host supports,
each 1 to 64 bytes of `a`-`z`, `0`-`9`, and `-`, at most 64 of them, each
listed once. A client uses a feature's endpoints only if it's listed, and
ignores names it doesn't know, so features can be added without a new
protocol version. A client that reads the list rejects one that breaks
these rules.

A client applies its own limits to what it receives, whatever `info` says,
since a hostile host chooses those values.

## Authentication

Reading a public repository needs no session; everything else does. A client
gets a session by signing a challenge with an SSH key. Hosts link public keys
to users, as Git hosts do for SSH.

### Challenge

`POST /butter/v1/auth/challenge`:

```json
{"key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDsA..."}
```

`key` is the key type, one space, and the standard base64 (with padding) of
the key blob, as in an OpenSSH public key line without a comment. The
response:

```json
{"challenge": "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ", "expires_in": 60}
```

`challenge` is 43 characters of unpadded base64url, encoding 32 bytes. It's
opaque to the client: a host MAY make it random and remember it, or derive it
statelessly, such as with an HMAC over the key, repository, and expiry. A
client MUST check that it's 43 characters from `A`-`Z`, `a`-`z`, `0`-`9`,
`-`, and `_` before signing anything with it.

The host answers the same whether or not it knows the key or the repository,
and MUST rate-limit this endpoint.

### Statement

The client signs this statement, each line ending in a newline (`0x0a`),
with nothing before or after:

```text
butter host auth v1
host <origin>
repository <path>
challenge <challenge>
key <fingerprint>
time <time>
```

- `origin` is the base URL's origin, serialized as the WHATWG URL standard
  does: the lowercase scheme, `://`, the host in lowercase ASCII (IDNs as
  punycode, IPv6 in brackets), and `:port` only if the port isn't the
  scheme's default. For example `https://toasty.sh` or
  `http://localhost:8080`.
- `path` is the base URL's path exactly as the client sent it in requests,
  percent-encoding included, without a trailing slash, such as
  `/essam/project`.
- `fingerprint` is `SHA256:` followed by the unpadded standard base64 of the
  SHA-256 hash of the key blob, as `ssh-keygen -l` prints it.
- `time` is the client's clock, in milliseconds since the Unix epoch, in
  decimal with no sign or leading zeros. It's informational; freshness comes
  from the challenge.

The signature is an SSH signature as defined in OpenSSH's `PROTOCOL.sshsig`,
in the namespace `butter-host-auth`, over exactly the statement's bytes,
with a hash algorithm of `sha512` or `sha256`, armored as `ssh-keygen -Y
sign` writes it.

### Session

`POST /butter/v1/auth/session`:

```json
{"key": "ssh-ed25519 AAAA...", "statement": "butter host auth v1\nhost ...", "signature": "-----BEGIN SSH SIGNATURE-----\n..."}
```

The host MUST check all of the following, and answer every failure with the
same 401 `unauthenticated`:

- the statement is exactly the six lines above, in order;
- `host` equals the origin the host is configured to serve at. The host MUST
  NOT derive it from request headers such as `Host` or `X-Forwarded-Host`,
  or a malicious host could relay a statement made for it;
- `repository` equals, byte for byte, the path this request was sent to with
  `/butter/v1/auth/session` removed from its end. It's compared as a string,
  whether or not a repository is there, so the answer doesn't reveal which
  repositories exist;
- `challenge` is one the host issued for this key and path, unexpired and
  unused, and the host marks it used;
- `key` in the statement is the fingerprint of `key` in the request;
- the signature is valid over the statement's bytes, in the namespace
  `butter-host-auth`, by `key`. The public key embedded in the signature MUST
  be byte-for-byte the same key; verifying against the embedded key alone is
  a classic mistake;
- the key's type is `ssh-ed25519`, `sk-ssh-ed25519@openssh.com`,
  `ecdsa-sha2-nistp256`, or `sk-ecdsa-sha2-nistp256@openssh.com`. A host MAY
  also accept `ssh-mldsa44-ed25519`, and MUST NOT accept RSA or DSA keys;
- the key belongs to a user of the host.

It checks the signature before looking up the key, so timing doesn't reveal
which keys it knows. A security key's user-presence flag isn't required:
authentication says who is pushing, not that a person approved it, which
reviews prove separately.

The response, for any registered key with a valid signature, whether or not
its user may read the repository:

```json
{"token": "c2Vzc2lvbi10b2tlbi1leGFtcGxl", "expires_in": 600, "user": "essam"}
```

- The token is opaque, from at least 32 random bytes, and valid only for
  requests under the path it was issued for, for at most `expires_in`
  seconds, at most 3600. A token sent to another path gets 401
  `unauthenticated`. A host SHOULD store only a hash of it, and SHOULD also
  end its sessions when a repository is renamed or deleted, so a new
  repository at the same path doesn't inherit them.
- Requests send it as `Authorization: Butter-Session <token>`. A host MUST
  NOT accept sessions in cookies.
- A host checks the token, and the user's permission, when each request
  starts, so a long push isn't cut off when the token expires mid-upload.
- Removing a key from a user ends its sessions.

Clients keep the token in memory for one command and never write it to disk.
On a 401 a client gets a new session and retries once. Butter also gets one
before streaming a push within two minutes of the session's end, and gets
a new session at most once a minute.

### Signing in with a request

Optional, and for speed: a command that asks for a challenge, then a
session, then what it came for makes two round trips more than it needs.

A session's response MAY carry a challenge for the client's next sign-in:

```json
{"token": "...", "expires_in": 600, "user": "essam",
 "next_challenge": "Zk1uQ3J5cHRvR3JhcGhpY2FsbHlSYW5kb21CeXRlczEyMzQ", "next_expires_in": 604800}
```

`next_challenge` is a challenge like any other, for the same key and path,
that stays good for `next_expires_in` seconds, at most 30 days. It isn't a
secret: only a signature by the key makes it worth anything, and it signs in
once. A client MAY write it to disk, with the remote it came from, and MUST
check it as it checks any challenge.

A host that sends `next_challenge` MUST also accept a signed statement in
place of a session on every endpoint that takes one, in the request's
`Authorization` header:

```text
Authorization: Butter-Signed <unpadded base64url of {"key": ..., "statement": ..., "signature": ...}>
```

The JSON object is the body `auth/session` takes, and the host checks it
exactly as it does there, challenge and all. If any check fails it answers
401 `unauthenticated` and does nothing else. Otherwise it starts a session,
handles the request as one made with that session, and adds to its
response, whatever the response's status:

```text
Butter-Session: <token>
Butter-Session-Expires-In: 600
Butter-Session-User: essam
Butter-Next-Challenge: <challenge>
Butter-Next-Challenge-Expires-In: 604800
```

`Butter-Session-User` percent-encodes every byte of the name outside
`0x21`-`0x7E`, and `%`. The last two headers are optional, as
`next_challenge` is. A host rate-limits signed requests as it does
`auth/session`.

A host MAY give more than one challenge to keep, for a client that signs in
on several connections at once, as with [stripes](#stripes): up to 8, all
good for the same time. `Butter-Next-Challenge` then holds them separated
by commas, and a session's response lists them all in `next_challenges`,
with the first also in `next_challenge`:

```json
{"next_challenge": "Zk1u...", "next_challenges": ["Zk1u...", "b3Ro..."], "next_expires_in": 604800}
```

A client with a kept challenge MAY send its first request this way, and
uses the session from the response's headers for the rest of the command.
It forgets the challenge once it has sent it, keeps the next one if it got
one, and on a 401 signs in the usual way and sends the request again. It
doesn't sign in this way with a request whose body it streams.

A kept challenge makes a signature good for longer than a minute, so a
host SHOULD let a key hold only a few of them for a path, and a signed
statement is still only ever sent to the host it names.

## Bookmarks

`GET /butter/v1/bookmarks` returns every bookmark:

```json
{"bookmarks": {"main": "3f2a...", "feature/parser": "9b01..."}, "default": "main",
 "releases": "12-1797580000", "reviews": "40-1797581234"}
```

`default` is optional: the bookmark `butter clone` checks out, a valid
bookmark name. It may name a bookmark the repository doesn't have, and a
host MUST NOT name a `butter-upload/` bookmark; a client treats either as a
bookmark that isn't there and fails, asking for one with `-b`, as it does
when `default` is absent. A client rejects a `default` that isn't a valid
name.

`default_tree` is optional: the ID of the tree of the commit `default`
names, 64 lowercase hex digits. A clone gets that commit last, after
everything it is built on, and with this it can start writing the tree's
files as soon as it has them, while the rest arrives. A client that does
MUST check, once it has the commit, that this is its tree, and otherwise
keep none of what it wrote.

`releases` is optional, from a host with the `releases` feature: 1 to 64
printable ASCII bytes, without spaces, that change whenever the host's
releases do, including when one gains a signature. It means nothing else. A
client that listed the releases after last seeing this value, and has them,
MAY skip listing them while the host still sends the same value; one that
gets no value, or one that isn't as described, lists them as before.

`reviews` is optional, in the same form: it changes whenever the host stores
or removes a review of any change in the repository. A client that had
every review of the changes its remote bookmarks reached when it last saw
this value MAY send an empty `reviews_for` in its fetches while the host
still sends the same value, and skip a fetch that would ask for nothing
else. Reviews of commits a fetch brings come in its pack either way.

A bookmark name is 1 to 255 bytes from `A`-`Z`, `a`-`z`, `0`-`9`, `.`, `_`,
`-`, and `/`. It's split into components at `/`, and:

- no component is empty, so a name doesn't start or end with `/` or contain
  `//`;
- no component starts with `.` or `-`, or ends with `.` or `.lock`.

Names are case-sensitive: `Main` and `main` are different bookmarks, so a
host must not store them in a way that folds case. Both sides MUST reject
other names. A host refuses, with 413 `too_large`, a push that would give a
repository more than 100,000 bookmarks.

## Packs

A pack carries objects, reviews, and timeline segments. Its media type is
`application/x-butter-pack`.

### Compression

A pack is exactly one zstd frame (RFC 8878):

- with a window of at most 2^23 bytes when sent, and a receiver MUST reject
  a frame whose window is over 2^27 bytes. In a frame with the
  Single_Segment flag the window is the frame's content size, so the same
  limit applies to it;
- with no dictionary, no skippable frames, and nothing after the frame;
- whose declared content size, if any, is never trusted: a receiver counts
  decompressed bytes as they stream and stops at its limits.

### Contents

The frame decompresses to:

```text
magic: 8 bytes        "BTRPACK" followed by 0x01
entries, each starting with a type byte:
  1 object
  2 review
  3 timeline segment
  0 end, after which only the checksum follows
checksum: 32 bytes    the BLAKE3 hash of every decompressed byte before it,
                      from the magic through the end type byte
```

Varints are unsigned LEB128, minimally encoded, at most 10 bytes, as in
format.md. The checksum catches a truncated transfer, since an HTTP body can
end early after a `200`; it isn't a security feature, which object IDs and
TLS provide.

An **object** entry:

```text
kind: u8      1 blob, 2 tree, 3 commit
length: varint
body: length bytes, as in format.md
```

The object's ID isn't sent; the receiver computes it. Any other kind,
including 4 (view) and 5 (operation), MUST be rejected.

A **review** entry:

```text
length: varint, at most 65536
file: length bytes, a review attestation file as in format.md
```

A **timeline segment** entry:

```text
change id: 16 bytes
event count: varint, at least 1
event count times:
  length: varint, at least 1
  event: length bytes, an event as in format.md, version 2
```

### Order

Senders MUST put every object after the objects it refers to: blobs and
trees before the trees that contain them, a commit's tree and parents before
the commit. Reviews and timeline segments come after all objects.

### Validating a pack

A receiver MUST check all of the following, and reject the whole pack (with
`bad_pack`, for a host) if any fails, before acting on it:

- the compression rules above, the magic, the entry types, the end entry,
  the checksum, and that nothing follows it;
- every object body decodes under every rule in format.md, and is at most
  `max_object_bytes`, whatever its kind;
- every object a tree or commit refers to appears earlier in the pack or is
  already published, with the right kind: a tree entry of kind 4 refers to a
  tree, of kinds 1, 2, and 3 to a blob, and of kinds 5 and 6, large files,
  to nothing in a pack, as the large files section describes; a commit's
  tree to a tree, and its
  parents to commits or the all-zero root ID. A reference to an object later
  in the pack is `bad_pack`; one to an object that's neither in the pack nor
  published is `missing_objects`, with `missing` listing it;
- every path in every commit's tree, including subtrees already published,
  has at most 128 components, as format.md requires;
- no object appears twice, and no change has two segments;
- every object in the pack is reachable from what the pack is for: on push,
  from a bookmark's `new`; on fetch, from the `wants`. A pack with an object
  that isn't is rejected, so nothing unasked for gets stored;
- every review and segment is for a change of a commit reachable from what
  the pack is for, or already published;
- the counts and sizes are within the receiver's limits: objects within
  `max_pack_objects`, each segment's events within `max_timeline_bytes` in
  total, each event at most 1 MiB, at most 100 reviews per change, and at
  most 10,000 segments per pack. A client that receives more than 100
  reviews for a change keeps the first 100 and drops the rest, rather than
  rejecting the pack.

Receivers compute object IDs themselves and MUST NOT trust any ID a sender
implies. A receiver holds a pack's contents apart from published data
until the whole pack checks out, and discards them if it doesn't. Graph walks
MUST be iterative, so a deep history can't exhaust a stack.

## Reviews

A review is a file in the format format.md describes. A host MUST verify
each review it receives:

- the payload is well-formed and canonical as format.md describes;
- the signature is a valid SSH signature over the payload, in the namespace
  `butter-review`, by the key embedded in the signature, of one of the key
  types allowed for authentication.

Whether a reviewer is trusted is each reader's decision: clients check
reviews against their own trusted reviewers. A host:

- accepts reviews only by keys of its users who may push to the repository,
  or of reviewers it trusts, and only for published changes or changes in
  the push that sends them;
- stores at most one review per key and payload, at most 10 per key and
  change, and at most 100 per change, answering 413 `too_large` past those;
- serves at most 100 reviews per change, and serves each review as the exact
  bytes it first accepted.

## Fetch

`POST /butter/v1/fetch`, with a session unless the repository is public:

```json
{
  "wants": ["3f2a..."],
  "haves": ["77c0...", "1e9d..."],
  "reviews_for": ["zkmyqo..."]
}
```

All three fields are required; each may be empty.

- `wants`: at most 1,000 commit IDs, each the current target of a bookmark.
  Any other gets 404 `not_found`; a client that raced a bookmark update
  fetches the bookmarks and tries again.
- `haves`: at most 256 commit IDs the client has, such as the bookmarks it
  fetched last time. The host ignores any that isn't published.
- `reviews_for`: at most 10,000 change IDs whose reviews the client wants,
  so reviews made after a commit was fetched reach the client. The host
  ignores any that isn't published.

The response is `200` with `Content-Type: application/x-butter-pack`, holding:

- every object reachable from `wants` that isn't reachable from a published
  `have`, in the order above. A host MAY include objects the client has;
- every review the host has for a change of a commit in the pack, or listed
  in `reviews_for`.

A fetch pack never holds timeline segments; a client MUST reject one that
does. An empty pack is valid. A fetch pack has no total size limit, since a
repository can be large; it's streamed, and the client applies its own
limits to each entry and to the object count.

The client checks the pack as above, with "published" meaning "already in
the client's store", and checks that every object reachable from each want
is then in its store, before recording anything.

### Sync

Optional, and for speed: a fetch that lists the bookmarks and then asks for
what it lacks makes one round trip more than it needs. A host that serves
this lists `sync` in `info`'s `features`.

`POST /butter/v1/sync`, with a session unless the repository is public:

```json
{"haves": ["77c0...", "1e9d..."]}
```

`haves` is required and may be empty, and is what it is in a fetch. The
response is `200` with `Content-Type: application/x-butter-sync`, holding:

```text
length: 4 bytes, big-endian    how many bytes the bookmarks take
bookmarks                      the JSON object `GET bookmarks` answers with
pack                           to the end of the body
```

The pack is the one a fetch would get whose `wants` are the commits of
every bookmark listed that isn't a `butter-upload/` bookmark, with these
`haves` and no `reviews_for`. It's there even when it holds nothing. A
client checks the bookmarks as it checks `GET bookmarks`' answer and the
pack as it checks a fetch's, with those commits as its wants. To ask for
reviews of changes it already has, it still makes a fetch.

Unlike other features, a client MAY try `sync` without having seen it
listed, such as when it clones: a host without it answers 404 `not_found`,
as it does for any path it doesn't serve, and the client then gets the
bookmarks and fetches. A missing repository answers the same, which the
bookmarks request then reports.

### Stripes

Optional, and for speed: a new connection starts slowly, so an answer of a
few hundred kilobytes takes several round trips to arrive on one, and fewer
on several. A host that serves this lists `stripes` in `info`'s `features`.

A client MAY send one `sync` or `fetch` request on up to 8 connections at
once, the same on each but for a header:

```text
Butter-Stripe: 1/3
```

That is this request's number, from 1, and how many there are, at most 8.
The whole answer is what the host would send without the header. Its bytes
are cut into stripes of 16,384, the last one shorter, numbered from 0, and
request `k` of `n` is answered with `200` and, one after another, every
stripe whose number leaves `k - 1` when divided by `n`. Each response has a
header naming the whole answer, 1 to 64 printable ASCII bytes without
spaces:

```text
Butter-Answer: 9f2c41d07b6e8a35
```

Responses that name the same answer hold stripes of the same bytes. Each
request is authorized on its own, as any request is.

A client checks that every response is a `200` naming the same answer, and
reads the stripes in order. If the names differ, as when a push landed
between the requests, it asks again on one connection without the header. A
host that doesn't serve stripes ignores the header and answers each request
in whole, with no `Butter-Answer`: the client then reads one response and
drops the others. As with `sync`, a client MAY try this without having seen
the feature listed.

### What a client does with fetched bookmarks

A client records fetched bookmarks as the remote's bookmarks, such as
`main@origin`. When a remote bookmark moves, the client MAY move its own
bookmark of the same name along with it, only if that was on the commit the
remote bookmark was on before. It MUST NOT otherwise move or delete its own
bookmarks, or move any working copy, because of a fetch. It SHOULD say when a
remote bookmark moved to a commit that doesn't descend from where it was,
since a host can rewrite history.

## Push

`POST /butter/v1/push`, with a session. The body, with
`Content-Type: application/x-butter-push`, is:

```text
header length: u32, big-endian, at most 1 MiB
header: header length bytes of JSON
pack: the rest of the body
```

The pack is always present, and may be empty, such as for a push that only
deletes a bookmark. The header:

```json
{
  "bookmarks": [
    {"name": "main", "old": "3f2a...", "new": "8d4b..."},
    {"name": "old-feature", "old": "9b01...", "new": null},
    {"name": "new-feature", "old": null, "new": "51ce..."}
  ]
}
```

- `bookmarks` holds 1 to 1,000 updates, each naming a different bookmark.
- `old` and `new` are both required. `old` is what the client believes the
  bookmark points to, or `null` if it doesn't exist. `new` is the target, or
  `null` to delete it. They can't both be `null`.
- `force` is optional, a boolean, and `false` if absent. `true` says the
  person asked to replace the bookmark's history: `new` doesn't descend from
  `old`, and commits only `old` reaches are meant to be dropped. A client
  MUST NOT set it unless the person asked for that push to be forced, and
  leaves it out of updates that are fast-forwards, creations, or deletions.

The pack holds the objects reachable from each `new` that the host doesn't
have published, reviews for those commits' changes, and timeline segments.
A client normally sends what isn't reachable from the host's bookmarks as it
last fetched them, so a pack may repeat published objects.

The host MUST, in order:

1. Check the session, and that the user may push to the repository, before
   reading the body: 401 `unauthenticated` or 403 `forbidden`.
2. Check the header: 400 `bad_request` for a malformed one or a bad name.
3. Read the pack apart from published data, and validate it as above:
   `bad_pack` or `too_large`.
4. Check that everything reachable from each `new` is in the pack or
   published, and, with the `large-files` feature, that each large file in
   those commits' trees is published or uploaded to this repository: 409
   `missing_objects`. Then check that each of those large files' entries
   has the contents' size and SHA-256: 400 `bad_pack`.
5. Apply its policy: 403 `protected_bookmark`. A host MAY refuse an update
   that isn't a fast-forward and doesn't set `force`, and MAY limit which
   bookmarks can be forced and by whom. `force` asks; it never overrides
   the host's policy, step 7's check of `old`, or any other check.
6. Make the pack's objects, reviews, and segments durable.
7. In one atomic step: check that every bookmark's `old` still matches, that
   every `new`'s objects are still published or in this pack and its large
   files still published or uploaded, and update all bookmarks, or none:
   409 `stale_bookmark`, or 409 `missing_objects` for a large file whose
   upload expired since step 4. Large files the step publishes are kept
   from then on.
8. Respond.

If any step fails, nothing from the push becomes visible, and the host
discards what it read.

An update may have `old` equal to `new`. It moves nothing, but the push
still checks that the bookmark points there, and still validates and stores
the pack's reviews and segments. That's how a client sends a review or a
timeline segment for a commit that's already pushed. In step 7, if every
bookmark already points to its `new`, the push succeeds, so a client that
lost a response can retry.

A forced update still names the bookmark's current target as `old`, so it
replaces exactly what the client was told is there. A client learns that
from the host's bookmarks right before the push, and may not have the commit
itself. What only the old target reached is no longer published, unless
another bookmark or a release holds it.

The response lists every bookmark after the push:

```json
{"bookmarks": {"main": "8d4b...", "new-feature": "51ce..."}}
```

A push larger than `max_push_bytes` can't be sent in one request. The
butter client splits one:

1. It sends earlier parts as pushes that create temporary bookmarks named
   `butter-upload/<random>/<n>-<m>`, each pointing at a commit whose
   history that part completes.
2. It moves the real bookmarks in one push, with the last part and the
   reviews and segments that fit.
3. It deletes the temporary bookmarks in a push of their own, each with
   `old` set to the commit it was made for.
4. It sends any reviews and segments left in pushes with `old` equal to
   `new`.

A host treats `butter-upload/` bookmarks as ordinary bookmarks, but SHOULD
NOT run checks or notifications on them, and MAY hide them from people
browsing the repository. A client whose push is cut off, or finds a
bookmark moved, keeps the parts the host accepted and resumes from them in
its next push. One whose push the host refuses as `bad_pack`, `too_large`,
`forbidden`, `protected_bookmark`, or `missing_objects` deletes them.

### Timeline segments

A client uploads, for each pushed change it has a timeline for, the events
it hasn't uploaded to this host before, as one segment. It uploads nothing
for a change whose pushed commit has a review the client trusts, since that
timeline is to be deleted; with the `timeline-deletion` feature, it asks the
host to delete it instead, as below. Events are redacted
first: every finding is replaced by `[auto-redacted: <rule>]` in the text,
and the findings list is empty, so no secret and no secret's position leaves
the machine. A finding a reviewer unredacted keeps its text, and the segment
carries the signed unredaction event.

A host keeps every segment it accepts, append-only, labeled with the user
who uploaded it, and never replaces or removes one because of a later push;
removing text takes a redaction, and removing a reviewed change's timeline
takes a deletion. A host MUST keep the BLAKE3 hash of each segment's bytes as
uploaded, and drop a new segment with the same hash from the same user for
the same change, even after the stored copy has been redacted, scanned, or
deleted, so a retry can't bring removed text back. A host caps
each change's timeline, at no less than 1,000 segments and 64 MiB, and
answers 413 `too_large` past it.

A host MUST scan uploaded segments for secrets, with rules a client can't
turn off, and replace each finding with `[auto-redacted: <rule>]` before
storing or serving it. A finding stays only where the same segment has an
unredaction event that:

- has an `event` field pointing at the event with the finding, counting from
  the start of the segment;
- has a statement whose `change` line is the segment's change, whose `rule`
  line names a rule the host's scanner uses, or the client's rule of that
  name, and whose `hash` line is the hash, as format.md defines it, of the
  text the finding matched;
- has a signature that verifies against a reviewer the host trusts. Which
  reviewers a host trusts is its own policy.

The statement's own `event` line counts in the client's local timeline, so a
host doesn't compare it with the segment position. An unredaction only
applies within its own segment; a client that uploads the event again later
sends the unredaction again with it. A host rejects a segment whose
redaction or unredaction events point outside it. A host that redacts more
than a client is always safe.

Edit events refer to the trees before and after each edit. Those trees
aren't uploaded unless a pushed commit reaches them anyway, since they can
hold files an agent created and deleted, which nothing has scanned. A host
shows such edits by their tree IDs.

## Timelines

`GET /butter/v1/timelines/<change ID letters>`, with a session. A host MAY
also allow it without one for a public repository, but SHOULD NOT by
default, since prompts are more sensitive than code. The host answers 404
`not_found` for a change that isn't published or has no segments.

The response is `200` with `Content-Type: application/x-butter-timeline`:

```text
segment count: varint
segment count times:
  id: string             the host's name for the segment, 1 to 64 bytes of
                         A-Z, a-z, 0-9, - and _, never reused in the
                         repository, even if it's deleted and recreated,
                         since signed redactions name segments
  user: string           who uploaded it, as the host names them
  uploaded: i64          when, in milliseconds since the Unix epoch
  event count: varint
  event count times:
    length: varint
    event: length bytes  an event, version 2, with no findings
```

Segments are in the order the host accepted them. Clients check every event
as in a pack, apply their own size limits, and treat the text as untrusted.

### Deleting a reviewed timeline

Once a change is reviewed, its timeline has done its job, and prompts are
more sensitive than code, so it leaves the host. The client that pushed it
keeps its own copy.

`DELETE /butter/v1/timelines/<change ID letters>`, with a session, on a host
that lists the `timeline-deletion` feature. The host checks, in order:

1. That the user may push, with a person's session: 403 `forbidden`.
2. That the change is published: 404 `not_found`.
3. That a published commit of the change has a review by a reviewer the
   host trusts: 409 `not_reviewed`. Which reviewers a host trusts is its own
   policy, as for unredactions.

Then it removes every segment of the change, whoever uploaded it, for good,
and answers `200` with `{}`. It answers the same when the change has no
segments, so a client can retry. Afterwards the change's timeline answers
404 `not_found`, and the host keeps each removed segment's hash, as above.

A client sends the request after a push that published the change and its
review succeeds, for each pushed change whose commit has a review the client
trusts, unless it already deleted that change's timeline on this host and
has uploaded nothing for it since. A client that hasn't fetched the review
may still upload that change's events later; the next push by a client that
has the review deletes them again. A failed request leaves the timeline on
the host, and the client tries again on its next push.

### Redacting on the host

A reviewer removes an event's text from the host with
`POST /butter/v1/timelines/<change ID letters>/redact`, with a session:

```json
{"segment": "s1", "event": 3, "statement": "butter host redaction v1\n...", "signature": "-----BEGIN SSH SIGNATURE-----\n..."}
```

The statement, signed in the namespace `butter-host-redact`, which is
separate from local redactions' `butter-redact`, since those are uploaded
inside segments and so are public:

```text
butter host redaction v1
host <origin>
repository <path>
change <change ID letters>
segment <segment id>
event <position in the segment, from zero>
reviewer <name>
time <milliseconds since the Unix epoch>
```

The host checks that the session's user may push, that the statement matches
the request and this host and repository as for authentication, and that the
signature is valid by a key it trusts as a reviewer for this repository.
Then it replaces the event's text, and a tool call's name, with `[redacted]`,
for good, and adds a redaction event at the segment's end, so readers see
who removed something and when. That event's actor is a person whose name is
the statement's `reviewer` and whose email is empty, its time is the host's
clock in UTC, its `event` field is the segment position, and its statement
is the statement and signature, joined as format.md describes. The
response is `200` with `{}`. A repeated redaction of the same event succeeds
without changes.

## Releases

Optional: only for hosts that list `releases` in `info`'s `features`.

A release names a commit for good, with a message, who made it, and when,
and may be signed by a reviewer. Each is a record file as format.md
describes: the record, optionally followed by a signature. A host keeps
each release's file as sent, and a release's commit, with everything it
reaches, counts as published, as if a bookmark pointed at it, so a fetch
may want it.

`GET /butter/v1/releases`, with a session unless the repository is public,
returns every release, one per name:

```json
{"releases": ["butter release v1\nname v1.0\ncommit 3f2a...\n...", "..."]}
```

Like every JSON response, it's at most 64 MiB, and it lists at most 100,000
releases. A user who can't read the
repository gets 404 `not_found`. A client checks each record, ignores ones
that aren't valid, and checks signatures against its own trusted reviewers.

`POST /butter/v1/releases`, with a session, sends 1 to 1,000 releases:

```json
{"releases": ["butter release v1\nname v1.0\n..."]}
```

The host MUST, in order:

1. Check that the user may push: 403 `forbidden`.
2. Check the body: 400 `bad_request` if a file isn't a valid record, by
   format.md, followed by nothing or by one SSH signature that's valid over
   the record in the namespace `butter-release` by the key it holds, as for
   reviews, if two name the same release, or if it holds more than 1,000;
   413 `too_large` past 64 MiB.
3. Apply its policy. A host MAY require every release to be signed in the
   namespace `butter-release` by a reviewer it trusts, as it may for
   reviews: 403 `unsigned_release`.
4. Check that each release's commit is published through a bookmark other
   than a `butter-upload/` one, or another release: 409 `missing_objects`.
5. In one atomic step, for every release: if none of that name exists,
   keep it; if one with the same record exists, keep the existing file,
   unless this one is signed by a reviewer the host trusts and the existing
   one isn't, in which case keep this one; otherwise refuse them all with
   409 `release_exists`. A host that trusts no reviewers never replaces a
   file.
6. Answer `200` with `{}`.

The record of a kept release never changes; only one without a trusted
signature can gain one. Deleting a release is the host's administrators' decision,
outside this protocol.

## Large files

Optional: only for hosts that list `large-files` in `info`'s `features`. A
host without it rejects a push whose trees have large files, kinds 5 and 6,
with 400 `bad_pack`; the butter client doesn't send one.

A large file's contents are never in a pack. They're uploaded before the
push that refers to them, and downloaded when a client checks one out, so
a clone downloads only the large files it needs. A large file is published
when the tree of a published commit has an entry for it; a tree only a
timeline refers to may name one that was never uploaded. An entry has the
contents' ID, the blob ID: BLAKE3 of `blob`, a zero byte, and the contents;
their size; and their SHA-256, as format.md describes. A host MAY add
`"max_large_bytes": N` to `info`'s `limits`, the largest large file it
accepts; a client doesn't upload a larger one.

`POST /butter/v1/large/check`, with a session whose user may push (403
`forbidden` otherwise), asks which of up to 1,000 large files the host
lacks for this repository:

```json
{"ids": ["8c1f..."]}
```

The response is `200` with `{"missing": ["8c1f..."]}`, listing every asked
ID that's neither published in this repository nor uploaded to it. A host
MUST NOT reveal through this that it stores a large file for another
repository.

`PUT /butter/v1/large/<id>`, with a session, and the contents as the body
with `Content-Type: application/octet-stream`, uploads one. The body may be
chunked; a host MAY answer 413 `too_large` as soon as it has read more than
it allows. The host checks that the user may push (403 `forbidden`), and
hashes the whole body, refusing contents that don't hash to the ID (400
`bad_request`) or are larger than it allows (413 `too_large`). It keeps
their size and SHA-256 with them. Only then does it count the large file as
uploaded to this repository, even if it stores the same contents for
another, and answer `200` with `{}`; a repeat upload succeeds the same way.
A host keeps an upload for at least a day after the last check or upload
that named it, and for good once a push publishes it, so a check's answer
stays true until the push that follows it.

A push checks large files like objects, in steps 4 and 7: every large
file in the trees of the commits reachable from a `new` must be published,
or uploaded to this repository, or the push fails with 409
`missing_objects`, listing it. Each of those entries' size and SHA-256 must
be the contents', or the push fails with 400 `bad_pack`, so a published
entry always describes its contents. A client that gets `missing_objects`
listing only large files, such as uploads the host dropped, asks again
about every large file the push has, uploads the ones the host lacks, and
resends the push once.

`GET /butter/v1/large/<id>`, with a session unless the repository is
public, answers `200` with the contents as `application/octet-stream`,
with a `Content-Length`, or 404 `not_found` for a large file that isn't
published in this repository. A client sends `Accept` with
`application/octet-stream` among its types, reads at most one byte more
than the entry's size, and checks the contents against the entry's ID,
size, and SHA-256. Since it knows the sizes first, it can refuse a
download past its own limit before asking for anything.

Removing file contents, as butter's `remove-file` does, removes a large
file only from the client's store. A host keeps every large file it
published, including ones only an abandoned or rewritten commit refers to,
and no removal reaches them.

## Limits a client applies

Whatever a host advertises, the butter client accepts at most: 64 MiB per
object, 100 million objects per fetch, 16 MiB per segment, 1 MiB per event,
256 MiB per timeline response, 100,000 bookmarks, 100,000 releases, and 64
MiB for any JSON response.

## Test vectors

`spec/vectors/` holds JSON files with exact bytes, written by butter's
reference implementation and checked by its tests:

- `objects.json`: objects with their kind, body in hex, and ID.
- `invalid-objects.json`: bodies a receiver MUST reject, with the reason.
- `events.json`: timeline events with their encodings.
- `packs.json`: a pack, its decompressed bytes, and its entries, and packs a
  receiver MUST reject.
- `auth.json`: a key, a challenge, the statement, and a signature a host
  MUST accept, and variations it MUST refuse.
