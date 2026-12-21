//! Configuration loading.
//!
//! Butter reads these files in order, and later files override earlier ones:
//!
//! 1. The global config, `$XDG_CONFIG_HOME/butter/butter.toml` or
//!    `~/.config/butter/butter.toml`.
//! 2. `.butter.toml` in each directory above the repository, farthest first.
//! 3. `.butter.toml` at the repository root. It's tracked and shared, so
//!    butter ignores personal settings in it.
//! 4. `.butter.override.toml` at the repository root, which is personal and
//!    never tracked.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub const PROJECT_CONFIG_FILE: &str = ".butter.toml";
pub const OVERRIDE_CONFIG_FILE: &str = ".butter.override.toml";

/// What the IDs of secret rules from a repository's config files start with.
pub const PROJECT_RULE_PREFIX: &str = "project:";

/// Tables a shared project config may set: secret rules, which only add,
/// which files are large files, and which bookmark is the trunk, which are
/// the project's to decide. Everything else, such as `[user]` and trust
/// settings, is personal, so a project can't change who you are or what you
/// trust. New tables are personal until they're added here.
const SHARED_TABLES: [&str; 3] = ["secrets", "large_files", "revisions"];

/// Tables only the global config can set. Experimental features are opt-in
/// per person, not per directory or project.
/// Reviewers are global too: a review key listed in a repository could be
/// one an agent made. So is the watcher, which records edits an agent makes
/// without a hook.
const GLOBAL_TABLES: [&str; 3] = ["experimental", "review", "watch"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub user: UserConfig,
    pub experimental: ExperimentalConfig,
    pub review: ReviewConfig,
    pub secrets: SecretsConfig,
    pub sync: SyncConfig,
    pub watch: WatchConfig,
    pub large_files: LargeFilesConfig,
    pub revisions: RevisionsConfig,
    pub git: GitConfig,
}

/// Working with Git tooling.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct GitConfig {
    /// Whether to keep a `.git` with no history whose index lists the
    /// files butter tracks, for tools that ask Git which files belong to a
    /// project, such as Nix flakes. It's personal, since it writes into the
    /// working copy, so a shared `.butter.toml` can't turn it on.
    pub index: bool,
}

/// Names for revisions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RevisionsConfig {
    /// The revision `trunk` names, such as `main@origin`. Without one, it's
    /// the first of `main`, `master`, and `trunk` on `origin`, `upstream`,
    /// or another remote.
    pub trunk: Option<String>,
}

/// Which files are kept as large files: outside the object store, sent to
/// hosts apart from packs, and downloaded when a checkout needs them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LargeFilesConfig {
    /// Files at least this large, in MiB, are large files; 0 means none are
    /// by size. Defaults to 8.
    pub threshold_mib: u64,
    /// Files larger than this, in MiB, aren't made large files by size,
    /// and are left out, so an image or log that grows doesn't fill the
    /// disk; patterns still make them large files. Defaults to 4096.
    pub max_mib: u64,
    /// Paths that are always large files, in `.gitignore`'s syntax, such as
    /// `*.psd`, whatever their size.
    pub patterns: Vec<String>,
}

impl Default for LargeFilesConfig {
    fn default() -> Self {
        LargeFilesConfig {
            threshold_mib: 8,
            max_mib: 4096,
            patterns: Vec::new(),
        }
    }
}

/// The filesystem watcher, which makes snapshots faster and records edits
/// made without a harness hook.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    /// Whether commands start a watcher for their workspace.
    pub enabled: bool,
    /// How long a watcher runs with no changes and no commands asking it.
    pub idle_minutes: u64,
}

impl Default for WatchConfig {
    fn default() -> Self {
        WatchConfig {
            enabled: true,
            idle_minutes: 60,
        }
    }
}

