# 在 Windows 上完成一次真实开发交接

[English](live.md) · [交接协议](handoff.zh-CN.md)

本页先介绍纯提案模式。如需让 Gemini 直接修改独立工作树中的文件并运行测试，请参阅[受限工作树执行](#受限工作树执行)。

从受信任的 Codex 桌面原会话运行发布版。每次 `handoff develop` 消耗一次 Gemini 任务额度，最多发送 32 KiB UTF-8 纯文本。适合生成一个函数、测试或局部改动建议。只提交获准发送的内容。程序不收集仓库，不给模型命令和文件工具，不自动执行、应用或提交返回文本。请求和输出明文保存在当前目录的 `.pairtern/`。请使用私人可写目录并保护其访问权限。

## 首次配置

需要登录 Google OAuth 的 AGY CLI 1.6.5，订阅可用模型为 `gemini-4-neon-high`，另需支持 `queue` 的 Codex 桌面客户端。用受信安装来源、数字签名和独立确认的摘要核验工具。在当前用户的 `%USERPROFILE%\.pairtern-live\live.json` 创建下列配置，仅限当前用户控制。不要复制凭据，不要从工作项目加载配置。更新后若摘要不符，先核验新版本及兼容性，再更换摘要。运行时会为 AGY 子进程禁用自动更新。

~~~json
{
  "agy": "<absolute path to agy.exe>",
  "agy_sha512": "<128 lowercase hex digits>",
  "account_sha256": "<SHA-256 of exact UTF-8 OAuth account name without newline>",
  "codex": "<absolute path to codex.exe>",
  "codex_sha256": "<64 lowercase hex digits>"
}
~~~

身份来自宿主设置的 `CODEX_THREAD_ID`。这是路由绑定，同一 Windows 账号下能修改环境、配置或记录的进程仍需信任。AGY 在空目录中运行，使用精简环境、严格工具拒绝策略和 CLI 沙箱。它需要访问已登录的订阅和网络。外部代码执行应另用无网络、无凭据的隔离环境。

## 发送一次

在仓库根目录执行 `cargo build --release --locked`。以下示例适用于 PowerShell。单独执行 `doctor` 可检查本机权限、工具摘要、模型、账户和额度，不发起模型任务，不向会话发消息。它不能证明桌面队列可达。

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin handoff develop | ConvertFrom-Json
$start
~~~

确认 `delivery_outcome` 与 `notification_status`。队列接受仅表示通知已入队。失败或超时先运行 `pending`，已有运行不要重发。原会话收到的消息只含固定说明与标识符，不包含提案。若通知晚到，先检查状态。

恢复中断的原会话时，需区分队列接受与复核：队列接受仅表示通知已入队，不代表该运行已完成复核。先运行 `pairtern pending --summary` 仅查看计数（不含运行号），再运行 `pairtern pending --json` 定位 `run_id`，随后运行 `pairtern handoff inspect <RUN_ID>` 在不重发的前提下检查该运行。仅凭空的待处理摘要不足以证明复核成功；空存储的摘要输出如下：

~~~json
{"total":0,"by_state":{},"has_inconsistent":false}
~~~

## 独立验收

在同一目录和原会话操作。新一轮可用通知里的运行号设置 `$id`。仅第一个认领者能得到凭证，跨进程使用时请私密保管原始 JSON。没有新凭证时停止。

~~~powershell
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id
~~~

按 `original_task_criteria` 核对 `untrusted_delivery_evidence.development`，先审查再隔离验证。由复核者填写 `$decision`、`$reason` 和 `$evidence`。成功交付可选 `accepted` 或 `rejected`，执行失败仅可选 `failure_explained`。理由与证据均须非空。

~~~powershell
@{ claim_receipt = $grant.claim_receipt; decision = $decision
   reason = $reason; evidence = $evidence } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

确认 `ack_status` 为 `recorded`。若有裁决却缺少 ACK，只核查记录，禁止重新裁决。采纳代码是后续独立操作。

## 多文件提案

需要修改多份文件时，可用下列流程替代 `develop`。在可信仓库中为每份文件选一段源码，行号从 1 开始，包含首尾行。示例行号请按实际源码调整。管道输入与输出均使用 UTF-8。离线预览包含需求、规则、相对路径、行号、整份文件的 SHA-256 摘要和选中原文。发送前核对是否含敏感信息。

~~~powershell
$plan = @{
    goal = 'Improve the public comments on these functions without changing behavior.'
    files = @(
        @{ path = 'src/query.rs'; first = 25; last = 45 }
        @{ path = 'src/bundle.rs'; first = 165; last = 188 }
    )
}
$package = $plan | ConvertTo-Json -Compress -Depth 5 | & $bin handoff pack
if ($LASTEXITCODE -ne 0) { throw "Review the selection" }
$package
~~~

支持 `src/` 或 `tests/` 直属的 Rust 文件，最多 6 份，每份最多 200 行。编码后连同换行符请控制在 32 KiB 内。使用 `$start = $package | & $bin handoff bundle | ConvertFrom-Json` 原样发送一次。文件内容漂移会使包失效。

原会话认领并读取证据后，在提交裁决前运行 `$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 | & $bin handoff changes $id`。每段只能按顺序替换一处唯一匹配的内容。任一项无效，整批不返回。输出为不可信的候选差异，偏移量从 0 开始，按 UTF-8 字节计算。命令不执行代码，也不写回工作树。

审查全部改动后，使用独立的可信测试执行器在相同基线的隔离副本运行验证。禁止运行候选指定的命令。CLI 不会自动裁决或确认复核。

## 受限工作树执行

如需在**已预先准备好的独立链接 Git 工作树（linked Git worktree）**内执行一次同步、受限的 Gemini 回合，可使用 `pairtern handoff worktree`。原有的 `develop` 与 `bundle` 仍保持纯提案模式。请务必在**工作树之外的私人存储根目录**运行该命令（且与工作树的 `.git` 管理目录 `gitdir` 互不重叠）。PairTern 不执行任何 Git 命令，不自动将改动合并回主仓库，也不自动重试。

对于 Rust MSVC 项目，请从已配置的开发终端启动 PairTern。先用 `Get-Command rustc.exe, link.exe` 确认编译器和 MSVC 链接器路径，并确认当前进程已有对应的 `LIB` 和 `INCLUDE`。仅在宿主终端编译成功，不能保证 AGY 子进程也能找到链接器。

`handoff worktree` 复用同一份 `%USERPROFILE%\.pairtern-live\live.json` 本地配置、已固定摘要的 `agy.exe`（SHA-512）与 `codex.exe`（SHA-256）、来自宿主的 `CODEX_THREAD_ID` 路由绑定、上下文检查（同时覆盖配置根目录与目标工作树）、OAuth 账户摘要、`gemini-4-neon-high` 模型检查、额度检查，以及 AGY 默认的 `request-review` 审批模式、CLI 沙箱和 URL/MCP 禁用策略。

仅针对**实际工作树开发执行**（`capture_agy`），PairTern 会通过复用经净化的宿主 `PATH`（过滤空项、相对路径、UNC 路径、当前工作目录及工作树自身路径，保留系统目录并确保包含 `%SystemRoot%\System32\WindowsPowerShell\v1.0`），并在存在时透传 `PATHEXT` 与白名单构建上下文（`LIB`、`INCLUDE`、`LIBPATH`、`CARGO_HOME`、`RUSTUP_HOME`、`RUSTUP_TOOLCHAIN` 及标准系统/程序目录）来恢复本机原生工具链；绝不做泛化的敏感环境变量透传。纯提案（`develop`、`bundle`）、预检（`doctor`）与队列通知（`codex.exe`）继续保持最小化 `System32 + Windows` 环境、可执行文件哈希固定、沙箱与 `request-review` 策略，不绕过审批，也不引入通用 Shell/命令白名单。

通过标准输入传入一个严格 JSON 对象（上限 64 KiB，四个字段均必填，禁止重复键或未知字段）：

~~~json
{
  "worktree": "D:\\path\\to\\linked-worktree",
  "prompt": "Update src/lib.rs to add input validation without changing public signatures.",
  "allowed": ["src/lib.rs"],
  "timeout_secs": 120
}
~~~

- `worktree`：指向已存在的链接 Git 工作树的绝对本地盘符路径，需包含指向独立 `gitdir` 的 `.git` 文件且与当前存储目录互不重叠。
- `prompt`：非空 UTF-8 需求文本（不含 NUL 字节，且规范化任务记录与发送给执行器的提示词均须控制在 32 KiB 以内）。
- `allowed`：非空、去重、安全的仓库相对文件路径列表（禁止 `..`、反斜杠、盘符、`.git`、根目录 `target` 或根目录 `.local`）。
- `timeout_secs`：`1..=2700` 范围内的整数秒数。

任何非法标准输入都会在读取本地配置或写入存储之前被拒绝，退出码为 `2`，并返回安全的 JSON 错误码 `invalid_request`。

独占预留运行号后，PairTern 会独立采集工作树执行前后的受限文件 SHA-256 快照（包含未跟踪及已有未提交改动的文件；排除 `.git` 管理文件、根目录 `target` 与根目录 `.local`；拒绝符号链接、目录联接点与路径穿越），在规范化工作树目录下仅执行一次 `capture_agy`，校验存在非空的授权范围内改动（MVP 阶段显式禁止删除文件），对改动文件执行独立内容检查（非空合法 UTF-8 且不含 NUL 字节）并复核快照稳定性，最后通过 `CapturedTurn::parse` 与 `assess` 完成离线评估。文件交付合法时，宿主生成受限 JSON 摘要（`pairtern.worktree.summary.v1`，含会话 UUID、规范路径、前后摘要、改动路径与哈希、内置文件检查，以及从已校验事件流提取的独立不可信 `engineering_verification` 字段，不含原始会话记录、无限制标准输出或源码）写入 `untrusted_delivery_evidence.development.proposal.text`。既有校验错误（流非法、越界改动、删除文件、内容检查失败、工作树不稳定等）仍记为 `delivery_outcome: "failure"` 并返回安全错误码。队列通知仅携带固定标识符，绝不包含命令结果或回复摘录。

### inspect / claim / evidence 与“成功”的含义

`handoff worktree`（及 `handoff inspect`）中的 `delivery_outcome: "success"` **仅表示**受限文件交付、范围/哈希/UTF-8 检查、快照稳定性与流校验通过，从而保留了可供独立复核的文件证据；它**不代表**编译或测试已通过，也不能将 AGY 的 `result.status: "SUCCESS"` 等同于测试通过。

通过 `inspect` -> `claim` -> `evidence` 读取证据后，请解析 `untrusted_delivery_evidence.development.proposal.text`，并将 `engineering_verification` 与文件 `changes`/`checks` 分开核对：

- `file_delivery_only`：仅完成合法的文件交付，未观察到构建或测试命令（模型文字声称或任意退出码为 0 的普通命令均不计入验证）。
- `native_verification_succeeded`：在最后一次文件修改之后，观察到非绕过沙箱的本机构建**且**测试命令成功运行（支持 `cargo build`/`cargo test`、带引号绝对路径的 `rustc --test` 及其生成的测试 `.exe`、以及 `command_status` 异步结果）。该结果始终标注 `untrusted_native_observation: true` 与 `independent_proof: false`，仅属原生执行观察，不构成独立宿主证明。
- `blocked`：命令因环境、Shell 或沙箱/策略受阻未能执行（例如 `%PATH%` 缺少 `powershell`），即使最终模型回复声称成功仍归类为 `blocked`，同时保留文件证据供复核。
- `failed_or_inconclusive`：构建或测试失败（非零退出码或编译/测试报错）、验证不完整或存在歧义（仅构建未跑测试、0 条测试通过、缺少输出、后续改文件导致验证过期、或存在歧义的复合/管道命令），或依赖 `BypassSandbox: true`（凡请求绕过沙箱一律标记 `sandbox_bypass_requested: true` 且绝不计入有效验证）。

`engineering_verification` 仅保留受限计数、安全原因码、最多 16 条经脱敏截断的命令结果（显式标记是否截断）以及受限、脱敏且显式标注截断的不可信 `final_response_excerpt`。PairTern 绝不执行解析出的命令。

### 示例（派发、核查、认领、取证与完结）

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }

