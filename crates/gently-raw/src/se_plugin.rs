//! Batched identity-v1 sessions with the Secure Enclave age plugin.
//!
//! The plugin keeps one authentication context per process and reuses it for
//! every file in a session, so unwrapping a whole query's file keys at once
//! costs one user-presence prompt instead of one per object. Only file keys
//! cross the pipe; payloads are opened natively, so age still authenticates
//! every header and stream against the key the plugin returned.

use crate::{kill_reader, trusted_program, Error, Result, READER_PATH};
use age::DecryptError;
use age_core::format::{FileKey, Stanza, FILE_KEY_BYTES};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

const COLUMNS: usize = 64;
/// Bounds everything one session may write back, including diagnostics.
const MAX_SESSION_OUTPUT: u64 = 16 * 1024 * 1024;
/// Time for the user to answer the single prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
/// Enclave key agreement per file once authorized.
const PER_FILE_TIMEOUT: Duration = Duration::from_millis(20);
/// Maximum total time any single batch session may run.
const MAX_SESSION_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum total time a bulk index stanza-unwrap session may run.
const MAX_BULK_SESSION_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum SE stanzas forwarded per file header.
const MAX_SE_STANZAS_PER_FILE: usize = 64;
/// Maximum arguments per forwarded SE stanza.
const MAX_SE_STANZA_ARGS: usize = 8;
/// Maximum total argument bytes per forwarded SE stanza (accommodates
/// `mlkem768p256tagv2` 4-byte tag + 1,153-byte base64 encapped key ~1,544 bytes).
const MAX_SE_STANZA_ARG_BYTES: usize = 4096;
/// Maximum raw body bytes per forwarded SE stanza.
const MAX_SE_STANZA_BODY_BYTES: usize = 4096;
/// Bounds phase-1 identity+stanza request sent to the plugin.
const MAX_SESSION_REQUEST: usize = 16 * 1024 * 1024;
/// Stanza tags understood by `age-plugin-se` (native `X25519` / `.grease`
/// stanzas are never forwarded to the Secure Enclave subprocess).
const SE_STANZA_TAGS: &[&str] = &[
    "p256tag",
    "p256tagv2",
    "mlkem768p256tag",
    "mlkem768p256tagv2",
    "piv-p256",
];

/// Safe upper bound for phase-1 SE stanza request bytes in bulk indexing,
/// leaving generous headroom below `MAX_SESSION_REQUEST` (16 MiB).
pub(crate) const MAX_BULK_SESSION_REQUEST_BYTES: usize = 12 * 1024 * 1024;

pub(crate) fn estimated_se_stanzas_request_bytes(stanzas: &[Stanza]) -> usize {
    let mut total = 0usize;
    for stanza in stanzas {
        if !SE_STANZA_TAGS.contains(&stanza.tag.as_str()) {
            continue;
        }
        let arg_bytes: usize = stanza.args.iter().map(String::len).sum();
        let b64_len = stanza.body.len().div_ceil(3) * 4;
        let newlines = b64_len / COLUMNS + 2;
        total = total
            .saturating_add(32)
            .saturating_add(stanza.tag.len())
            .saturating_add(arg_bytes)
            .saturating_add(stanza.args.len())
            .saturating_add(b64_len)
            .saturating_add(newlines);
    }
    total
}

pub(crate) struct Plugin {
    /// `None` resolves `trusted_program("age-plugin-se")` freshly per unwrap
    /// session so Homebrew upgrades do not break live MCP processes; `Some`
    /// is used by unit tests with synthetic plugin scripts.
    pub(crate) program: Option<PathBuf>,
    pub(crate) identities: Vec<Zeroizing<String>>,
}

pub(crate) fn session_timeout(files: usize) -> Duration {
    let extra = PER_FILE_TIMEOUT.saturating_mul(files.try_into().unwrap_or(u32::MAX));
    PROMPT_TIMEOUT
        .saturating_add(extra)
        .min(MAX_SESSION_TIMEOUT)
}

