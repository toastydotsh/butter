//! Recording and reading the timeline of events behind each change.
//!
//! Each change's timeline is a journal file, `.butter/timelines/<change ID>`,
//! in the repository's shared directory. A record is the event's length as a
//! 4-byte big-endian number, the first 16 bytes of the BLAKE3 hash of the
//! event, and the encoded event.
//!
//! Journals live outside the object store and the operation log on purpose.
//! Timelines hold prompts and tool input, which can contain secrets, so it
//! must be possible to rewrite a journal to redact an event, or delete it,
//! and have the text really leave the repository. Recording an event also
//! isn't an operation, so it never lands on the undo stack.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use butter_scan::Scanner;
use butter_store::durable::{random_name, sync_dir};
use butter_store::{Actor, Agent, ChangeId, Event, EventKind, Finding, ObjectId};

use crate::error::{Error, Result, io_error};
use crate::repo::{Repo, now};
use crate::sys::{dir_builder, same_file, with_mode};

const JOURNAL_DIR: &str = "timelines";
const CHECKSUM_LEN: usize = 16;
const HEADER_LEN: usize = 4 + CHECKSUM_LEN;

/// The largest event a journal record can hold. Text is truncated well
/// below this, so anything larger is damage.
const MAX_RECORD_LEN: usize = 1 << 20;

/// The most text kept from one prompt, reply, or summary. Longer text is
/// cut, so one huge paste can't bloat every timeline it lands in.
pub const MAX_TEXT_LEN: usize = 64 * 1024;

/// The most text kept from one tool call's input.
pub const MAX_TOOL_INPUT_LEN: usize = 16 * 1024;

const TRUNCATED: &str = "… (truncated)";

/// Cuts `text` to at most `max` bytes, on a character boundary, and says so.
///
/// A cut never splits a secret: if one crosses the cut, the text is cut
/// before it, so a secret is either kept whole, where the scanner finds and
/// redacts it, or left out.
pub fn truncate(scanner: &Scanner, text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    // Each secret once: a text repeating one would otherwise be searched
    // for it as many times.
    let secrets: BTreeSet<String> = scanner
        .scan(&text)
        .into_iter()
        .filter_map(|finding| text.get(finding.start..finding.end).map(str::to_owned))
        .collect();
    let secrets: Vec<String> = secrets.into_iter().collect();
    truncate_avoiding(text, max, &secrets)
}

/// Cuts `text` like [`truncate`], but never through any of `secrets`, which
/// were found in a larger text that `text` is part of, such as a tool's
/// whole input.
pub fn truncate_avoiding(mut text: String, max: usize, secrets: &[String]) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max.saturating_sub(TRUNCATED.len());
    loop {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let crossing = secrets
            .iter()
            .filter(|secret| !secret.is_empty())
            .flat_map(|secret| {
                text.match_indices(secret.as_str())
                    .map(|(at, found)| (at, at + found.len()))
            })
            .filter(|(start, stop)| *start < end && *stop > end)
            .map(|(start, _)| start)
            .min();
        match crossing {
            Some(start) => end = start,
            None => break,
        }
    }
    text.truncate(end);
    text.push_str(TRUNCATED);
    text
}

/// A secret found in a text before it was cut: the rule that found it, and
/// the text it matched.
///
/// Some rules need what's around a secret, such as its key before it or a
/// quote after it, so a cut can leave a secret whole while the stored text
/// no longer shows it as one. Secrets found before cutting are recorded
/// wherever they still appear.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct KnownSecret {
    pub rule: String,
    pub text: String,
}

/// The secrets in a tool's JSON input, in every form they can take there:
/// as written, as the decoded string, and as that string written again, so
/// they're found after strings in it are cut and it's written out anew.
///
/// A secret spanning several strings, such as a key passed as an array of
/// lines, is known by each string's part too, since strings are cut one by
/// one: parts shorter than [`MIN_PART_LEN`] aren't.
pub fn known_secrets_in_json(scanner: &Scanner, input: &str) -> Vec<KnownSecret> {
    let strings = json_strings(input);
    let mut known = BTreeSet::new();
    for finding in scanner.scan_json(input) {
        let Some(raw) = input.get(finding.start..finding.end) else {
            continue;
        };
        let mut raws = vec![raw];
        let parts: Vec<&str> = strings
            .iter()
            .map(|string| (string.start.max(finding.start), string.end.min(finding.end)))
            .filter(|(start, end)| start < end && (*start, *end) != (finding.start, finding.end))
            .filter_map(|(start, end)| input.get(start..end))
            .filter(|part| part.len() >= MIN_PART_LEN)
            .collect();
        raws.extend(parts);
        for raw in raws {
            let decoded = serde_json::from_str::<String>(&format!("\"{raw}\""))
                .unwrap_or_else(|_| raw.to_owned());
            let encoded = serde_json::to_string(&decoded).unwrap_or_default();
            let encoded = encoded
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or_default()
                .to_owned();
            for text in [raw.to_owned(), decoded, encoded] {
                if !text.is_empty() {
                    known.insert(KnownSecret {
                        rule: finding.rule.clone(),
                        text,
                    });
                }
            }
        }
    }
    known.into_iter().collect()
}

