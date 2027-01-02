//! Finite, read-only installation discovery shared by setup and profile preview.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Agy,
    Codex,
    Git,
}

impl Tool {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Agy => "agy.exe",
            Self::Codex => "codex.exe",
            Self::Git => "git.exe",
        }
    }
    pub(super) fn pin(self, p: &Profile) -> Option<(&str, &str)> {
        match self {
            Self::Agy => Some((&p.agy, &p.agy_sha512)),
            Self::Codex => Some((&p.codex, &p.codex_sha256)),
            Self::Git => Some((p.git.as_deref()?, p.git_sha256.as_deref()?)),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub path: String,
    pub digest: String,
    pub sources: Vec<&'static str>,
    pub pinned: bool,
}

pub(super) fn outside_project(dir: &Path) -> bool {
    dir.ancestors().all(|d| {
        fs::symlink_metadata(d.join(".git")).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    })
}

fn eligible(path: &Path, tool: Tool, cwd: Option<&Path>) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if path.file_name() != Some(OsStr::new(tool.name()))
        || path.to_str().is_none()
        || diagnostics::local_path(path, true).is_err()
    {
        return false;
    }
    if let Some(cwd) = cwd {
        let Ok(real) = dir.canonicalize() else {
            return false;
        };
        if normalize_drive_path_components(&real) == normalize_drive_path_components(cwd)
            || !outside_project(&real)
        {
            return false;
        }
    }
    true
}

#[derive(Default)]
pub(super) struct Candidates {
    pub agy: Vec<Candidate>,
    pub codex: Vec<Candidate>,
    git: Vec<Candidate>,
}

impl Candidates {
    pub(super) fn add(
        &mut self,
        tool: Tool,
        path: &Path,
        source: &'static str,
        existing: Option<&Profile>,
        cwd: Option<&Path>,
    ) -> Check<()> {
        require(eligible(path, tool, cwd), "invalid_program_path")?;
        let list = match tool {
            Tool::Agy => &mut self.agy,
            Tool::Codex => &mut self.codex,
            Tool::Git => &mut self.git,
        };
        let key = normalize_drive_path_components(path).ok_or("invalid_program_path")?;
        if let Some(c) = list
            .iter_mut()
            .find(|c| normalize_drive_path_components(Path::new(&c.path)).as_ref() == Some(&key))
        {
            if !c.sources.contains(&source) {
                c.sources.push(source);
            }
            return Ok(());
        }
        let digest = if tool == Tool::Agy {
            hash_file_sha512_readonly(path)
        } else {
            hash_file_sha256_readonly(path)
        }
        .ok_or("program_unavailable")?;
        let pinned = existing
            .and_then(|p| tool.pin(p))
            .is_some_and(|(old, hash)| {
                normalize_drive_path_components(Path::new(old)).as_ref() == Some(&key)
                    && digest == hash
            });
        list.push(Candidate {
            path: path.to_str().ok_or("invalid_program_path")?.into(),
            digest,
            sources: vec![source],
            pinned,
        });
        Ok(())
    }

    fn preview(&self, existing: Option<&Profile>) -> Value {
        let rows = |list: &[Candidate], tool: Tool| {
            list.iter()
                .map(|c| {
                    let mut row =
                        json!({"path":c.path,"matches_existing_pin":c.pinned,"sources":c.sources});
                    if tool == Tool::Agy {
                        row["sha512"] = json!(c.digest);
                        row["version"] = json!(
                            existing
                                .filter(|_| c.pinned)
                                .and_then(|p| p.agy_version.as_deref())
                        );
                        row["version_confirmation_required"] = json!(row["version"].is_null());
                    } else {
                        row["sha256"] = json!(c.digest);
                    }
                    row
                })
                .collect::<Vec<_>>()
        };
        let agy = rows(&self.agy, Tool::Agy);
        let codex = rows(&self.codex, Tool::Codex);
        let a = agy.iter().find(|v| v["matches_existing_pin"] == true);
        let c = codex.iter().find(|v| v["matches_existing_pin"] == true);
        json!({
            "ok":true,"action":"doctor","mode":"print_profile","saved":false,
            "trusted":false,"executed_unknown_programs":false,
            "profile_path_hint":r"%USERPROFILE%\.pairtern-live\live.json",
            "installation_help":{
                "agy":AGY_HELP,
                "codex":CODEX_HELP
            },
            "host_conflict":self.host_conflict(),
            "candidates":{"agy":agy,"codex":codex,"git":rows(&self.git,Tool::Git)},
            "profile_template":{
                "agy":a.map(|r|&r["path"]),
                "agy_sha512":a.map(|r|&r["sha512"]),
                "agy_version":a.map(|r|&r["version"]),
                "codex":c.map(|r|&r["path"]),
                "codex_sha256":c.map(|r|&r["sha256"])
            },
            "delivery_outcome":"unknown","notification_status":"unknown","review_status":"unknown","ack_status":"unknown"
        })
    }

