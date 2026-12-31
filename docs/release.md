# Windows checks and release rehearsal

From the repository root in PowerShell 7.2+ on Windows x64, install rustup, MSVC and the Windows SDK as described in [development](development.md). The checked-in rust-toolchain.toml selects Rust, Clippy and rustfmt.

~~~powershell
./scripts/ci.ps1
./scripts/ci.ps1 -Package
~~~

The second command repeats the full suite, then builds a ZIP, checks every extracted file, tests ptern.cmd and runs the offline flawed simulation in a separate directory. Find the printed target/package-*/assets directory. For an already prepared offline source, append -OfflineConfig .local/offline.toml. Never commit local configuration.

On GitHub, CI runs on pushes to main, pull requests targeting main and manual runs. Newer runs for the same branch or pull request cancel superseded CI jobs. A failed direct push check does not undo a push. Required checks and a pull request policy are separate repository settings.

For a rehearsal, select Actions → PairTern Release → Run workflow on main. Leave dry_run enabled and confirmation blank. Download the one-day artifact. Compare the ZIP hash with SHA256SUMS.txt. No accounts, AI calls, billing changes or release writes are needed.

For a future authorized publication, first approve and commit LICENSE, review the package contents and update Cargo.toml, Cargo.lock and the matching CHANGELOG section together. Disable dry_run and type the exact v-prefixed version. A separate job checks the tested commit is still main and refuses existing tags before creating a GitHub Release targeting that SHA. Versions with a suffix are prereleases. Only the ZIP and checksum are published. If publishing is interrupted, inspect tags and drafts manually before any retry. Never move an existing tag.

For binary use, extract the ZIP, keep ptern.cmd beside pairtern.exe and run ./pairtern.exe --help. Build instructions in the other guides apply to a source checkout. The CI checks do not establish live provider availability.
