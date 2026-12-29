//! `butter remote`, `butter fetch`, and `butter push`.

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::sync::auth::NAMESPACE;
use butter_core::sync::client::{Client, HostInfo};
use butter_core::sync::remote::{self, BaseUrl};
use butter_core::sync::{fetch, push};

use crate::http::Https;
use crate::ui;

/// Manage remotes: other copies of this repository on butter hosts.
#[derive(clap::Args)]
pub struct RemoteArgs {
    #[command(subcommand)]
    command: RemoteCommand,
}

#[derive(clap::Subcommand)]
enum RemoteCommand {
    /// Add a remote, such as `butter remote add origin https://toasty.sh/essam/project`.
    Add { name: String, url: String },
    /// List remotes.
    List,
    /// Remove a remote and its bookmarks.
    Remove { name: String },
    /// Delete the temporary bookmarks an interrupted push left on a remote,
    /// which hold commits it sent.
    Clean { name: String },
    /// Show the SSH key butter signs in to a remote with, and how, without
    /// signing anything.
    Key {
        /// The remote; without one, `origin` if there is one, or else
        /// `[sync] key`.
        name: Option<String>,
    },
}

/// Fetch a remote's bookmarks, with their commits and reviews.
///
/// The remote's bookmarks are recorded as `name@remote`. Your own bookmark
/// `name` moves along if it was on the same commit as `name@remote`, and
/// otherwise stays where it is. Working copies never move.
#[derive(clap::Args)]
pub struct FetchArgs {
    /// The remote to fetch from.
    #[arg(default_value = "origin")]
    remote: String,
}

/// Push bookmarks, with their commits, reviews, and redacted timelines,
/// and releases.
#[derive(clap::Args)]
pub struct PushArgs {
    /// A bookmark to push. Pushing a bookmark you deleted deletes it on the
    /// remote.
    #[arg(short, long = "bookmark", required_unless_present = "releases")]
    bookmarks: Vec<String>,

    /// A release to push, after the bookmarks. Its commit must be on the
    /// remote by then. A host never lets a pushed release change.
    #[arg(long = "release")]
    releases: Vec<String>,

    /// Replace the bookmarks on the remote even if that drops commits from
    /// them, including ones you haven't fetched. The host may still refuse.
    #[arg(short, long, requires = "bookmarks")]
    force: bool,

    /// The remote to push to.
    #[arg(long, default_value = "origin")]
    remote: String,
}

pub fn remote(global: &ui::Global, args: RemoteArgs) -> Result<()> {
    match args.command {
        RemoteCommand::Add { name, url } => {
            let repo = ui::open_repo_for_reading(global)?;
            let base = remote::add(&repo, &name, &url)?;
            println!(
                "Added {} at {}",
                ui::printable(&name),
                ui::printable(&base.url)
            );
        }
        RemoteCommand::Key { name } => {
            let repo = ui::open_repo_for_reading(global)?;
            let configured = match name {
                Some(name) => remote::get(&repo, &name)?.key,
                None if remote::list(&repo)?
                    .iter()
                    .any(|(name, _)| name == "origin") =>
                {
                    remote::get(&repo, "origin")?.key
                }
                None => None,
            };
            let signer = crate::ssh::Signer::for_remote(&repo, configured.as_deref())?;
            println!("{}", signer.describe());
        }
        RemoteCommand::List => {
            let repo = ui::open_repo_for_reading(global)?;
            for (name, config) in remote::list(&repo)? {
                println!("{} {}", ui::printable(&name), ui::printable(&config.url));
            }
        }
        RemoteCommand::Clean { name } => {
            let repo = ui::open_repo_to_read(global)?;
            let https = https_for(&repo, &name)?;
            let client = connect(&repo, &name, &https, true)?;
            let left = push::clean_uploads(&repo, &name, &client)?;
            if left == 0 {
                println!("No temporary bookmarks left on {}.", ui::printable(&name));
            } else {
                bail!(
                    "{left} temporary bookmarks on {} couldn't be deleted; try again later",
                    ui::printable(&name)
                );
            }
        }
        RemoteCommand::Remove { name } => {
            let mut repo = ui::open_repo_to_read(global)?;
            let leftover = remote::remove(&mut repo, &name)?;
            println!("Removed {}", ui::printable(&name));
            if !leftover.is_empty() {
                eprintln!(
                    "warning: an interrupted push left {} temporary bookmarks on it, which hold \
                     commits you pushed; delete them on the host, or next time run \
                     `butter remote clean` before removing a remote:",
                    leftover.len()
                );
                for upload in &leftover {
                    eprintln!("  {}", ui::printable(upload));
                }
            }
        }
    }
    Ok(())
}

