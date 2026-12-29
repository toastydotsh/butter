//! Sync tests against a scripted stand-in for a host: it answers with the
//! responses each test lists and records the requests, so these test what
//! the client sends and how it handles answers, good and hostile.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read};

use butter_store::object::{ObjectKind, StoredObject};
use butter_store::pack::{self, Entry, Limits, PackWriter};
use butter_store::{Commit, EventKind, ObjectId, Tree};
use serde_json::{Value, json};
use ssh_key::private::{Ed25519Keypair, PrivateKey};
use ssh_key::{HashAlg, LineEnding, SshSig};

use super::client::Client;
use super::remote::BaseUrl;
use super::transport::{Body, Request, Response, Transport};
use super::{fetch, push};
use crate::bookmark;
use crate::repo::Repo;
use crate::revision::resolve;
use crate::timeline;
use crate::working_copy::snapshot;

struct Recorded {
    method: &'static str,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

/// A scripted answer: status, content type, body, and whether it claims a
/// content encoding. A status of 0 means: answer a push by showing every
/// bookmark in its header where it was sent.
type Answer = (u16, &'static str, Vec<u8>, bool);

const ECHO_PUSH: u16 = 0;

/// Scripted answers, in order, and the requests received.
#[derive(Default)]
struct Script {
    answers: RefCell<VecDeque<Answer>>,
    requests: RefCell<Vec<Recorded>>,
    /// Response headers, by which answer they come with.
    headers: RefCell<std::collections::HashMap<usize, Vec<(String, String)>>>,
}

impl Script {
    fn json(self, status: u16, value: Value) -> Self {
        self.answers.borrow_mut().push_back((
            status,
            "application/json",
            value.to_string().into_bytes(),
            false,
        ));
        self
    }

    fn raw(self, status: u16, content_type: &'static str, body: Vec<u8>, encoded: bool) -> Self {
        self.answers
            .borrow_mut()
            .push_back((status, content_type, body, encoded));
        self
    }

    /// Adds response headers to the answer scripted last.
    fn headers(self, headers: &[(&str, &str)]) -> Self {
        let index = self.answers.borrow().len() - 1;
        let headers = headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        self.headers.borrow_mut().insert(index, headers);
        self
    }

    fn echo_push(self) -> Self {
        self.raw(ECHO_PUSH, "application/json", Vec::new(), false)
    }

    fn pack(self, pack: Vec<u8>) -> Self {
        self.raw(200, "application/x-butter-pack", pack, false)
    }
}

impl Transport for Script {
    fn send(&self, request: Request) -> io::Result<Response> {
        let body = match request.body {
            Body::Empty => Vec::new(),
            Body::Bytes(bytes) => bytes,
            Body::Reader(mut reader) => {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes)?;
                bytes
            }
        };
        let mut first = self.answer(request.method, &request.url, request.headers, &body);
        // The request's other copies are answered in turn.
        for headers in request.also {
            let other = self.answer(request.method, &request.url, headers, &body);
            first.others.push(Ok(other));
        }
        Ok(first)
    }
}

impl Script {
    fn answer(
        &self,
        method: &'static str,
        url: &str,
        headers: Vec<(&'static str, String)>,
        body: &[u8],
    ) -> Response {
        self.requests.borrow_mut().push(Recorded {
            method,
            url: url.to_owned(),
            headers,
            body: body.to_vec(),
        });
        let (mut status, content_type, mut body, encoded) = self
            .answers
            .borrow_mut()
            .pop_front()
            .expect("the test scripted an answer for every request");
        if status == ECHO_PUSH {
            let recorded = self.requests.borrow();
            let (header, _) = read_push(&recorded.last().unwrap().body);
            let mut bookmarks = serde_json::Map::new();
            for update in header["bookmarks"].as_array().unwrap() {
                if let Some(new) = update["new"].as_str() {
                    bookmarks.insert(update["name"].as_str().unwrap().to_owned(), json!(new));
                }
            }
            status = 200;
            body = json!({"bookmarks": bookmarks}).to_string().into_bytes();
        }
        Response {
            status,
            content_type: content_type.to_owned(),
            encoded,
            headers: self
                .headers
                .borrow_mut()
                .remove(&(self.requests.borrow().len() - 1))
                .unwrap_or_default(),
            body: Box::new(io::Cursor::new(body)),
            others: Vec::new(),
        }
    }
}

fn base() -> BaseUrl {
    BaseUrl::parse("https://toasty.sh/essam/project").unwrap()
}

/// A new repository with `origin` set to [`base`], as the CLI would have
/// before talking to it.
fn init_with_origin(dir: &std::path::Path, global: Option<&std::path::Path>) -> Repo {
    let repo = Repo::init(dir, global).unwrap();
    super::remote::add(&repo, "origin", &base().url).unwrap();
    repo
}

/// Records the files in the working copy and describes its commit, so it
/// can be pushed. Returns the commit.
fn commit_files(repo: &mut Repo) -> ObjectId {
    snapshot(repo).unwrap();
    let commit = repo.working_copy_commit_id().unwrap();
    crate::rewrite::describe(repo, commit, "Change files".to_owned(), false).unwrap()
}

/// A repository with one commit holding `contents` at `path`, bookmarked
/// as `main`. Returns the commit.
fn repo_with_main(dir: &std::path::Path, path: &str, contents: &str) -> (Repo, ObjectId) {
    let mut repo = init_with_origin(dir, None);
    std::fs::write(dir.join(path), contents).unwrap();
    let commit = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", commit).unwrap();
    (repo, commit)
}

/// A pack of everything `commit` needs, dependencies first, as a host
/// would send it.
fn pack_of(repo: &Repo, commit: &ObjectId) -> Vec<u8> {
    let mut writer = PackWriter::new(Vec::new()).unwrap();
    let commit_body: Commit = repo.read_commit(commit).unwrap();
    let tree: Tree = repo.store().read(&commit_body.tree).unwrap();
    // Large files never go in a pack.
    for entry in tree.entries().iter().filter(|entry| !entry.kind.is_large()) {
        let blob = repo.store().read_blob(&entry.id).unwrap();
        writer.object(ObjectKind::Blob, &blob).unwrap();
    }
    writer.object(ObjectKind::Tree, &tree.encode()).unwrap();
    writer
        .object(ObjectKind::Commit, &commit_body.encode())
        .unwrap();
    writer.finish().unwrap()
}

fn bookmarks_json(main: &ObjectId) -> Value {
    json!({"bookmarks": {"main": main.to_hex()}})
}

#[test]
fn fetch_records_the_remotes_bookmarks_and_stores_their_commits() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);

    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(pack_of(&source, &main));
    let client = Client::new(&script, base());
    let fetched = fetch::fetch(&mut repo, "origin", &client).unwrap();
    assert_eq!(fetched.moved.len(), 1);
    assert_eq!(resolve(&repo, "main@origin").unwrap(), main);
    assert!(
        repo.view().bookmarks.is_empty(),
        "a fetch creates no local bookmarks"
    );

    let requests = script.requests.borrow();
    assert_eq!(
        requests[0].url,
        "https://toasty.sh/essam/project/butter/v1/bookmarks"
    );
    assert_eq!(requests[1].method, "POST");
    let sent: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(sent["wants"], json!([main.to_hex()]));
    assert!(sent["haves"].as_array().unwrap().is_empty());
    assert!(
        !requests[1]
            .headers
            .iter()
            .any(|(name, _)| *name == "Authorization")
    );
}

#[test]
fn a_local_bookmark_follows_the_remote_it_was_level_with() {
    let source_dir = tempfile::tempdir().unwrap();
    let (mut source, first) = repo_with_main(source_dir.path(), "README", "one");
    crate::rewrite::new_commit(&mut source, String::new()).unwrap();
    std::fs::write(source_dir.path().join("README"), "two").unwrap();
    let second = commit_files(&mut source);
    let other_dir = tempfile::tempdir().unwrap();
    let (other, unrelated) = repo_with_main(other_dir.path(), "README", "other");

    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let fork = BaseUrl::parse("https://toasty.sh/someone/fork").unwrap();
    super::remote::add(&repo, "fork", &fork.url).unwrap();
    let fetch_from = |repo: &mut Repo, remote: &str, listed: Value, pack: Option<Vec<u8>>| {
        let script = Script::default().json(200, listed);
        let script = match pack {
            Some(pack) => script.pack(pack),
            None => script,
        };
        let url = if remote == "fork" {
            fork.clone()
        } else {
            base()
        };
        fetch::fetch(repo, remote, &Client::new(&script, url)).unwrap()
    };
    // The host's reviews never change here, so a fetch that wants no
    // commits only lists bookmarks.
    let listing = |main: &ObjectId| {
        let mut listed = bookmarks_json(main);
        listed["reviews"] = json!("same");
        listed
    };

    fetch_from(
        &mut repo,
        "origin",
        listing(&first),
        Some(pack_of(&source, &first)),
    );
    bookmark::set(&mut repo, "main", first).unwrap();
    bookmark::set(&mut repo, "topic", first).unwrap();
    let working_copy = repo.working_copy_commit_id().unwrap();

    // Another remote's bookmark, new or moving, leaves it alone.
    fetch_from(
        &mut repo,
        "fork",
        listing(&unrelated),
        Some(pack_of(&other, &unrelated)),
    );
    let fetched = fetch_from(
        &mut repo,
        "fork",
        listing(&second),
        Some(pack_of(&source, &second)),
    );
    assert!(!fetched.moved[0].local_followed);
    assert_eq!(repo.view().bookmarks["main"], first);

    // Its own remote's takes it along, but not other names or the working
    // copy, and one undo puts both back.
    let fetched = fetch_from(&mut repo, "origin", listing(&second), None);
    assert!(fetched.moved[0].local_followed);
    assert_eq!(repo.view().bookmarks["main"], second);
    assert_eq!(resolve(&repo, "main@origin").unwrap(), second);
    assert_eq!(repo.view().bookmarks["topic"], first);
    assert_eq!(repo.working_copy_commit_id().unwrap(), working_copy);
    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(repo.view().bookmarks["main"], first);
    assert_eq!(resolve(&repo, "main@origin").unwrap(), first);

    // Rewritten history is followed too.
    let fetched = fetch_from(&mut repo, "origin", listing(&unrelated), None);
    assert!(fetched.moved[0].forced && fetched.moved[0].local_followed);
    assert_eq!(repo.view().bookmarks["main"], unrelated);

    // One moved locally since stays, as does one the host deleted.
    bookmark::set(&mut repo, "main", first).unwrap();
    let fetched = fetch_from(&mut repo, "origin", listing(&second), None);
    assert!(!fetched.moved[0].local_followed);
    assert_eq!(repo.view().bookmarks["main"], first);
    bookmark::set(&mut repo, "main", second).unwrap();
    let deleted = json!({"bookmarks": {}, "reviews": "same"});
    let fetched = fetch_from(&mut repo, "origin", deleted, None);
    assert_eq!(fetched.moved[0].new, None);
    assert_eq!(repo.view().bookmarks["main"], second);
}

#[test]
fn a_clone_checks_out_the_hosts_default_bookmark() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);

    let mut listed = bookmarks_json(&main);
    listed["default"] = json!("main");
    let script = Script::default()
        .json(200, listed)
        .pack(pack_of(&source, &main));
    let client = Client::new(&script, base());
    let fetched = fetch::fetch(&mut repo, "origin", &client).unwrap();
    assert_eq!(fetched.default_bookmark.as_deref(), Some("main"));

    // Choosing a bookmark the host doesn't have, or none, changes nothing.
    let error = super::clone::finish(
        &mut repo,
        "origin",
        Some("gone"),
        None,
        &mut |_, _| Ok(()),
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("no bookmark named"), "{error}");
    let error = super::clone::finish(&mut repo, "origin", None, None, &mut |_, _| Ok(()), None)
        .unwrap_err();
    assert!(error.to_string().contains("-b NAME"), "{error}");

    let cloned = super::clone::finish(
        &mut repo,
        "origin",
        None,
        Some("main"),
        &mut |_, _| Ok(()),
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(cloned.commit, main);
    assert_eq!(repo.view().bookmarks.get("main"), Some(&main));
    let working = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    assert_eq!(working.parents, [main]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README")).unwrap(),
        "hello"
    );
}

