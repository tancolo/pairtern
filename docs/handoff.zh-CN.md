# PairTern 交接核心库指南

[English](handoff.md) · 简体中文 · [PairTern](../README.zh-CN.md)

## 概述

真实任务参见[真实开发交接](live.zh-CN.md)。Windows 上可用 `handoff doctor` 预检，通过 `handoff develop` 发送一次文本任务。模拟命令 `start` 单独保留。两种任务共用以下复核协议。绑定的来源会话独占认领运行，按原始标准检查证据并提交复核结论。PairTern 校验已保存的结论后再写入确认记录（ACK）。

本指南同时涵盖 **Rust 库 API** 与 **`ptern handoff` CLI 接口**（通过现有的 `pairtern.exe` 与 `ptern.cmd` 启动器调用）。模拟命令 `start` 在 Windows 下的真实宿主通知发送当前仍由策略**默认关闭**（启动前预检零写入拒绝），非 Windows 平台直接拒绝，且绝不回退到 `MockHost`。

## CLI 接口（`ptern handoff`）

所有交接 CLI 操作默认以当前工作目录（`cwd`）作为 `.pairtern/` 根目录，也可通过可选的 `--store-root <DIR>` 显式指定稳定私人存储根目录（子命令前后均可传入；相对路径、UNC 路径、路径穿越、符号链接、联接点与重解析点均以退出码 `2` 零写入拒绝）。来源身份严格从环境变量 `CODEX_THREAD_ID` 经 `pairtern::trusted::OriginBinding::resolve` 解析（不支持参数覆盖或默认身份；离线的 `handoff pack` 与 `handoff doctor --print-profile` 无需 `CODEX_THREAD_ID`，普通 `handoff doctor` 可在缺线程时返回本地检查，但完整预检仍失败），并在标准输出返回**单个 JSON 对象**。

### 子命令

- `ptern handoff doctor [--print-profile]`：仅核验固定摘要的可执行文件、上下文隔离与已确认的 AGY CLI 版本，绝不查询登录态、账号、用量、配额或可用模型。加上 `--print-profile` 仅输出候选路径与 SHA-512/SHA-256 哈希（仅匹配已有固定摘要时显示版本），不自动信任、不保存 `live.json`，也绝不执行未知程序。
- `ptern handoff worktree`：在经固定只读 Git（`--no-optional-locks`、`core.fsmonitor=false`）与独立有界快照校验的干净独占真实链接 Git 工作树中运行单次受限 Gemini 回合；成功文件交付写入 `pairtern.worktree.summary.v2` 受限脱敏原生事实（`independent_proof: false`、`claims_final_verification: false`），失败时在 `claim`/`evidence` 之后记录安全错误码及受限 `failure_details`，而队列通知始终仅含固定标识符。
- `ptern handoff start <correct|flawed|failure>`：仅委托 Windows `pairtern::native::start`（非 Windows 直接拒绝，禁止回退到 `MockHost`）。当前真实发送未启用，启动前策略预检直接以退出码 `1` 拒绝且零写入。若交付已落盘但宿主通知未被接受（例如 `LaunchBlocked`），则保留 `run_id`、交付记录与回执状态并以退出码 `1` 返回。
- `ptern handoff inspect <RUN_ID>`：通过 `inspect_handoff_notification` 只读核验持久化通知与运行状态，绝不重发。
- `ptern handoff claim <RUN_ID>`：通过 `claim_handoff` 独占认领已交付运行；仅首次成功认领时输出 `claim_receipt`。
- `ptern handoff evidence <RUN_ID>`：从 stdin 读取 `ClaimReceipt` JSON 对象（上限 64 KiB，严格类型反序列化，拒绝重复键、未知键与尾随数据，且凭证中的 `run_id` 必须与参数一致），返回原始任务标准与明确标记为不可信的交付证据，不含预计算答案或场景标签。
- `ptern handoff finish <RUN_ID>`：从 stdin 读取 `{claim_receipt, decision, reason, evidence}` JSON 对象（上限 64 KiB，严格校验，拒绝空白理由或证据，且 `run_id` 必须一致），按 `ExternalReviewSubmission` 提交给 `finish_handoff`。失败交付仅允许 `failure_explained`；被拒绝的候选同样可以成功归档并返回退出码 `0`。若运行已裁决但缺失 ACK（`ack_pending`），仅报告待核查（`ack_pending_verify_only` / `verify_ack_only: true`），禁止重复复核。

