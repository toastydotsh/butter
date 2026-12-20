//! What `butter setup` changes on this machine: butter's own config, agent
//! harnesses' hooks and plugins, and shells' startup files. Each change is
//! made only if it isn't there already, a file that had other contents is
//! backed up first, and a file reached through a symlink, as dotfile
//! managers make, is changed where it is.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use butter_core::sys::{set_mode, with_mode};

use super::json::{Json, indent_of};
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
    /// nushell's config directory.
    pub nu_dir: PathBuf,
    /// The directories in `$PATH`, for finding programs.
    pub path: Vec<PathBuf>,
}

impl Env {
    pub fn from_system() -> Result<Env> {
        let home = butter_core::sys::home_dir().context("can't find your home directory")?;
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let xdg = var("XDG_CONFIG_HOME");
        let config_home = xdg.clone().unwrap_or_else(|| home.join(".config"));
        let butter_config = butter_core::config::global_config_path()
            .unwrap_or_else(|| config_home.join("butter/butter.toml"));
        // nushell follows `$XDG_CONFIG_HOME`, but without it, macOS keeps
        // its config with other applications'.
        let nu_dir = match xdg {
            None if cfg!(target_os = "macos") => home.join("Library/Application Support/nushell"),
            _ => config_home.join("nushell"),
        };
        Ok(Env {
            claude_dir: var("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex_dir: var("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            zsh_dir: var("ZDOTDIR").unwrap_or_else(|| home.clone()),
            path: std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
            nu_dir,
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

    fn on_path(&self, program: &str) -> bool {
        self.path.iter().any(|dir| dir.join(program).is_file())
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
        dir.is_dir() || self.on_path(program)
    }

    /// Whether a shell looks used here: it's on `$PATH`, or its startup
    /// file exists.
    pub fn has_shell(&self, shell: Shell) -> bool {
        let startup = match shell {
            Shell::Bash => self.home.join(".bashrc"),
            Shell::Zsh => self.zsh_dir.join(".zshrc"),
            Shell::Fish => self.config_home.join("fish"),
            Shell::Nu => self.nu_dir.clone(),
        };
        startup.exists() || self.on_path(shell.name())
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
    /// butter's own file was brought up to date.
    Updated(PathBuf),
}

/// Where writing to `path` should go: through a symlink, to the file it
/// names, so a dotfile manager's link stays a link.
fn target_of(path: &Path) -> Result<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path)
            .with_context(|| format!("{} is a symlink to nothing", path.display())),
        _ => Ok(path.to_owned()),
    }
}

/// Writes `contents` to `path`, which had `old`, or nothing: atomically,
/// keeping its permissions, after copying the old contents beside it unless
/// `ours`, a file butter wrote itself. If the file changed since `old` was
/// read, nothing is written.
fn write_file(path: &Path, old: Option<&str>, contents: &str, ours: bool) -> Result<Outcome> {
    if old == Some(contents) {
        return Ok(Outcome::Unchanged(path.to_owned()));
    }
    let target = target_of(path)?;
    let dir = target.parent().context("a file to write has a directory")?;
    let unwritable = || {
        format!(
            "can't write in {}; if something else manages {}, add butter's part there",
            dir.display(),
            path.display()
        )
    };
    std::fs::create_dir_all(dir).with_context(unwritable)?;
    let mode = std::fs::metadata(&target)
        .ok()
        .and_then(|metadata| butter_core::sys::mode(&metadata));
    let mut file = tempfile::Builder::new()
        .prefix(".butter-setup-")
        .tempfile_in(dir)
        .with_context(unwritable)?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("writing {}", target.display()))?;
    // An existing file keeps its permissions; a new one gets the usual.
    set_mode(file.path(), mode.unwrap_or(0o644))
        .with_context(|| format!("writing {}", target.display()))?;
    file.as_file()
        .sync_all()
        .with_context(|| format!("writing {}", target.display()))?;
    // Something else, such as the harness itself, may have written it
    // meanwhile; then its write is kept, and this one isn't made.
    if read_if_there(&target)?.as_deref() != old {
        bail!(
            "{} changed while butter was setting it up; run `butter setup` again",
            path.display()
        );
    }
    let backup = match old {
        Some(old) if !ours => Some(write_backup(&target, old, mode.unwrap_or(0o600))?),
        _ => None,
    };
    if let Err(err) = file.persist(&target) {
        if let Some(backup) = &backup {
            let _ = std::fs::remove_file(backup);
        }
        return Err(err).with_context(|| format!("writing {}", target.display()));
    }
    Ok(match (old, backup) {
        (_, Some(backup)) => Outcome::Changed {
            path: path.to_owned(),
            backup,
        },
        (Some(_), None) => Outcome::Updated(path.to_owned()),
        (None, None) => Outcome::Created(path.to_owned()),
    })
}

/// Keeps `old` beside `path`, under a name no earlier backup has, with
/// `mode`, the file's own permissions, since it may hold secrets.
fn write_backup(path: &Path, old: &str, mode: u32) -> Result<PathBuf> {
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
        match with_mode(
            std::fs::OpenOptions::new().write(true).create_new(true),
            mode,
        )
        .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(old.as_bytes())
                    .and_then(|()| file.sync_all())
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
    write_file(path, old.as_deref(), &document.to_string(), false)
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
/// there already. Returns the merged settings, and whether they changed.
fn merge_hooks(old: Option<&str>, payload: &str, path: &Path) -> Result<(String, bool)> {
    let mut settings = match old {
        Some(text) if !text.trim().is_empty() => Json::parse(text).with_context(|| {
            format!(
                "{} isn't strict JSON, so butter won't change it; fix it, or add the hooks \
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
    let mut changed = false;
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
            .entry(&event.value, Json::Array(Vec::new()))
            .expect("hooks is an object");
        let Json::Array(existing) = existing else {
            bail!(
                "\"hooks\".\"{}\" in {} isn't a list",
                event.value,
                path.display()
            );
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
                changed = true;
            }
        }
    }
    let indent = old.map(indent_of).unwrap_or_else(|| "  ".to_owned());
    Ok((settings.to_text(&indent), changed))
}

/// Installs butter's hooks or plugin into `harness`.
pub fn install_harness(env: &Env, harness: Harness) -> Result<Outcome> {
    let path = env.harness_file(harness);
    let old = read_if_there(&path)?;
    let contents = match harness {
        Harness::ClaudeCode | Harness::Codex => {
            let (merged, changed) = merge_hooks(old.as_deref(), harness.payload(), &path)?;
            // Hooks already there leave the file as it's written.
            if !changed && old.is_some() {
                return Ok(Outcome::Unchanged(path));
            }
            merged
        }
        Harness::Opencode | Harness::Pi => harness.payload().to_owned(),
    };
    // An earlier butter's plugin is replaced without a backup.
    let ours = matches!(harness, Harness::Opencode | Harness::Pi)
        && old
            .as_deref()
            .is_some_and(|old| old.contains("[\"hook\", \"event\"]"));
    write_file(&path, old.as_deref(), &contents, ours)
}

/// Whether butter's hooks or plugin are in `harness` already.
pub fn harness_installed(env: &Env, harness: Harness) -> bool {
    let path = env.harness_file(harness);
    let Ok(Some(old)) = read_if_there(&path) else {
        return false;
    };
    match harness {
        Harness::ClaudeCode | Harness::Codex => {
            merge_hooks(Some(&old), harness.payload(), &path).is_ok_and(|(_, changed)| !changed)
        }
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
    pub const ALL: [Shell; 4] = [Shell::Bash, Shell::Zsh, Shell::Fish, Shell::Nu];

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
            "nu" | "nushell" => Some(Shell::Nu),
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
            // nushell sources what's in its autoload directory at start.
            Shell::Nu => env.nu_dir.join("autoload/butter.nu"),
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

/// Whether a startup file loads butter's shell integration, on a line that
/// isn't a comment.
fn loads_integration(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        !line.starts_with('#')
            && (line.contains("butter shell init") || line.contains("btr shell init"))
    })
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
            Some(old) if loads_integration(old) => old.clone(),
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
    // An earlier butter's copy of nushell's integration is replaced
    // without a backup. fish's file is only ever butter's one line, so one
    // that's different has someone's own lines, and is backed up.
    let ours = shell == Shell::Nu
        && old
            .as_deref()
            .is_some_and(|old| old.starts_with("# butter shell integration"));
    write_file(&path, old.as_deref(), &contents, ours)
}

/// Whether `shell`'s startup loads butter's integration as it is now. A
/// copy of nushell's from an earlier butter isn't.
pub fn shell_installed(env: &Env, shell: Shell, integration: &str) -> bool {
    let Ok(Some(text)) = read_if_there(&shell.file(env)) else {
        return false;
    };
    match shell {
        Shell::Nu => text == integration,
        _ => loads_integration(&text),
    }
}

/// Whether zsh's startup sets up completion, which butter's completions
/// need, with `compinit`.
pub fn zsh_has_compinit(env: &Env) -> bool {
    read_if_there(&Shell::Zsh.file(env))
        .ok()
        .flatten()
        .is_some_and(|text| text.contains("compinit") || text.contains("oh-my-zsh"))
}

// These use file modes, symlinks, and shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    pub(crate) fn env(dir: &Path) -> Env {
        Env {
            home: dir.to_owned(),
            config_home: dir.join(".config"),
            butter_config: dir.join(".config/butter/butter.toml"),
            claude_dir: dir.join(".claude"),
            codex_dir: dir.join(".codex"),
            zsh_dir: dir.to_owned(),
            nu_dir: dir.join(".config/nushell"),
            path: vec![dir.join("bin")],
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn config_changes_keep_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let first = set_config(&env, Some("Essam"), Some("essam@example.com"), None).unwrap();
        assert_eq!(first, Outcome::Created(env.butter_config.clone()));
        assert_eq!(mode(&env.butter_config), 0o644);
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
        let mine = "{\n    \"model\": \"opus\",\n    \"big\": 12345678901234567890123,\n    \"hooks\": {\n        \"Stop\": [\n            {\n                \"hooks\": [\n                    {\n                        \"type\": \"command\",\n                        \"command\": \"notify-send d\\u00f6ne\"\n                    }\n                ]\n            }\n        ]\n    },\n    \"alwaysThinkingEnabled\": true\n}\n";
        std::fs::write(&path, mine).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!harness_installed(&env, Harness::ClaudeCode));
        let outcome = install_harness(&env, Harness::ClaudeCode).unwrap();
        let Outcome::Changed { backup, .. } = outcome else {
            panic!("{outcome:?}");
        };
        let text = std::fs::read_to_string(&path).unwrap();
        // Only what's added is new: the rest reads as it did, indentation,
        // numbers, and escapes included.
        assert!(text.starts_with("{\n    \"model\": \"opus\",\n    \"big\": 12345678901234567890123,\n    \"hooks\": {\n        \"Stop\": [\n            {\n                \"hooks\": [\n                    {\n                        \"type\": \"command\",\n                        \"command\": \"notify-send d\\u00f6ne\""), "{text}");
        assert!(
            text.ends_with("    \"alwaysThinkingEnabled\": true\n}\n"),
            "{text}"
        );
        let json = Json::parse(&text).unwrap();
        let stop = json
            .get("hooks")
            .unwrap()
            .get("Stop")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(stop.len(), 2, "{text}");
        assert!(json.get("hooks").unwrap().get("UserPromptSubmit").is_some());
        assert!(harness_installed(&env, Harness::ClaudeCode));
        assert_eq!(
            install_harness(&env, Harness::ClaudeCode).unwrap(),
            Outcome::Unchanged(path.clone())
        );
        // The file and its backup keep its permissions.
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&backup), 0o600);
        assert_eq!(std::fs::read_to_string(backup).unwrap(), mine);
    }

