//! What `butter setup` changes on this machine: butter's own config, agent
//! harnesses' hooks and plugins, and the shell's startup file. Each change
//! is made only if it isn't there already, and a file that had other
//! contents is backed up first.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::json::Json;
use crate::commands::hook::Harness;

/// Where things are on this machine. Tests point it at a directory of
/// their own.
#[derive(Debug, Clone)]
pub struct Env {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, or `~/.config`.
    pub config_home: PathBuf,
    /// butter's global config file.
    pub butter_config: PathBuf,
    /// `$CLAUDE_CONFIG_DIR`, or `~/.claude`.
    pub claude_dir: PathBuf,
    /// `$CODEX_HOME`, or `~/.codex`.
    pub codex_dir: PathBuf,
    /// `$ZDOTDIR`, or the home directory.
    pub zsh_dir: PathBuf,
    /// The directories in `$PATH`, for finding harnesses' programs.
    pub path: Vec<PathBuf>,
}

impl Env {
    pub fn from_system() -> Result<Env> {
        let home = std::env::home_dir().context("can't find your home directory")?;
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let config_home = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let butter_config = butter_core::config::global_config_path()
            .unwrap_or_else(|| config_home.join("butter/butter.toml"));
        Ok(Env {
            claude_dir: var("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex_dir: var("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            zsh_dir: var("ZDOTDIR").unwrap_or_else(|| home.clone()),
            path: std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
            home,
            config_home,
            butter_config,
        })
    }

    /// The file a harness's hooks or plugin go in.
    pub fn harness_file(&self, harness: Harness) -> PathBuf {
        match harness {
            Harness::ClaudeCode => self.claude_dir.join("settings.json"),
            Harness::Codex => self.codex_dir.join("hooks.json"),
            Harness::Opencode => self.config_home.join("opencode/plugins/butter.ts"),
            Harness::Pi => self.home.join(".pi/agent/extensions/butter.ts"),
        }
    }

    /// Whether a harness looks installed: its program is on `$PATH`, or
    /// its config directory exists.
    pub fn has_harness(&self, harness: Harness) -> bool {
        let (program, dir) = match harness {
            Harness::ClaudeCode => ("claude", self.claude_dir.clone()),
            Harness::Codex => ("codex", self.codex_dir.clone()),
            Harness::Opencode => ("opencode", self.config_home.join("opencode")),
            Harness::Pi => ("pi", self.home.join(".pi")),
        };
        dir.is_dir() || self.path.iter().any(|dir| dir.join(program).is_file())
    }
}

/// What a change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// It was already so.
    Unchanged(PathBuf),
    /// The file was made.
    Created(PathBuf),
    /// The file was changed, and its old contents kept at the backup.
    Changed { path: PathBuf, backup: PathBuf },
}

/// Writes `contents` to `path`, which had `old`, or nothing: atomically,
/// keeping its permissions, after copying the old contents beside it.
fn write_file(path: &Path, old: Option<&str>, contents: &str) -> Result<Outcome> {
    if old == Some(contents) {
        return Ok(Outcome::Unchanged(path.to_owned()));
    }
    let dir = path.parent().context("a file to write has a directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    let backup = match old {
        Some(old) => Some(write_backup(path, old)?),
        None => None,
    };
    let mut file = tempfile::Builder::new()
        .prefix(".butter-setup-")
        .tempfile_in(dir)
        .with_context(|| format!("writing in {}", dir.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    if let Ok(metadata) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(file.path(), metadata.permissions());
    }
    file.as_file()
        .sync_all()
        .with_context(|| format!("writing {}", path.display()))?;
    file.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(match backup {
        Some(backup) => Outcome::Changed {
            path: path.to_owned(),
            backup,
        },
        None => Outcome::Created(path.to_owned()),
    })
}

/// Keeps `old` beside `path`, under a name no earlier backup has.
fn write_backup(path: &Path, old: &str) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("a file to back up has a name")?
        .to_string_lossy()
        .into_owned();
    for n in 0.. {
        let suffix = if n == 0 {
            ".before-butter".to_owned()
        } else {
            format!(".before-butter.{n}")
        };
        let backup = path.with_file_name(format!("{name}{suffix}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(old.as_bytes())
                    .with_context(|| format!("writing {}", backup.display()))?;
                return Ok(backup);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("writing {}", backup.display()));
            }
        }
    }
    unreachable!("some backup name is free")
}

