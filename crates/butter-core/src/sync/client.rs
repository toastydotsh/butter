//! The protocol's endpoints, as `docs/protocol.md` describes them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Read;
use std::time::{Duration, Instant};

use butter_store::ObjectId;
use butter_store::object::is_valid_bookmark_name;
use serde::de::{DeserializeOwned, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use ssh_key::{HashAlg, PublicKey};

use super::auth::Statement;
use super::remote::BaseUrl;
use super::transport::{Body, Request, Response, Transport};
use crate::error::{Error, Result};

/// The most read from any JSON response.
const MAX_JSON_BYTES: u64 = 64 << 20;

/// The most bookmarks accepted from a host.
pub const MAX_BOOKMARKS: usize = 100_000;

/// Makes an SSH signature over a sign-in statement.
pub type SignIn<'a> = Box<dyn Fn(&str) -> Result<String> + 'a>;

/// Talks to one repository on a host.
pub struct Client<'a> {
    transport: &'a dyn Transport,
    pub base: BaseUrl,
    token: RefCell<Option<String>>,
    /// The user the host signed us in as.
    user: RefCell<Option<String>>,
    /// The key and signer to sign in again with when a session expires.
    renew: Option<(String, SignIn<'a>)>,
    /// When the session ends, as the host said.
    expires: Cell<Option<Instant>>,
    /// When the client last signed in again.
    renewed: Cell<Option<Instant>>,
}

/// The least time between signing in again, so a host answering 401 to
/// everything gets at most one signature a minute.
const RENEW_INTERVAL: Duration = Duration::from_secs(60);

/// How long before a session ends a streamed request signs in again
/// first. A host checks the session when a request starts, but answers 401
/// before reading the body, which can look like a broken connection.
const RENEW_AHEAD: Duration = Duration::from_secs(120);

/// Makes a request body. Called again to resend a request after signing in
/// again, so a streamed body is opened anew.
pub type MakeBody<'b> = &'b dyn Fn() -> Result<Body>;

/// A host's limits for pushes, from `info`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Limits {
    pub max_object_bytes: u64,
    pub max_push_bytes: u64,
    pub max_pack_objects: u64,
    pub max_timeline_bytes: u64,
    /// The largest large file the host accepts, if it says.
    #[serde(default)]
    pub max_large_bytes: Option<u64>,
}

#[derive(Deserialize)]
struct Info {
    protocol: u64,
    limits: Limits,
    #[serde(default)]
    features: Vec<String>,
}

/// What a host says about itself.
#[derive(Debug, Clone)]
pub struct HostInfo {
    pub limits: Limits,
    /// The optional features it supports, such as `releases`. Unknown ones
    /// are kept, and ignored.
    pub features: Vec<String>,
}

impl HostInfo {
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|supported| supported == feature)
    }
}

/// The most optional features a host may list, and the longest name.
const MAX_FEATURES: usize = 64;
const MAX_FEATURE_LEN: usize = 64;

#[derive(Deserialize)]
struct Bookmarks {
    bookmarks: StrictMap,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    releases: Option<String>,
    #[serde(default)]
    reviews: Option<String>,
}

/// A repository's bookmarks on a host.
#[derive(Debug, Clone, Default)]
pub struct HostBookmarks {
    pub bookmarks: BTreeMap<String, ObjectId>,
    /// The bookmark a clone checks out, if the host names one.
    pub default: Option<String>,
    /// A value that changes whenever the host's releases do, if it sends
    /// one.
    pub releases: Option<String>,
    /// A value that changes whenever the host's reviews do, if it sends
    /// one.
    pub reviews: Option<String>,
}

/// Whether `value` is one a host may send to say what it has: 1 to 64
/// printable ASCII bytes without spaces.
fn is_state_value(value: &str) -> bool {
    (1..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

/// A JSON object of strings, refusing duplicate keys.
struct StrictMap(BTreeMap<String, String>);

impl<'de> Deserialize<'de> for StrictMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictMap;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of strings")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<StrictMap, A::Error> {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if entries.len() >= MAX_BOOKMARKS {
                        return Err(serde::de::Error::custom("too many entries"));
                    }
                    if entries.insert(key.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                    }
                }
                Ok(StrictMap(entries))
            }
        }
        deserializer.deserialize_map(StrictVisitor)
    }
}

#[derive(Deserialize)]
struct Challenge {
    challenge: String,
}

