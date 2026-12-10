//! Local jq filtering for MCP tool responses.
//!
//! Filters are evaluated only inside the CLI process, after data has been read
//! from the collector and after optional local raw-value resolution. Nothing
//! about the jq program is sent to the Worker.

use anyhow::{anyhow, Context, Result};
use jaq_core::load::{Arena, File, Loader};
use jaq_core::{data, Compiler, Ctx, Vars};
use jaq_json::{read, write, Val};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

/// Native filters with effects outside the filter's output or host clock/timezone
/// leaks. `env` would expose process environment variables, `halt` would end the
/// MCP server, logging hooks would copy values to stderr, and `now`/`localtime`/
/// `strflocaltime` leak wall-clock time and host timezone.
const WITHHELD_NATIVES: &[&str] = &[
    "env",
    "halt",
    "debug_empty",
    "stderr_empty",
    "now",
    "localtime",
    "strflocaltime",
];
const STUBS: &str = r#"
    def debug_empty: empty;
    def stderr_empty: empty;
    def halt($exit_code): error("halt is not available");
"#;

const MAX_JQ_PROGRAM_BYTES: usize = 8 * 1024;
const MAX_JQ_NESTING_DEPTH: usize = 64;
const MAX_CONSECUTIVE_UNARY_MINUS: usize = 32;
const MAX_RIGHT_ASSOC_OPS: usize = 256;
const MAX_JQ_OUTPUT_ITEMS: usize = 100_000;
const MAX_JQ_OUTPUT_BYTES: usize = 8 * 1024 * 1024 + 1024;
const MAX_JQ_WORKER_INPUT_BYTES: usize = 34 * 1024 * 1024;
const JQ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_JQ: usize = 32;

static ACTIVE_JQ_THREADS: AtomicUsize = AtomicUsize::new(0);
static USE_SUBPROCESS_WORKER: AtomicBool = AtomicBool::new(false);

pub(crate) fn enable_subprocess_worker() {
    USE_SUBPROCESS_WORKER.store(true, Ordering::Release);
}

struct JqSlotGuard;