#[test]
fn a_large_fetch_is_stored_as_one_pack_and_checks_out() {
    let source_dir = tempfile::tempdir().unwrap();
    let mut source = init_with_origin(source_dir.path(), None);
    for n in 0..600 {
        std::fs::write(
            source_dir.path().join(format!("file-{n:03}.txt")),
            format!("contents of file {n}\n").repeat(n % 20 + 1),
        )
        .unwrap();
    }
    snapshot(&mut source).unwrap();
    let main = source.working_copy_commit_id().unwrap();
    bookmark::set(&mut source, "main", main).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(pack_of(&source, &main));
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();

    // One pack rather than a file for each of the 602 objects.
    assert_eq!(repo.store().pack_stats().0, 1);
    let loose = walkdir(&dir.path().join(".butter/store/objects"));
    assert!(loose < 50, "{loose} objects got their own files");
    assert!(crate::verify::verify(&repo).unwrap().problems.is_empty());

    super::clone::finish(
        &mut repo,
        "origin",
        None,
        Some("main"),
        &mut |_, _| Ok(()),
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file-007.txt")).unwrap(),
        "contents of file 7\n".repeat(8)
    );

    // Fetching again brings nothing and adds no pack.
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(PackWriter::new(Vec::new()).unwrap().finish().unwrap());
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(repo.store().pack_stats().0, 1);

    // Collection lists packed objects with the rest and keeps what's in use.
    let collected = crate::gc::collect(&mut repo, 100).unwrap();
    assert_eq!(collected.deleted_objects, 0);
    assert_eq!(repo.store().pack_stats().0, 1);
    assert!(crate::verify::verify(&repo).unwrap().problems.is_empty());
}

fn walkdir(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    if entry.path().is_dir() {
                        walkdir(&entry.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

#[test]
fn a_fetch_with_nothing_to_ask_for_only_lists_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    // No bookmarks to want and no changes to ask reviews for.
    let script = Script::default().json(200, json!({"bookmarks": {}, "releases": "3-1797580000"}));
    let fetched = fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(script.requests.borrow().len(), 1);
    assert_eq!(fetched.releases_state.as_deref(), Some("3-1797580000"));

    // A value that isn't as the protocol describes counts as none.
    for bad in [json!(""), json!("has space"), json!("x".repeat(65))] {
        let script = Script::default().json(200, json!({"bookmarks": {}, "releases": bad}));
        let fetched = fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
        assert_eq!(fetched.releases_state, None);
    }
}

#[test]
fn reviews_are_asked_for_again_only_when_the_host_says_they_changed() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let listed = |reviews: &str| {
        let mut listed = bookmarks_json(&main);
        listed["reviews"] = json!(reviews);
        listed
    };
    let script = Script::default()
        .json(200, listed("0"))
        .pack(pack_of(&source, &main));
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();

    // Nothing new and the same reviews value: only the bookmarks are asked.
    let script = Script::default().json(200, listed("0"));
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(script.requests.borrow().len(), 1);

    // A new value: the fetched change's reviews are asked for, once.
    let empty = || PackWriter::new(Vec::new()).unwrap().finish().unwrap();
    let script = Script::default().json(200, listed("1-5")).pack(empty());
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    {
        let requests = script.requests.borrow();
        assert_eq!(requests.len(), 2);
        let sent: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(sent["reviews_for"].as_array().unwrap().len(), 1);
    }
    let script = Script::default().json(200, listed("1-5"));
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(script.requests.borrow().len(), 1);

    // A host that sends no value is asked every time, as before.
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(empty());
    fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(script.requests.borrow().len(), 2);
}

/// A sync answer: the bookmarks, then a pack.
fn sync_answer(bookmarks: Value, pack: Vec<u8>) -> Vec<u8> {
    let listed = bookmarks.to_string().into_bytes();
    let mut answer = (listed.len() as u32).to_be_bytes().to_vec();
    answer.extend(listed);
    answer.extend(pack);
    answer
}

#[test]
fn a_fetch_in_one_asks_once_where_the_host_serves_sync() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let empty = || PackWriter::new(Vec::new()).unwrap().finish().unwrap();
    let listed = || {
        let mut listed = bookmarks_json(&main);
        listed["reviews"] = json!("0");
        listed
    };
    let script = Script::default().raw(
        200,
        "application/x-butter-sync",
        sync_answer(listed(), pack_of(&source, &main)),
        false,
    );
    let fetched = fetch::fetch_in_one(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(fetched.moved.len(), 1);
    assert_eq!(repo.view().remote_bookmarks["origin"]["main"], main);
    assert!(repo.read_commit(&main).is_ok());
    {
        let requests = script.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].url.ends_with("/butter/v1/sync"));
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(sent, json!({"haves": []}));
    }
    assert_eq!(push::hints(&repo, "origin").sync, Some(true));

    // The next one says what it has, and gets a pack with nothing in it.
    let script = Script::default().raw(
        200,
        "application/x-butter-sync",
        sync_answer(listed(), empty()),
        false,
    );
    let fetched = fetch::fetch_in_one(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert!(fetched.moved.is_empty());
    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 1);
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent, json!({"haves": [main.to_hex()]}));
}

/// The stripes of `answer` that request `number` of `count` gets.
fn stripes_of(answer: &[u8], number: usize, count: usize) -> Vec<u8> {
    answer
        .chunks(16384)
        .enumerate()
        .filter(|(stripe, _)| stripe % count == number - 1)
        .flat_map(|(_, stripe)| stripe.iter().copied())
        .collect()
}

/// A repository whose pack is several stripes long, and the sync answer
/// for a clone of it.
fn striped_source(dir: &std::path::Path) -> (ObjectId, Vec<u8>) {
    // Contents that don't compress to nothing.
    let mut contents = String::new();
    let mut state = 7u64;
    while contents.len() < 120_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        contents.push_str(&format!("{state:x}\n"));
    }
    let (source, main) = repo_with_main(dir, "README", &contents);
    let mut listed = bookmarks_json(&main);
    listed["reviews"] = json!("0");
    let answer = sync_answer(listed, pack_of(&source, &main));
    assert!(answer.len() > 3 * 16384, "{} bytes", answer.len());
    (main, answer)
}

fn stripe_header(request: &Recorded) -> Option<String> {
    request
        .headers
        .iter()
        .find(|(name, _)| *name == "Butter-Stripe")
        .map(|(_, value)| value.clone())
}

#[test]
fn a_sync_asked_for_in_stripes_is_put_back_together() {
    let source_dir = tempfile::tempdir().unwrap();
    let (main, answer) = striped_source(source_dir.path());
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let mut script = Script::default();
    for number in 1..=3 {
        script = script
            .raw(
                200,
                "application/x-butter-sync",
                stripes_of(&answer, number, 3),
                false,
            )
            .headers(&[("butter-answer", "one")]);
    }
    let client = Client::new(&script, base());
    client.set_stripes(3);
    fetch::fetch_in_one(&mut repo, "origin", &client).unwrap();
    assert!(repo.read_commit(&main).is_ok());
    assert_eq!(client.striped(), Some(true));
    let requests = script.requests.borrow();
    let asked: Vec<_> = requests.iter().map(stripe_header).collect();
    assert_eq!(
        asked,
        ["1/3", "2/3", "3/3"].map(|header| Some(header.to_owned()))
    );
    assert!(
        requests
            .iter()
            .all(|request| request.body == requests[0].body)
    );
}

#[test]
fn a_host_that_ignores_stripes_is_read_from_one_connection() {
    let source_dir = tempfile::tempdir().unwrap();
    let (main, answer) = striped_source(source_dir.path());
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let mut script = Script::default();
    for _ in 0..3 {
        script = script.raw(200, "application/x-butter-sync", answer.clone(), false);
    }
    let client = Client::new(&script, base());
    client.set_stripes(3);
    fetch::fetch_in_one(&mut repo, "origin", &client).unwrap();
    assert!(repo.read_commit(&main).is_ok());
    assert_eq!(client.striped(), Some(false));
}

#[test]
fn stripes_of_different_answers_are_asked_for_again_in_one() {
    let source_dir = tempfile::tempdir().unwrap();
    let (main, answer) = striped_source(source_dir.path());
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let mut script = Script::default();
    for (number, name) in [(1, "one"), (2, "one"), (3, "other")] {
        script = script
            .raw(
                200,
                "application/x-butter-sync",
                stripes_of(&answer, number, 3),
                false,
            )
            .headers(&[("butter-answer", name)]);
    }
    let script = script.raw(200, "application/x-butter-sync", answer.clone(), false);
    let client = Client::new(&script, base());
    client.set_stripes(3);
    fetch::fetch_in_one(&mut repo, "origin", &client).unwrap();
    assert!(repo.read_commit(&main).is_ok());
    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 4);
    assert_eq!(stripe_header(&requests[3]), None);
}

#[test]
fn each_stripe_signs_in_with_a_kept_challenge_of_its_own() {
    let source_dir = tempfile::tempdir().unwrap();
    let (main, answer) = striped_source(source_dir.path());
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let other = "b3RoZXJDaGFsbGVuZ2VGb3JBU2Vjb25kQ29ubmVjdGk";
    let mut script = Script::default();
    for (number, next) in [(1, format!("{NEXT},{KEPT}")), (2, other.to_owned())] {
        script = script
            .raw(
                200,
                "application/x-butter-sync",
                stripes_of(&answer, number, 2),
                false,
            )
            .headers(&[
                ("butter-answer", "one"),
                (
                    "butter-session",
                    if number == 1 { "first" } else { "second" },
                ),
                ("butter-session-expires-in", "600"),
                ("butter-session-user", "mohammad"),
                ("butter-next-challenge", &next),
                ("butter-next-challenge-expires-in", "604800"),
            ]);
    }
    let script = script.json(200, bookmarks_json(&main));
    // Two kept challenges make two connections of the three asked for.
    let client = client_with_all_kept(&script, &[KEPT, NEXT]);
    client.set_stripes(3);
    fetch::fetch_in_one(&mut repo, "origin", &client).unwrap();
    assert!(repo.read_commit(&main).is_ok());
    client.bookmarks().unwrap();

    let requests = script.requests.borrow();
    assert_eq!(stripe_header(&requests[0]).as_deref(), Some("1/2"));
    assert_eq!(stripe_header(&requests[1]).as_deref(), Some("2/2"));
    let signed: Vec<String> = requests[..2]
        .iter()
        .map(|request| authorization(request).unwrap())
        .collect();
    assert!(signed.iter().all(|sent| sent.starts_with("Butter-Signed ")));
    assert_ne!(signed[0], signed[1]);
    // The first connection's session is the client's, and every
    // connection's challenges are kept.
    assert_eq!(
        authorization(&requests[2]).as_deref(),
        Some("Butter-Session first")
    );
    let kept: Vec<String> = client
        .next_challenges()
        .into_iter()
        .map(|next| next.challenge)
        .collect();
    assert_eq!(kept, [NEXT, KEPT, other]);
}