### 输出字段、诊断与退出码

每次 `ptern handoff` 调用均输出单个 JSON 对象，严格区分以下四个独立状态维度，未知值绝不推断：

- `delivery_outcome`：`success`、`failure` 或 `unknown`
- `notification_status`：`accepted`、`rejected`、`uncertain` 或 `unknown`（当回执缺失或操作报告未包含通知回执时保持 `unknown`，例如 `finish`）
- `review_status`：`not_started`、`awaiting_review`、`awaiting_explanation`、`review_claimed`、`explanation_claimed`、`accepted`、`rejected`、`failure_explained`、`resolved`、`inconsistent` 或 `unknown`
- `ack_status`：`not_recorded`、`pending_verify_only`、`recorded`、`inconsistent` 或 `unknown`

错误诊断仅输出固定短码 `diagnostic_code`，不回显原始输入、环境变量、可执行文件路径、完整本地路径或底层报错文本。

- 退出码 `0`：操作成功（包含 `rejected` 候选与 `failure_explained` 归档）。
- 退出码 `1`：身份、运行状态、协议或宿主错误（包含启动前策略拒绝与交付后通知未接受）。
- 退出码 `2`：非法 CLI 用法、非法参数或运行号、畸形或凭证 `run_id` 不匹配的 stdin（零写入）。

### 工具漂移边界行为

模拟命令 `start` 的真实宿主发送继续保持关闭，PairTern 也不实现工具更新器。以下两类宿主启动边界已纳入规则与离线测试替身验收（测试通过 `pairtern::trusted::start_with_transport` 注入）：

1. **启动前策略拒绝（`Preflight`）**：退出码 `1`，`diagnostic_code` 为 `"start_preflight_blocked"`，`.pairtern/` 下零运行写入，不回显可执行文件路径或原始诊断。
2. **已交付后 `LaunchBlocked`**：退出码 `1`，`diagnostic_code` 为 `"notification_rejected"` 且 `notification_reason_code` 为 `"launch_blocked"`，完整保留 `run_id`、交付记录与拒绝回执 `receipt.json`。随后多次调用 `ptern handoff inspect <RUN_ID>` 仅做只读校验，不增加传输调用次数、`receipt.json` 字节完全不变、不给出自动重试指令，也不回显可执行文件路径或原始诊断。

真实派发目前受兼容性门槛阻断。以下真实任务示例仅供参考。选择或更新程序请在交互终端运行 `ptern setup`，参阅[配置与诊断](live.zh-CN.md)。

### CLI 使用示例（`ptern handoff`）

```powershell
# 仅从原可信 Codex 会话运行。不要手填或覆盖 CODEX_THREAD_ID。

# 当前真实发送策略未启用：此命令以退出码 1 拒绝且零写入。
ptern handoff start correct

# 针对 cwd/.pairtern/ 下已有的交接运行：
ptern handoff inspect <RUN_ID>

# 独占认领一次，并将输出的 claim_receipt 原样通过 stdin 传入 evidence：
$claim = ptern handoff claim <RUN_ID> | ConvertFrom-Json
$claim.claim_receipt | ConvertTo-Json -Compress | ptern handoff evidence <RUN_ID>

# 通过 stdin 提交独立外部复核结论：
@{
  claim_receipt = $claim.claim_receipt
  decision = "accepted"
  reason = "All five leap-year checks matched the original criteria."
  evidence = "Verified 2023, 2024, 1900, 2000, and 2100 against Gregorian rules."
} | ConvertTo-Json -Depth 5 -Compress | ptern handoff finish <RUN_ID>
```