/// A client for reading from `remote`, signed in if the repository isn't
/// public.
pub(crate) fn connect_for_reading<'a>(
    repo: &Repo,
    remote: &str,
    https: &'a Https,
) -> Result<Client<'a>> {
    if push::hints(repo, remote).signs_in {
        return connect(repo, remote, https, true);
    }
    // Callers don't keep a new challenge, so the kept one isn't spent here.
    let client = connect(repo, remote, https, false)?;
    match client.bookmarks() {
        Err(butter_core::Error::Host { status: 401, .. }) => connect(repo, remote, https, true),
        _ => Ok(client),
    }
}

/// On how many connections a fetch asks at once.
const STRIPES: usize = 8;

/// Fetches from `remote`, signing in only if the host asks: public
/// repositories need no sign-in, and others answer 401.
fn fetch_signing_in(repo: &mut Repo, remote: &str, https: &Https) -> Result<fetch::Fetched> {
    fetch_signing_in_for(repo, remote, https, false)
}

/// As [`fetch_signing_in`], for a clone that will check out the host's
/// default bookmark if `default` is set, which lets it start on the files
/// while the pack arrives.
fn fetch_signing_in_for(
    repo: &mut Repo,
    remote: &str,
    https: &Https,
    default: bool,
) -> Result<fetch::Fetched> {
    let fetch = |repo: &mut Repo, client: &Client| match default {
        true => fetch::fetch_for_clone(repo, remote, client),
        false => fetch::fetch_in_one(repo, remote, client),
    };
    // A host that asked for a sign-in last time is signed in to first,
    // which saves asking without one. If that can't be done, such as with
    // no key at hand, the repository may be public by now.
    let hints = push::hints(repo, remote);
    let mut asked_to_sign_in = hints.signs_in;
    let signed_in = if hints.signs_in {
        connect_with(repo, remote, https, &hints.usable_challenges()).ok()
    } else {
        None
    };
    let mut client = match signed_in {
        Some(client) => client,
        None => connect(repo, remote, https, false)?,
    };
    // On several connections at once, unless the host was found not to
    // answer in stripes: a new connection starts slowly.
    if hints.stripes != Some(false) {
        client.set_stripes(STRIPES);
    }
    // A first fetch from a repository anyone can read, such as a clone,
    // lists the releases while the pack downloads.
    if !hints.signs_in && hints.releases.is_none() {
        list_releases_meanwhile(&client, https);
    }
    let fetched = match fetch(repo, &client) {
        Err(butter_core::Error::Host { status: 401, .. }) => {
            client = connect(repo, remote, https, true)?;
            if hints.stripes != Some(false) {
                client.set_stripes(STRIPES);
            }
            asked_to_sign_in = true;
            fetch(repo, &client)?
        }
        other => other?,
    };
    // The bookmarks are recorded by now, so a problem with releases only
    // costs those. A host that says its releases are as they were when
    // they were last fetched isn't asked for them again.
    // Read again: the fetch keeps what it learned about reviews there.
    let mut hints = push::hints(repo, remote);
    hints.signs_in = asked_to_sign_in;
    hints.note_sign_in(&client);
    let unchanged = fetched.releases_state.is_some() && fetched.releases_state == hints.releases;
    let releases = if unchanged {
        None
    } else {
        let _releases = butter_core::trace::span("fetch: releases");
        match butter_core::sync::releases::fetch(repo, remote, &client) {
            Ok(releases) => {
                hints.releases = fetched.releases_state.clone();
                releases
            }
            Err(err) => {
                eprintln!(
                    "warning: couldn't fetch releases from {}: {err}",
                    ui::printable(remote)
                );
                None
            }
        }
    };
    let _noting = butter_core::trace::span("fetch: note what the host said");
    if let Err(err) = push::remember(repo, remote, &hints) {
        eprintln!(
            "warning: couldn't note what {} said: {err}",
            ui::printable(remote)
        );
    }
    if let Some(releases) = releases {
        for name in &releases.added {
            println!("Release {}: new", ui::printable(name));
        }
        for name in &releases.signed {
            println!("Release {}: now signed", ui::printable(name));
        }
        for differing in &releases.differing {
            let note = match (differing.host_trusted, differing.here_trusted) {
                (true, false) => {
                    "; the host's copy is signed by a trusted reviewer and this one isn't, \
                     so this one may have been replaced"
                }
                _ => "",
            };
            eprintln!(
                "warning: release {} on {} isn't the one here; kept this one{note}",
                ui::printable(&differing.name),
                ui::printable(remote)
            );
        }
        if releases.invalid > 0 {
            eprintln!(
                "warning: {} sent {} release records that aren't valid; ignored them",
                ui::printable(remote),
                releases.invalid
            );
        }
    }
    Ok(fetched)
}