#[test]
fn a_clone_writes_the_default_bookmarks_files_while_its_pack_arrives() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let tree = source.read_commit(&main).unwrap().tree;
    let listed = |tree: &ObjectId| {
        let mut listed = bookmarks_json(&main);
        listed["default"] = json!("main");
        listed["default_tree"] = json!(tree.to_hex());
        listed
    };
    let answer = |tree: &ObjectId| {
        Script::default().raw(
            200,
            "application/x-butter-sync",
            sync_answer(listed(tree), pack_of(&source, &main)),
            false,
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = answer(&tree);
    let mut fetched =
        fetch::fetch_for_clone(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    // The files are there before anything says they're the checkout.
    assert_eq!(
        fetched.checked_out.as_ref().map(|ahead| ahead.tree),
        Some(tree)
    );
    assert_eq!(std::fs::read(dir.path().join("README")).unwrap(), b"hello");
    super::clone::finish(
        &mut repo,
        "origin",
        None,
        fetched.default_bookmark.as_deref(),
        &mut |_, _| panic!("the files were written already"),
        fetched.checked_out.take(),
    )
    .unwrap()
    .unwrap();
    // They are the working copy's, unchanged: a snapshot finds no edits.
    let before = repo.working_copy_commit_id().unwrap();
    snapshot(&mut repo).unwrap();
    assert_eq!(repo.working_copy_commit_id().unwrap(), before);
    let working_copy = repo.read_commit(&before).unwrap();
    assert_eq!(working_copy.parents, vec![main]);
    assert_eq!(working_copy.tree, tree);

    // A host that names another tree than the commit's gets nothing kept.
    let other_dir = tempfile::tempdir().unwrap();
    let (other, other_main) = repo_with_main(other_dir.path(), "OTHER", "x");
    let other_tree = other.read_commit(&other_main).unwrap().tree;
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = answer(&other_tree);
    let fetched =
        fetch::fetch_for_clone(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    // Its tree never arrived, so nothing was written.
    assert!(fetched.checked_out.is_none());
    assert!(!dir.path().join("OTHER").exists());
    let stale = fetch::CheckedOutAhead::for_test(other_tree);
    let error = super::clone::finish(
        &mut repo,
        "origin",
        None,
        Some("main"),
        &mut |_, _| Ok(()),
        Some(stale),
    )
    .unwrap_err();
    assert!(error.to_string().contains("another tree"), "{error}");
}

#[test]
fn a_host_without_sync_is_asked_for_it_once() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = Script::default()
        .json(404, host_failure("not_found"))
        .json(200, bookmarks_json(&main))
        .pack(pack_of(&source, &main));
    fetch::fetch_in_one(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(script.requests.borrow().len(), 3);
    assert_eq!(repo.view().remote_bookmarks["origin"]["main"], main);
    assert_eq!(push::hints(&repo, "origin").sync, Some(false));

    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(PackWriter::new(Vec::new()).unwrap().finish().unwrap());
    fetch::fetch_in_one(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    let requests = script.requests.borrow();
    assert!(requests[0].url.ends_with("/butter/v1/bookmarks"));
}

#[test]
fn a_sync_that_sends_what_wasnt_asked_for_is_refused() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    // The bookmarks name nothing, and the pack holds a commit all the same.
    let script = Script::default().raw(
        200,
        "application/x-butter-sync",
        sync_answer(json!({"bookmarks": {}}), pack_of(&source, &main)),
        false,
    );
    let error =
        fetch::fetch_in_one(&mut repo, "origin", &Client::new(&script, base())).unwrap_err();
    assert!(error.to_string().contains("weren't asked for"), "{error}");
    assert!(repo.read_commit(&main).is_err());
}

const KEPT: &str = "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ";
const NEXT: &str = "Zk1uQ3J5cHRvR3JhcGhpY2FsbHlSYW5kb21CeXRlczE";

/// A client that signs in with `KEPT` on its first request.
fn client_with_kept(script: &Script) -> Client<'_> {
    client_with_all_kept(script, &[KEPT])
}

/// A client with `kept` to sign in with, one for each connection.
fn client_with_all_kept<'a>(script: &'a Script, kept: &[&str]) -> Client<'a> {
    let kept: Vec<String> = kept.iter().map(|kept| (*kept).to_owned()).collect();
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let mut client = Client::new(script, base());
    client
        .sign_in_with_kept(
            &public,
            Box::new(move |statement| {
                Ok(SshSig::sign(
                    &key,
                    super::auth::NAMESPACE,
                    HashAlg::Sha512,
                    statement.as_bytes(),
                )
                .unwrap()
                .to_pem(LineEnding::LF)
                .unwrap())
            }),
            &kept,
        )
        .unwrap();
    client
}

#[test]
fn a_kept_challenge_signs_in_with_the_first_request() {
    let main = ObjectId::from_hex(&"ab".repeat(32)).unwrap();
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .headers(&[
            ("butter-session", "tok"),
            ("butter-session-expires-in", "600"),
            ("butter-session-user", "mo%20a"),
            ("butter-next-challenge", NEXT),
            ("butter-next-challenge-expires-in", "604800"),
        ])
        .json(200, bookmarks_json(&main));
    let client = client_with_kept(&script);
    assert!(script.requests.borrow().is_empty());
    client.bookmarks().unwrap();
    client.bookmarks().unwrap();

    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.ends_with("/butter/v1/bookmarks"));
    let sent = authorization(&requests[0]).unwrap();
    let signed = sent.strip_prefix("Butter-Signed ").unwrap();
    assert!(
        signed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    assert_eq!(
        authorization(&requests[1]).as_deref(),
        Some("Butter-Session tok")
    );
    assert_eq!(client.user().as_deref(), Some("mo a"));
    assert!(client.sent_kept_challenge());
    let next = client.next_challenges();
    assert_eq!(next.len(), 1);
    assert_eq!(
        (next[0].challenge.as_str(), next[0].expires_in),
        (NEXT, 604_800)
    );
}

#[test]
fn a_refused_kept_challenge_is_followed_by_the_usual_sign_in() {
    let main = ObjectId::from_hex(&"ab".repeat(32)).unwrap();
    let script = Script::default()
        .json(401, host_failure("unauthenticated"))
        .json(200, json!({"challenge": NEXT, "expires_in": 60}))
        .json(
            200,
            json!({"token": "tok", "expires_in": 600, "user": "mohammad"}),
        )
        .json(200, bookmarks_json(&main));
    let client = client_with_kept(&script);
    client.bookmarks().unwrap();

    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 4);
    assert!(requests[1].url.ends_with("/auth/challenge"));
    assert_eq!(authorization(&requests[1]), None);
    assert!(requests[2].url.ends_with("/auth/session"));
    assert_eq!(
        authorization(&requests[3]).as_deref(),
        Some("Butter-Session tok")
    );
    // The host gave nothing to keep, and the kept one is spent.
    assert!(client.sent_kept_challenge());
    assert!(client.next_challenges().is_empty());
}

#[test]
fn hints_are_kept_for_a_remote_until_its_url_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = init_with_origin(dir.path(), None);
    assert_eq!(push::hints(&repo, "origin"), push::Hints::default());
    let hints = push::Hints {
        signs_in: true,
        releases: Some("3-1797580000".to_owned()),
        reviews: Some("9-1797580001".to_owned()),
        challenges: vec![(KEPT.to_owned(), 1_900_000_000)],
        sync: Some(true),
        stripes: Some(true),
    };
    push::remember(&repo, "origin", &hints).unwrap();
    assert_eq!(push::hints(&repo, "origin"), hints);
    assert_eq!(push::hints(&repo, "elsewhere"), push::Hints::default());
}

#[test]
fn cloning_a_repository_with_no_bookmarks_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let empty = PackWriter::new(Vec::new()).unwrap().finish().unwrap();
    let script = Script::default()
        .json(200, json!({"bookmarks": {}}))
        .pack(empty);
    let client = Client::new(&script, base());
    fetch::fetch(&mut repo, "origin", &client).unwrap();
    assert_eq!(
        super::clone::finish(&mut repo, "origin", None, None, &mut |_, _| Ok(()), None).unwrap(),
        None
    );
    // Even one whose host names a default it doesn't have yet.
    assert_eq!(
        super::clone::finish(
            &mut repo,
            "origin",
            None,
            Some("main"),
            &mut |_, _| Ok(()),
            None
        )
        .unwrap(),
        None
    );
}

fn info_with(features: &[&str]) -> Value {
    let mut answer = info();
    answer["features"] = json!(features);
    answer
}

#[test]
fn fetching_releases_records_them_with_their_commits() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let statement = crate::release::statement(&source, "v1.0", main, "First").unwrap();
    let file = crate::release::create(&source, &statement, None)
        .unwrap()
        .file;

    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = Script::default()
        .json(200, info_with(&["releases"]))
        .json(200, json!({"releases": [file, "not a record"]}))
        .pack(pack_of(&source, &main));
    let client = Client::new(&script, base());
    let fetched = super::releases::fetch(&mut repo, "origin", &client)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.added, ["v1.0"]);
    assert_eq!(fetched.invalid, 1);
    assert_eq!(resolve(&repo, "v1.0").unwrap(), main);

    // A different release under the same name is left alone here.
    let other = crate::release::statement(&source, "v1.1", main, "Other").unwrap();
    let mut changed = crate::release::file(&other, None);
    changed = changed.replace("name v1.1", "name v1.0");
    let script = Script::default()
        .json(200, info_with(&["releases"]))
        .json(200, json!({"releases": [changed]}));
    let client = Client::new(&script, base());
    let fetched = super::releases::fetch(&mut repo, "origin", &client)
        .unwrap()
        .unwrap();
    let names: Vec<&str> = fetched.differing.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["v1.0"]);
    assert_eq!(
        crate::release::get(&repo, "v1.0")
            .unwrap()
            .unwrap()
            .release
            .message,
        "First"
    );

    // A host without releases is left out.
    let script = Script::default().json(200, info());
    let client = Client::new(&script, base());
    assert_eq!(
        super::releases::fetch(&mut repo, "origin", &client).unwrap(),
        None
    );
}

#[test]
fn fetching_a_signed_copy_of_an_unsigned_release_adds_the_signature() {
    use crate::review::test_support::SoftwareSecurityKey;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let key = SoftwareSecurityKey::new(11);
    let global = dir.path().join("butter.toml");
    std::fs::write(
        &global,
        format!(
            "[user]\nname = \"Mohammad\"\nemail = \"m@example.com\"\n\
             [[review.reviewers]]\nname = \"Mohammad\"\nkey = {:?}\n",
            key.public_key().to_openssh().unwrap()
        ),
    )
    .unwrap();
    let mut repo = init_with_origin(&root, Some(&global));
    std::fs::write(root.join("README"), "hello").unwrap();
    snapshot(&mut repo).unwrap();
    let main = repo.working_copy_commit_id().unwrap();
    let statement = crate::release::statement(&repo, "v1.0", main, "First").unwrap();
    crate::release::create(&repo, &statement, None).unwrap();

    let signature = key.sign_in(
        crate::release::NAMESPACE,
        statement.encode().as_bytes(),
        true,
    );
    let signed = crate::release::file(&statement, Some(&signature));
    let script = Script::default()
        .json(200, info_with(&["releases"]))
        .json(200, json!({"releases": [signed]}));
    let client = Client::new(&script, base());
    let fetched = super::releases::fetch(&mut repo, "origin", &client)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.signed, ["v1.0"]);
    let here = crate::release::get(&repo, "v1.0").unwrap().unwrap();
    assert_eq!(
        here.signature,
        crate::release::Signature::SignedBy("Mohammad".to_owned())
    );
}

