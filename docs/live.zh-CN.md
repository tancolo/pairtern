# Windows 真实开发与受限工作树快速指南

[English](live.md) · 简体中文 · [交接核心](handoff.zh-CN.md) · [开发指南](development.zh-CN.md)

使用 Windows ZIP 时，解压后即可按 [README](../README.zh-CN.md) 离线试用，跳过第 2 节。准备真实协作时，先核对目标项目环境，再按第 3 节检查程序和配置。

## 永久安全边界（P0-A 与 P0-B）

- **P0-A（禁止账号、登录、模型与配额管理）**：PairTern 在 `setup`、`doctor`、`--print-profile`、`develop`、`bundle` 与 `worktree` 全链路中绝不查询或修改登录态、身份、账号、订阅、模型可用性、配额或凭据；绝不绑定账号；仅保留兼容忽略的旧键 `account_sha256`、可执行文件哈希固定以及线程/会话绑定。
- **P0-B（禁止新增消费、支付确认或自动重试）**：PairTern 绝不执行、转发、请求或确认任何新增消费、升级、续费、开启 credits/超额计费、充值、提额、切换支付方式、自动切换账号或在被拒绝后自动重试。运行时强制保持 `useG1Credits: false`、`modelProvider: ""`、终端沙箱、原生审批、工具拒绝、固定 argv 且无自动确认。执行器流中任何冲突的结构化支付、审批或控制请求（即使嵌套在 `result` 或 `metadata` 内且同时带有 `status: "SUCCESS"`）均在接受成功前按失败关闭拒绝。任何账号或计费变更只能由用户本人通过官方应用或网页手动完成。

## 1. 目标项目环境

只为目标项目准备它所需的工具链。例如，面向 Windows x64 MSVC 的 Rust 项目可在目标目录打开 Visual Studio 开发者 PowerShell，检查实际选中的工具和环境。

~~~powershell
Get-Command rustup, rustc.exe, cargo.exe, link.exe, git.exe | Select-Object Name, Source
$env:LIB -ne $null; $env:INCLUDE -ne $null
$env:PAIRTERN_RUSTFMT = (rustup which rustfmt)
~~~

目标项目可能选择不同的 Rust 版本。确认链接器来自 MSVC，并在启动原生宿主前准备环境。子进程只继承经筛选的环境。无需修改全局 PATH。

## 2. 仅从源码构建 PairTern（Rust 1.101.0，Windows x64 MSVC）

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

## 3. 选择程序与升级恢复

**本版本可配置和离线体验，真实派发暂停。** 目前没有足够证据证明某个 AGY 发行版本同时满足消费限制、原生审批和事件协议要求。新旧配置都受此限制。即使版本和摘要匹配，`provider_compatibility_unverified` 仍会阻止真实任务。下文第 4 节起的真实操作仅供理解流程。

