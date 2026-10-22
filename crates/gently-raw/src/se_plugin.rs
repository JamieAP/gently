//! Batched identity-v1 sessions with the Secure Enclave age plugin.
//!
//! The plugin keeps one authentication context per process and reuses it for
//! every file in a session, so unwrapping a whole query's file keys at once
//! costs one user-presence prompt instead of one per object. Only file keys
//! cross the pipe; payloads are opened natively, so age still authenticates
//! every header and stream against the key the plugin returned.

use crate::{kill_reader, Error, Result, READER_PATH};
use age::DecryptError;
use age_core::format::{FileKey, Stanza, FILE_KEY_BYTES};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const COLUMNS: usize = 64;
/// Bounds everything one session may write back, including diagnostics.
const MAX_SESSION_OUTPUT: u64 = 16 * 1024 * 1024;
/// Time for the user to answer the single prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
/// Enclave key agreement per file once authorized.
const PER_FILE_TIMEOUT: Duration = Duration::from_millis(20);

pub(crate) struct Plugin {
    pub(crate) program: PathBuf,
    pub(crate) identities: Vec<Zeroizing<String>>,
}

pub(crate) fn session_timeout(files: usize) -> Duration {
    PROMPT_TIMEOUT + PER_FILE_TIMEOUT.saturating_mul(files.try_into().unwrap_or(u32::MAX))
}

/// Records header stanzas without yielding a key, so age stops after parsing
/// the header and never reads payload bytes.
#[derive(Default)]
pub(crate) struct StanzaRecorder(RefCell<Option<Vec<Stanza>>>);

impl StanzaRecorder {
    pub(crate) fn into_stanzas(self) -> Result<Vec<Stanza>> {
        self.0
            .into_inner()
            .filter(|stanzas| !stanzas.is_empty())
            .ok_or(Error::Crypto("invalid age ciphertext"))
    }
}

impl age::Identity for StanzaRecorder {
    fn unwrap_stanza(&self, _: &Stanza) -> Option<std::result::Result<FileKey, DecryptError>> {
        None
    }

    fn unwrap_stanzas(
        &self,
        stanzas: &[Stanza],
    ) -> Option<std::result::Result<FileKey, DecryptError>> {
        let copies = stanzas
            .iter()
            .map(|stanza| Stanza {
                tag: stanza.tag.clone(),
                args: stanza.args.clone(),
                body: stanza.body.clone(),
            })
            .collect();
        *self.0.borrow_mut() = Some(copies);
        None
    }
}

/// A file key the plugin unwrapped. Offered for any stanza: age rejects it
/// unless it authenticates the header MAC.
pub(crate) struct UnwrappedKey(Zeroizing<[u8; FILE_KEY_BYTES]>);

impl age::Identity for UnwrappedKey {
    fn unwrap_stanza(&self, _: &Stanza) -> Option<std::result::Result<FileKey, DecryptError>> {
        Some(Ok(FileKey::init_with_mut(|key| {
            key.copy_from_slice(&*self.0)
        })))
    }
}

