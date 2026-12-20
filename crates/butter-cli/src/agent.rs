//! Talks to an SSH agent over its socket, for what would otherwise take
//! starting `ssh-add` and `ssh-keygen`: listing its keys, and signing with
//! an Ed25519 key. Every function gives `None` for anything it can't do,
//! and the caller runs those programs instead, so an agent or a key this
//! doesn't handle works as before.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use ssh_key::{Algorithm, HashAlg, LineEnding, PublicKey, Signature, SshSig};

/// Message numbers of the agent protocol.
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;

/// The largest answer read from an agent.
const MAX_ANSWER: usize = 1 << 20;

fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

/// Takes a length-prefixed string off the front of `from`.
fn take<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = u32::from_be_bytes(from.get(..4)?.try_into().ok()?) as usize;
    let taken = from.get(4..4 + length)?;
    *from = &from[4 + length..];
    Some(taken)
}

/// Sends one message to the agent at `socket` and returns its answer's
/// type and contents.
fn ask(socket: &Path, message: &[u8], timeout: Option<Duration>) -> Option<(u8, Vec<u8>)> {
    let mut stream = connect(socket, timeout)?;
    let mut framed = Vec::with_capacity(message.len() + 4);
    string(&mut framed, message);
    stream.write_all(&framed).ok()?;
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_ANSWER {
        return None;
    }
    let mut answer = vec![0u8; length];
    stream.read_exact(&mut answer).ok()?;
    Some((answer[0], answer[1..].to_vec()))
}

#[cfg(unix)]
fn connect(socket: &Path, timeout: Option<Duration>) -> Option<impl Read + Write> {
    let stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    Some(stream)
}

/// Windows' OpenSSH agent listens on a named pipe, which opens as a file.
/// A pipe has no timeouts.
#[cfg(windows)]
fn connect(socket: &Path, _timeout: Option<Duration>) -> Option<impl Read + Write> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(socket)
        .ok()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(ALPHABET[(group >> (18 - 6 * index)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The agent's keys, each as the line `ssh-add -L` prints for it.
pub fn list(socket: &Path, timeout: Option<Duration>) -> Option<Vec<String>> {
    let (kind, answer) = ask(socket, &[REQUEST_IDENTITIES], timeout)?;
    if kind != IDENTITIES_ANSWER {
        return None;
    }
    let mut rest = answer.as_slice();
    let count = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
    rest = &rest[4..];
    let mut lines = Vec::new();
    for _ in 0..count {
        let blob = take(&mut rest)?;
        let comment = String::from_utf8_lossy(take(&mut rest)?).into_owned();
        let mut inside = blob;
        let algorithm = std::str::from_utf8(take(&mut inside)?).ok()?;
        // A comment with a line break would read as another key.
        let comment: String = comment.chars().filter(|c| !c.is_control()).collect();
        lines.push(
            format!("{algorithm} {} {comment}", base64(blob))
                .trim_end()
                .to_owned(),
        );
    }
    Some(lines)
}

/// Signs `statement` in `namespace` with `public`, an Ed25519 key the
/// agent holds, as `ssh-keygen -Y sign` does, and returns the armored
/// signature.
pub fn sign(socket: &Path, public: &PublicKey, namespace: &str, statement: &str) -> Option<String> {
    if public.algorithm() != Algorithm::Ed25519 {
        return None;
    }
    let signed = SshSig::signed_data(namespace, HashAlg::Sha512, statement.as_bytes()).ok()?;
    let mut message = vec![SIGN_REQUEST];
    string(&mut message, &public.to_bytes().ok()?);
    string(&mut message, &signed);
    message.extend(0u32.to_be_bytes());
    // However long it takes: a password manager may ask first.
    let (kind, answer) = ask(socket, &message, None)?;
    if kind != SIGN_RESPONSE {
        return None;
    }
    let mut rest = answer.as_slice();
    let signature = Signature::try_from(take(&mut rest)?).ok()?;
    if signature.algorithm() != Algorithm::Ed25519 {
        return None;
    }
    let armored = SshSig::new(
        public.key_data().clone(),
        namespace,
        HashAlg::Sha512,
        signature,
    )
    .ok()?
    .to_pem(LineEnding::LF)
    .ok()?;
    // Checked before it's sent: an agent that signed something else, or
    // with another key, is as good as one that didn't sign.
    let checked: SshSig = armored.parse().ok()?;
    public
        .verify(namespace, statement.as_bytes(), &checked)
        .ok()?;
    Some(armored)
}
