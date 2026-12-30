#![forbid(unsafe_code)]

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::thread;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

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

fn request_json(source: &str) -> Vec<u8> {
    let payload = json!({
        "source": source,
        "sha256": sha256_hex(source.as_bytes()),
    });
    serde_json::to_vec(&payload).expect("serialize format request")
}

fn run_pairtern(args: &[&str], stdin_bytes: &[u8], rustfmt_env: Option<Option<&str>>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pairtern"));
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match rustfmt_env {
        None => {}
        Some(None) => {
            cmd.env_remove("PAIRTERN_RUSTFMT");
        }
        Some(Some(val)) => {
            cmd.env("PAIRTERN_RUSTFMT", val);
        }
    }

    let mut child = cmd.spawn().expect("spawn pairtern binary");
    let mut stdin = child.stdin.take().expect("open child stdin");
    let payload = stdin_bytes.to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });

    let output = child.wait_with_output().expect("wait for pairtern binary");
    let _ = writer.join();
    output
}

#[test]
fn verify_format_fixes_source_and_reports_clean_on_formatted_input() {
    let unformatted = "#[test]\nfn   adds_numbers( ){assert_eq!(1+1,2);}\n";
    let output = run_pairtern(&["verify", "format"], &request_json(unformatted), None);
    assert_eq!(
        output.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let first: Value = serde_json::from_slice(&output.stdout).expect("parse fixed JSON");
    let first_obj = first.as_object().expect("JSON object");
    assert_eq!(first_obj.len(), 4);
    assert_eq!(first["status"], "fixed");

    let formatted = first["source"].as_str().expect("formatted source string");
    assert_ne!(formatted, unformatted);
    assert!(formatted.contains("fn adds_numbers()"));
    assert!(formatted.contains("assert_eq!(1 + 1, 2);"));

    let expected_before = sha256_hex(unformatted.as_bytes());
    let expected_after = sha256_hex(formatted.as_bytes());
    assert_eq!(first["before"], expected_before);
    assert_eq!(first["after"], expected_after);
    assert_ne!(expected_before, expected_after);

    let second_output = run_pairtern(&["verify", "format"], &request_json(formatted), None);
    assert_eq!(
        second_output.status.code(),
        Some(0),
        "expected exit 0 on clean input, stderr: {}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    assert!(second_output.stderr.is_empty());

    let second: Value = serde_json::from_slice(&second_output.stdout).expect("parse clean JSON");
    assert_eq!(second["status"], "clean");
    assert_eq!(second["source"], formatted);
    assert_eq!(second["before"], expected_after);
    assert_eq!(second["after"], expected_after);
}

#[test]
fn verify_format_rejects_invalid_inputs_and_usage_with_exit_2() {
    let source = "fn secret_marker_invalid_input() {}\n";
    let valid_hash = sha256_hex(source.as_bytes());

    let bad_hash = serde_json::to_vec(&json!({
        "source": source,
        "sha256": "0".repeat(64),
    }))
    .expect("serialize bad hash");

    let upper_hash = serde_json::to_vec(&json!({
        "source": source,
        "sha256": valid_hash.to_uppercase(),
    }))
    .expect("serialize uppercase hash");

    let extra_field = serde_json::to_vec(&json!({
        "source": source,
        "sha256": valid_hash,
        "path": "tests/other.rs",
    }))
    .expect("serialize extra field");

    let empty_source = request_json("");
    let nul_source = request_json("fn a() {}\0\n");
    let oversized = vec![b' '; 64 * 1024 + 1];

    let invalid_payloads = [
        bad_hash,
        upper_hash,
        extra_field,
        empty_source,
        nul_source,
        oversized,
    ];

    for payload in invalid_payloads {
        let output = run_pairtern(&["verify", "format"], &payload, None);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("secret_marker_invalid_input"));
    }

    for bad_args in [
        &["verify"][..],
        &["verify", "check"][..],
        &["verify", "format", "--x"][..],
    ] {
        let output = run_pairtern(bad_args, b"", None);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn verify_format_rejects_syntax_error_with_exit_1_and_safe_stderr() {
    let broken = "#[test]\nfn broken_syntax( {\n    let secret_marker_syntax_err = 42;\n";
    let output = run_pairtern(&["verify", "format"], &request_json(broken), None);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("secret_marker_syntax_err"));
    assert!(!stderr.contains("broken_syntax"));
}

#[test]
fn verify_format_fails_when_rustfmt_env_is_missing_or_relative() {
    let valid = "#[test]\nfn sample_env_check() {\n    assert_eq!(2 + 2, 4);\n}\n";
    let payload = request_json(valid);

    let missing = run_pairtern(&["verify", "format"], &payload, Some(None));
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(!missing.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&missing.stderr).contains("sample_env_check"));

    let relative = run_pairtern(&["verify", "format"], &payload, Some(Some("rustfmt.exe")));
    assert_eq!(relative.status.code(), Some(1));
    assert!(relative.stdout.is_empty());
    assert!(!relative.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&relative.stderr).contains("sample_env_check"));
}

#[test]
fn help_lists_verify_format_command() {
    let output = run_pairtern(&["--help"], b"", None);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("pairtern verify format"));
}