impl JqSlotGuard {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_JQ_THREADS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_CONCURRENT_JQ {
                return None;
            }
            match ACTIVE_JQ_THREADS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for JqSlotGuard {
    fn drop(&mut self) {
        ACTIVE_JQ_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ZeroizingValue(Value);

impl Drop for ZeroizingValue {
    fn drop(&mut self) {
        crate::local_raw::zeroize_json_value(&mut self.0);
    }
}

struct ZeroizingValueVec(Vec<Value>);

impl Drop for ZeroizingValueVec {
    fn drop(&mut self) {
        for item in &mut self.0 {
            crate::local_raw::zeroize_json_value(item);
        }
    }
}

struct BoundedWriter {
    buf: Zeroizing<Vec<u8>>,
    remaining: usize,
}

impl BoundedWriter {
    fn new(remaining: usize) -> Self {
        Self {
            buf: Zeroizing::new(Vec::new()),
            remaining,
        }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "jq output exceeds size limit",
            ));
        }
        self.buf.extend_from_slice(data);
        self.remaining -= data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_nesting_depth(program: &str, max_depth: usize) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Code(u8),
        String,
    }
    let bytes = program.as_bytes();
    let mut stack: Vec<Mode> = Vec::new();
    let mut bracket_depth = 0usize;
    let mut keyword_depth = 0usize;
    let mut unary_minus_run = 0usize;
    let mut right_assoc_ops = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(stack.last(), Some(Mode::String)) {
            if b == b'\\' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                    bracket_depth += 1;
                    if bracket_depth > max_depth {
                        anyhow::bail!("jq filter nesting exceeds limit");
                    }
                    unary_minus_run = 0;
                    stack.push(Mode::Code(b')'));
                    i += 2;
                    continue;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                stack.pop();
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            // `jaq-core` continues `#` comments onto the next line whenever the
            // line immediately before `\n` (ignoring `\r`) ends in an odd
            // number of consecutive backslashes.
            let mut line_start = i + 1;
            loop {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                let mut end = i;
                if end > line_start && bytes[end - 1] == b'\r' {
                    end -= 1;
                }
                let mut backslashes = 0usize;
                let mut j = end;
                while j > line_start && bytes[j - 1] == b'\\' {
                    backslashes += 1;
                    j -= 1;
                }
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                    if backslashes % 2 == 1 {
                        line_start = i;
                        continue;
                    }
                }
                break;
            }
            continue;
        }
        let ch = program[i..].chars().next().expect("valid UTF-8");
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if b == b'-' {
            unary_minus_run += 1;
            if unary_minus_run > MAX_CONSECUTIVE_UNARY_MINUS {
                anyhow::bail!("jq filter nesting exceeds limit");
            }
            i += 1;
            continue;
        }
        unary_minus_run = 0;
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let preceded_by_sigil = start > 0 && matches!(bytes[start - 1], b'.' | b'$' | b'@');
            let mut look = i;
            while look < bytes.len() {
                let next_ch = program[look..].chars().next().expect("valid UTF-8");
                if !next_ch.is_whitespace() {
                    break;
                }
                look += next_ch.len_utf8();
            }
            let followed_by_colon = look < bytes.len() && bytes[look] == b':';
            if !preceded_by_sigil && !followed_by_colon {
                if &bytes[start..i] == b"as" {
                    right_assoc_ops += 1;
                    if right_assoc_ops > MAX_RIGHT_ASSOC_OPS {
                        anyhow::bail!("jq filter nesting exceeds limit");
                    }
                } else if matches!(
                    &bytes[start..i],
                    b"try" | b"if" | b"def" | b"label" | b"reduce" | b"foreach"
                ) {
                    keyword_depth += 1;
                    if keyword_depth > max_depth {
                        anyhow::bail!("jq filter nesting exceeds limit");
                    }
                }
            }
            continue;
        }
        match b {
            b'"' => stack.push(Mode::String),
            b'(' => {
                bracket_depth += 1;
                if bracket_depth > max_depth {
                    anyhow::bail!("jq filter nesting exceeds limit");
                }
                stack.push(Mode::Code(b')'));
            }
            b'[' => {
                bracket_depth += 1;
                if bracket_depth > max_depth {
                    anyhow::bail!("jq filter nesting exceeds limit");
                }
                stack.push(Mode::Code(b']'));
            }
            b'{' => {
                bracket_depth += 1;
                if bracket_depth > max_depth {
                    anyhow::bail!("jq filter nesting exceeds limit");
                }
                stack.push(Mode::Code(b'}'));
            }
            b')' | b']' | b'}' => {
                if matches!(stack.last(), Some(Mode::Code(expected)) if *expected == b) {
                    stack.pop();
                    bracket_depth = bracket_depth.saturating_sub(1);
                } else {
                    anyhow::bail!("jq filter has mismatched delimiter");
                }
            }
            b'|' => {
                right_assoc_ops += 1;
                if right_assoc_ops > MAX_RIGHT_ASSOC_OPS {
                    anyhow::bail!("jq filter nesting exceeds limit");
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    i += 2;
                    continue;
                }
            }
            b'=' => {
                let comparison = (i > 0 && matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>'))
                    || bytes.get(i + 1) == Some(&b'=');
                if !comparison {
                    right_assoc_ops += 1;
                    if right_assoc_ops > MAX_RIGHT_ASSOC_OPS {
                        anyhow::bail!("jq filter nesting exceeds limit");
                    }
                }
            }
            _ => {}
        }
        i += ch.len_utf8();
    }
    Ok(())
}

pub fn apply(payload: Value, jq: Option<&str>) -> Result<Value> {
    apply_with_timeout(payload, jq, JQ_TIMEOUT)
}

