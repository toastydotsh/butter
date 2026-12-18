//! `butter remote`, `butter fetch`, and `butter push`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::sync::auth::NAMESPACE;
use butter_core::sync::client::Client;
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
}

/// Fetch a remote's bookmarks, with their commits and reviews.
///
/// The remote's bookmarks are recorded as `name@remote`. Your own
/// bookmarks and working copies never move.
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
    let client = connect(repo, remote, https, false)?;
    match client.bookmarks() {
        Err(butter_core::Error::Host { status: 401, .. }) => connect(repo, remote, https, true),
        _ => Ok(client),
    }
}

/// Fetches from `remote`, signing in only if the host asks: public
/// repositories need no sign-in, and others answer 401.
fn fetch_signing_in(repo: &mut Repo, remote: &str, https: &Https) -> Result<fetch::Fetched> {
    let mut client = connect(repo, remote, https, false)?;
    let fetched = match fetch::fetch(repo, remote, &client) {
        Err(butter_core::Error::Host { status: 401, .. }) => {
            client = connect(repo, remote, https, true)?;
            fetch::fetch(repo, remote, &client)?
        }
        other => other?,
    };
    // The bookmarks are recorded by now, so a problem with releases only
    // costs those.
    let releases = match butter_core::sync::releases::fetch(repo, remote, &client) {
        Ok(releases) => releases,
        Err(err) => {
            eprintln!(
                "warning: couldn't fetch releases from {}: {err}",
                ui::printable(remote)
            );
            None
        }
    };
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
    let fetched = fetch_signing_in(&mut repo, "origin", &https)?;
    let mut get_large = |repo: &Repo, commit: &butter_store::ObjectId| {
        let tree = repo.read_commit(commit)?.tree;
        let missing: Vec<_> = butter_core::large::in_tree(repo, &tree, true)?
            .into_iter()
            .map(|file| file.id)
            .collect();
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
            Some(new) => println!("{name}: {}", ui::commit_line(&repo, &new)?),
            None => println!("{name}: deleted"),
        }
        if moved.forced {
            eprintln!("warning: {name} moved to a commit that doesn't descend from where it was");
        }
    }
    if fetched.reviews > 0 {
        println!("Received {} reviews.", fetched.reviews);
    }
    Ok(())
}

pub fn push(global: &ui::Global, args: PushArgs) -> Result<()> {
    let mut repo = ui::open_repo_to_read(global)?;
    let https = https_for(&repo, &args.remote)?;
    let client = connect(&repo, &args.remote, &https, true)?;
    if !args.bookmarks.is_empty() {
        push_bookmarks(&mut repo, &client, &args)?;
    }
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
    let attempt = push::push(repo, &args.remote, client, &args.bookmarks);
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
    println!(
        "Sent {} objects, {} reviews, and {} timeline segments.",
        pushed.objects, pushed.reviews, pushed.segments
    );
    if pushed.dropped_timelines > 0 {
        println!(
            "Dropped {} reviewed timelines here; {} keeps them.",
            pushed.dropped_timelines,
            ui::printable(&args.remote)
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
    let config = remote::get(repo, name)?;
    let base = BaseUrl::parse(&config.url)?;
    let mut client = Client::new(https, base);
    if sign_in {
        let key = key_file(repo, config.key.as_deref())?;
        let public = std::fs::read_to_string(public_key_path(&key))
            .with_context(|| format!("reading your SSH key {}", public_key_path(&key).display()))?;
        let origin = client.base.origin.clone();
        let first = std::cell::Cell::new(true);
        client.keep_signed_in(
            &public,
            Box::new(move |statement| {
                // Later calls sign in again mid-command, which may ask for
                // a touch or a passphrase; say why.
                if !first.replace(false) {
                    eprintln!(
                        "Your session with {} expired; signing in again.",
                        ui::printable(&origin)
                    );
                }
                sign(&key, statement).map_err(|err| butter_core::Error::Sync(err.to_string()))
            }),
        )?;
    }
    Ok(client)
}

/// The SSH key to sign in with: the remote's, the config's, or
/// `~/.ssh/id_ed25519.pub`.
fn key_file(repo: &Repo, remote_key: Option<&Path>) -> Result<PathBuf> {
    let configured = remote_key.or(repo.config().sync.key.as_deref());
    let home = std::env::home_dir().context("can't find your home directory")?;
    let path = match configured {
        Some(path) => match path.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => path.to_owned(),
        },
        None => home.join(".ssh/id_ed25519.pub"),
    };
    Ok(path)
}

fn public_key_path(key: &Path) -> PathBuf {
    if key.extension().is_some_and(|ext| ext == "pub") {
        key.to_owned()
    } else {
        let mut public = key.as_os_str().to_owned();
        public.push(".pub");
        PathBuf::from(public)
    }
}

/// Signs a sign-in statement with `ssh-keygen -Y sign`. A public key file
/// is signed with through ssh-agent.
fn sign(key: &Path, statement: &str) -> Result<String> {
    let mut command = Command::new("ssh-keygen");
    command
        .args(["-q", "-Y", "sign", "-n", NAMESPACE, "-f"])
        .arg(key);
    if key.extension().is_some_and(|ext| ext == "pub") {
        command.arg("-U");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("running ssh-keygen; is OpenSSH installed?")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(statement.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("ssh-keygen couldn't sign in with {}", key.display());
    }
    String::from_utf8(output.stdout).context("ssh-keygen's signature isn't text")
}