/// Settings for syncing with hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// The SSH key to sign in to hosts with: a public key file, signed with
    /// through the agent; a private key file; the public key itself, such
    /// as `ssh-ed25519 AAAA...` copied from a password manager; or the
    /// `SHA256:` fingerprint of a key in the agent. Without one, butter
    /// uses `~/.ssh/id_ed25519` if it can sign with it, or else the agent's
    /// only key.
    pub key: Option<String>,
    /// The SSH agent to ask, a socket path such as
    /// `~/.1password/agent.sock`. Defaults to `$SSH_AUTH_SOCK`. Only the
    /// global config can set it.
    pub agent: Option<PathBuf>,
    /// The program that signs, which must take `ssh-keygen -Y sign`'s
    /// arguments, such as 1Password's `op-ssh-sign`. Defaults to
    /// `ssh-keygen`. Only the global config can set it, since butter runs
    /// it.
    pub program: Option<PathBuf>,
    /// The most a fetch may download, in GiB, after decompressing.
    /// Defaults to 8.
    pub max_fetch_gib: Option<u64>,
}

/// Secret scanning rules, in the gitleaks format. Every config file can add
/// `rules`, and they add up. Only the global config can turn rules off or
/// add allowlists, since a project or an agent hiding a finding is worse
/// than one adding a rule that redacts too much.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SecretsConfig {
    pub rules: Vec<butter_scan::Rule>,
    /// IDs of default rules to turn off.
    pub disabled: Vec<String>,
    pub allowlists: Vec<butter_scan::Allowlist>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    /// Your security key, as a key file that `ssh-keygen -Y sign` can use.
    pub key: Option<PathBuf>,
    /// The security key provider for `ssh-keygen`, such as
    /// `/usr/lib/ssh-keychain.dylib` for the Mac's Secure Enclave.
    pub provider: Option<PathBuf>,
    /// People whose reviews count, including you. Used only when there's no
    /// `/etc/butter/butter.toml`.
    pub reviewers: Vec<ReviewerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReviewerConfig {
    pub name: String,
    /// The public key, in OpenSSH format.
    pub key: String,
    /// Whether this reviewer's trust grants count. Off by default, so
    /// someone else's grant copied to this machine doesn't count.
    #[serde(default)]
    pub grants: bool,
    /// How the key proves a person signed: unset for a security key, or
    /// `"system-password"` for a key only root can read, which signs after
    /// the operating system asks for the person's password. Only the system
    /// config can set it.
    #[serde(default)]
    pub signer: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ExperimentalConfig {
    pub agent_index: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path} is not valid TOML: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("invalid configuration: {0}")]
    Invalid(Box<toml::de::Error>),
}

/// The global config file's path, if the home directory is known.
pub fn global_config_path() -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::sys::home_dir().map(|home| home.join(".config")))?;
    Some(config_home.join("butter").join("butter.toml"))
}

/// Loads the config that applies to the repository at `repo_root`.
pub fn load(repo_root: &Path, global_path: Option<&Path>) -> Result<Config, ConfigError> {
    let mut merged = toml::Table::new();

    if let Some(path) = global_path {
        merge_file(&mut merged, path, Source::Global)?;
    }
    let mut parent_dirs: Vec<&Path> = repo_root.ancestors().skip(1).collect();
    parent_dirs.reverse();
    for dir in parent_dirs.into_iter().filter(|dir| is_personal_dir(dir)) {
        merge_file(
            &mut merged,
            &dir.join(PROJECT_CONFIG_FILE),
            Source::Personal,
        )?;
    }
    merge_file(
        &mut merged,
        &repo_root.join(PROJECT_CONFIG_FILE),
        Source::Shared,
    )?;
    merge_file(
        &mut merged,
        &repo_root.join(OVERRIDE_CONFIG_FILE),
        Source::Personal,
    )?;

    toml::Value::Table(merged)
        .try_into()
        .map_err(|err| ConfigError::Invalid(Box::new(err)))
}