#[derive(Deserialize)]
struct Session {
    token: String,
    user: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Parses a bookmarks map from a host, checking every name and ID.
fn parse_bookmarks(map: StrictMap) -> Result<BTreeMap<String, ObjectId>> {
    let mut bookmarks = BTreeMap::new();
    for (name, id) in map.0 {
        if !is_valid_bookmark_name(&name) {
            return Err(Error::Sync(format!(
                "the host sent an invalid bookmark name {name:?}"
            )));
        }
        bookmarks.insert(name, parse_commit_id(&id)?);
    }
    Ok(bookmarks)
}

/// A commit ID from a host: 64 lowercase hex digits, not all zeros.
pub fn parse_commit_id(text: &str) -> Result<ObjectId> {
    let lowercase = text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match ObjectId::from_hex(text) {
        Some(id) if lowercase && text.len() == 64 && id != ObjectId::ROOT => Ok(id),
        _ => Err(Error::Sync(format!(
            "the host sent an invalid commit ID {text:?}"
        ))),
    }
}

impl<'a> Client<'a> {
    pub fn new(transport: &'a dyn Transport, base: BaseUrl) -> Self {
        Client {
            transport,
            base,
            token: RefCell::new(None),
            user: RefCell::new(None),
            renew: None,
            expires: Cell::new(None),
            renewed: Cell::new(None),
        }
    }

    /// Signs in again, unless there's no signer or the client did so less
    /// than [`RENEW_INTERVAL`] ago. Returns whether it did.
    fn renew(&self) -> Result<bool> {
        let Some((key, sign)) = &self.renew else {
            return Ok(false);
        };
        if self
            .renewed
            .get()
            .is_some_and(|at| at.elapsed() < RENEW_INTERVAL)
        {
            return Ok(false);
        }
        self.renewed.set(Some(Instant::now()));
        self.sign_in_with(key, sign)?;
        Ok(true)
    }

    pub fn is_signed_in(&self) -> bool {
        self.token.borrow().is_some()
    }

    /// Sends a request. If the session expired, signs in again, once, and
    /// resends it, so long operations such as a split push can finish.
    fn send(
        &self,
        method: &'static str,
        path: &str,
        content_type: &str,
        body: MakeBody,
    ) -> Result<Response> {
        let signed_in = self.is_signed_in();
        let auth = path.starts_with("/butter/v1/auth/");
        let first = body()?;
        let ending = self
            .expires
            .get()
            .is_some_and(|at| at.saturating_duration_since(Instant::now()) < RENEW_AHEAD);
        if signed_in && !auth && ending && matches!(first, Body::Reader(_)) {
            self.renew()?;
        }
        match self.send_once(method, path, content_type, first) {
            Err(Error::Host { status: 401, .. }) if signed_in && !auth && self.renew()? => {
                self.send_once(method, path, content_type, body()?)
            }
            other => other,
        }
    }

    fn send_once(
        &self,
        method: &'static str,
        path: &str,
        content_type: &str,
        body: Body,
    ) -> Result<Response> {
        let mut headers = vec![(
            "Accept",
            "application/json, application/x-butter-pack, application/octet-stream".to_owned(),
        )];
        if !matches!(body, Body::Empty) {
            headers.push(("Content-Type", content_type.to_owned()));
        }
        if let Some(token) = self.token.borrow().as_ref() {
            headers.push(("Authorization", format!("Butter-Session {token}")));
        }
        let response = self
            .transport
            .send(Request {
                method,
                url: self.base.endpoint(path),
                headers,
                body,
            })
            .map_err(|err| Error::Sync(format!("can't reach {}: {err}", self.base.url)))?;
        if response.encoded {
            return Err(Error::Sync(
                "the host compressed its response, which the protocol forbids".to_owned(),
            ));
        }
        if (300..400).contains(&response.status) {
            return Err(Error::Sync(format!(
                "the host redirected the request (HTTP {}); butter never follows redirects, so check the remote's URL",
                response.status
            )));
        }
        if response.status != 200 {
            return Err(host_error(response));
        }
        Ok(response)
    }

    fn json<T: DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let bytes = body.map(|value| value.to_string().into_bytes());
        let make = || {
            Ok(match &bytes {
                Some(bytes) => Body::Bytes(bytes.clone()),
                None => Body::Empty,
            })
        };
        let response = self.send(method, path, "application/json", &make)?;
        if response.content_type != "application/json" {
            return Err(Error::Sync(format!(
                "the host answered {path} with {:?}, not JSON",
                response.content_type
            )));
        }
        let bytes = read_limited(response.body, MAX_JSON_BYTES)?;
        serde_json::from_slice(&bytes)
            .map_err(|err| Error::Sync(format!("the host's answer to {path} isn't valid: {err}")))
    }