/// Copy a repository from a host into a new directory, and check out its
/// default bookmark.
#[derive(clap::Args)]
pub struct CloneArgs {
    /// The repository's URL, such as https://toasty.sh/essam/project.
    url: String,

    /// The directory to create. Defaults to the last part of the URL.
    dir: Option<std::path::PathBuf>,

    /// The bookmark to check out, instead of the host's default.
    #[arg(short, long)]
    bookmark: Option<String>,
}

pub fn clone(global: &ui::Global, args: CloneArgs) -> Result<()> {
    let base = BaseUrl::parse(&args.url)?;
    let name = match &args.dir {
        Some(dir) => dir.clone(),
        None => {
            let last = base.path.rsplit('/').find(|part| !part.is_empty());
            match last {
                // Not a hidden directory such as `.ssh` from a URL's say.
                Some(last) if !last.starts_with('.') => last.into(),
                _ => bail!("can't tell a directory name from the URL; give one"),
            }
        }
    };
    let dir = global.dir()?.join(name);
    let created = !dir.exists();
    if !created {
        let empty = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .next()
            .is_none();
        if !empty {
            bail!("{} already exists and isn't empty", dir.display());
        }
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dir = dir.canonicalize()?;
    match clone_into(&dir, &base, args.bookmark.as_deref()) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Nothing half-made is left behind. A directory that was there
            // was empty, so it's emptied again.
            if created {
                let _ = std::fs::remove_dir_all(&dir);
            } else if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let _ = match entry.file_type() {
                        Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
                        _ => std::fs::remove_file(&path),
                    };
                }
            }
            Err(err)
        }
    }
}

fn clone_into(dir: &std::path::Path, base: &BaseUrl, bookmark: Option<&str>) -> Result<()> {
    let mut repo = Repo::init(dir, butter_core::config::global_config_path().as_deref())?;
    remote::add(&repo, "origin", &base.url)?;
    let https = https_for(&repo, "origin")?;
    let mut fetched = fetch_signing_in_for(&mut repo, "origin", &https, bookmark.is_none())?;
    let mut get_large = |repo: &Repo, commit: &butter_store::ObjectId| {
        let tree = repo.read_commit(commit)?.tree;
        let missing = butter_core::large::in_tree(repo, &tree, true)?;
        if missing.is_empty() {
            return Ok(());
        }
        let client = connect_for_reading(repo, "origin", &https)
            .map_err(|err| butter_core::Error::Sync(err.to_string()))?;
        butter_core::sync::large::download(repo, &client, &missing)?;
        Ok(())
    };
    let Some(cloned) = butter_core::sync::clone::finish(
        &mut repo,
        "origin",
        bookmark,
        fetched.default_bookmark.as_deref(),
        &mut get_large,
        fetched.checked_out.take(),
    )?
    else {
        println!(
            "Cloned {} into {}; it has no bookmarks yet.",
            ui::printable(&base.url),
            dir.display()
        );
        return Ok(());
    };
    println!(
        "Cloned {} into {}, on {}: {}",
        ui::printable(&base.url),
        dir.display(),
        ui::printable(&cloned.bookmark),
        ui::commit_line(&repo, &cloned.commit)?
    );
    Ok(())
}

