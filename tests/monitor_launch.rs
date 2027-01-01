#![cfg(windows)]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use pairtern::monitor_launch::{
    LaunchCommand, LaunchOutcome, discover_trusted_edge_with_env, launch_monitor_browser,
    launch_monitor_browser_with_deps, validate_loopback_monitor_url,
};
use pairtern::monitor_web::{
    MonitorServerConfig, MonitorStoreMode, start_monitor_web_routed_with_deps,
};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..512 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("pairtern-mon-launch-{label}-{pid}-{n}"));
            if fs::create_dir(&dir).is_ok() {
                return Self(dir);
            }
        }
        panic!("failed to create temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_fake_edge(base: &Path) -> PathBuf {
    let exe = base
        .join("Microsoft")
        .join("Edge")
        .join("Application")
        .join("msedge.exe");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"fake-edge-binary").unwrap();
    exe
}

fn create_fake_rundll32(sysroot: &Path) -> PathBuf {
    let exe = sysroot.join("System32").join("rundll32.exe");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"fake-rundll32-binary").unwrap();
    exe
}

#[test]
fn p2_10_edge_discovery_priority_and_reparse_rejection() {
    let fx = ScopedDir::new("edge-prio");
    let pf86 = fx.path().join("Program Files (x86)");
    let pf = fx.path().join("Program Files");
    let local = fx.path().join("LocalAppData");
    let sysroot = fx.path().join("Windows");
    fs::create_dir_all(&pf86).unwrap();
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&local).unwrap();
    let _ = create_fake_rundll32(&sysroot);

    let edge_pf86 = create_fake_edge(&pf86);
    let edge_pf = create_fake_edge(&pf);
    let edge_local = create_fake_edge(&local);

    let make_env = |use_86: bool, use_pf: bool, use_local: bool| {
        let mut map = BTreeMap::<String, OsString>::new();
        if use_86 {
            map.insert("ProgramFiles(x86)".into(), pf86.as_os_str().to_os_string());
        }
        if use_pf {
            map.insert("ProgramFiles".into(), pf.as_os_str().to_os_string());
        }
        if use_local {
            map.insert("LOCALAPPDATA".into(), local.as_os_str().to_os_string());
        }
        map.insert("SYSTEMROOT".into(), sysroot.as_os_str().to_os_string());
        map
    };

    // Priority 1: ProgramFiles(x86)
    let env_all = make_env(true, true, true);
    let found1 = discover_trusted_edge_with_env(|k| env_all.get(k).cloned()).unwrap();
    assert_eq!(found1, edge_pf86);

    // Priority 2: ProgramFiles when ProgramFiles(x86) missing
    let env_pf = make_env(false, true, true);
    let found2 = discover_trusted_edge_with_env(|k| env_pf.get(k).cloned()).unwrap();
    assert_eq!(found2, edge_pf);

    // Priority 3: LOCALAPPDATA when both ProgramFiles missing
    let env_local = make_env(false, false, true);
    let found3 = discover_trusted_edge_with_env(|k| env_local.get(k).cloned()).unwrap();
    assert_eq!(found3, edge_local);

    // Launch with valid Edge invokes exact executable and separate `--app=<url>` arg.
    let url = "http://127.0.0.1:41234/";
    let mut captured: Vec<LaunchCommand> = Vec::new();
    let outcome = launch_monitor_browser_with_deps(
        url,
        None,
        |k| env_all.get(k).cloned(),
        |cmd| {
            captured.push(cmd.clone());
            Ok(())
        },
    );
    assert_eq!(
        outcome,
        LaunchOutcome::EdgeApp {
            executable: edge_pf86.clone()
        }
    );
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].executable, edge_pf86);
    assert_eq!(captured[0].args, vec![format!("--app={url}")]);

    // Reparse/junction in ProgramFiles(x86) must be skipped/rejected in favor of trusted ProgramFiles.
    let junc_root = fx.path().join("junc-pf86");
    let junc_edge_dir = junc_root.join("Microsoft").join("Edge");
    fs::create_dir_all(junc_edge_dir.parent().unwrap()).unwrap();
    let real_edge_dir = pf.join("Microsoft").join("Edge");
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            junc_edge_dir.to_str().unwrap(),
            real_edge_dir.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(mk.success(), "mklink /J must succeed");

    let mut env_junc = BTreeMap::<String, OsString>::new();
    env_junc.insert(
        "ProgramFiles(x86)".into(),
        junc_root.as_os_str().to_os_string(),
    );
    env_junc.insert("ProgramFiles".into(), pf.as_os_str().to_os_string());
    let found_after_junc = discover_trusted_edge_with_env(|k| env_junc.get(k).cloned()).unwrap();
    assert_eq!(
        found_after_junc, edge_pf,
        "junction Edge candidate must be rejected"
    );

    let _ = fs::remove_dir(&junc_edge_dir);
}

