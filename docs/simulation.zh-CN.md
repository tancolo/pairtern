# PairTern W03 离线模拟与规则复核指南

## 1. 概述与范围

PairTern W03在 W02 v1 交接协议之上实现了确定性的离线模拟交付与独立规则复核闭环。工程仍只构建单个 Windows x64 二进制程序（`pairtern.exe`），既有的 `ptern.cmd` 启动器保持原样转发全部参数与退出码。

**W03 范围内：**
- 基于固定公历闰年任务规范的本地离线模拟执行（`correct`、`flawed`、`failure`）。
- 对已持久化交付物执行严格、独立的规则复核（对执行失败仅做失败解释，不走成功质量复核）。
- 在 `.pairtern/artifacts/<run_id>/result.json` 独占落盘交付物，并完全复用 W02 协议接口管理 `.pairtern/runs/<run_id>/`。
- 使用 SHA-256 摘要（`sha256:<64位小写十六进制>`）校验固定任务输入与落盘交付物实际字节。
- 支持 `--stop-after <delivery|claim|resolution>` 在指定步骤持久化后立即停止，便于通过 `status` 和 `pending` 观察中间状态。

**W03 范围外：**
- 真实 AI/LLM 调用、网络通信、外部命令或脚本调用、Git 操作、任务调度、真实多代理会话、自动恢复、自动返工重试、面向用户的故障注入参数或通用 `claim`/`recover` CLI 命令。

## 2. CLI 指令与参数

`pairtern` 与 `ptern`（通过同目录 `ptern.cmd` 转发）接受完全一致的命令，并保持相同的行为和退出码：

- `pairtern --help` / `-h` / `help`：显示 CLI 用法、命令分类、存储布局与退出码（只读）。
- `pairtern status <RUN_ID>`：查询单次运行的派生协议状态（严格只读，绝不创建或修改文件及目录）。
- `pairtern pending`：按运行号排序列出所有未完成或不一致的运行（严格只读，绝不创建或修改文件及目录）。
- `pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]`：在当前工作目录下执行一次离线模拟交付与规则复核闭环。

### 严格参数校验
- 每次调用在触及文件系统之前完整校验全部参数。
- 未知命令、缺失或未知场景、未知或缺失的 `--stop-after` 阶段、重复 `--stop-after` 选项、多余参数、任意路径参数或非 UTF-8 参数均立即以退出码 `2` 退出，且**零写入**。
- `simulate` 不接受任意目标路径，仅在当前工作目录的 `.pairtern/` 下写入。
- `simulate` 自动生成 Windows 安全的唯一小写运行号 `run_id`，并固定绑定标识（`task_id = task-gregorian-leap-year-v1`、`origin_thread_id = sim-origin-thread-1`、`message_id = msg-final-1`）。
- 时间戳使用合法 UTC RFC 3339 格式（按协议阶段单调递增；若系统时钟超范围则回退至明确标注的合成 UTC 基准；库接口支持注入合成时钟用于确定性测试）。

## 3. 模拟场景与独立规则复核

三种场景均针对同一固定离线任务执行：按公历闰年规则计算必测年份集合 `[2023, 2024, 1900, 2000, 2100]` 并提供完整测试覆盖。

| 场景 | 模拟执行行为 | 交付结果 | 裁决结论 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| `correct` | 完整公历规则（`% 4 == 0 && % 100 != 0 \|\| % 400 == 0`），测试覆盖 `[2023, 2024, 1900, 2000, 2100]` | `success` | `accepted` | 通过独立规则与测试覆盖核验 |
| `flawed` | 仅判断是否能被 4 整除（`% 4 == 0`），仅测试 `[2023, 2024]`，模拟器自报通过 | `success` | `rejected` | 复核器检出 `1900`（`expected false actual true`）、`2100`（`expected false actual true`）以及世纪规则漏测（`[1900, 2000, 2100]`） |
| `failure` | 模拟编译失败（`E0308`），无成功候选交付物 | `failure` | `failure_explained` | 跳过成功质量复核，仅记录结构化失败解释 |

### 复核器独立性保证
- 复核器先从磁盘校验 SHA-256 摘要与协议绑定，再读取已持久化交付物内容进行裁决。
- 复核器仅依据自身独立的预期表（`2023:false, 2024:true, 1900:false, 2000:true, 2100:false`）和公历闰年公式核验计算结果与 `tested_years` 覆盖范围。
- 严禁依据 `scenario_label`、`self_reported_passed`、`run_id`、`message_id` 或 `payload_digest` 直接放行或裁决。
- 严格拒绝缺失必测年份、错误计算值、重复计算或重复测试年份、额外冲突结果、未计算却宣称已测的年份以及漏测的必测/世纪年份。
- 每次结论都会在 `resolution.json` 中归档可核对的判据、原因与证据（CLI 仅输出摘要信息，不泄露原始交付物正文）。
- 当 `outcome = failure` 时，流程只执行失败解释（`failure_explained`），绝不进入成功质量复核。

## 4. 协议状态、中断点与查询行为

五类协议记录完全通过 W02 存储 API（`create_run`、`record_delivery`、`claim_delivery`、`record_resolution`、`record_ack`）写入，并通过 `query_status` / `query_pending` 查询派生状态。

