//! Creating and rewriting commits.

use std::collections::{HashMap, HashSet};

use butter_store::{ChangeId, Commit, ObjectId};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::revision::visible_commits;
use crate::working_copy::{self, move_workspace};

/// Starts a new, empty working-copy commit on top of the current one.
pub fn new_commit(repo: &mut Repo, description: String) -> Result<ObjectId> {
    let parent_id = repo.working_copy_commit_id()?;
    let parent = repo.read_commit(&parent_id)?;
    let signature = repo.signature();
    let commit = Commit {
        tree: parent.tree,
        parents: vec![parent_id],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description,
    };
    let commit_id = repo.store().write(&commit)?;

    let workspace = repo.workspace_name().to_owned();
    repo.transact("new empty commit", None, |view| {
        move_workspace(view, &workspace, parent_id, commit_id)
    })?;
    working_copy::record_unchanged_tree(repo)?;
    Ok(commit_id)
}

/// Starts a new, empty commit on top of `parent_id` and checks it out. The
/// working-copy commit it leaves stays visible, unless it has no changes
/// and no description, like one `new_commit` just made.
pub fn new_on(repo: &mut Repo, parent_id: ObjectId, description: String) -> Result<ObjectId> {
    let old_id = repo.working_copy_commit_id()?;
    let old = repo.read_commit(&old_id)?;
    let unused = is_unused(repo, &old)?;
    // The parents an unused working copy leaves behind, which become heads
    // only with nothing else on them, since snapshots take a working copy
    // that's a head to have no descendants.
    // A working copy on the root alone, as in a new clone, frees nothing,
    // which saves reading every commit to find out.
    let on_root = old.parents.iter().all(|parent| *parent == ObjectId::ROOT);
    let freed: Vec<ObjectId> = if unused && !on_root {
        let graph = Graph::load(repo)?;
        old.parents
            .iter()
            .filter(|parent| **parent != ObjectId::ROOT)
            .filter(|parent| {
                graph
                    .children
                    .get(parent)
                    .into_iter()
                    .flatten()
                    .all(|child| *child == old_id)
            })
            .copied()
            .collect()
    } else {
        Vec::new()
    };
    let parent_tree = if parent_id == ObjectId::ROOT {
        crate::repo::empty_tree_id()
    } else {
        repo.read_commit(&parent_id)?.tree
    };
    let signature = repo.signature();
    let commit = Commit {
        tree: parent_tree,
        parents: vec![parent_id],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description,
    };
    let commit_id = repo.store().write(&commit)?;

    // Before anything is recorded, so a checkout that can't be made never
    // leaves the workspace waiting for it.
    crate::removal::check_checkouts_in(repo.store(), repo.repo_dir(), &[(old.tree, parent_tree)])?;
    let workspace = repo.workspace_name().to_owned();
    let short: String = parent_id.to_hex().chars().take(8).collect();
    repo.transact(format!("new commit on {short}"), None, |view| {
        // What the working copy leaves stays visible: the commit itself if
        // it holds work, or else what it was built on. One with children
        // is visible through them already.
        let was_head = view.heads.contains(&old_id);
        move_workspace(view, &workspace, old_id, commit_id)?;
        if was_head {
            if unused {
                view.heads.extend(freed.iter().copied());
            } else {
                view.heads.insert(old_id);
            }
        }
        view.heads.remove(&parent_id);
        Ok(())
    })?;
    working_copy::update_files(repo)?;
    Ok(commit_id)
}

/// Whether a commit has no description and no changes from its only parent.
pub(crate) fn is_unused(repo: &Repo, commit: &Commit) -> Result<bool> {
    Ok(commit.description.is_empty()
        && commit.parents.len() == 1
        && repo.read_commit(&commit.parents[0])?.tree == commit.tree)
}

/// Changes a commit's description. Descendants are rewritten onto the new
/// version with their trees unchanged, except those other workspaces are
/// built on: they stay on the old version until their workspace moves them.
/// A published commit is refused unless `ignore_immutable`.
pub fn describe(
    repo: &mut Repo,
    id: ObjectId,
    description: String,
    ignore_immutable: bool,
) -> Result<ObjectId> {
    check_rewritable(repo, &[id], ignore_immutable)?;
    let commit = repo.read_commit(&id)?;
    if commit.description == description {
        return Ok(id);
    }
    let change = commit.change_id;
    let mut plan = Plan::default();
    plan.descriptions.insert(id, description);
    let rewritten = execute(repo, &plan, OnConflict::Refuse)?;
    let short_change: String = change.to_letters().chars().take(8).collect();
    finish(repo, &rewritten, format!("describe commit {short_change}"))?;
    Ok(rewritten.replaced.get(&id).copied().unwrap_or(id))
}

