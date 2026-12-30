use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const RUSTFMT_ENV: &str = "PAIRTERN_RUSTFMT";
const RUSTFMT_ARGS: [&str; 4] = ["--edition", "2024", "--color", "never"];
const MAX_STDIN_BYTES: usize = 64 * 1024;
const MAX_STDOUT_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const RUSTFMT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

struct FormatRequest {
    source: String,
    sha256: String,
}

// Require a named JSON object with exact string fields. Derived Deserialize
// also accepts positional JSON arrays via `visit_seq`.
impl<'de> Deserialize<'de> for FormatRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FormatRequestVisitor;

        impl<'de> Visitor<'de> for FormatRequestVisitor {
            type Value = FormatRequest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with exact `source` and `sha256` string fields")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut source: Option<String> = None;
                let mut sha256: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "source" => {
                            if source.is_some() {
                                return Err(de::Error::duplicate_field("source"));
                            }
                            source = Some(map.next_value()?);
                        }
                        "sha256" => {
                            if sha256.is_some() {
                                return Err(de::Error::duplicate_field("sha256"));
                            }
                            sha256 = Some(map.next_value()?);
                        }
                        unknown => {
                            return Err(de::Error::unknown_field(unknown, &["source", "sha256"]));
                        }
                    }
                }

                let source = source.ok_or_else(|| de::Error::missing_field("source"))?;
                let sha256 = sha256.ok_or_else(|| de::Error::missing_field("sha256"))?;
                Ok(FormatRequest { source, sha256 })
            }
        }

        deserializer.deserialize_map(FormatRequestVisitor)
    }
}

#[derive(Serialize)]
struct FormatResponse {
    status: &'static str,
    source: String,
    before: String,
    after: String,
}

enum FormatError {
    BadInput(&'static str),
    Tool(&'static str),
}

enum PipeError {
    LimitExceeded,
    Io,
}

pub(crate) fn handle_verify_format() -> ExitCode {
    match run_verify_format() {
        Ok(response) => match serde_json::to_string(&response) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(_) => {
                eprintln!("Error: failed to serialize format response.");
                ExitCode::from(1)
            }
        },
        Err(FormatError::BadInput(msg)) => {
            eprintln!("Error: {msg}");
            ExitCode::from(2)
        }
        Err(FormatError::Tool(msg)) => {
            eprintln!("Error: {msg}");
            ExitCode::from(1)
        }
    }
}

fn run_verify_format() -> Result<FormatResponse, FormatError> {
    let raw_stdin = read_bounded_stdin()?;
    let request = parse_request(&raw_stdin)?;
    let rustfmt_path = resolve_rustfmt_path()?;
    let cwd = env::current_dir()
        .map_err(|_| FormatError::Tool("failed to determine current working directory."))?;

    let first_pass = run_rustfmt(&rustfmt_path, &cwd, &request.source)?;
    if first_pass == request.source {
        let digest = request.sha256;
        return Ok(FormatResponse {
            status: "clean",
            source: first_pass,
            before: digest.clone(),
            after: digest,
        });
    }

    let second_pass = run_rustfmt(&rustfmt_path, &cwd, &first_pass)?;
    if second_pass != first_pass {
        return Err(FormatError::Tool(
            "rustfmt output failed fixed-point verification.",
        ));
    }

    let after = sha256_hex(first_pass.as_bytes());
    Ok(FormatResponse {
        status: "fixed",
        source: first_pass,
        before: request.sha256,
        after,
    })
}

fn read_bounded_stdin() -> Result<Vec<u8>, FormatError> {
    let stdin = io::stdin();
    let mut reader = stdin.lock().take((MAX_STDIN_BYTES + 1) as u64);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|_| FormatError::Tool("failed to read stdin."))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err(FormatError::BadInput("stdin exceeds 64 KiB limit."));
    }
    Ok(buf)
}

fn parse_request(raw: &[u8]) -> Result<FormatRequest, FormatError> {
    if raw.is_empty() {
        return Err(FormatError::BadInput("stdin must not be empty."));
    }
    let request: FormatRequest = serde_json::from_slice(raw).map_err(|_| {
        FormatError::BadInput(
            "invalid JSON request; expected object with exact `source` and `sha256` fields.",
        )
    })?;
    if request.source.trim().is_empty() {
        return Err(FormatError::BadInput("`source` must be nonempty."));
    }
    if request.source.as_bytes().contains(&0) {
        return Err(FormatError::BadInput(
            "`source` must not contain NUL bytes.",
        ));
    }
    if !is_lowercase_sha256_hex(&request.sha256) {
        return Err(FormatError::BadInput(
            "`sha256` must be 64 lowercase hexadecimal characters.",
        ));
    }
    if sha256_hex(request.source.as_bytes()) != request.sha256 {
        return Err(FormatError::BadInput(
            "`sha256` does not match exact `source` bytes.",
        ));
    }
    Ok(request)
}