/// The shortest part of a secret, within one JSON string, that's looked for
/// on its own. Shorter ones would redact common text wherever it appears.
pub const MIN_PART_LEN: usize = 8;

/// The byte ranges of the contents of every string in a JSON text, between
/// its quotes.
fn json_strings(input: &str) -> Vec<std::ops::Range<usize>> {
    let mut strings = Vec::new();
    let mut start = None;
    let mut escaped = false;
    for (at, byte) in input.bytes().enumerate() {
        match start {
            None if byte == b'"' => start = Some(at + 1),
            None => {}
            Some(_) if escaped => escaped = false,
            Some(_) if byte == b'\\' => escaped = true,
            Some(begin) if byte == b'"' => {
                strings.push(begin..at);
                start = None;
            }
            Some(_) => {}
        }
    }
    strings
}

/// The secrets in an event's full text.
fn known_secrets(scanner: &Scanner, kind: &EventKind) -> Vec<KnownSecret> {
    match kind {
        EventKind::ToolCall { input, .. } => known_secrets_in_json(scanner, input),
        _ => {
            let text = kind.text().unwrap_or_default();
            let known: BTreeSet<KnownSecret> = scanner
                .scan(text)
                .into_iter()
                .filter_map(|finding| {
                    text.get(finding.start..finding.end)
                        .map(|secret| KnownSecret {
                            rule: finding.rule,
                            text: secret.to_owned(),
                        })
                })
                .collect();
            known.into_iter().collect()
        }
    }
}

/// The most findings an event keeps, which bounds its record's size.
const MAX_FINDINGS: usize = 256;

/// `text` with every secret in it replaced, for text that has no findings
/// of its own, such as a tool's name.
fn redact_in_place(scanner: &Scanner, text: String) -> String {
    let mut findings = scanner.scan(&text);
    if findings.is_empty() {
        return text;
    }
    findings.sort_by_key(|finding| finding.start);
    let mut shown = String::new();
    let mut at = 0;
    for finding in findings {
        if finding.start < at {
            continue;
        }
        shown.push_str(&text[at..finding.start]);
        shown.push_str(&format!("[auto-redacted: {}]", finding.rule));
        at = finding.end;
    }
    shown.push_str(&text[at..]);
    shown
}

/// A finding for every place `known` secrets appear in an event's text.
fn occurrences(kind: &EventKind, known: &[KnownSecret]) -> Vec<Finding> {
    let text = match kind {
        EventKind::ToolCall { input, .. } => input.as_str(),
        _ => kind.text().unwrap_or_default(),
    };
    known
        .iter()
        .filter(|secret| !secret.text.is_empty())
        .flat_map(|secret| {
            text.match_indices(secret.text.as_str())
                .map(|(at, found)| Finding {
                    rule: secret.rule.clone(),
                    start: at as u32,
                    end: (at + found.len()) as u32,
                })
        })
        .collect()
}

/// The secrets in an event's text, as findings.
fn scan(scanner: &Scanner, kind: &EventKind) -> Vec<Finding> {
    let found = match kind {
        EventKind::ToolCall { input, .. } => scanner.scan_json(input),
        _ => kind
            .text()
            .map(|text| scanner.scan(text))
            .unwrap_or_default(),
    };
    found
        .into_iter()
        .map(|finding| Finding {
            rule: finding.rule,
            // Stored text is at most 64 KiB, so offsets fit.
            start: finding.start as u32,
            end: finding.end as u32,
        })
        .collect()
}

/// Every finding in an event's text: those stored when it was recorded and
/// those a scan with the current rules finds, since stored findings can be
/// missing from older events or removed by anyone who can write the journal.
/// A secret found only in the full text, before it was cut, is covered by
/// stored findings alone.
pub fn findings(scanner: &Scanner, event: &Event) -> Vec<Finding> {
    let mut findings = event.findings.clone();
    findings.extend(scan(scanner, &event.kind));
    findings.sort_by(|a, b| (a.start, a.end, &a.rule).cmp(&(b.start, b.end, &b.rule)));
    findings.dedup();
    findings
}

