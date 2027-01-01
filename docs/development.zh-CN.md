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

Rust 库使用启用派生宏的 `serde` 和 `serde_json` 实现 [v1 协议](protocol.zh-CN.md)。模拟流程使用 `sha2` 计算任务输入和交付物实际字节的 SHA-256 摘要，用于检测内容变化，不能验证发送者身份。`Cargo.lock` 固定依赖版本。首次离线构建前或锁文件变化后，在可联网的环境中执行以下命令，提前缓存依赖。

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

若使用本地离线依赖配置（例如 `.local/offline.toml` 与 `.local/vendor`），请在上述每条 `cargo build`、`cargo clippy`、`cargo test` 命令中加上 `--config .local/offline.toml`。

可用 `cargo test --frozen --test m38b` 运行 M3.8-B 离线测试（覆盖无账号配置与版本固定、只读 Git 工作树等价性、脱敏原生事实、失败详情以及 `--store-root` / `doctor --print-profile`），或用 `cargo test --frozen --test handoff` 单独运行[交接 API](handoff.zh-CN.md) 集成测试。全部测试均使用离线夹具，不调用真实 CLI/模型，也不执行外部 Git 写入。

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

## 离线 AGY 执行评估

`pairtern::execution` 提供纯离线 Rust 库模块（`assess`、`CapturedTurn` 与 `prepare_success_notification_intent`），用于核验宿主机采集的 AGY 执行证据，并在验证成功后于内存中构造现有的 `NotificationIntentRecord`。可运行 `cargo test --frozen --test execution` 执行其集成测试套件。

### 调用方信任边界

可信宿主机负责采集并在 `Evidence` 中显式提供独立、准确的执行事实：

- 预期的 `task` 与 `origin`，以及固定的 AGY `session`（经 `SessionUuid` 校验的规范小写非全零 UUID）、`model` 与 `cwd`。
- 采集到的 AGY NDJSON 事件流（`init` 须匹配精确的 `model`、`cwd` 以及 `permission_mode == "request-review"`，随后为零条或多条 `step_update`，最终恰好一条 `status == "SUCCESS"` 且 `response` 为非空字符串的 `result`），不枚举特定工具名、任务或编程语言。
- 宿主机观测到的进程事实（`exit_code`、`timed_out`、`cancelled`、`stderr_anomaly`）、批准的精确安全仓库相对正斜杠路径范围（`allowed`）、实际变更路径（`changed`），以及独立检查项名称和退出码（`required`、`checks`）。

PairTern 纯离线校验上述绑定关系、路径安全与变更范围、独立检查结果及 NDJSON 生命周期完整性。它绝不从模型文本或 Shell 输出推断证据，允许可修复的中间命令非零退出（最终仍以宿主机独立检查为准），且错误信息绝不回显模型内容。

### 局限性

- `assess(...) -> Ok(())` **仅**表示执行结果已具备独立审查条件，不代表已批准、合并或自动应用变更。
- `prepare_success_notification_intent(...)` 会依次校验 `RunRecord`、`DeliveryRecord`（仅限 `DeliveryOutcome::Success`）、`HostContext` 来源绑定及 `Evidence`，并仅通过 `NotificationIntentRecord::new` 在内存中准备通知意图；不执行落盘、入队或实际发送通知。
- 原生权限控制、沙箱隔离、命令执行及现有的仅提案实时 CLI 行为仍由 CLI 与可信宿主机负责；`pairtern::execution` 内部不执行任何 Shell、文件系统、网络或 Git I/O。

## 可选单轮 AGY 工作树捕获（Windows）

**兼容性门槛**　当前没有版本具备充分的审批、消费控制和事件协议证据。以下执行流程仅供参考。直接调用捕获接口也会在创建厂商进程前返回 `provider_compatibility_unverified`。

`pairtern::native::capture_agy(exe, sha512, cwd, prompt, timeout_secs)` 提供显式可选的 Windows 单轮 AGY 工作树执行库接口。它与保持不变的仅提案实时 CLI（`develop` 与 `doctor`）完全隔离，不新增 CLI 参数或二进制程序，也不执行入队、自动发送通知、Git 或网络操作。