pub fn fetch(global: &ui::Global, args: FetchArgs) -> Result<()> {
    let mut repo = ui::open_repo_to_read(global)?;
    let https = https_for(&repo, &args.remote)?;
    let fetched = fetch_signing_in(&mut repo, &args.remote, &https)?;
    let _showing = butter_core::trace::span("fetch: show what moved");
    if fetched.moved.is_empty() {
        println!("Nothing changed on {}.", ui::printable(&args.remote));
    }
    for moved in &fetched.moved {
        let name = format!(
            "{}@{}",
            ui::printable(&moved.name),
            ui::printable(&args.remote)
        );
        match moved.new {
            Some(new) => {
                let line = ui::commit_line(&repo, &new)?;
                if moved.local_followed {
                    println!("{}, {name}: {line}", ui::printable(&moved.name));
                } else {
                    println!("{name}: {line}");
                }
            }
            None => println!("{name}: deleted"),
        }
        if let Some(old) = moved.old.filter(|_| moved.forced) {
            eprintln!(
                "warning: {name} moved to a commit that doesn't descend from where it was, {}",
                ui::short_commit_id(&old)
            );
        }
    }
    if fetched.reviews > 0 {
        println!("Received {} reviews.", fetched.reviews);
    }
    Ok(())
}

pub fn push(global: &ui::Global, args: PushArgs) -> Result<()> {
    let opening = butter_core::trace::span("push: open");
    let mut repo = ui::open_repo_to_read(global)?;
    drop(opening);
    let https = https_for(&repo, &args.remote)?;
    let mut hints = push::hints(&repo, &args.remote);
    let client = connect_with(&repo, &args.remote, &https, &hints.usable_challenges())?;
    // Asked on another thread while this one works out what to send, on a
    // connection the push then uses.
    let asking = {
        let (https, base) = (https.clone(), client.base.clone());
        std::thread::spawn(move || Client::new(&https, base).info().ok())
    };
    client.info_from(Box::new(move || asking.join().ok().flatten()));
    let pushed = if args.bookmarks.is_empty() {
        Ok(())
    } else {
        push_bookmarks(&mut repo, &client, &args)
    };
    // Whether or not the push worked, the kept challenge is spent.
    hints.note_sign_in(&client);
    hints.signs_in = true;
    // A host found not to serve `sync` may have started to.
    if client
        .known_info()
        .is_some_and(|info| info.supports("sync"))
        && hints.sync == Some(false)
    {
        hints.sync = None;
    }
    let _ = push::remember(&repo, &args.remote, &hints);
    pushed?;
    if !args.releases.is_empty() {
        butter_core::sync::releases::push(&repo, &args.remote, &client, &args.releases)?;
        for name in &args.releases {
            println!("Pushed release {}.", ui::printable(name));
        }
    }
    Ok(())
}

fn push_bookmarks(repo: &mut Repo, client: &Client, args: &PushArgs) -> Result<()> {
    // The client signs in again by itself if the session expires.
    let attempt = if args.force {
        push::force_push(repo, &args.remote, client, &args.bookmarks)
    } else {
        push::push(repo, &args.remote, client, &args.bookmarks)
    };
    if attempt.is_err() {
        let left = push::leftover_uploads(repo, &args.remote, &client.base.url).unwrap_or_default();
        if !left.is_empty() {
            eprintln!(
                "warning: {} temporary bookmarks on {} hold commits this push sent; your next \
                 push there resumes from them, or `butter remote clean {}` deletes them",
                left.len(),
                ui::printable(&args.remote),
                ui::printable(&args.remote)
            );
        }
    }
    let pushed = match attempt {
        Err(butter_core::Error::Host { code, .. }) if code == "stale_bookmark" && args.force => {
            bail!(
                "a bookmark on {} moved during this push; push again",
                args.remote
            )
        }
        Err(butter_core::Error::Host { code, .. }) if code == "stale_bookmark" => bail!(
            "a bookmark on {} moved since you last fetched; run `butter fetch {}`, then push again",
            args.remote,
            args.remote
        ),
        other => other?,
    };
    for (name, _, new) in &pushed.updates {
        match new {
            Some(new) => println!("{}: {}", ui::printable(name), ui::commit_line(repo, new)?),
            None => println!("{}: deleted", ui::printable(name)),
        }
    }
    for (name, old) in &pushed.overwritten {
        println!(
            "{}: replaced {} on {}",
            ui::printable(name),
            ui::short_commit_id(old),
            ui::printable(&args.remote)
        );
    }
    println!(
        "Sent {} objects, {} reviews, and {} timeline segments.",
        pushed.objects, pushed.reviews, pushed.segments
    );
    let remote = ui::printable(&args.remote);
    if pushed.deleted_timelines > 0 {
        println!(
            "Deleted {} reviewed timelines from {remote}; they're still here.",
            pushed.deleted_timelines,
        );
    }
    for (change, reason) in &pushed.undeleted_timelines {
        eprintln!(
            "warning: {remote} kept the timeline of reviewed change {}, and the next push asks \
             again: {reason}",
            &change.to_letters()[..8]
        );
    }
    if pushed.kept_timelines > 0 {
        eprintln!(
            "warning: {remote} can't delete timelines, so it keeps {} reviewed ones you pushed",
            pushed.kept_timelines
        );
    }
    for (change, leftover) in &pushed.leftovers {
        let short = &change.to_letters()[..8];
        let path = ui::printable(&String::from_utf8_lossy(&leftover.path));
        eprintln!(
            "warning: event #{} of change {short} left {path}, which wasn't pushed, with what \
             may be a secret ({}); it's still stored here, and a reviewer can remove it with \
             `butter remove-file -r {short} {} {path}`",
            leftover.event,
            leftover.rules.join(", "),
            leftover.event
        );
    }
    for (change, event) in &pushed.redacted_after_upload {
        let short = &change.to_letters()[..8];
        eprintln!(
            "warning: event #{event} of change {short} was redacted here after it was pushed; \
             the host still has it. Remove it there with \
             `butter redact --remote {} -r {short} {event}`",
            args.remote
        );
    }
    Ok(())
}