#[test]
fn p2_10_fallback_chain_edge_missing_edge_fail_and_all_fail_manual_cli_guidance() {
    let fx = ScopedDir::new("fallback");
    let pf86 = fx.path().join("PF86");
    let sysroot = fx.path().join("WinDir");
    let store = fx.path().join("My Private Store");
    fs::create_dir_all(&pf86).unwrap();
    fs::create_dir_all(&store).unwrap();
    let rundll32 = create_fake_rundll32(&sysroot);

    let url = "http://127.0.0.1:45678/";

    // 1. Edge missing -> falls back to trusted system default browser launcher with loopback URL.
    let mut env_no_edge = BTreeMap::<String, OsString>::new();
    env_no_edge.insert("ProgramFiles(x86)".into(), pf86.as_os_str().to_os_string());
    env_no_edge.insert("SYSTEMROOT".into(), sysroot.as_os_str().to_os_string());

    let mut calls = Vec::new();
    let out_missing = launch_monitor_browser_with_deps(
        url,
        Some(&store),
        |k| env_no_edge.get(k).cloned(),
        |cmd| {
            calls.push(cmd.clone());
            Ok(())
        },
    );
    assert_eq!(
        out_missing,
        LaunchOutcome::DefaultBrowserFallback {
            edge_reason: "edge_not_found",
            executable: rundll32.clone(),
        }
    );
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].executable, rundll32);
    assert_eq!(
        calls[0].args,
        vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()]
    );

    // 2. Edge present but spawn fails -> falls back to default browser.
    let edge_exe = create_fake_edge(&pf86);
    let mut calls_fail = Vec::new();
    let out_edge_fail = launch_monitor_browser_with_deps(
        url,
        Some(&store),
        |k| env_no_edge.get(k).cloned(),
        |cmd| {
            calls_fail.push(cmd.clone());
            if cmd.executable == edge_exe {
                Err("spawn_failed")
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(
        out_edge_fail,
        LaunchOutcome::DefaultBrowserFallback {
            edge_reason: "spawn_failed",
            executable: rundll32.clone(),
        }
    );
    assert_eq!(calls_fail.len(), 2);

    // 3. Both Edge and default browser fail -> ManualFallback with exact URL & CLI fallback.
    let out_all_fail = launch_monitor_browser_with_deps(
        url,
        Some(&store),
        |k| env_no_edge.get(k).cloned(),
        |_cmd| Err("spawn_failed"),
    );
    match out_all_fail {
        LaunchOutcome::ManualFallback {
            edge_reason,
            fallback_reason,
            message,
        } => {
            assert_eq!(edge_reason, "spawn_failed");
            assert_eq!(fallback_reason, "spawn_failed");
            assert!(message.contains(url));
            assert!(message.contains("monitor --cli"));
            assert!(message.contains(store.to_str().unwrap()));
        }
        other => panic!("expected ManualFallback, got {other:?}"),
    }

    // 4. Non-loopback or malformed URLs are rejected before spawning anything.
    for bad_url in [
        "http://example.com/",
        "https://127.0.0.1:45678/",
        "http://localhost:45678/",
        "http://127.0.0.1:0/",
        "http://127.0.0.1:99999/",
        "http://127.0.0.1:45678/evil",
        "file:///C:/Windows/win.ini",
    ] {
        assert!(
            validate_loopback_monitor_url(bad_url).is_err(),
            "must reject {bad_url}"
        );
        let mut spawn_count = 0usize;
        let out_bad = launch_monitor_browser_with_deps(
            bad_url,
            None,
            |k| env_no_edge.get(k).cloned(),
            |_cmd| {
                spawn_count += 1;
                Ok(())
            },
        );
        assert!(matches!(out_bad, LaunchOutcome::ManualFallback { .. }));
        assert_eq!(spawn_count, 0);
    }
}

#[test]
fn p2_09_open_monitor_example_cmd_template_has_quoted_paths_and_no_personal_leaks() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cmd_path = manifest_dir.join("Open-Monitor.example.cmd");
    let bytes = fs::read(&cmd_path).expect("Open-Monitor.example.cmd must exist");
    assert!(!bytes.is_empty());
    assert!(!bytes.contains(&0));
    let text = String::from_utf8(bytes).expect("valid UTF-8");

    assert!(text.contains("@echo off"));
    assert!(text.contains("PAIRTERN_EXE="));
    assert!(text.contains("PAIRTERN_STORE_ROOT="));
    assert!(text.contains("\"%PAIRTERN_EXE%\""));
    assert!(text.contains("--store-root \"%PAIRTERN_STORE_ROOT%\" monitor"));
    assert!(text.contains("start \"\""));
    assert!(!text.to_ascii_lowercase().contains("pause"));

    // Must not leak any personal local paths into the repository.
    for forbidden in [
        "John Tan",
        "Dev-Env",
        "personal-ai-workspace",
        "C:\\Users\\John",
    ] {
        assert!(
            !text.contains(forbidden),
            "template must not contain personal path fragment '{forbidden}'"
        );
    }
}

#[test]
fn r1_production_launcher_compiles_and_no_open_performs_zero_launches() {
    // Verify the production launcher entrypoint compiles with the exact expected signature.
    let prod_launcher: fn(&str, Option<&Path>) -> LaunchOutcome = launch_monitor_browser;

    // A non-loopback URL is rejected before querying any real environment or spawning any process.
    let invalid_outcome = prod_launcher("http://example.com/", None);
    match invalid_outcome {
        LaunchOutcome::ManualFallback {
            edge_reason,
            fallback_reason,
            message,
        } => {
            assert_eq!(edge_reason, "invalid_loopback_url");
            assert_eq!(fallback_reason, "invalid_loopback_url");
            assert!(message.contains("pairtern monitor --cli"));
        }
        other => panic!("expected ManualFallback for invalid URL, got {other:?}"),
    }

    // Controlled synthetic environment for routed startup regression (zero real user config access).
    let fx = ScopedDir::new("r1-routed");
    let cwd = fx.path().join("cwd");
    let home = fx.path().join("home");
    let pf86 = fx.path().join("PF86");
    let sysroot = fx.path().join("SysRoot");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&pf86).unwrap();
    let edge_exe = create_fake_edge(&pf86);
    let rundll32_exe = create_fake_rundll32(&sysroot);

    // 1. `--no-open` starts the loopback server and performs ZERO browser launches.
    let mut no_open_launches = 0usize;
    let mut printed_url = String::new();
    let (handle_no_open, outcome_no_open) = start_monitor_web_routed_with_deps(
        &["--no-open"],
        None,
        &cwd,
        Some(home.clone()),
        MonitorServerConfig::default(),
        |u| printed_url = u.to_string(),
        |_u, _root| {
            no_open_launches += 1;
            panic!("--no-open must never invoke browser launcher");
        },
    )
    .expect("--no-open startup must succeed");
    assert!(validate_loopback_monitor_url(&printed_url).is_ok());
    assert!(outcome_no_open.is_none());
    assert_eq!(no_open_launches, 0);
    handle_no_open.shutdown();
    handle_no_open.join();

    // 2. Bare `monitor` routes through launcher stub: Edge priority -> missing/fail fallback -> all fail.
    let mut env_full = BTreeMap::<String, OsString>::new();
    env_full.insert("ProgramFiles(x86)".into(), pf86.as_os_str().to_os_string());
    env_full.insert("SYSTEMROOT".into(), sysroot.as_os_str().to_os_string());

    let (h_edge, out_edge) = start_monitor_web_routed_with_deps(
        &[],
        None,
        &cwd,
        Some(home.clone()),
        MonitorServerConfig::default(),
        |_| {},
        |u, root| {
            launch_monitor_browser_with_deps(u, root, |k| env_full.get(k).cloned(), |_cmd| Ok(()))
        },
    )
    .expect("bare monitor with Edge stub");
    assert_eq!(
        out_edge,
        Some(LaunchOutcome::EdgeApp {
            executable: edge_exe.clone()
        })
    );
    h_edge.shutdown();
    h_edge.join();

    let (h_fb, out_fb) = start_monitor_web_routed_with_deps(
        &[],
        None,
        &cwd,
        Some(home.clone()),
        MonitorServerConfig::default(),
        |_| {},
        |u, root| {
            launch_monitor_browser_with_deps(
                u,
                root,
                |k| env_full.get(k).cloned(),
                |cmd| {
                    if cmd.executable == edge_exe {
                        Err("spawn_failed")
                    } else {
                        Ok(())
                    }
                },
            )
        },
    )
    .expect("bare monitor with fallback stub");
    assert_eq!(
        out_fb,
        Some(LaunchOutcome::DefaultBrowserFallback {
            edge_reason: "spawn_failed",
            executable: rundll32_exe,
        })
    );
    h_fb.shutdown();
    h_fb.join();

    let (h_manual, out_manual) = start_monitor_web_routed_with_deps(
        &[],
        Some(&cwd),
        &cwd,
        Some(home),
        MonitorServerConfig::default(),
        |_| {},
        |u, root| {
            launch_monitor_browser_with_deps(
                u,
                root,
                |k| env_full.get(k).cloned(),
                |_cmd| Err("spawn_failed"),
            )
        },
    )
    .expect("bare monitor with manual fallback stub");
    match out_manual {
        Some(LaunchOutcome::ManualFallback {
            edge_reason,
            fallback_reason,
            message,
        }) => {
            assert_eq!(edge_reason, "spawn_failed");
            assert_eq!(fallback_reason, "spawn_failed");
            assert!(message.contains(h_manual.url()));
            assert!(message.contains("monitor --cli"));
        }
        other => panic!("expected ManualFallback, got {other:?}"),
    }
    let _mode_check = MonitorStoreMode::Explicit(cwd);
    h_manual.shutdown();
    h_manual.join();
}
