//! Installation diagnostics. Only the final, gated preflight runs a pinned CLI.
use super::*;

type Code = &'static str;

// Inspect from the drive down. Never follow a reparse point into another tree.
pub(super) fn local_path(path: &Path, file: bool) -> Check<fs::Metadata> {
    require(
        normalize_drive_path_components(path).is_some(),
        "invalid_path",
    )?;
    for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let m = fs::symlink_metadata(part).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory => "invalid_path",
            _ => "inaccessible",
        })?;
        require(!is_reparse_or_symlink(&m), "invalid_path")?;
        if part == path {
            require(if file { m.is_file() } else { m.is_dir() }, "invalid_path")?;
            return Ok(m);
        }
        require(m.is_dir(), "invalid_path")?;
    }
    Err("invalid_path")
}

pub(super) fn profile_bytes(root: &Path) -> Check<Vec<u8>> {
    let path = root.join("live.json");
    let meta = local_path(&path, true).map_err(|e| {
        if e == "not_found" {
            "profile_missing"
        } else {
            e
        }
    })?;
    require(meta.len() <= MAX_PROFILE_BYTES, "profile_too_large")?;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_PROFILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| "profile")?;
    require(bytes.len() as u64 <= MAX_PROFILE_BYTES, "profile_too_large")?;
    Ok(bytes)
}

pub(super) fn profile_at(root: &Path) -> Check<Profile> {
    parse_profile_bytes(&profile_bytes(root)?)
}

pub(super) fn codex(p: &Profile, root: &Path) -> Check<File> {
    let policy = TrustedLaunchPolicy {
        executable: &p.codex,
        directory: root.to_str().ok_or("profile")?,
        sha256: decode_hash(&p.codex_sha256)?,
        environment: &[],
    };
    let exe = Path::new(policy.executable);
    require(
        exe.file_name() == Some(OsStr::new("codex.exe")),
        "invalid_path",
    )?;
    local_path(exe, true)?;
    policy.verify_detailed()
}

fn agy(p: &Profile) -> Check<File> {
    require(is_lower_hex(&p.agy_sha512, 128), "invalid_pin")?;
    let exe = Path::new(&p.agy);
    require(
        exe.file_name() == Some(OsStr::new("agy.exe")),
        "invalid_path",
    )?;
    local_path(exe, true)?;
    verify_agy_pin(exe, &p.agy_sha512)
}

#[derive(Default)]
struct Report {
    checks: serde_json::Map<String, Value>,
    primary: Option<Code>,
}

impl Report {
    fn check<T>(
        &mut self,
        key: Code,
        result: Check<T>,
        legacy: impl FnOnce(Code) -> Code,
    ) -> Option<T> {
        match result {
            Ok(value) => {
                self.checks.insert(key.into(), json!({"status":"pass"}));
                Some(value)
            }
            Err(reason) => {
                self.primary.get_or_insert_with(|| legacy(reason));
                let code = match reason {
                    "provider_changed" => "digest_changed",
                    "provider_path" => "invalid_path",
                    "provider_unavailable" | "provider_read" | "context" | "profile" => {
                        "inaccessible"
                    }
                    "provider_version" => "version_mismatch",
                    _ => reason,
                };
                let hint = match code {
                    "origin_missing" | "origin_invalid" => {
                        "Return to the original Codex thread. Do not set its ID manually."
                    }
                    "not_found" if key == "home" => "Check the Windows user profile directory.",
                    "not_found" if key == "agy" => {
                        "Locate Google Antigravity CLI (agy) at https://antigravity.google/docs/getting-started/?tab=cli"
                    }
                    "not_found" => "Run pairtern setup to locate and confirm the replacement.",
                    "invalid_path" => {
                        "Use an absolute local path with the expected name and no links."
                    }
                    "inaccessible" => "Check read access and file locks.",
                    "digest_changed" | "version_mismatch" => {
                        "Verify the installation source, then run pairtern setup. For a version-only change specify --agy with the verified absolute path."
                    }
                    "provider_compatibility_unverified" => {
                        "Live work blocked. Spending controls, native approvals and the event protocol are unverified. Use offline simulation."
                    }
                    "profile_missing" => "Run pairtern setup in an interactive PowerShell session.",
                    "profile_too_large" => "Check the 8192-byte limit for live.json.",
                    "profile_invalid" | "invalid_pin" | "host_pin" => {
                        "Check live.json syntax, fields and lowercase digest lengths."
                    }
                    "global_context" if key == "hooks" => {
                        "Review .gemini/config and .gemini/antigravity-cli hooks.json."
                    }
                    "global_context" => "Review global instructions in .gemini and .gemini/config.",
                    "workspace_context" => {
                        "Check the private root and ancestors for instructions, hooks and shadowed tools."
                    }
                    "credits_conflict" | "provider_conflict" => {
                        "Stop. No paid fallback or provider override is allowed."
                    }
                    _ if key == "settings" => {
                        "Review .gemini/antigravity-cli/settings.json syntax and allowed keys."
                    }
                    _ => "Check the Windows environment and the live guide before continuing.",
                };
                self.checks
                    .insert(key.into(), json!({"status":"fail","code":code,"hint":hint}));
                None
            }
        }
    }
}