/// Asks the host about itself and for its releases on another thread, and
/// has `client` wait for those answers when it wants them.
fn list_releases_meanwhile(client: &Client, https: &Https) {
    type Answers = (Option<HostInfo>, Option<Vec<String>>);
    let (https, base) = (https.clone(), client.base.clone());
    let asking = std::thread::spawn(move || -> Answers {
        let client = Client::new(&https, base);
        let Ok(info) = client.info() else {
            return (None, None);
        };
        let releases = if info.supports("releases") {
            client.releases().ok()
        } else {
            None
        };
        (Some(info), releases)
    });
    let asking = std::rc::Rc::new(std::cell::RefCell::new(Some(asking)));
    let answers = std::rc::Rc::new(std::cell::OnceCell::<Answers>::new());
    let wait = move || -> Answers {
        answers
            .get_or_init(|| {
                let asking = asking.borrow_mut().take();
                asking
                    .and_then(|asking| asking.join().ok())
                    .unwrap_or((None, None))
            })
            .clone()
    };
    let wait_for_info = wait.clone();
    client.info_from(Box::new(move || wait_for_info().0));
    client.releases_from(Box::new(move || wait().1));
}

/// The HTTPS client for `remote`'s URL.
pub(crate) fn https_for(repo: &Repo, remote: &str) -> Result<Https> {
    let config = remote::get(repo, remote)?;
    Ok(Https::new(config.url.starts_with("http://")))
}

/// A client for `remote`, signed in if `sign_in` is set.
pub(crate) fn connect<'a>(
    repo: &Repo,
    name: &str,
    https: &'a Https,
    sign_in: bool,
) -> Result<Client<'a>> {
    if sign_in {
        return connect_with(repo, name, https, &[]);
    }
    let config = remote::get(repo, name)?;
    Ok(Client::new(https, BaseUrl::parse(&config.url)?))
}

/// A signed-in client for `remote`. With `kept`, a challenge the host gave
/// an earlier command, it signs in with its first request instead of
/// before it. The caller then keeps what [`push::Hints::note_sign_in`]
/// learns, or the next command finds a spent challenge.
pub(crate) fn connect_with<'a>(
    repo: &Repo,
    name: &str,
    https: &'a Https,
    kept: &[String],
) -> Result<Client<'a>> {
    let config = remote::get(repo, name)?;
    let base = BaseUrl::parse(&config.url)?;
    let mut client = Client::new(https, base);
    let signer = crate::ssh::Signer::for_remote(repo, config.key.as_deref())?;
    let public = signer.public_key();
    let origin = client.base.origin.clone();
    // A kept challenge the host refuses is followed by the usual sign-in,
    // so two signatures can start a command.
    let starting = std::cell::Cell::new(kept.len() as u8 + 1);
    let sign: butter_core::sync::client::SignIn = Box::new(move |statement| {
        // Later calls sign in again mid-command, which may ask for a touch
        // or a passphrase; say why.
        if starting.get() == 0 {
            eprintln!(
                "Your session with {} expired; signing in again.",
                ui::printable(&origin)
            );
        }
        starting.set(starting.get().saturating_sub(1));
        signer
            .sign(NAMESPACE, statement)
            .map_err(|err| butter_core::Error::Sync(format!("{err:#}")))
    });
    client.sign_in_with_kept(&public, sign, kept)?;
    Ok(client)
}
