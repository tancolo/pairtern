# Windows 真实开发与受限工作树快速指南

[English](live.md) · 简体中文 · [交接核心](handoff.zh-CN.md) · [开发指南](development.zh-CN.md)

本指南完整说明 Windows M3.8-B 的端到端流程：本地开发终端、无账号依赖的配置档案准备与升级、Windows 构建、干净链接 Git 工作树准备、真正的异步单次受限派发、同会话唤醒与无轮询通知恢复、独占认领、失败证据、独立复核、显式裁决与完结/ACK，以及单独授权的代码集成。纯提案模式（`handoff develop` 与 `handoff bundle`）保留在文末。

## 永久安全边界（P0-A 与 P0-B）

- **P0-A（禁止账号、登录、模型与配额管理）**：PairTern 在 `doctor`、`--print-profile`、`develop`、`bundle` 与 `worktree` 全链路中绝不查询或修改登录态、身份、账号、订阅、模型可用性、配额或凭据；绝不绑定账号；仅保留兼容忽略的旧键 `account_sha256`、可执行文件哈希固定以及线程/会话绑定。
- **P0-B（禁止新增消费、支付确认或自动重试）**：PairTern 绝不执行、转发、请求或确认任何新增消费、升级、续费、开启 credits/超额计费、充值、提额、切换支付方式、自动切换账号或在被拒绝后自动重试。运行时强制保持 `useG1Credits: false`、`modelProvider: ""`、终端沙箱、原生审批、工具拒绝、固定 argv 且无自动确认。执行器流中任何冲突的结构化支付、审批或控制请求（即使嵌套在 `result` 或 `metadata` 内且同时带有 `status: "SUCCESS"`）均在接受成功前按失败关闭拒绝。任何账号或计费变更只能由用户本人通过官方应用或网页手动完成。

## 1. 本地环境与开发者终端

请从 Windows x64 **MSVC Visual Studio 开发者 PowerShell** 启动，使 Cargo 与工作树子进程继承一致的 `rustc.exe`、`link.exe`、`LIB` 和 `INCLUDE`：

~~~powershell
Get-Command rustup, rustc.exe, cargo.exe, link.exe, git.exe | Select-Object Name, Source
$env:LIB -ne $null; $env:INCLUDE -ne $null
$env:PAIRTERN_RUSTFMT = (rustup which rustfmt)
~~~

确认 `rust-toolchain.toml` 激活 `1.101.0-x86_64-pc-windows-msvc`，且 `link.exe` 指向 MSVC 链接器（而非 Git 自带的 Unix `link.exe`）。仅在宿主编译成功不能代替在已配置 MSVC 环境的终端中运行。

## 2. Windows 构建

在仓库根目录同时校验调试版与发布版（如使用本地离线依赖源，请追加 `--config .local/offline.toml`）：

~~~powershell
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen --no-fail-fast
cargo build --release --frozen
cargo clippy --release --frozen --all-targets -- -D warnings
cargo test --release --frozen --no-fail-fast
~~~

将构建好的 `pairtern.exe` 复制或固定到工作树之外的稳定绝对私人目录（例如 `D:\Private Tools\pairtern\pairtern.exe`），以便跨轮次安全引用同一已固定可执行文件（含空格路径亦可安全处理）。

## 3. CLI 与配置档案升级（无账号依赖）

依据 **P0-A** 与 **P0-B**，PairTern 在 `doctor`、`develop`、`bundle`、`worktree` 与 `--print-profile` 全链路中**绝不查询**登录态、账号、订阅、用量、配额或可用模型。生成的配置模板**不包含任何凭据或 `account_sha256`**。

运行只读候选探测，在不执行未知程序、不写盘的前提下获取候选路径与哈希：

~~~powershell
$bin = 'D:\Private Tools\pairtern\pairtern.exe'
& $bin handoff doctor --print-profile | ConvertFrom-Json
~~~

`doctor --print-profile` 输出 `saved: false`、`trusted: false`、`executed_unknown_programs: false`。在创建或升级 `%USERPROFILE%\.pairtern-live\live.json` 前：

