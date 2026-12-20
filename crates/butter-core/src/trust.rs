//! Trust grants: a person's signed statement that an agent's work doesn't
//! need review.
//!
//! A grant names an agent, and applies in every repository. It's signed like
//! a review, with a trusted reviewer's security key, but in its own
//! namespace, so a review signature can never be used as a grant.
//!
//! Agent names come from timeline events, which any local process can
//! record, so a grant waives review for work under that name; it doesn't
//! prove which agent did the work. Butter shows such commits as trusted,
//! never as reviewed.
//!
//! Grants are files in `~/.butter/trust/<id>`. Revoking one deletes it.
//! Grants don't expire, so a copy kept by an agent and put back counts again
//! until it's revoked again.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::write_atomic;
use butter_store::{Actor, Event, EventKind};

use crate::error::{Error, Result, io_error};
use crate::repo::Repo;
use crate::review::{
    Reviewer, read_signed_file, split_signed, trusted_reviewers, verify_signature,
};

/// The SSH signature namespace for trust grants.
pub const NAMESPACE: &str = "butter-trust";

const HEADER: &str = "butter trust v1";

/// The most grant files read.
const MAX_GRANTS: usize = 1000;

/// A statement that `agent`'s work doesn't need review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// A random ID, so each grant can be revoked on its own.
    pub id: String,
    /// The agent's name, as recorded in timelines.
    pub agent: String,
    pub issuer_name: String,
    pub issuer_email: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Grant {
    pub fn encode(&self) -> String {
        format!(
            "{HEADER}\nid {}\nagent {}\nissuer {}\nemail {}\ntime {}\n",
            self.id, self.agent, self.issuer_name, self.issuer_email, self.time
        )
    }

    /// Decodes a grant, accepting only the exact text [`Grant::encode`]
    /// makes.
    fn decode(text: &str) -> Option<Grant> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != HEADER {
            return None;
        }
        let mut field = |name: &str| lines.next()?.strip_prefix(name)?.strip_prefix(' ');
        let grant = Grant {
            id: field("id")?.to_owned(),
            agent: field("agent")?.to_owned(),
            issuer_name: field("issuer")?.to_owned(),
            issuer_email: field("email")?.to_owned(),
            time: field("time")?.parse().ok()?,
        };
        let valid_id = grant.id.len() == 32
            && grant
                .id
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let canonical = lines.next().is_none() && valid_id && grant.encode() == text;
        canonical.then_some(grant)
    }
}

/// A grant whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedGrant {
    pub grant: Grant,
    /// The trusted reviewer who signed it.
    pub issuer: Reviewer,
}

/// A new grant for `agent`, issued by you now.
pub fn grant(repo: &Repo, agent: &str) -> Result<Grant> {
    let me = repo.signature();
    if agent.trim().is_empty() {
        return Err(Error::Review("an agent's name can't be empty".to_owned()));
    }
    for field in [agent, &me.name, &me.email] {
        if field.contains(['\n', '\r']) {
            return Err(Error::Review(
                "names and emails can't contain line breaks".to_owned(),
            ));
        }
    }
    Ok(Grant {
        id: random_id(),
        agent: agent.to_owned(),
        issuer_name: me.name,
        issuer_email: me.email,
        time: me.timestamp.millis,
    })
}

/// Checks a signature over `grant` and stores it in `dir`, normally
/// [`default_dir`].
pub fn record(repo: &Repo, dir: &Path, grant: &Grant, signature: &str) -> Result<TrustedGrant> {
    let text = grant.encode();
    let (reviewers, _) = trusted_reviewers(repo)?;
    let issuer = verify_signature(NAMESPACE, &text, signature, &reviewers)
        .map_err(|why| Error::Review(format!("the grant's signature {why}")))?;
    if !issuer.grants {
        return Err(Error::Review(format!(
            "{} can't grant trust; set `grants = true` on their reviewer entry",
            issuer.name
        )));
    }
    let mut file = text.into_bytes();
    file.extend_from_slice(signature.trim_end().as_bytes());
    file.push(b'\n');

    let context = || format!("recording a grant in {}", dir.display());
    crate::sys::dir_builder(0o700)
        .recursive(true)
        .create(dir)
        .map_err(io_error(context()))?;
    write_atomic(&dir.join(&grant.id), &file).map_err(io_error(context()))?;
    Ok(TrustedGrant {
        grant: grant.clone(),
        issuer,
    })
}

/// Every grant in `dir` that verifies against the trusted reviewers, oldest
/// first.
pub fn grants(repo: &Repo, dir: &Path) -> Result<Vec<TrustedGrant>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let (reviewers, _) = trusted_reviewers(repo)?;
    let mut found = Vec::new();
    for entry in entries.take(MAX_GRANTS) {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let Some(file) = read_signed_file(&entry.path()) else {
            continue;
        };
        let Some((text, signature)) = split_signed(&file) else {
            continue;
        };
        let Some(grant) = Grant::decode(text) else {
            continue;
        };
        // A grant must be in the file named for it, so revoking by ID
        // removes it.
        if entry.file_name().to_str() != Some(grant.id.as_str()) {
            continue;
        }
        if let Ok(issuer) = verify_signature(NAMESPACE, text, signature, &reviewers)
            && issuer.grants
        {
            found.push(TrustedGrant { grant, issuer });
        }
    }
    found.sort_by_key(|grant| grant.grant.time);
    Ok(found)
}

/// Revokes every grant in `dir` for `agent`, signed or not, and returns how
/// many there were.
pub fn revoke(dir: &Path, agent: &str) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let mut revoked = 0;
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let grant = read_signed_file(&entry.path())
            .and_then(|file| split_signed(&file).and_then(|(text, _)| Grant::decode(text)));
        if grant.is_some_and(|grant| grant.agent == agent) {
            let path = entry.path();
            fs::remove_file(&path).map_err(io_error(format!("removing {}", path.display())))?;
            revoked += 1;
        }
    }
    Ok(revoked)
}

/// If every edit in `events` was made by an agent with a grant, there's at
/// least one, and the last one produced `tree`, the names of those agents.
/// Content that arrived without an edit event, or after the last one, isn't
/// trusted.
pub fn trusted_agents(
    events: &[Event],
    grants: &[TrustedGrant],
    tree: &butter_store::ObjectId,
) -> Option<Vec<String>> {
    let last_edit = events.iter().rev().find_map(|event| match &event.kind {
        EventKind::Edit { after, .. } => Some(after),
        _ => None,
    });
    if last_edit != Some(tree) {
        return None;
    }
    let mut agents: Vec<String> = Vec::new();
    for event in events {
        if !matches!(event.kind, EventKind::Edit { .. }) {
            continue;
        }
        let Actor::Agent(agent) = &event.actor else {
            return None;
        };
        if !grants.iter().any(|grant| grant.grant.agent == agent.name) {
            return None;
        }
        if !agents.contains(&agent.name) {
            agents.push(agent.name.clone());
        }
    }
    (!agents.is_empty()).then_some(agents)
}

/// Where grants are kept: `~/.butter/trust`.
pub fn default_dir() -> Result<PathBuf> {
    let home = crate::sys::home_dir()
        .ok_or_else(|| Error::Review("can't find your home directory".to_owned()))?;
    Ok(home.join(".butter").join("trust"))
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system has a random number generator");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
