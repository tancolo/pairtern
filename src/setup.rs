//! The only interactive writer of the user's live profile.
use super::*;
use discovery::{AGY_HELP, CODEX_HELP, Candidate, Candidates, Tool, discover, outside_project};
use std::io::IsTerminal;

fn options<'a>(mut args: &[&'a str]) -> Check<(Option<&'a Path>, Option<&'a Path>)> {
    let (mut agy, mut codex) = (None, None);
    while let [flag, value, rest @ ..] = args {
        let target = match *flag {
            "--agy" if agy.is_none() => &mut agy,
            "--codex" if codex.is_none() => &mut codex,
            _ => return Err("usage_invalid_arguments"),
        };
        let path = Path::new(*value);
        require(
            normalize_drive_path_components(path).is_some(),
            "usage_invalid_arguments",
        )?;
        *target = Some(path);
        args = rest;
    }
    require(args.is_empty(), "usage_invalid_arguments")?;
    Ok((agy, codex))
}

fn ask(question: &str) -> Check<String> {
    print!("{question} ");
    io::stdout().flush().map_err(|_| "terminal_io")?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|_| "terminal_io")?;
    let answer = answer.trim();
    require(!answer.is_empty(), "cancelled")?;
    Ok(answer.to_owned())
}

fn snapshot(root: &Path) -> Check<Option<Vec<u8>>> {
    match diagnostics::profile_bytes(root) {
        Ok(bytes) => Ok(Some(bytes)),
        Err("profile_missing") => Ok(None),
        Err(e) => Err(e),
    }
}

fn unchanged(root: &Path, before: Option<&[u8]>) -> Check<()> {
    require(snapshot(root)?.as_deref() == before, "profile_changed")
}

// Preserve ordinary Windows separators, but escape control and direction codes.
fn display_path(path: &str) -> String {
    path.escape_debug().to_string().replace(r"\\", r"\")
}

fn select<'a>(
    tool: Tool,
    list: &'a [Candidate],
    old: Option<&Profile>,
    input: &mut impl FnMut(&str) -> Check<String>,
) -> Check<&'a Candidate> {
    let recorded = list.iter().find(|c| c.pinned);
    let explicit = list.iter().find(|c| c.sources.contains(&"explicit"));
    if let Some(c) = recorded
        && explicit.is_none_or(|e| e.pinned)
    {
        println!("{} unchanged: {}", tool.name(), display_path(&c.path));
        return Ok(c);
    }
    if let Some((path, _)) = old.and_then(|p| tool.pin(p)) {
        println!(
            "Previous {}: {} (changed, unavailable or being replaced)",
            tool.name(),
            display_path(path)
        );
    }
    let chosen = if let Some(c) = explicit {
        c
    } else if let [c] = list {
        c
    } else {
        for (i, c) in list.iter().enumerate() {
            println!(
                "  {}. {} [{}]",
                i + 1,
                display_path(&c.path),
                c.sources.join(", ")
            );
        }
        let index = input("Select a number (Enter cancels):")?
            .parse::<usize>()
            .map_err(|_| "cancelled")?;
        list.get(index.checked_sub(1).ok_or("cancelled")?)
            .ok_or("cancelled")?
    };
    println!(
        "Selected {}: {} [{}]",
        tool.name(),
        display_path(&chosen.path),
        chosen.sources.join(", ")
    );
    Ok(chosen)
}

fn encode(p: &Profile) -> Check<Vec<u8>> {
    let mut obj = json!({"agy":p.agy,"agy_sha512":p.agy_sha512,"agy_version":p.agy_version,
        "codex":p.codex,"codex_sha256":p.codex_sha256});
    if let Some((path, hash)) = p.git_pin() {
        obj["git"] = json!(path);
        obj["git_sha256"] = json!(hash);
    }
    let bytes = serde_json::to_vec_pretty(&obj).map_err(|_| "profile_invalid")?;
    let checked = parse_profile_bytes(&bytes)?;
    require(
        checked.agy_version.is_some()
            && is_lower_hex(&checked.agy_sha512, 128)
            && is_lower_hex(&checked.codex_sha256, 64),
        "profile_invalid",
    )?;
    Ok(bytes)
}

