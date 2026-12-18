//! `butter-review-signer`: signs butter reviews and trust grants with a key
//! only root can read, for people without a security key.
//!
//! Butter runs it through `pkexec`, and its polkit actions ask for the
//! person's own password every time (`auth_self`, never kept). Each user's
//! key is in `/var/lib/butter-review-keys/<uid>`, readable only by root, so
//! an agent running as the user can't sign without the password.
//!
//! Usage, as root through pkexec:
//!
//! - `public-key` prints the caller's public key, making the key if needed.
//! - `sign-review <change> <commit>`, `sign-trust <agent>`,
//!   `sign-redaction <change> <event>`,
//!   `sign-host-redaction <host> <repository> <change> <segment> <event>`,
//!   and
//!   `sign-unredaction <change> <event> <rule>`, `sign-removal <object>`,
//!   and `sign-release <name> <commit>` sign the statement on standard
//!   input.
//!
//! Each kind of statement has its own polkit action, and the arguments name
//! what's signed, so the password prompt shows them and the statement must
//! match them. A password typed to review one change can't sign a trust
//! grant or a review of another. It signs only butter's own statements, so
//! it can't sign anything else, such as an SSH login or a Git commit.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::{Mode, OFlags};
use ssh_key::private::{Ed25519Keypair, PrivateKey};
use ssh_key::{HashAlg, LineEnding, SshSig};

const STATE_DIR: &str = "/var/lib/butter-review-keys";

/// The longest statement it signs, unless its kind says otherwise. Real
/// ones are a few hundred bytes.
const MAX_MESSAGE_LEN: u64 = 4096;

/// The longest release record, which holds a message.
const MAX_RELEASE_LEN: u64 = 32 << 10;

/// A kind of statement it signs.
struct Statement {
    /// The subcommand that signs it.
    command: &'static str,
    namespace: &'static str,
    header: &'static str,
    /// Its `key value` lines, in order.
    keys: &'static [&'static str],
    /// The keys whose values must equal the subcommand's arguments, in
    /// order, so the prompt shows what's signed.
    summary: &'static [&'static str],
    /// The longest statement of this kind.
    max_len: u64,
}

const STATEMENTS: [Statement; 7] = [
    Statement {
        command: "sign-review",
        namespace: "butter-review",
        header: "butter review v1",
        keys: &[
            "change", "changes", "base", "commit", "reviewer", "email", "time",
        ],
        summary: &["change", "commit"],
        max_len: MAX_MESSAGE_LEN,
    },
    Statement {
        command: "sign-trust",
        namespace: "butter-trust",
        header: "butter trust v1",
        keys: &["id", "agent", "issuer", "email", "time"],
        summary: &["agent"],
        max_len: MAX_MESSAGE_LEN,
    },
    Statement {
        command: "sign-redaction",
        namespace: "butter-redact",
        header: "butter redaction v1",
        keys: &["change", "event", "reviewer", "time"],
        summary: &["change", "event"],
        max_len: MAX_MESSAGE_LEN,
    },
    Statement {
        command: "sign-host-redaction",
        namespace: "butter-host-redact",
        header: "butter host redaction v1",
        keys: &[
            "host",
            "repository",
            "change",
            "segment",
            "event",
            "reviewer",
            "time",
        ],
        summary: &["host", "repository", "change", "segment", "event"],
        max_len: MAX_MESSAGE_LEN,
    },
    Statement {
        command: "sign-unredaction",
        namespace: "butter-unredact",
        header: "butter unredaction v1",
        keys: &["change", "event", "rule", "hash", "reviewer", "time"],
        summary: &["change", "event", "rule"],
        max_len: MAX_MESSAGE_LEN,
    },
    Statement {
        command: "sign-release",
        namespace: "butter-release",
        header: "butter release v1",
        keys: &["name", "commit", "author", "email", "time", "message"],
        summary: &["name", "commit"],
        max_len: MAX_RELEASE_LEN,
    },
    Statement {
        command: "sign-removal",
        namespace: "butter-remove",
        header: "butter removal v1",
        keys: &["repository", "object", "reviewer", "time"],
        summary: &["object"],
        max_len: MAX_MESSAGE_LEN,
    },
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("butter-review-signer: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    if !rustix::process::geteuid().is_root() {
        return Err("run me through pkexec".to_owned());
    }
    // pkexec sets this to the user who asked; nobody else can run this as
    // root without already being root.
    let uid: u32 = std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|uid| uid.parse().ok())
        .ok_or("run me through pkexec")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Path::new(STATE_DIR);
    let Some((command, summary)) = args.split_first() else {
        return Err(usage());
    };
    if command == "public-key" && summary.is_empty() {
        let key = load_or_create(dir, uid)?;
        let public = key
            .public_key()
            .to_openssh()
            .map_err(|err| err.to_string())?;
        println!("{public}");
        return Ok(());
    }
    let statement = STATEMENTS
        .iter()
        .find(|statement| statement.command == command)
        .ok_or_else(usage)?;
    let mut message = Vec::new();
    io::stdin()
        .take(statement.max_len + 1)
        .read_to_end(&mut message)
        .map_err(|err| format!("reading the statement: {err}"))?;
    check_statement(statement, summary, &message)?;
    let key =
        load(dir, uid)?.ok_or("you have no review key yet; run `butter review --setup` first")?;
    let signature = SshSig::sign(&key, statement.namespace, HashAlg::Sha512, &message)
        .and_then(|sig| sig.to_pem(LineEnding::LF))
        .map_err(|err| format!("signing: {err}"))?;
    io::stdout()
        .write_all(signature.as_bytes())
        .map_err(|err| err.to_string())
}

