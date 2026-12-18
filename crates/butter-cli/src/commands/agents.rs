use std::collections::HashMap;
use std::io::Write;

use anyhow::{Result, bail};
use butter_core::Repo;
use butter_core::diff::{diff_trees, hunks};
use butter_core::working_copy::snapshot;
use butter_core::workspace;
use butter_store::ObjectId;
use serde::Serialize;

use crate::ui;

/// Show what every workspace is changing, down to the lines. Experimental.
///
/// Turn it on with `agent_index = true` under `[experimental]` in your
/// global config.
#[derive(clap::Args)]
pub struct Args {
    /// Print JSON for agents and scripts.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct WorkspaceEntry {
    name: String,
    current: bool,
    path: String,
    agent: Option<AgentEntry>,
    change_id: String,
    commit_id: String,
    description: String,
    /// The workspace couldn't be recorded just now, because a command was
    /// running in it or because of `problem`, so this is its last recorded
    /// state.
    stale: bool,
    /// Why the workspace couldn't be recorded, if something went wrong.
    problem: Option<String>,
    files: Vec<FileEntry>,
}

#[derive(Serialize)]
struct AgentEntry {
    name: String,
    model: String,
    harness: String,
    session: String,
}

#[derive(Serialize)]
struct FileEntry {
    path: String,
    status: &'static str,
    /// Changed line ranges, or `null` for binary files.
    hunks: Option<Vec<HunkEntry>>,
}

#[derive(Serialize)]
struct HunkEntry {
    old_start: usize,
    old_lines: usize,
    new_start: usize,
    new_lines: usize,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo_to_read(global)?;
    if !repo.config().experimental.agent_index {
        bail!(
            "the agent index is experimental; turn it on with `agent_index = true` under \
             `[experimental]` in ~/.config/butter/butter.toml"
        );
    }

    // Record each workspace's latest files, unless a command is using it.
    // A workspace that can't be recorded, such as one whose directory was
    // deleted, shows its last recorded state and the problem.
    let names: Vec<String> = repo.view().workspaces.keys().cloned().collect();
    let mut stale = Vec::new();
    let mut problems: HashMap<String, String> = HashMap::new();
    for name in &names {
        if name == repo.workspace_name() {
            continue;
        }
        let recorded = repo
            .try_open_other(name)
            .and_then(|other| other.map(|mut other| snapshot(&mut other)).transpose());
        match recorded {
            Ok(Some(_)) => {}
            Ok(None) => stale.push(name.clone()),
            Err(err) => {
                stale.push(name.clone());
                problems.insert(name.clone(), err.to_string());
            }
        }
    }
    repo.reload()?;

    let entries = names
        .iter()
        .map(|name| {
            let mut entry = entry(&repo, name, stale.contains(name))?;
            entry.problem = problems.remove(name);
            Ok(entry)
        })
        .collect::<Result<Vec<_>>>()?;

    let mut out = ui::stdout();
    if args.json {
        serde_json::to_writer_pretty(&mut out, &entries)?;
        writeln!(out)?;
    } else {
        for entry in &entries {
            let marker = if entry.current { '@' } else { ' ' };
            writeln!(
                out,
                "{marker} {}: {}",
                entry.name,
                ui::printable(&entry.description)
            )?;
            if let Some(agent) = &entry.agent {
                writeln!(out, "    agent: {}", agent_text(agent))?;
            }
            if let Some(problem) = &entry.problem {
                writeln!(out, "    problem: {}", ui::printable(problem))?;
            }
            for file in &entry.files {
                let ranges = match &file.hunks {
                    None => " (binary)".to_owned(),
                    Some(hunks) => hunks
                        .iter()
                        .map(|hunk| format!(" +{},{}", hunk.new_start, hunk.new_lines))
                        .collect(),
                };
                writeln!(
                    out,
                    "    {} {}{ranges}",
                    file.status,
                    ui::printable(&file.path)
                )?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

fn agent_text(agent: &AgentEntry) -> String {
    ui::agent(&butter_store::Agent {
        name: agent.name.clone(),
        model: agent.model.clone(),
        harness: agent.harness.clone(),
        session: agent.session.clone(),
    })
}

fn entry(repo: &Repo, name: &str, stale: bool) -> Result<WorkspaceEntry> {
    let workspace = &repo.view().workspaces[name];
    let commit_id: ObjectId = workspace.commit;
    let commit = repo.read_commit(&commit_id)?;
    let parent_tree = match commit.parents.first() {
        Some(parent) => repo.read_commit(parent)?.tree,
        None => commit.tree,
    };

    let mut files = Vec::new();
    for change in diff_trees(repo.store(), &parent_tree, &commit.tree)? {
        // Large files' lines aren't indexed.
        let read = |entry: Option<butter_core::tree::FileEntry>| -> Result<Vec<u8>> {
            match entry {
                Some(entry) if entry.kind.is_large() => Ok(Vec::new()),
                Some(entry) => Ok(repo.read_blob(&entry.id)?),
                None => Ok(Vec::new()),
            }
        };
        let hunks = hunks(&read(change.before)?, &read(change.after)?).map(|hunks| {
            hunks
                .into_iter()
                .map(|hunk| HunkEntry {
                    old_start: hunk.old_start,
                    old_lines: hunk.old_lines,
                    new_start: hunk.new_start,
                    new_lines: hunk.new_lines,
                })
                .collect()
        });
        files.push(FileEntry {
            path: String::from_utf8_lossy(&change.path).into_owned(),
            status: match change.status_letter() {
                'A' => "added",
                'D' => "deleted",
                _ => "modified",
            },
            hunks,
        });
    }

    Ok(WorkspaceEntry {
        name: name.to_owned(),
        current: name == repo.workspace_name(),
        path: workspace::path(repo, name)?.display().to_string(),
        agent: workspace.agent.as_ref().map(|agent| AgentEntry {
            name: agent.name.clone(),
            model: agent.model.clone(),
            harness: agent.harness.clone(),
            session: agent.session.clone(),
        }),
        change_id: commit.change_id.to_letters(),
        commit_id: commit_id.to_hex(),
        description: commit.description,
        stale,
        problem: None,
        files,
    })
}