    pub fn host_conflict(&self) -> bool {
        self.codex.iter().any(|c| c.pinned)
            && self
                .codex
                .iter()
                .any(|c| !c.pinned && c.sources.contains(&"host"))
    }
}

pub(super) const AGY_HELP: &str = "Google Antigravity CLI (agy) requires agy.exe. See https://antigravity.google/docs/getting-started/?tab=cli or use setup --agy <absolute path to agy.exe>.";
pub(super) const CODEX_HELP: &str =
    "Locate the OpenAI Codex CLI and use setup --codex <absolute path to codex.exe>.";

// Only the public offline helper takes arbitrary directories. Production goes through discover.
pub fn inspect_profile_candidates(
    search_dirs: &[PathBuf],
    existing_profile_bytes: Option<&[u8]>,
) -> Value {
    let existing = existing_profile_bytes.and_then(|b| parse_profile_bytes(b).ok());
    let mut found = Candidates::default();
    for dir in search_dirs {
        for tool in [Tool::Agy, Tool::Codex, Tool::Git] {
            let _ = found.add(
                tool,
                &dir.join(tool.name()),
                "supplied",
                existing.as_ref(),
                None,
            );
        }
    }
    found.preview(existing.as_ref())
}

pub(super) fn discover(
    existing: Option<&Profile>,
    agy: Option<&Path>,
    codex: Option<&Path>,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Check<Candidates> {
    let cwd = env::current_dir()
        .and_then(fs::canonicalize)
        .map_err(|_| "cwd_unavailable")?;
    let mut found = Candidates::default();
    let mut add = |t, p: &Path, s| found.add(t, p, s, existing, Some(&cwd));
    if let Some(path) = lookup("CODEX_APP_RUNTIME_CLI_PATH") {
        let _ = add(Tool::Codex, Path::new(&path), "host");
    }
    if let Some(p) = existing {
        for t in [Tool::Codex, Tool::Agy, Tool::Git] {
            if let Some((path, _)) = t.pin(p) {
                let _ = add(t, Path::new(path), "recorded");
            }
        }
    }
    for (tool, path) in [(Tool::Agy, agy), (Tool::Codex, codex)] {
        if let Some(path) = path {
            add(tool, path, "explicit")?;
        }
    }
    if let Some(raw) = lookup("PATH") {
        for dir in env::split_paths(&raw) {
            for tool in [Tool::Agy, Tool::Codex, Tool::Git] {
                let _ = add(tool, &dir.join(tool.name()), "PATH");
            }
        }
    }
    if let Some(base) = lookup("LOCALAPPDATA").map(PathBuf::from) {
        for (tool, dir) in [
            (Tool::Agy, r"agy\bin"),
            (Tool::Agy, r"Programs\Antigravity\bin"),
            (Tool::Codex, r"Programs\Codex"),
        ] {
            let _ = add(tool, &base.join(dir).join(tool.name()), "local_install");
        }
    }
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = lookup(key).map(PathBuf::from) {
            for dir in [r"Git\cmd", r"Git\mingw64\bin"] {
                let _ = add(Tool::Git, &base.join(dir).join("git.exe"), "git_install");
            }
        }
    }
    Ok(found)
}

pub fn print_profile() -> Check<Value> {
    let home = PathBuf::from(variable("USERPROFILE")?);
    let existing = diagnostics::profile_at(&home.join(".pairtern-live")).ok();
    Ok(discover(existing.as_ref(), None, None, |k| env::var_os(k))?.preview(existing.as_ref()))
}