fn usage() -> String {
    let commands: Vec<String> = STATEMENTS
        .iter()
        .map(|statement| format!("{} {}", statement.command, statement.summary.join(" ")))
        .collect();
    format!(
        "usage: butter-review-signer public-key | {}",
        commands.join(" | ")
    )
}

/// Accepts only a complete statement of the expected kind, whose summary
/// fields are exactly `summary`.
fn check_statement(
    statement: &Statement,
    summary: &[String],
    message: &[u8],
) -> Result<(), String> {
    let invalid = || "that isn't the butter statement the prompt named".to_owned();
    if message.len() as u64 > statement.max_len || summary.len() != statement.summary.len() {
        return Err(invalid());
    }
    // The prompt shows these before anything is checked, so refuse to sign
    // unless they can only read as what they are.
    for (key, value) in statement.summary.iter().zip(summary) {
        if !plain_summary(key, value) {
            return Err(format!(
                "{key} {value:?} can't be shown plainly in a prompt"
            ));
        }
    }
    let text = std::str::from_utf8(message).map_err(|_| invalid())?;
    if text.contains(['\0', '\r']) {
        return Err(invalid());
    }
    let mut lines = text.strip_suffix('\n').ok_or_else(invalid)?.split('\n');
    if lines.next() != Some(statement.header) {
        return Err(invalid());
    }
    for key in statement.keys {
        let line = lines.next().ok_or_else(invalid)?;
        let value = line
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(' '))
            .ok_or_else(invalid)?;
        if let Some(at) = statement.summary.iter().position(|wanted| wanted == key)
            && summary[at] != value
        {
            return Err(invalid());
        }
    }
    match lines.next() {
        None => Ok(()),
        Some(_) => Err(invalid()),
    }
}

/// Whether a summary value is what its key says, with nothing that could
/// make a prompt read differently: change IDs are 32 letters from k to z,
/// events are digits, commits and objects are 64 lowercase hex digits, and
/// names are short, with no control, invisible, or direction-changing
/// characters.
fn plain_summary(key: &str, value: &str) -> bool {
    match key {
        "change" => value.len() == 32 && value.bytes().all(|b| (b'k'..=b'z').contains(&b)),
        "event" => {
            !value.is_empty() && value.len() <= 10 && value.bytes().all(|b| b.is_ascii_digit())
        }
        // An origin as butter writes it, such as https://toasty.sh:8443.
        "host" => {
            let rest = value
                .strip_prefix("https://")
                .or_else(|| value.strip_prefix("http://"));
            rest.is_some_and(|rest| {
                !rest.is_empty()
                    && rest.len() <= 255
                    && rest.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.:[]".contains(&b)
                    })
            })
        }
        // A repository path: empty, or `/`-separated parts of plain
        // characters.
        "repository" => {
            value.len() <= 1024
                && (value.is_empty()
                    || value.starts_with('/')
                        && value[1..].split('/').all(|part| {
                            !part.is_empty()
                                && part != "."
                                && part != ".."
                                && part
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                        }))
        }
        // A release name, like a bookmark's: letters, digits, and `._-/`,
        // never starting with `.` or `-`.
        "name" => {
            !value.is_empty()
                && value.len() <= 255
                && !value.starts_with(['.', '-', '/'])
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
                // Never one that reads as an ID.
                && !value.bytes().all(|b| b.is_ascii_hexdigit())
                && !value.bytes().all(|b| (b'k'..=b'z').contains(&b))
        }
        "segment" => {
            !value.is_empty()
                && value.len() <= 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }
        "commit" | "object" => {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }
        "rule" => {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        }
        "agent" => {
            !value.trim().is_empty()
                && value.trim() == value
                && value.chars().count() <= 64
                && !value.contains("  ")
                && value.chars().all(|c| !c.is_control() && !is_invisible(c))
        }
        _ => false,
    }
}