pub fn doctor_report() -> (Check<()>, Value) {
    let mut r = Report::default();
    let origin = variable("CODEX_THREAD_ID")
        .map_err(|_| "origin_missing")
        .and_then(|id| OriginBinding::resolve(Some(&id)).map_err(|_| "origin_invalid"));
    r.check("thread", origin, |e| {
        if e == "origin_missing" {
            "environment_missing"
        } else {
            e
        }
    });
    let home = variable("USERPROFILE")
        .map(PathBuf::from)
        .and_then(|p| local_path(&p, false).map(|_| p));
    let home = r.check("home", home, |e| {
        if e == "environment_missing" {
            e
        } else {
            "profile_missing"
        }
    });
    let root = home.as_ref().map(|p| p.join(".pairtern-live"));
    let profile = root.as_deref().and_then(|root| {
        r.check("profile", profile_at(root), |e| match e {
            "profile_invalid" | "profile" => e,
            _ => "profile_missing",
        })
    });
    r.check("system", variable("SYSTEMROOT"), |e| e);
    if let (Some(home), Some(root)) = (home.as_deref(), root.as_deref()) {
        // These handles must stay alive through the version call.
        let _host = profile.as_ref().and_then(|p| {
            r.check("codex", codex(p, root), |e| {
                if e == "host_pin" { e } else { "host_changed" }
            })
        });
        let _agy = profile.as_ref().and_then(|p| {
            r.check("agy", agy(p), |e| match e {
                "not_found" | "inaccessible" | "invalid_path" => "provider_path",
                _ => e,
            })
        });
        r.check("instructions", check_global(home, INSTRUCTIONS), |e| e);
        r.check("hooks", check_global(home, HOOKS), |e| e);
        r.check("settings", check_settings(home), |_| "settings");
        r.check("workspace", check_private_workspace(home, root), |e| e);
        if let Some(p) = profile {
            if p.agy_version.is_none() {
                r.checks.insert(
                    "profile".into(),
                    json!({
                        "status":"warning","code":"legacy_version",
                        "hint":"Legacy 1.6.5 default. Verify compatibility independently."
                    }),
                );
            }
            if r.primary.is_none() {
                let result = crate::workflow::generate_run_id("dev")
                    .map_err(|_| "run_id")
                    .and_then(|run| preflight_in_private_dir(root, &run, &p));
                r.check("version", result, |e| e);
            }
            r.check(
                "compatibility",
                require_verified_provider(&p.agy_sha512, p.agy_version.as_deref()),
                |e| e,
            );
        }
    }
    for key in [
        "profile",
        "codex",
        "agy",
        "instructions",
        "hooks",
        "settings",
        "workspace",
        "version",
        "compatibility",
    ] {
        r.checks
            .entry(key)
            .or_insert_with(|| json!({"status":"not_checked"}));
    }
    let local_ready = r.checks.iter().all(|(key, check)| {
        matches!(key.as_str(), "thread" | "version" | "compatibility")
            || matches!(check["status"].as_str(), Some("pass" | "warning"))
    });
    (
        r.primary.map_or(Ok(()), Err),
        json!({
            "provider":"Google Antigravity CLI (agy)",
            "local_ready":local_ready,
            "preflight_ok":r.primary.is_none(),
            "checks":r.checks
        }),
    )
}