## 公共库 API

所有交接相关类型与入口函数均在 `pairtern` crate 根部重新导出，并按三个模块组织：

- **`pairtern::host`**：
  - `SessionUuid`：由显式宿主会话标识派生并规范化的标准小写非零 UUID。
  - `HostContext`：每次交接调用必须显式传入的可信宿主身份上下文（包含 `SessionUuid` 与 `ThreadId`），拒绝缺失、非法、全零或模拟来源标识。
  - `EventId`：基于不可变运行与交付字段确定的版本化事件标识（`evt-v1-<sha256-hex>`）。
  - `SafeReasonCode`：用于通知回执的受限小写 ASCII 原因码。
  - `NotificationEvent`：仅包含已校验标识符与固定安全提示语的不可变通知事件。
  - `HostDispatchResult`：宿主队列派发结果（`Accepted`、`Rejected`、`Timeout`、`Unknown`）。
  - `NotificationHost` 与 `MockHost`：可注入宿主通知 trait 与确定性的进程内模拟宿主实现。
- **`pairtern::notification`**：
  - `NotificationIntentRecord`（`intent.json`）与 `NotificationReceiptRecord`（`receipt.json`）。
  - `NotificationReceiptStatus`（`Accepted`、`Rejected`、`Uncertain`）、`UncertainReason`（`Timeout`、`Unknown`）与 `NotificationReceiptState`（`Recorded`、`MissingUnknown`）。
  - `compute_event_id`、`build_safe_notification_message`、`notification_dir`、`intent_path`、`receipt_path`。
- **`pairtern::handoff`**：
  - `start_handoff` / `start_handoff_with_deps`：独占预留新运行、仅执行一次模拟任务、持久化 `result.json` 与 `delivery.json`、从磁盘复核两者、在通知绑定来源之前先独占持久化 `intent.json`，随后再持久化 `receipt.json`。
  - `dispatch_handoff_notification` / `dispatch_handoff_notification_with_deps` 仅校验已有状态，返回 `dispatched_now = false`。缺失意图记录时返回错误。只有启动函数会创建意图记录并调用宿主。
  - `inspect_handoff_notification` / `inspect_handoff_notification_with_deps`：只读检查持久化通知记录，绝不触发重发。
  - `claim_handoff` / `claim_handoff_with_deps`：由绑定来源独占认领已交付运行，并向唯一胜出者返回确定性的 `ClaimReceipt`。
  - `load_review_evidence` / `load_review_evidence_with_deps`：从磁盘重新校验全部记录与 `ClaimReceipt`，返回包含原始任务标准与不可信交付数据的 `ReviewEvidenceBundle`（绝不提供预计算裁决或场景标签）。
  - `finish_handoff` / `finish_handoff_with_deps`：接收调用方提供的 `ExternalReviewSubmission`（`ClaimReceipt`、`ResolutionDecision`、非空 `reason` 与 `evidence`），写入 `resolution.json`，从磁盘逐项复核所有持久化记录与产物字节摘要后再写入 `ack.json`。

## 使用流程与示例

每个阶段均接收显式 `HostContext` 并直接从磁盘重新读取与校验状态，因此跨独立进程调用无需共享内存状态：