/// An event ready to show: every secret replaced by `[auto-redacted: <rule>]`,
/// except findings in `unredacted`, as the rule and the hash of the matched
/// text, which a reviewer said aren't secrets. Also returns the rules whose
/// findings were redacted.
pub fn redact(
    scanner: &Scanner,
    event: &Event,
    unredacted: &[(String, String)],
) -> (Event, Vec<String>) {
    let text = event.kind.text().unwrap_or_default();
    let findings: Vec<Finding> = findings(scanner, event)
        .into_iter()
        .filter(|finding| {
            let matched = text
                .get(finding.start as usize..finding.end as usize)
                .unwrap_or_default();
            !unredacted.iter().any(|(rule, hash)| {
                *rule == finding.rule && *hash == crate::redaction::finding_hash(matched)
            })
        })
        .collect();
    let mut rules: Vec<String> = Vec::new();
    for finding in &findings {
        if !rules.contains(&finding.rule) {
            rules.push(finding.rule.clone());
        }
    }
    (event.redacted_with(&findings), rules)
}

/// `text` with every secret the scanner finds replaced by
/// `[auto-redacted: <rule>]`, as events are shown. For text that isn't an
/// event's, such as the diff of an edit.
pub fn redact_text(scanner: &Scanner, text: &str) -> String {
    let offset = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);
    let findings: Vec<Finding> = scanner
        .scan(text)
        .into_iter()
        .map(|finding| Finding {
            rule: finding.rule,
            start: offset(finding.start),
            end: offset(finding.end),
        })
        .collect();
    butter_store::timeline::redact_text(text, &findings)
}

/// An edit happening now, from one tree to another. Edits have no text, so
/// nothing is scanned.
pub fn edit_event(actor: Actor, before: ObjectId, after: ObjectId) -> Event {
    Event {
        time: now(),
        actor,
        kind: EventKind::Edit { before, after },
        findings: Vec::new(),
    }
}

/// An event happening now. Text is truncated to its limit and scanned for
/// secrets.
pub fn event(scanner: &Scanner, actor: Actor, kind: EventKind) -> Event {
    let known = known_secrets(scanner, &kind);
    event_knowing(scanner, actor, kind, &known)
}

/// Like [`event`], for text already cut, with `known`, the secrets found in
/// it before it was.
pub fn event_knowing(
    scanner: &Scanner,
    actor: Actor,
    kind: EventKind,
    known: &[KnownSecret],
) -> Event {
    let kind = match kind {
        EventKind::Prompt { text } => EventKind::Prompt {
            text: truncate(scanner, text, MAX_TEXT_LEN),
        },
        EventKind::Reply { text } => EventKind::Reply {
            text: truncate(scanner, text, MAX_TEXT_LEN),
        },
        EventKind::Summary { text } => EventKind::Summary {
            text: truncate(scanner, text, MAX_TEXT_LEN),
        },
        EventKind::ToolCall { tool, input } => EventKind::ToolCall {
            tool: truncate(scanner, tool, MAX_TEXT_LEN),
            input: truncate(scanner, input, MAX_TOOL_INPUT_LEN),
        },
        EventKind::Marker { label } => EventKind::Marker {
            label: truncate(scanner, label, MAX_TEXT_LEN),
        },
        other => other,
    };
    let kind = match kind {
        // A tool's name is shown as it is; it has no findings of its own.
        EventKind::ToolCall { tool, input } => EventKind::ToolCall {
            tool: redact_in_place(scanner, tool),
            input,
        },
        other => other,
    };
    let mut findings = scan(scanner, &kind);
    findings.extend(occurrences(&kind, known));
    // One finding per span, naming the most specific rule, as the scanner
    // does, so one unredaction shows it.
    findings.sort_by(|a, b| {
        let generic = |finding: &Finding| finding.rule.starts_with("generic");
        (a.start, a.end, generic(a), &a.rule).cmp(&(b.start, b.end, generic(b), &b.rule))
    });
    findings.dedup_by(|later, kept| (later.start, later.end) == (kept.start, kept.end));
    // So many that recording them would overflow the journal's record:
    // the whole text is redacted instead.
    if findings.len() > MAX_FINDINGS {
        let len = match &kind {
            EventKind::ToolCall { input, .. } => input.len(),
            _ => kind.text().unwrap_or_default().len(),
        };
        let rule = findings[0].rule.clone();
        findings = vec![Finding {
            rule,
            start: 0,
            end: len as u32,
        }];
    }
    Event {
        time: now(),
        actor,
        kind,
        findings,
    }
}

