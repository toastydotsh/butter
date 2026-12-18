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
    /// A challenge kept from an earlier command, to sign in with on the
    /// first request.
    kept: RefCell<Option<String>>,
    /// Whether this command sent the kept challenge.
    sent_kept: Cell<bool>,
    /// The challenge the host gave to keep for the next command.
    next: RefCell<Option<KeptChallenge>>,
    /// What the host said about itself, once asked.
    info: RefCell<Option<HostInfo>>,
    /// Someone already asking the host about itself, to wait for instead
    /// of asking again.
    info_asked: RefCell<Option<InfoAsked<'a>>>,
}

/// Waits for an answer to `info` asked elsewhere, such as on another
/// thread while a command starts. `None` means it has none to give.
pub type InfoAsked<'a> = Box<dyn FnOnce() -> Option<HostInfo> + 'a>;

/// A challenge a host gave to sign in with later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptChallenge {
    pub challenge: String,
    /// How long it stays good, in seconds from when it was given.
    pub expires_in: u64,
}

/// The largest push pack sent from memory rather than streamed: 1 MiB.
const SMALL_PUSH_BYTES: u64 = 1 << 20;

/// The longest a kept challenge is trusted to stay good: 30 days.
const MAX_KEPT_SECS: u64 = 30 * 24 * 3600;

/// Whether `challenge` is 43 characters of unpadded base64url.
fn is_challenge(challenge: &str) -> bool {
    challenge.len() == 43
        && challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `token` can be a session token.
fn is_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 512 && token.bytes().all(|b| b.is_ascii_graphic())
}

/// Unpadded base64url.
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..=chunk.len() {
            out.push(ALPHABET[(group >> (18 - 6 * index)) as usize & 63] as char);
        }
    }
    out
}

/// Decodes `%XX` in a header value, or `None` if it isn't UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = value.get(at + 1..at + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The least time between signing in again, so a host answering 401 to
/// everything gets at most one signature a minute.
const RENEW_INTERVAL: Duration = Duration::from_secs(60);

/// How long before a session ends a request with a body signs in again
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
    #[serde(default)]
    next_challenge: Option<String>,
    #[serde(default)]
    next_expires_in: Option<u64>,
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

