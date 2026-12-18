//! The test vectors in `spec/vectors`, which other implementations, such as
//! a host, check themselves against. Run with `BUTTER_WRITE_VECTORS=1` to
//! write them; otherwise this checks they still match the code.

use std::path::PathBuf;

use butter_core::sync::auth::{self, Statement};
use butter_store::object::{EntryKind, LargeMeta, ObjectKind, StoredObject, TreeEntry};
use butter_store::pack::{self, Limits, PackWriter};
use butter_store::{
    Actor, Agent, ChangeId, Commit, Event, EventKind, Finding, ObjectId, Signature, Timestamp, Tree,
};
use serde_json::{Value, json};
use ssh_key::private::{Ed25519Keypair, PrivateKey};
use ssh_key::{HashAlg, LineEnding, SshSig};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors")
}

/// Writes or checks one vectors file.
fn check(name: &str, value: Value) {
    let path = vectors_dir().join(name);
    let text = serde_json::to_string_pretty(&value).unwrap() + "\n";
    if std::env::var_os("BUTTER_WRITE_VECTORS").is_some() {
        std::fs::create_dir_all(vectors_dir()).unwrap();
        std::fs::write(&path, text).unwrap();
    } else {
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            existing == text,
            "{} is out of date; run with BUTTER_WRITE_VECTORS=1",
            path.display()
        );
    }
}

const TIME: Timestamp = Timestamp {
    millis: 1_800_000_000_000,
    tz_offset_minutes: 120,
};

fn mohammad() -> Signature {
    Signature {
        name: "Mohammad".to_owned(),
        email: "mohammad@example.com".to_owned(),
        timestamp: TIME,
    }
}

fn id_of(kind: ObjectKind, body: &[u8]) -> ObjectId {
    ObjectId::hash(kind, body)
}

/// A small history: two blobs, a subtree, a tree, and two commits.
struct Objects {
    readme: Vec<u8>,
    script: Vec<u8>,
    subtree: Tree,
    tree: Tree,
    commit: Commit,
    child: Commit,
}

fn objects() -> Objects {
    let readme = b"hello, butter\n".to_vec();
    let script = b"#!/bin/sh\necho hi\n".to_vec();
    let subtree = Tree::new(vec![TreeEntry {
        name: b"run.sh".to_vec(),
        kind: EntryKind::Executable,
        id: id_of(ObjectKind::Blob, &script),
        large: None,
    }])
    .unwrap();
    let tree = Tree::new(vec![
        TreeEntry {
            name: b"README".to_vec(),
            kind: EntryKind::File,
            id: id_of(ObjectKind::Blob, &readme),
            large: None,
        },
        TreeEntry {
            name: b"bin".to_vec(),
            kind: EntryKind::Tree,
            id: id_of(ObjectKind::Tree, &subtree.encode()),
            large: None,
        },
        TreeEntry {
            name: b"link".to_vec(),
            kind: EntryKind::Symlink,
            id: id_of(ObjectKind::Blob, &readme),
            large: None,
        },
    ])
    .unwrap();
    let commit = Commit {
        tree: id_of(ObjectKind::Tree, &tree.encode()),
        parents: vec![ObjectId::ROOT],
        change_id: ChangeId::from_bytes([0x5a; 16]),
        author: mohammad(),
        committer: mohammad(),
        description: "Add a README\n".to_owned(),
    };
    let child = Commit {
        parents: vec![id_of(ObjectKind::Commit, &commit.encode())],
        change_id: ChangeId::from_bytes([0x0f; 16]),
        description: "Keep the tree\n".to_owned(),
        ..commit.clone()
    };
    Objects {
        readme,
        script,
        subtree,
        tree,
        commit,
        child,
    }
}

fn object_vector(kind: ObjectKind, body: &[u8]) -> Value {
    json!({"kind": kind.name(), "body": hex(body), "id": id_of(kind, body).to_hex()})
}

#[test]
fn objects_json() {
    let o = objects();
    check(
        "objects.json",
        json!({
            "description": "Valid objects: kind, body in hex, and the ID a reader must compute.",
            "change_ids": [
                {"bytes": hex(&[0x5a; 16]), "letters": ChangeId::from_bytes([0x5a; 16]).to_letters()},
                {"bytes": hex(&[0x0f; 16]), "letters": ChangeId::from_bytes([0x0f; 16]).to_letters()}
            ],
            "empty_tree_id": Tree::empty_id().to_hex(),
            "objects": [
                object_vector(ObjectKind::Blob, &o.readme),
                object_vector(ObjectKind::Blob, &o.script),
                object_vector(ObjectKind::Blob, b""),
                object_vector(ObjectKind::Tree, &o.subtree.encode()),
                object_vector(ObjectKind::Tree, &o.tree.encode()),
                object_vector(ObjectKind::Commit, &o.commit.encode()),
                object_vector(ObjectKind::Commit, &o.child.encode()),
            ]
        }),
    );
}