/// What a rewrite does to the commits it names. Every visible descendant
/// of them is rebased too, onto their new versions, except commits another
/// workspace is built on: that workspace keeps building on the old
/// versions until it moves itself.
#[derive(Debug, Default)]
pub struct Plan {
    /// Commits that get new parents. A commit's own changes, from its old
    /// first parent to its tree, are kept on top of its new first parent.
    pub parents: HashMap<ObjectId, Vec<ObjectId>>,
    /// Commits that get new trees, as if still on their old parents:
    /// whatever their parents' rewrites change is merged in.
    pub trees: HashMap<ObjectId, ObjectId>,
    /// Commits whose trees in `trees` are final, whatever their parents'
    /// rewrites change.
    pub final_trees: HashSet<ObjectId>,
    pub descriptions: HashMap<ObjectId, String>,
    /// Commits to drop. Their children go onto their parents, without the
    /// dropped commits' changes.
    pub abandoned: HashSet<ObjectId>,
    /// Commits already rewritten, old to new, whose descendants follow.
    pub replaced: HashMap<ObjectId, ObjectId>,
}

impl Plan {
    fn targets(&self) -> HashSet<ObjectId> {
        self.parents
            .keys()
            .chain(self.trees.keys())
            .chain(self.descriptions.keys())
            .chain(self.abandoned.iter())
            .chain(self.replaced.keys())
            .copied()
            .collect()
    }
}

/// What to do when rebasing a descendant conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConflict {
    /// Fail, changing nothing.
    Refuse,
    /// Leave that commit and its descendants on the old versions.
    Leave,
}

/// The commits a [`Plan`] wrote.
#[derive(Debug, Default)]
pub struct Rewritten {
    /// Old commits and their new versions.
    pub replaced: HashMap<ObjectId, ObjectId>,
    /// Dropped commits, and the new parents their children got.
    pub abandoned: HashMap<ObjectId, Vec<ObjectId>>,
    /// Commits left on old versions because rebasing them conflicted, and
    /// the paths that did.
    pub left: Vec<(ObjectId, Vec<Vec<u8>>)>,
    /// The new working-copy commit made when this workspace's was dropped.
    pub new_working_copy: Option<ObjectId>,
    /// Bookmarks on dropped commits that were on the root, which are
    /// deleted, since the root can't have bookmarks.
    pub deleted_bookmarks: Vec<String>,
    /// Commits nothing is built on now, which become heads.
    tips: Vec<ObjectId>,
    /// Commits new ones are built on, which stop being heads.
    built_on: HashSet<ObjectId>,
}

impl Rewritten {
    /// Where a commit is now: its new version, the parents a dropped one's
    /// children went to, or itself.
    pub fn now(&self, id: &ObjectId) -> ObjectId {
        if let Some(new) = self.replaced.get(id) {
            return *new;
        }
        match self.abandoned.get(id) {
            Some(parents) => parents[0],
            None => *id,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.replaced.is_empty() && self.abandoned.is_empty()
    }
}

/// The visible commits, by ID, with each one's visible children. Loaded
/// once per command, since it walks the whole visible history.
pub struct Graph {
    commits: HashMap<ObjectId, Commit>,
    children: HashMap<ObjectId, Vec<ObjectId>>,
}

impl Graph {
    pub fn load(repo: &Repo) -> Result<Graph> {
        let commits: HashMap<ObjectId, Commit> = visible_commits(repo)?.into_iter().collect();
        let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        for (id, commit) in &commits {
            for parent in &commit.parents {
                children.entry(*parent).or_default().push(*id);
            }
        }
        Ok(Graph { commits, children })
    }

    /// Whether `id` has visible children.
    pub fn has_children(&self, id: &ObjectId) -> bool {
        self.children.contains_key(id)
    }

    /// `starts` and every visible commit they're built on.
    fn ancestors_of(&self, starts: &[ObjectId]) -> HashSet<ObjectId> {
        let mut found = HashSet::new();
        for start in starts {
            if !found.contains(start) {
                found.extend(self.ancestors(start));
            }
        }
        found
    }

    fn get(&self, id: &ObjectId) -> Result<&Commit> {
        self.commits.get(id).ok_or_else(|| {
            Error::CantRewrite(format!(
                "commit {} isn't visible, so it can't be rewritten",
                ui_short(id)
            ))
        })
    }

    /// `id` and every visible commit it's built on, the root left out.
    fn ancestors(&self, id: &ObjectId) -> HashSet<ObjectId> {
        let mut found = HashSet::new();
        let mut pending = vec![*id];
        while let Some(id) = pending.pop() {
            if let Some(commit) = self.commits.get(&id)
                && found.insert(id)
            {
                pending.extend(commit.parents.iter().copied());
            }
        }
        found
    }

