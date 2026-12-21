use std::io::{IsTerminal, Write};

use anyhow::Result;
use butter_core::revision::resolve;
use butter_core::{redaction, removal};

use crate::commands::review::Signer;
use crate::ui;

/// Remove an event's text from a change's timeline, as a reviewer.
///
/// The text is deleted from the local timeline, and a signed note of who
/// removed it takes its place. Event numbers are shown by `butter timeline`.
#[derive(clap::Args)]
pub struct RedactArgs {
    /// The commit whose change's timeline to change.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// The event's number.
    event: u64,

    /// Remove it from this remote's copy instead, for an event already
    /// pushed. Redact it here too, separately.
    #[arg(long)]
    remote: Option<String>,

    /// With --remote, name the event by the host's segment, with EVENT as
    /// its position there, as `butter timeline` can't show it once the
    /// local timeline is gone.
    #[arg(long, requires = "remote")]
    segment: Option<String>,
}

/// Show a finding butter redacted, because it isn't a secret.
///
/// Needs a reviewer's signature, so an agent can't use it to reveal a real
/// secret.
#[derive(clap::Args)]
pub struct UnredactArgs {
    /// The commit whose change's timeline to change.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// The event's number.
    event: u64,

    /// The rule named in `[auto-redacted: <rule>]`.
    rule: String,

    /// Which of the rule's findings in the event, counting from 1, when it
    /// found more than one. From a terminal, butter asks.
    #[arg(long)]
    which: Option<usize>,
}

pub fn redact(global: &ui::Global, args: RedactArgs) -> Result<()> {
    let repo = ui::open_repo_for_reading(global)?;
    let change = repo
        .read_commit(&resolve(&repo, &args.revision)?)?
        .change_id;
    let signer = Signer::check(&repo)?;
    if let Some(remote) = &args.remote {
        return redact_on_host(
            &repo,
            &signer,
            remote,
            &change,
            args.event,
            args.segment.as_deref(),
        );
    }
    let statement = redaction::redaction(&repo, &change, args.event)?;
    eprintln!("{} the removal of event #{}.", signer.prompt(), args.event);
    let signature = signer.sign(
        redaction::REDACT_NAMESPACE,
        &[&change.to_letters(), &args.event.to_string()],
        statement.encode().as_bytes(),
    )?;
    let redacted = redaction::redact(&repo, &statement, &signature)?;
    println!(
        "Removed event #{} as {}",
        args.event,
        ui::printable(&redacted.reviewer.name)
    );
    if redacted.copies > 0 {
        println!(
            "Also deleted {} old copies of the timeline that still held it.",
            redacted.copies
        );
    }
    Ok(())
}

/// Removes an event's text from a remote's copy of the timeline.
fn redact_on_host(
    repo: &butter_core::Repo,
    signer: &Signer,
    remote: &str,
    change: &butter_store::ChangeId,
    event: u64,
    segment: Option<&str>,
) -> Result<()> {
    use butter_core::sync::redact;

    let https = crate::commands::sync::https_for(repo, remote)?;
    let client = crate::commands::sync::connect(repo, remote, &https, true)?;
    let statements = match segment {
        Some(segment) => vec![redact::plan_at(repo, &client, change, segment, event)?],
        None => redact::plan(repo, &client, change, usize::try_from(event)?)?,
    };
    // The host can hold an event more than once, such as after a retried
    // push; each copy needs its own signed statement.
    for statement in &statements {
        eprintln!(
            "{} the removal of an event from {} (segment {}, position {}).",
            signer.prompt(),
            ui::printable(&client.base.url),
            statement.segment,
            statement.event
        );
        let signature = signer.sign(
            redact::NAMESPACE,
            &[
                &statement.origin,
                &statement.repository,
                &change.to_letters(),
                &statement.segment,
                &statement.event.to_string(),
            ],
            statement.encode().as_bytes(),
        )?;
        redact::send(&client, statement, &signature)?;
    }
    if segment.is_none() {
        butter_core::sync::push::record_host_redaction(
            repo,
            remote,
            &client.base.url,
            change,
            event,
        )?;
    }
    println!(
        "Removed {} on {}",
        if statements.len() == 1 {
            "the event".to_owned()
        } else {
            format!("{} copies of the event", statements.len())
        },
        ui::printable(remote)
    );
    Ok(())
}

/// Asks which of `count` findings to show, until the answer is one of them.
fn ask_which(count: usize) -> Result<usize> {
    loop {
        eprint!("Which one isn't a secret (1-{count})? ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer)? == 0 {
            anyhow::bail!("no finding chosen");
        }
        if let Ok(which) = answer.trim().parse::<usize>()
            && (1..=count).contains(&which)
        {
            return Ok(which);
        }
    }
}