    /// The host's limits. Fails if it speaks another protocol version.
    pub fn info(&self) -> Result<HostInfo> {
        let info: Info = self.json("GET", "/butter/v1/info", None)?;
        if info.protocol != 1 {
            return Err(Error::Sync(format!(
                "the host speaks protocol version {}; this butter speaks version 1",
                info.protocol
            )));
        }
        let plain = |feature: &String| {
            !feature.is_empty()
                && feature.len() <= MAX_FEATURE_LEN
                && feature
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        let distinct = info
            .features
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        if info.features.len() > MAX_FEATURES
            || distinct != info.features.len()
            || !info.features.iter().all(plain)
        {
            return Err(Error::Sync(
                "the host lists features butter can't read".to_owned(),
            ));
        }
        Ok(HostInfo {
            limits: info.limits,
            features: info.features,
        })
    }

    /// Every bookmark on the host.
    pub fn bookmarks(&self) -> Result<BTreeMap<String, ObjectId>> {
        Ok(self.bookmarks_and_default()?.bookmarks)
    }

    /// Every bookmark on the host, and the one it names as the default.
    pub fn bookmarks_and_default(&self) -> Result<HostBookmarks> {
        let response: Bookmarks = self.json("GET", "/butter/v1/bookmarks", None)?;
        if let Some(name) = &response.default
            && !butter_store::object::is_valid_bookmark_name(name)
        {
            return Err(Error::Sync(
                "the host's default bookmark isn't a valid bookmark name".to_owned(),
            ));
        }
        Ok(HostBookmarks {
            bookmarks: parse_bookmarks(response.bookmarks)?,
            default: response.default,
            // One that isn't as the protocol describes is as good as none:
            // the client asks to find out.
            releases: response.releases.filter(|value| is_state_value(value)),
            reviews: response.reviews.filter(|value| is_state_value(value)),
        })
    }

    /// Signs in with `key`, an OpenSSH public key line. `sign` makes an SSH
    /// signature over a statement in the `butter-host-auth` namespace.
    pub fn sign_in(&mut self, key: &str, sign: &dyn Fn(&str) -> Result<String>) -> Result<()> {
        self.sign_in_with(key, sign)
    }

    /// Signs in like [`Client::sign_in`], and keeps `sign` to sign in again
    /// whenever the session expires.
    pub fn keep_signed_in(&mut self, key: &str, sign: SignIn<'a>) -> Result<()> {
        self.sign_in_with(key, &sign)?;
        self.renew = Some((key.to_owned(), sign));
        Ok(())
    }

    fn sign_in_with(&self, key: &str, sign: &dyn Fn(&str) -> Result<String>) -> Result<()> {
        let public = PublicKey::from_openssh(key.trim()).map_err(|err| {
            Error::Sync(format!("the sign-in key isn't an SSH public key: {err}"))
        })?;
        let key_line = {
            let mut public = public.clone();
            public.set_comment("");
            public
                .to_openssh()
                .map_err(|err| Error::Sync(err.to_string()))?
                .trim()
                .to_owned()
        };
        self.token.replace(None);
        let challenge: Challenge = self.json(
            "POST",
            "/butter/v1/auth/challenge",
            Some(json!({"key": key_line})),
        )?;
        let valid = challenge.challenge.len() == 43
            && challenge
                .challenge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err(Error::Sync(
                "the host sent a malformed challenge".to_owned(),
            ));
        }
        let statement = Statement {
            origin: self.base.origin.clone(),
            repository: self.base.path.clone(),
            challenge: challenge.challenge,
            key: public.fingerprint(HashAlg::Sha256).to_string(),
            time: crate::repo::now().millis,
        }
        .encode();
        let signature = sign(&statement)?;
        let session: Session = self.json(
            "POST",
            "/butter/v1/auth/session",
            Some(json!({"key": key_line, "statement": statement, "signature": signature})),
        )?;
        let token_ok = !session.token.is_empty()
            && session.token.len() <= 512
            && session.token.bytes().all(|b| b.is_ascii_graphic());
        if !token_ok {
            return Err(Error::Sync(
                "the host sent a malformed session token".to_owned(),
            ));
        }
        // Signing in again must not quietly become someone else.
        let previous = self.user.borrow().clone();
        if previous.is_some_and(|previous| previous != session.user) {
            return Err(Error::Sync(
                "the host signed us in again as a different user".to_owned(),
            ));
        }
        self.token.replace(Some(session.token));
        self.user.replace(Some(session.user));
        let lifetime = session.expires_in.unwrap_or(600).min(3600);
        self.expires
            .set(Instant::now().checked_add(Duration::from_secs(lifetime)));
        Ok(())
    }

