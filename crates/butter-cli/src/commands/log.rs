use std::collections::{HashMap, HashSet};
use std::io::Write;

use anyhow::Result;
use butter_core::review;
use butter_core::revision::{trunk, visible_commits};
use butter_core::{Repo, timeline, trust};
use butter_store::Commit;
use butter_store::ObjectId;
use renderdag::{Ancestor, GraphRowRenderer, Renderer};
use serde::Serialize;

use crate::ui;

/// How many commits `butter log` shows without `--limit` or `--all`.
const DEFAULT_LIMIT: usize = 16;

/// Show the commit history as a graph, newest first: the latest 16 commits
/// that aren't on the trunk already, with the trunk and where they branch
/// off it, unless `--limit` or `--all` says otherwise. Published commits,
/// which a remote's bookmark is on or built on, are drawn as ◆.
#[derive(clap::Args)]
pub struct Args {
    /// Show at most this many commits.
    #[arg(short = 'n', long, conflicts_with = "all")]
    limit: Option<usize>,

    /// Show every commit, including the trunk's history.
    #[arg(long)]
    all: bool,

    /// Print JSON: each commit's full description, parents, bookmarks,
    /// reviews, and the graph's prefixes for drawing it as the log does.
    #[arg(long)]
    json: bool,
}

/// The bookmarks pointing at `id`: local ones, then `name@remote` ones.
fn bookmarks_at(repo: &Repo, id: &ObjectId) -> (Vec<String>, Vec<String>) {
    let view = repo.view();
    let local = view
        .bookmarks
        .iter()
        .filter(|(_, target)| *target == id)
        .map(|(name, _)| name.clone())
        .collect();
    let remote = view
        .remote_bookmarks
        .iter()
        .flat_map(|(remote, marks)| {
            marks
                .iter()
                .filter(|(_, target)| *target == id)
                .map(move |(name, _)| format!("{name}@{remote}"))
        })
        .collect();
    (local, remote)
}

/// The trusted agents who made every edit in `commit`, if they all are.
fn trusted_agents(
    repo: &Repo,
    commit: &Commit,
    grants: &[trust::TrustedGrant],
) -> Result<Option<Vec<String>>> {
    if grants.is_empty() {
        return Ok(None);
    }
    let events = timeline::events(repo, &commit.change_id)?;
    Ok(trust::trusted_agents(&events, grants, &commit.tree)
        .map(|agents| agents.iter().map(|agent| ui::printable(agent)).collect()))
}

/// `starts` and every commit in `commits` they're built on.
fn ancestors(commits: &HashMap<ObjectId, &Commit>, starts: &[ObjectId]) -> HashSet<ObjectId> {
    let mut found = HashSet::new();
    let mut pending = starts.to_vec();
    while let Some(id) = pending.pop() {
        if let Some(commit) = commits.get(&id)
            && found.insert(id)
        {
            pending.extend(commit.parents.iter().copied());
        }
    }
    found
}

/// Which commits the log shows by default: everything the trunk isn't
/// built on, the trunk itself, and the commits the rest branch off from it.
/// Working copies always show.
fn default_selection(
    repo: &Repo,
    commits: &HashMap<ObjectId, &Commit>,
    trunk: ObjectId,
) -> HashSet<ObjectId> {
    let mut hidden = ancestors(commits, &[trunk]);
    hidden.remove(&trunk);
    for workspace in repo.view().workspaces.values() {
        hidden.remove(&workspace.commit);
    }
    let mut shown: HashSet<ObjectId> = commits
        .keys()
        .filter(|id| !hidden.contains(id))
        .copied()
        .collect();
    let branch_points: Vec<ObjectId> = shown
        .iter()
        .filter(|id| **id != trunk)
        .flat_map(|id| commits[id].parents.iter())
        .filter(|parent| hidden.contains(parent))
        .copied()
        .collect();
    shown.extend(branch_points);
    shown
}

/// Each commit's edges to the listed commits: its parents that are listed,
/// and, through ones that aren't, the nearest listed ancestors. A parent
/// that leads to none is drawn as `~`, except the root.
fn graph_parents(
    sorted: &[(ObjectId, Commit)],
    listed: &HashSet<ObjectId>,
) -> HashMap<ObjectId, Vec<Ancestor<ObjectId>>> {
    // Parents come after their children in `sorted`, so walking it backwards
    // finds a commit's nearest listed ancestors after its parents'.
    let mut nearest: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let near = |nearest: &HashMap<ObjectId, Vec<ObjectId>>, id: &ObjectId| -> Vec<ObjectId> {
        if listed.contains(id) {
            vec![*id]
        } else {
            nearest.get(id).cloned().unwrap_or_default()
        }
    };
    for (id, commit) in sorted.iter().rev() {
        if listed.contains(id) {
            continue;
        }
        let mut found: Vec<ObjectId> = Vec::new();
        for parent in &commit.parents {
            for ancestor in near(&nearest, parent) {
                if !found.contains(&ancestor) {
                    found.push(ancestor);
                }
            }
        }
        nearest.insert(*id, found);
    }

    let mut edges = HashMap::new();
    for (id, commit) in sorted {
        if !listed.contains(id) {
            continue;
        }
        let mut parents: Vec<Ancestor<ObjectId>> = Vec::new();
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let mut elided = false;
        for parent in &commit.parents {
            if listed.contains(parent) {
                if seen.insert(*parent) {
                    parents.push(Ancestor::Parent(*parent));
                }
                continue;
            }
            if *parent == ObjectId::ROOT {
                continue;
            }
            let found = near(&nearest, parent);
            if found.is_empty() {
                elided = true;
            }
            for ancestor in found {
                if seen.insert(ancestor) {
                    parents.push(Ancestor::Ancestor(ancestor));
                }
            }
        }
        if elided {
            parents.push(Ancestor::Anonymous);
        }
        edges.insert(*id, parents);
    }
    edges
}