/// The configured person, as an actor.
pub fn person(repo: &Repo) -> Actor {
    let signature = repo.signature();
    Actor::Person {
        name: signature.name,
        email: signature.email,
    }
}

fn journal_path(repo: &Repo, change: &ChangeId) -> PathBuf {
    repo.repo_dir().join(JOURNAL_DIR).join(change.to_letters())
}

fn checksum(data: &[u8]) -> [u8; CHECKSUM_LEN] {
    blake3::hash(data).as_bytes()[..CHECKSUM_LEN]
        .try_into()
        .expect("BLAKE3 hashes are 32 bytes")
}

/// What follows the readable records in a journal.
#[derive(Debug, PartialEq, Eq)]
enum Tail {
    /// Nothing: every record is readable.
    Clean,
    /// The start of a record that was never finished, such as after a
    /// crash. Safe to cut off.
    Incomplete,
    /// A complete record that fails its checksum or doesn't decode, and
    /// possibly good records after it. Never cut off.
    Damaged,
}

/// Splits journal bytes into events, stopping at the first record that's
/// incomplete or damaged. Returns the events, the length of the readable
/// prefix, and what follows it.
fn parse(data: &[u8]) -> (Vec<Event>, usize, Tail) {
    let mut events = Vec::new();
    let mut offset = 0;
    loop {
        let rest = data.len() - offset;
        if rest == 0 {
            return (events, offset, Tail::Clean);
        }
        if rest < HEADER_LEN {
            return (events, offset, Tail::Incomplete);
        }
        let header = &data[offset..offset + HEADER_LEN];
        let len = u32::from_be_bytes(header[..4].try_into().expect("4 bytes")) as usize;
        let start = offset + HEADER_LEN;
        if len > MAX_RECORD_LEN {
            return (events, offset, Tail::Damaged);
        }
        if data.len() - start < len {
            return (events, offset, Tail::Incomplete);
        }
        let body = &data[start..start + len];
        if checksum(body) != header[4..] {
            return (events, offset, Tail::Damaged);
        }
        match Event::decode(body) {
            Ok(event) => events.push(event),
            Err(_) => return (events, offset, Tail::Damaged),
        }
        offset = start + len;
    }
}

/// Opens and locks the journal at `path`, creating it if needed. Returns the
/// file and whether it was just created.
///
/// Redaction may replace the journal while this waits for the lock, so after
/// locking, it checks that the file it holds is still the one at `path`.
fn open_locked(path: &Path) -> io::Result<(File, bool)> {
    loop {
        let created = !path.exists();
        let file = with_mode(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
            0o600,
        )
        .open(path)?;
        file.lock()?;
        let current = fs::symlink_metadata(path);
        match current {
            Ok(current) if same_file(&current, &file.metadata()?) => return Ok((file, created)),
            // Replaced or removed while waiting: open whatever is there now.
            _ => continue,
        }
    }
}

/// Appends `events` to a change's timeline. Does nothing if there are none.
///
/// The journal is locked while appending, so events from concurrent commands
/// never interleave. A partial record left by a crash is cut off first. A
/// damaged record is never cut off: the journal is moved aside to
/// `<change>.damaged-<random>` for recovery, and a new one starts with the
/// records before the damage.
pub fn record(repo: &Repo, change: &ChangeId, events: &[Event]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let path = journal_path(repo, change);
    // Written, it would read as damage, and lose this event and the rest.
    if events
        .iter()
        .any(|event| event.encode().len() > MAX_RECORD_LEN)
    {
        return Err(io_error(format!("recording in {}", path.display()))(
            io::Error::other("an event is too large to record"),
        ));
    }
    let context = || format!("recording in {}", path.display());
    let dir = path.parent().expect("journal paths have a parent");
    dir_builder(0o700)
        .recursive(true)
        .create(dir)
        .map_err(io_error(context()))?;

    let (mut file, created) = open_locked(&path).map_err(io_error(context()))?;
    let mut existing = Vec::new();
    file.read_to_end(&mut existing)
        .map_err(io_error(context()))?;
    let (_, valid, tail) = parse(&existing);
    match tail {
        Tail::Clean => {}
        Tail::Incomplete => file.set_len(valid as u64).map_err(io_error(context()))?,
        Tail::Damaged => {
            let aside =
                path.with_file_name(format!("{}.damaged-{}", change.to_letters(), random_name()));
            // Keep the damaged journal, start a new one with the readable
            // records, then put it in place while still holding the lock.
            let fresh_path =
                path.with_file_name(format!(".{}.tmp-{}", change.to_letters(), random_name()));
            let mut fresh = with_mode(OpenOptions::new().write(true).create_new(true), 0o600)
                .open(&fresh_path)
                .map_err(io_error(context()))?;
            // Locked before it's in place, so a concurrent append waits
            // instead of writing at the same offset.
            fresh.lock().map_err(io_error(context()))?;
            fresh
                .write_all(&existing[..valid])
                .map_err(io_error(context()))?;
            fs::hard_link(&path, &aside).map_err(io_error(context()))?;
            fs::rename(&fresh_path, &path).map_err(io_error(context()))?;
            file = fresh;
        }
    }
    file.seek(SeekFrom::Start(valid as u64))
        .map_err(io_error(context()))?;

    file.write_all(&encode_records(events))
        .map_err(io_error(context()))?;
    file.sync_data().map_err(io_error(context()))?;
    if created || tail == Tail::Damaged {
        // A new file's directory entry must be durable too.
        sync_dir(dir).map_err(io_error(context()))?;
    }
    Ok(())
}

