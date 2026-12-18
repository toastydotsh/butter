use anyhow::Result;
use butter_core::release::{self, Recorded, Signature};
use butter_core::revision::resolve;
use clap::Subcommand;

use crate::commands::review::Signer;
use crate::ui;

/// Name commits as releases, which never move, like Git's annotated tags.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make a release of a commit.
    Create {
        /// The release's name, such as v1.0.
        name: String,
        /// The commit to release.
        #[arg(short, long, default_value = "@-")]
        revision: String,
        /// What's in it.
        #[arg(short, long)]
        message: String,
        /// Sign it as a reviewer, with your security key or password.
        #[arg(long)]
        sign: bool,
    },
    /// List releases.
    List,
    /// Show a release, and who signed it.
    Show { name: String },
    /// Delete a release here. A host that has it keeps it.
    Delete { name: String },
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    match args.command {
        Command::Create {
            name,
            revision,
            message,
            sign,
        } => {
            let repo = ui::open_repo_to_read(global)?;
            let commit = resolve(&repo, &revision)?;
            let statement = release::statement(&repo, &name, commit, &message)?;
            let signature = if sign {
                let signer = Signer::check(&repo)?;
                eprintln!("{} the release {}.", signer.prompt(), ui::printable(&name));
                Some(signer.sign(
                    release::NAMESPACE,
                    &[&name, &commit.to_hex()],
                    statement.encode().as_bytes(),
                )?)
            } else {
                None
            };
            let recorded = release::create(&repo, &statement, signature.as_deref())?;
            println!("{}", line(&repo, &recorded)?);
        }
        Command::List => {
            let repo = ui::open_repo_to_read(global)?;
            for recorded in release::list(&repo)? {
                println!("{}", line(&repo, &recorded)?);
            }
        }
        Command::Show { name } => {
            let repo = ui::open_repo_to_read(global)?;
            let Some(recorded) = release::get(&repo, &name)? else {
                anyhow::bail!("there's no release named {:?}", name);
            };
            let release = &recorded.release;
            println!("{}", line(&repo, &recorded)?);
            println!(
                "Made by {} <{}> on {}",
                ui::printable(&release.author),
                ui::printable(&release.email),
                ui::format_time(&butter_store::Timestamp {
                    millis: release.time,
                    tz_offset_minutes: 0,
                })
            );
            println!();
            for message_line in release.message.lines() {
                println!("    {}", ui::printable(message_line));
            }
        }
        Command::Delete { name } => {
            let repo = ui::open_repo_to_read(global)?;
            release::delete(&repo, &name)?;
            println!("Deleted release {} here.", ui::printable(&name));
        }
    }
    Ok(())
}

/// A release's name, commit, and who signed it.
fn line(repo: &butter_core::Repo, recorded: &Recorded) -> Result<String> {
    let signed = match &recorded.signature {
        Signature::SignedBy(name) => format!("signed by {}", ui::printable(name)),
        Signature::Unsigned => "unsigned".to_owned(),
        Signature::Untrusted => "signature doesn't check out".to_owned(),
    };
    let commit = match repo.read_commit(&recorded.release.commit) {
        Ok(_) => ui::commit_line(repo, &recorded.release.commit)?,
        Err(_) => format!(
            "{} (missing)",
            ui::short_commit_id(&recorded.release.commit)
        ),
    };
    Ok(format!(
        "{}  {commit}  ({signed})",
        ui::printable(&recorded.release.name)
    ))
}