#[derive(Serialize)]
struct JsonCommit {
    change_id: String,
    commit_id: String,
    parents: Vec<String>,
    author: JsonPerson,
    /// The committer's time, as the log shows it.
    date: String,
    time_millis: i64,
    tz_offset_minutes: i16,
    description: String,
    empty: bool,
    bookmarks: Vec<String>,
    remote_bookmarks: Vec<String>,
    /// Whether this is the working copy of the workspace the log ran in.
    working_copy: bool,
    /// The workspaces whose working copy this is.
    workspaces: Vec<String>,
    /// Whether a remote's bookmark is on it or built on it.
    published: bool,
    trunk: bool,
    root: bool,
    reviews: Vec<JsonReview>,
    /// The trusted agents who made every edit, if they all are.
    #[serde(skip_serializing_if = "Option::is_none")]
    trusted: Option<Vec<String>>,
    graph: JsonGraph,
}

#[derive(Serialize)]
struct JsonPerson {
    name: String,
    email: String,
}

#[derive(Serialize)]
struct JsonReview {
    reviewer: String,
    /// Whether the commit has moved to a different base since.
    moved: bool,
}

/// The graph's text around a commit, as `butter log` draws it.
#[derive(Serialize)]
struct JsonGraph {
    /// Before the commit's first line.
    node: String,
    /// Before its second line.
    body: String,
    /// The lines after it that only join edges.
    edges: Vec<String>,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let working_copy = repo.working_copy_commit_id()?;
    let sorted = visible_commits(&repo)?;
    let by_id: HashMap<ObjectId, &Commit> = sorted.iter().map(|(id, c)| (*id, c)).collect();
    let trunk = trunk(&repo)?;
    let published = {
        let remote: Vec<ObjectId> = repo
            .view()
            .remote_bookmarks
            .values()
            .flat_map(|marks| marks.values())
            .copied()
            .collect();
        ancestors(&by_id, &remote)
    };