# 在链接工作树之外的私人存储根目录运行
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$req = @{
    worktree     = 'D:\worktrees\pairtern-wt1'
    prompt       = 'Refine doc comments in src/query.rs without changing behavior.'
    allowed      = @('src/query.rs')
    timeout_secs = 180
}
$start = $req | ConvertTo-Json -Compress -Depth 4 |
    & $bin handoff worktree | ConvertFrom-Json
$start

# 在同一私人存储根目录的原 Codex 会话中完成独立复核
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$ev = $grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id | ConvertFrom-Json
$ev.untrusted_delivery_evidence.development.proposal.text | ConvertFrom-Json

# 裁决前请独立审查工作树差异并运行可信构建与测试
@{ claim_receipt = $grant.claim_receipt; decision = 'accepted'
   reason = 'Reviewed worktree diff and ran independent checks'
   evidence = 'Verified hashes and local tests in linked worktree' } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

### 信任边界与限制

- **内容检查与原生观察均不等同于独立证明**：内置宿主检查仅验证改动范围、SHA-256 完整性、非空无 NUL 的合法 UTF-8 内容以及快照稳定性；`engineering_verification` 仅记录不可信的原生流观察（`independent_proof: false`），不构成独立验证。在验收或合并改动前，必须独立审查工作树差异并运行可信的构建与测试。
- **不执行项目或模型提供的命令**：PairTern 验证阶段绝不执行 Shell 或模型给出的任何命令。
- **进程清理边界**：超时或失败时仅终止并回收直接的 `agy.exe` 子进程（尚未使用 Windows Job Object 清理脱离的子孙进程）。
- **MVP 范围限制**：显式禁止删除文件，不调用任何 Git 命令，且根目录 `target` 与 `.local` 构建/缓存目录不纳入快照统计。
- **本机账号信任边界**：`CODEX_THREAD_ID` 由宿主注入，`.pairtern/` 下的记录以明文保存在存储目录，`%USERPROFILE%\.pairtern-live\live.json` 依赖当前 Windows 账号的本地信任。请使用独立的链接工作树，避免包含敏感凭据或未经审查的代理指令文件。