1. 独立核验 `agy.exe`、`codex.exe` 与（可选）`git.exe` 的安装来源、数字签名与 SHA-512/SHA-256 摘要。
2. 手动运行 `agy --version` 确认版本号，并将其与 `agy_sha512` 成对写入 `agy_version`。已有旧版 `live.json` 若未填写 `agy_version`，默认沿用已验证旧版本（`1.6.5`）。
3. 将 `live.json` 保存在仅当前用户可控的 `%USERPROFILE%\.pairtern-live\live.json`（位于项目仓库外）：

~~~json
{
  "agy": "C:\\path\\to\\agy.exe",
  "agy_sha512": "<128 位小写十六进制>",
  "agy_version": "1.6.5",
  "codex": "C:\\path\\to\\codex.exe",
  "codex_sha256": "<64 位小写十六进制>"
}
~~~

也可按需成对固定 `"git"` 与 `"git_sha256"`（二者必须同时存在）。旧配置中的 `"account_sha256"` 仅兼容忽略；任意层级的重复 JSON 键、位置数组与未知字段一律严格拒绝。运行时强制禁用 AGY 自动更新、`useG1Credits: false`、`modelProvider: ""`，禁止自动确认、付费回退或自动重试。

在可信 Codex 会话中运行 `doctor` 预检（需要当前会话的 `CODEX_THREAD_ID`；仅对已固定摘要的 `agy.exe` 执行 `agy --version`，不查账号或配额）：

~~~powershell
$bin = 'D:\Private Tools\pairtern\pairtern.exe'
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }
~~~

## 4. 准备干净链接工作树与稳定私人存储根目录

准备一棵**干净、独立、独占**的链接 Git 工作树，并与主仓库及稳定私人存储/派发日志目录（`--store-root <DIR>`）互不重叠。以下示例统一采用含空格路径演示安全转义：

~~~powershell
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$worktree    = 'D:\Worktrees\pairtern task 039'

New-Item -ItemType Directory -Force -Path $store, $dispatchDir | Out-Null

# 在主仓库执行：
git worktree add -b wt/task-039 "$worktree" HEAD
git -C "$worktree" status --short
~~~

- **显式 `--store-root <DIR>`**：`status`、`pending`、`simulate` 与各 `handoff` 子命令均支持在子命令前后传入；省略时完整保留原 `cwd` 默认行为。相对路径、UNC 路径、路径穿越、符号链接、目录联接点与重解析点均以退出码 `2` 零写入拒绝。
- **干净独占的真实链接工作树**：新的生产 `handoff worktree` 运行通过固定只读 Git（`--no-optional-locks`、`-c core.fsmonitor=false`、隔离环境变量，不经 Shell 也不运行项目脚本）校验规范链接身份（`rev-parse`、`worktree list --porcelain`、`commondir`、`HEAD`、`gitdir` 反向指针以及 `info/exclude`、`config`、`config.worktree`、`info/attributes` 管理文件），要求基线干净（脏树返回 `worktree_dirty`），并在 `<store_root>\.pairtern\locks\` 下持有工作树独占锁。
- **可信项目指令文件与隔离边界**：工作树模式允许链接工作树根目录下的常规非重解析 UTF-8 `AGENTS.md` 与 `GEMINI.md`；工作树内 `.gemini`、`.agent`、`.agents`、`hooks.json` 按钩子/设置风险拒绝（`workspace_hooks_or_settings`）；工作树上层祖先目录中任何指令/代理/钩子文件按祖先风险拒绝（`ancestor_context_risk`）。纯提案模式（`doctor`、`develop`、`bundle`）保持最小严格隔离。

## 5. 异步单次受限派发（Windows PowerShell）

在原可信 Codex 会话中使用 `Start-Process -WindowStyle Hidden -PassThru` **异步派发一次**（禁止 `-Wait`、禁止循环轮询、禁止重发）。子进程动态继承当前 `$env:CODEX_THREAD_ID`，将私有标准输出/错误日志写入工作树与 `.pairtern/` 之外的稳定目录，并在结束后向**同一原会话**投递固定标识符通知：

~~~powershell
if ([string]::IsNullOrWhiteSpace($env:CODEX_THREAD_ID)) {
    throw '当前可信 Codex 会话中必须存在 CODEX_THREAD_ID。'
}

$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$worktree    = 'D:\Worktrees\pairtern task 039'

New-Item -ItemType Directory -Force -Path $store, $dispatchDir | Out-Null

$dispatchId = [guid]::NewGuid().ToString('N')
$reqFile    = Join-Path $dispatchDir "worktree-$dispatchId.request.json"
$outFile    = Join-Path $dispatchDir "worktree-$dispatchId.stdout.json"
$errFile    = Join-Path $dispatchDir "worktree-$dispatchId.stderr.log"

$reqJson = @{
    worktree     = $worktree
    prompt       = 'Refine doc comments in src/query.rs without changing behavior.'
    allowed      = @('src/query.rs')
    timeout_secs = 180
} | ConvertTo-Json -Compress -Depth 4

# 将严格 JSON 以无 BOM UTF-8 写入唯一私有输入文件。
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($reqFile, $reqJson, $utf8NoBom)

# 针对 Windows PowerShell 5.1 的 Start-Process 显式引用含空格路径。
$argList = '--store-root "{0}" handoff worktree' -f $store

$proc = Start-Process -FilePath $bin `
    -ArgumentList $argList `
    -WorkingDirectory $store `
    -RedirectStandardInput $reqFile `
    -RedirectStandardOutput $outFile `
    -RedirectStandardError $errFile `
    -WindowStyle Hidden `
    -PassThru

