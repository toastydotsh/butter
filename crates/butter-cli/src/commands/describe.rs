use std::io::{IsTerminal, Read};
use std::process::Command;

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::revision::resolve;
use butter_core::rewrite::describe;
use butter_store::ObjectId;

use crate::ui;

/// Set a commit's description. Without `-m` or `--stdin`, opens an editor:
/// `$BUTTER_EDITOR`, `$VISUAL`, or `$EDITOR`, in that order.
#[derive(clap::Args)]
pub struct Args {
    /// The commit to describe.
    #[arg(default_value = "@")]
    revision: String,

    /// The new description.
    #[arg(short, long, conflicts_with = "stdin")]
    message: Option<String>,

    /// Read the new description from standard input.
    #[arg(long)]
    stdin: bool,
}

/// What lines a description editor shows that aren't part of it start
/// with.
const COMMENT: &str = "BUTTER:";

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    let description = match (args.message, args.stdin) {
        (Some(message), _) => message,
        (None, true) => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading the description from standard input")?;
            text.trim_end().to_owned()
        }
        (None, false) => edit_description(&repo, &id)?,
    };
    let new_id = describe(&mut repo, id, description)?;
    if new_id == id {
        println!("Nothing changed.");
    } else {
        println!("Described {}", ui::commit_line(&repo, &new_id)?);
    }
    Ok(())
}

/// The editor command to run, from the environment.
fn editor() -> Option<String> {
    ["BUTTER_EDITOR", "VISUAL", "EDITOR"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())
}

/// Opens the commit's description in an editor, and returns what it's
/// left as, without the comment lines.
fn edit_description(repo: &Repo, id: &ObjectId) -> Result<String> {
    let editor = match editor() {
        Some(editor) => editor,
        // Without a terminal, `vi` would wait on nothing, as when an agent
        // runs this.
        None if std::io::stdin().is_terminal() => "vi".to_owned(),
        None => bail!(
            "no editor to describe the commit with; pass `-m`, `--stdin`, or set \
             $BUTTER_EDITOR or $EDITOR"
        ),
    };
    let commit = repo.read_commit(id)?;
    let mut text = commit.description.clone();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "\n{COMMENT} Describe commit {}. Lines starting with \"{COMMENT}\" are left out.\n",
        ui::commit_line(repo, id)?
    ));
    let path = repo
        .workspace_dir()
        .join(format!("description-{}.txt", ui::short_change_id(&commit)));
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    // The editor may be a command with arguments, such as `code --wait`.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg("butter-editor")
        .arg(&path)
        .status()
        .with_context(|| format!("running the editor {editor:?}"));
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let status = status?;
    if !status.success() {
        bail!("the editor {editor:?} failed ({status}); the description is unchanged");
    }
    let edited = edited.with_context(|| format!("reading {}", path.display()))?;
    Ok(strip_comments(&edited))
}

/// A description as an editor left it, without comment lines or trailing
/// blank space.
fn strip_comments(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with(COMMENT))
        .collect();
    kept.join("\n").trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_lines_and_trailing_space_are_left_out() {
        let text = "Fix the parser\n\nBUTTER: Describe commit.\nIt was wrong.\n\n\n";
        assert_eq!(strip_comments(text), "Fix the parser\n\nIt was wrong.");
        assert_eq!(strip_comments("BUTTER: only this\n"), "");
    }
}