/// A repository whose `main` has a large file holding `contents`.
fn repo_with_large(dir: &std::path::Path, contents: &[u8]) -> (Repo, ObjectId, ObjectId) {
    let repo = init_with_origin(dir, None);
    std::fs::write(
        dir.join(".butter.toml"),
        "[large_files]\npatterns = [\"*.bin\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("video.bin"), contents).unwrap();
    drop(repo);
    let mut repo = Repo::open(dir, None, &mut || {}).unwrap();
    let main = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", main).unwrap();
    let large = ObjectId::hash(ObjectKind::Blob, contents);
    assert!(repo.store().contains_large(&large));
    (repo, main, large)
}

#[test]
fn a_push_uploads_the_large_files_the_host_lacks_and_never_packs_them() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _, large) = repo_with_large(dir.path(), b"large contents");

    // A host without the feature is refused before anything is sent.
    let script = Script::default().json(200, info());
    let client = Client::new(&script, base());
    let error = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(error.to_string().contains("doesn't support"), "{error}");

    let script = Script::default()
        .json(200, info_with(&["large-files"]))
        .json(200, json!({"missing": [large.to_hex()]}))
        .json(200, json!({}))
        .echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    let requests = script.requests.borrow();
    let check = requests
        .iter()
        .find(|r| r.url.ends_with("/large/check"))
        .unwrap();
    let asked: Value = serde_json::from_slice(&check.body).unwrap();
    assert_eq!(asked, json!({"ids": [large.to_hex()]}));
    let put = requests.iter().find(|r| r.method == "PUT").unwrap();
    assert!(
        put.url
            .ends_with(&format!("/butter/v1/large/{}", large.to_hex()))
    );
    assert_eq!(put.body, b"large contents");
    let pack = requests.iter().find(|r| r.url.ends_with("/push")).unwrap();
    assert!(!object_ids(&pack.body).contains(&large));
}

#[test]
fn a_push_uploads_again_a_large_file_the_host_dropped_and_tries_once_more() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _, large) = repo_with_large(dir.path(), b"large contents");
    let dropped = json!({"error": {
        "code": "missing_objects",
        "message": "objects are missing",
        "missing": [large.to_hex()],
    }});
    let script = Script::default()
        .json(200, info_with(&["large-files"]))
        .json(200, json!({"missing": []}))
        .json(409, dropped.clone())
        .json(200, json!({"missing": [large.to_hex()]}))
        .json(200, json!({}))
        .echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    let requests = script.requests.borrow();
    let puts = requests.iter().filter(|r| r.method == "PUT").count();
    let pushes = requests.iter().filter(|r| r.url.ends_with("/push")).count();
    assert_eq!((puts, pushes), (1, 2));
    drop(requests);

    // Only once: a host that still says it's missing fails the push.
    let other_dir = tempfile::tempdir().unwrap();
    let (mut repo, _, _) = repo_with_large(other_dir.path(), b"other contents");
    let other = ObjectId::hash(ObjectKind::Blob, b"other contents");
    let dropped = json!({"error": {
        "code": "missing_objects",
        "message": "objects are missing",
        "missing": [other.to_hex()],
    }});
    let script = Script::default()
        .json(200, info_with(&["large-files"]))
        .json(200, json!({"missing": []}))
        .json(409, dropped.clone())
        .json(200, json!({"missing": [other.to_hex()]}))
        .json(200, json!({}))
        .json(409, dropped);
    let client = Client::new(&script, base());
    let error = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(error, crate::Error::Host { status: 409, .. }),
        "{error}"
    );
}

#[test]
fn a_clone_downloads_the_large_files_it_checks_out() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main, large) = repo_with_large(source_dir.path(), b"large contents");
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let mut listed = bookmarks_json(&main);
    listed["default"] = json!("main");
    let script = Script::default()
        .json(200, listed)
        .pack(pack_of(&source, &main))
        .json(200, info_with(&["large-files"]))
        .raw(
            200,
            "application/octet-stream",
            b"large contents".to_vec(),
            false,
        );
    let client = Client::new(&script, base());
    let fetched = fetch::fetch(&mut repo, "origin", &client).unwrap();
    assert!(!repo.store().contains_large(&large));

    let mut download = |repo: &Repo, commit: &ObjectId| {
        let tree = repo.read_commit(commit)?.tree;
        let missing = crate::large::in_tree(repo, &tree, true)?;
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, large);
        assert_eq!(
            missing[0].meta,
            butter_store::hash_large(b"large contents").1
        );
        super::large::download(repo, &client, &missing).map(|_| ())
    };
    super::clone::finish(
        &mut repo,
        "origin",
        None,
        fetched.default_bookmark.as_deref(),
        &mut download,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("video.bin")).unwrap(),
        b"large contents"
    );
}

/// The large file `path` holding `contents`, as a tree names it.
fn large_file(path: &str, contents: &[u8]) -> crate::large::LargeFile {
    let (id, meta) = butter_store::hash_large(contents);
    crate::large::LargeFile {
        path: path.as_bytes().to_vec(),
        id,
        meta,
    }
}

fn sends(contents: &[u8]) -> Script {
    Script::default()
        .json(200, info_with(&["large-files"]))
        .raw(200, "application/octet-stream", contents.to_vec(), false)
}

#[test]
fn downloaded_large_files_must_match_their_entry() {
    let dir = tempfile::tempdir().unwrap();
    let repo = init_with_origin(dir.path(), None);
    let wanted = large_file("video.bin", b"the real thing");

    let script = sends(b"something else");
    let client = Client::new(&script, base());
    let error = super::large::download(&repo, &client, std::slice::from_ref(&wanted)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("video.bin with contents that aren't it"),
        "{error}"
    );
    assert!(repo.store().list_large().unwrap().is_empty());

    // Sent another large file that's here already: it stays.
    let (mine, _) = repo.store().write_large_from(&b"already mine"[..]).unwrap();
    let script = sends(b"already mine");
    let client = Client::new(&script, base());
    assert!(super::large::download(&repo, &client, std::slice::from_ref(&wanted)).is_err());
    assert!(repo.store().contains_large(&mine));
    assert!(!repo.store().contains_large(&wanted.id));

    // The right contents, but an entry whose SHA-256 isn't theirs.
    let mut lying = wanted.clone();
    lying.meta.sha256[0] ^= 1;
    let script = sends(b"the real thing");
    let client = Client::new(&script, base());
    assert!(super::large::download(&repo, &client, &[lying]).is_err());
    assert!(!repo.store().contains_large(&wanted.id));

    let script = sends(b"the real thing");
    let client = Client::new(&script, base());
    let bytes = super::large::download(&repo, &client, std::slice::from_ref(&wanted)).unwrap();
    assert_eq!(bytes, 14);
    assert_eq!(repo.store().large_meta(&wanted.id).unwrap(), wanted.meta);
}

#[test]
fn a_download_past_the_budget_asks_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = init_with_origin(dir.path(), None);
    let mut huge = large_file("disk.img", b"pretend");
    huge.meta.size = 64 << 30;
    let script = Script::default();
    let client = Client::new(&script, base());
    let error = super::large::download(&repo, &client, &[huge]).unwrap_err();
    assert!(error.to_string().contains("max_fetch_gib"), "{error}");
    assert!(script.requests.borrow().is_empty());
}

#[test]
fn pushing_a_release_needs_its_commit_on_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "README", "hello");
    let statement = crate::release::statement(&repo, "v1.0", main, "First").unwrap();
    let file = crate::release::create(&repo, &statement, None)
        .unwrap()
        .file;
    let names = ["v1.0".to_owned()];

    let script = Script::default().json(200, info());
    let client = Client::new(&script, base());
    let error = super::releases::push(&repo, "origin", &client, &names).unwrap_err();
    assert!(
        error.to_string().contains("doesn't support releases"),
        "{error}"
    );

    let script = Script::default().json(200, info_with(&["releases"]));
    let client = Client::new(&script, base());
    let error = super::releases::push(&repo, "origin", &client, &names).unwrap_err();
    assert!(error.to_string().contains("push a bookmark"), "{error}");

    // Once main is on the host, the release goes.
    let script = Script::default().json(200, info()).echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    let script = Script::default()
        .json(200, info_with(&["releases"]))
        .json(200, json!({}));
    let client = Client::new(&script, base());
    super::releases::push(&repo, "origin", &client, &names).unwrap();
    let requests = script.requests.borrow();
    let sent = requests.last().unwrap();
    assert!(sent.url.ends_with("/butter/v1/releases"), "{}", sent.url);
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body, json!({"releases": [file]}));
}

#[test]
fn info_lists_features_and_bad_ones_or_a_bad_default_are_refused() {
    let mut answer = info();
    answer["features"] = json!(["releases", "something-newer"]);
    let script = Script::default().json(200, answer);
    let found = Client::new(&script, base()).info().unwrap();
    assert!(found.supports("releases") && !found.supports("large-files"));

    for features in [json!(["Has Spaces"]), json!(["releases", "releases"])] {
        let mut answer = info();
        answer["features"] = features;
        let script = Script::default().json(200, answer);
        assert!(Client::new(&script, base()).info().is_err());
    }

    let main = ObjectId::from_bytes([1; 32]);
    let mut listed = bookmarks_json(&main);
    listed["default"] = json!("../etc");
    let script = Script::default().json(200, listed);
    assert!(Client::new(&script, base()).bookmarks().is_err());
}

#[test]
fn fetch_refuses_hostile_answers_and_stores_nothing() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let commit = source.read_commit(&main).unwrap();

    // Objects nobody asked for.
    let mut extra = PackWriter::new(Vec::new()).unwrap();
    extra.object(ObjectKind::Blob, b"unrequested").unwrap();
    let extra = {
        let pack = pack_of(&source, &main);
        let mut entries = Vec::new();
        pack::read(pack.as_slice(), &Limits::default(), |entry| {
            entries.push(entry);
            Ok(())
        })
        .unwrap();
        for entry in entries {
            if let Entry::Object { kind, body, .. } = entry {
                extra.object(kind, &body).unwrap();
            }
        }
        extra.finish().unwrap()
    };
    // A commit whose tree isn't sent.
    let mut missing = PackWriter::new(Vec::new()).unwrap();
    missing
        .object(ObjectKind::Commit, &commit.encode())
        .unwrap();
    let missing = missing.finish().unwrap();
    // A timeline segment, which fetches never carry.
    let mut timeline = PackWriter::new(Vec::new()).unwrap();
    let event = timeline::edit_event(timeline::person(&source), commit.tree, commit.tree);
    timeline.timeline(&commit.change_id, &[event]).unwrap();
    let timeline = timeline.finish().unwrap();

    for (pack, why) in [
        (extra, "weren't asked for"),
        (missing, "isn't earlier in the pack"),
        (timeline, "can't hold timeline segments"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = init_with_origin(dir.path(), None);
        let script = Script::default()
            .json(200, bookmarks_json(&main))
            .pack(pack);
        let err = fetch::fetch(&mut repo, "origin", &Client::new(&script, base()))
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{err}");
        assert!(!repo.store().contains(&main));
        assert!(repo.view().remote_bookmarks.is_empty());
    }

    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let duplicate = format!(
        r#"{{"bookmarks": {{"main": "{0}", "main": "{0}"}}}}"#,
        main.to_hex()
    );
    let answers = [
        (
            200,
            "application/json",
            duplicate.into_bytes(),
            false,
            "duplicate key",
        ),
        (302, "text/html", Vec::new(), false, "redirect"),
        (200, "application/json", b"{}".to_vec(), true, "compressed"),
        (
            200,
            "application/json",
            br#"{"bookmarks": {"Bad Name": "00"}}"#.to_vec(),
            false,
            "invalid bookmark name",
        ),
    ];
    for (status, content_type, body, encoded, why) in answers {
        let script = Script::default().raw(status, content_type, body, encoded);
        let err = fetch::fetch(&mut repo, "origin", &Client::new(&script, base()))
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{why}: {err}");
    }
}