# 仅记录后台进程句柄与私有日志路径，立即结束当前轮次。
# 严禁追加 -Wait、严禁循环轮询、严禁重发。
[pscustomobject]@{
    pid         = $proc.Id
    dispatch_id = $dispatchId
    request     = $reqFile
    stdout_log  = $outFile
    stderr_log  = $errFile
}
~~~

- **单次 P0-B 约束**：遇超时、拒绝、权限不足或支付/审批请求绝不自动重试。执行器输出中任何冲突的结构化控制/支付字段（如 `payment: {confirmation_required: true}`、`approval_request: true`、别名或嵌套在 `metadata` 中的控制键）均在接受成功前被拦截；而正常 token 用量、普通回复文本中提及计费、工作树模式下的 `0 errors` stderr 与良性非控制元数据仍正常放行。
- **严格标准输入**：上限 64 KiB，四字段必填，禁止重复或未知键；非法输入以退出码 `2`（`invalid_request`）零写入拒绝。
- **真实 Git 忽略边界**：执行后核验 `.git`/`HEAD`/管理文件稳定性，并调用固定只读 Git `status --porcelain=v1 -z --untracked-files=all --ignored=matching`（绝不执行项目脚本或外部过滤器）。在**未变更的既有规则**下已被 Git 忽略的构建/缓存产物（例如 `__pycache__/unit.pyc`、`target/`、`node_modules/` 等）不会被哈希、不计入快照上限或交付内容，也不会误报 `git_hidden_or_ignored_change`。PairTern 绝不在缺乏可信 Git 正向证据时假设不可见路径被忽略：未被证明忽略的不可见文件会以 `git_hidden_or_ignored_change` 失败；任何忽略规则漂移（修改/新增/自忽略根目录或嵌套 `.gitignore`、`.gitattributes`、`.gitmodules`，或 `info/exclude`/`config`/`config.worktree` 管理文件漂移）都会拦截新隐藏文件（`ignore_rules_hid_files` 或 `worktree_git_changed`）。当可信 Git 证据不可用时，离线回退保持保守策略。

## 6. 同会话唤醒与无轮询通知恢复

等待期间**不要循环轮询**。等待投递到**同一原会话**（`CODEX_THREAD_ID`）的固定标识符通知后再继续。队列接受（`notification_status: "accepted"`）**仅代表通知已入队**，不代表复核完成。

在唤醒后的新轮次（或会话中断后恢复，绝不重发）中，重新绑定 `$bin` 与 `$store` 并按以下只读顺序核验：

~~~powershell
$bin   = 'D:\Private Tools\pairtern\pairtern.exe'
$store = 'D:\Private Store\pairtern state'

& $bin --store-root $store pending --summary
& $bin --store-root $store pending --json

# 从唤醒通知或 `pending --json` 输出中填入 run_id：
$id = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
& $bin --store-root $store handoff inspect $id
~~~

`pending --summary` 仅输出状态计数（不含运行号；空存储为 `{"total":0,"by_state":{},"has_inconsistent":false}`），`pending --json` 列出 `run_id` 与 `verify_ack_only`，`handoff inspect` 只读核验且不重发。