/// Rewrites a change's timeline with `edit`, such as to remove a redacted
/// event's text. The new journal replaces the old one atomically while the
/// old one is locked, and appends waiting on the lock reopen the new one.
/// A damaged journal is refused rather than rewritten without its later
/// events.
pub fn rewrite(
    repo: &Repo,
    change: &ChangeId,
    edit: impl FnOnce(&mut Vec<Event>) -> Result<()>,
) -> Result<()> {
    let path = journal_path(repo, change);
    let context = || format!("rewriting {}", path.display());
    let dir = path.parent().expect("journal paths have a parent");
    if !path.exists() {
        return Err(crate::error::Error::Review(format!(
            "change {} has no timeline",
            change.to_letters()
        )));
    }
    let (mut file, _) = open_locked(&path).map_err(io_error(context()))?;
    let mut existing = Vec::new();
    file.read_to_end(&mut existing)
        .map_err(io_error(context()))?;
    let (mut events, _, tail) = parse(&existing);
    if tail == Tail::Damaged {
        return Err(crate::error::Error::Damaged(format!(
            "the timeline in {} is damaged",
            path.display()
        )));
    }
    edit(&mut events)?;

    let fresh_path = path.with_file_name(format!(".{}.tmp-{}", change.to_letters(), random_name()));
    let result = (|| {
        let mut fresh =
            with_mode(OpenOptions::new().write(true).create_new(true), 0o600).open(&fresh_path)?;
        fresh.write_all(&encode_records(&events))?;
        fresh.sync_all()?;
        fs::rename(&fresh_path, &path)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&fresh_path);
    }
    result.map_err(io_error(context()))?;
    drop(file);
    Ok(())
}

