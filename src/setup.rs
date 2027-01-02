//! The only interactive writer of the user's live profile.
use super::*;
use discovery::{Candidate, Candidates, Tool, discover, outside_project};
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
    print!("\n{question} ");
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

#[derive(Clone, Copy)]
struct Ui(bool);

impl Ui {
    fn text(self, en: &'static str, zh: &'static str) -> &'static str {
        if self.0 { zh } else { en }
    }

    fn menu(self, needs_version: bool) -> String {
        let t = |en, zh| self.text(en, zh);
        let keep = if needs_version {
            t(
                "Keep both and check the Antigravity version",
                "沿用现有配置并补充版本信息",
            )
        } else {
            t("Keep both programs", "沿用现有配置")
        };
        format!(
            "\n{}\n\n  [1] {keep}\n  [2] {}\n  [3] {}\n  [4] {}\n\n  [{}] {}\n",
            t("What would you like to do?", "请选择下一步操作："),
            t("Change Antigravity CLI", "更换 Antigravity CLI"),
            t("Change Codex CLI", "更换 Codex CLI"),
            t("Choose both programs again", "重新选择两个程序"),
            t("Q / Enter", "Q / 回车"),
            t("Cancel", "取消")
        )
    }

    fn offline(self) {
        println!();
        println!(
            "{}",
            self.text(
                "Try PairTern offline now, without either CLI:",
                "无需安装这两个程序，即可离线试用："
            )
        );
        println!();
        println!(r"  .\pairtern.exe simulate flawed");
        println!(r"  .\pairtern.exe monitor");
    }
}

fn answer(input: &mut impl FnMut(&str) -> Check<String>, prompt: &str) -> Check<String> {
    let value = input(prompt)?;
    require(
        !value.is_empty() && !value.eq_ignore_ascii_case("q"),
        "cancelled",
    )?;
    Ok(value)
}