#[test]
fn host_errors_keep_their_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = Script::default().json(
        404,
        json!({"error": {"code": "not_found", "message": "no such\nrepository"}}),
    );
    let err = fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap_err();
    match &err {
        crate::Error::Host { status, code, .. } => {
            assert_eq!((*status, code.as_str()), (404, "not_found"));
        }
        other => panic!("{other}"),
    }
    assert!(
        !err.to_string().contains('\n'),
        "control characters are escaped"
    );
}

#[test]
fn sign_in_signs_exactly_the_statement_for_this_host_and_repository() {
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let challenge = "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ";
    let script = Script::default()
        .json(200, json!({"challenge": challenge, "expires_in": 60}))
        .json(
            200,
            json!({"token": "tok", "expires_in": 600, "user": "essam"}),
        );
    let mut client = Client::new(&script, base());
    let signed = RefCell::new(String::new());
    client
        .sign_in(&public, &|statement| {
            signed.replace(statement.to_owned());
            Ok(SshSig::sign(
                &key,
                super::auth::NAMESPACE,
                HashAlg::Sha512,
                statement.as_bytes(),
            )
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap())
        })
        .unwrap();
    assert!(client.is_signed_in());
    let statement = signed.into_inner();
    let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
    let expected_start = format!(
        "butter host auth v1\nhost https://toasty.sh\nrepository /essam/project\nchallenge {challenge}\nkey {fingerprint}\ntime "
    );
    assert!(statement.starts_with(&expected_start), "{statement}");
    let requests = script.requests.borrow();
    let session: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(session["statement"], statement.as_str());
    let mut bare = key.public_key().clone();
    bare.set_comment("");
    assert_eq!(session["key"], bare.to_openssh().unwrap().trim());
    assert_eq!(session["key"].as_str().unwrap().split(' ').count(), 2);

    // A malformed challenge is never signed.
    for bad in [
        "short",
        "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9m\n",
        "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9m=",
    ] {
        let script = Script::default().json(200, json!({"challenge": bad, "expires_in": 60}));
        let mut client = Client::new(&script, base());
        let err = client
            .sign_in(&public, &|_| panic!("signed a bad challenge"))
            .unwrap_err();
        assert!(err.to_string().contains("malformed challenge"), "{err}");
    }
}

fn info() -> Value {
    json!({"protocol": 1, "limits": {
        "max_object_bytes": 67108864, "max_push_bytes": 2147483648_u64,
        "max_pack_objects": 10000000, "max_timeline_bytes": 16777216
    }})
}

/// The header and entries of a recorded push.
fn read_push(body: &[u8]) -> (Value, Vec<Entry>) {
    let len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
    let header: Value = serde_json::from_slice(&body[4..4 + len]).unwrap();
    let mut entries = Vec::new();
    pack::read(&body[4 + len..], &Limits::default(), |entry| {
        entries.push(entry);
        Ok(())
    })
    .unwrap();
    (header, entries)
}

#[test]
fn push_sends_objects_in_order_and_timelines_redacted_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "README", "hello");
    let change = repo.read_commit(&main).unwrap().change_id;
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    let prompt = timeline::event(
        repo.scanner(),
        timeline::person(&repo),
        EventKind::Prompt {
            text: format!("use {token}"),
        },
    );
    timeline::record(&repo, &change, &[prompt]).unwrap();

    let script = Script::default()
        .json(200, info())
        .json(200, bookmarks_json(&main));
    let client = Client::new(&script, base());
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.segments, 1);
    assert_eq!(resolve(&repo, "main@origin").unwrap(), main);

    let (header, entries) = {
        let requests = script.requests.borrow();
        assert_eq!(
            requests[1].url,
            "https://toasty.sh/essam/project/butter/v1/push"
        );
        read_push(&requests[1].body)
    };
    assert_eq!(
        header,
        json!({"bookmarks": [{"name": "main", "old": null, "new": main.to_hex()}]})
    );
    // Objects come dependencies first: blob, tree, commit.
    let kinds: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Object { kind, .. } => Some(kind.name()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["blob", "tree", "commit"]);
    let segment = entries
        .iter()
        .find_map(|entry| match entry {
            Entry::Timeline { events, .. } => Some(events.clone()),
            _ => None,
        })
        .unwrap();
    let text = format!("{segment:?}");
    assert!(!text.contains(&token), "{text}");
    assert!(text.contains("[auto-redacted: github-pat]"), "{text}");

    // Pushing again sends only events recorded since.
    let script = Script::default()
        .json(200, info())
        .json(200, bookmarks_json(&main));
    let client = Client::new(&script, base());
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.objects, pushed.segments), (0, 0));
    let (header, _) = read_push(&script.requests.borrow()[1].body);
    assert_eq!(header["bookmarks"][0]["old"], main.to_hex());
}

#[test]
fn a_stale_bookmark_leaves_everything_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "README", "hello");
    let script = Script::default().json(200, info()).json(
        409,
        json!({"error": {"code": "stale_bookmark", "message": "main moved", "bookmarks": {"main": null}}}),
    );
    let err = push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap_err();
    assert!(matches!(&err, crate::Error::Host { code, .. } if code == "stale_bookmark"));
    assert!(repo.view().remote_bookmarks.is_empty());
    // Only what was attempted is recorded, so a retry warns about
    // redactions; nothing counts as uploaded.
    let state: Value =
        serde_json::from_slice(&std::fs::read(repo.repo_dir().join("sync/origin.json")).unwrap())
            .unwrap();
    assert_eq!(state["uploaded"], json!({}));
    let leftovers: Vec<_> = std::fs::read_dir(repo.repo_dir())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".pack"))
        .collect();
    assert!(leftovers.is_empty());
    let _ = main;
}

/// A client signed in as `user`, with the sign-in answers taken from
/// `script` before the rest.
fn signed_in<'a>(script: &'a Script, user: &str) -> Client<'a> {
    script.answers.borrow_mut().push_front((
        200,
        "application/json",
        json!({"token": "tok", "expires_in": 600, "user": user})
            .to_string()
            .into_bytes(),
        false,
    ));
    script.answers.borrow_mut().push_front((
        200,
        "application/json",
        json!({"challenge": "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ", "expires_in": 60})
            .to_string()
            .into_bytes(),
        false,
    ));
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let mut client = Client::new(script, base());
    client
        .sign_in(&key.public_key().to_openssh().unwrap(), &|statement| {
            Ok(SshSig::sign(
                &key,
                super::auth::NAMESPACE,
                HashAlg::Sha512,
                statement.as_bytes(),
            )
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap())
        })
        .unwrap();
    client
}

/// `info()`, with the host listing the `timeline-deletion` feature.
fn info_deleting() -> Value {
    let mut info = info();
    info["features"] = json!(["timeline-deletion"]);
    info
}

/// The URLs of the DELETE requests `script` was sent.
fn deletes(script: &Script) -> Vec<String> {
    script
        .requests
        .borrow()
        .iter()
        .filter(|request| request.method == "DELETE")
        .map(|request| request.url.clone())
        .collect()
}

#[test]
fn a_reviewed_timeline_is_deleted_from_the_host_and_kept_here() {
    use crate::review::{self, test_support::SoftwareSecurityKey};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let key = SoftwareSecurityKey::new(11);
    let global = dir.path().join("butter.toml");
    std::fs::write(
        &global,
        format!(
            "[user]\nname = \"Mohammad\"\nemail = \"m@example.com\"\n\
             [[review.reviewers]]\nname = \"Mohammad\"\nkey = {:?}\n",
            key.public_key().to_openssh().unwrap()
        ),
    )
    .unwrap();
    let mut repo = init_with_origin(&root, Some(&global));
    std::fs::write(root.join("README"), "hello").unwrap();
    let main = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", main).unwrap();
    let change = repo.read_commit(&main).unwrap().change_id;
    let local = timeline::events(&repo, &change).unwrap();
    assert!(!local.is_empty());
    let path = format!("/butter/v1/timelines/{}", change.to_letters());

    // Unreviewed, its timeline goes to the host.
    let script = Script::default()
        .json(200, info_deleting())
        .json(200, bookmarks_json(&main));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.segments, 1);
    assert!(deletes(&script).is_empty());

    let review = |repo: &Repo, commit: &ObjectId| {
        let payload = review::payload(repo, commit).unwrap();
        let signature = key.sign(payload.encode().as_bytes(), true);
        review::record(repo, &payload, &signature).unwrap();
    };
    review(&repo, &main);

    // A host that can't delete keeps it, which the push says.
    let script = Script::default()
        .json(200, info())
        .json(200, bookmarks_json(&main));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.reviews, pushed.segments), (1, 0));
    assert_eq!((pushed.deleted_timelines, pushed.kept_timelines), (0, 1));

    // A host that refuses leaves the push successful, and is asked again.
    let script = Script::default()
        .json(200, info_deleting())
        .json(200, bookmarks_json(&main))
        .json(
            409,
            json!({"error": {"code": "not_reviewed", "message": ""}}),
        );
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.undeleted_timelines.len(), 1);
    assert_eq!(deletes(&script), [base().url.clone() + &path]);

    // Deleted from the host, kept here, and not asked for again.
    let script = Script::default()
        .json(200, info_deleting())
        .json(200, bookmarks_json(&main))
        .json(200, json!({}));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.segments, pushed.deleted_timelines), (0, 1));
    assert!(pushed.undeleted_timelines.is_empty());
    assert_eq!(timeline::events(&repo, &change).unwrap(), local);
    let script = Script::default()
        .json(200, info_deleting())
        .json(200, bookmarks_json(&main));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.deleted_timelines, 0);
    assert!(deletes(&script).is_empty());

    // Edited after its review, it's unreviewed: its new events go up, and
    // are deleted once it's reviewed again.
    std::fs::write(root.join("README"), "hello again").unwrap();
    snapshot(&mut repo).unwrap();
    let edited = repo.working_copy_commit_id().unwrap();
    assert_eq!(repo.read_commit(&edited).unwrap().change_id, change);
    bookmark::set(&mut repo, "main", edited).unwrap();
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .json(200, info_deleting())
        .json(ECHO_PUSH, json!(null));
    let client = signed_in(&script, "mohammad");
    let pushed = push::force_push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.segments, pushed.deleted_timelines), (1, 0));
    review(&repo, &edited);
    let script = Script::default()
        .json(200, info_deleting())
        .json(200, bookmarks_json(&edited))
        .json(200, json!({}));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.segments, pushed.deleted_timelines), (0, 1));
}

#[test]
fn a_push_warns_about_a_leftover_secret_file_and_leaves_it_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let global = dir.path().join("butter.toml");
    std::fs::write(
        &global,
        "[user]\nname = \"Mohammad\"\nemail = \"m@example.com\"\n",
    )
    .unwrap();
    let mut repo = init_with_origin(&root, Some(&global));
    std::fs::write(root.join("README"), "hello").unwrap();
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    std::fs::write(root.join("secret.env"), format!("TOKEN={token}\n")).unwrap();
    snapshot(&mut repo).unwrap();
    std::fs::remove_file(root.join("secret.env")).unwrap();
    let main = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", main).unwrap();
    let change = repo.read_commit(&main).unwrap().change_id;
    let local = timeline::events(&repo, &change).unwrap();
    let script = Script::default()
        .json(200, info())
        .json(200, bookmarks_json(&main));
    let client = signed_in(&script, "mohammad");
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.leftovers.len(), 1, "{:?}", pushed.leftovers);
    let (warned, leftover) = &pushed.leftovers[0];
    assert_eq!(
        (warned, leftover.path.as_slice()),
        (&change, b"secret.env".as_slice())
    );
    assert_eq!(timeline::events(&repo, &change).unwrap(), local);
    // The file's contents never went to the host.
    let sent = script.requests.borrow();
    let pack = sent
        .iter()
        .find(|request| request.url.ends_with("/push"))
        .map(|request| object_ids(&request.body))
        .expect("a push was sent");
    assert!(!pack.is_empty());
    assert!(!pack.contains(&leftover.object));
}