#[test]
fn invalid_objects_json() {
    let id = [1u8; 32];
    let tree = |entries: &[(u8, &[u8])]| {
        let mut body = vec![1, entries.len() as u8];
        for (kind, name) in entries {
            body.push(*kind);
            body.push(name.len() as u8);
            body.extend_from_slice(name);
            body.extend_from_slice(&id);
        }
        body
    };
    let valid = tree(&[(1, b"a")]);
    assert!(Tree::decode(&valid).is_ok());
    let mut trailing = valid.clone();
    trailing.push(0);
    let mut long_varint = vec![1, 0x81, 0x00, 1, 1, b'a'];
    long_varint.extend_from_slice(&id);
    let mut empty_subtree = vec![1, 1, 4, 1, b'd'];
    empty_subtree.extend_from_slice(Tree::empty_id().as_bytes());
    let mut new_version = valid.clone();
    new_version[0] = 2;
    let cases = [
        ("entries out of order", tree(&[(1, b"b"), (1, b"a")])),
        ("duplicate names", tree(&[(1, b"a"), (1, b"a")])),
        ("a name with a slash", tree(&[(1, b"a/b")])),
        ("an empty name", tree(&[(1, b"")])),
        ("the name ..", tree(&[(1, b"..")])),
        ("a reserved name, .git", tree(&[(4, b".git")])),
        (
            "a reserved name in another case, .BUTTER",
            tree(&[(4, b".BUTTER")]),
        ),
        (
            "a reserved name with a code point HFS+ ignores, .g U+200C it",
            tree(&[(4, ".g\u{200c}it".as_bytes())]),
        ),
        ("an unknown entry kind", tree(&[(9, b"a")])),
        ("a count varint that isn't minimal", long_varint),
        ("trailing bytes", trailing),
        ("an entry pointing at the empty tree", empty_subtree),
        ("an unknown version", new_version),
    ];
    let mut vectors = Vec::new();
    for (reason, body) in cases {
        assert!(Tree::decode(&body).is_err(), "{reason} decoded");
        vectors.push(json!({"kind": "tree", "body": hex(&body), "reason": reason}));
    }
    let o = objects();
    let mut no_parents = o.commit.encode();
    // The parent count follows the version byte and the tree ID.
    no_parents.drain(34..34 + 32);
    no_parents[33] = 0;
    let commit_id = id_of(ObjectKind::Commit, &o.commit.encode());
    let commits = [
        ("no parents", no_parents),
        (
            "the same parent twice",
            Commit {
                parents: vec![commit_id, commit_id],
                ..o.child.clone()
            }
            .encode(),
        ),
        (
            "the root as one of several parents",
            Commit {
                parents: vec![commit_id, ObjectId::ROOT],
                ..o.child.clone()
            }
            .encode(),
        ),
        (
            "an all-zero tree",
            Commit {
                tree: ObjectId::ROOT,
                ..o.child.clone()
            }
            .encode(),
        ),
        (
            "an all-zero change ID",
            Commit {
                change_id: ChangeId::ROOT,
                ..o.child.clone()
            }
            .encode(),
        ),
    ];
    for (reason, body) in commits {
        assert!(Commit::decode(&body).is_err(), "{reason} decoded");
        vectors.push(json!({"kind": "commit", "body": hex(&body), "reason": reason}));
    }
    check(
        "invalid-objects.json",
        json!({
            "description": "Bodies a reader must reject, each for the reason given.",
            "objects": vectors
        }),
    );
}