## 7. 独占认领一次并持久化凭据供复核

在绑定的原会话和同一 `--store-root` 下仅认领一次；若已被认领则立即停止。将 `claim_receipt` 以无 BOM UTF-8 保存到 `.pairtern/` 与工作树之外的私有文件，以便独立复核后在后续轮次完结：

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$id          = '<RUN_ID_FROM_NOTICE_OR_PENDING>'

$grant = & $bin --store-root $store handoff claim $id | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or -not $grant.claim_receipt) {
    throw "Already claimed or unavailable"
}

$receiptFile = Join-Path $dispatchDir "claim-$id.json"
$receiptJson = $grant.claim_receipt | ConvertTo-Json -Compress -Depth 12
[System.IO.File]::WriteAllText($receiptFile, $receiptJson, [System.Text.UTF8Encoding]::new($false))

$OutputEncoding = [Text.UTF8Encoding]::new($false)
$ev = $receiptJson | & $bin --store-root $store handoff evidence $id | ConvertFrom-Json
$ev
~~~

## 8. 失败证据（位于 claim/evidence 之后）

当 `delivery_outcome` 为 `"failure"` 时，队列通知仍仅含固定标识符（绝不泄露路径、摘要或会话号）。在 `claim` -> `evidence` 之后，可同时查看兼容原有错误码的 `untrusted_delivery_evidence.development.failure`（如 `out_of_scope_change`、`deletions_not_allowed`、`content_check_failed`、`worktree_git_mismatch`、`worktree_unstable`、`provider_binding`、`control_request_rejected`）与受限的 `failure_details`（`pairtern.worktree.failure.v1`）：

- `stage`：失败阶段（`prelaunch_recheck`、`capture`、`stream_validation`、`git_verification`、`scope_check`、`content_check`、`stability_recheck`、`summary_encoding`）。
- `validated_session`：仅当 `init` 通过严格校验时才记录规范会话 UUID。
- `offending_paths`（及 `offending_paths_truncated`）：最多 16 条安全仓库相对路径。
- `baseline_digest` / `observed_digest`、`incomplete` 与安全 `detail_code`（例如解释等价性缺口的 `ignore_rules_hid_files`、`git_hidden_or_ignored_change` 或 `git_only_index_or_mode_change`）。

不含 `failure_details` 的历史失败记录继续保持可读与合法。

## 9. 独立复核

当 `delivery_outcome` 为 `"success"` 时，解析 `untrusted_delivery_evidence.development.proposal.text`。新运行输出 `pairtern.worktree.summary.v2`（历史 `pairtern.worktree.summary.v1` 继续保持可读）：

- `changes` 与 `checks`：宿主核验的 SHA-256 摘要、范围、UTF-8/无 NUL 内容检查、稳定性复检及 `git_linked_worktree_equivalent`。被忽略的构建产物绝不计入交付文件。
- `native_observation`（`pairtern.native.observation.v2`）：受限、脱敏的原生流事实（`source`、步骤关联、脱敏命令摘要、已知退出码或 `exit_code_unknown`、`sandbox_bypass_requested`、`file_mutation_after_last_command`、`benign_metadata_events`、`stderr_bytes_observed`、截断标志及脱敏不可信 `final_response_excerpt`）。**绝不解析 Shell 语法、绝不分类编译/测试、绝不声称最终验证**（恒有 `untrusted_native_observation: true`、`independent_proof: false`、`claims_final_verification: false`）。

裁决前务必亲自检查链接工作树差异（`git -C "$worktree" diff`）并独立运行可信的构建、Clippy 与测试。

## 10. 显式裁决、完结与 ACK

仅在**完成独立复核后**显式填写 `$decision`、`$reason` 与 `$evidence`——严禁硬编码接受（`delivery_outcome: "success"` 只能选 `accepted` 或 `rejected`；`delivery_outcome: "failure"` 必须选 `failure_explained`）。因第 7 节已持久化 `$receiptFile`，本步可跨轮次直接运行：

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$id          = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
$receiptFile = Join-Path $dispatchDir "claim-$id.json"

# 仅在完成独立复核后替换以下三个占位符：
$decision = '<CHOOSE: accepted | rejected | failure_explained>'
$reason   = '<CONCISE_INDEPENDENT_REVIEW_REASON>'
$evidence = '<CONCISE_INDEPENDENT_CHECK_EVIDENCE>'