/// Characters that change how text is shown without showing themselves.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn key_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(uid.to_string())
}

/// Reads a user's key, if they have one. The file must be a regular file
/// owned by this process's user, root when run through pkexec, and readable
/// by nobody else.
fn load(dir: &Path, uid: u32) -> Result<Option<PrivateKey>, String> {
    use std::os::unix::fs::MetadataExt;

    let path = key_path(dir, uid);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = match rustix::fs::open(&path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => return Err(format!("opening {}: {err}", path.display())),
    };
    let metadata = file.metadata().map_err(|err| err.to_string())?;
    let owner = rustix::process::geteuid().as_raw();
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a file only root can read",
            path.display()
        ));
    }
    let mut seed = [0u8; 32];
    file.read_exact(&mut seed)
        .map_err(|err| format!("reading {}: {err}", path.display()))?;
    Ok(Some(PrivateKey::from(Ed25519Keypair::from_seed(&seed))))
}

/// Reads a user's key, making one first if they have none. The key is
/// written to a temporary file and moved into place without replacing
/// anything, so a crash never leaves a partial key.
fn load_or_create(dir: &Path, uid: u32) -> Result<PrivateKey, String> {
    if let Some(key) = load(dir, uid)? {
        return Ok(key);
    }
    create_private_dir(dir)?;
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|err| format!("getting random bytes: {err}"))?;
    let path = key_path(dir, uid);
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|err| format!("getting random bytes: {err}"))?;
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let temp = dir.join(format!(".{uid}.tmp-{suffix}"));
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(&temp, flags, Mode::RUSR | Mode::WUSR)
        .map_err(|err| format!("creating {}: {err}", temp.display()))?;
    let mut file = File::from(fd);
    file.write_all(&seed)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("writing {}: {err}", temp.display()))?;
    let placed = rustix::fs::renameat_with(
        rustix::fs::CWD,
        &temp,
        rustix::fs::CWD,
        &path,
        rustix::fs::RenameFlags::NOREPLACE,
    );
    match placed {
        Ok(()) => File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|err| err.to_string())?,
        // Another run made it first; use that one.
        Err(rustix::io::Errno::EXIST) => {
            let _ = fs::remove_file(&temp);
        }
        Err(err) => return Err(format!("placing {}: {err}", path.display())),
    }
    // Whichever key is in place is the one to use.
    load(dir, uid)?.ok_or_else(|| "the key disappeared".to_owned())
}

