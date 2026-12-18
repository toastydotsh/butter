use anyhow::Result;
use clap::{Subcommand, ValueEnum};

/// Set up butter in your shell.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print shell code that lets `butter w cd NAME` change directory, and
    /// completes butter's commands, for `butter` and `btr`.
    ///
    /// For bash or zsh, add `eval "$(butter shell init zsh)"` to your shell's
    /// config. For fish, add `butter shell init fish | source`. For nushell,
    /// save the output to a file in nushell's `autoload` directory. `butter
    /// setup` can do this for you.
    Init { shell: Shell },
    /// Print only the completions for a shell, for packaging them.
    Completions {
        shell: Shell,
        /// Only the completions for this name, `butter` or `btr`, as a file
        /// of their own, such as zsh's `_butter`.
        #[arg(long, value_parser = ["butter", "btr"])]
        name: Option<String>,
    },
    /// Print completions for the last of `words`, a command line after
    /// `butter`, one per line, with a tab before its description.
    #[command(hide = true)]
    Complete {
        #[arg(last = true)]
        words: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

impl Shell {
    fn named(name: &str) -> Option<Shell> {
        Shell::from_str(name, true).ok()
    }
}

/// What `butter shell init` prints for `shell`, by name: the wrapper that
/// lets `w cd` change directory, and completions.
pub(crate) fn integration(shell: &str) -> String {
    let shell = Shell::named(shell).expect("a shell butter supports");
    let wrapper = match shell {
        Shell::Bash | Shell::Zsh => include_str!("shell/posix.sh"),
        Shell::Fish => include_str!("shell/butter.fish"),
        Shell::Nu => include_str!("shell/butter.nu"),
    };
    format!("{wrapper}\n{}", completions(shell))
}

/// The completions clap makes for `name` in `shell`.
fn generate(shell: clap_complete::Shell, name: &str) -> String {
    let mut out = Vec::new();
    clap_complete::generate(shell, &mut crate::command(), name, &mut out);
    String::from_utf8(out).expect("completions are text")
}

/// The completions for `name` alone in `shell`, none for nushell, whose
/// wrapper has its own completer.
fn completions_for(shell: Shell, name: &str) -> String {
    match shell {
        Shell::Bash => generate(clap_complete::Shell::Bash, name),
        Shell::Zsh => generate(clap_complete::Shell::Zsh, name),
        Shell::Fish => generate(clap_complete::Shell::Fish, name),
        Shell::Nu => String::new(),
    }
}

/// Completions for `butter` and `btr` in `shell`: `butter`'s, registered
/// for `btr` too, since it's the same command.
fn completions(shell: Shell) -> String {
    match shell {
        // Only a bash with programmable completion has `complete`.
        Shell::Bash => {
            let generated = generate(clap_complete::Shell::Bash, "butter");
            let both = generated.replace(" -o default butter\n", " -o default butter btr\n");
            assert_ne!(both, generated, "bash completions register butter");
            format!("if type complete >/dev/null 2>&1; then\n{both}fi\n")
        }
        // `compdef` is there only once completion is set up, with
        // `compinit`; without it, there's nothing to register with.
        Shell::Zsh => {
            let butter = generate(clap_complete::Shell::Zsh, "butter")
                .replace("compdef _butter butter", "compdef _butter butter btr");
            format!("if (( $+functions[compdef] )); then\n{butter}\nfi\n")
        }
        // `btr` wraps `butter`, so it completes the same.
        Shell::Fish => generate(clap_complete::Shell::Fish, "butter"),
        // The wrapper names its own completer, which asks butter.
        Shell::Nu => String::new(),
    }
}

pub fn run(args: Args) -> Result<()> {
    let text = match args.command {
        Command::Init { shell } => {
            let name = shell.to_possible_value().expect("shells have names");
            integration(name.get_name())
        }
        Command::Completions { shell, name } => match name {
            Some(name) => completions_for(shell, &name),
            None => completions(shell),
        },
        Command::Complete { words } => complete(&crate::command(), &words)
            .into_iter()
            .map(|(value, description)| {
                if description.is_empty() {
                    format!("{value}\n")
                } else {
                    format!("{value}\t{description}\n")
                }
            })
            .collect(),
    };
    // Piped into `head`, or a completer that stops reading, is fine.
    match std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes()) {
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}

/// Candidates for the last of `words`, a command line after the program's
/// name: subcommands, flags, or a value an argument takes.
fn complete(command: &clap::Command, words: &[String]) -> Vec<(String, String)> {
    let (partial, before) = match words.split_last() {
        Some((last, before)) => (last.as_str(), before),
        None => ("", &[][..]),
    };
    let mut command = command;
    let mut positional = 0;
    // The flag whose value comes next, if one does.
    let mut value_for: Option<&clap::Arg> = None;
    let mut only_positionals = false;
    for word in before {
        if value_for.take().is_some() {
            continue;
        }
        if word == "--" {
            only_positionals = true;
            continue;
        }
        if word.starts_with('-') && !only_positionals {
            // A flag that takes a value, without `=`, takes the next word.
            value_for = find_flag(command, word)
                .filter(|arg| !word.contains('=') && arg.get_action().takes_values());
            continue;
        }
        let sub = (!only_positionals)
            .then(|| {
                command.get_subcommands().find(|sub| {
                    sub.get_name() == word || sub.get_all_aliases().any(|alias| alias == word)
                })
            })
            .flatten();
        match sub {
            Some(sub) => {
                command = sub;
                positional = 0;
            }
            None => positional += 1,
        }
    }
    let about = |text: Option<&clap::builder::StyledStr>| {
        text.map(|text| {
            text.to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .unwrap_or_default()
    };
    let values = |arg: &clap::Arg| -> Vec<(String, String)> {
        arg.get_possible_values()
            .into_iter()
            .filter(|value| !value.is_hide_set())
            .map(|value| (value.get_name().to_owned(), about(value.get_help())))
            .collect()
    };
    let mut found = Vec::new();
    if let Some(arg) = value_for {
        // The flag's value: its choices, if it has any.
        found = values(arg);
    } else if partial.starts_with('-') && !only_positionals {
        for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
            if let Some(long) = arg.get_long() {
                found.push((format!("--{long}"), about(arg.get_help())));
            }
            if let Some(short) = arg.get_short() {
                found.push((format!("-{short}"), about(arg.get_help())));
            }
        }
        found.push(("--help".to_owned(), "Print help".to_owned()));
    } else {
        if !only_positionals {
            for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
                found.push((sub.get_name().to_owned(), about(sub.get_about())));
                for alias in sub.get_visible_aliases() {
                    found.push((alias.to_owned(), about(sub.get_about())));
                }
            }
        }
        // The values the next positional argument can take.
        if let Some(arg) = command
            .get_positionals()
            .filter(|arg| only_positionals || !arg.is_last_set())
            .nth(positional)
        {
            found.extend(values(arg));
        }
    }
    found.retain(|(value, _)| value.starts_with(partial));
    found
}

fn find_flag<'a>(command: &'a clap::Command, word: &str) -> Option<&'a clap::Arg> {
    let name = word.split('=').next().unwrap_or(word);
    command.get_arguments().find(|arg| {
        name.strip_prefix("--")
            .is_some_and(|long| arg.get_long() == Some(long))
            || name
                .strip_prefix('-')
                .and_then(|short| short.chars().next())
                .is_some_and(|short| arg.get_short() == Some(short) && name.len() == 2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(words: &[&str]) -> Vec<String> {
        let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        complete(&crate::command(), &words)
            .into_iter()
            .map(|(value, _)| value)
            .collect()
    }

    #[test]
    fn completes_subcommands_flags_and_values() {
        let top = values(&[""]);
        assert!(top.contains(&"status".to_owned()), "{top:?}");
        assert!(top.contains(&"w".to_owned()), "{top:?}");
        assert!(!top.contains(&"complete".to_owned()));
        assert_eq!(values(&["sta"]), ["status"]);
        // Through an alias.
        assert!(values(&["w", ""]).contains(&"cd".to_owned()));
        // Flags, skipping a flag's value.
        assert!(values(&["describe", "--m"]).contains(&"--message".to_owned()));
        assert!(values(&["push", "--remote", "origin", "--b"]).contains(&"--bookmark".to_owned()));
        assert!(values(&["push", "--remote", ""]).is_empty());
        // A positional argument's possible values.
        assert_eq!(values(&["hook", "setup", "co"]), ["codex"]);
        assert!(values(&["shell", "init", ""]).contains(&"nu".to_owned()));
        // A flag's possible values, and short flags.
        assert!(values(&["setup", "--harness", ""]).contains(&"claude-code".to_owned()));
        assert!(values(&["describe", "-"]).contains(&"-m".to_owned()));
        // After `--`, words aren't flags or commands.
        assert!(values(&["--", "sta"]).is_empty());
    }

    #[test]
    fn every_shell_gets_the_wrapper_and_completions() {
        let bash = integration("bash");
        assert!(bash.contains("btr() {"), "the wrapper");
        assert!(bash.contains("complete -F _butter"), "butter's completions");
        assert!(
            bash.contains("-o default butter btr\n"),
            "btr's completions"
        );
        assert!(bash.contains("if type complete"), "{bash}");
        assert!(integration("zsh").contains("compdef _butter butter btr"));
        assert!(integration("fish").contains("complete -c butter"));
        assert!(integration("nu").contains("nu-complete butter"));
    }
}