fn sample_events() -> Vec<(&'static str, Event)> {
    let agent = Actor::Agent(Agent {
        name: "Builder".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        harness: "claude-code".to_owned(),
        session: "ses_1".to_owned(),
    });
    let essam = Actor::Person {
        name: "Essam".to_owned(),
        email: "essam@example.com".to_owned(),
    };
    let event = |actor: &Actor, kind| Event {
        time: TIME,
        actor: actor.clone(),
        kind,
        findings: Vec::new(),
    };
    vec![
        (
            "prompt",
            event(
                &essam,
                EventKind::Prompt {
                    text: "Fix the parser".to_owned(),
                },
            ),
        ),
        (
            "tool call, redacted",
            event(
                &agent,
                EventKind::ToolCall {
                    tool: "Bash".to_owned(),
                    input: "{\"command\":\"export TOKEN=[auto-redacted: github-pat]\"}".to_owned(),
                },
            ),
        ),
        (
            "edit",
            event(
                &agent,
                EventKind::Edit {
                    before: ObjectId::from_bytes([1; 32]),
                    after: ObjectId::from_bytes([2; 32]),
                },
            ),
        ),
        (
            "reply",
            event(
                &agent,
                EventKind::Reply {
                    text: "Done. ✓".to_owned(),
                },
            ),
        ),
        (
            "marker",
            event(
                &agent,
                EventKind::Marker {
                    label: "turn".to_owned(),
                },
            ),
        ),
        (
            "summary",
            event(
                &essam,
                EventKind::Summary {
                    text: "Parser handles empty input".to_owned(),
                },
            ),
        ),
        (
            "redaction",
            event(
                &essam,
                EventKind::Redaction {
                    event: 3,
                    statement: "butter redaction v1\n...".to_owned(),
                },
            ),
        ),
        (
            "unredaction",
            event(
                &essam,
                EventKind::Unredaction {
                    event: 1,
                    statement: "butter unredaction v1\n...".to_owned(),
                },
            ),
        ),
    ]
}

fn with_finding() -> Event {
    let mut event = sample_events().remove(0).1;
    event.findings.push(Finding {
        rule: "github-pat".to_owned(),
        start: 0,
        end: 3,
    });
    event
}

#[test]
fn events_json() {
    let mut vectors = Vec::new();
    for (name, event) in sample_events() {
        let bytes = event.encode();
        assert_eq!(Event::decode(&bytes).unwrap(), event);
        vectors.push(json!({"name": name, "encoding": hex(&bytes)}));
    }
    check(
        "events.json",
        json!({
            "description": "Timeline events, version 2. Events sent between client and host have no findings; event_with_findings has one, and a pack or timeline holding it must be rejected.",
            "events": vectors,
            "event_with_findings": hex(&with_finding().encode())
        }),
    );
}