/// Makes `dir`, readable only by root.
fn create_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|err| format!("creating {}: {err}", dir.display()))?;
    let metadata = fs::symlink_metadata(dir).map_err(|err| err.to_string())?;
    if !metadata.is_dir() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!("{} isn't a directory root owns", dir.display()));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(command: &str, summary: &[&str], text: &str) -> bool {
        let statement = STATEMENTS.iter().find(|s| s.command == command).unwrap();
        let summary: Vec<String> = summary.iter().map(|value| value.to_string()).collect();
        check_statement(statement, &summary, text.as_bytes()).is_ok()
    }

    #[test]
    fn signs_only_the_statement_the_prompt_names() {
        let change = "k".repeat(32);
        let commit = "e".repeat(64);
        let review = format!(
            "butter review v1\nchange {change}\nchanges ab\nbase cd\ncommit {commit}\n\
             reviewer M\nemail m@x\ntime 1\n"
        );
        assert!(check("sign-review", &[&change, &commit], &review));
        // Another change or commit than the prompt showed.
        assert!(!check("sign-review", &[&"z".repeat(32), &commit], &review));
        assert!(!check("sign-review", &[&change, &"f".repeat(64)], &review));
        // A review offered as a trust grant, or a grant for another agent.
        assert!(!check("sign-trust", &["Docs bot"], &review));
        let grant = "butter trust v1\nid 0\nagent Docs bot\nissuer M\nemail m@x\ntime 1\n";
        assert!(check("sign-trust", &["Docs bot"], grant));
        assert!(!check("sign-trust", &["Other"], grant));
        // Extra, missing, or broken lines.
        assert!(!check(
            "sign-trust",
            &["Docs bot"],
            &format!("{grant}extra\n")
        ));
        let missing = review.replace("base cd\n", "");
        assert!(!check("sign-review", &[&change, &commit], &missing));
        let carriage = review.replace("\nchanges", "\r\nchanges");
        assert!(!check("sign-review", &[&change, &commit], &carriage));
        let redaction =
            format!("butter redaction v1\nchange {change}\nevent 3\nreviewer M\ntime 1\n");
        assert!(check("sign-redaction", &[&change, "3"], &redaction));
        assert!(!check("sign-redaction", &[&change, "4"], &redaction));
        assert!(!check("sign-review", &[], &review));
        let host = format!(
            "butter host redaction v1\nhost https://toasty.sh\nrepository /e/p\nchange {change}\n\
             segment seg-1\nevent 3\nreviewer M\ntime 1\n"
        );
        let site = ["https://toasty.sh", "/e/p"];
        let host_check = |summary: [&str; 5]| check("sign-host-redaction", &summary, &host);
        assert!(host_check([site[0], site[1], &change, "seg-1", "3"]));
        assert!(!host_check([site[0], site[1], &change, "seg-2", "3"]));
        assert!(!host_check([
            "https://evil.example",
            site[1],
            &change,
            "seg-1",
            "3"
        ]));
        assert!(!host_check([site[0], "/other", &change, "seg-1", "3"]));
        assert!(!host_check([site[0], site[1], &change, "seg\n1", "3"]));
        assert!(!check("sign-redaction", &[&change, "3"], &host));
        let release = format!(
            "butter release v1\nname v1.0\ncommit {commit}\nauthor M\nemail m@example.com\n\
             time 1\nmessage \"first\"\n"
        );
        assert!(check("sign-release", &["v1.0", &commit], &release));
        assert!(!check("sign-release", &["v2.0", &commit], &release));
        assert!(!check(
            "sign-release",
            &["v1.0 (routine)", &commit],
            &release
        ));
        let shaped = release.replace("name v1.0", "name 2026");
        assert!(!check("sign-release", &["2026", &commit], &shaped));
        let object = "ab".repeat(32);
        let removal = format!(
            "butter removal v1\nrepository 0123456789abcdef0123456789abcdef\nobject {object}\n\
             reviewer M\ntime 1\n"
        );
        assert!(check("sign-removal", &[&object], &removal));
        assert!(!check("sign-removal", &[&"cd".repeat(32)], &removal));
        assert!(!check("sign-removal", &[&object.to_uppercase()], &removal));
        assert!(!check("sign-redaction", &[&change, "3"], &removal));
        // Names that could make a prompt read as something else.
        let long = "x".repeat(80);
        for agent in [
            "Docs bot    (routine update)",
            "Docs\u{202e}tob",
            " Docs",
            &long,
        ] {
            let grant = grant.replace("Docs bot", agent);
            assert!(!check("sign-trust", &[agent], &grant), "{agent:?}");
        }
    }

    #[test]
    fn makes_a_key_once_and_keeps_it_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("review-keys");
        assert!(load(&keys, 1000).unwrap().is_none());
        let made = load_or_create(&keys, 1000).unwrap();
        let again = load_or_create(&keys, 1000).unwrap();
        assert_eq!(made.public_key(), again.public_key());
        assert_ne!(
            load_or_create(&keys, 1001).unwrap().public_key(),
            made.public_key()
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&keys), 0o700);
        assert_eq!(mode(&keys.join("1000")), 0o600);
    }
}