真实协作需要 Codex 和 **Google Antigravity CLI (agy)**。桌面应用、IDE 或 Gemini CLI 不能替代 `agy.exe`。缺少时参阅 [Google 官方安装指南](https://antigravity.google/docs/getting-started/?tab=cli)。在项目外的私人目录解压 ZIP，打开普通交互式 PowerShell。

~~~powershell
$bin = (Resolve-Path .\pairtern.exe).Path
& $bin setup
~~~

可用 `setup --lang zh-CN` 或 `setup --lang en` 指定语言。默认依次检查 LC_ALL、LC_MESSAGES 和 LANG，未设置时使用英语。缺少任一程序时退出码为 1，未保存配置，仍可使用离线模拟和看板。

1. 核对安装来源、用途和完整路径。预览可单独运行 `& $bin handoff doctor --print-profile`，不执行候选、不写配置。模板只填已匹配的记录。输出包含本机路径和指纹，请勿公开。
2. 输入编号选择程序，或按 M 输入完整路径。按 Q 或直接回车取消。只有一个新候选也需要确认。确认是你信任的程序后，由你本人输入 `SAVE`。回车取消。禁止管道、重定向或静默确认。终端交互无法防止同权限进程模拟输入。
3. PairTern 自动计算 AGY SHA-512 和 Codex SHA-256。首次选择、更换 AGY、补齐旧版缺失的版本，或明确指定 `--agy` 时，确认后只运行一次所选程序的 `--version`。不执行 Codex。无需复制摘要、手查版本或编辑 JSON。

**找不到安装时**，确认文件确实存在。程序检查已有记录、筛选后的 PATH、`%LOCALAPPDATA%\agy\bin` 和有限安装目录。Codex 的当前宿主入口优先展示，不能覆盖有效记录。相同路径合并来源。当前目录里的同名文件、Git 工作树及重解析路径不作为新安装来源。自定义安装可用一个或两个参数直接定位，路径须为可信绝对路径。例如将下方示例替换为实际位置。

~~~powershell
& $bin setup --agy 'D:\CLI Tools\agy.exe' --codex 'D:\CLI Tools\codex.exe'
~~~

**升级后**，重新运行 `setup`。未变的有效配置不需确认。仅更换 Codex 时保留已记录的 AGY 版本。原位置消失时选择新位置，可在菜单中选择 3 更换 Codex，也可用 `--codex` 指定。仅版本记录异常时可用 `--agy` 重新采集。若遇上下文冲突，先按下表核查，不要清空个人设置。

配置保存在用户私有目录 `%USERPROFILE%\.pairtern-live\live.json`，依赖 Windows 用户目录的访问权限。保存前复核程序和配置，使用同目录临时文件及原子替换。失败时保留原记录。若发现并发改动，请先核对最新配置。旧版省略版本的诊断兼容值为 `1.6.5`，新配置不采用该默认值。重写时保留可选 Git 固定值，忽略并移除旧账户字段。程序指纹用于发现变化，不能证明首次来源或抵御可同时改写配置与程序的同权限主体。

### 如何读诊断

普通 PowerShell 即可运行。先看各项结果，再判断预检是否通过。

~~~powershell
$result = & $bin handoff doctor | ConvertFrom-Json
$result.doctor.checks | ConvertTo-Json -Depth 4
if ($LASTEXITCODE -ne 0 -or $result.ok -ne $true) { throw "Preflight blocked" }
~~~

- `doctor.local_ready` 仅表示本地环境、配置、程序固定和上下文通过静态检查。各项状态为 `pass`、`warning`、`fail` 或 `not_checked`。旧配置省略版本会给出警告。
- 无线程时仍返回本地结果，顶层 `ok=false`、`diagnostic_code=environment_missing`，退出码 1。请回到原可信 Codex 会话，切勿手填 `CODEX_THREAD_ID`。仅当线程及前置检查通过，才对固定程序执行一次 `--version`。
- `doctor.preflight_ok` 与顶层 `ok` 对应。成功仅表示本次预检通过。它不能证明目标工作树、远端队列、模型或消费条件可用。若版本的消费限制、审批或事件协议未经确认，请停止，不要派发。

|检查项|处理方式|
|---|---|
|profile|检查私人配置是否存在、能否读取、是否超过 8192 字节，核对 JSON 格式及摘要。|
|codex、agy、version|区分路径消失、无法访问、路径不合法、摘要变化及版本不符。先核对位置、权限和来源，不自动接受新文件。|
|instructions、hooks|分别检查 `.gemini` 与其 config 下的全局指令，以及 config 或 antigravity-cli 下的 hooks.json。不要清空个人目录。|
|settings|检查 `.gemini/antigravity-cli/settings.json`。仅允许 colorScheme、trustedWorkspaces、useG1Credits 和 modelProvider。分项原因区分格式错误、未知键、积分及提供者冲突。不得放宽消费限制。|
|workspace|检查私人根 `.pairtern-live` 及其祖先中的指令、代理目录、钩子和同名 docker.exe。实际工作树另行检查。|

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
