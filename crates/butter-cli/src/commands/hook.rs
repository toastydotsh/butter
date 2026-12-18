//! `butter hook`: record what agents do, from their harnesses' hooks.

use std::path::PathBuf;

use anyhow::{Context, Result};
use butter_core::Repo;
use butter_core::config::global_config_path;
use butter_core::timeline::{KnownSecret, event, event_knowing, person};
use butter_core::working_copy::{Recording, snapshot_with};
use butter_scan::Scanner;
use butter_store::{Actor, Agent, EventKind};
use clap::{Subcommand, ValueEnum};
use serde_json::Value;

use crate::ui;

/// Record an agent's activity in the timeline. Harness hooks run this.
///
/// It always exits successfully, so a problem recording never interrupts
/// the agent. Problems are reported on standard error.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read a Claude Code hook's JSON from standard input.
    ClaudeCode,
    /// Read a Codex hook's JSON from standard input.
    Codex,
    /// Read butter's own event JSON from standard input, as the OpenCode
    /// plugin and Pi extension send it.
    Event,
    /// Print how to set up the hooks for a harness.
    Setup { harness: Harness },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Harness {
    ClaudeCode,
    Codex,
    Opencode,
    Pi,
}

impl Harness {
    pub(crate) const ALL: [Harness; 4] = [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Opencode,
        Harness::Pi,
    ];

    /// The harness's name, as people know it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Opencode => "OpenCode",
            Harness::Pi => "Pi",
        }
    }

    /// How to set it up to record sessions, in prose.
    fn instructions(self) -> &'static str {
        match self {
            Harness::ClaudeCode => include_str!("hook/claude-code.md"),
            Harness::Codex => include_str!("hook/codex.md"),
            Harness::Opencode => include_str!("hook/opencode.md"),
            Harness::Pi => include_str!("hook/pi.md"),
        }
    }

    /// What to add: hooks to merge into its config, as JSON, or a plugin
    /// file to save.
    pub(crate) fn payload(self) -> &'static str {
        match self {
            Harness::ClaudeCode => include_str!("hook/claude-code.json"),
            Harness::Codex => include_str!("hook/codex.json"),
            Harness::Opencode => include_str!("hook/opencode.ts"),
            Harness::Pi => include_str!("hook/pi.ts"),
        }
    }
}

/// How long a hook waits for another command using the workspace before
/// giving up on the event, so it never stalls the agent for long.
const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The most kept from any one string in a tool's input.
const MAX_INPUT_STRING_LEN: usize = 2048;

/// The most hook input read. Harnesses send far less; this only stops a
/// runaway payload from exhausting memory.
const MAX_HOOK_INPUT_LEN: u64 = 64 << 20;

/// The most kept from an agent's name, model, harness, or session ID.
const MAX_AGENT_FIELD_LEN: usize = 256;

/// Keys whose values hold file contents or patches in some tool's input.
/// They're stripped from every tool, so a tool butter doesn't know by name
/// still can't record what it writes.
const CONTENT_KEYS: [&str; 15] = [
    "content",
    "file_text",
    "new_string",
    "old_string",
    "newString",
    "oldString",
    "newText",
    "oldText",
    "new_str",
    "old_str",
    "insert_text",
    "new_source",
    "patchText",
    "patch",
    "diff",
];

/// The fields of the hook JSON that butter reads. Claude Code and Codex send
/// the same names; butter's own events use `event`, `text`, `tool`, `input`,
/// `harness`, `agent`, and `session`. Everything else, notably
/// `tool_response`, is skipped while parsing without being kept in memory.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Input {
    cwd: Option<String>,
    // Claude Code and Codex.
    hook_event_name: String,
    session_id: String,
    agent_type: String,
    model: String,
    prompt: String,
    tool_name: String,
    tool_input: Option<Value>,
    last_assistant_message: String,
    // butter's own events.
    event: String,
    text: String,
    tool: String,
    input: Option<Value>,
    harness: String,
    agent: String,
    session: String,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let format = match args.command {
        Command::Setup { harness } => {
            print!("{}", setup(harness));
            return Ok(());
        }
        Command::ClaudeCode => Format::ClaudeStyle("claude-code"),
        Command::Codex => Format::ClaudeStyle("codex"),
        Command::Event => Format::Butter,
    };
    if let Err(err) = record(global, format) {
        eprintln!("butter: couldn't record agent activity: {err:#}");
    }
    Ok(())
}

