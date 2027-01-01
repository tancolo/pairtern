# Windows checks and release rehearsal

From the repository root in PowerShell 7.2+ on Windows x64, install rustup, MSVC and the Windows SDK as described in [development](development.md). The checked-in rust-toolchain.toml selects Rust, Clippy and rustfmt.

~~~powershell
./scripts/ci.ps1
./scripts/ci.ps1 -Package
~~~

Both commands build the x64 MSVC Release target with static CRT and use MSVC dumpbin to check ordinary and delay-loaded imports. Debug keeps its default linkage. Review new DLLs before changing the allowlist in scripts/check-windows-dependencies.ps1.

The second command repeats the full suite, then builds a ZIP, checks every extracted file, repeats the import check, tests both help commands and runs the offline flawed simulation in a separate directory. Find the printed target/package-*/assets directory. For an already prepared offline source, append -OfflineConfig .local/offline.toml. Never commit local configuration.

Before release, verify the ZIP checksum and extract it in a fresh Windows Sandbox without installing the VC++ runtime. Follow the README quick start from a writable directory. Check for visible help and exit code 0 before running the simulation.

On GitHub, CI runs on pushes to main, pull requests targeting main and manual runs. Newer runs for the same branch or pull request cancel superseded CI jobs. A failed direct push check does not undo a push. Required checks and a pull request policy are separate repository settings.

For a rehearsal, select Actions → PairTern Release → Run workflow on main. Leave dry_run enabled and confirmation blank. Download the one-day artifact. Compare the ZIP hash with SHA256SUMS.txt. No accounts, AI calls, billing changes or release writes are needed.

Both rehearsal and publication require the MIT declaration in Cargo.toml, the standard LICENSE with the project attribution, and THIRD-PARTY-NOTICES.txt matching the locked crates. The ZIP also includes COPYRIGHT-library.html from the pinned Rust compiler. Keep all three files when redistributing the binary.

After dependency changes, review the upstream license files, including any additional notices. Run `./scripts/dependency-notices.ps1` from the repository root to preview the text (add the same offline option if needed). Save the reviewed output as UTF-8 in THIRD-PARTY-NOTICES.txt. Unrecognized license expressions require manual review. Check the Rust notices again when upgrading the compiler.

For a future authorized publication, review the package contents and update Cargo.toml, Cargo.lock and the matching CHANGELOG section together. Disable dry_run and type the exact v-prefixed version. A separate job checks the tested commit is still main and refuses existing tags before creating a GitHub Release targeting that SHA. Versions with a suffix are prereleases. Only the ZIP and checksum are published. If publishing is interrupted, inspect tags and drafts manually before any retry. Never move an existing tag.

For binary use, extract the ZIP, keep ptern.cmd beside pairtern.exe and run ./pairtern.exe --help. Build instructions in the other guides apply to a source checkout. The CI checks do not establish live provider availability.