```rust
use std::path::Path;
use pairtern::{
    ExternalReviewSubmission, HandoffStartOptions, HostContext, MockHost, NonEmptyText,
    ResolutionDecision, SimulationScenario, claim_handoff, finish_handoff,
    load_review_evidence, start_handoff,
};

fn run_offline_handoff(store_root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let host_ctx = HostContext::new(
        "11111111-2222-4333-8444-555555555555",
        "origin-thread-alpha",
    )?;
    let host = MockHost::accepting();

    // 1. 预留运行、执行一次模拟任务、持久化交付并通知绑定来源。
    let started = start_handoff(
        store_root,
        &host_ctx,
        HandoffStartOptions::new(SimulationScenario::Correct),
        &host,
    )?;

    // 2. 绑定来源独占认领交付。
    let grant = claim_handoff(store_root, &host_ctx, &started.run_id)?;

    // 3. 绑定来源以不可信数据形式读取已校验的交付证据。
    let bundle = load_review_evidence(store_root, &host_ctx, &grant.claim_receipt)?;
    let candidate = bundle.untrusted_evidence.success_candidate().ok_or("expected success")?;
    let expected = [(2023, false), (2024, true), (1900, false), (2000, true), (2100, false)];
    let matches = candidate.computed_results.len() == expected.len()
        && expected.iter().all(|&(year, leap)| {
            candidate.tested_years.contains(&year)
                && candidate.computed_results.iter().any(|r| r.year == year && r.is_leap == leap)
        });
    let (decision, reason) = if matches {
        (ResolutionDecision::Accepted, "All five results and coverage checks passed.")
    } else {
        (ResolutionDecision::Rejected, "A required answer or coverage check failed.")
    };

    // 4. 外部复核方提供独立裁决、理由与证据。
    let finished = finish_handoff(
        store_root,
        &host_ctx,
        ExternalReviewSubmission {
            claim_receipt: grant.claim_receipt,
            decision,
            reason: NonEmptyText::new(reason)?,
            evidence: NonEmptyText::new("Compared answers and reported coverage for 2023, 2024, 1900, 2000 and 2100.")?,
        },
    )?;

    assert_eq!(finished.resolution.decision, decision);
    Ok(())
}
```

## 磁盘文件与状态布局

所有持久化状态均位于 `<base_path>/.pairtern/` 目录下：

- **协议记录**（`.pairtern/runs/<run_id>/`）：仅存放规范协议文件（`run.json`、`delivery.json`、`claim.json`、`resolution.json`、`ack.json`），绝不向 `runs/<run_id>/` 写入通知文件或其他额外文件。
- **交付产物**（`.pairtern/artifacts/<run_id>/result.json`）：通过 SHA-256 摘要与 `delivery.json` 绑定的不可变交付载荷。
- **通知记录**（`.pairtern/notifications/<run_id>/`）：
  - `intent.json`：在调用 `NotificationHost::notify_origin` **之前**独占持久化。即使存在并发请求、滞后重放或 `receipt.json` 缺失，也严格保证至多通知一次且不重发。
  - `receipt.json`：在 `NotificationHost::notify_origin` 返回**之后**单独持久化，记录 `accepted`、`rejected` 或 `uncertain`（`timeout` / `unknown`）以及安全原因码与耗时元数据。
  - `receipt_conflict.json` 记录实际宿主结果和冲突回执的摘要。启动操作报错并保留原回执。存在已验证的冲突时，检查和认领均失败，公开派发接口报告 `MissingUnknown`，不会重发。

通知结果与交付结果相互独立：即使宿主队列拒绝或超时，`delivery.json` 与 `result.json` 仍完整保留，运行保持待处理状态（`awaiting_review` 或 `awaiting_explanation`）。收到 `accepted` 通知回执**不等于**认领（claim）或确认（ACK）。若绑定来源在 `receipt.json` 落盘前即被唤醒，在意图和其他必需记录校验通过后仍可认领并完成复核，缺失的回执记为 `MissingUnknown` 且不会触发重发。

## 安全模型与不变量

