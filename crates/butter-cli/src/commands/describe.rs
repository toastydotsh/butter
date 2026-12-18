use std::io::{IsTerminal, Read};
use std::process::Command;

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::revision::resolve;
use butter_core::rewrite::describe;
use butter_store::{ChangeId, ObjectId};

use crate::ui;

/// Set a commit's description. Without `-m` or `--stdin`, opens an editor:
/// `$BUTTER_EDITOR`, or, from a terminal, `$VISUAL` or `$EDITOR`.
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

    /// Describe the commit even if a remote's bookmark is on it.
    #[arg(long)]
    ignore_immutable: bool,
}

/// What lines a description editor shows that aren't part of it start
/// with.
const COMMENT: &str = "BUTTER:";

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let mut id = resolve(&repo, &args.revision)?;
    let description = match (args.message, args.stdin) {
        (Some(message), _) => message,
        (None, true) => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("reading the description from standard input")?;
            text.trim_end().to_owned()
        }
        (None, false) => {
            let change = repo.read_commit(&id)?.change_id;
            let text = template(&repo, &id)?;
            // Let go of the workspace while the editor is open, so the
            // watcher, hooks, and other commands carry on; then look the
            // commit up again by its change, which may have moved.
            drop(repo);
            let description = edit_description(&change, text)?;
            repo = ui::open_repo(global)?;
            id = match resolve(&repo, &change.to_letters()) {
                Ok(id) => id,
                Err(err) => {
                    // What was typed isn't lost.
                    eprintln!("The description you wrote:\n{description}");
                    return Err(err.into());
                }
            };
            description
        }
    };
    let new_id = describe(&mut repo, id, description, args.ignore_immutable)?;
    if new_id == id {
        println!("Nothing changed.");
    } else {
        println!("Described {}", ui::commit_line(&repo, &new_id)?);
    }
    Ok(())
}

/// The editor command to run: `$BUTTER_EDITOR`, or, with a terminal to
/// show it in, `$VISUAL`, `$EDITOR`, or `vi`. Without a terminal, as when an
/// agent runs butter, an editor would wait on nothing.
fn editor() -> Result<String> {
    let set = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    if let Some(editor) = set("BUTTER_EDITOR") {
        return Ok(editor);
    }
    if std::io::stdin().is_terminal() {
        return Ok(set("VISUAL")
            .or_else(|| set("EDITOR"))
            .unwrap_or_else(|| "vi".to_owned()));
    }
    bail!(
        "no terminal to edit the description in; pass `-m` or `--stdin`, or set \
         $BUTTER_EDITOR to a program that edits the file it's given"
    )
}

/// The text an editor starts with: the description, and a comment line.
fn template(repo: &Repo, id: &ObjectId) -> Result<String> {
    let mut text = repo.read_commit(id)?.description;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "\n{COMMENT} Describe commit {}. Lines starting with \"{COMMENT}\" are left out.\n",
        ui::commit_line(repo, id)?
    ));
    Ok(text)
}

/// Opens `text` in an editor, and returns what it's left as, without the
/// comment lines. The file is in the system's temporary directory, named
/// for the change.
fn edit_description(change: &ChangeId, text: String) -> Result<String> {
    let editor = editor()?;
    let path = std::env::temp_dir().join(format!(
        "butter-{}-{}.txt",
        &change.to_letters()[..8],
        std::process::id()
    ));
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("making {}", path.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    let edited = run_editor(&editor, &path);
    let _ = std::fs::remove_file(&path);
    Ok(strip_comments(&edited?))
}

/// Runs `editor` on `path` and returns what it left there.
fn run_editor(editor: &str, path: &std::path::Path) -> Result<String> {
    // The editor may be a command with arguments, such as `code --wait`.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg("butter-editor")
        .arg(path)
        .status()
        .with_context(|| format!("running the editor {editor:?}"))?;
    if !status.success() {
        bail!("the editor {editor:?} failed ({status}); the description is unchanged");
    }
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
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