pub(crate) fn bulk_session_timeout(files: usize) -> Duration {
    let extra = PER_FILE_TIMEOUT.saturating_mul(files.try_into().unwrap_or(u32::MAX));
    PROMPT_TIMEOUT
        .saturating_add(extra)
        .min(MAX_BULK_SESSION_TIMEOUT)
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

/// Opaque extracted recipient stanzas from a validated `age` header.
pub struct BulkStanzas(pub(crate) Vec<Stanza>);

/// A file key unwrapped in RAM during a bulk indexing session; zeroized on drop.
pub struct BulkFileKey(pub(crate) UnwrappedKey);

/// A file the plugin unwrapped. Offered for any stanza: age rejects it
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
    let mut exact_capacity = b"-> done\n\n".len(); // 9 bytes
    for identity in &plugin.identities {
        // "-> add-identity " + identity + "\n\n"
        exact_capacity = exact_capacity.saturating_add(18 + identity.len());
        if exact_capacity > MAX_SESSION_REQUEST {
            return Err(Error::Oversized("secure enclave session request"));
        }
    }
    for (index, stanzas) in files.iter().enumerate() {
        let mut forwarded = 0usize;
        let idx_len = index.checked_ilog10().map(|d| d as usize + 1).unwrap_or(1);
        for stanza in stanzas {
            if !SE_STANZA_TAGS.contains(&stanza.tag.as_str()) {
                continue;
            }
            forwarded += 1;
            if forwarded > MAX_SE_STANZAS_PER_FILE {
                return Err(Error::Invalid(
                    "ciphertext header exceeds secure enclave stanza limit",
                ));
            }
            let arg_bytes: usize = stanza.args.iter().map(String::len).sum();
            if stanza.args.len() > MAX_SE_STANZA_ARGS
                || arg_bytes > MAX_SE_STANZA_ARG_BYTES
                || stanza.body.len() > MAX_SE_STANZA_BODY_BYTES
            {
                return Err(Error::Oversized("secure enclave ciphertext stanza"));
            }
            let b64_len = (stanza.body.len() * 4).div_ceil(3);
            let body_lines_bytes = b64_len + (b64_len / COLUMNS) + 1;
            // "-> recipient-stanza " (20) + index + " " + tag + space-prefixed args + "\n" + body
            let stanza_len = 22usize
                .saturating_add(idx_len)
                .saturating_add(stanza.tag.len())
                .saturating_add(stanza.args.len())
                .saturating_add(arg_bytes)
                .saturating_add(body_lines_bytes);
            exact_capacity = exact_capacity.saturating_add(stanza_len);
            if exact_capacity > MAX_SESSION_REQUEST {
                return Err(Error::Oversized("secure enclave session request"));
            }
        }
        if forwarded == 0 {
            return Err(Error::Crypto("no matching reader identity"));
        }
    }
    let mut request = Zeroizing::new(Vec::with_capacity(exact_capacity));
    for identity in &plugin.identities {
        write_stanza(&mut request, "add-identity", &[identity.as_str()], &[]);
    }
    for (index, stanzas) in files.iter().enumerate() {
        for stanza in stanzas {
            if !SE_STANZA_TAGS.contains(&stanza.tag.as_str()) {
                continue;
            }
            let mut args = vec![index.to_string(), stanza.tag.clone()];
            args.extend(stanza.args.iter().cloned());
            write_stanza(&mut request, "recipient-stanza", &args, &stanza.body);
        }
    }
    write_stanza(&mut request, "done", &[] as &[&str], &[]);
    if request.len() > MAX_SESSION_REQUEST {
        return Err(Error::Oversized("secure enclave session request"));
    }

    let program = match &plugin.program {
        Some(path) => path.clone(),
        None => trusted_program("age-plugin-se")?,
    };
    let mut command = Command::new(&program);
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
    let (writer_tx, writer_rx) = mpsc::channel::<Zeroizing<Vec<u8>>>();
    let writer = std::thread::spawn(move || write_loop(input, writer_rx));
    let _ = writer_tx.send(request);
    let count = files.len();
    let session = std::thread::spawn(move || converse(writer_tx, output, count));

    let deadline = Instant::now() + timeout;
    while !session.is_finished() {
        if Instant::now() >= deadline {
            // Killing the group closes both pipes, which unblocks the session and writer.
            kill_reader(&mut child);
            let _ = session.join();
            let _ = writer.join();
            return Err(Error::Crypto("secure enclave reader timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let keys = match session.join() {
        Ok(Ok(keys)) => keys,
        Ok(Err(error)) => {
            kill_reader(&mut child);
            let _ = writer.join();
            return Err(error);
        }
        Err(_) => {
            kill_reader(&mut child);
            let _ = writer.join();
            return Err(Error::Crypto("secure enclave reader failed"));
        }
    };
    while !writer.is_finished() {
        if Instant::now() >= deadline {
            kill_reader(&mut child);
            let _ = writer.join();
            return Err(Error::Crypto("secure enclave reader timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let writer_res = writer.join();
    if !matches!(writer_res, Ok(Ok(()))) {
        kill_reader(&mut child);
        return Err(Error::Crypto("reader input failed"));
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(keys),
            Ok(Some(_)) => return Err(Error::Crypto("secure enclave reader failed")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                kill_reader(&mut child);
                return Err(Error::Crypto("secure enclave reader timed out"));
            }
            Err(_) => {
                kill_reader(&mut child);
                return Err(Error::Crypto("secure enclave reader failed"));
            }
        }
    }
}

fn write_loop(mut input: ChildStdin, rx: mpsc::Receiver<Zeroizing<Vec<u8>>>) -> Result<()> {
    while let Ok(chunk) = rx.recv() {
        input
            .write_all(&chunk)
            .and_then(|()| input.flush())
            .map_err(|_| Error::Crypto("reader input failed"))?;
    }
    Ok(())
}

fn converse(
    tx: mpsc::Sender<Zeroizing<Vec<u8>>>,
    output: ChildStdout,
    files: usize,
) -> Result<Vec<UnwrappedKey>> {
    let mut output = ZeroizingLineReader::new(output.take(MAX_SESSION_OUTPUT));
    let mut keys: Vec<Option<UnwrappedKey>> = (0..files).map(|_| None).collect();
    loop {
        let (kind, args, body) = read_stanza(&mut output)?;
        let reply = match kind.as_str() {
            "done" => break,
            "file-key" => {
                let slot = (args.len() == 1)
                    .then(|| &args[0])
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| keys.get_mut(index))
                    .filter(|slot| slot.is_none())
                    .ok_or(Error::Crypto("malformed secure enclave reader response"))?;
                if body.len() != FILE_KEY_BYTES {
                    return Err(Error::Crypto("malformed secure enclave reader response"));
                }
                let mut key = Zeroizing::new([0u8; FILE_KEY_BYTES]);
                key.copy_from_slice(&body);
                *slot = Some(UnwrappedKey(key));
                "ok"
            }
            // age-plugin-se only sends these when an unwrap or identity fails,
            // including a declined prompt. Stop rather than let it ask again
            // for each remaining file.
            "msg" | "error" => return Err(Error::Crypto("no matching reader identity")),
            "confirm" | "request-public" | "request-secret" => "fail",
            _ => "unsupported",
        };
        let mut response = Zeroizing::new(Vec::new());
        write_stanza(&mut response, reply, &[] as &[&str], &[]);
        tx.send(response)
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

const MAX_PLUGIN_LINE_BYTES: usize = 16 * 1024;
const ZEROIZING_READER_CHUNK: usize = 4096;

struct ZeroizingLineReader<R: Read> {
    inner: R,
    buf: Zeroizing<Vec<u8>>,
    pos: usize,
    filled: usize,
}

impl<R: Read> ZeroizingLineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Zeroizing::new(vec![0u8; ZEROIZING_READER_CHUNK]),
            pos: 0,
            filled: 0,
        }
    }

    fn read_line(&mut self) -> Result<Zeroizing<String>> {
        let mut out = Zeroizing::new(Vec::with_capacity(MAX_PLUGIN_LINE_BYTES));
        loop {
            if self.pos >= self.filled {
                self.pos = 0;
                self.filled = 0;
                match self.inner.read(&mut self.buf[..]) {
                    Ok(0) => return Err(Error::Crypto("secure enclave reader failed")),
                    Ok(n) => self.filled = n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return Err(Error::Crypto("secure enclave reader failed")),
                }
            }
            let avail = &self.buf[self.pos..self.filled];
            if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
                if out.len() + nl > MAX_PLUGIN_LINE_BYTES {
                    return Err(Error::Crypto("malformed secure enclave reader response"));
                }
                out.extend_from_slice(&avail[..nl]);
                self.buf[self.pos..self.pos + nl + 1].zeroize();
                self.pos += nl + 1;
                let text = std::str::from_utf8(&out)
                    .map_err(|_| Error::Crypto("malformed secure enclave reader response"))?
                    .to_owned();
                return Ok(Zeroizing::new(text));
            }
            if out.len() + avail.len() > MAX_PLUGIN_LINE_BYTES {
                return Err(Error::Crypto("malformed secure enclave reader response"));
            }
            out.extend_from_slice(avail);
            self.buf[self.pos..self.filled].zeroize();
            self.pos = 0;
            self.filled = 0;
        }
    }
}

fn read_stanza<R: Read>(output: &mut ZeroizingLineReader<R>) -> Result<PluginStanza> {
    let malformed = Error::Crypto("malformed secure enclave reader response");
    let header = output.read_line()?;
    let mut words = header.strip_prefix("-> ").ok_or(malformed)?.split(' ');
    let kind = words
        .next()
        .filter(|kind| !kind.is_empty())
        .ok_or(Error::Crypto("malformed secure enclave reader response"))?
        .to_string();
    let args = words.map(String::from).collect();
    let mut encoded = Zeroizing::new(String::new());
    loop {
        let line = output.read_line()?;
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
            let mut reader = ZeroizingLineReader::new(out.as_slice());
            let (kind, args, decoded) = read_stanza(&mut reader).unwrap();
            assert_eq!(
                (kind.as_str(), args, decoded.as_slice()),
                ("file-key", vec!["7".to_string()], body.as_slice())
            );
        }
    }

    #[test]
    fn truncated_or_unframed_responses_are_rejected() {
        for response in ["", "-> done", "done\n\n", "-> \n\n", "-> file-key 0\nAAAA"] {
            let mut reader = ZeroizingLineReader::new(response.as_bytes());
            assert!(read_stanza(&mut reader).is_err(), "{response:?}");
        }
    }

    #[test]
    fn zeroizing_line_reader_handles_multiblock_lines_and_rejects_oversized_lines() {
        let payload = "A".repeat(ZEROIZING_READER_CHUNK * 2 + 50);
        let input = format!("{payload}\nsecond\n");
        let mut reader = ZeroizingLineReader::new(input.as_bytes());
        assert_eq!(reader.read_line().unwrap().as_str(), payload);
        assert_eq!(reader.read_line().unwrap().as_str(), "second");
        assert!(reader.read_line().is_err());

        let too_long = format!("{}\n", "B".repeat(MAX_PLUGIN_LINE_BYTES + 1));
        let mut long_reader = ZeroizingLineReader::new(too_long.as_bytes());
        assert!(long_reader.read_line().is_err());
    }

    #[test]
    fn unwrap_request_preallocation_never_reallocates_across_body_lengths() {
        let identity = "synthetic-se-identity-00000000000000000000000000000000000000000";
        for body_len in 0..=128 {
            let stanza = Stanza {
                tag: "piv-p256".to_string(),
                args: vec!["tag1".to_string(), "tag2".to_string()],
                body: vec![0x42u8; body_len],
            };
            let b64_len = (stanza.body.len() * 4).div_ceil(3);
            let body_lines_bytes = b64_len + (b64_len / COLUMNS) + 1;
            let arg_bytes: usize = stanza.args.iter().map(String::len).sum();
            let exact_capacity = b"-> done\n\n".len()
                + (18 + identity.len())
                + (22 + 1 + stanza.tag.len() + stanza.args.len() + arg_bytes + body_lines_bytes);
            let mut request = Zeroizing::new(Vec::with_capacity(exact_capacity));
            let initial_ptr = request.as_ptr();
            write_stanza(&mut request, "add-identity", &[identity], &[]);
            let mut args = vec!["0".to_string(), stanza.tag.clone()];
            args.extend(stanza.args.iter().cloned());
            write_stanza(&mut request, "recipient-stanza", &args, &stanza.body);
            write_stanza(&mut request, "done", &[] as &[&str], &[]);
            assert_eq!(request.len(), exact_capacity, "body_len={body_len}");
            assert_eq!(
                request.as_ptr(),
                initial_ptr,
                "reallocated at body_len={body_len}"
            );
        }
    }
}