- **认领校验**在写入前和发放凭证前分别检查运行目录。首次检查发现异常条目时不会创建认领记录。后续变化可能使认领记录已落盘，但调用方拿不到凭证。
- **本地可信调用方假设**：每次操作均由调用方显式注入 `HostContext`；PairTern 不声称认证操作系统用户，不探测环境变量或外部会话，也不维护全局可变上下文。
- **模拟来源隔离**：交接上下文禁止使用独立模拟流程的默认来源常量；普通模拟流程产生且缺少交接 `intent.json` 的运行无法通过交接 API 认领。
- **固定安全通知文案**：`NotificationEvent.message` 仅由固定常量指令与已校验标识符（`event_id`、`run_id`、`task_id`、`message_id`）拼接而成，并明确声明事件仅为提示信息、不构成新授权；绝不插值产物内容、场景标签、预期裁决、本地路径或不可信宿主输出。
- **与认领绑定的完整性凭证**：`ClaimReceipt` 独立于 `NotificationReceiptRecord`，其 `binding_digest` 是对包含 `claim.json` 在内的不可变持久化记录计算的确定性 SHA-256 绑定摘要（属于完整性绑定而非密钥），并在每次读取证据与提交完成时依据磁盘记录重新计算校验。
- **独立外部裁决**：`load_review_evidence` 仅返回原始任务标准与不可信交付载荷，不包含预计算裁决或场景标签。失败交付不存在成功候选且仅允许 `FailureExplained`；成功交付仅允许 `Accepted` 或 `Rejected`。
- **裁决与 ACK 的失败关闭校验**：`finish_handoff` 在写入前先冻结完整的预期 `ResolutionRecord`，写入后同时校验返回值与重新读取的 `resolution.json`（涵盖 `decision`、`reason`、`evidence` 与 `resolved_at` 等全部字段），再重新校验交付、认领、意图、`ClaimReceipt` 与 `result.json` 原始字节，并在最终校验与 `record_ack` 之间不插入任何可注入回调。裁决失败时绝不写入 ACK；ACK 失败时保留 `resolution.json` 与 `ack_pending`（仅核验 ACK，不重复复核），已完成或已裁决的运行不可再次完成。
- **Windows 本地路径与严格 JSON 防护**：校验 `base_path` 及其祖先目录不存在符号链接、联接点或重解析点；强制精确大小写匹配；限制记录体积；拒绝非顶层对象、未知字段及任意层级的重复 JSON 键；通过独占 `create_new` 临时文件同步刷盘并硬链接提交，绝不覆盖已有记录，且仅清理自身创建的临时文件。

## 面向后续宿主适配器的设计说明

后续宿主适配器可在不修改核心协议逻辑的前提下直接复用本库：

1. 由宿主运行时提取会话 UUID 与来源线程标识，并在每次调用时显式构造 `HostContext`。
2. 实现 `NotificationHost` trait，在 `notify_origin` 中仅向绑定来源投递 `NotificationEvent`，并将队列结果严格映射为 `HostDispatchResult`（`Accepted`、`Rejected`、`Timeout` 或 `Unknown`）与受限 `SafeReasonCode`，避免把原始标准输出或诊断文本写入持久化记录。
3. 调用 `start_handoff` 执行并交付任务；当绑定来源（即便在新进程中）响应处理时，依次调用 `claim_handoff`、`load_review_evidence`，完成独立复核后调用 `finish_handoff`。

## 适用范围与当前限制

- **模拟命令与库核心**：`ptern handoff` 在库核心之上提供 `start`、`inspect`、`claim`、`evidence`、`finish` 五个子命令。其中 `start` 仅调用 Windows 原生入口，真实宿主通知发送当前仍由策略关闭（预检以退出码 `1` 零写入拒绝，非 Windows 直接拒绝且不回退到 `MockHost`）；离线测试通过 `pairtern::trusted::start_with_transport` 注入传输替身。
- **无额外控制入口与工具更新器**：不提供重发、重试、自动恢复、解锁、自动裁决或内置工具更新器。
- **离线模拟**：不联网、不执行 Git 操作，也不处理真实凭据。
- **不自动恢复**。读取通知状态（`inspect`）绝不会重发通知或修改 `receipt.json`。宿主至多被调用一次，无法保证崩溃时消息必达，也无法防止文件系统被恶意修改。