fn read_if_there(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Sets `[user] name` and `email`, and `[sync] key`, in butter's config,
/// keeping everything else in it, comments included.
pub fn set_config(
    env: &Env,
    name: Option<&str>,
    email: Option<&str>,
    key: Option<&str>,
) -> Result<Outcome> {
    let path = &env.butter_config;
    let old = read_if_there(path)?;
    let mut document: toml_edit::DocumentMut = old
        .as_deref()
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("{} isn't valid TOML; fix it first", path.display()))?;
    let mut set = |table: &str, field: &str, value: &str| -> Result<()> {
        let item = document
            .entry(table)
            .or_insert(toml_edit::table())
            .as_table_mut()
            .with_context(|| format!("[{table}] in {} isn't a table", path.display()))?;
        item[field] = toml_edit::value(value);
        Ok(())
    };
    if let Some(name) = name {
        set("user", "name", name)?;
    }
    if let Some(email) = email {
        set("user", "email", email)?;
    }
    if let Some(key) = key {
        set("sync", "key", key)?;
    }
    write_file(path, old.as_deref(), &document.to_string())
}

/// The command a hook entry runs, as Claude Code writes it, `command` and
/// `args`, or Codex, one `command` string.
fn hook_command(hook: &Json) -> Option<String> {
    let command = hook.get("command")?.as_str()?;
    let args: Vec<&str> = hook
        .get("args")
        .and_then(Json::as_array)
        .map(|args| args.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default();
    let mut words: Vec<&str> = command.split_whitespace().collect();
    words.extend(args);
    Some(words.join(" "))
}

/// Whether an event's entries already run `command`, by any name butter is
/// installed as.
fn runs(entries: &[Json], command: &str) -> bool {
    let wanted = command
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ");
    entries.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(hook_command)
            .any(|found| {
                let mut words = found.split_whitespace();
                let program = words.next().unwrap_or_default();
                let program = Path::new(program)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let rest = words.collect::<Vec<_>>().join(" ");
                matches!(program.as_str(), "butter" | "btr") && rest == wanted
            })
    })
}

/// Adds butter's hooks to a harness's JSON hooks file, `{"hooks": {EVENT:
/// [...]}}`, leaving every hook already there, and not adding one that's
/// there already.
fn merge_hooks(old: Option<&str>, payload: &str, path: &Path) -> Result<String> {
    let mut settings = match old {
        Some(text) if !text.trim().is_empty() => Json::parse(text).with_context(|| {
            format!(
                "{} isn't valid JSON, so butter won't change it; fix it, or add the hooks \
                 `butter hook setup` prints yourself",
                path.display()
            )
        })?,
        _ => Json::Object(Vec::new()),
    };
    let payload = Json::parse(payload).expect("butter's hooks are valid JSON");
    let Some(Json::Object(events)) = payload.get("hooks") else {
        unreachable!("butter's hooks are an object of events");
    };
    let hooks = settings
        .entry("hooks", Json::Object(Vec::new()))
        .with_context(|| format!("{} isn't a JSON object", path.display()))?;
    if !matches!(hooks, Json::Object(_)) {
        bail!("\"hooks\" in {} isn't an object", path.display());
    }
    for (event, entries) in events {
        let Json::Array(ours) = entries else {
            continue;
        };
        let existing = hooks
            .entry(event, Json::Array(Vec::new()))
            .expect("hooks is an object");
        let Json::Array(existing) = existing else {
            bail!("\"hooks\".\"{event}\" in {} isn't a list", path.display());
        };
        for entry in ours {
            let command = entry
                .get("hooks")
                .and_then(Json::as_array)
                .and_then(|hooks| hooks.first())
                .and_then(hook_command)
                .expect("butter's hooks run a command");
            if !runs(existing, &command) {
                existing.push(entry.clone());
            }
        }
    }
    Ok(settings.to_pretty())
}

/// Installs butter's hooks or plugin into `harness`.
pub fn install_harness(env: &Env, harness: Harness) -> Result<Outcome> {
    let path = env.harness_file(harness);
    let old = read_if_there(&path)?;
    let contents = match harness {
        Harness::ClaudeCode | Harness::Codex => {
            let merged = merge_hooks(old.as_deref(), harness.payload(), &path)?;
            // Hooks already there leave the file as it's written.
            let same = old
                .as_deref()
                .and_then(|old| Json::parse(old).ok())
                .is_some_and(|old| Json::parse(&merged).ok() == Some(old));
            if same {
                return Ok(Outcome::Unchanged(path));
            }
            merged
        }
        Harness::Opencode | Harness::Pi => harness.payload().to_owned(),
    };
    write_file(&path, old.as_deref(), &contents)
}