pub(crate) fn apply_with_timeout(
    payload: Value,
    jq: Option<&str>,
    timeout: Duration,
) -> Result<Value> {
    let Some(program) = jq.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(payload);
    };
    if program.len() > MAX_JQ_PROGRAM_BYTES {
        let _guard = ZeroizingValue(payload);
        anyhow::bail!("jq filter exceeds {} byte limit", MAX_JQ_PROGRAM_BYTES);
    }
    if let Err(err) = check_nesting_depth(program, MAX_JQ_NESTING_DEPTH) {
        let _guard = ZeroizingValue(payload);
        return Err(err);
    }
    let Some(slot) = JqSlotGuard::try_acquire() else {
        let _guard = ZeroizingValue(payload);
        anyhow::bail!("too many concurrent jq evaluations");
    };
    if USE_SUBPROCESS_WORKER.load(Ordering::Acquire) {
        let _slot = slot;
        let exe = std::env::current_exe().context("locating gently binary for jq worker")?;
        return apply_via_worker_exe(&exe, payload, program, timeout);
    }
    let program = program.to_owned();
    let (tx, rx) = mpsc::sync_channel::<Result<ZeroizingValue>>(1);
    let spawn = std::thread::Builder::new()
        .name("mcp-jq".into())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            let _slot = slot;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                apply_inner(payload, &program, timeout).map(ZeroizingValue)
            }));
            let outcome = match result {
                Ok(res) => res,
                Err(_) => Err(anyhow!("jq evaluation panicked or exceeded limits")),
            };
            let _ = tx.send(outcome);
        });
    if let Err(err) = spawn {
        anyhow::bail!("failed to evaluate jq filter: {err}");
    }
    match rx.recv_timeout(timeout) {
        Ok(res) => res.map(|mut wrapper| std::mem::replace(&mut wrapper.0, Value::Null)),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            anyhow::bail!("jq evaluation timed out after {}ms", timeout.as_millis())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("jq evaluation aborted abnormally")
        }
    }
}

fn write_worker_error(msg: &str) {
    let clean = crate::terminal::sanitize_terminal_text(msg);
    let mut end = clean.len().min(2048);
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    let _ = writeln!(io::stderr(), "{}", &clean[..end]);
}

pub(crate) fn run_worker_stdio() -> i32 {
    let mut raw = Zeroizing::new(Vec::new());
    if io::stdin()
        .take((MAX_JQ_WORKER_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        write_worker_error("failed to read jq worker input");
        return 2;
    }
    if raw.len() > MAX_JQ_WORKER_INPUT_BYTES || raw.len() < 4 {
        write_worker_error("jq worker input exceeds limit or is truncated");
        return 2;
    }
    let prog_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if prog_len > MAX_JQ_PROGRAM_BYTES || raw.len() < 4 + prog_len {
        write_worker_error("jq filter header is invalid");
        return 2;
    }
    let Ok(program) = std::str::from_utf8(&raw[4..4 + prog_len]) else {
        write_worker_error("jq filter is not valid UTF-8");
        return 2;
    };
    let program = program.to_owned();
    let payload = match crate::json_fidelity::parse_bytes(&raw[4 + prog_len..]) {
        Ok(v) => v,
        Err(_) => {
            write_worker_error("invalid JSON payload for jq worker");
            return 2;
        }
    };
    raw.zeroize();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        apply_inner(payload, &program, JQ_TIMEOUT)
    }));
    match result {
        Ok(Ok(val)) => {
            let mut guard = ZeroizingValue(val);
            let mut out = BoundedWriter::new(MAX_JQ_OUTPUT_BYTES);
            if serde_json::to_writer(&mut out, &guard.0).is_err() {
                write_worker_error("jq output exceeds size limit");
                return 2;
            }
            crate::local_raw::zeroize_json_value(&mut guard.0);
            if io::stdout().write_all(&out.buf).is_err() || io::stdout().flush().is_err() {
                return 2;
            }
            0
        }
        Ok(Err(err)) => {
            write_worker_error(&err.to_string());
            2
        }
        Err(_) => {
            write_worker_error("jq evaluation panicked or exceeded limits");
            2
        }
    }
}