fn save(root: &Path, before: Option<&[u8]>, p: &Profile) -> Check<()> {
    let bytes = encode(p)?;
    diagnostics::local_path(root, false)?;
    // CREATE_NEW plus FILE_FLAG_DELETE_ON_CLOSE serializes publishers, including
    // first creation. A crashed process leaves no permanent lock.
    let _writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .access_mode(0x4001_0000) // GENERIC_WRITE | DELETE
        .custom_flags(0x0400_0000)
        .open(root.join("setup.lock"))
        .map_err(|_| "setup_busy_or_inaccessible")?;
    unchanged(root, before)?;
    let id = crate::workflow::generate_run_id("setup").map_err(|_| "run_id")?;
    let tmp = root.join(format!("{}.tmp", id.as_str()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&tmp)
        .map_err(|_| "profile_write")?;
    let result = (|| {
        let written = f.write_all(&bytes).and_then(|_| f.sync_all());
        drop(f);
        written.map_err(|_| "profile_write")?;
        // Keep the temporary file read-only until the final rename. A write
        // between sync and reopen must not publish different profile bytes.
        let mut staged = OpenOptions::new()
            .read(true)
            .share_mode(1 | 4)
            .open(&tmp)
            .map_err(|_| "profile_write")?;
        let mut actual = Vec::new();
        (&mut staged)
            .take(MAX_PROFILE_BYTES + 1)
            .read_to_end(&mut actual)
            .map_err(|_| "profile_write")?;
        require(actual == bytes, "profile_write")?;
        let _host = diagnostics::codex(p, root)?;
        let _provider = verify_agy_pin(Path::new(&p.agy), &p.agy_sha512)?;
        unchanged(root, before)?;
        fs::rename(&tmp, root.join("live.json")).map_err(|_| "profile_replace")
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn configure(
    home: &Path,
    before: Option<&[u8]>,
    found: &Candidates,
    mut input: impl FnMut(&str) -> Check<String>,
    version: impl FnOnce(&Path, &Path) -> Check<String>,
) -> Check<()> {
    let old = before.map(parse_profile_bytes).transpose()?;
    let old = old.as_ref();
    let root = home.join(".pairtern-live");
    if found.agy.is_empty() {
        println!("{AGY_HELP}");
    }
    if found.codex.is_empty() {
        println!("{CODEX_HELP}");
    }
    require(
        !found.agy.is_empty() && !found.codex.is_empty(),
        "installation_missing",
    )?;
    if found.host_conflict()
        && let Some(host) = found.codex.iter().find(|c| c.sources.contains(&"host"))
    {
        println!("Current host hint: {}", display_path(&host.path));
        println!(
            "Host hint differs from the saved Codex installation. Keeping the valid pin unless you specify --codex."
        );
    }
    println!("Google Antigravity CLI (agy) — development worker");
    if let Some(v) = old.and_then(|p| p.agy_version.as_deref()) {
        println!("Recorded version: {v}");
    }
    let a = select(Tool::Agy, &found.agy, old, &mut input)?;
    println!(
        "OpenAI Codex CLI — original-thread notification. A host hint indicates the current app, not trust."
    );
    let c = select(Tool::Codex, &found.codex, old, &mut input)?;
    let known = old
        .filter(|_| a.pinned && !a.sources.contains(&"explicit"))
        .and_then(|p| p.agy_version.clone());
    if known.is_some() && c.pinned {
        unchanged(&root, before)?;
        println!("No changes.");
        return Ok(());
    }
    let mut p = Profile {
        agy: a.path.clone(),
        agy_sha512: a.digest.clone(),
        agy_version: known,
        codex: c.path.clone(),
        codex_sha256: c.digest.clone(),
        _legacy_account: None,
        git: old.and_then(|p| p.git.clone()),
        git_sha256: old.and_then(|p| p.git_sha256.clone()),
    };
    let consent = if p.agy_version.is_none() {
        "Verify the source first. Type SAVE to approve these files, run only this agy.exe --version once and save the pins (Enter cancels):"
    } else {
        "Verify the source first. Type SAVE to update only the Codex pin without running either tool (Enter cancels):"
    };
    require(input(consent)? == "SAVE", "cancelled")?;
    diagnostics::local_path(home, false)?;
    require(outside_project(home), "profile_in_project")?;
    if let Err(e) = fs::create_dir(&root)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err("profile_directory");
    }
    diagnostics::local_path(&root, false)?;
    require(outside_project(&root), "profile_in_project")?;
    unchanged(&root, before)?;
    for candidate in [a, c] {
        let dir = Path::new(&candidate.path)
            .parent()
            .ok_or("invalid_program_path")?;
        diagnostics::local_path(dir, false)?;
        require(outside_project(dir), "program_in_project")?;
    }
    let _host = diagnostics::codex(&p, &root)?;
    let _provider = verify_agy_pin(Path::new(&p.agy), &p.agy_sha512)?;
    if p.agy_version.is_none() {
        let detected = version(&root, Path::new(&p.agy))?;
        require(is_valid_version_string(&detected), "provider_version")?;
        println!("Detected agy version: {detected}");
        p.agy_version = Some(detected);
    }
    save(&root, before, &p)?;
    println!("Saved %USERPROFILE%\\.pairtern-live\\live.json.");
    Ok(())
}

pub fn setup_interactive(args: &[&str]) -> Check<()> {
    let (agy, codex) = options(args)?;
    require(
        io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal(),
        "interactive_terminal_required",
    )?;
    let home = PathBuf::from(variable("USERPROFILE")?);
    diagnostics::local_path(&home, false)?;
    let root = home.join(".pairtern-live");
    let before = snapshot(&root)?;
    let existing = before.as_deref().map(parse_profile_bytes).transpose()?;
    let found = discover(existing.as_ref(), agy, codex, |k| env::var_os(k))?;
    println!(
        "Installation only. Live dispatch is blocked (provider_compatibility_unverified). No account or spending authorization."
    );
    configure(&home, before.as_deref(), &found, ask, |dir, exe| {
        check_context_for_mode(&home, dir, ContextMode::Proposal)?;
        let run = crate::workflow::generate_run_id("setup").map_err(|_| "run_id")?;
        version_in_private_dir(dir, &run, exe)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> Temp {
        let dir = env::temp_dir().join(crate::workflow::generate_run_id("setup").unwrap().as_str());
        fs::create_dir(&dir).unwrap();
        fs::create_dir_all(dir.join("agy/bin")).unwrap();
        fs::write(dir.join("agy/bin/agy.exe"), b"worker").unwrap();
        fs::write(dir.join("codex.exe"), b"host").unwrap();
        Temp(dir)
    }

    fn scan(d: &Path, old: Option<&Profile>) -> Candidates {
        discover(old, None, None, |k| match k {
            "LOCALAPPDATA" => Some(d.into()),
            "CODEX_APP_RUNTIME_CLI_PATH" => Some(d.join("codex.exe").into()),
            "PATH" => Some(d.into()),
            _ => None,
        })
        .unwrap()
    }
    fn approve(_: &str) -> Check<String> {
        Ok("SAVE".into())
    }
    fn no_probe(_: &Path, _: &Path) -> Check<String> {
        panic!("unexpected execution")
    }

    #[test]
    fn setup_explicit_consent_upgrade_and_recovery() {
        let t = fixture();
        let d = &t.0;
        let root = d.join(".pairtern-live");
        let path = root.join("live.json");
        let found = scan(d, None);
        assert_eq!(found.codex[0].sources, ["host", "PATH"]);
        assert_eq!(found.agy.len(), 1);
        assert_eq!(
            configure(d, None, &found, |_| Ok("no".into()), no_probe),
            Err("cancelled")
        );
        assert!(!root.exists());
        configure(d, None, &found, approve, |_, exe| {
            assert_eq!(exe, d.join("agy/bin/agy.exe"));
            assert!(fs::write(exe, "changed").is_err());
            Ok("9.0-test".into())
        })
        .unwrap();
        let bytes = fs::read(&path).unwrap();
        let first = parse_profile_bytes(&bytes).unwrap();
        assert_eq!(first.agy_version.as_deref(), Some("9.0-test"));
        assert_eq!(first.agy_sha512, format!("{:x}", Sha512::digest(b"worker")));
        assert_eq!(first.codex_sha256, format!("{:x}", Sha256::digest(b"host")));
        let same = scan(d, Some(&first));
        configure(
            d,
            Some(&bytes),
            &same,
            |_| panic!("unnecessary prompt"),
            no_probe,
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(d.join("codex.exe"), "updated").unwrap();
        let update = scan(d, Some(&first));
        configure(d, Some(&bytes), &update, approve, no_probe).unwrap();
        let bytes = fs::read(&path).unwrap();
        let second = parse_profile_bytes(&bytes).unwrap();
        assert_ne!(first.codex_sha256, second.codex_sha256);
        assert_eq!(first.agy_version, second.agy_version);
        let relocated = d.join("new version");
        fs::create_dir(&relocated).unwrap();
        let new = relocated.join("codex.exe");
        fs::rename(d.join("codex.exe"), &new).unwrap();
        let moved = discover(Some(&second), None, Some(&new), |_| None).unwrap();
        assert!(!moved.codex[0].pinned);
        configure(d, Some(&bytes), &moved, approve, no_probe).unwrap();
        assert_eq!(
            Path::new(&diagnostics::profile_at(&root).unwrap().codex),
            new
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn setup_keeps_prior_bytes_on_races_and_errors() {
        let t = fixture();
        let d = &t.0;
        let root = d.join(".pairtern-live");
        fs::create_dir(&root).unwrap();
        let path = root.join("live.json");
        let found = scan(d, None);
        let legacy = json!({"agy":found.agy[0].path,"agy_sha512":found.agy[0].digest,
             "codex":found.codex[0].path,"codex_sha256":found.codex[0].digest,
             "account_sha256":"ignored","git":"git-fixture","git_sha256":"a".repeat(64)})
        .to_string();
        fs::write(&path, &legacy).unwrap();
        let old = Some(legacy.as_bytes());
        let found = scan(d, Some(&parse_profile_bytes(legacy.as_bytes()).unwrap()));
        assert_eq!(
            configure(d, old, &found, approve, |_, _| Ok("bad version".into())),
            Err("provider_version")
        );
        assert_eq!(
            configure(d, old, &found, approve, |_, _| Err("provider_timeout")),
            Err("provider_timeout")
        );
        let probe = |_: &Path, _: &Path| Ok("8.0".into());
        let busy = root.join("setup.lock");
        fs::write(&busy, "busy").unwrap();
        assert_eq!(
            configure(d, old, &found, approve, probe),
            Err("setup_busy_or_inaccessible")
        );
        fs::remove_file(busy).unwrap();
        {
            let _held = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap();
            assert_eq!(
                configure(d, old, &found, approve, probe),
                Err("profile_replace")
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            configure(d, old, &found, approve, |_, _| {
                fs::write(&path, "concurrent edit").unwrap();
                Ok("8.0".into())
            }),
            Err("profile_changed")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "concurrent edit");
        fs::write(&path, &legacy).unwrap();
        configure(d, old, &found, approve, probe).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["git_sha256"], "a".repeat(64));
        assert!(saved.get("account_sha256").is_none());
        assert_eq!(saved["agy_version"], "8.0");
    }

    #[test]
    fn setup_rejects_project_paths_and_changed_selection() {
        let t = fixture();
        let d = &t.0;
        let project = d.join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join(".git"), "gitdir: fake").unwrap();
        let bad = project.join("codex.exe");
        fs::write(&bad, "fake").unwrap();
        assert!(discover(None, None, Some(&bad), |_| None).is_err());
        assert!(
            discover(None, None, None, |k| (k == "CODEX_APP_RUNTIME_CLI_PATH")
                .then(|| bad.clone().into()))
            .unwrap()
            .codex
            .is_empty()
        );
        let found = scan(d, None);
        assert_eq!(
            configure(
                d,
                None,
                &found,
                |_| {
                    fs::write(d.join("agy/bin/agy.exe"), "different").unwrap();
                    Ok("SAVE".into())
                },
                no_probe
            ),
            Err("provider_changed")
        );
        assert!(!d.join(".pairtern-live/live.json").exists());
    }
    #[test]
    fn setup_host_hint_is_never_silent_consent() {
        let t = fixture();
        let d = &t.0;
        let root = d.join(".pairtern-live");
        let host = d.join("other app/codex.exe");
        fs::create_dir(host.parent().unwrap()).unwrap();
        fs::write(&host, b"other host").unwrap();
        let lookup = |k: &str| match k {
            "CODEX_APP_RUNTIME_CLI_PATH" => Some(host.clone().into()),
            "PATH" => Some(d.into()),
            "LOCALAPPDATA" => Some(d.into()),
            _ => None,
        };
        let many = discover(None, None, None, lookup).unwrap();
        assert_eq!(many.codex.len(), 2);
        assert_eq!(many.codex[0].sources, ["host"]);
        let mut replies = ["2", "SAVE"].into_iter();
        configure(
            d,
            None,
            &many,
            |_| Ok(replies.next().unwrap().into()),
            |_, _| Ok("3.2.1".into()),
        )
        .unwrap();
        let bytes = fs::read(root.join("live.json")).unwrap();
        let saved = parse_profile_bytes(&bytes).unwrap();
        assert_eq!(Path::new(&saved.codex), d.join("codex.exe"));
        let conflict = discover(Some(&saved), None, None, lookup).unwrap();
        assert!(conflict.host_conflict());
        configure(
            d,
            Some(&bytes),
            &conflict,
            |_| panic!("unexpected prompt"),
            no_probe,
        )
        .unwrap();
        assert_eq!(snapshot(&root).unwrap().unwrap(), bytes);
        let explicit = discover(Some(&saved), None, Some(&host), lookup).unwrap();
        configure(d, Some(&bytes), &explicit, approve, no_probe).unwrap();
        assert_eq!(
            Path::new(&diagnostics::profile_at(&root).unwrap().codex),
            host
        );
    }
}