#[test]
fn a_push_answer_that_misplaces_a_bookmark_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "README", "hello");
    let elsewhere = ObjectId::from_bytes([9; 32]);
    let script = Script::default()
        .json(200, info())
        .json(200, json!({"bookmarks": {"main": elsewhere.to_hex()}}));
    let err = push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap_err();
    assert!(err.to_string().contains("doesn't show main"), "{err}");
    assert!(repo.view().remote_bookmarks.is_empty());

    // Bookmarks on commits the client doesn't have aren't recorded.
    let script = Script::default().json(200, info()).json(
        200,
        json!({"bookmarks": {"main": main.to_hex(), "other": elsewhere.to_hex()}}),
    );
    push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap();
    let recorded = &repo.view().remote_bookmarks["origin"];
    assert_eq!(recorded.keys().collect::<Vec<_>>(), ["main"]);
    crate::revision::visible_commits(&repo).unwrap();
}

#[test]
fn fetch_refuses_bookmarks_and_references_to_stored_objects_of_the_wrong_kind() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "README", "hello");
    let commit = repo.read_commit(&main).unwrap();

    // A bookmark at a tree the client has.
    let script = Script::default()
        .json(200, json!({"bookmarks": {"main": commit.tree.to_hex()}}))
        .pack(PackWriter::new(Vec::new()).unwrap().finish().unwrap());
    let err = fetch::fetch(&mut repo, "origin", &Client::new(&script, base()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("isn't a commit"), "{err}");

    // A commit whose parent is a stored blob.
    let readme = Tree::decode(&{
        let tree: Tree = repo.store().read(&commit.tree).unwrap();
        tree.encode()
    })
    .unwrap()
    .entries()[0]
        .id;
    let bad = Commit {
        parents: vec![readme],
        change_id: butter_store::ChangeId::random(),
        ..commit.clone()
    };
    let bad_id = ObjectId::hash(ObjectKind::Commit, &bad.encode());
    let mut pack = PackWriter::new(Vec::new()).unwrap();
    pack.object(ObjectKind::Commit, &bad.encode()).unwrap();
    let script = Script::default()
        .json(200, json!({"bookmarks": {"main": bad_id.to_hex()}}))
        .pack(pack.finish().unwrap());
    let err = fetch::fetch(&mut repo, "origin", &Client::new(&script, base()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("wrong kind"), "{err}");
    assert!(repo.view().remote_bookmarks.is_empty());
    crate::revision::visible_commits(&repo).unwrap();
}

#[test]
fn fetched_reviews_by_untrusted_keys_are_dropped() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let mut writer = PackWriter::new(Vec::new()).unwrap();
    let mut objects = Vec::new();
    pack::read(
        pack_of(&source, &main).as_slice(),
        &Limits::default(),
        |entry| {
            objects.push(entry);
            Ok(())
        },
    )
    .unwrap();
    for entry in objects {
        if let Entry::Object { kind, body, .. } = entry {
            writer.object(kind, &body).unwrap();
        }
    }
    for index in 0..300 {
        writer
            .review(&format!("butter review v1\nchange {index}\n-----BEGIN SSH SIGNATURE-----\nx\n-----END SSH SIGNATURE-----\n"))
            .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    let script = Script::default()
        .json(200, bookmarks_json(&main))
        .pack(writer.finish().unwrap());
    let fetched = fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).unwrap();
    assert_eq!(fetched.reviews, 0);
    assert!(!repo.repo_dir().join("reviews").exists());
}

#[test]
fn a_failed_fetch_keeps_nothing_it_staged() {
    let source_dir = tempfile::tempdir().unwrap();
    let (source, main) = repo_with_main(source_dir.path(), "README", "hello");
    let tree = source.read_commit(&main).unwrap().tree;
    let dir = tempfile::tempdir().unwrap();
    let mut repo = init_with_origin(dir.path(), None);
    // A valid pack for main, but a second bookmark at a tree.
    let script = Script::default()
        .json(
            200,
            json!({"bookmarks": {"main": main.to_hex(), "tree": tree.to_hex()}}),
        )
        .pack(pack_of(&source, &main));
    assert!(fetch::fetch(&mut repo, "origin", &Client::new(&script, base())).is_err());
    repo.store().flush().unwrap();
    assert!(!repo.store().contains(&main));
}

/// A timeline response with segments of (id, user, events).
fn segments_response(segments: &[(&str, &str, Vec<butter_store::Event>)]) -> Vec<u8> {
    let mut w = butter_store::encoding::Writer::default();
    w.varint(segments.len() as u64);
    for (id, user, events) in segments {
        w.str(id);
        w.str(user);
        w.i64(0);
        w.varint(events.len() as u64);
        for event in events {
            w.bytes(&event.encode());
        }
    }
    w.into_bytes()
}

fn prompt_at(repo: &Repo, millis: i64, text: &str) -> butter_store::Event {
    let mut event = timeline::event(
        repo.scanner(),
        timeline::person(repo),
        EventKind::Prompt {
            text: text.to_owned(),
        },
    );
    event.time.millis = millis;
    event
}

#[test]
fn locating_an_event_on_the_host_finds_every_copy_and_never_guesses() {
    use super::client::Segment;
    use super::redact::locate;

    let dir = tempfile::tempdir().unwrap();
    let repo = init_with_origin(dir.path(), None);
    // Two prompts in the same millisecond, then a third.
    let local = vec![
        prompt_at(&repo, 1, "first"),
        prompt_at(&repo, 1, "second"),
        prompt_at(&repo, 2, "third"),
    ];
    let on_host = |events: &[usize]| -> Vec<butter_store::Event> {
        events
            .iter()
            .map(|at| {
                let mut event = local[*at].clone();
                event.kind = EventKind::Prompt {
                    text: "[auto-redacted: host]".to_owned(),
                };
                event
            })
            .collect()
    };
    let segment = |id: &str, user: &str, events: &[usize]| Segment {
        id: id.to_owned(),
        user: user.to_owned(),
        events: on_host(events),
    };
    let place = |id: &str, at: u64| (id.to_owned(), at);

    // A first push and a later one.
    let pushes = vec![
        segment("other", "essam", &[0, 1, 2]),
        segment("s1", "mohammad", &[0, 1]),
        segment("s2", "mohammad", &[2]),
    ];
    assert_eq!(
        locate(&local, 0, &pushes, "mohammad").unwrap(),
        [place("s1", 0)]
    );
    assert_eq!(
        locate(&local, 1, &pushes, "mohammad").unwrap(),
        [place("s1", 1)]
    );
    assert_eq!(
        locate(&local, 2, &pushes, "mohammad").unwrap(),
        [place("s2", 0)]
    );
    assert!(locate(&local, 5, &pushes, "mohammad").is_err());

    // A push whose answer was lost, and its retry: both copies.
    let retried = vec![
        segment("s1", "mohammad", &[0, 1]),
        segment("s2", "mohammad", &[0, 1, 2]),
    ];
    assert_eq!(
        locate(&local, 1, &retried, "mohammad").unwrap(),
        [place("s1", 1), place("s2", 1)]
    );

    // A one-event segment that could be either look-alike: refuse.
    let ambiguous = vec![segment("s1", "mohammad", &[1])];
    let err = locate(&local, 1, &ambiguous, "mohammad").unwrap_err();
    assert!(err.to_string().contains("more than one place"), "{err}");
}

#[test]
fn redacting_on_the_host_sends_a_statement_for_exactly_that_event() {
    use super::redact;

    let dir = tempfile::tempdir().unwrap();
    let (repo, main) = repo_with_main(dir.path(), "README", "hello");
    let change = repo.read_commit(&main).unwrap().change_id;
    timeline::record(&repo, &change, &[prompt_at(&repo, 5, "a private address")]).unwrap();
    let local = timeline::events(&repo, &change).unwrap();
    let index = local.len() - 1;

    let script = Script::default().raw(
        200,
        "application/x-butter-timeline",
        segments_response(&[("seg-1", "mohammad", local.clone())]),
        false,
    );
    let client = signed_in(&script, "mohammad");
    let statements = redact::plan(&repo, &client, &change, index).unwrap();
    assert_eq!(statements.len(), 1);
    let statement = &statements[0];
    assert_eq!(
        (statement.segment.as_str(), statement.event),
        ("seg-1", index as u64)
    );
    let text = statement.encode();
    let expected = format!(
        "butter host redaction v1\nhost https://toasty.sh\nrepository /essam/project\n\
         change {}\nsegment seg-1\nevent {index}\nreviewer ",
        change.to_letters()
    );
    assert!(text.starts_with(&expected), "{text}");

    script
        .answers
        .borrow_mut()
        .push_back((200, "application/json", b"{}".to_vec(), false));
    redact::send(&client, statement, "SIGNATURE").unwrap();
    let requests = script.requests.borrow();
    let last = requests.last().unwrap();
    assert_eq!(
        last.url,
        format!(
            "https://toasty.sh/essam/project/butter/v1/timelines/{}/redact",
            change.to_letters()
        )
    );
    let body: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(
        body,
        json!({"segment": "seg-1", "event": index, "statement": text, "signature": "SIGNATURE"})
    );
}

#[test]
fn a_segment_id_that_could_inject_a_line_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main) = repo_with_main(dir.path(), "README", "hello");
    let change = repo.read_commit(&main).unwrap().change_id;
    let local = timeline::events(&repo, &change).unwrap();
    let script = Script::default().raw(
        200,
        "application/x-butter-timeline",
        segments_response(&[("s1\nevent 0", "mohammad", local)]),
        false,
    );
    let client = signed_in(&script, "mohammad");
    let err = super::redact::plan(&repo, &client, &change, 0).unwrap_err();
    assert!(err.to_string().contains("malformed timeline"), "{err}");
}

fn info_with_limit(max_push_bytes: u64) -> Value {
    json!({"protocol": 1, "limits": {
        "max_object_bytes": 67108864, "max_push_bytes": max_push_bytes,
        "max_pack_objects": 10000000, "max_timeline_bytes": 16777216
    }})
}

/// A repository with `count` commits in a line, each adding a file of
/// `size` bytes that doesn't compress, with `main` on the last.
fn repo_with_history(dir: &std::path::Path, count: usize, size: usize) -> (Repo, ObjectId) {
    let mut repo = init_with_origin(dir, None);
    for index in 0..count {
        let mut contents = Vec::with_capacity(size);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&index.to_be_bytes());
        let mut reader = hasher.finalize_xof();
        contents.resize(size, 0);
        reader.fill(&mut contents);
        std::fs::write(dir.join(format!("file{index}")), contents).unwrap();
        commit_files(&mut repo);
        crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    }
    let parent = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap()
        .parents[0];
    bookmark::set(&mut repo, "main", parent).unwrap();
    (repo, parent)
}