fn select(
    ui: Ui,
    tool: Tool,
    list: &[Candidate],
    old: Option<&Profile>,
    change: bool,
    input: &mut impl FnMut(&str) -> Check<String>,
) -> Check<Candidate> {
    let t = |en, zh| ui.text(en, zh);
    if let Some(c) = list
        .iter()
        .find(|c| c.sources.contains(&"explicit"))
        .or_else(|| list.iter().find(|c| c.pinned && !change))
    {
        return Ok(c.clone());
    }
    if let Some((path, _)) = old.and_then(|p| tool.pin(p))
        && !list.iter().any(|c| c.pinned)
    {
        println!(
            "{}\n  {}",
            t(
                "Previously saved file changed or unavailable:",
                "上次保存的文件已变更或不可用："
            ),
            display_path(path)
        );
    }
    println!(
        "\n{}",
        if tool == Tool::Agy {
            t(
                "[1/3] Antigravity CLI • runs development tasks",
                "[1/3] Antigravity CLI · 执行开发任务",
            )
        } else {
            t(
                "[2/3] Codex CLI • sends completion notices to the original conversation",
                "[2/3] Codex CLI · 把完成通知送回原会话",
            )
        }
    );
    for (i, c) in list.iter().enumerate() {
        let sources = c
            .sources
            .iter()
            .map(|s| match *s {
                "recorded" if c.pinned => t("saved, unchanged", "上次使用，文件未变"),
                "recorded" => t("saved path, file changed", "原路径，文件已变更"),
                "host" => t("current app suggestion", "当前应用提供"),
                "local_install" => t("local installation", "用户安装目录"),
                other => other,
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!("\n  [{}] {sources}\n      {}", i + 1, display_path(&c.path));
    }
    println!(
        "{}",
        t(
            "\n  [M] Enter a full path\n\n  [Q / Enter] Cancel",
            "\n  [M] 手动输入完整路径\n\n  [Q / 回车] 取消"
        )
    );
    loop {
        let reply = answer(input, t("Choose a number or M >", "请输入编号或 M >"))?;
        if reply.eq_ignore_ascii_case("m") {
            println!("\n{}", tool.name());
            let raw = answer(input, t("Full path >", "完整路径 >"))?;
            let path = Path::new(raw.trim_matches('"'));
            let cwd = env::current_dir()
                .and_then(fs::canonicalize)
                .map_err(|_| "cwd_unavailable")?;
            let mut manual = Candidates::default();
            if normalize_drive_path_components(path).is_some()
                && manual.add(tool, path, "explicit", old, Some(&cwd)).is_ok()
            {
                return match tool {
                    Tool::Agy => manual.agy,
                    _ => manual.codex,
                }
                .pop()
                .ok_or("invalid_program_path");
            }
            println!(
                "{}",
                t(
                    "Check the file name and use a local path outside this folder and Git projects. Press M to retry.",
                    "请核对文件名，选择当前目录和 Git 项目以外的本地路径。按 M 重试。"
                )
            );
        } else if let Some(c) = reply
            .parse::<usize>()
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| list.get(i))
        {
            return Ok(c.clone());
        } else {
            println!(
                "{}",
                t(
                    "Choose a listed option or Q to cancel.",
                    "请选择列表中的选项，或按 Q 取消。"
                )
            );
        }
    }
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
    ui: Ui,
    home: &Path,
    before: Option<&[u8]>,
    found: &Candidates,
    mut input: impl FnMut(&str) -> Check<String>,
    version: impl FnOnce(&Path, &Path) -> Check<String>,
) -> Check<()> {
    let old = before.map(parse_profile_bytes).transpose()?;
    let old = old.as_ref();
    let root = home.join(".pairtern-live");
    let t = |en, zh| ui.text(en, zh);
    println!(
        "\nPairTern {} | {}\n",
        env!("CARGO_PKG_VERSION"),
        t("Local setup", "本地配置")
    );
    println!(
        "{}\n",
        ui.text(
            r"中文：.\pairtern.exe setup --lang zh-CN",
            r"English: .\pairtern.exe setup --lang en"
        )
    );
    println!(
        "{}",
        t(
            "Live AI tasks are paused until compatibility is verified.\nSetup does not sign in or authorize spending.",
            "真实 AI 任务暂未开放，仍需验证兼容性。\n本次配置不会登录账号或授权消费。"
        )
    );
    if found.agy.is_empty() || found.codex.is_empty() {
        println!(
            "\n{}",
            t(
                "Setup needs the following missing programs:",
                "尚未找到以下必需程序："
            )
        );
        if found.agy.is_empty() {
            println!(
                "{}",
                t(
                    "\n  Google Antigravity CLI (agy.exe)\n  Runs development tasks.\n  Gemini CLI cannot replace it.",
                    "\n  Google Antigravity CLI (agy.exe)\n  用于执行开发任务。\n  Gemini CLI 无法替代它。"
                )
            );
            println!("  https://antigravity.google/docs/getting-started/?tab=cli");
        }
        if found.codex.is_empty() {
            println!(
                "{}",
                t(
                    "\n  OpenAI Codex CLI (codex.exe)\n  Sends completion notices to the original conversation.",
                    "\n  OpenAI Codex CLI (codex.exe)\n  用于把完成通知送回原会话。"
                )
            );
        }
        println!(
            "{}",
            t(
                "\nInstall the missing tools and run setup again.\n\nAlready installed? Replace these example paths with your own:\n",
                "\n安装缺少的程序后重新运行 setup。\n\n已安装到其他位置？请用实际路径替换下面的示例：\n"
            )
        );
        let agy = if found.agy.is_empty() {
            r#" --agy "D:\Tools\agy.exe""#
        } else {
            ""
        };
        let codex = if found.codex.is_empty() {
            r#" --codex "D:\Tools\codex.exe""#
        } else {
            ""
        };
        println!(r"  .\pairtern.exe setup{agy}{codex}");
        ui.offline();
        return Err("installation_missing");
    }
    let mut change = (false, false);
    let explicit = found
        .agy
        .iter()
        .chain(&found.codex)
        .any(|c| c.sources.contains(&"explicit"));
    if let Some(p) = old {
        println!(
            "\n{}",
            t(
                "Saved configuration for this Windows user",
                "当前 Windows 用户已有配置"
            )
        );
        for (tool, path, list) in [
            (Tool::Agy, &p.agy, &found.agy),
            (Tool::Codex, &p.codex, &found.codex),
        ] {
            let state = if list.iter().any(|c| c.pinned) {
                t("unchanged", "与上次保存一致")
            } else {
                t("changed or missing", "文件已更换或缺失")
            };
            let name = if tool == Tool::Agy {
                "Antigravity CLI"
            } else {
                "Codex CLI"
            };
            println!("\n  {name} ({state})\n    {}", display_path(path));
            if tool == Tool::Agy {
                if let Some(v) = p.agy_version.as_deref() {
                    println!("    {} {v}", t("Saved version:", "已记录版本："));
                } else {
                    println!(
                        "\n    {}",
                        t(
                            "Version not recorded. A version check is required.",
                            "尚未记录版本，需要读取一次版本信息。"
                        )
                    );
                }
            }
        }
        if found.host_conflict() {
            println!(
                "{}",
                t(
                    "\nThe current app suggests a different Codex. Check the path before switching.",
                    "\n当前应用提供了另一个 Codex，请在切换前核对路径。"
                )
            );
        }
        if !explicit && found.agy.iter().any(|c| c.pinned) && found.codex.iter().any(|c| c.pinned) {
            print!("{}", ui.menu(p.agy_version.is_none()));
            change = loop {
                match answer(&mut input, t("Choose >", "请选择 >"))?.as_str() {
                    "1" => break (false, false),
                    "2" => break (true, false),
                    "3" => break (false, true),
                    "4" => break (true, true),
                    _ => println!("{}", t("Enter 1–4 or Q.", "请输入 1–4 或 Q。")),
                }
            };
        }
    }
    let a = select(ui, Tool::Agy, &found.agy, old, change.0, &mut input)?;
    let c = select(ui, Tool::Codex, &found.codex, old, change.1, &mut input)?;
    let known = old
        .filter(|_| a.pinned && !a.sources.contains(&"explicit"))
        .and_then(|p| p.agy_version.clone());
    if known.is_some() && c.pinned {
        unchanged(&root, before)?;
        println!(
            "{}",
            t(
                "\nBoth files are unchanged. Nothing to save.",
                "\n两个程序均与记录一致，无需保存。"
            )
        );
        ui.offline();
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
    println!(
        "\n{}",
        t(
            "[3/3] Confirm these files only if you trust their source:",
            "[3/3] 请确认以下程序来自可信来源："
        )
    );
    println!(
        "\n  Antigravity CLI\n    {}\n\n  Codex CLI\n    {}\n",
        display_path(&p.agy),
        display_path(&p.codex)
    );
    println!(
        "{}",
        if p.agy_version.is_none() {
            t(
                "SAVE runs the selected agy.exe --version once, then saves both file records.\nCodex will not run.",
                "保存时仅运行一次所选 agy.exe --version，记录版本及两个文件的信息。\n不会运行 Codex。",
            )
        } else {
            t(
                "SAVE updates Codex only. Neither program will run.",
                "仅更新 Codex 配置，不运行任何程序。",
            )
        }
    );
    println!("\n{}", t("Save to:", "保存位置："));
    println!(r"  %USERPROFILE%\.pairtern-live\live.json");
    let consent = t(
        "Type SAVE to save, or press Enter to cancel >",
        "输入 SAVE 保存，直接回车取消 >",
    );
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
        println!("\n{} {detected}", t("AGY version:", "AGY 版本："));
        p.agy_version = Some(detected);
    }
    save(&root, before, &p)?;
    println!(
        "{}",
        t(
            "\nSaved. Run setup again to change programs. Live tasks remain paused.",
            "\n配置已保存。再次运行 setup 可更换程序。真实任务仍暂停。"
        )
    );
    ui.offline();
    Ok(())
}

pub fn setup_interactive(args: &[&str]) -> Check<()> {
    let mut ui = Ui(["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| env::var(k).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("zh")));
    let mut rest = Vec::new();
    let mut lang = None;
    for pair in args.chunks(2) {
        match pair {
            ["--lang", value] if lang.is_none() => lang = Some(*value),
            _ => rest.extend_from_slice(pair),
        }
    }
    if let Some(value) = lang {
        match value {
            "zh-CN" => ui = Ui(true),
            "en" => ui = Ui(false),
            _ => {
                eprintln!("--lang en | --lang zh-CN");
                return Err("usage_invalid_arguments");
            }
        }
    }
    let result = interactive(ui, &rest);
    if let Err(code) = result {
        let t = |en, zh| ui.text(en, zh);
        let msg = match code {
            "cancelled" => t("Cancelled. Nothing saved.", "已取消，未保存任何改动。"),
            "installation_missing" => t(
                "Setup incomplete. Nothing saved.",
                "配置未完成，未写入配置。",
            ),
            "interactive_terminal_required" => t(
                "Open an interactive terminal without redirection (interactive_terminal_required).",
                "请使用交互终端，不要使用管道或重定向 (interactive_terminal_required)。",
            ),
            "usage_invalid_arguments" => t(
                "Use setup --lang en or supply full paths with --agy and --codex.",
                "可用 setup --lang zh-CN，或通过 --agy 和 --codex 指定完整路径。",
            ),
            "invalid_program_path" | "program_unavailable" => t(
                "Check the full path and file name. Choose a local file outside the current folder and Git projects.",
                "请检查完整路径和文件名，选择当前目录及 Git 项目外的本地文件。",
            ),
            "profile_changed" | "provider_changed" | "codex_changed" => t(
                "A file changed. Run setup again and review both paths.",
                "文件已变化，请重新运行 setup 并核对两个路径。",
            ),
            "setup_busy_or_inaccessible" | "profile_replace" => t(
                "Close other setup sessions and check folder permissions.",
                "请关闭其他配置窗口并检查目录权限。",
            ),
            "provider_timeout" | "provider_version" => t(
                "Could not read the AGY version. Check your installation.",
                "未能读取 AGY 版本，请检查安装。",
            ),
            _ => {
                eprintln!(
                    "{}",
                    t(
                        "Setup could not save. Check the files and run handoff doctor.",
                        "无法保存配置。请核对文件并运行 handoff doctor。"
                    )
                );
                code
            }
        };
        eprintln!("\n{msg}\n");
    } else {
        println!();
    }
    result
}

fn interactive(ui: Ui, args: &[&str]) -> Check<()> {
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
    configure(ui, &home, before.as_deref(), &found, ask, |dir, exe| {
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
    fn approve(question: &str) -> Check<String> {
        Ok(if question.contains("SAVE") {
            "SAVE"
        } else {
            "1"
        }
        .into())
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
            configure(
                Ui(false),
                d,
                None,
                &found,
                |q| if q.contains("SAVE") {
                    Err("cancelled")
                } else {
                    approve(q)
                },
                no_probe
            ),
            Err("cancelled")
        );
        assert!(!root.exists());
        configure(Ui(false), d, None, &found, approve, |_, exe| {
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
        configure(Ui(false), d, Some(&bytes), &same, approve, no_probe).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(d.join("codex.exe"), "updated").unwrap();
        let update = scan(d, Some(&first));
        configure(Ui(false), d, Some(&bytes), &update, approve, no_probe).unwrap();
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
        configure(Ui(false), d, Some(&bytes), &moved, approve, no_probe).unwrap();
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
            configure(Ui(false), d, old, &found, approve, |_, _| Ok(
                "bad version".into()
            )),
            Err("provider_version")
        );
        assert_eq!(
            configure(Ui(false), d, old, &found, approve, |_, _| Err(
                "provider_timeout"
            )),
            Err("provider_timeout")
        );
        let probe = |_: &Path, _: &Path| Ok("8.0".into());
        let busy = root.join("setup.lock");
        fs::write(&busy, "busy").unwrap();
        assert_eq!(
            configure(Ui(false), d, old, &found, approve, probe),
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
                configure(Ui(false), d, old, &found, approve, probe),
                Err("profile_replace")
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            configure(Ui(false), d, old, &found, approve, |_, _| {
                fs::write(&path, "concurrent edit").unwrap();
                Ok("8.0".into())
            }),
            Err("profile_changed")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "concurrent edit");
        fs::write(&path, &legacy).unwrap();
        configure(Ui(false), d, old, &found, approve, probe).unwrap();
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
                Ui(false),
                d,
                None,
                &found,
                |q| {
                    if !q.contains("SAVE") {
                        return approve(q);
                    }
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
        let mut replies = ["1", "2", "SAVE"].into_iter();
        configure(
            Ui(false),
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
        configure(Ui(false), d, Some(&bytes), &conflict, approve, no_probe).unwrap();
        assert_eq!(snapshot(&root).unwrap().unwrap(), bytes);
        let explicit = discover(Some(&saved), None, Some(&host), lookup).unwrap();
        configure(Ui(false), d, Some(&bytes), &explicit, approve, no_probe).unwrap();
        assert_eq!(
            Path::new(&diagnostics::profile_at(&root).unwrap().codex),
            host
        );
    }

    #[test]
    fn setup_menu_groups_choices_in_both_languages() {
        for ui in [Ui(true), Ui(false)] {
            let menu = ui.menu(true);
            let lines: Vec<_> = menu.lines().collect();
            assert_eq!(lines.len(), 9);
            for (i, line) in lines[3..7].iter().enumerate() {
                assert!(line.trim_start().starts_with(&format!("[{}] ", i + 1)));
            }
            assert!(lines[2].is_empty() && lines[7].is_empty());
            assert!(lines[8].contains("[Q / "));
            let version = ui.text("version", "版本");
            assert!(lines[3].contains(version));
            assert!(!ui.menu(false).contains(version));
        }
    }

    #[test]
    fn setup_missing_one_or_both_never_prompts_or_writes() {
        let dir = fixture();
        let d = &dir.0;
        for ui in [Ui(false), Ui(true)] {
            for (agy, codex) in [(false, false), (true, false), (false, true)] {
                let mut found = scan(d, None);
                if !agy {
                    found.agy.clear();
                }
                if !codex {
                    found.codex.clear();
                }
                assert_eq!(
                    configure(
                        ui,
                        d,
                        None,
                        &found,
                        |_| panic!("unexpected prompt"),
                        no_probe
                    ),
                    Err("installation_missing")
                );
                assert!(!d.join(".pairtern-live").exists());
            }
        }
    }

    #[test]
    fn setup_reselect_with_unicode_paths_and_cancel() {
        let dir = fixture();
        let d = &dir.0;
        let path = d.join(".pairtern-live/live.json");
        let first = scan(d, None);
        configure(Ui(false), d, None, &first, approve, |_, _| Ok("1.0".into())).unwrap();
        let saved = fs::read(&path).unwrap();
        let old = parse_profile_bytes(&saved).unwrap();
        let other = d.join("新的 CLI");
        fs::create_dir(&other).unwrap();
        let codex = other.join("codex.exe");
        let agy = other.join("agy.exe");
        fs::write(&codex, "second").unwrap();
        fs::write(&agy, "worker2").unwrap();
        let found = discover(Some(&old), None, None, |k| {
            (k == "PATH").then(|| other.clone().into_os_string())
        })
        .unwrap();
        let mut replies = ["Q"].into_iter();
        assert_eq!(
            configure(
                Ui(true),
                d,
                Some(&saved),
                &found,
                |_| Ok(replies.next().unwrap().into()),
                no_probe
            ),
            Err("cancelled")
        );
        let mut replies = ["4", "2", "2", ""].into_iter();
        assert_eq!(
            configure(
                Ui(true),
                d,
                Some(&saved),
                &found,
                |_| Ok(replies.next().unwrap().into()),
                no_probe
            ),
            Err("cancelled")
        );
        assert_eq!(fs::read(&path).unwrap(), saved);
        let manual = format!("\"{}\"", codex.display());
        let mut replies = ["x", "3", "0", "M", "relative", "m", &manual, "SAVE"].into_iter();
        configure(
            Ui(true),
            d,
            Some(&saved),
            &found,
            |_| Ok(replies.next().unwrap().into()),
            no_probe,
        )
        .unwrap();
        let saved = fs::read(&path).unwrap();
        let old = parse_profile_bytes(&saved).unwrap();
        assert_eq!(Path::new(&old.codex), codex);
        assert_eq!(old.agy_version.as_deref(), Some("1.0"));
        let found = discover(Some(&old), None, None, |k| {
            (k == "PATH").then(|| other.clone().into_os_string())
        })
        .unwrap();
        let mut replies = ["2", "2", "SAVE"].into_iter();
        configure(
            Ui(false),
            d,
            Some(&saved),
            &found,
            |_| Ok(replies.next().unwrap().into()),
            |_, file| {
                assert_eq!(file, agy);
                Ok("2.0".into())
            },
        )
        .unwrap();
        let current = parse_profile_bytes(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(Path::new(&current.agy), agy);
        assert_eq!(current.agy_version.as_deref(), Some("2.0"));
    }
}
