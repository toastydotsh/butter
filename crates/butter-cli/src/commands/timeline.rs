use std::io::Write;

use anyhow::Result;
use butter_core::Repo;
use butter_core::diff::diff_trees;
use butter_core::redaction::{self, Marks, REDACTED_TEXT};
use butter_core::removal;
use butter_core::revision::resolve;
use butter_core::timeline::{contributors, events, redact, redact_text};
use butter_store::{Actor, Event, EventKind};
use serde::Serialize;

use super::diff::write_changes;
use crate::ui;

/// Show the prompts, replies, tool calls, and edits behind a change.
#[derive(clap::Args)]
pub struct Args {
    /// The commit whose change to show.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// Print JSON with the full text of every event.
    #[arg(long)]
    json: bool,

    /// Show each edit's changes as a diff, with secrets redacted.
    #[arg(short, long, conflicts_with = "json")]
    diff: bool,
}

/// The longest text shown per event in the text view.
const PREVIEW_LEN: usize = 120;

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let id = resolve(&repo, &args.revision)?;
    let commit = repo.read_commit(&id)?;
    let recorded = events(&repo, &commit.change_id)?;
    let marks = redaction::marks(&repo, &commit.change_id, &recorded)?;
    // Secrets the scanner found are never shown, unless a reviewer said
    // they aren't secrets; the originals stay in the local timeline.
    let shown: Vec<(Event, Vec<String>)> = recorded
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let unredacted: Vec<(String, String)> = marks
                .unredacted
                .get(&(index as u64))
                .into_iter()
                .flatten()
                .map(|(rule, hash, _)| (rule.clone(), hash.clone()))
                .collect();
            redact(repo.scanner(), event, &unredacted)
        })
        .collect();
    for warning in repo.scanner_warnings() {
        eprintln!("warning: {warning}");
    }
    warn_about_leftovers(&repo, &args.revision, &recorded, &commit.tree)?;
    let mut out = ui::stdout();

    if args.json {
        let entries = shown
            .iter()
            .enumerate()
            .map(|(index, (event, rules))| json_event(&repo, &marks, index, event, rules))
            .collect::<Result<Vec<_>>>()?;
        serde_json::to_writer_pretty(&mut out, &entries)?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    writeln!(out, "Change {}", ui::commit_line(&repo, &id)?)?;
    let events: Vec<Event> = shown.into_iter().map(|(event, _)| event).collect();
    let who = contributors(&events);
    for (name, email) in &who.people {
        writeln!(out, "Person: {}", ui::author(&person(name, email)))?;
    }
    for agent in &who.agents {
        writeln!(out, "Agent:  {}", ui::agent(agent))?;
    }
    if events.is_empty() {
        writeln!(out, "No events recorded.")?;
    }
    for (index, event) in events.iter().enumerate() {
        if let EventKind::Marker { label } = &event.kind {
            writeln!(out, "── {} ──", ui::printable(label))?;
            continue;
        }
        let (kind, text) = describe(&repo, &marks, index, &event.kind)?;
        writeln!(
            out,
            "#{index:<3} {}  {:<12} {kind}: {}",
            ui::format_time(&event.time),
            ui::printable(&actor_name(&event.actor)),
            preview(&text)
        )?;
        if args.diff
            && let EventKind::Edit { before, after } = &event.kind
        {
            write_edit_diff(&mut out, &repo, before, after)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Writes an edit's changes as a diff, indented under its event, with
/// secrets redacted: an edit can hold a file the commit never kept, such
/// as one an agent wrote and then deleted. Contents a reviewer removed, or
/// that are missing, are noted instead.
fn write_edit_diff(
    out: &mut impl Write,
    repo: &Repo,
    before: &butter_store::ObjectId,
    after: &butter_store::ObjectId,
) -> Result<()> {
    let mut diff = Vec::new();
    for change in diff_trees(repo.store(), before, after)? {
        if contents_gone(repo, &change)?.is_some() {
            let path = ui::printable_path(&change.path);
            writeln!(diff, "diff {path}{}", removed_note(repo, &change)?)?;
        } else {
            write_changes(&mut diff, repo, std::slice::from_ref(&change), false)?;
        }
    }
    let diff = redact_text(repo.scanner(), &String::from_utf8_lossy(&diff));
    for line in diff.lines() {
        writeln!(out, "    {line}")?;
    }
    Ok(())
}

/// Warns about secrets in files the timeline's edits left that the commit
/// doesn't have, which nothing else would show.
fn warn_about_leftovers(
    repo: &Repo,
    revision: &str,
    events: &[Event],
    tree: &butter_store::ObjectId,
) -> Result<()> {
    let scan = removal::scan_leftovers(repo, events, tree)?;
    for leftover in &scan.leftovers {
        let path = ui::printable(&String::from_utf8_lossy(&leftover.path));
        eprintln!(
            "warning: event #{} left {path}, which the commit doesn't have, with what may be a \
             secret ({}); a reviewer can remove it with `butter remove-file -r {} {} {path}`",
            leftover.event,
            leftover.rules.join(", "),
            ui::printable(revision),
            leftover.event,
        );
    }
    if scan.unscanned > 0 {
        eprintln!(
            "warning: {} files the timeline's edits left were too large or too damaged to scan \
             for secrets",
            scan.unscanned
        );
    }
    Ok(())
}

/// Whether a changed file's contents are gone from the store, and if so,
/// which reviewer removed them, if one did.
fn contents_gone(
    repo: &Repo,
    change: &butter_core::diff::Change,
) -> Result<Option<Option<String>>> {
    let Some(entry) = change.after.or(change.before) else {
        return Ok(None);
    };
    if repo.store().contains(&entry.id) {
        return Ok(None);
    }
    let removed = removal::removed(repo, &entry.id)?;
    Ok(Some(removed.map(|removed| removed.reviewer)))
}

/// Says who removed a changed file's contents, if a reviewer did.
fn removed_note(repo: &Repo, change: &butter_core::diff::Change) -> Result<String> {
    Ok(match contents_gone(repo, change)? {
        None => String::new(),
        Some(Some(reviewer)) => format!(" [removed by {}]", ui::printable(&reviewer)),
        Some(None) => " [missing]".to_owned(),
    })
}

fn person(name: &str, email: &str) -> butter_store::Signature {
    butter_store::Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        timestamp: butter_store::Timestamp {
            millis: 0,
            tz_offset_minutes: 0,
        },
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Person { name, email } if name.is_empty() => email.clone(),
        Actor::Person { name, .. } => name.clone(),
        Actor::Agent(agent) if !agent.name.is_empty() => agent.name.clone(),
        Actor::Agent(agent) => agent.harness.clone(),
    }
}

/// The event's kind and its text, with an edit described by its changed
/// files, and redactions by what they did and whether they check out.
fn describe(
    repo: &Repo,
    marks: &Marks,
    index: usize,
    kind: &EventKind,
) -> Result<(&'static str, String)> {
    let index = index as u64;
    let checked = marks.verified.get(&index).copied().unwrap_or(false);
    let unchecked = if checked {
        ""
    } else {
        " (its signature doesn't check out, so it's ignored)"
    };
    if kind.text() == Some(REDACTED_TEXT) {
        let by = marks
            .redacted_by
            .get(&index)
            .map_or("someone", String::as_str);
        return Ok(("redacted", format!("removed by {by}")));
    }
    Ok(match kind {
        EventKind::Redaction { event, .. } => (
            "redaction",
            format!(
                "event #{event} removed by {}{unchecked}",
                redactor(marks, *event)
            ),
        ),
        EventKind::Unredaction { event, .. } => (
            "unredaction",
            format!("a finding in event #{event} was marked as not a secret{unchecked}"),
        ),
        EventKind::Prompt { text } => ("prompt", text.clone()),
        EventKind::Reply { text } => ("reply", text.clone()),
        EventKind::Summary { text } => ("summary", text.clone()),
        EventKind::Marker { label } => ("marker", label.clone()),
        EventKind::ToolCall { tool, input } => ("tool", format!("{tool} {input}")),
        EventKind::Edit { before, after } => {
            let mut files = Vec::new();
            for change in diff_trees(repo.store(), before, after)? {
                files.push(format!(
                    "{} {}{}",
                    change.status_letter(),
                    String::from_utf8_lossy(&change.path),
                    removed_note(repo, &change)?
                ));
            }
            ("edit", files.join(", "))
        }
    })
}

/// The first line of `text`, cut to fit.
fn preview(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let mut shown: String = line.chars().take(PREVIEW_LEN).collect();
    if shown.len() < text.len() {
        shown.push('…');
    }
    ui::printable(&shown)
}

#[derive(Serialize)]
struct JsonEvent {
    time_millis: i64,
    tz_offset_minutes: i16,
    actor: JsonActor,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<Vec<JsonFile>>,
    /// The rules whose findings were redacted from the text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    redacted: Vec<String>,
    /// For redactions and unredactions, whether the signature checks out.
    #[serde(skip_serializing_if = "Option::is_none")]
    verified: Option<bool>,
    /// Who removed this event's text, if a reviewer did.
    #[serde(skip_serializing_if = "Option::is_none")]
    removed_by: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum JsonActor {
    Person {
        name: String,
        email: String,
    },
    Agent {
        name: String,
        model: String,
        harness: String,
        session: String,
    },
}

#[derive(Serialize)]
struct JsonFile {
    path: String,
    status: &'static str,
    /// Whether the file's contents are missing from the store.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    missing: bool,
    /// Who removed the file's contents, if a reviewer did.
    #[serde(skip_serializing_if = "Option::is_none")]
    removed_by: Option<String>,
}

/// Who removed event `event`, if a checked redaction says.
fn redactor(marks: &Marks, event: u64) -> &str {
    marks
        .redacted_by
        .get(&event)
        .map_or("someone", String::as_str)
}

fn json_event(
    repo: &Repo,
    marks: &Marks,
    index: usize,
    event: &Event,
    rules: &[String],
) -> Result<JsonEvent> {
    let actor = match &event.actor {
        Actor::Person { name, email } => JsonActor::Person {
            name: name.clone(),
            email: email.clone(),
        },
        Actor::Agent(agent) => JsonActor::Agent {
            name: agent.name.clone(),
            model: agent.model.clone(),
            harness: agent.harness.clone(),
            session: agent.session.clone(),
        },
    };
    let mut entry = JsonEvent {
        time_millis: event.time.millis,
        tz_offset_minutes: event.time.tz_offset_minutes,
        actor,
        kind: "",
        text: None,
        tool: None,
        input: None,
        files: None,
        redacted: rules.to_vec(),
        verified: None,
        removed_by: (event.kind.text() == Some(REDACTED_TEXT))
            .then(|| redactor(marks, index as u64).to_owned()),
    };
    match &event.kind {
        EventKind::Redaction { .. } | EventKind::Unredaction { .. } => {
            let (kind, text) = describe(repo, marks, index, &event.kind)?;
            entry.kind = kind;
            entry.text = Some(text);
            entry.verified = marks.verified.get(&(index as u64)).copied();
        }
        EventKind::Prompt { text } => (entry.kind, entry.text) = ("prompt", Some(text.clone())),
        EventKind::Reply { text } => (entry.kind, entry.text) = ("reply", Some(text.clone())),
        EventKind::Summary { text } => (entry.kind, entry.text) = ("summary", Some(text.clone())),
        EventKind::Marker { label } => (entry.kind, entry.text) = ("marker", Some(label.clone())),
        EventKind::ToolCall { tool, input } => {
            entry.kind = "tool";
            entry.tool = Some(tool.clone());
            entry.input = Some(input.clone());
        }
        EventKind::Edit { before, after } => {
            entry.kind = "edit";
            let mut files = Vec::new();
            for change in diff_trees(repo.store(), before, after)? {
                let gone = contents_gone(repo, &change)?;
                files.push(JsonFile {
                    path: String::from_utf8_lossy(&change.path).into_owned(),
                    status: match change.status_letter() {
                        'A' => "added",
                        'D' => "deleted",
                        _ => "modified",
                    },
                    missing: gone.is_some(),
                    removed_by: gone.flatten(),
                });
            }
            entry.files = Some(files);
        }
    }
    Ok(entry)
}