#[test]
fn verify_format_accepts_either_key_order_with_whitespace() {
    let unformatted = "fn   ordered_keys( ){let x=1+2;}\n";
    let unformatted_hash = sha256_hex(unformatted.as_bytes());
    let unformatted_json = serde_json::to_string(unformatted).expect("serialize source");

    let source_first = format!(
        " \n\t{{\n  \"source\" : {unformatted_json} ,\r\n  \"sha256\" : \"{unformatted_hash}\"\n}} \r\n"
    );
    let first_output = run_pairtern(&["verify", "format"], source_first.as_bytes(), None);
    assert_eq!(
        first_output.status.code(),
        Some(0),
        "expected exit 0 for source-first JSON with whitespace, stderr: {}",
        String::from_utf8_lossy(&first_output.stderr)
    );
    assert!(first_output.stderr.is_empty());

    let first: Value = serde_json::from_slice(&first_output.stdout).expect("parse fixed JSON");
    assert_eq!(first["status"], "fixed");
    let formatted = first["source"].as_str().expect("formatted source");
    let formatted_hash = sha256_hex(formatted.as_bytes());
    assert_eq!(first["before"], unformatted_hash);
    assert_eq!(first["after"], formatted_hash);

    let formatted_json = serde_json::to_string(formatted).expect("serialize formatted source");
    let sha_first = format!(
        "\r\n  {{\t\"sha256\" : \"{formatted_hash}\" ,\n\t\"source\" : {formatted_json}\n  }}\n"
    );
    let second_output = run_pairtern(&["verify", "format"], sha_first.as_bytes(), None);
    assert_eq!(
        second_output.status.code(),
        Some(0),
        "expected exit 0 for sha256-first JSON with whitespace, stderr: {}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    assert!(second_output.stderr.is_empty());

    let second: Value = serde_json::from_slice(&second_output.stdout).expect("parse clean JSON");
    assert_eq!(second["status"], "clean");
    assert_eq!(second["source"], formatted);
    assert_eq!(second["before"], formatted_hash);
    assert_eq!(second["after"], formatted_hash);
}

#[test]
fn verify_format_rejects_positional_array_and_non_object_json_with_exit_2() {
    let source = "fn secret_marker_positional_array() {}\n";
    let valid_hash = sha256_hex(source.as_bytes());

    let positional_array =
        serde_json::to_vec(&json!([source, valid_hash])).expect("serialize positional array");
    let reversed_positional_array = serde_json::to_vec(&json!([valid_hash, source]))
        .expect("serialize reversed positional array");
    let non_object_payloads = [
        positional_array,
        reversed_positional_array,
        b"[]".to_vec(),
        b"null".to_vec(),
        b"true".to_vec(),
        b"42".to_vec(),
        serde_json::to_vec(&json!(source)).expect("serialize string"),
    ];

    for payload in non_object_payloads {
        for rustfmt_env in [None, Some(None)] {
            let output = run_pairtern(&["verify", "format"], &payload, rustfmt_env);
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            assert!(!output.stderr.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stderr.contains("secret_marker_positional_array"));
            assert!(!stderr.contains("PAIRTERN_RUSTFMT"));
        }
    }
}

#[test]
fn verify_format_rejects_duplicate_missing_unknown_and_wrong_type_fields_with_exit_2() {
    let source = "fn secret_marker_schema_check() {}\n";
    let valid_hash = sha256_hex(source.as_bytes());
    let source_json = serde_json::to_string(source).expect("serialize source");

    let invalid_payloads = [
        format!(r#"{{"source":{source_json},"source":{source_json},"sha256":"{valid_hash}"}}"#)
            .into_bytes(),
        format!(r#"{{"source":{source_json},"sha256":"{valid_hash}","sha256":"{valid_hash}"}}"#)
            .into_bytes(),
        format!(
            r#"{{"source":{source_json},"\u0073ource":{source_json},"sha256":"{valid_hash}"}}"#
        )
        .into_bytes(),
        format!(r#"{{"source":{source_json}}}"#).into_bytes(),
        format!(r#"{{"sha256":"{valid_hash}"}}"#).into_bytes(),
        b"{}".to_vec(),
        format!(
            r#"{{"source":{source_json},"sha256":"{valid_hash}","secret_unknown_field":true}}"#
        )
        .into_bytes(),
        serde_json::to_vec(&json!({ "source": 123, "sha256": valid_hash }))
            .expect("serialize int source"),
        serde_json::to_vec(&json!({ "source": Value::Null, "sha256": valid_hash }))
            .expect("serialize null source"),
        serde_json::to_vec(&json!({ "source": [source], "sha256": valid_hash }))
            .expect("serialize array source"),
        serde_json::to_vec(&json!({ "source": { "code": source }, "sha256": valid_hash }))
            .expect("serialize object source"),
        serde_json::to_vec(&json!({ "source": source, "sha256": 123 }))
            .expect("serialize int sha256"),
        serde_json::to_vec(&json!({ "source": source, "sha256": Value::Null }))
            .expect("serialize null sha256"),
        serde_json::to_vec(&json!({ "source": source, "sha256": [valid_hash] }))
            .expect("serialize array sha256"),
        serde_json::to_vec(&json!({ "source": source, "sha256": { "hex": valid_hash } }))
            .expect("serialize object sha256"),
        b"".to_vec(),
        b"  \r\n\t ".to_vec(),
        format!(r#"{{"source":{source_json},"sha256":"{valid_hash}"}} {{}}"#).into_bytes(),
    ];

    for payload in invalid_payloads {
        for rustfmt_env in [None, Some(None)] {
            let output = run_pairtern(&["verify", "format"], &payload, rustfmt_env);
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            assert!(!output.stderr.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stderr.contains("secret_marker_schema_check"));
            assert!(!stderr.contains("secret_unknown_field"));
            assert!(!stderr.contains("PAIRTERN_RUSTFMT"));
        }
    }
}