#[test]
fn a_push_too_large_for_the_host_goes_in_parts_held_by_upload_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_history(dir.path(), 5, 3900);
    let limit = 10_000;
    let script = Script::default()
        .json(200, info_with_limit(limit))
        .echo_push()
        .echo_push()
        .echo_push()
        .echo_push()
        .echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();

    let requests = script.requests.borrow();
    let pushes: Vec<(Value, Vec<Entry>, usize)> = requests
        .iter()
        .filter(|request| request.url.ends_with("/push"))
        .map(|request| {
            let (header, entries) = read_push(&request.body);
            (header, entries, request.body.len())
        })
        .collect();
    assert!(pushes.len() >= 3, "parts, the real update, and the cleanup");
    let names = |header: &Value| -> Vec<String> {
        header["bookmarks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|update| update["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let (parts, rest) = pushes.split_at(pushes.len() - 2);
    for (header, _, size) in parts {
        assert!(*size as u64 <= limit, "a part of {size} bytes");
        assert!(
            names(header)
                .iter()
                .all(|name| name.starts_with(push::UPLOAD_PREFIX))
        );
        assert!(
            header["bookmarks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|u| u["old"].is_null())
        );
    }
    // The real bookmark moves once, then the uploads are deleted.
    assert_eq!(names(&rest[0].0), ["main"]);
    assert_eq!(rest[0].0["bookmarks"][0]["new"], main.to_hex());
    let deleted = &rest[1].0["bookmarks"];
    assert!(
        deleted
            .as_array()
            .unwrap()
            .iter()
            .all(|u| u["new"].is_null())
    );
    assert_eq!(
        deleted.as_array().unwrap().len(),
        parts.iter().map(|(h, _, _)| names(h).len()).sum::<usize>()
    );

    // Every object went exactly once.
    let mut ids = Vec::new();
    for (_, entries, _) in &pushes {
        for entry in entries {
            if let Entry::Object { id, .. } = entry {
                ids.push(*id);
            }
        }
    }
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
    assert!(unique.contains(&main));

    // Upload bookmarks aren't recorded, and none are left to delete.
    let recorded = &repo.view().remote_bookmarks["origin"];
    assert_eq!(recorded.keys().collect::<Vec<_>>(), ["main"]);
    let state: Value =
        serde_json::from_slice(&std::fs::read(repo.repo_dir().join("sync/origin.json")).unwrap())
            .unwrap();
    assert_eq!(state["uploads"], json!({}));
}

#[test]
fn a_commit_larger_than_the_host_accepts_is_refused_up_front() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_history(dir.path(), 1, 20_000);
    let script = Script::default().json(200, info_with_limit(10_000));
    let err = push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("alone adds"), "{err}");
    assert_eq!(script.requests.borrow().len(), 1, "nothing was pushed");
}

/// The objects in a recorded push.
fn object_ids(body: &[u8]) -> Vec<ObjectId> {
    read_push(body)
        .1
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Object { id, .. } => Some(id),
            _ => None,
        })
        .collect()
}

/// The bookmark updates in a recorded push.
fn updates_of(body: &[u8]) -> Vec<Value> {
    read_push(body).0["bookmarks"].as_array().unwrap().clone()
}

/// The saved upload state for `origin`.
fn sync_state(repo: &Repo) -> Value {
    serde_json::from_slice(&std::fs::read(repo.repo_dir().join("sync/origin.json")).unwrap())
        .unwrap()
}

/// A host's error answer.
fn host_failure(code: &str) -> Value {
    json!({"error": {"code": code, "message": "no"}})
}

#[test]
fn an_interrupted_split_push_resumes_from_its_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_history(dir.path(), 5, 3900);
    // The first part goes through, then the host fails.
    let script = Script::default()
        .json(200, info_with_limit(10_000))
        .echo_push()
        .json(500, host_failure("internal"));
    let client = Client::new(&script, base());
    assert!(push::push(&mut repo, "origin", &client, &["main".to_owned()]).is_err());
    let (upload, first_objects) = {
        let requests = script.requests.borrow();
        assert_eq!(
            requests.len(),
            3,
            "nothing was deleted after a failure the host may recover from"
        );
        (
            updates_of(&requests[1].body)[0].clone(),
            object_ids(&requests[1].body),
        )
    };

    // The next push finds the upload where it was made and sends the rest.
    let mut on_host = serde_json::Map::new();
    on_host.insert(
        upload["name"].as_str().unwrap().to_owned(),
        upload["new"].clone(),
    );
    let script = Script::default()
        .json(200, json!({"bookmarks": on_host}))
        .json(200, info_with_limit(1_000_000))
        .echo_push()
        .echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 4);
    let rest = object_ids(&requests[2].body);
    assert!(rest.contains(&main));
    assert!(
        rest.iter().all(|id| !first_objects.contains(id)),
        "nothing is sent twice"
    );
    assert_eq!(
        updates_of(&requests[3].body),
        [json!({"name": upload["name"], "old": upload["new"], "new": null})]
    );
    assert_eq!(sync_state(&repo)["uploads"], json!({}));
}

#[test]
fn a_refused_split_push_deletes_the_uploads_it_made() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_history(dir.path(), 5, 3900);
    let script = Script::default()
        .json(200, info_with_limit(10_000))
        .echo_push()
        .json(403, host_failure("forbidden"))
        .echo_push();
    let client = Client::new(&script, base());
    let err = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(err, crate::Error::Host { status: 403, .. }),
        "{err}"
    );
    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 4);
    // Only the confirmed part is deleted, at the commit it was made for.
    let made = updates_of(&requests[1].body);
    let deleted = updates_of(&requests[3].body);
    assert_eq!(deleted.len(), made.len());
    for (made, deleted) in made.iter().zip(&deleted) {
        assert_eq!(deleted["name"], made["name"]);
        assert_eq!(deleted["old"], made["new"]);
        assert!(deleted["new"].is_null());
    }
    // The refused part's names stay recorded until a push sees the host
    // doesn't have them.
    let refused = updates_of(&requests[2].body);
    let uploads = sync_state(&repo)["uploads"].clone();
    assert_eq!(uploads.as_object().unwrap().len(), refused.len());
}

#[test]
fn a_split_push_signs_in_again_when_its_session_expires() {
    let dir = tempfile::tempdir().unwrap();
    // One commit per part: two uploads, then the real update.
    let (mut repo, main) = repo_with_history(dir.path(), 3, 3900);
    let challenge =
        json!({"challenge": "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ", "expires_in": 60});
    let session = |token: &str| json!({"token": token, "expires_in": 600, "user": "mohammad"});
    let script = Script::default()
        .json(200, challenge.clone())
        .json(200, session("first"))
        .json(200, info_with_limit(10_000))
        .echo_push()
        .json(401, host_failure("unauthenticated"))
        .json(200, challenge)
        .json(200, session("second"))
        .echo_push()
        .echo_push()
        .echo_push();
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let mut client = Client::new(&script, base());
    client
        .keep_signed_in(
            &public,
            Box::new(move |statement| {
                Ok(SshSig::sign(
                    &key,
                    super::auth::NAMESPACE,
                    HashAlg::Sha512,
                    statement.as_bytes(),
                )
                .unwrap()
                .to_pem(LineEnding::LF)
                .unwrap())
            }),
        )
        .unwrap();
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();

    let requests = script.requests.borrow();
    let token = |at: usize| {
        requests[at]
            .headers
            .iter()
            .find(|(name, _)| *name == "Authorization")
            .map(|(_, value)| value.clone())
    };
    // The refused part is sent again, whole, with the new session.
    assert_eq!(requests[7].body, requests[4].body);
    assert_eq!(token(4).as_deref(), Some("Butter-Session first"));
    assert_eq!(token(7).as_deref(), Some("Butter-Session second"));
    let moved = requests
        .iter()
        .filter(|request| request.url.ends_with("/push"))
        .any(|request| {
            updates_of(&request.body)
                == [json!({"name": "main", "old": null, "new": main.to_hex()})]
        });
    assert!(moved);
}

#[test]
fn reviews_and_timelines_too_large_for_the_last_push_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_history(dir.path(), 2, 1000);
    let first = repo.read_commit(&main).unwrap().parents[0];
    let words = "plain words ".repeat(400);
    for (at, commit) in [first, main].iter().enumerate() {
        let change = repo.read_commit(commit).unwrap().change_id;
        timeline::record(&repo, &change, &[prompt_at(&repo, at as i64, &words)]).unwrap();
    }

    // The second segment's push fails: the bookmark moved, so the next
    // push sends what's left.
    let script = Script::default()
        .json(200, info_with_limit(10_000))
        .echo_push()
        .json(500, host_failure("internal"));
    let client = Client::new(&script, base());
    let err = push::push(&mut repo, "origin", &client, &["main".to_owned()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("the next push sends them"), "{err}");
    assert_eq!(repo.view().remote_bookmarks["origin"]["main"], main);
    {
        let requests = script.requests.borrow();
        let (_, entries) = read_push(&requests[1].body);
        let segments = entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Timeline { .. }))
            .count();
        assert_eq!(segments, 1);
        assert_eq!(
            updates_of(&requests[2].body),
            [json!({"name": "main", "old": main.to_hex(), "new": main.to_hex()})]
        );
        assert!(object_ids(&requests[2].body).is_empty());
    }
    assert_eq!(sync_state(&repo)["pending"].as_array().unwrap().len(), 2);

    let script = Script::default()
        .json(200, info_with_limit(10_000))
        .echo_push();
    let client = Client::new(&script, base());
    let pushed = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!((pushed.objects, pushed.segments), (0, 1));
    let state = sync_state(&repo);
    assert_eq!(state["pending"], json!([]));
    assert_eq!(state["uploaded"].as_object().unwrap().len(), 2);
}

#[test]
fn leftover_uploads_this_push_doesnt_need_are_deleted_and_moved_ones_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "a.txt", "a");
    let script = Script::default().json(200, info()).echo_push();
    push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap();

    let other = "ab".repeat(32);
    let mut state = sync_state(&repo);
    state["uploads"] = json!({
        "butter-upload/a/0-0": main.to_hex(),
        "butter-upload/b/0-0": main.to_hex(),
        "butter-upload/c/0-0": main.to_hex(),
        "main": main.to_hex(),
    });
    std::fs::write(repo.repo_dir().join("sync/origin.json"), state.to_string()).unwrap();
    let script = Script::default()
        .json(
            200,
            json!({"bookmarks": {
                "main": main.to_hex(),
                "butter-upload/a/0-0": main.to_hex(),
                "butter-upload/b/0-0": other,
            }}),
        )
        .echo_push()
        .json(200, info())
        .echo_push();
    push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["main".to_owned()],
    )
    .unwrap();
    let requests = script.requests.borrow();
    // Only `a` is deleted: `b` moved, `c` is gone, and `main` isn't an upload.
    assert_eq!(
        updates_of(&requests[1].body),
        [json!({"name": "butter-upload/a/0-0", "old": main.to_hex(), "new": null})]
    );
    assert_eq!(sync_state(&repo)["uploads"], json!({}));
}

#[test]
fn bookmarks_cant_use_the_upload_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "a.txt", "a");
    let err = bookmark::set(&mut repo, "butter-upload/x", main).unwrap_err();
    assert!(
        matches!(err, crate::Error::ReservedBookmarkName(_)),
        "{err}"
    );
    let script = Script::default();
    let err = push::push(
        &mut repo,
        "origin",
        &Client::new(&script, base()),
        &["butter-upload/x".to_owned()],
    )
    .unwrap_err();
    assert!(
        matches!(err, crate::Error::ReservedBookmarkName(_)),
        "{err}"
    );
    assert!(script.requests.borrow().is_empty());
}

const CHALLENGE: &str = "q3X0lF3J1x2nYq8b6Hc1Qw8xP8l2eWb3vC6ZkT2s9mQ";

/// A client that signs in, and again whenever it needs to, with answers
/// the test scripted.
fn renewing(script: &Script) -> Client<'_> {
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let mut client = Client::new(script, base());
    client
        .keep_signed_in(
            &public,
            Box::new(move |statement| {
                Ok(SshSig::sign(
                    &key,
                    super::auth::NAMESPACE,
                    HashAlg::Sha512,
                    statement.as_bytes(),
                )
                .unwrap()
                .to_pem(LineEnding::LF)
                .unwrap())
            }),
        )
        .unwrap();
    client
}

fn session_for(token: &str, expires_in: u64) -> Value {
    json!({"token": token, "expires_in": expires_in, "user": "mohammad"})
}

fn authorization(request: &Recorded) -> Option<String> {
    request
        .headers
        .iter()
        .find(|(name, _)| *name == "Authorization")
        .map(|(_, value)| value.clone())
}