if ($decision -notin @('accepted', 'rejected', 'failure_explained')) {
    throw "复核完成后必须将 `$decision 显式设为 accepted、rejected 或 failure_explained。"
}

$claimReceipt = [System.IO.File]::ReadAllText($receiptFile, [System.Text.UTF8Encoding]::new($false)) |
    ConvertFrom-Json

$OutputEncoding = [Text.UTF8Encoding]::new($false)
@{
    claim_receipt = $claimReceipt
    decision      = $decision
    reason        = $reason
    evidence      = $evidence
} | ConvertTo-Json -Compress -Depth 12 |
    & $bin --store-root $store handoff finish $id

& $bin --store-root $store handoff inspect $id
~~~

确认 `ack_status` 为 `"recorded"`。**ACK 仅表示已处理，不表示已接受。** 若 `run_state` 为 `ack_pending`（`verify_ack_only: true`），只核验记录，严禁重新复核。

## 11. 单独授权的代码集成

PairTern 绝不自动合并、提交、暂存、推送或切换 Git 分支。独立复核接受后，请由开发者另行显式授权并执行 Git 集成，将链接工作树中的已审改动合回主分支，并在下次任务前清理或重建干净工作树。

## 纯提案模式（`handoff develop` 与 `handoff bundle`）

纯文本提案模式保持严格工具拒绝（`toolPermission: "strict"`，拒绝所有工具）、冲突控制/支付请求拦截以及最小化环境/上下文隔离：

~~~powershell
$bin   = 'D:\Private Tools\pairtern\pairtern.exe'
$store = 'D:\Private Store\pairtern state'
$OutputEncoding = [Text.UTF8Encoding]::new($false)

$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin --store-root $store handoff develop | ConvertFrom-Json
$start
~~~

多文件 Rust 源码摘录提案（仅限 `src/` 与 `tests/`，最多 6 份，每份 200 行，编码后小于 32 KiB）：

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$OutputEncoding = [Text.UTF8Encoding]::new($false)

$plan = @{
    goal = 'Improve the public comments on these functions without changing behavior.'
    files = @(
        @{ path = 'src/query.rs'; first = 25; last = 45 }
        @{ path = 'src/bundle.rs'; first = 165; last = 188 }
    )
}
$package = $plan | ConvertTo-Json -Compress -Depth 5 | & $bin handoff pack
if ($LASTEXITCODE -ne 0) { throw "Review the selection" }
$start = $package | & $bin --store-root $store handoff bundle | ConvertFrom-Json

# 认领并保存 claim-$id.json 后，在裁决前验证候选改动：
$id = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
$receiptJson = [System.IO.File]::ReadAllText((Join-Path $dispatchDir "claim-$id.json"), [System.Text.UTF8Encoding]::new($false))
$receiptJson | & $bin --store-root $store handoff changes $id
~~~

## 信任边界与限制

- **P0-A 与 P0-B**：PairTern 绝不查询或修改账号、登录态、模型或配额，绝不授权、转发、确认或重试新增消费、支付或审批请求；任何账号或计费变更只能由用户本人通过官方应用或网页手动执行。
- **不构成独立证明**：内置检查仅验证文件完整性、范围与只读 Git/快照等价性；`native_observation` 仅记录不可信原生事实（`independent_proof: false`、`claims_final_verification: false`）。
- **真实忽略边界**：仅跳过由固定只读 Git 在未变更规则下正向报告为忽略的缓存路径（绝不计入交付）；缺乏 Git 忽略证据的不可见路径及由规则/管理文件漂移隐藏的路径均失败关闭；无 Git 证据时离线回退保持保守。
- **无通用 Shell 或项目脚本执行**：PairTern 仅调用带 `--no-optional-locks` 与 `core.fsmonitor=false` 的固定只读 Git 子命令，不引入通用插件、Shell 解析器、外部过滤器或项目钩子。
- **进程清理边界**：超时或失败时仅终止并回收直接子进程（未使用 Windows Job Object 清理脱离的子孙进程）。
- **本机账号信任边界**：`CODEX_THREAD_ID` 由宿主注入，`.pairtern/` 记录以明文保存在存储根目录，`%USERPROFILE%\.pairtern-live\live.json` 依赖当前 Windows 账号信任。