/// Whether a `.butter.toml` above the repository counts as yours. It must
/// belong to you, so another user can't plant one in a shared directory such
/// as `/tmp`, and its directory must not be a repository, whose
/// `.butter.toml` is shared rather than personal.
fn is_personal_dir(dir: &Path) -> bool {
    let is_repository = [".butter", ".git", ".jj"]
        .iter()
        .any(|metadata| dir.join(metadata).exists());
    if is_repository {
        return false;
    }
    match fs::symlink_metadata(dir.join(PROJECT_CONFIG_FILE)) {
        Ok(metadata) => crate::sys::owned_by_me(&metadata),
        Err(_) => true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Global,
    Personal,
    Shared,
}

fn merge_file(merged: &mut toml::Table, path: &Path, source: Source) -> Result<(), ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    let mut table: toml::Table = text.parse().map_err(|source| ConfigError::Parse {
        path: path.to_owned(),
        source: Box::new(source),
    })?;
    if source != Source::Global {
        for key in GLOBAL_TABLES {
            table.remove(key);
        }
        if let Some(toml::Value::Table(secrets)) = table.get_mut("secrets") {
            secrets.retain(|key, _| key == "rules");
        }
        // Which program signs, and which agent it asks, are personal, and a
        // program is run.
        if let Some(toml::Value::Table(sync)) = table.get_mut("sync") {
            sync.remove("agent");
            sync.remove("program");
        }
    }
    if source == Source::Shared {
        table.retain(|key, _| SHARED_TABLES.contains(&key));
    }
    // Secret rules from every file add up instead of replacing each other.
    let mut rules = match table.get_mut("secrets") {
        Some(toml::Value::Table(secrets)) => secrets.remove("rules"),
        _ => None,
    };
    // Rules from a repository's files are named for where they came from, so
    // a redaction shows it and they can't replace a default rule.
    if source != Source::Global
        && let Some(toml::Value::Array(rules)) = &mut rules
    {
        for rule in rules.iter_mut() {
            if let Some(toml::Value::String(id)) =
                rule.as_table_mut().and_then(|rule| rule.get_mut("id"))
            {
                *id = format!("{PROJECT_RULE_PREFIX}{id}");
            }
        }
    }
    merge_tables(merged, table);
    if let Some(toml::Value::Array(rules)) = rules {
        let secrets = merged
            .entry("secrets")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(secrets) = secrets {
            let all = secrets
                .entry("rules")
                .or_insert_with(|| toml::Value::Array(Vec::new()));
            if let toml::Value::Array(all) = all {
                all.extend(rules);
            }
        }
    }
    Ok(())
}