/// Whether butter's hooks or plugin are in `harness` already.
pub fn harness_installed(env: &Env, harness: Harness) -> bool {
    let path = env.harness_file(harness);
    let Ok(Some(old)) = read_if_there(&path) else {
        return false;
    };
    match harness {
        Harness::ClaudeCode | Harness::Codex => merge_hooks(Some(&old), harness.payload(), &path)
            .is_ok_and(|merged| Json::parse(&merged).ok() == Json::parse(&old).ok()),
        Harness::Opencode | Harness::Pi => old == harness.payload(),
    }
}

/// The shells butter's shell integration supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

impl Shell {
    /// The shell `$SHELL` names, if butter supports it.
    pub fn from_env() -> Option<Shell> {
        let shell = std::env::var_os("SHELL")?;
        Shell::named(&Path::new(&shell).file_name()?.to_string_lossy())
    }

    pub fn named(name: &str) -> Option<Shell> {
        match name {
            "bash" => Some(Shell::Bash),
            "zsh" => Some(Shell::Zsh),
            "fish" => Some(Shell::Fish),
            "nu" => Some(Shell::Nu),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
            Shell::Nu => "nu",
        }
    }

    /// The file the integration goes in.
    pub fn file(self, env: &Env) -> PathBuf {
        match self {
            Shell::Bash => env.home.join(".bashrc"),
            Shell::Zsh => env.zsh_dir.join(".zshrc"),
            Shell::Fish => env.config_home.join("fish/conf.d/butter.fish"),
            // Nushell sources what's in its autoload directory at start.
            Shell::Nu => env.config_home.join("nushell/autoload/butter.nu"),
        }
    }
}

/// The line that loads butter's shell integration in a startup file.
fn shell_line(shell: Shell) -> String {
    match shell {
        Shell::Bash | Shell::Zsh => {
            format!("eval \"$(butter shell init {})\"", shell.name())
        }
        Shell::Fish => "butter shell init fish | source".to_owned(),
        Shell::Nu => unreachable!("nushell gets the integration itself"),
    }
}

/// Adds butter's shell integration to `shell`'s startup, unless it's there.
/// `integration` is what `butter shell init nu` prints, which nushell needs
/// as a file, since it can't run a command to load one.
pub fn install_shell(env: &Env, shell: Shell, integration: &str) -> Result<Outcome> {
    let path = shell.file(env);
    let old = read_if_there(&path)?;
    let contents = match shell {
        Shell::Nu => integration.to_owned(),
        Shell::Fish => format!("{}\n", shell_line(shell)),
        Shell::Bash | Shell::Zsh => match &old {
            Some(old) if old.contains("butter shell init") => old.clone(),
            Some(old) => {
                let separator = if old.is_empty() || old.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                format!(
                    "{old}{separator}\n# butter's shell integration, from `butter setup`\n{}\n",
                    shell_line(shell)
                )
            }
            None => format!(
                "# butter's shell integration, from `butter setup`\n{}\n",
                shell_line(shell)
            ),
        },
    };
    write_file(&path, old.as_deref(), &contents)
}