fn apply_via_worker_exe(
    exe: &std::path::Path,
    payload: Value,
    program: &str,
    timeout: Duration,
) -> Result<Value> {
    let mut payload_guard = ZeroizingValue(payload);
    let mut frame = Zeroizing::new(Vec::new());
    let prog_bytes = program.as_bytes();
    let prog_len = u32::try_from(prog_bytes.len()).context("jq program too large")?;
    frame.extend_from_slice(&prog_len.to_be_bytes());
    frame.extend_from_slice(prog_bytes);
    {
        let mut writer = BoundedWriter::new(MAX_JQ_WORKER_INPUT_BYTES.saturating_sub(frame.len()));
        if let Err(err) = serde_json::to_writer(&mut writer, &payload_guard.0) {
            if err.is_io() {
                anyhow::bail!(
                    "payload exceeds jq worker input limit ({MAX_JQ_WORKER_INPUT_BYTES} bytes)"
                );
            }
            return Err(err).context("encoding MCP payload for jq worker");
        }
        frame.extend_from_slice(&writer.buf);
    }
    crate::local_raw::zeroize_json_value(&mut payload_guard.0);

    let mut cmd = Command::new(exe);
    cmd.arg("__internal-jq-worker")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            let zero = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &zero);
            #[cfg(target_os = "linux")]
            {
                let as_limit = libc::rlimit {
                    rlim_cur: 512 * 1024 * 1024,
                    rlim_max: 512 * 1024 * 1024,
                };
                libc::setrlimit(libc::RLIMIT_AS, &as_limit);
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("spawning jq worker subprocess")?;
    let mut child_stdin = child.stdin.take().context("taking jq worker stdin")?;
    let mut child_stdout = child.stdout.take().context("taking jq worker stdout")?;
    let child_stderr = child.stderr.take().context("taking jq worker stderr")?;

    let writer = std::thread::spawn(move || {
        let _ = child_stdin.write_all(&frame);
        drop(child_stdin);
    });
    let overflow = Arc::new(AtomicBool::new(false));
    let overflow_reader = Arc::clone(&overflow);
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Zeroizing::new(Vec::new());
        let mut chunk = Zeroizing::new([0u8; 8192]);
        loop {
            match child_stdout.read(&mut *chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > MAX_JQ_OUTPUT_BYTES {
                        overflow_reader.store(true, Ordering::Release);
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stderr.take(4096).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let mut step_ms = 2u64;
    let status = loop {
        if overflow.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            anyhow::bail!("jq output exceeds {MAX_JQ_OUTPUT_BYTES} byte limit");
        }
        if let Some(status) = child.try_wait().context("waiting on jq worker")? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            anyhow::bail!("jq evaluation timed out after {}ms", timeout.as_millis());
        }
        let wait = Duration::from_millis(step_ms).min(deadline.saturating_duration_since(now));
        std::thread::sleep(wait);
        step_ms = (step_ms * 2).min(10);
    };

    let _ = writer.join();
    let stdout_buf = stdout_reader
        .join()
        .map_err(|_| anyhow!("jq worker stdout thread panicked"))?;
    let stderr_bytes = stderr_reader
        .join()
        .map_err(|_| anyhow!("jq worker stderr thread panicked"))?;

    if overflow.load(Ordering::Acquire) {
        anyhow::bail!("jq output exceeds {MAX_JQ_OUTPUT_BYTES} byte limit");
    }
    if status.success() {
        return crate::json_fidelity::parse_bytes(&stdout_buf).context("parsing jq JSON output");
    }
    let err_text = crate::terminal::sanitize_terminal_text(&String::from_utf8_lossy(&stderr_bytes));
    let trimmed = err_text.trim();
    if !trimmed.is_empty() {
        anyhow::bail!("{trimmed}");
    }
    anyhow::bail!("jq evaluation aborted or exceeded limits");
}

fn apply_inner(payload: Value, program: &str, timeout: Duration) -> Result<Value> {
    let mut payload_guard = ZeroizingValue(payload);
    let mut input_json = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *input_json, &payload_guard.0)
        .context("encoding MCP payload for jq")?;
    crate::local_raw::zeroize_json_value(&mut payload_guard.0);
    let input = read::parse_single(&input_json).context("parsing MCP payload for jq")?;
    let program = File {
        code: program,
        path: (),
    };

    let stubs = jaq_core::load::parse(STUBS, |p| p.defs()).expect("valid jq defs");
    let defs = jaq_core::defs()
        .chain(stubs)
        .chain(jaq_std::defs())
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(jaq_std::base_funs().filter(|(name, ..)| !WITHHELD_NATIVES.contains(name)))
        .chain(jaq_std::extra_funs().filter(|(name, ..)| !WITHHELD_NATIVES.contains(name)))
        .chain(jaq_json::funs());
    let loader = Loader::new(defs);
    let arena = Arena::default();
    let modules = loader
        .load(&arena, program)
        .map_err(|e| anyhow!("jq parse failed: {e:?}"))?;
    jaq_core::load::import(&modules, |_| Err("jq imports are not allowed".to_owned()))
        .map_err(|_| anyhow!("jq imports are not allowed"))?;
    let filter = Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|e| anyhow!("jq compile failed: {e:?}"))?;

    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));
    let mut out = ZeroizingValueVec(Vec::new());
    let mut total_bytes = 0usize;
    let deadline = Instant::now() + timeout;
    for item in filter.id.run((ctx, input)) {
        if Instant::now() >= deadline {
            anyhow::bail!("jq evaluation timed out");
        }
        if out.0.len() >= MAX_JQ_OUTPUT_ITEMS {
            anyhow::bail!("jq output exceeds {MAX_JQ_OUTPUT_ITEMS} items limit");
        }
        let value = match item {
            Ok(v) => v,
            Err(exn) => match exn.get_err() {
                Ok(err) => return Err(anyhow!("jq execution failed: {err}")),
                Err(exn) => match exn.get_halt() {
                    Ok(_) => return Err(anyhow!("jq execution failed: halt is not available")),
                    Err(_) => return Err(anyhow!("jq execution failed: unhandled control flow")),
                },
            },
        };
        out.0.push(val_to_json(&value, &mut total_bytes)?);
    }

    let mut out = std::mem::take(&mut out.0);
    Ok(match out.len() {
        0 => Value::Array(Vec::new()),
        1 => out.remove(0),
        _ => Value::Array(out),
    })
}