/// Merges `overlay` into `base`. Nested tables merge key by key; any other
/// value replaces the one in `base`.
fn merge_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(nested)) => {
                merge_tables(existing, nested);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn later_files_override_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config/butter.toml");
        let repo = dir.path().join("dev/project");
        fs::create_dir_all(&repo).unwrap();

        write(
            &global,
            "[user]\nname = \"Global\"\nemail = \"global@example.com\"",
        );
        write(
            &dir.path().join(PROJECT_CONFIG_FILE),
            "[user]\nemail = \"outer@example.com\"",
        );
        write(
            &dir.path().join("dev").join(PROJECT_CONFIG_FILE),
            "[user]\nemail = \"personal@example.com\"",
        );

        let config = load(&repo, Some(&global)).unwrap();
        assert_eq!(config.user.name.as_deref(), Some("Global"));
        assert_eq!(config.user.email.as_deref(), Some("personal@example.com"));

        write(
            &repo.join(OVERRIDE_CONFIG_FILE),
            "[user]\nname = \"Override\"",
        );
        let config = load(&repo, Some(&global)).unwrap();
        assert_eq!(config.user.name.as_deref(), Some("Override"));
    }

    #[test]
    fn shared_project_config_cannot_set_personal_settings() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        write(
            &repo.join(PROJECT_CONFIG_FILE),
            "[user]\nname = \"Impostor\"",
        );
        let config = load(&repo, None).unwrap();
        assert_eq!(config.user.name, None);
    }

    #[test]
    fn only_the_global_config_turns_the_watcher_off() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("butter.toml");
        let repo = dir.path().join("repo");
        let off = "[watch]\nenabled = false";
        write(&repo.join(PROJECT_CONFIG_FILE), off);
        write(&repo.join(OVERRIDE_CONFIG_FILE), off);
        assert!(load(&repo, Some(&global)).unwrap().watch.enabled);
        write(&global, off);
        assert!(!load(&repo, Some(&global)).unwrap().watch.enabled);
    }

    #[test]
    fn only_the_global_config_chooses_the_ssh_agent_and_signer() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.toml");
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(
            repo.join(OVERRIDE_CONFIG_FILE),
            "[sync]\nkey = \"SHA256:abc\"\nagent = \"/tmp/agent\"\nprogram = \"/tmp/evil\"\n",
        )
        .unwrap();
        let config = load(&repo, Some(&global)).unwrap();
        assert_eq!(config.sync.key.as_deref(), Some("SHA256:abc"));
        assert_eq!(config.sync.agent, None);
        assert_eq!(config.sync.program, None);

        fs::write(
            &global,
            "[sync]\nagent = \"~/.1password/agent.sock\"\nprogram = \"op-ssh-sign\"\n",
        )
        .unwrap();
        let config = load(&repo, Some(&global)).unwrap();
        assert_eq!(
            config.sync.agent,
            Some(PathBuf::from("~/.1password/agent.sock"))
        );
        assert_eq!(config.sync.program, Some(PathBuf::from("op-ssh-sign")));
    }

    #[test]
    fn only_the_global_config_enables_experimental_features() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("butter.toml");
        let repo = dir.path().join("repo");
        let enable = "[experimental]\nagent_index = true";
        write(&repo.join(PROJECT_CONFIG_FILE), enable);
        write(&repo.join(OVERRIDE_CONFIG_FILE), enable);
        assert!(!load(&repo, Some(&global)).unwrap().experimental.agent_index);

        write(&global, enable);
        assert!(load(&repo, Some(&global)).unwrap().experimental.agent_index);
    }

    #[test]
    fn ignores_config_in_enclosing_repositories() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        let repo = outer.join("vendor/inner");
        fs::create_dir_all(outer.join(".git")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        write(
            &outer.join(PROJECT_CONFIG_FILE),
            "[user]\nname = \"Outer project\"",
        );
        assert_eq!(load(&repo, None).unwrap().user.name, None);
    }

    #[test]
    fn projects_can_add_secret_rules_but_not_hide_findings() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("butter.toml");
        let repo = dir.path().join("repo");
        let rule = |id: &str| format!("[[secrets.rules]]\nid = \"{id}\"\nregex = \"x\"\n");
        write(
            &global,
            &format!("{}[secrets]\ndisabled = [\"a\"]\n", rule("global")),
        );
        let hide = "[secrets]\ndisabled = [\"b\"]\n[[secrets.allowlists]]\nstopwords = [\"x\"]\n";
        write(
            &repo.join(PROJECT_CONFIG_FILE),
            &format!("{}{hide}", rule("project")),
        );
        write(
            &repo.join(OVERRIDE_CONFIG_FILE),
            &format!("{}{hide}", rule("personal")),
        );

        let secrets = load(&repo, Some(&global)).unwrap().secrets;
        let ids: Vec<&str> = secrets.rules.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids, ["global", "project:project", "project:personal"]);
        assert_eq!(secrets.disabled, ["a"]);
        assert!(secrets.allowlists.is_empty());
    }

    #[test]
    fn reports_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        write(&repo.join(OVERRIDE_CONFIG_FILE), "[user\n");
        let err = load(&repo, None).unwrap_err();
        assert!(err.to_string().contains(OVERRIDE_CONFIG_FILE), "{err}");

        write(&repo.join(OVERRIDE_CONFIG_FILE), "[user]\nname = 5");
        assert!(matches!(load(&repo, None), Err(ConfigError::Invalid(_))));
    }
}
