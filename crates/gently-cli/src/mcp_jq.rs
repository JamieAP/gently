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
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Native filters with effects outside the filter's output. `env` would expose
/// the process environment (including credentials), `halt` would end the MCP
/// server, and the logging hooks would copy (possibly decrypted) values into
/// process logs. The standard library's `debug`, `stderr` and `halt` reach them
/// through these names, so `STUBS` redefines the hooks; `env` stays undefined.
const WITHHELD_NATIVES: &[&str] = &["env", "halt", "debug_empty", "stderr_empty"];
const STUBS: &str = r#"
    def debug_empty: empty;
    def stderr_empty: empty;
    def halt($exit_code): error("halt is not available");
"#;

const MAX_JQ_PROGRAM_BYTES: usize = 8 * 1024;
const MAX_JQ_NESTING_DEPTH: usize = 64;
const MAX_JQ_OUTPUT_ITEMS: usize = 100_000;
const MAX_JQ_OUTPUT_BYTES: usize = 8 * 1024 * 1024 + 1024;
const JQ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_JQ: usize = 32;

static ACTIVE_JQ_THREADS: AtomicUsize = AtomicUsize::new(0);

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
                }
            }
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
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
    let program = program.to_owned();
    let (tx, rx) = mpsc::sync_channel::<Result<Value>>(1);
    let spawn = std::thread::Builder::new()
        .name("mcp-jq".into())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            let _slot = slot;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                apply_inner(payload, &program, timeout)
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
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            anyhow::bail!("jq evaluation timed out after {}ms", timeout.as_millis())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("jq evaluation aborted abnormally")
        }
    }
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
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let deadline = Instant::now() + timeout;
    for item in filter.id.run((ctx, input)) {
        if Instant::now() >= deadline {
            anyhow::bail!("jq evaluation timed out");
        }
        if out.len() >= MAX_JQ_OUTPUT_ITEMS {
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
        out.push(val_to_json(&value, &mut total_bytes)?);
    }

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
    fn environment_access_is_not_available() {
        for filter in ["env", "$ENV"] {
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
        // Oversized program length and deep nesting.
        assert!(apply(json!(1), Some(&".".repeat(MAX_JQ_PROGRAM_BYTES + 1))).is_err());
        let deep = format!("{}.{}", "(".repeat(80), ")".repeat(80));
        assert!(apply(json!(1), Some(&deep)).is_err());
        // Infinite loop times out without hanging the caller.
        let err = apply_with_timeout(
            json!(1),
            Some("while(true; .) | empty"),
            Duration::from_millis(120),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("timed out"), "{err}");
    }
}