#[test]
fn a_push_signs_in_again_first_when_its_session_is_about_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_main(dir.path(), "a.txt", "a");
    let script = Script::default()
        .json(200, json!({"challenge": CHALLENGE, "expires_in": 60}))
        .json(200, session_for("short", 30))
        .json(200, info())
        .json(200, json!({"challenge": CHALLENGE, "expires_in": 60}))
        .json(200, session_for("fresh", 600))
        .echo_push();
    let client = renewing(&script);
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    let requests = script.requests.borrow();
    assert_eq!(
        authorization(&requests[2]).as_deref(),
        Some("Butter-Session short")
    );
    assert!(requests[5].url.ends_with("/push"));
    assert_eq!(
        authorization(&requests[5]).as_deref(),
        Some("Butter-Session fresh")
    );
}

#[test]
fn a_host_answering_401_gets_at_most_one_new_sign_in_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_main(dir.path(), "a.txt", "a");
    let script = Script::default()
        .json(200, json!({"challenge": CHALLENGE, "expires_in": 60}))
        .json(200, session_for("first", 600))
        .json(401, host_failure("unauthenticated"))
        .json(200, json!({"challenge": CHALLENGE, "expires_in": 60}))
        .json(200, session_for("second", 600))
        .json(200, info())
        .json(401, host_failure("unauthenticated"));
    let client = renewing(&script);
    let err = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(err, crate::Error::Host { status: 401, .. }),
        "{err}"
    );
    let challenges = script
        .requests
        .borrow()
        .iter()
        .filter(|request| request.url.ends_with("/auth/challenge"))
        .count();
    assert_eq!(challenges, 2);
}

#[test]
fn a_moved_bookmark_keeps_the_uploads_for_the_next_push() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_history(dir.path(), 3, 3900);
    let script = Script::default()
        .json(200, info_with_limit(10_000))
        .echo_push()
        .json(409, host_failure("stale_bookmark"));
    let client = Client::new(&script, base());
    let err = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(err, crate::Error::Host { status: 409, .. }),
        "{err}"
    );
    let requests = script.requests.borrow();
    assert_eq!(requests.len(), 3, "nothing was deleted");
    let made = updates_of(&requests[1].body).len();
    assert_eq!(
        sync_state(&repo)["uploads"].as_object().unwrap().len(),
        made
    );
}

#[test]
fn a_push_without_the_workspace_lock_takes_it_only_to_record() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_main(dir.path(), "a.txt", "a");
    repo.unlock_workspace();
    let script = Script::default().json(200, info()).echo_push();
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(repo.operation().description, "push to origin");
    assert!(Repo::try_open(dir.path(), None).unwrap().is_some());
}

#[test]
fn a_push_records_nothing_for_a_remote_removed_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _) = repo_with_main(dir.path(), "a.txt", "a");
    let before = repo.op_id();
    // Removed by another command after this push connected.
    std::fs::remove_file(repo.repo_dir().join("remotes.toml")).unwrap();
    let script = Script::default().json(200, info()).echo_push();
    let client = Client::new(&script, base());
    let error = push::push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(error.to_string().contains("removed or changed"), "{error}");
    assert_eq!(repo.op_id(), before);
}

#[test]
fn a_push_that_only_deletes_keeps_what_an_earlier_push_still_owes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, main) = repo_with_main(dir.path(), "a.txt", "a");
    bookmark::set(&mut repo, "old", main).unwrap();
    let script = Script::default().json(200, info()).echo_push();
    let client = Client::new(&script, base());
    push::push(
        &mut repo,
        "origin",
        &client,
        &["main".to_owned(), "old".to_owned()],
    )
    .unwrap();

    let mut state = sync_state(&repo);
    state["pending"] = json!([main.to_hex()]);
    std::fs::write(repo.repo_dir().join("sync/origin.json"), state.to_string()).unwrap();
    bookmark::delete(&mut repo, "old").unwrap();
    let script = Script::default()
        .json(200, info())
        .json(200, json!({"bookmarks": {"main": main.to_hex()}}));
    let client = Client::new(&script, base());
    push::push(&mut repo, "origin", &client, &["old".to_owned()]).unwrap();
    assert_eq!(sync_state(&repo)["pending"], json!([main.to_hex()]));
}

/// Pushes `main` to a host that takes it.
fn push_main(repo: &mut Repo) {
    let script = Script::default().json(200, info()).echo_push();
    let client = Client::new(&script, base());
    push::push(repo, "origin", &client, &["main".to_owned()]).unwrap();
}

/// The error from pushing `main`, which must not reach the host.
fn refused_main(repo: &mut Repo) -> String {
    let script = Script::default();
    let client = Client::new(&script, base());
    let error = push::push(repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(error, crate::Error::IncompleteCommits(_)),
        "{error}"
    );
    assert!(script.requests.borrow().is_empty());
    error.to_string()
}

#[test]
fn a_push_refuses_commits_without_changes_or_a_description() {
    use crate::rewrite::{describe, new_commit};

    let dir = tempfile::tempdir().unwrap();
    let (mut repo, first) = repo_with_main(dir.path(), "a.txt", "a");

    // The working copy `butter new` leaves, with neither.
    let empty = new_commit(&mut repo, String::new()).unwrap();
    bookmark::set(&mut repo, "main", empty).unwrap();
    let error = refused_main(&mut repo);
    assert!(error.contains("no changes and no description"), "{error}");
    let change = repo.read_commit(&empty).unwrap().change_id.to_letters();
    assert!(error.contains(&change[..8]), "{error}");
    let first_change = repo.read_commit(&first).unwrap().change_id.to_letters();
    assert!(!error.contains(&first_change[..8]), "{error}");

    let described = describe(&mut repo, empty, "Nothing".to_owned(), false).unwrap();
    bookmark::set(&mut repo, "main", described).unwrap();
    let error = refused_main(&mut repo);
    assert!(error.contains(": no changes\n"), "{error}");

    // Changes with a blank description, below a commit that has both.
    std::fs::write(dir.path().join("b.txt"), "b").unwrap();
    let changed = commit_files(&mut repo);
    let blank = describe(&mut repo, changed, " \n".to_owned(), false).unwrap();
    new_commit(&mut repo, String::new()).unwrap();
    std::fs::write(dir.path().join("c.txt"), "c").unwrap();
    let tip = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", tip).unwrap();
    let error = refused_main(&mut repo);
    assert!(error.contains(": no description\n"), "{error}");

    describe(&mut repo, blank, "Add b".to_owned(), false).unwrap();
    let tip = repo.working_copy_commit_id().unwrap();
    bookmark::set(&mut repo, "main", tip).unwrap();
    push_main(&mut repo);
}

#[test]
fn a_push_takes_a_merge_with_its_first_parents_files() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, first) = repo_with_main(dir.path(), "a.txt", "a");
    crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    std::fs::write(dir.path().join("b.txt"), "b").unwrap();
    let second = commit_files(&mut repo);
    let merge = Commit {
        parents: vec![second, first],
        change_id: butter_store::ChangeId::random(),
        description: "Merge".to_owned(),
        ..repo.read_commit(&second).unwrap()
    };
    let merge = repo.store().write(&merge).unwrap();
    bookmark::set(&mut repo, "main", merge).unwrap();
    push_main(&mut repo);
}

#[test]
fn work_on_an_empty_commit_the_remote_already_has_can_be_pushed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, first) = repo_with_main(dir.path(), "a.txt", "a");
    let empty = crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    std::fs::write(dir.path().join("b.txt"), "b").unwrap();
    let theirs = commit_files(&mut repo);
    // Published by a client that didn't check, behind one bookmark while
    // another is still on the commit before it.
    repo.transact("fetch from origin", None, |view| {
        let marks = [("main", first), ("theirs", theirs)]
            .map(|(name, id)| (name.to_owned(), id))
            .into();
        view.remote_bookmarks.insert("origin".to_owned(), marks);
        Ok(())
    })
    .unwrap();

    crate::rewrite::new_on(&mut repo, empty, String::new()).unwrap();
    std::fs::write(dir.path().join("c.txt"), "c").unwrap();
    let ours = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", ours).unwrap();
    push_main(&mut repo);
}

/// A repository whose `main` was pushed and then moved to a commit beside
/// it. Returns the pushed commit and the new one.
fn repo_with_diverged_main(dir: &std::path::Path) -> (Repo, ObjectId, ObjectId) {
    let (mut repo, base) = repo_with_main(dir, "a.txt", "a");
    crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    std::fs::write(dir.join("b.txt"), "b").unwrap();
    let theirs = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", theirs).unwrap();
    push_main(&mut repo);

    crate::rewrite::new_on(&mut repo, base, String::new()).unwrap();
    std::fs::write(dir.join("c.txt"), "c").unwrap();
    let ours = commit_files(&mut repo);
    bookmark::set(&mut repo, "main", ours).unwrap();
    (repo, theirs, ours)
}

#[test]
fn only_a_forced_push_drops_commits_from_a_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, theirs, ours) = repo_with_diverged_main(dir.path());
    let names = ["main".to_owned()];

    // Beside the remote's commit, and behind it. Another bookmark that does
    // descend from it changes nothing.
    let behind = repo.read_commit(&ours).unwrap().parents[0];
    bookmark::set(&mut repo, "other", theirs).unwrap();
    for target in [ours, behind] {
        bookmark::set(&mut repo, "main", target).unwrap();
        for names in [&names[..], &["main".to_owned(), "other".to_owned()]] {
            let script = Script::default();
            let client = Client::new(&script, base());
            let error = push::push(&mut repo, "origin", &client, names).unwrap_err();
            assert!(
                matches!(error, crate::Error::WouldOverwrite { .. }),
                "{error}"
            );
            assert!(script.requests.borrow().is_empty());
        }
    }

    for target in [ours, behind] {
        bookmark::set(&mut repo, "main", target).unwrap();
        let script = Script::default()
            .json(200, bookmarks_json(&theirs))
            .json(200, info())
            .echo_push();
        let client = Client::new(&script, base());
        let pushed = push::force_push(&mut repo, "origin", &client, &names).unwrap();
        assert_eq!(pushed.overwritten, [("main".to_owned(), theirs)]);
        assert_eq!(resolve(&repo, "main@origin").unwrap(), target);
    }
}

#[test]
fn a_forced_push_replaces_commits_never_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, _, ours) = repo_with_diverged_main(dir.path());
    let unseen = ObjectId::from_bytes([9; 32]);
    let script = Script::default()
        .json(200, bookmarks_json(&unseen))
        .json(200, info())
        .echo_push();
    let client = Client::new(&script, base());
    let pushed = push::force_push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap();
    assert_eq!(pushed.overwritten, [("main".to_owned(), unseen)]);
    let requests = script.requests.borrow();
    let sent = &requests.last().unwrap().body;
    assert_eq!(
        updates_of(sent),
        [json!({"name": "main", "old": unseen.to_hex(), "new": ours.to_hex(), "force": true})]
    );
    // The host may have dropped what it had before, so all of it goes.
    let parent = repo.read_commit(&ours).unwrap().parents[0];
    assert!(object_ids(sent).contains(&parent));
}

#[test]
fn a_forced_push_still_refuses_commits_without_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut repo, first) = repo_with_main(dir.path(), "a.txt", "a");
    let empty = crate::rewrite::new_commit(&mut repo, String::new()).unwrap();
    bookmark::set(&mut repo, "main", empty).unwrap();
    let script = Script::default().json(200, bookmarks_json(&first));
    let client = Client::new(&script, base());
    let error = push::force_push(&mut repo, "origin", &client, &["main".to_owned()]).unwrap_err();
    assert!(
        matches!(error, crate::Error::IncompleteCommits(_)),
        "{error}"
    );
}