    /// The user the host signed us in as, if signed in.
    pub fn user(&self) -> Option<String> {
        self.user.borrow().clone()
    }

    /// The segments of `change`'s timeline on the host, in the order it
    /// accepted them, or none if it has no timeline for the change.
    pub fn timeline(&self, change: &butter_store::ChangeId) -> Result<Vec<Segment>> {
        let path = format!("/butter/v1/timelines/{}", change.to_letters());
        let response = match self.send("GET", &path, "", &|| Ok(Body::Empty)) {
            Ok(response) => response,
            Err(Error::Host { status: 404, .. }) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        if response.content_type != "application/x-butter-timeline" {
            return Err(Error::Sync(
                "the host's timeline isn't a timeline".to_owned(),
            ));
        }
        let bytes = read_limited(response.body, 256 << 20)?;
        parse_timeline(&bytes)
            .ok_or_else(|| Error::Sync("the host sent a malformed timeline".to_owned()))
    }

    /// The events of `change`'s timeline the host has from the user we
    /// signed in as, in order. Used to confirm the host keeps a timeline
    /// before dropping the local copy.
    pub fn timeline_events_from_me(
        &self,
        change: &butter_store::ChangeId,
    ) -> Result<Vec<butter_store::Event>> {
        let Some(me) = self.user() else {
            return Ok(Vec::new());
        };
        Ok(self
            .timeline(change)?
            .into_iter()
            .filter(|segment| segment.user == me)
            .flat_map(|segment| segment.events)
            .collect())
    }

    /// Asks the host to remove an event's text, with a reviewer's signed
    /// statement, as made by [`super::redact::HostRedaction`].
    pub fn redact(
        &self,
        change: &butter_store::ChangeId,
        segment: &str,
        event: u64,
        statement: &str,
        signature: &str,
    ) -> Result<()> {
        let path = format!("/butter/v1/timelines/{}/redact", change.to_letters());
        let _: Value = self.json(
            "POST",
            &path,
            Some(json!({
                "segment": segment,
                "event": event,
                "statement": statement,
                "signature": signature,
            })),
        )?;
        Ok(())
    }

    /// Every release record the host has, as files: a record and its
    /// signature, if it has one. Only for hosts that list the `releases`
    /// feature.
    pub fn releases(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Releases {
            releases: Vec<String>,
        }
        let listed: Releases = self.json("GET", "/butter/v1/releases", None)?;
        if listed.releases.len() > crate::release::MAX_RELEASES {
            return Err(Error::Sync("the host lists too many releases".to_owned()));
        }
        Ok(listed.releases)
    }

    /// Sends release records, as files, for the host to keep.
    pub fn push_releases(&self, files: &[String]) -> Result<()> {
        let _: Value = self.json(
            "POST",
            "/butter/v1/releases",
            Some(json!({ "releases": files })),
        )?;
        Ok(())
    }

    /// Fetches a pack holding `wants`, for the caller to check and store.
    pub fn fetch(
        &self,
        wants: &[ObjectId],
        haves: &[ObjectId],
        reviews_for: &[String],
    ) -> Result<Box<dyn Read + Send>> {
        let body = json!({
            "wants": wants.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
            "haves": haves.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
            "reviews_for": reviews_for,
        });
        let body = body.to_string().into_bytes();
        let response = self.send("POST", "/butter/v1/fetch", "application/json", &|| {
            Ok(Body::Bytes(body.clone()))
        })?;
        if response.content_type != "application/x-butter-pack" {
            return Err(Error::Sync(format!(
                "the host answered a fetch with {:?}, not a pack",
                response.content_type
            )));
        }
        Ok(response.body)
    }

    /// Which of `ids`, large files, the host doesn't have for this
    /// repository. At most 1,000 at once.
    pub fn large_missing(&self, ids: &[ObjectId]) -> Result<Vec<ObjectId>> {
        #[derive(Deserialize)]
        struct Missing {
            missing: Vec<String>,
        }
        let answer: Missing = self.json(
            "POST",
            "/butter/v1/large/check",
            Some(json!({ "ids": ids.iter().map(ObjectId::to_hex).collect::<Vec<_>>() })),
        )?;
        let asked: std::collections::HashSet<&ObjectId> = ids.iter().collect();
        let mut missing = Vec::new();
        for hex in answer.missing {
            let id = ObjectId::from_hex(&hex)
                .filter(|id| asked.contains(id))
                .ok_or_else(|| {
                    Error::Sync("the host named a large file it wasn't asked about".to_owned())
                })?;
            missing.push(id);
        }
        Ok(missing)
    }

    /// Uploads a large file's contents, which `open` reads.
    pub fn put_large(
        &self,
        id: &ObjectId,
        open: &dyn Fn() -> Result<Box<dyn Read + Send>>,
    ) -> Result<()> {
        let path = format!("/butter/v1/large/{}", id.to_hex());
        let make = || Ok(Body::Reader(open()?));
        self.send("PUT", &path, "application/octet-stream", &make)?;
        Ok(())
    }

    /// Downloads a large file's contents, unchecked: the caller checks them
    /// against the ID.
    pub fn get_large(&self, id: &ObjectId) -> Result<Box<dyn Read + Send>> {
        let path = format!("/butter/v1/large/{}", id.to_hex());
        let response = self.send("GET", &path, "", &|| Ok(Body::Empty))?;
        if response.content_type != "application/octet-stream" {
            return Err(Error::Sync(format!(
                "the host answered for a large file with {:?}, not its contents",
                response.content_type
            )));
        }
        Ok(response.body)
    }

    /// Pushes bookmark updates with the pack `open` reads. `header` is the
    /// push header's JSON. Returns the host's bookmarks after the push.
    pub fn push(
        &self,
        header: &Value,
        open: &dyn Fn() -> Result<Box<dyn Read + Send>>,
    ) -> Result<BTreeMap<String, ObjectId>> {
        let header = header.to_string().into_bytes();
        let mut start = (header.len() as u32).to_be_bytes().to_vec();
        start.extend(header);
        let make = || {
            let body = std::io::Cursor::new(start.clone()).chain(open()?);
            Ok(Body::Reader(Box::new(body)))
        };
        let response = self.send(
            "POST",
            "/butter/v1/push",
            "application/x-butter-push",
            &make,
        )?;
        if response.content_type != "application/json" {
            return Err(Error::Sync(
                "the host's answer to a push isn't JSON".to_owned(),
            ));
        }
        let bytes = read_limited(response.body, MAX_JSON_BYTES)?;
        let result: Bookmarks = serde_json::from_slice(&bytes).map_err(|err| {
            Error::Sync(format!("the host's answer to a push isn't valid: {err}"))
        })?;
        parse_bookmarks(result.bookmarks)
    }
}

/// A segment of a change's timeline on a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// The host's name for it: 1 to 64 letters, digits, `-`, and `_`.
    pub id: String,
    /// Who uploaded it, as the host names them.
    pub user: String,
    pub events: Vec<butter_store::Event>,
}