### 两阶段流程

1. **第一阶段——捕获（`pairtern::native::capture_agy`）**：可信宿主机传入已批准的固定绝对路径 `agy.exe`、其 128 位小写 SHA-512 摘要、已批准且存在的绝对路径工作树 `cwd`、一条有界非空提示词以及 `1..=2700` 秒超时时间。PairTern 校验受信任路径（拒绝相对路径段、符号链接、联接点与重解析点），校验 SHA-512 并在启动期间持续持有只读共享（`FILE_SHARE_READ`）文件句柄，随后不经 Shell 直接启动进程，固定使用模型 `gemini-4-neon-high`、参数 `--no-server --sandbox --disable-slash-commands --settings <JSON> --model gemini-4-neon-high --print-timeout 0 --input-format stream-json --output-format stream-json`、工作区设置（`useG1Credits: false`、`modelProvider: ""`、`allowNonWorkspaceAccess: false`、`enableTerminalSandbox: true`、`disableSlashCommands: true`、`permissions.deny: ["read_url(*)","execute_url(*)","mcp(*)","download_url(*)"]`，无审批绕过）与白名单干净环境变量（绝不透传宿主环境中的密钥），并通过 `stdin` 发送恰好一条换行分隔的 JSON 用户事件后立即关闭输入流（EOF）。在工作树模式下已移除宽泛的 `stderr` 子串拦截，同时继续强制有界 UTF-8 管道读取、超时、退出码 `0`、结构化流错误、良性元数据计数（拒绝歧义控制事件或字段），以及复用 H3 严格流校验（绑定首个 `init` 提供的规范非全零会话 UUID，要求精确 `model`、`cwd`、`permission_mode == "request-review"` 及非空字符串 `result.response`）。
2. **第二阶段——独立评估、原生事实与只读 Git 工作树核验（`pairtern::execution::CapturedTurn`、`pairtern::observation`、`pairtern::git_worktree`）**：捕获成功后，`handoff worktree` 将固定只读 Git（`--no-optional-locks`、`-c core.fsmonitor=false`）身份/状态与独立有界文件系统快照做等价核验，通过 `pairtern::observation::extract_native_observation` 提取受限脱敏原生事实（不做 PowerShell 拆分，不做构建/测试分类，`claims_final_verification: false`），再经 `CapturedTurn::parse` 与 `assess` 完成评估。`capture_agy`、`observation` 与 `CapturedTurn` 均绝不伪造独立验证、审批结论或队列回执。

### 宿主机职责

- 调用方须事先核验配置和安全约束，固定 `agy.exe` 的绝对路径与小写 SHA-512，准备已批准的隔离工作树 `cwd`。禁止查询账号或配额、代理新增消费或绕过原生审批。安全语义未确认时停止。`capture_agy` 不读取配置、不发现工作区，也不要求存在 `.git`。
- 在捕获后独立采集真实的 `allowed` 范围、实际 `changed` 路径以及 `required`/`checks` 退出码，并在应用或合并工作树修改前完成外部审查。

### 局限性

- **仅限子进程清理**：在失败、`stderr` 异常或超时时，PairTern 仅终止并回收直接启动的 `agy.exe` 子进程。由于未使用 Windows 作业对象（Job Object），PairTern 不会终止已分离或由子进程派生的后代进程；完整的进程树隔离与清理仍由宿主机负责。
- **无自动审批与无自动投递**：`capture_agy` 返回 `Ok(ndjson)` 或 `CapturedTurn::prepare_success_notification_intent` 返回 `Ok(intent)` 均不代表批准变更、修改 Git、持久化记录或发送通知。
- **安全错误边界**：`capture_agy` 仅返回简短静态错误码（`&'static str`），`CapturedTurn` 仅返回安全的 `ExecutionError` 枚举变体，绝不回显提供方标准输出/标准错误、提示词或模型文本。