pub fn unredact(global: &ui::Global, args: UnredactArgs) -> Result<()> {
    let repo = ui::open_repo_for_reading(global)?;
    let change = repo
        .read_commit(&resolve(&repo, &args.revision)?)?
        .change_id;
    let signer = Signer::check(&repo)?;
    let found = redaction::matches(&repo, &change, args.event, &args.rule)?;
    let matched = match (found.as_slice(), args.which) {
        ([], _) => anyhow::bail!(
            "rule {} found nothing in event #{}",
            ui::printable(&args.rule),
            args.event
        ),
        ([only], None) => only.clone(),
        (_, Some(which)) if (1..=found.len()).contains(&which) => found[which - 1].clone(),
        (_, None) if std::io::stdin().is_terminal() => {
            eprintln!(
                "rule {} found {} things in event #{}:",
                ui::printable(&args.rule),
                found.len(),
                args.event
            );
            for (index, text) in found.iter().enumerate() {
                eprintln!("  {}: {}", index + 1, ui::printable(text));
            }
            found[ask_which(found.len())? - 1].clone()
        }
        _ => {
            let mut message = format!(
                "rule {} found {} things in event #{}; choose one with --which:",
                ui::printable(&args.rule),
                found.len(),
                args.event
            );
            for (index, text) in found.iter().enumerate() {
                message.push_str(&format!("\n  {}: {}", index + 1, ui::printable(text)));
            }
            anyhow::bail!(message)
        }
    };
    let statement = redaction::unredaction(&repo, &change, args.event, &args.rule, &matched)?;
    eprintln!(
        "{} that this {} finding in event #{} isn't a secret:\n  {}",
        signer.prompt(),
        ui::printable(&args.rule),
        args.event,
        ui::printable(&matched)
    );
    let signature = signer.sign(
        redaction::UNREDACT_NAMESPACE,
        &[&change.to_letters(), &args.event.to_string(), &args.rule],
        statement.encode().as_bytes(),
    )?;
    let reviewer = redaction::unredact(&repo, &statement, &signature)?;
    println!(
        "Showing the {} finding in event #{}, as {}",
        ui::printable(&args.rule),
        args.event,
        ui::printable(&reviewer.name)
    );
    Ok(())
}

/// Remove a file's contents that only a timeline refers to, as a reviewer.
///
/// For a file an agent made and deleted, or changed again, before anything
/// was committed, such as one holding a secret `butter timeline` warned
/// about. The contents are deleted from the store, and a signed record of
/// who removed them is kept; the timeline still shows the file's name.
/// Contents a visible commit holds can't be removed.
#[derive(clap::Args)]
pub struct RemoveFileArgs {
    /// The commit whose change's timeline has the edit.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// The edit event's number, as `butter timeline` shows it.
    event: u64,

    /// The file's path in the repository.
    path: String,
}

pub fn remove_file(global: &ui::Global, args: RemoveFileArgs) -> Result<()> {
    let mut repo = ui::open_repo_for_reading(global)?;
    let change = repo
        .read_commit(&resolve(&repo, &args.revision)?)?
        .change_id;
    let signer = Signer::check(&repo)?;
    let plan = removal::plan(&repo, &change, args.event, args.path.as_bytes())?;
    let path = ui::printable(&args.path);
    let events: Vec<String> = plan
        .events
        .iter()
        .map(|event| format!("#{event}"))
        .collect();
    let size = match plan.size {
        Some(size) => format!("{size} bytes"),
        None => format!("over {} bytes, not scanned", removal::MAX_SCANNED_LEN),
    };
    let found = match plan.rules.as_slice() {
        [] => "the scanner found no secret in them".to_owned(),
        rules => format!("the scanner found {}", rules.join(", ")),
    };
    eprintln!(
        "This removes {path} as edit events {} have it: contents {} ({size}); {found}.",
        events.join(", "),
        ui::short_commit_id(&plan.removal().object)
    );
    if !plan.tool_calls.is_empty() {
        let calls: Vec<String> = plan
            .tool_calls
            .iter()
            .map(|event| format!("#{event}"))
            .collect();
        eprintln!(
            "Tool calls {} may hold the same text; check them, and remove it with \
             `butter redact`.",
            calls.join(", ")
        );
    }
    if !plan.other_changes.is_empty() {
        let changes: Vec<String> = plan.other_changes.iter().map(ui::short_change).collect();
        eprintln!(
            "The timelines of changes {} hold the same contents, and lose them too.",
            changes.join(", ")
        );
    }
    let object = plan.removal().object.to_hex();
    eprintln!("{} the removal of {path}.", signer.prompt());
    let signature = signer.sign(
        removal::NAMESPACE,
        &[&object],
        plan.removal().encode().as_bytes(),
    )?;
    let reviewer = removal::remove(&mut repo, &plan, &signature)?;
    println!(
        "Removed {path} from the store as {}",
        ui::printable(&reviewer)
    );
    Ok(())
}