pub fn shell_installed(env: &Env, shell: Shell) -> bool {
    read_if_there(&shell.file(env))
        .ok()
        .flatten()
        .is_some_and(|text| {
            text.contains("butter shell init") || text.contains("butter shell integration")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &Path) -> Env {
        Env {
            home: dir.to_owned(),
            config_home: dir.join(".config"),
            butter_config: dir.join(".config/butter/butter.toml"),
            claude_dir: dir.join(".claude"),
            codex_dir: dir.join(".codex"),
            zsh_dir: dir.to_owned(),
            path: vec![dir.join("bin")],
        }
    }

    #[test]
    fn config_changes_keep_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let first = set_config(&env, Some("Essam"), Some("essam@example.com"), None).unwrap();
        assert_eq!(first, Outcome::Created(env.butter_config.clone()));
        std::fs::write(
            &env.butter_config,
            "# mine\n[user]\nname = \"Old\" # was\n\n[watch]\nenabled = false\n",
        )
        .unwrap();
        let changed = set_config(&env, Some("Mohammad"), None, Some("SHA256:abc")).unwrap();
        let Outcome::Changed { backup, .. } = changed else {
            panic!("{changed:?}");
        };
        let text = std::fs::read_to_string(&env.butter_config).unwrap();
        assert!(
            text.starts_with("# mine\n[user]\nname = \"Mohammad\""),
            "{text}"
        );
        assert!(text.contains("[watch]\nenabled = false"), "{text}");
        assert!(text.contains("[sync]\nkey = \"SHA256:abc\""), "{text}");
        assert!(std::fs::read_to_string(backup).unwrap().contains("\"Old\""));
        // The same again changes nothing.
        let again = set_config(&env, Some("Mohammad"), None, Some("SHA256:abc")).unwrap();
        assert_eq!(again, Outcome::Unchanged(env.butter_config.clone()));
        let config = butter_core::config::load(dir.path(), Some(&env.butter_config)).unwrap();
        assert_eq!(config.user.name.as_deref(), Some("Mohammad"));
    }

    #[test]
    fn claude_codes_hooks_are_added_once_beside_the_ones_there() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let path = env.harness_file(Harness::ClaudeCode);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mine = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "notify-send done"
          }
        ]
      }
    ]
  },
  "alwaysThinkingEnabled": true
}
"#;
        std::fs::write(&path, mine).unwrap();
        assert!(!harness_installed(&env, Harness::ClaudeCode));
        let outcome = install_harness(&env, Harness::ClaudeCode).unwrap();
        assert!(matches!(outcome, Outcome::Changed { .. }), "{outcome:?}");
        let text = std::fs::read_to_string(&path).unwrap();
        let json = Json::parse(&text).unwrap();
        let Json::Object(top) = &json else { panic!() };
        let keys: Vec<&str> = top.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["model", "hooks", "alwaysThinkingEnabled"]);
        let stop = json
            .get("hooks")
            .unwrap()
            .get("Stop")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(stop.len(), 2, "{text}");
        assert!(text.contains("notify-send done"));
        assert!(json.get("hooks").unwrap().get("UserPromptSubmit").is_some());
        assert!(harness_installed(&env, Harness::ClaudeCode));
        assert_eq!(
            install_harness(&env, Harness::ClaudeCode).unwrap(),
            Outcome::Unchanged(path.clone())
        );
        let backup = path.with_file_name("settings.json.before-butter");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), mine);
    }

    #[test]
    fn a_hook_already_there_under_another_name_counts() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let path = env.harness_file(Harness::Codex);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut theirs = Json::parse(Harness::Codex.payload()).unwrap().to_pretty();
        theirs = theirs.replace("\"butter hook codex\"", "\"/usr/local/bin/btr hook codex\"");
        std::fs::write(&path, &theirs).unwrap();
        assert!(harness_installed(&env, Harness::Codex));
        assert_eq!(
            install_harness(&env, Harness::Codex).unwrap(),
            Outcome::Unchanged(path)
        );
    }

    #[test]
    fn settings_that_arent_json_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let path = env.harness_file(Harness::ClaudeCode);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ // a comment\n}").unwrap();
        let error = install_harness(&env, Harness::ClaudeCode).unwrap_err();
        assert!(
            format!("{error:#}").contains("isn't valid JSON"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ // a comment\n}");
    }

    #[test]
    fn plugins_are_saved_and_a_different_one_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let path = env.harness_file(Harness::Opencode);
        assert_eq!(
            install_harness(&env, Harness::Opencode).unwrap(),
            Outcome::Created(path.clone())
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            Harness::Opencode.payload()
        );
        std::fs::write(&path, "// mine").unwrap();
        let outcome = install_harness(&env, Harness::Opencode).unwrap();
        let Outcome::Changed { backup, .. } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "// mine");
        assert!(harness_installed(&env, Harness::Opencode));
    }

    #[test]
    fn the_shell_line_is_added_once_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let rc = dir.path().join(".zshrc");
        std::fs::write(&rc, "export A=1").unwrap();
        install_shell(&env, Shell::Zsh, "").unwrap();
        let text = std::fs::read_to_string(&rc).unwrap();
        assert!(
            text.starts_with("export A=1\n\n# butter's shell integration"),
            "{text}"
        );
        assert!(
            text.ends_with("eval \"$(butter shell init zsh)\"\n"),
            "{text}"
        );
        assert!(shell_installed(&env, Shell::Zsh));
        assert_eq!(
            install_shell(&env, Shell::Zsh, "").unwrap(),
            Outcome::Unchanged(rc)
        );
        install_shell(&env, Shell::Nu, "# butter shell integration for nushell.\n").unwrap();
        assert!(shell_installed(&env, Shell::Nu));
    }

    #[test]
    fn harnesses_are_found_by_their_program_or_directory() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        assert!(!env.has_harness(Harness::Pi));
        std::fs::create_dir_all(dir.path().join(".pi")).unwrap();
        assert!(env.has_harness(Harness::Pi));
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("bin/codex"), "").unwrap();
        assert!(env.has_harness(Harness::Codex));
        assert!(!env.has_harness(Harness::ClaudeCode));
    }
}