fn val_to_json(value: &Val, total_bytes: &mut usize) -> Result<Value> {
    let remaining = MAX_JQ_OUTPUT_BYTES.saturating_sub(*total_bytes);
    let mut writer = BoundedWriter::new(remaining);
    write::write(&mut writer, &write::Pp::default(), 0, value)
        .map_err(|_| anyhow!("jq output exceeds {MAX_JQ_OUTPUT_BYTES} byte limit"))?;
    *total_bytes = total_bytes.saturating_add(writer.buf.len());
    crate::json_fidelity::parse_bytes(&writer.buf).context("parsing jq JSON output")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_payload() {
        let out = apply(
            json!([
                {"trace_id": "a", "span_count": 1},
                {"trace_id": "b", "span_count": 2}
            ]),
            Some("map({id: .trace_id})"),
        )
        .unwrap();

        assert_eq!(out, json!([{"id": "a"}, {"id": "b"}]));
    }

    #[test]
    fn filters_preserve_literal_transport_marker_objects() {
        let payload = json!({"nested": [
            {"$serde_json::private::Number": "ordinary data"},
            {"$serde_json::private::RawValue": "ordinary data"}
        ]});
        assert_eq!(apply(payload.clone(), Some(".")).unwrap(), payload);
    }

    #[test]
    fn multi_output_becomes_array() {
        let out = apply(
            json!([{"trace_id": "a"}, {"trace_id": "b"}]),
            Some(".[].trace_id"),
        )
        .unwrap();

        assert_eq!(out, json!(["a", "b"]));
    }

    #[test]
    fn keys_filter_is_available() {
        let out = apply(json!({"b": 2, "a": 1}), Some("keys")).unwrap();

        assert_eq!(out, json!(["a", "b"]));
    }

    #[test]
    fn standard_library_filters_are_available() {
        let rows = json!([
            {"harness": "codex", "span_count": 3},
            {"harness": "claude-code", "span_count": 1},
            {"harness": "codex", "span_count": 2}
        ]);
        for (filter, expected) in [
            ("type", json!("array")),
            ("map(.harness) | unique", json!(["claude-code", "codex"])),
            ("map(.span_count) | add", json!(6)),
            ("map(.span_count) | min", json!(1)),
            ("max_by(.span_count).span_count", json!(3)),
            (
                "map(select(.harness | test(\"^claude\"))) | length",
                json!(1),
            ),
            ("group_by(.harness) | map(length)", json!([1, 2])),
            ("null", json!(null)),
        ] {
            assert_eq!(
                apply(rows.clone(), Some(filter)).unwrap(),
                expected,
                "{filter}"
            );
        }
    }

    #[test]
    fn environment_and_clock_access_are_not_available() {
        for filter in [
            "env",
            "$ENV",
            "now",
            "localtime",
            "1 | strflocaltime(\"%Y\")",
        ] {
            let err = apply(json!({}), Some(filter)).unwrap_err().to_string();

            assert!(err.contains("jq compile failed"), "{filter}: {err}");
        }
    }

    #[test]
    fn effectful_filters_are_inert() {
        assert_eq!(apply(json!(1), Some("debug")).unwrap(), json!(1));
        assert_eq!(apply(json!(1), Some("stderr")).unwrap(), json!(1));
        for filter in ["halt", "halt_error", "halt_error(0)"] {
            let err = apply(json!(1), Some(filter)).unwrap_err().to_string();

            assert!(err.contains("jq execution failed"), "{filter}: {err}");
        }
    }

    #[test]
    fn imports_are_rejected_without_panicking() {
        let err = apply(json!({}), Some(r#"import "x" as $a; $a"#))
            .unwrap_err()
            .to_string();
        assert!(err.contains("jq imports are not allowed"), "{err}");
    }

    #[test]
    fn resource_bombs_and_infinite_loops_fail_cleanly() {
        // String repeat overflow (panics in jaq-json without aborting MCP process).
        assert!(apply(json!(1), Some(r#""aa" * 5000000000000000000"#)).is_err());
        // DAG memory bomb hits bounded writer limit.
        assert!(apply(json!(1), Some("reduce range(30) as $_ (.; [., .])")).is_err());
        // Item count limit.
        assert!(apply(json!(1), Some("range(0; 150000)")).is_err());
        // Oversized program length and deep nesting (brackets, continued comments,
        // unary minus runs, and recursive keywords).
        assert!(apply(json!(1), Some(&".".repeat(MAX_JQ_PROGRAM_BYTES + 1))).is_err());
        let deep = format!("{}.{}", "(".repeat(80), ")".repeat(80));
        assert!(apply(json!(1), Some(&deep)).is_err());
        let comment_bypass = format!("# \\\n\"\n{}.{}", "(".repeat(80), ")".repeat(80));
        assert!(apply(json!(1), Some(&comment_bypass)).is_err());
        let unary_bomb = format!("{}1", "-".repeat(100));
        assert!(apply(json!(1), Some(&unary_bomb)).is_err());
        let keyword_bomb = format!("{}.", "try ".repeat(80));
        assert!(apply(json!(1), Some(&keyword_bomb)).is_err());
        // Mismatched delimiter before string interpolation must fail closed, not desync.
        let interp_mismatch = format!("\"\\([)\"{}.{}", "(".repeat(80), ")".repeat(80));
        assert!(apply(json!(1), Some(&interp_mismatch)).is_err());
        // Unicode whitespace between unary minuses must not reset unary_minus_run.
        let unicode_unary = format!("{}1", "-\u{00a0}".repeat(80));
        assert!(apply(json!(1), Some(&unicode_unary)).is_err());
        // Right-associative operator chains (`|`, `as`, `=`) are bounded.
        let pipe_chain = format!(".{}", "|.".repeat(300));
        assert!(apply(json!(1), Some(&pipe_chain)).is_err());
        let as_chain = format!("{} .", ". as $x | ".repeat(300));
        assert!(apply(json!(1), Some(&as_chain)).is_err());
        // Valid >16 MiB (20 MiB) payload succeeds through the subprocess worker input limit.
        // Use extra headroom under parallel CI contention for debug-build JSON handling;
        // production `apply()` still enforces `JQ_TIMEOUT` (5s).
        let large_text = "x".repeat(20 * 1024 * 1024);
        assert_eq!(
            apply_with_timeout(
                json!({"big": large_text}),
                Some("keys"),
                Duration::from_secs(20),
            )
            .unwrap(),
            json!(["big"])
        );
        // Legitimate object keys / field names matching keywords remain allowed.
        assert_eq!(apply(json!({"try": 1}), Some(".try")).unwrap(), json!(1));
        // Yielding generator stops at timeout or item limit cleanly.
        let err = apply_with_timeout(
            json!(1),
            Some("range(0; 1000000000)"),
            Duration::from_millis(80),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("timed out") || err.contains("items limit"),
            "{err}"
        );
    }
}