fn resolve_rustfmt_path() -> Result<PathBuf, FormatError> {
    let Some(raw) = env::var_os(RUSTFMT_ENV) else {
        return Err(FormatError::Tool("PAIRTERN_RUSTFMT is not set."));
    };
    if raw.is_empty() {
        return Err(FormatError::Tool("PAIRTERN_RUSTFMT must not be empty."));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(FormatError::Tool(
            "PAIRTERN_RUSTFMT must be an absolute executable path.",
        ));
    }
    let metadata = fs::metadata(&path)
        .map_err(|_| FormatError::Tool("PAIRTERN_RUSTFMT executable is unavailable."))?;
    if !metadata.is_file() {
        return Err(FormatError::Tool(
            "PAIRTERN_RUSTFMT must point to an executable file.",
        ));
    }
    Ok(path)
}

fn run_rustfmt(rustfmt_path: &Path, cwd: &Path, input: &str) -> Result<String, FormatError> {
    let mut child = Command::new(rustfmt_path)
        .args(RUSTFMT_ARGS)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| FormatError::Tool("failed to launch rustfmt."))?;

    let Some(mut child_stdin) = child.stdin.take() else {
        kill_and_reap(&mut child);
        return Err(FormatError::Tool("failed to open rustfmt stdin pipe."));
    };
    let Some(mut child_stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(FormatError::Tool("failed to open rustfmt stdout pipe."));
    };
    let Some(mut child_stderr) = child.stderr.take() else {
        kill_and_reap(&mut child);
        return Err(FormatError::Tool("failed to open rustfmt stderr pipe."));
    };

    let input_bytes = input.as_bytes().to_vec();
    let limit_exceeded = Arc::new(AtomicBool::new(false));
    let stdout_limit = Arc::clone(&limit_exceeded);
    let stderr_limit = Arc::clone(&limit_exceeded);

    let stdin_handle = thread::spawn(move || -> io::Result<()> {
        child_stdin.write_all(&input_bytes)?;
        child_stdin.flush()?;
        Ok(())
    });

    let stdout_handle = thread::spawn(move || -> Result<Vec<u8>, PipeError> {
        let mut output = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match child_stdout.read(&mut chunk) {
                Ok(0) => return Ok(output),
                Ok(n) => {
                    if output.len().saturating_add(n) > MAX_STDOUT_BYTES {
                        stdout_limit.store(true, Ordering::Relaxed);
                        return Err(PipeError::LimitExceeded);
                    }
                    output.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(PipeError::Io),
            }
        }
    });

    let stderr_handle = thread::spawn(move || -> Result<(), PipeError> {
        let mut total: usize = 0;
        let mut chunk = [0u8; 4096];
        loop {
            match child_stderr.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    total = total.saturating_add(n);
                    if total > MAX_STDERR_BYTES {
                        stderr_limit.store(true, Ordering::Relaxed);
                        return Err(PipeError::LimitExceeded);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(PipeError::Io),
            }
        }
    });

    let wait_result = wait_for_child(&mut child, &limit_exceeded);

    let stdin_res = stdin_handle.join();
    let stdout_res = stdout_handle.join();
    let stderr_res = stderr_handle.join();

    let status = wait_result?;

    if matches!(stdout_res, Ok(Err(PipeError::LimitExceeded)))
        || matches!(stderr_res, Ok(Err(PipeError::LimitExceeded)))
    {
        return Err(FormatError::Tool("rustfmt output exceeded safety limit."));
    }
    if !status.success() {
        return Err(FormatError::Tool(
            "rustfmt rejected or failed to format source.",
        ));
    }
    match stdin_res {
        Ok(Ok(())) => {}
        _ => return Err(FormatError::Tool("failed writing source to rustfmt.")),
    }
    match stderr_res {
        Ok(Ok(())) => {}
        _ => return Err(FormatError::Tool("failed reading rustfmt stderr.")),
    }
    let stdout_bytes = match stdout_res {
        Ok(Ok(bytes)) => bytes,
        _ => return Err(FormatError::Tool("failed reading rustfmt stdout.")),
    };

    validate_formatted_output(stdout_bytes)
}

fn wait_for_child(child: &mut Child, limit: &AtomicBool) -> Result<ExitStatus, FormatError> {
    let deadline = Instant::now() + RUSTFMT_TIMEOUT;
    loop {
        if limit.load(Ordering::Relaxed) {
            kill_and_reap(child);
            return Err(FormatError::Tool("rustfmt output exceeded safety limit."));
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(child);
                    return Err(FormatError::Tool("rustfmt timed out."));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(_) => {
                kill_and_reap(child);
                return Err(FormatError::Tool("failed while waiting for rustfmt."));
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn validate_formatted_output(stdout_bytes: Vec<u8>) -> Result<String, FormatError> {
    let formatted = String::from_utf8(stdout_bytes)
        .map_err(|_| FormatError::Tool("rustfmt produced invalid UTF-8 output."))?;
    if formatted.trim().is_empty() {
        return Err(FormatError::Tool("rustfmt produced empty output."));
    }
    if formatted.as_bytes().contains(&0) {
        return Err(FormatError::Tool("rustfmt produced NUL byte in output."));
    }
    Ok(formatted)
}

fn is_lowercase_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(is_lowercase_hex_byte)
}

fn is_lowercase_hex_byte(byte: u8) -> bool {
    byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let digest_bytes: &[u8] = digest.as_ref();
    let mut out = String::with_capacity(digest_bytes.len() * 2);
    for &byte in digest_bytes {
        out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}
