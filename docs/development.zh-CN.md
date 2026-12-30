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

Rust 库使用启用派生宏的 `serde` 和 `serde_json` 实现 [v1 协议](protocol.zh-CN.md)。模拟流程使用 `sha2` 计算任务输入和交付物实际字节的 SHA-256 摘要，用于检测内容变化，不能验证发送者身份。[Cargo.lock](../Cargo.lock) 固定依赖版本。首次离线构建前或锁文件变化后，在可联网的环境中执行以下命令，提前缓存依赖。

```powershell
cargo fetch --locked
```

如果机器无法联网，请先准备完整的 Cargo 缓存或配置本地依赖源。后续构建应沿用同一个 Cargo 主目录。以下带 `--frozen` 的检查禁止联网和修改锁文件。

## 构建与测试

每一步成功后再继续。同时验证调试版和优化后的发布版。

```powershell
$env:PAIRTERN_RUSTFMT = (rustup which rustfmt)
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
cargo build --release --frozen
cargo clippy --release --frozen --all-targets -- -D warnings
cargo test --release --frozen
```

可用 `cargo test --frozen --test handoff` 单独运行[交接 API](handoff.zh-CN.md) 集成测试。测试覆盖并发认领、回执冲突、运行中断和 ACK 前记录被改动等情况，使用隔离工作区，无需 AI 账号。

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

## 在临时工作区试用

完成上述配置后，在同一个 PowerShell 会话中运行以下示例。它会创建独立目录，执行结束后返回原目录，并输出临时目录路径，方便查看记录。

```powershell
$demo = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
Push-Location -LiteralPath $demo.FullName
try {
    ptern simulate correct
    ptern simulate flawed
    ptern simulate failure
    ptern pending
    ptern simulate flawed --stop-after resolution
    ptern pending
} finally {
    Pop-Location
}
$demo.FullName
```

第一次执行 `pending` 会显示 `No pending runs.`，三种结果均已处理完毕。第二次会列出一条 `ack_pending` 记录，已保存的结论为 `rejected`。如需查看详情，执行 `Set-Location -LiteralPath $demo.FullName` 回到示例目录，再将 `ptern status <RUN_ID>` 中的占位符换成 `pending` 输出的运行编号。

在命令行子命令中，只有 `simulate` 会写入本地数据。协议记录保存在 `.pairtern/runs/<run_id>/`，交付结果或失败证据保存在 `.pairtern/artifacts/<run_id>/result.json`。示例目录会保留到你手动删除为止。三个可选的停止阶段详见[模拟交付指南](simulation.zh-CN.md)。

## 命令行退出码

| 退出码 | 含义 |
| --- | --- |
| `0` | 显示帮助、查询成功、模拟按要求完成或暂停，包括结论为 `rejected` 或 `failure_explained` 的情况 |
| `1` | 运行不存在、记录异常、完整性检查失败或发生 I/O 错误 |
| `2` | 参数、命令或运行编号无效 |

## 本地数据

示例和测试使用自制数据。可执行文件、本地运行记录、凭据、订阅设置、个人路径、会话日志及其他仓库的资料均应留在版本控制之外。

## 离线格式校验

`pairtern verify format` 提供离线 Rust 格式化适配器，从 `stdin` 读取单份隔离的 Rust UTF-8 源码，并在 `stdout` 输出单个 JSON 对象。该命令不写入、也不自动应用任何源码文件。

### 环境信任要求

宿主机必须通过 `PAIRTERN_RUSTFMT` 固定可信 `rustfmt` 可执行文件的绝对路径，并在包含宿主机 `rustfmt.toml` 的可信隔离工作目录中运行。若 `PAIRTERN_RUSTFMT` 缺失、为空、为相对路径或不可用，命令返回退出码 `1`。PairTern 直接通过 `std::process::Command` 以固定参数（`--edition 2024 --color never`）和管道 `stdin`/`stdout`/`stderr` 调用该程序，不使用 Shell、网络或 Git。

### JSON 协议

`stdin` 请求（严格命名的 JSON 对象，仅允许这两个字符串字段，键顺序不限且允许标准 JSON 空白；禁止路径或命令）：

```json
{"source":"fn example() {}\n","sha256":"<与源码精确字节匹配的 64 位小写十六进制 SHA-256>"}
```

- `source`：非空 UTF-8 Rust 源码字符串，禁止包含 NUL 字节。
- `sha256`：64 位小写十六进制字符串，必须与 `source` 精确字节的 SHA-256 一致。
- 以下输入均在解析或执行 `rustfmt` 之前拒绝，返回退出码 `2`（`stdout` 为空且 `stderr` 安全）：非对象 JSON 值（包括位置数组 `["<source>","<sha256>"]`，即使哈希匹配）、重复键、未知字段或缺失字段、字段值类型错误、尾随多余数据以及非法 JSON。

`stdout` 响应（退出码 `0`）：

```json
{"status":"clean","source":"fn example() {}\n","before":"<hex>","after":"<hex>"}
```

- `status`：格式化输出与输入字节完全一致时为 `"clean"`；发生变化且通过二次不动点复检时为 `"fixed"`。
- `before` 与 `after`：输入源码与输出结果字节的 64 位小写十六进制 SHA-256 摘要。

### 限制、退出码与审查边界

- `stdin` 上限为 64 KiB；格式化器的 `stdout`（256 KiB）、`stderr`（64 KiB）和单次运行时长（5 秒，超时终止并回收子进程）均受严格限制，并通过并发管道读写避免死锁。
- 退出码：`0` 表示成功；`2` 表示用法错误、非法或非对象 JSON、字段结构/类型/重复键错误、哈希不匹配或超出输入限制（在解析或启动 `PAIRTERN_RUSTFMT` 之前快速拒绝）；`1` 表示环境、工具、超时、语法解析、不动点校验或 I/O 失败。失败时 `stdout` 为空且 `stderr` 简短安全，绝不回显源码内容或输入字段。
- 审查边界：`verify format` 仅检查或返回格式化候选文本。范围核对、快照、人工审查、变更应用及最终构建测试均由外部流程负责。在测试环境设置好 `PAIRTERN_RUSTFMT` 后，可运行 `cargo test --frozen --test formatting` 验证集成测试。