    let selected: Vec<ObjectId> = match (&trunk, args.all) {
        (Some((_, trunk)), false) => {
            let shown = default_selection(&repo, &by_id, *trunk);
            sorted
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| shown.contains(id))
                .collect()
        }
        _ => sorted.iter().map(|(id, _)| *id).collect(),
    };
    let limit = match (args.all, args.limit) {
        (true, _) => usize::MAX,
        (false, limit) => limit.unwrap_or(DEFAULT_LIMIT),
    };
    let mut listed: HashSet<ObjectId> = selected.iter().take(limit).copied().collect();
    let show_root = selected.len() == sorted.len() && selected.len() < limit;
    if show_root {
        listed.insert(ObjectId::ROOT);
    }
    let mut edges = graph_parents(&sorted, &listed);

    let grants = trust::grants(&repo, &trust::default_dir()?)?;
    let mut renderer = GraphRowRenderer::new()
        .output()
        .with_min_row_height(1)
        .build_box_drawing();
    let mut out = ui::stdout();
    let mut json = Vec::new();
    let mut marked = false;
    let root = repo.root_commit();
    let rows = selected
        .iter()
        .take(limit)
        .map(|id| (*id, by_id[id]))
        .chain(show_root.then_some((ObjectId::ROOT, &root)));

    for (id, commit) in rows {
        let is_root = id == ObjectId::ROOT;
        let glyph = if id == working_copy {
            "@"
        } else if is_root || published.contains(&id) {
            "◆"
        } else {
            "○"
        };
        let parents = edges.remove(&id).unwrap_or_default();

        if is_root {
            let line = ui::commit_line(&repo, &id)?;
            if args.json {
                let row = renderer.next_row(id, parents, glyph.to_owned(), "\u{1}".to_owned());
                json.push(json_root(&repo, &row, trunk.as_ref())?);
            } else {
                let row = renderer.next_row(id, parents, glyph.to_owned(), line);
                write!(out, "{row}")?;
            }
            continue;
        }

        let (bookmarks, remote_bookmarks) = bookmarks_at(&repo, &id);
        let empty = ui::is_empty(&repo, commit)?;
        let reviews = review::reviews(&repo, commit)?;
        let trusted = if reviews.is_empty() {
            trusted_agents(&repo, commit, &grants)?
        } else {
            None
        };
        marked |= !reviews.is_empty() || trusted.is_some();

        if args.json {
            let row = renderer.next_row(id, parents, glyph.to_owned(), "\u{1}\n\u{2}".to_owned());
            let graph = split_row(&row);
            json.push(JsonCommit {
                change_id: commit.change_id.to_letters(),
                commit_id: id.to_hex(),
                parents: commit.parents.iter().map(ObjectId::to_hex).collect(),
                author: JsonPerson {
                    name: commit.author.name.clone(),
                    email: commit.author.email.clone(),
                },
                date: ui::format_time(&commit.committer.timestamp),
                time_millis: commit.committer.timestamp.millis,
                tz_offset_minutes: commit.committer.timestamp.tz_offset_minutes,
                description: commit.description.clone(),
                empty,
                bookmarks,
                remote_bookmarks,
                working_copy: id == working_copy,
                workspaces: workspaces_at(&repo, &id),
                published: published.contains(&id),
                trunk: trunk.as_ref().is_some_and(|(_, trunk)| *trunk == id),
                root: false,
                reviews: reviews
                    .iter()
                    .map(|review| JsonReview {
                        reviewer: review.reviewer.name.clone(),
                        moved: review.moved,
                    })
                    .collect(),
                trusted,
                graph,
            });
            continue;
        }

        let names: String = bookmarks
            .iter()
            .chain(&remote_bookmarks)
            .map(|name| format!(" {}", ui::printable(name)))
            .collect();
        let header = format!(
            "{} {} {} {}{names}",
            ui::short_change_id(commit),
            ui::short_commit_id(&id),
            ui::author(&commit.author),
            ui::format_time(&commit.committer.timestamp),
        );
        let mut reviewers: Vec<String> = Vec::new();
        for review in &reviews {
            let mut name = ui::printable(&review.reviewer.name);
            if review.moved {
                name.push_str(" before a rebase");
            }
            if !reviewers.contains(&name) {
                reviewers.push(name);
            }
        }
        let reviewed = if !reviewers.is_empty() {
            format!(" (reviewed by {})", reviewers.join(", "))
        } else if let Some(agents) = &trusted {
            format!(" (trusted: {})", agents.join(", "))
        } else {
            String::new()
        };
        let empty = if empty { "(empty) " } else { "" };
        let body = format!("{empty}{}{reviewed}", ui::title(commit));
        let row = renderer.next_row(id, parents, glyph.to_owned(), format!("{header}\n{body}"));
        write!(out, "{row}")?;
    }

    if args.json {
        serde_json::to_writer_pretty(&mut out, &json)?;
        writeln!(out)?;
    }
    out.flush()?;
    if args.limit.is_none() && selected.len() > limit {
        eprintln!(
            "{} older commits not shown; butter log --all shows them",
            selected.len() - limit
        );
    }
    match review::trust_root() {
        review::TrustRoot::Insecure(why) => {
            eprintln!("warning: no reviews or grants count: {why}");
        }
        review::TrustRoot::User if marked => eprintln!(
            "warning: reviews and grants are checked against reviewers in your own config, \
             which agents running as you can change; list them in {}",
            review::SYSTEM_CONFIG
        ),
        _ => {}
    }
    Ok(())
}

/// The workspaces whose working copy is `id`.
fn workspaces_at(repo: &Repo, id: &ObjectId) -> Vec<String> {
    repo.view()
        .workspaces
        .iter()
        .filter(|(_, workspace)| workspace.commit == *id)
        .map(|(name, _)| name.clone())
        .collect()
}

/// Splits a row rendered with `\u{1}` and `\u{2}` as its lines into the
/// graph's prefixes for each, and the edge lines after them.
fn split_row(row: &str) -> JsonGraph {
    let mut graph = JsonGraph {
        node: String::new(),
        body: String::new(),
        edges: Vec::new(),
    };
    for line in row.lines() {
        if let Some((prefix, _)) = line.split_once('\u{1}') {
            graph.node = prefix.to_owned();
        } else if let Some((prefix, _)) = line.split_once('\u{2}') {
            graph.body = prefix.to_owned();
        } else {
            graph.edges.push(line.trim_end().to_owned());
        }
    }
    graph
}

fn json_root(repo: &Repo, row: &str, trunk: Option<&(String, ObjectId)>) -> Result<JsonCommit> {
    let root = repo.root_commit();
    Ok(JsonCommit {
        change_id: root.change_id.to_letters(),
        commit_id: ObjectId::ROOT.to_hex(),
        parents: Vec::new(),
        author: JsonPerson {
            name: String::new(),
            email: String::new(),
        },
        date: String::new(),
        time_millis: 0,
        tz_offset_minutes: 0,
        description: String::new(),
        empty: true,
        bookmarks: Vec::new(),
        remote_bookmarks: Vec::new(),
        working_copy: false,
        workspaces: Vec::new(),
        published: true,
        trunk: trunk.is_some_and(|(_, trunk)| *trunk == ObjectId::ROOT),
        root: true,
        reviews: Vec::new(),
        trusted: None,
        graph: split_row(row),
    })
}