/// One plugin process, one prompt, every file. All-or-nothing: a file the
/// identities cannot open fails the batch, as a single decryption would.
pub(crate) fn unwrap_file_keys(
    plugin: &Plugin,
    files: &[Vec<Stanza>],
    timeout: Duration,
) -> Result<Vec<UnwrappedKey>> {
    let mut request = Zeroizing::new(Vec::new());
    for identity in &plugin.identities {
        write_stanza(&mut request, "add-identity", &[identity.as_str()], &[]);
    }
    for (index, stanzas) in files.iter().enumerate() {
        for stanza in stanzas {
            let mut args = vec![index.to_string(), stanza.tag.clone()];
            args.extend(stanza.args.iter().cloned());
            write_stanza(&mut request, "recipient-stanza", &args, &stanza.body);
        }
    }
    write_stanza(&mut request, "done", &[] as &[&str], &[]);

    let mut command = Command::new(&plugin.program);
    command
        .arg("--age-plugin=identity-v1")
        .env_clear()
        .env("PATH", READER_PATH)
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // The plugin shows its own native user-presence dialog. No secret
    // environment or protocol logging is forwarded to it.
    if let Some(home) = std::env::var_os("HOME") {
        if Path::new(&home).is_absolute() {
            command.env("HOME", home);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| Error::Crypto("could not start secure enclave reader"))?;
    let input = child
        .stdin
        .take()
        .ok_or(Error::Crypto("reader input pipe unavailable"))?;
    let output = child
        .stdout
        .take()
        .ok_or(Error::Crypto("reader output pipe unavailable"))?;
    let count = files.len();
    let session = std::thread::spawn(move || converse(input, output, &request, count));

    let deadline = Instant::now() + timeout;
    while !session.is_finished() {
        if Instant::now() >= deadline {
            // Killing the group closes both pipes, which unblocks the session.
            kill_reader(&mut child);
            let _ = session.join();
            return Err(Error::Crypto("secure enclave reader timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let keys = match session.join() {
        Ok(Ok(keys)) => keys,
        Ok(Err(error)) => {
            kill_reader(&mut child);
            return Err(error);
        }
        Err(_) => {
            kill_reader(&mut child);
            return Err(Error::Crypto("secure enclave reader failed"));
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(keys),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                kill_reader(&mut child);
                return Err(Error::Crypto("secure enclave reader timed out"));
            }
            Ok(Some(_)) | Err(_) => {
                kill_reader(&mut child);
                return Err(Error::Crypto("secure enclave reader failed"));
            }
        }
    }
}

fn converse(
    mut input: ChildStdin,
    output: ChildStdout,
    request: &[u8],
    files: usize,
) -> Result<Vec<UnwrappedKey>> {
    // The plugin reads all of phase 1 before it writes, so this cannot stall
    // against an unread response.
    input
        .write_all(request)
        .and_then(|()| input.flush())
        .map_err(|_| Error::Crypto("reader input failed"))?;
    let mut output = BufReader::new(output.take(MAX_SESSION_OUTPUT));
    let mut keys: Vec<Option<UnwrappedKey>> = (0..files).map(|_| None).collect();
    loop {
        let (kind, args, body) = read_stanza(&mut output)?;
        let reply = match kind.as_str() {
            "done" => break,
            "file-key" => {
                let slot = args
                    .first()
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| keys.get_mut(index))
                    .filter(|slot| slot.is_none())
                    .ok_or(Error::Crypto("malformed secure enclave reader response"))?;
                let key: [u8; FILE_KEY_BYTES] = body
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::Crypto("malformed secure enclave reader response"))?;
                *slot = Some(UnwrappedKey(Zeroizing::new(key)));
                "ok"
            }
            // age-plugin-se only sends these when an unwrap or identity fails,
            // including a declined prompt. Stop rather than let it ask again
            // for each remaining file.
            "msg" | "error" => return Err(Error::Crypto("no matching reader identity")),
            "confirm" | "request-public" | "request-secret" => "fail",
            _ => "unsupported",
        };
        let mut response = Vec::new();
        write_stanza(&mut response, reply, &[] as &[&str], &[]);
        input
            .write_all(&response)
            .and_then(|()| input.flush())
            .map_err(|_| Error::Crypto("reader input failed"))?;
    }
    keys.into_iter()
        .map(|key| key.ok_or(Error::Crypto("no matching reader identity")))
        .collect()
}

/// Plugin stanzas: `-> type args...`, then the body as unpadded base64 in
/// 64-column lines, ended by the first line shorter than 64 columns.
fn write_stanza(out: &mut Vec<u8>, kind: &str, args: &[impl AsRef<str>], body: &[u8]) {
    out.extend_from_slice(b"-> ");
    out.extend_from_slice(kind.as_bytes());
    for arg in args {
        out.push(b' ');
        out.extend_from_slice(arg.as_ref().as_bytes());
    }
    out.push(b'\n');
    let encoded = Zeroizing::new(STANDARD_NO_PAD.encode(body));
    for line in encoded.as_bytes().chunks(COLUMNS) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    if encoded.len().is_multiple_of(COLUMNS) {
        out.push(b'\n');
    }
}

type PluginStanza = (String, Vec<String>, Zeroizing<Vec<u8>>);

fn read_stanza(output: &mut impl BufRead) -> Result<PluginStanza> {
    let malformed = Error::Crypto("malformed secure enclave reader response");
    let header = read_line(output)?;
    let mut words = header.strip_prefix("-> ").ok_or(malformed)?.split(' ');
    let kind = words
        .next()
        .filter(|kind| !kind.is_empty())
        .ok_or(Error::Crypto("malformed secure enclave reader response"))?
        .to_string();
    let args = words.map(String::from).collect();
    let mut encoded = Zeroizing::new(String::new());
    loop {
        let line = read_line(output)?;
        if line.len() > COLUMNS {
            return Err(Error::Crypto("malformed secure enclave reader response"));
        }
        encoded.push_str(&line);
        if line.len() < COLUMNS {
            break;
        }
    }
    let body = STANDARD_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| Error::Crypto("malformed secure enclave reader response"))?;
    Ok((kind, args, Zeroizing::new(body)))
}

fn read_line(output: &mut impl BufRead) -> Result<Zeroizing<String>> {
    let mut line = Zeroizing::new(String::new());
    match output.read_line(&mut line) {
        Ok(_) if line.ends_with('\n') => {
            line.pop();
            Ok(line)
        }
        _ => Err(Error::Crypto("secure enclave reader failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stanza_bodies_wrap_at_64_columns_and_terminate_with_a_short_line() {
        for (len, lines) in [(0, 1), (16, 1), (32, 1), (47, 1), (48, 2), (49, 2), (96, 3)] {
            let body: Vec<u8> = (0..len as u8).collect();
            let mut out = Vec::new();
            write_stanza(&mut out, "file-key", &["7"], &body);
            let text = String::from_utf8(out.clone()).unwrap();
            assert_eq!(text.lines().count(), 1 + lines, "body of {len} bytes");
            let (kind, args, decoded) = read_stanza(&mut out.as_slice()).unwrap();
            assert_eq!(
                (kind.as_str(), args, decoded.as_slice()),
                ("file-key", vec!["7".to_string()], body.as_slice())
            );
        }
    }

    #[test]
    fn truncated_or_unframed_responses_are_rejected() {
        for response in ["", "-> done", "done\n\n", "-> \n\n", "-> file-key 0\nAAAA"] {
            assert!(
                read_stanza(&mut response.as_bytes()).is_err(),
                "{response:?}"
            );
        }
    }
}