    #[test]
    fn a_hook_already_there_under_another_name_counts() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let path = env.harness_file(Harness::Codex);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let theirs = Harness::Codex
            .payload()
            .replace("\"butter hook codex\"", "\"/usr/local/bin/btr hook codex\"");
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
            format!("{error:#}").contains("isn't strict JSON"),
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
    fn a_symlinked_file_is_changed_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        std::fs::create_dir_all(dir.path().join("dotfiles")).unwrap();
        let real = dir.path().join("dotfiles/zshrc");
        std::fs::write(&real, "export A=1\n").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join(".zshrc")).unwrap();
        install_shell(&env, Shell::Zsh, "").unwrap();
        assert!(
            std::fs::symlink_metadata(dir.path().join(".zshrc"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::read_to_string(&real)
                .unwrap()
                .contains("butter shell init zsh")
        );
        assert!(dir.path().join("dotfiles/zshrc.before-butter").is_file());
    }

    #[test]
    fn the_shell_line_is_added_once_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let rc = dir.path().join(".zshrc");
        std::fs::write(&rc, "export A=1\n# eval \"$(butter shell init zsh)\"").unwrap();
        // A commented-out line doesn't count.
        assert!(!shell_installed(&env, Shell::Zsh, ""));
        install_shell(&env, Shell::Zsh, "").unwrap();
        let text = std::fs::read_to_string(&rc).unwrap();
        assert!(text.contains("\n\n# butter's shell integration"), "{text}");
        assert!(
            text.ends_with("eval \"$(butter shell init zsh)\"\n"),
            "{text}"
        );
        assert!(shell_installed(&env, Shell::Zsh, ""));
        assert_eq!(
            install_shell(&env, Shell::Zsh, "").unwrap(),
            Outcome::Unchanged(rc)
        );

        // Loading it as btr counts.
        std::fs::write(
            dir.path().join(".bashrc"),
            "eval \"$(btr shell init bash)\"\n",
        )
        .unwrap();
        assert!(shell_installed(&env, Shell::Bash, ""));

        // nushell's copy counts only while it's what butter writes now.
        let v1 = "# butter shell integration for nushell, 1\n";
        let v2 = "# butter shell integration for nushell, 2\n";
        install_shell(&env, Shell::Nu, v1).unwrap();
        assert!(shell_installed(&env, Shell::Nu, v1));
        assert!(!shell_installed(&env, Shell::Nu, v2));
        // An earlier butter's copy is brought up to date, with no backup.
        let path = Shell::Nu.file(&env);
        assert_eq!(
            install_shell(&env, Shell::Nu, v2).unwrap(),
            Outcome::Updated(path.clone())
        );
        assert!(!path.with_file_name("butter.nu.before-butter").exists());

        // A fish file with someone's own lines is backed up.
        let fish = Shell::Fish.file(&env);
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "butter shell init fish | source\nset -x MINE 1\n").unwrap();
        let outcome = install_shell(&env, Shell::Fish, "").unwrap();
        assert!(matches!(outcome, Outcome::Changed { .. }), "{outcome:?}");
    }

    #[test]
    fn harnesses_and_shells_are_found_by_their_program_or_files() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        assert!(!env.has_harness(Harness::Pi));
        std::fs::create_dir_all(dir.path().join(".pi")).unwrap();
        assert!(env.has_harness(Harness::Pi));
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("bin/codex"), "").unwrap();
        assert!(env.has_harness(Harness::Codex));
        assert!(!env.has_harness(Harness::ClaudeCode));
        assert!(!env.has_shell(Shell::Fish));
        std::fs::write(dir.path().join("bin/fish"), "").unwrap();
        assert!(env.has_shell(Shell::Fish));
        std::fs::write(dir.path().join(".zshrc"), "").unwrap();
        assert!(env.has_shell(Shell::Zsh));
    }
}