#[test]
fn packs_json() {
    let o = objects();
    let mut writer = PackWriter::new(Vec::new()).unwrap();
    writer.object(ObjectKind::Blob, &o.readme).unwrap();
    writer.object(ObjectKind::Blob, &o.script).unwrap();
    writer
        .object(ObjectKind::Tree, &o.subtree.encode())
        .unwrap();
    writer.object(ObjectKind::Tree, &o.tree.encode()).unwrap();
    writer
        .object(ObjectKind::Commit, &o.commit.encode())
        .unwrap();
    let review = "butter review v1\nchange ...\n-----BEGIN SSH SIGNATURE-----\n...\n-----END SSH SIGNATURE-----\n";
    writer.review(review).unwrap();
    let events: Vec<Event> = sample_events()
        .into_iter()
        .map(|(_, event)| event)
        .collect();
    writer.timeline(&o.commit.change_id, &events).unwrap();
    let compressed = writer.finish().unwrap();
    let decompressed = zstd::decode_all(compressed.as_slice()).unwrap();

    let mut entries = Vec::new();
    pack::read(compressed.as_slice(), &Limits::default(), |entry| {
        entries.push(match entry {
            pack::Entry::Object { id, kind, .. } => {
                json!({"type": "object", "kind": kind.name(), "id": id.to_hex()})
            }
            pack::Entry::Review(file) => json!({"type": "review", "file": file}),
            pack::Entry::Timeline { change, events } => {
                json!({"type": "timeline", "change": change.to_letters(), "event_count": events.len()})
            }
        });
        Ok(())
    })
    .unwrap();

    let reseal = |mut raw: Vec<u8>| {
        let body = raw.len() - 32;
        let checksum = *blake3::hash(&raw[..body]).as_bytes();
        raw[body..].copy_from_slice(&checksum);
        raw
    };
    let mut bad_checksum = decompressed.clone();
    let last = bad_checksum.len() - 1;
    bad_checksum[last] ^= 1;
    let mut trailing = decompressed.clone();
    trailing.push(0);
    let mut view = b"BTRPACK\x01".to_vec();
    view.extend([1, 4, 0, 0]);
    view.extend([0; 32]);
    let finding = with_finding().encode();
    let mut findings = b"BTRPACK\x01".to_vec();
    findings.push(3);
    findings.extend_from_slice(o.commit.change_id.as_bytes());
    findings.push(1);
    findings.push(finding.len() as u8);
    findings.extend(&finding);
    findings.push(0);
    findings.extend([0; 32]);
    let mut magic = decompressed.clone();
    magic[7] = 2;
    let segment = |change: &ChangeId, events: &[Vec<u8>]| {
        let mut raw = vec![3];
        raw.extend_from_slice(change.as_bytes());
        raw.push(events.len() as u8);
        for event in events {
            raw.push(event.len() as u8);
            raw.extend(event);
        }
        raw
    };
    let sealed = |entries: Vec<u8>| {
        let mut raw = b"BTRPACK\x01".to_vec();
        raw.extend(entries);
        raw.push(0);
        raw.extend([0; 32]);
        reseal(raw)
    };
    let mut twice = Vec::new();
    for _ in 0..2 {
        twice.extend([1, 1, o.readme.len() as u8]);
        twice.extend(&o.readme);
    }
    let outside = sample_events()
        .into_iter()
        .find(|(name, _)| *name == "redaction")
        .unwrap()
        .1
        .encode();
    let invalid = [
        ("an object appears twice", sealed(twice)),
        (
            "a timeline segment has no events",
            sealed(segment(&o.commit.change_id, &[])),
        ),
        (
            "a redaction points outside its segment",
            sealed(segment(&o.commit.change_id, &[outside])),
        ),
        ("the checksum doesn't match", bad_checksum),
        ("bytes follow the checksum", trailing),
        ("it holds a view", reseal(view)),
        ("a timeline event has findings", reseal(findings)),
        ("the magic number is wrong", reseal(magic)),
    ];
    let mut invalid_vectors = Vec::new();
    for (reason, raw) in invalid {
        let pack = zstd::encode_all(raw.as_slice(), 3).unwrap();
        assert!(
            pack::read(pack.as_slice(), &Limits::default(), |_| Ok(())).is_err(),
            "a pack where {reason} was accepted"
        );
        invalid_vectors.push(json!({"reason": reason, "decompressed": hex(&raw)}));
    }
    check(
        "packs.json",
        json!({
            "description": "A pack, its decompressed bytes, and the entries a reader gets from it, in order. zstd output differs between implementations, so compare decompressed bytes, not compressed ones. Each invalid pack, compressed as one zstd frame, must be rejected.",
            "pack": {
                "compressed": hex(&compressed),
                "decompressed": hex(&decompressed),
                "entries": entries
            },
            "invalid": invalid_vectors
        }),
    );
}

