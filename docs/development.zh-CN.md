# Windows 开发指南

[English](development.md) · 简体中文 · [PairTern](../README.zh-CN.md)

## 工具链

使用 Windows x64、带 MSVC 的 Visual Studio C++ 构建工具和兼容的 Windows SDK。通过 rustup 安装 Rust。[rust-toolchain.toml](../rust-toolchain.toml) 指定 Rust 1.101.0、rustfmt 和 Clippy。PairTern 使用 Rust 2024 版次。

请在仓库根目录使用 PowerShell 执行以下命令。如果本机有多套 Rust，请先在当前会话中将目标环境的 Cargo bin 目录放到 `PATH` 最前面，并设置 `RUSTUP_HOME`、`CARGO_HOME` 和 `CARGO_TARGET_DIR`。首次使用时，rustup 可能会下载缺少的组件。

```powershell
Get-Command rustup, rustc, cargo | Select-Object Name, Source
rustup show home
rustup show active-toolchain
rustup which rustc
rustup which cargo
```

确认当前工具链为 `1.101.0-x86_64-pc-windows-msvc`，并检查各路径是否指向预期的安装目录。

## 准备依赖

Rust 库使用启用派生宏的 `serde` 和 `serde_json` 实现 [v1 协议](protocol.zh-CN.md)。[Cargo.lock](../Cargo.lock) 固定依赖版本。首次离线构建前或锁文件变化后，在可联网的环境中执行以下命令，提前缓存依赖。

```powershell
cargo fetch --locked
```

如果机器无法联网，请先准备完整的 Cargo 缓存或配置本地依赖源。后续构建应沿用同一个 Cargo 主目录。以下带 `--frozen` 的检查禁止联网和修改锁文件。

## 构建与测试

每一步成功后再继续。同时验证调试版和优化后的发布版。

```powershell
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
cargo build --release --frozen
cargo test --release --frozen
```

W02 基线在每种构建模式下均包含 **23 项测试**（1 项单元测试和 22 项集成测试）。测试覆盖真实命令行、并发认领、损坏记录、Windows 目录联接以及临时文件和目录的清理。测试使用隔离工作区，无需 AI 账号。

## 使用两个命令名

Cargo 在目标目录下生成 `debug\pairtern.exe` 和 `release\pairtern.exe`。以下示例适用于默认目标目录或通过 `CARGO_TARGET_DIR` 指定的目录。如果在 Cargo 配置中自定义了输出路径，请相应调整 `$release`。

构建发布版后，将 [ptern.cmd](../ptern.cmd) 复制到可执行程序所在目录，并把该目录加入当前 PowerShell 会话的 `PATH`。此操作会更新构建目录中的启动脚本，系统 `PATH` 保持不变。

```powershell
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
$release = (Resolve-Path (Join-Path $target 'release')).Path
Copy-Item -LiteralPath .\ptern.cmd -Destination $release
$env:Path = "$release;$env:Path"
pairtern --help
ptern pending
$LASTEXITCODE
```

在空工作区中，预期输出为 `No pending runs.`，退出码为 `0`。要查看已有运行，请进入对应的工作区，将 `ptern status run-001` 中的编号换成实际运行编号后执行。两个命令都从当前工作目录下的 `.pairtern/runs/` 读取记录。

| 退出码 | 含义 |
| --- | --- |
| `0` | 查询成功或已显示帮助 |
| `1` | 运行不存在、记录异常或发生 I/O 错误 |
| `2` | 参数、命令或运行编号无效 |

## 本地数据

示例和测试使用自制数据。可执行文件、本地运行记录、凭据、订阅设置、个人路径、会话日志及其他仓库的资料均应留在版本控制之外。