/// Checks a host's bookmarks answer.
fn host_bookmarks(response: Bookmarks) -> Result<HostBookmarks> {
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

/// An OpenSSH public key line without its comment, as hosts take it, and
/// the key's SHA-256 fingerprint.
fn key_line(key: &str) -> Result<(String, String)> {
    let mut public = PublicKey::from_openssh(key.trim())
        .map_err(|err| Error::Sync(format!("the sign-in key isn't an SSH public key: {err}")))?;
    public.set_comment("");
    let line = public
        .to_openssh()
        .map_err(|err| Error::Sync(err.to_string()))?
        .trim()
        .to_owned();
    Ok((line, public.fingerprint(HashAlg::Sha256).to_string()))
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
            kept: RefCell::new(None),
            sent_kept: Cell::new(false),
            next: RefCell::new(None),
            info: RefCell::new(None),
            info_asked: RefCell::new(None),
        }
    }

    /// Has [`Client::info`] wait for `asked` rather than ask the host.
    pub fn info_from(&self, asked: InfoAsked<'a>) {
        self.info_asked.replace(Some(asked));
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

    /// Whether this command sent the challenge it was given to sign in
    /// with, which is no good to another.
    pub fn sent_kept_challenge(&self) -> bool {
        self.sent_kept.get()
    }

    /// The challenge the host gave to keep for the next command, if any.
    pub fn next_challenge(&self) -> Option<KeptChallenge> {
        self.next.borrow().clone()
    }

    /// Keeps a host's challenge for the next command, if it's one.
    fn keep_next(&self, challenge: Option<String>, expires_in: Option<u64>) {
        if let (Some(challenge), Some(expires_in)) = (challenge, expires_in)
            && is_challenge(&challenge)
        {
            self.next.replace(Some(KeptChallenge {
                challenge,
                expires_in: expires_in.min(MAX_KEPT_SECS),
            }));
        }
    }

    /// Starts the session a host said it started, checking it as one from
    /// `auth/session`.
    fn start_session(&self, token: String, user: String, expires_in: Option<u64>) -> Result<()> {
        if !is_token(&token) {
            return Err(Error::Sync(
                "the host sent a malformed session token".to_owned(),
            ));
        }
        // Signing in again must not quietly become someone else.
        let previous = self.user.borrow().clone();
        if previous.is_some_and(|previous| previous != user) {
            return Err(Error::Sync(
                "the host signed us in again as a different user".to_owned(),
            ));
        }
        self.token.replace(Some(token));
        self.user.replace(Some(user));
        let lifetime = expires_in.unwrap_or(600).min(3600);
        self.expires
            .set(Instant::now().checked_add(Duration::from_secs(lifetime)));
        Ok(())
    }

    /// Sends a request that signs in with the kept `challenge`, as the
    /// protocol's "Signing in with a request" describes. `None` means the
    /// host refused the sign-in, and the caller signs in the usual way.
    fn send_signing_in(
        &self,
        method: &'static str,
        path: &str,
        content_type: &str,
        body: Body,
        challenge: String,
    ) -> Result<Option<Response>> {
        let Some((key, sign)) = &self.renew else {
            return Ok(None);
        };
        let has_body = !matches!(body, Body::Empty);
        let (key_line, fingerprint) = key_line(key)?;
        let statement = Statement {
            origin: self.base.origin.clone(),
            repository: self.base.path.clone(),
            challenge,
            key: fingerprint,
            time: crate::repo::now().millis,
        }
        .encode();
        let signature = sign(&statement)?;
        let signed = json!({"key": key_line, "statement": statement, "signature": signature});
        let header = format!("Butter-Signed {}", base64url(signed.to_string().as_bytes()));
        self.sent_kept.set(true);
        let response = match self.send_with(method, path, content_type, body, Some(header)) {
            Err(Error::Host { status: 401, .. }) => return Ok(None),
            // A host that refuses the sign-in may close the connection
            // before it has read a body, which looks like this.
            Err(Error::Sync(_)) if has_body => return Ok(None),
            other => other?,
        };
        let header = |name: &str| {
            response
                .headers
                .iter()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.clone())
        };
        let number = |name: &str| header(name).and_then(|value| value.parse::<u64>().ok());
        let user = header("butter-session-user").and_then(|user| percent_decode(&user));
        match (header("butter-session"), user) {
            (Some(token), Some(user)) => {
                self.start_session(token, user, number("butter-session-expires-in"))?;
                self.renewed.set(Some(Instant::now()));
                self.keep_next(
                    header("butter-next-challenge"),
                    number("butter-next-challenge-expires-in"),
                );
            }
            // A host that answered without signing in, such as one that
            // serves a public repository to anyone.
            _ => {
                self.renew()?;
            }
        }
        Ok(Some(response))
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
        let auth = path.starts_with("/butter/v1/auth/");
        let first = body()?;
        // The first request of a command with a kept challenge signs in.
        // `info` needs no session, so a host doesn't start one for it.
        let open = auth || path == "/butter/v1/info";
        let kept = if open || self.is_signed_in() {
            None
        } else {
            self.kept.take()
        };
        let first = match kept {
            Some(_) if matches!(first, Body::Reader(_)) => {
                self.renew()?;
                first
            }
            Some(challenge) => {
                if let Some(response) =
                    self.send_signing_in(method, path, content_type, first, challenge)?
                {
                    return Ok(response);
                }
                self.renew()?;
                body()?
            }
            None => first,
        };
        let signed_in = self.is_signed_in();
        let ending = self
            .expires
            .get()
            .is_some_and(|at| at.saturating_duration_since(Instant::now()) < RENEW_AHEAD);
        if signed_in && !auth && ending && !matches!(first, Body::Empty) {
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
        let session = self
            .token
            .borrow()
            .as_ref()
            .map(|token| format!("Butter-Session {token}"));
        self.send_with(method, path, content_type, body, session)
    }

    fn send_with(
        &self,
        method: &'static str,
        path: &str,
        content_type: &str,
        body: Body,
        authorization: Option<String>,
    ) -> Result<Response> {
        let mut headers = vec![(
            "Accept",
            "application/json, application/x-butter-pack, application/octet-stream".to_owned(),
        )];
        if !matches!(body, Body::Empty) {
            headers.push(("Content-Type", content_type.to_owned()));
        }
        if let Some(authorization) = authorization {
            headers.push(("Authorization", authorization));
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
        if let Some((_, timing)) = response
            .headers
            .iter()
            .find(|(name, _)| name == "server-timing")
        {
            crate::trace::note(path, timing);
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

    /// The host's limits and features, asked for once. Fails if it speaks
    /// another protocol version.
    pub fn info(&self) -> Result<HostInfo> {
        if let Some(info) = self.info.borrow().as_ref() {
            return Ok(info.clone());
        }
        let asked = self.info_asked.take().and_then(|asked| asked());
        let info = match asked {
            Some(info) => info,
            None => self.ask_info()?,
        };
        self.info.replace(Some(info.clone()));
        Ok(info)
    }

    fn ask_info(&self) -> Result<HostInfo> {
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
        host_bookmarks(response)
    }

    /// What the host said about itself, if this client has asked.
    pub fn known_info(&self) -> Option<HostInfo> {
        self.info.borrow().clone()
    }

    /// Asks for the host's bookmarks and, in the same answer, a pack of
    /// what they reach that `haves` don't, as the protocol's "Sync"
    /// describes. `None` means the host doesn't serve it, or the
    /// repository isn't there, which asking for the bookmarks tells apart.
    pub fn sync(
        &self,
        haves: &[ObjectId],
    ) -> Result<Option<(HostBookmarks, Box<dyn Read + Send>)>> {
        let body = json!({
            "haves": haves.iter().map(ObjectId::to_hex).collect::<Vec<_>>(),
        });
        let body = body.to_string().into_bytes();
        let sent = self.send("POST", "/butter/v1/sync", "application/json", &|| {
            Ok(Body::Bytes(body.clone()))
        });
        let mut response = match sent {
            Err(Error::Host { status: 404, .. }) => return Ok(None),
            other => other?,
        };
        if response.content_type != "application/x-butter-sync" {
            return Err(Error::Sync(format!(
                "the host answered a sync with {:?}",
                response.content_type
            )));
        }
        let truncated = |err: std::io::Error| {
            Error::Sync(format!("the host's answer to a sync was cut short: {err}"))
        };
        let mut length = [0u8; 4];
        response.body.read_exact(&mut length).map_err(truncated)?;
        let length = u64::from(u32::from_be_bytes(length));
        if length > MAX_JSON_BYTES {
            return Err(Error::Sync(
                "the host's bookmarks are larger than butter reads".to_owned(),
            ));
        }
        let mut listed = vec![0u8; length as usize];
        response.body.read_exact(&mut listed).map_err(truncated)?;
        let listed: Bookmarks = serde_json::from_slice(&listed).map_err(|err| {
            Error::Sync(format!(
                "the host's bookmarks in a sync aren't valid: {err}"
            ))
        })?;
        Ok(Some((host_bookmarks(listed)?, response.body)))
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

    /// Like [`Client::keep_signed_in`], but signs in with the client's
    /// first request, using `challenge`, which the host gave an earlier
    /// command to keep. If the host refuses it, the client signs in the
    /// usual way then.
    pub fn sign_in_with_kept(
        &mut self,
        key: &str,
        sign: SignIn<'a>,
        challenge: &str,
    ) -> Result<()> {
        if !is_challenge(challenge) {
            return self.keep_signed_in(key, sign);
        }
        key_line(key)?;
        self.renew = Some((key.to_owned(), sign));
        self.kept.replace(Some(challenge.to_owned()));
        Ok(())
    }

    fn sign_in_with(&self, key: &str, sign: &dyn Fn(&str) -> Result<String>) -> Result<()> {
        let (key_line, fingerprint) = key_line(key)?;
        self.token.replace(None);
        let challenge: Challenge = self.json(
            "POST",
            "/butter/v1/auth/challenge",
            Some(json!({"key": key_line})),
        )?;
        if !is_challenge(&challenge.challenge) {
            return Err(Error::Sync(
                "the host sent a malformed challenge".to_owned(),
            ));
        }
        let statement = Statement {
            origin: self.base.origin.clone(),
            repository: self.base.path.clone(),
            challenge: challenge.challenge,
            key: fingerprint,
            time: crate::repo::now().millis,
        }
        .encode();
        let signature = sign(&statement)?;
        let session: Session = self.json(
            "POST",
            "/butter/v1/auth/session",
            Some(json!({"key": key_line, "statement": statement, "signature": signature})),
        )?;
        self.start_session(session.token, session.user, session.expires_in)?;
        self.keep_next(session.next_challenge, session.next_expires_in);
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

    /// Pushes bookmark updates with the pack `open` reads, of `pack_bytes`
    /// bytes. `header` is the push header's JSON. Returns the host's
    /// bookmarks after the push.
    pub fn push(
        &self,
        header: &Value,
        open: &dyn Fn() -> Result<Box<dyn Read + Send>>,
        pack_bytes: u64,
    ) -> Result<BTreeMap<String, ObjectId>> {
        let header = header.to_string().into_bytes();
        let mut start = (header.len() as u32).to_be_bytes().to_vec();
        start.extend(header);
        // A small pack is sent from memory, not streamed, so the request
        // can be the one that signs in, and be sent again if it must.
        let small = if pack_bytes <= SMALL_PUSH_BYTES {
            let mut body = start.clone();
            open()?
                .take(SMALL_PUSH_BYTES + 1)
                .read_to_end(&mut body)
                .map_err(|err| Error::Sync(format!("reading the push pack: {err}")))?;
            Some(body)
        } else {
            None
        };
        let make = || match &small {
            Some(body) => Ok(Body::Bytes(body.clone())),
            None => {
                let body = std::io::Cursor::new(start.clone()).chain(open()?);
                Ok(Body::Reader(Box::new(body)))
            }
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