/// Deletes a change's timeline, and any old copies of it, once a host
/// keeps it, but only if it still has exactly `length` events, checked
/// under the lock, so an event recorded meanwhile isn't lost. Returns
/// whether it was deleted.
pub fn forget_if_length(repo: &Repo, change: &ChangeId, length: u64) -> Result<bool> {
    let path = journal_path(repo, change);
    if !path.exists() {
        return Ok(false);
    }
    // Locked, so an append in progress finishes first; appends that wait
    // see the file is gone and start a new journal.
    let (mut file, _) =
        open_locked(&path).map_err(io_error(format!("locking {}", path.display())))?;
    let mut existing = Vec::new();
    file.read_to_end(&mut existing)
        .map_err(io_error(format!("reading {}", path.display())))?;
    if parse(&existing).0.len() as u64 != length {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(io_error(format!("removing {}", path.display())))?;
    drop(file);
    remove_copies(repo, change)?;
    Ok(true)
}

/// Deletes the copies of a change's journal that hold old text: damaged
/// journals kept for recovery, and temporary files left by a crash. Returns
/// how many there were.
pub fn remove_copies(repo: &Repo, change: &ChangeId) -> Result<usize> {
    let path = journal_path(repo, change);
    let dir = path.parent().expect("journal paths have a parent");
    let letters = change.to_letters();
    let damaged = format!("{letters}.damaged-");
    let temporary = format!(".{letters}.tmp-");
    let mut removed = 0;
    let entries = fs::read_dir(dir).map_err(io_error(format!("reading {}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&damaged) || name.starts_with(&temporary) {
            let copy = entry.path();
            fs::remove_file(&copy).map_err(io_error(format!("removing {}", copy.display())))?;
            removed += 1;
        }
    }
    if removed > 0 {
        sync_dir(dir).map_err(io_error(format!("syncing {}", dir.display())))?;
    }
    Ok(removed)
}

/// Journal records for `events`.
fn encode_records(events: &[Event]) -> Vec<u8> {
    let mut records = Vec::new();
    for event in events {
        let body = event.encode();
        records.extend_from_slice(&(body.len() as u32).to_be_bytes());
        records.extend_from_slice(&checksum(&body));
        records.extend_from_slice(&body);
    }
    records
}

/// The changes that have a timeline journal here.
pub(crate) fn changes_with_timelines(repo: &Repo) -> Result<Vec<ChangeId>> {
    let dir = repo.repo_dir().join(JOURNAL_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let mut changes = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        if let Some(change) = entry.file_name().to_str().and_then(ChangeId::from_letters) {
            changes.push(change);
        }
    }
    changes.sort();
    Ok(changes)
}

/// Every event in a change's timeline, oldest first. A damaged record and
/// everything after it are left out.
pub fn events(repo: &Repo, change: &ChangeId) -> Result<Vec<Event>> {
    let path = journal_path(repo, change);
    let mut data = Vec::new();
    match File::open(&path) {
        Ok(mut file) => {
            file.read_to_end(&mut data)
                .map_err(io_error(format!("reading {}", path.display())))?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    }
    Ok(parse(&data).0)
}

/// The trees the edit events in every timeline journal refer to, old and
/// damaged copies included, so garbage collection keeps them. Fails if a
/// journal has a damaged record, since what comes after it can't be read.
pub(crate) fn edit_trees(repo: &Repo) -> Result<Vec<(ObjectId, PathBuf)>> {
    let dir = repo.repo_dir().join(JOURNAL_DIR);
    let context = || format!("reading {}", dir.display());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(context())(err)),
    };
    let mut trees = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error(context()))?.path();
        let metadata = fs::symlink_metadata(&path).map_err(io_error(context()))?;
        if !metadata.is_file() {
            return Err(Error::Damaged(format!(
                "{} isn't a timeline journal, and what it holds can't be told; move it away",
                path.display()
            )));
        }
        let data = fs::read(&path).map_err(io_error(format!("reading {}", path.display())))?;
        let (events, _, tail) = parse(&data);
        if let Tail::Damaged = tail {
            return Err(Error::Damaged(format!(
                "{} has a damaged record, and what it refers to can't be told; \
                 recover or delete it first",
                path.display()
            )));
        }
        for event in events {
            if let EventKind::Edit { before, after } = event.kind {
                trees.extend([(before, path.clone()), (after, path.clone())]);
            }
        }
    }
    Ok(trees)
}

/// The people and agents who took part in a timeline.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Contributors {
    /// `(name, email)` pairs.
    pub people: BTreeSet<(String, String)>,
    pub agents: Vec<Agent>,
}