| `--stop-after` | 已持久化记录 | 派生状态（`correct` / `flawed`） | 派生状态（`failure`） | `pending` 可见？ | 说明 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `delivery` | `run`、`result.json`、`delivery` | `awaiting_review` | `awaiting_explanation` | 是 | 交付落盘后立即停止 |
| `claim` | + `claim` | `review_claimed` | `explanation_claimed` | 是 | 模拟原线程已完成独占认领 |
| `resolution` | + `resolution` | `ack_pending` | `ack_pending` | 是 | 保留原裁决结论（`accepted` / `rejected` / `failure_explained`），提示 `verify ACK only; do not re-review` |
| *（省略）* | + `ack` | `completed` | `completed` | **否** | 仅 `status <RUN_ID>` 可查，`pending` 自动排除 |

### 顺序与失败语义保证
- 先通过 W02 `create_run` 完成独占占位，再仅模拟执行一次任务，失败或驳回均不重试。
- 在认领前、复核前以及写 ACK 前均重新从磁盘核查协议记录与 `.pairtern/artifacts/<run_id>/result.json` 的绑定和摘要。
- 必须先持久化并核实 `resolution.json` 后才允许写入 `ack.json`；保存结论失败时严禁写 ACK。
- 若写 `ack.json` 失败（或在 ACK 前检出篡改），原 `resolution.json` 保持不动，状态停留在 `ack_pending`，绝不重复复核。
- `completed` 与 `ack` 仅代表**已处理（handled）**，并不代表 `accepted`。

## 5. 退出码

| 退出码 | 含义 |
| :--- | :--- |
| `0` | 命令成功且派生状态健康，包括正常结束的 `completed`（含 `accepted`、`rejected`、`failure_explained`）以及预期的 `--stop-after` 中断状态（`awaiting_review`、`awaiting_explanation`、`review_claimed`、`explanation_claimed`、`ack_pending`） |
| `1` | 真实 I/O 错误、运行不存在、`inconsistent` 或损坏的记录/交付物、SHA-256 摘要不匹配/篡改、绑定不一致、不安全路径/大小写别名/重解析点或协议违规（保留现场证据，不静默恢复） |
| `2` | 非法 CLI 用法、未知/缺失/重复/不支持参数、非 UTF-8 参数或非法 `<RUN_ID>`（**零写入**） |

## 6. 文件布局与交付物结构

全部数据均保存在 `<cwd>/.pairtern/` 目录下：

```text
.pairtern/
  runs/
    <run_id>/
      run.json
      delivery.json
      claim.json
      resolution.json
      ack.json
  artifacts/
    <run_id>/
      result.json
```

- `.pairtern/runs/<run_id>/*.json`：完全由 W02 存储 API 管理，W03 代码绝不直接自写五类协议文件。
- `.pairtern/artifacts/<run_id>/result.json`：成功与失败均按严格结构（`deny_unknown_fields`）写入，绑定 `version`、`run_id`、`task_id`、`origin_thread_id`、`message_id`、`input_digest`、`outcome`、仅作说明的 `scenario_label`、`produced_at` 以及带标签的 `payload`（`success_candidate` 或 `execution_failure`）。
- 交付物目录与 `result.json` 均采用独占创建（临时文件 + `sync_all()` + 原子 `hard_link`），禁止覆盖；读回强制执行 1 MiB 长度上限（`MAX_ARTIFACT_BYTES`）。
- 路径遍历强制要求安全小写 `RunId`、逐级精确大小写匹配（拒绝 `RESULT.JSON` 等大小写别名），并拒绝符号链接、NTFS 目录联接（junction）及重解析点（reparse points）。

## 7. SHA-256 摘要作用、安全模型与局限

- **SHA-256 摘要作用**：`input_digest` 对规范化的固定任务输入字节计算 SHA-256，`payload_digest` 对落盘到 `.pairtern/artifacts/<run_id>/result.json` 的实际字节计算 SHA-256（格式 `sha256:<64位小写十六进制>`）。在认领/复核前及 ACK 前重新读取磁盘字节计算摘要，可及时检出缺失、截断、损坏或直接修改的交付物。
- **摘要不是认证**：SHA-256 摘要仅提供本地完整性校验，**不是**密码学签名、访问控制或身份认证；无法防御拥有本地写权限并同时改写协议记录与交付物的攻击者。
- **可信本地文件系统假设**：与 W02 一致，W03 假设运行在可信单用户本地 Windows NTFS 工作区上。基于路径的标准文件系统检查无法完全消除并发本地进程在元数据检查与打开之间造成的 OS 级 TOCTOU 竞争。
- **内部可测性与 CLI 边界**：通过内部 Rust trait（`ProtocolBackend`、`StageHook`、`SimulationClock`）支持自动化测试覆盖写失败、碰撞与中途篡改场景；CLI 严禁暴露面向用户的故障注入参数或通用认领/恢复子命令。
- **W03 局限**：不包含真实 AI 调用、网络 I/O、外部命令执行、Git 自动化、任务调度或自动恢复。