/// Whether `id` is a segment ID as the protocol defines it. It goes into
/// signed statements, so nothing else may get through.
pub fn is_valid_segment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The segments of a timeline response, with every event checked to decode
/// and every segment ID checked.
fn parse_timeline(bytes: &[u8]) -> Option<Vec<Segment>> {
    let mut reader = butter_store::encoding::Reader::new(bytes);
    let count = reader.varint().ok()?;
    let mut segments = Vec::new();
    for _ in 0..count.min(100_000) {
        let id = reader.str().ok()?.to_owned();
        if !is_valid_segment_id(&id) {
            return None;
        }
        let user = reader.str().ok()?.to_owned();
        let _uploaded = reader.i64().ok()?;
        let count = reader.varint().ok()?;
        let mut events = Vec::new();
        for _ in 0..count {
            let body = reader.bytes().ok()?;
            let event = butter_store::Event::decode(body).ok()?;
            if !event.findings.is_empty() {
                return None;
            }
            events.push(event);
        }
        segments.push(Segment { id, user, events });
    }
    reader.finish().ok()?;
    Some(segments)
}

fn read_limited(body: Box<dyn Read + Send>, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    body.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::Sync(format!("reading the host's answer: {err}")))?;
    if bytes.len() as u64 > limit {
        return Err(Error::Sync("the host's answer is too large".to_owned()));
    }
    Ok(bytes)
}

/// The error a host reported.
fn host_error(response: Response) -> Error {
    let status = response.status;
    let parsed = read_limited(response.body, 1 << 20)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let field = |name: &str| {
        error
            .and_then(|error| error.get(name))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let missing = error
        .and_then(|error| error.get("missing"))
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .take(100)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Error::Host {
        status,
        code: field("code"),
        message: field("message"),
        missing,
    }
}