    /// `id` and every visible commit built on it.
    fn descendants(&self, id: &ObjectId) -> HashSet<ObjectId> {
        let mut found = HashSet::from([*id]);
        let mut pending = vec![*id];
        while let Some(id) = pending.pop() {
            for child in self.children.get(&id).into_iter().flatten() {
                if found.insert(*child) {
                    pending.push(*child);
                }
            }
        }
        found
    }
}

/// Fails unless every one of `ids` can be rewritten here: it isn't the
/// root, another workspace's working copy, or, unless `ignore_immutable`,
/// published.
pub fn check_rewritable(repo: &Repo, ids: &[ObjectId], ignore_immutable: bool) -> Result<()> {
    check_rewritable_in(repo, &Graph::load(repo)?, ids, ignore_immutable)
}

/// Like [`check_rewritable`], with the visible commits already loaded.
pub fn check_rewritable_in(
    repo: &Repo,
    graph: &Graph,
    ids: &[ObjectId],
    ignore_immutable: bool,
) -> Result<()> {
    for id in ids {
        if *id == ObjectId::ROOT {
            return Err(Error::RootCommit);
        }
        if let Some(owner) = other_workspace_at(repo, *id) {
            return Err(Error::OtherWorkspace(owner));
        }
    }
    if !ignore_immutable {
        let immutable = immutable_in(repo, graph);
        if let Some(id) = ids.iter().find(|id| immutable.contains(id)) {
            return Err(Error::Immutable(short_change(repo, id)?));
        }
    }
    Ok(())
}

/// The commits a remote's bookmark is on or built on: published, so a
/// rewrite would leave the host's copy behind.
pub fn immutable(repo: &Repo) -> Result<HashSet<ObjectId>> {
    Ok(immutable_in(repo, &Graph::load(repo)?))
}

pub(crate) fn immutable_in(repo: &Repo, graph: &Graph) -> HashSet<ObjectId> {
    let published: Vec<ObjectId> = repo
        .view()
        .remote_bookmarks
        .values()
        .flat_map(|marks| marks.values())
        .copied()
        .collect();
    graph.ancestors_of(&published)
}

fn short_change(repo: &Repo, id: &ObjectId) -> Result<String> {
    let change = repo.read_commit(id)?.change_id;
    Ok(change.to_letters().chars().take(8).collect())
}

/// The tree of `id`, the empty tree for the root.
fn tree_of(repo: &Repo, id: &ObjectId) -> Result<ObjectId> {
    if *id == ObjectId::ROOT {
        return Ok(crate::repo::empty_tree_id());
    }
    Ok(repo.read_commit(id)?.tree)
}

/// Writes the commits `plan` calls for, and rebases their descendants, but
/// records nothing; [`apply`] does, in an operation.
pub fn execute(repo: &Repo, plan: &Plan, on_conflict: OnConflict) -> Result<Rewritten> {
    execute_in(repo, &Graph::load(repo)?, plan, on_conflict)
}

/// Like [`execute`], with the visible commits already loaded.
pub fn execute_in(
    repo: &Repo,
    graph: &Graph,
    plan: &Plan,
    on_conflict: OnConflict,
) -> Result<Rewritten> {
    let by_id: HashMap<ObjectId, &Commit> = graph
        .commits
        .iter()
        .map(|(id, commit)| (*id, commit))
        .collect();
    let children = &graph.children;
    let targets = plan.targets();
    for target in &targets {
        if !by_id.contains_key(target) {
            return Err(Error::CantRewrite(format!(
                "commit {} isn't visible, so it can't be rewritten",
                ui_short(target)
            )));
        }
    }
    let others: Vec<ObjectId> = repo
        .view()
        .workspaces
        .iter()
        .filter(|(name, _)| *name != repo.workspace_name())
        .map(|(_, workspace)| workspace.commit)
        .collect();
    let protected = graph.ancestors_of(&others);

    // The targets and every descendant they carry along.
    let mut affected: HashSet<ObjectId> = targets.clone();
    let mut pending: Vec<ObjectId> = targets.iter().copied().collect();
    while let Some(id) = pending.pop() {
        for child in children.get(&id).into_iter().flatten() {
            if !protected.contains(child) && affected.insert(*child) {
                pending.push(*child);
            }
        }
    }
    let new_parents_of = |id: &ObjectId| -> Vec<ObjectId> {
        match plan.parents.get(id) {
            Some(parents) => parents.clone(),
            None => by_id[id].parents.clone(),
        }
    };

    // Parents before children, by the parents each commit will have.
    let mut waiting: HashMap<ObjectId, usize> = HashMap::new();
    let mut dependents: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    for id in &affected {
        if plan.replaced.contains_key(id) {
            continue;
        }
        let deps: HashSet<ObjectId> = new_parents_of(id)
            .into_iter()
            .filter(|parent| affected.contains(parent) && !plan.replaced.contains_key(parent))
            .collect();
        waiting.insert(*id, deps.len());
        for dep in deps {
            dependents.entry(dep).or_default().push(*id);
        }
    }
    let mut ready: Vec<ObjectId> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    ready.sort();
    let mut order = Vec::new();
    while let Some(id) = ready.pop() {
        order.push(id);
        for dependent in dependents.get(&id).into_iter().flatten() {
            let count = waiting.get_mut(dependent).expect("dependents wait");
            *count -= 1;
            if *count == 0 {
                ready.push(*dependent);
            }
        }
    }
    if order.len() != waiting.len() {
        return Err(Error::CantRewrite(
            "a commit can't go onto itself or one of its descendants".to_owned(),
        ));
    }

    let mut out = Rewritten {
        replaced: plan.replaced.clone(),
        ..Rewritten::default()
    };
    let mapped = |out: &Rewritten, parent: &ObjectId| -> Vec<ObjectId> {
        if let Some(new) = out.replaced.get(parent) {
            return vec![*new];
        }
        match out.abandoned.get(parent) {
            Some(parents) => parents.clone(),
            None => vec![*parent],
        }
    };
    let signature = repo.signature();
    for id in order {
        let commit = by_id[&id];
        let mut parents: Vec<ObjectId> = Vec::new();
        for parent in new_parents_of(&id) {
            for now in mapped(&out, &parent) {
                if !parents.contains(&now) {
                    parents.push(now);
                }
            }
        }
        if parents.len() > 1 {
            parents.retain(|parent| *parent != ObjectId::ROOT);
        }
        if parents.is_empty() {
            parents.push(ObjectId::ROOT);
        }
        if plan.abandoned.contains(&id) {
            out.abandoned.insert(id, parents);
            continue;
        }

        let mut tree = plan.trees.get(&id).copied().unwrap_or(commit.tree);
        if !plan.final_trees.contains(&id) {
            // Each parent's change, from what this commit was made on to
            // what it's on now, merged in.
            let mut moves = Vec::new();
            if plan.parents.contains_key(&id) {
                let old = commit.parents.first().copied().unwrap_or(ObjectId::ROOT);
                moves.push((tree_of(repo, &old)?, tree_of(repo, &parents[0])?));
            } else {
                for old in &commit.parents {
                    let now = mapped(&out, old)[0];
                    moves.push((tree_of(repo, old)?, tree_of(repo, &now)?));
                }
            }
            let mut conflicts = None;
            for (base, now) in moves {
                if base == now {
                    continue;
                }
                match crate::merge::merge_trees(repo.store(), &base, &now, &tree)? {
                    Ok(merged) => tree = merged,
                    Err(paths) => {
                        conflicts = Some(paths);
                        break;
                    }
                }
            }
            if let Some(paths) = conflicts {
                match on_conflict {
                    OnConflict::Refuse => {
                        return Err(Error::Conflict {
                            change: short_change(repo, &id)?,
                            paths: crate::merge::describe_conflicts(&paths),
                        });
                    }
                    OnConflict::Leave => {
                        // Its children see it unchanged, and stay on it.
                        out.left.push((id, paths));
                        continue;
                    }
                }
            }
        }
        let description = plan
            .descriptions
            .get(&id)
            .cloned()
            .unwrap_or_else(|| commit.description.clone());
        if parents == commit.parents && tree == commit.tree && description == commit.description {
            continue;
        }
        let new = repo.store().write(&Commit {
            tree,
            parents,
            description,
            committer: signature.clone(),
            ..commit.clone()
        })?;
        out.replaced.insert(id, new);
    }
    // A dropped working copy is replaced by a new, empty one where it was.
    let working_copy = repo.working_copy_commit_id()?;
    if let Some(parents) = out.abandoned.get(&working_copy) {
        let new = repo.store().write(&Commit {
            tree: tree_of(repo, &parents[0])?,
            parents: parents.clone(),
            change_id: ChangeId::random(),
            author: signature.clone(),
            committer: signature,
            description: String::new(),
        })?;
        out.new_working_copy = Some(new);
    }

    let mut built_on: HashSet<ObjectId> = HashSet::new();
    for new in out.replaced.values().chain(out.new_working_copy.iter()) {
        built_on.extend(repo.read_commit(new)?.parents);
    }
    out.tips = out
        .replaced
        .values()
        .chain(out.new_working_copy.iter())
        .filter(|new| !built_on.contains(new))
        .copied()
        .collect();
    // A commit something moved off, as a dropped commit's parent or the old
    // parent of one rebased elsewhere, is a head only if nothing is left on
    // it, since snapshots take a working copy that's a head to have no
    // descendants.
    let mut freed: Vec<ObjectId> = out
        .abandoned
        .values()
        .flatten()
        .chain(
            out.replaced
                .keys()
                .flat_map(|old| by_id[old].parents.iter()),
        )
        .filter(|parent| {
            **parent != ObjectId::ROOT
                && !out.abandoned.contains_key(parent)
                && !out.replaced.contains_key(parent)
        })
        .copied()
        .collect();
    freed.sort();
    freed.dedup();
    for parent in freed {
        let still_built_on = built_on.contains(&parent)
            || children.get(&parent).into_iter().flatten().any(|child| {
                !out.abandoned.contains_key(child) && !out.replaced.contains_key(child)
            });
        if !still_built_on {
            out.tips.push(parent);
        }
    }
    out.built_on = built_on;
    let view = repo.view();
    out.deleted_bookmarks = view
        .bookmarks
        .iter()
        .filter(|(_, target)| {
            out.abandoned
                .get(target)
                .is_some_and(|parents| parents[0] == ObjectId::ROOT)
        })
        .map(|(name, _)| name.clone())
        .collect();
    Ok(out)
}

/// Records `rewritten` in `view`: heads and bookmarks follow each commit to
/// its new version, bookmarks on a dropped commit go to its first parent,
/// and `workspace`'s working copy follows its commit.
pub fn apply(view: &mut butter_store::View, rewritten: &Rewritten, workspace: &str) {
    for (old, new) in &rewritten.replaced {
        view.heads.remove(old);
        view.move_bookmarks(old, new);
        if let Some(entry) = view.workspaces.get_mut(workspace)
            && entry.commit == *old
        {
            entry.commit = *new;
        }
    }
    for (old, parents) in &rewritten.abandoned {
        view.heads.remove(old);
        let parent = parents[0];
        if parent == ObjectId::ROOT {
            view.bookmarks.retain(|_, target| target != old);
        } else {
            view.move_bookmarks(old, &parent);
        }
        if let Some(entry) = view.workspaces.get_mut(workspace)
            && entry.commit == *old
            && let Some(new) = rewritten.new_working_copy
        {
            entry.commit = new;
        }
    }
    // Snapshots take a working copy that's a head to have no descendants,
    // so a commit something new is built on, as a rebase's destination,
    // stops being one.
    view.heads.retain(|head| !rewritten.built_on.contains(head));
    view.heads.extend(rewritten.tips.iter().copied());
}

/// Records `rewritten` as an operation, and updates the files on disk if
/// this workspace's working copy moved. Checks first that the checkout can
/// be made, so a missing file never leaves the workspace waiting for it.
pub fn finish(repo: &mut Repo, rewritten: &Rewritten, description: String) -> Result<()> {
    if rewritten.is_empty() {
        return Ok(());
    }
    let old = repo.working_copy_commit_id()?;
    let new = match rewritten.new_working_copy {
        Some(new) if rewritten.abandoned.contains_key(&old) => new,
        _ => rewritten.replaced.get(&old).copied().unwrap_or(old),
    };
    let (old_tree, new_tree) = (tree_of(repo, &old)?, tree_of(repo, &new)?);
    if old_tree != new_tree {
        crate::removal::check_checkouts_in(repo.store(), repo.repo_dir(), &[(old_tree, new_tree)])?;
    }
    let workspace = repo.workspace_name().to_owned();
    repo.transact(description, None, |view| {
        // Rewritten from the view this command read; one that moved the
        // workspace since would be undone.
        if view.workspaces.get(&workspace).map(|entry| entry.commit) != Some(old) {
            return Err(Error::WorkspaceChanged(workspace.clone()));
        }
        apply(view, rewritten, &workspace);
        Ok(())
    })?;
    working_copy::update_files(repo)
}

fn ui_short(id: &ObjectId) -> String {
    id.to_hex().chars().take(12).collect()
}

/// The workspace other than this one whose working copy is `id`, if any.
fn other_workspace_at(repo: &Repo, id: ObjectId) -> Option<String> {
    repo.view()
        .workspaces
        .iter()
        .find(|(name, workspace)| workspace.commit == id && *name != repo.workspace_name())
        .map(|(name, _)| name.clone())
}

/// Drops `ids`. Their descendants go onto their parents, without their
/// changes, and bookmarks on them go to their first parents. Dropping this
/// workspace's working copy starts a new, empty one where it was.
pub fn abandon(repo: &mut Repo, ids: &[ObjectId], ignore_immutable: bool) -> Result<Rewritten> {
    let graph = Graph::load(repo)?;
    check_rewritable_in(repo, &graph, ids, ignore_immutable)?;
    for id in ids {
        // Its children would keep only its first parent's side.
        if graph.get(id)?.parents.len() > 1 && graph.has_children(id) {
            return Err(Error::CantRewrite(format!(
                "commit {} is a merge with commits on it, which can't be dropped yet",
                short_change(repo, id)?
            )));
        }
    }
    let mut plan = Plan::default();
    plan.abandoned.extend(ids.iter().copied());
    let rewritten = execute_in(repo, &graph, &plan, OnConflict::Refuse)?;
    let shown = match ids {
        [one] => format!("abandon commit {}", short_change(repo, one)?),
        many => format!("abandon {} commits", many.len()),
    };
    finish(repo, &rewritten, shown)?;
    Ok(rewritten)
}

/// Which commits a rebase moves.
#[derive(Debug, Clone, Copy)]
pub enum RebaseWhat {
    /// Only this commit; its children go onto its parents.
    Revision(ObjectId),
    /// This commit and its descendants.
    Source(ObjectId),
    /// The commits this one is built on that the destination isn't,
    /// with their descendants: the whole branch.
    Branch(ObjectId),
}

/// Moves commits onto `destination`, keeping each one's own changes, and
/// rebases their descendants.
pub fn rebase(
    repo: &mut Repo,
    what: RebaseWhat,
    destination: ObjectId,
    ignore_immutable: bool,
) -> Result<Rewritten> {
    let graph = Graph::load(repo)?;
    if destination != ObjectId::ROOT {
        graph.get(&destination)?;
    }
    let mut plan = Plan::default();
    let (moved, description) = match what {
        RebaseWhat::Revision(id) => {
            let commit = graph.get(&id)?;
            if id == destination {
                return Err(Error::CantRewrite(
                    "a commit can't go onto itself".to_owned(),
                ));
            }
            plan.parents.insert(id, vec![destination]);
            // Its children take its place, without its changes.
            let mut moved = vec![id];
            for child in graph.children.get(&id).into_iter().flatten() {
                if graph.commits[child].parents.first() != Some(&id) {
                    return Err(Error::CantRewrite(format!(
                        "commit {} is a merge with it as a later parent, which can't be \
                         moved off it yet; move both with `-s`",
                        short_change(repo, child)?
                    )));
                }
                let mut parents = Vec::new();
                for parent in &graph.commits[child].parents {
                    let instead = if *parent == id {
                        commit.parents.clone()
                    } else {
                        vec![*parent]
                    };
                    for parent in instead {
                        if !parents.contains(&parent) {
                            parents.push(parent);
                        }
                    }
                }
                plan.parents.insert(*child, parents);
                moved.push(*child);
            }
            (moved, format!("rebase commit {}", short_change(repo, &id)?))
        }
        RebaseWhat::Source(id) => {
            graph.get(&id)?;
            if graph.descendants(&id).contains(&destination) {
                return Err(Error::CantRewrite(
                    "a commit can't go onto itself or one of its descendants".to_owned(),
                ));
            }
            plan.parents.insert(id, vec![destination]);
            (
                vec![id],
                format!("rebase commit {} and descendants", short_change(repo, &id)?),
            )
        }
        RebaseWhat::Branch(id) => {
            graph.get(&id)?;
            let below = graph.ancestors(&destination);
            let branch: HashSet<ObjectId> = graph
                .ancestors(&id)
                .into_iter()
                .filter(|commit| !below.contains(commit))
                .collect();
            let mut roots: Vec<ObjectId> = branch
                .iter()
                .filter(|commit| {
                    !graph.commits[*commit]
                        .parents
                        .iter()
                        .any(|parent| branch.contains(parent))
                })
                .copied()
                .collect();
            roots.sort();
            for root in &roots {
                if graph.descendants(root).contains(&destination) {
                    return Err(Error::CantRewrite(
                        "a commit can't go onto itself or one of its descendants".to_owned(),
                    ));
                }
                plan.parents.insert(*root, vec![destination]);
            }
            (
                roots,
                format!("rebase branch of {}", short_change(repo, &id)?),
            )
        }
    };
    check_rewritable_in(repo, &graph, &moved, ignore_immutable)?;
    // Commits already on the destination stay as they are.
    plan.parents
        .retain(|id, parents| graph.commits[id].parents != *parents);
    let rewritten = execute_in(repo, &graph, &plan, OnConflict::Refuse)?;
    finish(repo, &rewritten, description)?;
    Ok(rewritten)
}

/// What [`squash`] moves, and where.
#[derive(Debug, Clone, Default)]
pub struct Squash {
    /// The commit whose changes move.
    pub from: Option<ObjectId>,
    /// Where they go; the commit's parent if `None`.
    pub into: Option<ObjectId>,
    /// Only the changes to these paths, files or directories; every change
    /// if empty.
    pub paths: Vec<Vec<u8>>,
    /// The description the destination gets. Without one, a source left
    /// empty gives its description to the destination.
    pub description: Option<String>,
    /// Keep the source even once it has no changes left.
    pub keep_emptied: bool,
}

/// Whether `path` is one of `paths` or inside one of them.
pub(crate) fn path_selected(paths: &[Vec<u8>], path: &[u8]) -> bool {
    paths.is_empty()
        || paths.iter().any(|selected| {
            path == selected.as_slice()
                || (path.starts_with(selected) && path.get(selected.len()) == Some(&b'/'))
        })
}

/// Moves a commit's changes, or those to some paths, into another commit,
/// its parent by default. A source left with no changes and no description
/// of its own to keep is dropped.
pub fn squash(repo: &mut Repo, squash: &Squash, ignore_immutable: bool) -> Result<Rewritten> {
    let graph = Graph::load(repo)?;
    let from = match squash.from {
        Some(from) => from,
        None => repo.working_copy_commit_id()?,
    };
    let source = graph.get(&from)?.clone();
    let into = match squash.into {
        Some(into) => into,
        None => match source.parents.as_slice() {
            [parent] if *parent != ObjectId::ROOT => *parent,
            [_] => {
                return Err(Error::CantRewrite(
                    "the commit is on the root, which can't take changes".to_owned(),
                ));
            }
            _ => {
                return Err(Error::CantRewrite(
                    "the commit has several parents; say which with `--into`".to_owned(),
                ));
            }
        },
    };
    if into == from {
        return Err(Error::CantRewrite(
            "a commit can't be squashed into itself".to_owned(),
        ));
    }
    let destination = graph.get(&into)?.clone();
    check_rewritable_in(repo, &graph, &[from, into], ignore_immutable)?;
    if source.parents.len() > 1 {
        return Err(Error::CantRewrite(
            "the commit is a merge, whose changes can't be squashed yet".to_owned(),
        ));
    }

    let base = tree_of(repo, source.parents.first().unwrap_or(&ObjectId::ROOT))?;
    let changes = crate::diff::diff_trees(repo.store(), &base, &source.tree)?;
    let chosen: Vec<_> = changes
        .into_iter()
        .filter(|change| path_selected(&squash.paths, &change.path))
        .collect();
    if chosen.is_empty() {
        return Ok(Rewritten::default());
    }
    let moving: std::collections::BTreeMap<Vec<u8>, Option<crate::tree::FileEntry>> = chosen
        .iter()
        .map(|change| (change.path.clone(), change.after))
        .collect();
    let staying: std::collections::BTreeMap<Vec<u8>, Option<crate::tree::FileEntry>> = chosen
        .iter()
        .map(|change| (change.path.clone(), change.before))
        .collect();
    let with_moved = crate::tree::update(repo.store(), &base, &moving)?;
    let rest = crate::tree::update(repo.store(), &source.tree, &staying)?;

    let mut plan = Plan::default();
    if graph.descendants(&from).contains(&into) {
        // The destination has the changes already; it keeps them while
        // the commits between lose them.
        plan.trees.insert(into, destination.tree);
        plan.final_trees.insert(into);
    } else {
        let merged =
            crate::merge::merge_trees(repo.store(), &base, &destination.tree, &with_moved)?;
        let tree = merged.map_err(|paths| Error::Conflict {
            change: destination.change_id.to_letters().chars().take(8).collect(),
            paths: crate::merge::describe_conflicts(&paths),
        })?;
        plan.trees.insert(into, tree);
    }
    let emptied = rest == base && !squash.keep_emptied;
    let description = match &squash.description {
        Some(description) => description.clone(),
        None if emptied => join_descriptions(&destination.description, &source.description),
        None => destination.description.clone(),
    };
    plan.descriptions.insert(into, description);
    if emptied {
        plan.abandoned.insert(from);
    } else {
        plan.trees.insert(from, rest);
    }
    let rewritten = execute_in(repo, &graph, &plan, OnConflict::Refuse)?;
    finish(
        repo,
        &rewritten,
        format!(
            "squash commit {} into {}",
            short_change(repo, &from)?,
            short_change(repo, &into)?
        ),
    )?;
    Ok(rewritten)
}

/// Two descriptions as one, the first's first, without repeating one that's
/// empty.
fn join_descriptions(first: &str, second: &str) -> String {
    match (first.trim().is_empty(), second.trim().is_empty()) {
        (_, true) => first.to_owned(),
        (true, false) => second.to_owned(),
        (false, false) => format!("{}\n\n{}", first.trim_end(), second),
    }
}

/// Checks out `id` to edit it: from now on, what changes in the files goes
/// into that commit, and its descendants are rebased onto each new
/// version. The working copy left stays visible, unless it has no changes
/// and no description.
pub fn edit(repo: &mut Repo, id: ObjectId, ignore_immutable: bool) -> Result<()> {
    let graph = Graph::load(repo)?;
    check_rewritable_in(repo, &graph, &[id], ignore_immutable)?;
    graph.get(&id)?;
    // Snapshots take a working copy that's a head to have no descendants,
    // so it's one exactly when it has none.
    let is_tip = !graph.has_children(&id);
    let old_id = repo.working_copy_commit_id()?;
    if old_id == id {
        return Ok(());
    }
    let old = repo.read_commit(&old_id)?;
    let unused = is_unused(repo, &old)? && !graph.children.contains_key(&old_id);
    let tree = repo.read_commit(&id)?.tree;
    crate::removal::check_checkouts_in(repo.store(), repo.repo_dir(), &[(old.tree, tree)])?;
    let workspace = repo.workspace_name().to_owned();
    let short = short_change(repo, &id)?;
    repo.transact(format!("edit commit {short}"), None, |view| {
        let entry = view
            .workspaces
            .get_mut(&workspace)
            .ok_or_else(|| Error::UnknownWorkspace(workspace.clone()))?;
        if entry.commit != old_id {
            return Err(Error::WorkspaceChanged(workspace.clone()));
        }
        entry.commit = id;
        if is_tip {
            view.heads.insert(id);
        } else {
            view.heads.remove(&id);
        }
        if unused && view.heads.remove(&old_id) {
            // What it was built on stays visible, as a head if nothing
            // else is on it.
            for parent in old
                .parents
                .iter()
                .filter(|parent| **parent != ObjectId::ROOT)
            {
                let others = graph.children.get(parent).into_iter().flatten();
                if others.filter(|child| **child != old_id).count() == 0 {
                    view.heads.insert(*parent);
                }
            }
        }
        Ok(())
    })?;
    working_copy::update_files(repo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_commits_and_the_root_are_refused_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first = repo.working_copy_commit_id().unwrap();
        describe(&mut repo, first, "first".to_owned(), true).unwrap();
        let first = repo.working_copy_commit_id().unwrap();
        new_commit(&mut repo, String::new()).unwrap();
        repo.transact("fetch", None, |view| {
            view.remote_bookmarks
                .entry("origin".to_owned())
                .or_default()
                .insert("main".to_owned(), first);
            Ok(())
        })
        .unwrap();

        let refused = abandon(&mut repo, &[first], false).unwrap_err();
        assert!(matches!(refused, Error::Immutable(_)), "{refused}");
        let refused = edit(&mut repo, first, false).unwrap_err();
        assert!(matches!(refused, Error::Immutable(_)), "{refused}");
        assert!(matches!(
            abandon(&mut repo, &[ObjectId::ROOT], true),
            Err(Error::RootCommit)
        ));
        // Asked to, it's rewritten.
        let rewritten = abandon(&mut repo, &[first], true).unwrap();
        assert!(rewritten.abandoned.contains_key(&first));
        let working_copy = repo.working_copy_commit_id().unwrap();
        assert_eq!(
            repo.read_commit(&working_copy).unwrap().parents,
            [ObjectId::ROOT]
        );
    }

    #[test]
    fn describing_a_parent_rewrites_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first = repo.working_copy_commit_id().unwrap();
        let first_change = repo.read_commit(&first).unwrap().change_id;
        let second = new_commit(&mut repo, String::new()).unwrap();
        let second_change = repo.read_commit(&second).unwrap().change_id;
        assert_eq!(repo.view().heads.len(), 1);

        let new_first = describe(&mut repo, first, "First".to_owned(), true).unwrap();
        assert_ne!(new_first, first);

        let working_copy = repo.working_copy_commit_id().unwrap();
        let child = repo.read_commit(&working_copy).unwrap();
        assert_eq!(child.change_id, second_change);
        assert_eq!(child.parents, vec![new_first]);
        let parent = repo.read_commit(&new_first).unwrap();
        assert_eq!(parent.change_id, first_change);
        assert_eq!(parent.description, "First");
        assert_eq!(repo.view().heads, [working_copy].into());

        let unchanged = describe(&mut repo, new_first, "First".to_owned(), true).unwrap();
        assert_eq!(unchanged, new_first);
        assert!(matches!(
            describe(&mut repo, ObjectId::ROOT, "x".to_owned(), true),
            Err(Error::RootCommit)
        ));
    }
}