enum Format {
    /// The hook JSON Claude Code and Codex share, with the harness's name.
    ClaudeStyle(&'static str),
    Butter,
}

fn record(global: &ui::Global, format: Format) -> Result<()> {
    let stdin = std::io::Read::take(std::io::stdin(), MAX_HOOK_INPUT_LEN);
    let input: Input = serde_json::from_reader(std::io::BufReader::new(stdin))
        .context("the hook's input isn't JSON")?;

    let dir = match &input.cwd {
        Some(cwd) if global.repository.is_none() => PathBuf::from(cwd),
        _ => global.dir()?,
    };
    let mut repo = match Repo::open_waiting_at_most(&dir, global_config_path().as_deref(), MAX_WAIT)
    {
        Ok(repo) => repo,
        // Agents also work outside butter repositories.
        Err(butter_core::Error::NotARepository(_)) => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let recording = match format {
        Format::ClaudeStyle(harness) => claude_style(&repo, harness, input),
        Format::Butter => butter_event(&repo, input)?,
    };
    if let Some(recording) = recording {
        // The hooks record who edited; the workspace's watcher leaves that
        // to them while they're active.
        butter_core::watch::note_hook(repo.workspace_dir());
        let snapshot = snapshot_with(&mut repo, recording)?;
        if let Some(error) = snapshot.timeline_error {
            anyhow::bail!("{error}");
        }
    }
    Ok(())
}

/// A tool's input as JSON text, without file contents.
///
/// Edit tools carry the text they write, which can include secrets and, for
/// ignored files such as `.env`, contents butter otherwise never records. For
/// tools known to edit files, only the paths and the size of everything else
/// are kept, and for every tool, values under keys that hold contents are
/// replaced with their size. The result always fits the timeline's limit for
/// tool input and is always valid JSON.
/// Also returns the secrets found in it before anything was cut.
fn tool_input(scanner: &Scanner, tool: &str, input: Option<Value>) -> (String, Vec<KnownSecret>) {
    let Some(mut input) = input else {
        return (String::new(), Vec::new());
    };
    let lower = tool.to_ascii_lowercase();
    if lower == "apply_patch" || lower == "patch" {
        input = patch_paths(&input);
    } else if matches!(
        lower.as_str(),
        "write" | "edit" | "multiedit" | "notebookedit" | "str_replace_editor"
    ) {
        strip_contents(&mut input);
    } else {
        strip_content_keys(&mut input);
    }
    fit(scanner, input)
}

/// Shrinks `input` until its JSON fits the timeline's limit for tool input:
/// first by cutting strings shorter, then by dropping trailing array items.
/// Also returns the secrets found in it before anything was cut.
fn fit(scanner: &Scanner, mut input: Value) -> (String, Vec<KnownSecret>) {
    // Some secrets are recognized only with their key, such as
    // `"API_KEY": "..."`, so find them in the whole input before any string
    // is cut, never cut through one, and record them wherever they remain.
    let known = butter_core::timeline::known_secrets_in_json(scanner, &input.to_string());
    let secrets: Vec<String> = known.iter().map(|secret| secret.text.clone()).collect();
    let limit = butter_core::timeline::MAX_TOOL_INPUT_LEN;
    for max_string in [MAX_INPUT_STRING_LEN, 512, 128, 32] {
        cut_strings(&mut input, max_string, &secrets);
        let text = input.to_string();
        if text.len() <= limit {
            return (text, known);
        }
    }
    for max_items in [64, 16, 4, 1, 0] {
        cut_arrays(&mut input, max_items);
        let text = input.to_string();
        if text.len() <= limit {
            return (text, known);
        }
    }
    (serde_json::json!({"truncated": true}).to_string(), known)
}

/// Replaces values under [`CONTENT_KEYS`] with their size, at any depth.
fn strip_content_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if CONTENT_KEYS.contains(&key.as_str()) {
                    *value = Value::String(format!("<{} bytes>", value.to_string().len()));
                } else {
                    strip_content_keys(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_content_keys),
        _ => {}
    }
}

/// Drops array items past `max`, noting how many were dropped.
fn cut_arrays(value: &mut Value, max: usize) {
    match value {
        Value::Array(items) => {
            if items.len() > max {
                let dropped = items.len() - max;
                items.truncate(max);
                items.push(Value::String(format!("<{dropped} more>")));
            }
            items.iter_mut().for_each(|item| cut_arrays(item, max));
        }
        Value::Object(map) => map.values_mut().for_each(|item| cut_arrays(item, max)),
        _ => {}
    }
}

/// Keys whose values are file paths rather than contents.
fn is_path_key(key: &str) -> bool {
    matches!(
        key,
        "file_path" | "filePath" | "path" | "notebook_path" | "old_path" | "new_path"
    )
}

/// Replaces every string except paths with its size.
fn strip_contents(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if let Value::String(text) = value {
                    if !is_path_key(key) {
                        *value = Value::String(format!("<{} bytes>", text.len()));
                    }
                } else {
                    strip_contents(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip_contents),
        Value::String(text) => *value = Value::String(format!("<{} bytes>", text.len())),
        _ => {}
    }
}

/// The files a patch touches, from its `*** Add File:` style headers.
fn patch_paths(input: &Value) -> Value {
    let patch = match input {
        Value::String(text) => text.as_str(),
        _ => input
            .get("command")
            .or_else(|| input.get("patchText"))
            .or_else(|| input.get("patch"))
            .or_else(|| input.get("input"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    };
    let mut files = Vec::new();
    for line in patch.lines() {
        for (prefix, action) in [
            ("*** Add File: ", "add"),
            ("*** Update File: ", "update"),
            ("*** Delete File: ", "delete"),
            ("*** Move to: ", "move"),
        ] {
            if let Some(path) = line.strip_prefix(prefix) {
                files.push(serde_json::json!({"action": action, "path": path.trim()}));
            }
        }
    }
    serde_json::json!({"files": files, "patch": format!("<{} bytes>", patch.len())})
}

/// Cuts every string in `value` to `max` bytes, never through `secrets`.
fn cut_strings(value: &mut Value, max: usize, secrets: &[String]) {
    match value {
        Value::String(text) => {
            *text = butter_core::timeline::truncate_avoiding(std::mem::take(text), max, secrets);
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| cut_strings(item, max, secrets)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| cut_strings(item, max, secrets)),
        _ => {}
    }
}

/// The agent behind an event. Fields the harness doesn't send come from the
/// workspace's recorded agent, if it has one.
fn agent(repo: &Repo, harness: &str, name: String, model: String, session: String) -> Actor {
    let known = repo
        .view()
        .workspaces
        .get(repo.workspace_name())
        .and_then(|workspace| workspace.agent.clone())
        .unwrap_or_default();
    let pick = |given: String, known: String| {
        let value = if given.is_empty() { known } else { given };
        butter_core::timeline::truncate(repo.scanner(), value, MAX_AGENT_FIELD_LEN)
    };
    Actor::Agent(Agent {
        name: pick(name, known.name),
        model: pick(model, known.model),
        harness: butter_core::timeline::truncate(
            repo.scanner(),
            harness.to_owned(),
            MAX_AGENT_FIELD_LEN,
        ),
        session: pick(session, known.session),
    })
}

/// Maps a Claude Code or Codex hook event. Events butter doesn't record
/// return `None`.
fn claude_style(repo: &Repo, harness: &str, input: Input) -> Option<Recording> {
    let scanner = repo.scanner();
    let agent = agent(
        repo,
        harness,
        input.agent_type,
        input.model,
        input.session_id,
    );
    let me = person(repo);
    let mut recording = Recording::edits_by(agent.clone());
    match input.hook_event_name.as_str() {
        "UserPromptSubmit" => {
            // The agent was idle, so files changed since are the person's.
            recording.editor = me.clone();
            recording.after_edit = vec![
                event(
                    scanner,
                    agent,
                    EventKind::Marker {
                        label: "turn".to_owned(),
                    },
                ),
                event(scanner, me, EventKind::Prompt { text: input.prompt }),
            ];
        }
        "PostToolUse" | "PostToolUseFailure" => {
            // Tool output isn't recorded, only what the agent asked for.
            let (tool_input, known) = tool_input(scanner, &input.tool_name, input.tool_input);
            recording.before_edit = vec![event_knowing(
                scanner,
                agent,
                EventKind::ToolCall {
                    tool: input.tool_name,
                    input: tool_input,
                },
                &known,
            )];
        }
        "Stop" | "SubagentStop" => {
            let reply = input.last_assistant_message;
            if !reply.is_empty() {
                recording.after_edit =
                    vec![event(scanner, agent, EventKind::Reply { text: reply })];
            }
        }
        _ => return None,
    }
    Some(recording)
}

/// Maps butter's own event JSON:
///
/// ```json
/// {"event": "prompt" | "reply" | "tool" | "summary" | "marker",
///  "text": "...", "tool": "...", "input": {...},
///  "harness": "opencode", "agent": "...", "model": "...", "session": "...",
///  "cwd": "..."}
/// ```
fn butter_event(repo: &Repo, input: Input) -> Result<Option<Recording>> {
    let scanner = repo.scanner();
    let harness = if input.harness.is_empty() {
        "unknown".to_owned()
    } else {
        input.harness
    };
    let agent = agent(repo, &harness, input.agent, input.model, input.session);
    let me = person(repo);
    let mut recording = Recording::edits_by(agent.clone());
    match input.event.as_str() {
        "prompt" => {
            recording.editor = me.clone();
            recording.after_edit = vec![
                event(
                    scanner,
                    agent,
                    EventKind::Marker {
                        label: "turn".to_owned(),
                    },
                ),
                event(scanner, me, EventKind::Prompt { text: input.text }),
            ];
        }
        "tool" => {
            let (tool_input, known) = tool_input(scanner, &input.tool, input.input);
            recording.before_edit = vec![event_knowing(
                scanner,
                agent,
                EventKind::ToolCall {
                    tool: input.tool,
                    input: tool_input,
                },
                &known,
            )];
        }
        "reply" => {
            recording.after_edit =
                vec![event(scanner, agent, EventKind::Reply { text: input.text })];
        }
        "summary" => {
            recording.after_edit = vec![event(
                scanner,
                agent,
                EventKind::Summary { text: input.text },
            )];
        }
        "marker" => {
            recording.after_edit = vec![event(
                scanner,
                agent,
                EventKind::Marker { label: input.text },
            )];
        }
        other => anyhow::bail!("unknown event {other:?}"),
    }
    Ok(Some(recording))
}

fn setup(harness: Harness) -> String {
    format!("{}\n{}", harness.instructions(), harness.payload())
}

#[cfg(test)]
mod tests {
    use butter_core::timeline::redact;
    use butter_store::Agent;

    use super::*;

    #[test]
    fn a_secret_spread_over_several_strings_is_never_shown_in_part() {
        let scanner = Scanner::default_rules();
        let line = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAABlwAAAAdz";
        let mut lines = vec!["-----BEGIN OPENSSH PRIVATE KEY-----".to_owned()];
        lines.extend((0..40).map(|n| format!("{line}{n:02}QUJDREVG")));
        lines.push("-----END OPENSSH PRIVATE KEY-----".to_owned());
        // Enough else that strings are cut to 32 bytes.
        let other: Vec<String> = (0..400)
            .map(|n| format!("item {n} {}", "w".repeat(60)))
            .collect();
        let input = serde_json::json!({"lines": lines, "other": other});
        let (text, known) = fit(scanner, input);
        let recorded = event_knowing(
            scanner,
            Actor::Agent(Agent::default()),
            EventKind::ToolCall {
                tool: "Bash".to_owned(),
                input: text,
            },
            &known,
        );
        let (shown, _) = redact(scanner, &recorded, &[]);
        let shown = shown.kind.text().unwrap().to_owned();
        assert!(
            !shown.contains(&line[..12]),
            "{}",
            &shown[..shown.len().min(300)]
        );
    }
}