pub fn contributors(events: &[Event]) -> Contributors {
    let mut contributors = Contributors::default();
    for event in events {
        match &event.actor {
            Actor::Person { name, email } => {
                if !name.is_empty() || !email.is_empty() {
                    contributors.people.insert((name.clone(), email.clone()));
                }
            }
            Actor::Agent(agent) => {
                if !contributors.agents.contains(agent) {
                    contributors.agents.push(agent.clone());
                }
            }
        }
    }
    contributors
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A";

    #[test]
    fn events_record_the_secrets_in_their_text() {
        let event = summary(&format!("use {TOKEN} for the API"));
        assert_eq!(event.findings.len(), 1);
        let finding = &event.findings[0];
        assert_eq!(finding.rule, "github-pat");
        let EventKind::Summary { text } = &event.kind else {
            unreachable!()
        };
        assert_eq!(&text[finding.start as usize..finding.end as usize], TOKEN);
        let (shown, rules) = redact(Scanner::default_rules(), &event, &[]);
        assert_eq!(
            shown.kind.text(),
            Some("use [auto-redacted: github-pat] for the API")
        );
        assert_eq!(rules, ["github-pat"]);
        assert!(shown.findings.is_empty());

        // Showing rescans, so removing stored findings doesn't reveal it.
        let mut stripped = event.clone();
        stripped.findings.clear();
        assert_eq!(
            redact(Scanner::default_rules(), &stripped, &[])
                .0
                .kind
                .text(),
            shown.kind.text()
        );
    }

    #[test]
    fn truncating_never_splits_a_secret() {
        let text = format!("{}{TOKEN} and more", "x ".repeat(40));
        let cut = truncate(Scanner::default_rules(), text, 100);
        assert!(!cut.contains("ghp_"), "{cut}");
        assert!(cut.ends_with(TRUNCATED), "{cut}");
    }

    #[test]
    fn truncating_never_splits_a_long_private_key() {
        let body = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo0NTY3ODkw\n".repeat(180);
        let key = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{body}-----END OPENSSH PRIVATE KEY-----\n"
        );
        let text = format!("my key:\n{key}thanks");
        let cut = truncate(Scanner::default_rules(), text, 2048);
        assert!(!cut.contains("QUJD"), "{cut}");
    }

    #[test]
    fn truncating_avoids_secrets_found_in_a_larger_text() {
        let cut = truncate_avoiding("API_KEY value 8xZq2Lm4Rt7Vw1Ny5Kb9".to_owned(), 40, &[]);
        assert_eq!(cut, "API_KEY value 8xZq2Lm4Rt7Vw1Ny5Kb9");
        let long = format!("{}8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A", "x".repeat(30));
        let cut = truncate_avoiding(
            long,
            40,
            &["8xZq2Lm4Rt7Vw1Ny5Kb9Pc3Hd6Fj0Sg2Ue4A".to_owned()],
        );
        assert!(!cut.contains("8xZq"), "{cut}");
    }

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(
            truncate(Scanner::default_rules(), "short".to_owned(), 100),
            "short"
        );
        let long = "é".repeat(100);
        let cut = truncate(Scanner::default_rules(), long, 50);
        assert!(cut.len() <= 50, "{}", cut.len());
        assert!(cut.ends_with(TRUNCATED));
    }

    fn summary(text: &str) -> Event {
        event(
            Scanner::default_rules(),
            Actor::Agent(Agent {
                name: "Builder".to_owned(),
                ..Agent::default()
            }),
            EventKind::Summary {
                text: text.to_owned(),
            },
        )
    }

    fn texts(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match &event.kind {
                EventKind::Summary { text } => text.clone(),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn appends_and_reads_events_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let change = ChangeId::random();
        assert!(events(&repo, &change).unwrap().is_empty());
        record(&repo, &change, &[summary("one"), summary("two")]).unwrap();
        record(&repo, &change, &[summary("three")]).unwrap();
        assert_eq!(
            texts(&events(&repo, &change).unwrap()),
            ["one", "two", "three"]
        );
        let who = contributors(&events(&repo, &change).unwrap());
        assert_eq!(who.agents.len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn journals_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let change = ChangeId::random();
        record(&repo, &change, &[summary("secret")]).unwrap();
        let path = journal_path(&repo, &change);
        let mode =
            |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn a_partial_record_from_a_crash_is_dropped_and_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let change = ChangeId::random();
        record(&repo, &change, &[summary("kept")]).unwrap();
        let path = journal_path(&repo, &change);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0, 0, 0, 50, 1, 2, 3]).unwrap();
        assert_eq!(texts(&events(&repo, &change).unwrap()), ["kept"]);

        record(&repo, &change, &[summary("after")]).unwrap();
        assert_eq!(texts(&events(&repo, &change).unwrap()), ["kept", "after"]);
    }

    #[test]
    fn a_damaged_record_is_kept_aside_and_never_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let change = ChangeId::random();
        record(
            &repo,
            &change,
            &[summary("first"), summary("second"), summary("third")],
        )
        .unwrap();
        let path = journal_path(&repo, &change);

        // Damage the second record's body.
        let mut data = fs::read(&path).unwrap();
        let second_body = {
            let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            HEADER_LEN + len + HEADER_LEN
        };
        data[second_body] ^= 0xff;
        fs::write(&path, &data).unwrap();
        assert_eq!(texts(&events(&repo, &change).unwrap()), ["first"]);

        record(&repo, &change, &[summary("fourth")]).unwrap();
        assert_eq!(texts(&events(&repo, &change).unwrap()), ["first", "fourth"]);
        // The damaged journal, with the third event, is kept for recovery.
        let aside: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".damaged-"))
            .collect();
        assert_eq!(aside.len(), 1);
        let kept = fs::read(path.with_file_name(&aside[0])).unwrap();
        assert_eq!(kept, data);
    }

    #[test]
    fn a_secret_found_before_the_cut_is_redacted_after_it() {
        // Found only with the `;` after it, which the cut takes.
        let scanner = Scanner::new(butter_scan::RuleSet {
            rules: vec![butter_scan::Rule {
                id: "tail-token".to_owned(),
                regex: Some("tok=([a-z0-9]{24});".to_owned()),
                secret_group: Some(1),
                keywords: vec!["tok=".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let secret = "a1b2c3d4e5f6g7h8i9j0k1l2";
        let end = MAX_TEXT_LEN - TRUNCATED.len();
        let text = format!(
            "{}tok={secret};{}",
            "x".repeat(end - 4 - secret.len()),
            "y".repeat(100)
        );
        let recorded = event(
            &scanner,
            Actor::Agent(Agent::default()),
            EventKind::Reply { text },
        );
        let stored = recorded.kind.text().unwrap();
        assert!(stored.contains(secret), "the cut leaves the secret whole");
        assert!(
            scanner.scan(stored).is_empty(),
            "and unrecognizable by itself"
        );
        let (shown, rules) = redact(&scanner, &recorded, &[]);
        assert!(!shown.kind.text().unwrap().contains(secret));
        assert_eq!(rules, ["tail-token"]);
    }

    /// A scanner with one rule, whose first group is the secret.
    fn custom(id: &str, regex: &str, keyword: &str) -> Scanner {
        Scanner::new(butter_scan::RuleSet {
            rules: vec![butter_scan::Rule {
                id: id.to_owned(),
                regex: Some(regex.to_owned()),
                secret_group: Some(1),
                keywords: vec![keyword.to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn an_event_with_too_many_secrets_is_redacted_whole_and_still_recorded() {
        let scanner = custom("k", "k=([a-z0-9]{20});", "k=");
        // Twenty secrets, each found many times over in a long text.
        let period = "a1b2c3d4e5f6g7h8i9j0";
        let mut text = period.repeat(60_000 / period.len());
        text.push('\n');
        for shift in 0..period.len() {
            text.push_str(&format!("k={}{};\n", &period[shift..], &period[..shift]));
        }
        let recorded = event(
            &scanner,
            Actor::Agent(Agent::default()),
            EventKind::Prompt { text },
        );
        assert_eq!(recorded.findings.len(), 1);
        assert_eq!(recorded.findings[0].start, 0);
        let (shown, _) = redact(&scanner, &recorded, &[]);
        assert!(!shown.kind.text().unwrap().contains(period));

        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let change = ChangeId::random();
        record(&repo, &change, &[summary("before"), recorded]).unwrap();
        record(&repo, &change, &[summary("after")]).unwrap();
        assert_eq!(events(&repo, &change).unwrap().len(), 3);
    }

    #[test]
    fn a_rule_matching_part_of_a_character_never_panics() {
        let scanner = custom("pw", "pw=(.{8})", "pw=");
        let text = "pw=abcdefgé and more";
        for finding in scanner.scan(text) {
            assert!(text.is_char_boundary(finding.start) && text.is_char_boundary(finding.end));
        }
        let recorded = event(
            &scanner,
            Actor::Agent(Agent::default()),
            EventKind::Prompt {
                text: text.to_owned(),
            },
        );
        let (shown, _) = redact(&scanner, &recorded, &[]);
        assert!(!shown.kind.text().unwrap().contains("abcdefg"));
        assert!(!known_secrets_in_json(&scanner, "{\"c\":\"pw=abcdefgé and more\"}").is_empty());
    }

    #[test]
    fn a_secret_in_a_tool_name_is_redacted_when_recorded() {
        let recorded = event(
            Scanner::default_rules(),
            Actor::Agent(Agent::default()),
            EventKind::ToolCall {
                tool: format!("deploy {TOKEN}"),
                input: "{}".to_owned(),
            },
        );
        let EventKind::ToolCall { tool, .. } = &recorded.kind else {
            unreachable!();
        };
        assert!(!tool.contains(&TOKEN[4..20]), "{tool}");
        assert!(tool.contains("[auto-redacted: github-pat]"), "{tool}");
    }

    #[test]
    fn a_secret_found_by_two_rules_gets_one_finding() {
        let scanner = Scanner::default_rules();
        let recorded = event(
            scanner,
            Actor::Agent(Agent::default()),
            EventKind::Reply {
                text: format!("token = {TOKEN}"),
            },
        );
        let mut spans: Vec<(u32, u32)> =
            recorded.findings.iter().map(|f| (f.start, f.end)).collect();
        let all = spans.len();
        spans.dedup();
        assert_eq!(spans.len(), all, "{:?}", recorded.findings);
    }
}