#[test]
fn auth_json() {
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[42; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
    let statement = Statement {
        origin: "https://toasty.sh".to_owned(),
        repository: "/essam/project".to_owned(),
        challenge: "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ".to_owned(),
        key: fingerprint.clone(),
        time: 1_800_000_000_000,
    };
    let sign = |namespace: &str, text: &str| {
        SshSig::sign(&key, namespace, HashAlg::Sha512, text.as_bytes())
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap()
    };
    let text = statement.encode();
    let other_host = Statement {
        origin: "https://evil.example".to_owned(),
        ..statement.clone()
    }
    .encode();
    let other_repo = Statement {
        repository: "/essam/other".to_owned(),
        ..statement.clone()
    }
    .encode();
    let changed = text.replace("time 1800000000000", "time 1800000000001");
    let extra = format!("{text}extra\n");
    check(
        "auth.json",
        json!({
            "description": "A sign-in that a host at https://toasty.sh, for the repository /essam/project, must accept if it issued the challenge for this key at the given time, and variations it must refuse. The private key is the Ed25519 seed of 32 bytes of 0x2a, for tests only.",
            "key": public,
            "fingerprint": fingerprint,
            "challenge": statement.challenge,
            "time": statement.time,
            "valid": {"statement": text, "signature": sign(auth::NAMESPACE, &text)},
            "invalid": [
                {"reason": "signed in another namespace", "statement": text, "signature": sign("butter-review", &text)},
                {"reason": "for another host", "statement": other_host, "signature": sign(auth::NAMESPACE, &other_host)},
                {"reason": "for another repository", "statement": other_repo, "signature": sign(auth::NAMESPACE, &other_repo)},
                {"reason": "the statement changed after signing", "statement": changed, "signature": sign(auth::NAMESPACE, &text)},
                {"reason": "an extra line", "statement": extra, "signature": sign(auth::NAMESPACE, &extra)}
            ]
        }),
    );
}

#[test]
fn releases_json() {
    use butter_core::release::{Release, is_valid_release_name};

    let commit = ObjectId::from_bytes([0x3f; 32]);
    let release = |name: &str, message: &str| Release {
        name: name.to_owned(),
        commit,
        author: "Mohammad".to_owned(),
        email: "mohammad@example.com".to_owned(),
        time: 1_800_000_000_000,
        message: message.to_owned(),
    };
    let plain = release("v1.0", "The first release.").encode();
    let escaped = release(
        "releases/2026-12",
        "Quotes \", backslashes \\, a tab\t, a newline\n, \u{1}, and <&> / \u{2028} é stay as they are.",
    )
    .encode();
    let valid = [plain.as_str(), escaped.as_str()];
    for text in valid {
        assert!(Release::decode(text).is_some(), "{text}");
    }
    let invalid = [
        ("an ID-shaped name", plain.replace("name v1.0", "name 2026")),
        (
            "a change-ID-shaped name",
            plain.replace("name v1.0", "name zzz"),
        ),
        (
            "a reserved name",
            plain.replace("name v1.0", "name butter-upload/x"),
        ),
        (
            "an uppercase commit",
            plain.replace(&commit.to_hex(), &commit.to_hex().to_uppercase()),
        ),
        (
            "the root commit",
            plain.replace(&commit.to_hex(), &"0".repeat(64)),
        ),
        (
            "a time with a leading zero",
            plain.replace("time 1", "time 01"),
        ),
        (
            "another escape for a letter",
            plain.replace("The first", "\\u0054he first"),
        ),
        ("an escaped slash", escaped.replace("/ ", "\\/ ")),
        ("a line after the message", format!("{plain}extra\n")),
        ("no final newline", plain.trim_end().to_owned()),
    ];
    for (why, text) in &invalid {
        assert!(Release::decode(text).is_none(), "{why}");
    }
    assert!(is_valid_release_name("v1.0") && !is_valid_release_name("deadbeef"));
    check(
        "releases.json",
        json!({
            "description": "Release records a host must accept as valid, and variations it must refuse. A record has one form: the message is written as JSON writes a string with `\\\"`, `\\\\`, `\\b`, `\\t`, `\\n`, `\\f`, `\\r`, and `\\u00xx` in lowercase hex for other characters below 0x20, and every other character, `/`, `<`, `>`, `&`, and U+2028 included, as it is.",
            "valid": valid,
            "invalid": invalid
                .iter()
                .map(|(why, text)| json!({"why": why, "record": text}))
                .collect::<Vec<_>>(),
        }),
    );
}

#[test]
fn large_files_json() {
    let video = b"a large file's contents\n".to_vec();
    let tool = b"#!/bin/sh\necho a large executable\n".to_vec();
    let (tool_id, tool_meta) = butter_store::hash_large(&tool);
    let (video_id, video_meta) = butter_store::hash_large(&video);
    // From `sha256sum`, so the vector doesn't rest on butter's hashing alone.
    assert_eq!(
        tool_meta.sha256_hex(),
        "f1d7026f1daa6eed561415b9304bfe12e2168a88a57fae4df7b7825033228fc0"
    );
    assert_eq!(
        video_meta.sha256_hex(),
        "83456c125b3ce1a207eedf3f80b6d61316cb890fb7f1c1a225cf4b1765d55ed6"
    );
    assert_eq!(tool_id, id_of(ObjectKind::Blob, &tool));
    let tree = Tree::new(vec![
        TreeEntry {
            name: b"tool".to_vec(),
            kind: EntryKind::LargeExecutable,
            id: tool_id,
            large: Some(tool_meta),
        },
        TreeEntry {
            name: b"video.bin".to_vec(),
            kind: EntryKind::LargeFile,
            id: video_id,
            large: Some(video_meta),
        },
    ])
    .unwrap();
    let content = |name: &str, kind: u8, body: &[u8], id: ObjectId, meta: LargeMeta| {
        json!({
            "name": name,
            "kind": kind,
            "body": hex(body),
            "id": id.to_hex(),
            "size": meta.size,
            "sha256": meta.sha256_hex(),
        })
    };
    check(
        "large-files.json",
        json!({
            "description": "A tree with a large file (kind 5) and a large executable (kind 6). Each entry has the blob ID its contents would have, then their size as a varint and their SHA-256, though the contents are never in a pack: they're uploaded and downloaded apart. A host checks uploaded contents by hashing them both ways.",
            "contents": [
                content("tool", 6, &tool, tool_id, tool_meta),
                content("video.bin", 5, &video, video_id, video_meta),
            ],
            "tree": object_vector(ObjectKind::Tree, &tree.encode()),
        }),
    );
}
