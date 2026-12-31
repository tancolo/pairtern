# PairTern W02 协议规范（v1）

## 1. 概述与范围

PairTern W02 定义了面向 Windows x64 单人开发者工作流的 v1 交接协议、不可变本地持久化以及只读查询 CLI。工作区构建单个 Rust 2024 Cargo 包，仅产出一个可执行文件：`pairtern.exe`。

**W02 范围内：**
- 带严格模式校验的强类型 v1 协议记录（`version = 1`，拒绝未知字段）。
- `.pairtern/runs/<run_id>/` 下的不可变本地持久化，由可信调用方显式传入 `base_path`、标识符与摘要。
- 原子独占创建、交付去重、绑定校验以及 Windows 路径与重解析点安全防护。
- 只读状态推导与 CLI 查询（`pairtern --help`、`pairtern status <RUN_ID>`、`pairtern pending`）。

**W02 范围外：**
- W03 仿真、真实 AI 调用、启动子代理、网络通信、自动恢复、调度、Git 命令、伪造鉴权、哈希计算或自动修复。

## 2. 部署与命令启动器

PairTern 仅作为**单一二进制文件**（`pairtern.exe`）交付，**不提供第二个二进制文件**，也**不执行自动安装**。

- 宿主单独提供 `ptern.cmd`，这是一个轻量级 Windows 启动脚本，负责将所有命令行参数与退出码直接转发给同目录的 `pairtern.exe`。
- 请将 `pairtern.exe` 与 `ptern.cmd` 放入 `PATH` 中的同一目录。
- 配置到 `PATH` 后，即可同时使用 `pairtern` 或 `ptern` 调用只读 CLI（例如 `pairtern pending` 或 `ptern status <RUN_ID>`）。

## 3. 存储布局与文件系统安全

记录存储在本地 `<base_path>/.pairtern/runs/<run_id>/` 下（CLI 默认使用当前工作目录作为 `<base_path>`，也可通过 `--store-root <DIR>` 显式指定绝对私人目录；库 API 显式接收 `<base_path>`）。

每个运行目录最多包含五个不可变 JSON 文件：
1. `run.json`
2. `delivery.json`
3. `claim.json`
4. `resolution.json`
5. `ack.json`

### 3.1 原子独占持久化
- 已存在的记录文件**永不覆盖**。
- 新记录先写入运行目录内的唯一临时文件，通过 `sync_all()` 刷盘后再通过 `hard_link` 原子提交，确保并发竞争方不会互相覆盖，且读取方不会看到本进程产生的半写入文件。
- 对 I/O 错误及磁盘上已有的部分写入/损坏文件采取保守处理；PairTern **绝不执行静默修复或自动修复**。

### 3.2 路径与 Windows 标识符安全
为保护 Windows NTFS 本地存储，`RunId` 与存储遍历强制执行以下规则：
- `RunId` 仅允许小写 ASCII 规范形式（`[a-z0-9][a-z0-9._-]{0,127}`），防止 Windows 大小写别名冲突（如 `Run-1` 与 `run-1`）。
- 拒绝路径穿越（`.`、`..`、内嵌 `..`）、绝对路径、盘符前缀、路径分隔符（`/` 与 `\`）、末尾点号或空格以及 NTFS 备用数据流（`:`）。
- 拒绝 Windows 保留设备名及其变体（`CON`、`PRN`、`AUX`、`NUL`、`CLOCK$`、`CONIN$`、`CONOUT$`、`COM0`–`COM9`、`LPT0`–`LPT9`），包括带后缀的形式（如 `con.txt` 或 `nul.json`）。
- 对 `.pairtern`、`runs`、`<run_id>` 以及五个规范 JSON 文件名执行精确大小写目录项核验。
- 在存储根路径、存储内祖先节点（`.pairtern`、`.pairtern/runs`、`<run_id>`）以及叶子记录文件上检测并拒绝符号链接、NTFS 目录联接（junction）及一切重解析点（reparse point）。
- 目录列举（`pending`）通过 `symlink_metadata` 检查元数据，**绝不跟随链接**。

### 3.3 可信本地文件系统假设
- W02 假设运行在可信的单用户本地 NTFS 工作区中，且由可信进程内调用方提供准确的标识符与内容摘要（W02 不执行伪造鉴权或哈希计算）。
- `<base_path>` 之上的祖先目录由操作系统与用户控制并视为可信；PairTern 校验 `<base_path>` 本身及 `.pairtern/` 下的全部节点。
- 在标准基于路径的 Windows API 之上，若本地恶意行为者在元数据检查与文件打开之间并发篡改目录，仍存在固有的操作系统级 TOCTOU 窗口。

## 4. 协议 v1 记录与不变量

所有记录均要求 `version: 1`、严格 JSON 字段匹配（`deny_unknown_fields`）、非空校验字段及 RFC 3339 时间戳。W02 每个运行仅允许一次授权尝试与一次逻辑最终交付。

### 4.1 `run.json`（`RunRecord`）
由 `create_run` 创建的不可变根绑定：
- `version`（`u32`，必须为 `1`）
- `run_id`（`RunId`，唯一小写安全标识符）
- `task_id`（`TaskId`）
- `origin_thread_id`（`ThreadId`）
- `input_digest`（`Digest`）
- `created_at`（`Timestamp`，RFC 3339）

### 4.2 `delivery.json`（`DeliveryRecord`）
由 `record_delivery` 写入的最终交付记录：
- `version`、`run_id`、`task_id`、`origin_thread_id`、`input_digest`（必须与 `run.json` 一致）
- `message_id`（`MessageId`，单次逻辑交付的稳定标识）
- `outcome`（`"success"` | `"failure"`）
- `payload_digest`（`Digest`）
- `delivered_at`（`Timestamp`）

**去重规则（按 `run_id + message_id` 键控）：**
- 完全一致的重放（相同 `message_id` 且证据与字段完全一致）保持**幂等**（`DeliveryStatus::DuplicateIdempotent`），不修改 `delivery.json`。
- 相同 `message_id` 但证据发生变化（`outcome`、`payload_digest`、`delivered_at` 或运行绑定不同）按冲突拒绝（`ConflictingDuplicateDelivery`）。
- 同一运行的不同 `message_id` 作为第二次逻辑结果被拒绝（`SecondLogicalDelivery`）。
- 不进行任何隐式重放。

### 4.3 `claim.json`（`ClaimRecord`）
由 `claim_delivery` 写入的独占认领记录：
- `version`、`run_id`、`task_id`、`origin_thread_id`、`message_id`、`delivery_outcome`、`payload_digest`（必须与 `run.json` 和 `delivery.json` 一致）
- `claimed_at`（`Timestamp`）

**认领规则：**
- 仅与 `run.json` 一致的原发线程 `origin_thread_id` 可以认领，且必须匹配 run、message、outcome 与 `payload_digest`。
- 采用原子独占创建（禁止先检查存在再覆盖）。即使重启或跨并发线程/进程，重复认领一律拒绝；并发竞争认领时严格只有一个胜出者。

### 4.4 `resolution.json`（`ResolutionRecord`）
由 `record_resolution` 写入的不可变结论记录：
- `version`、`run_id`、`task_id`、`origin_thread_id`、`message_id`、`delivery_outcome`、`payload_digest`（必须与 `run.json`、`delivery.json`、`claim.json` 一致）
- `decision`（`"accepted"` | `"rejected"` | `"failure_explained"`）
- `reason`（`NonEmptyText`）
- `evidence`（`NonEmptyText`）
- `resolved_at`（`Timestamp`）

**结论规则：**
- 仅在原发线程完成匹配认领（`claim.json`）后才允许写入。
- 当 `outcome = "success"` 时：仅允许 `accepted` 或 `rejected`。
- 当 `outcome = "failure"` 时：仅允许 `failure_explained`（拒绝 `accepted` 与 `rejected`）。
- `reason` 与 `evidence` 必须非空且不含控制字符。
- 必须在任何 ACK 之前持久化并刷盘。

### 4.5 `ack.json`（`AckRecord`）
由 `record_ack` 写入的最终处理确认记录：
- `version`、`run_id`、`task_id`、`origin_thread_id`、`message_id`、`payload_digest`（必须与前置记录一致）
- `resolution_decision`（必须与 `resolution.decision` 一致）
- `resolved_at`（必须与 `resolution.resolved_at` 一致）
- `acknowledged_at`（`Timestamp`）

**ACK 语义：**
- 在 `resolution.json` 持久化之前的提前 ACK 一律拒绝（`InvalidOrder`）。
- **ACK 仅表示已处理（handled）**：确认原发线程已持久化并收口其结论（`accepted`、`rejected` 或 `failure_explained`）。ACK **不表示已接受（accepted）**，也**不表示仅已查看（seen）**。

## 5. 状态推导与待处理投影

状态严格由磁盘上实际经过校验的记录推导：

| 状态 | 已存在记录 | 是否进入 `pending` | 含义与下一步动作 |
| :--- | :--- | :--- | :--- |
| `created` | `run` | 是 | 等待最终交付 |
| `awaiting_review` | `run`、`delivery(success)` | 是 | 原发线程需认领并评审成功交付 |
| `review_claimed` | `run`、`delivery(success)`、`claim` | 是 | 已认领；需持久化 `accepted` 或 `rejected` |
| `awaiting_explanation` | `run`、`delivery(failure)` | 是 | 原发线程需认领并说明失败交付 |
| `explanation_claimed` | `run`、`delivery(failure)`、`claim` | 是 | 已认领；需持久化 `failure_explained` |
| `ack_pending` | `run`、`delivery`、`claim`、`resolution` | 是 | 保留原有结论；仅核验并写入 ACK（禁止重新评审） |
| `completed` | `run`、`delivery`、`claim`、`resolution`、`ack` | **否** | 已处理并确认（含已确认的 `rejected` 与 `failure_explained`） |
| `inconsistent` | 损坏、半写入、乱序、绑定不匹配或不安全项 | 是 | 显式暴露错误；需人工检查 |

- `pending` 按 `run_id`/目录名确定性排序输出。
- 无效或损坏项绝不会静默忽略或误判为正常；健康条目与错误条目并行保留显示。
- `ack_pending` 显式保留已持久化的 `resolution` 结论，并提示操作者仅核验/记录 ACK，严禁重新评审。

## 6. 只读 CLI 参考

支持的命令（全部严格只读，绝不创建或修改任何目录或记录）：

- `pairtern --help`（或 `ptern --help`）：显示用法与退出码说明。
- `pairtern [--store-root <DIR>] status <RUN_ID>`（或 `ptern [--store-root <DIR>] status <RUN_ID>`）：查看单个运行的推导状态、标识、结论、ACK 状态及可执行建议。
- `pairtern [--store-root <DIR>] pending`（或 `ptern [--store-root <DIR>] pending`）：按确定性顺序输出所有未完成及不一致的运行。

- `pairtern pending --summary` 输出单个 JSON 对象，含待办总数 `total`、各状态数量 `by_state` 和不一致标志 `has_inconsistent`。仅列出实际存在的待办状态，省略已完成任务及所有标识符。不一致条目仍计数，退出码为 1。查询错误与 `--json` 相同，两种格式不能混用。
- `pairtern pending --json` 在标准输出返回一个 JSON 对象。空目录返回 `{"entries":[],"has_inconsistent":false}`。不传选项时保留原有文本格式。

每项只含 `run_id`、`state`、`verify_ack_only` 和 `issue_count`。若 `verify_ack_only` 为真，说明裁决已保存，只核查 ACK，禁止重新复核。存在不一致条目时，`has_inconsistent` 为真，退出码为 1，其他条目仍保留。目录或存储查询失败时，退出码为 1，输出仅含 `error` 字段，值为 `cwd_unavailable` 或 `pending_unavailable`。条目名须当作不可信数据处理，列表本身不授予认领权限。

在 Rust 库 API 中，`PendingReport::total_issue_count(&self) -> usize` 用于汇总所有待处理条目的问题总数，且无论条目状态或标志如何，重复的问题消息均分别计数。该 Rust 方法独立于 `pairtern pending --json` 中保持不变的单条目 `issue_count` 字段，也不会改变 `pairtern pending --summary` 或任何 CLI 输出。

同样在 Rust 库 API 中，`PendingReport::entries_with_issues(&self) -> usize` 统计 `issues` 非空的待处理条目数，无论存在重复问题消息、条目状态、标志或重复 `run_key`，每个受影响条目均只计数一次。与累加全部问题消息总数的 `total_issue_count` 不同，`entries_with_issues` 仅反映受影响的条目数，且 `pairtern pending --summary` 及其他 CLI 输出均保持不变。

W02 不提供 `claim`、`finish` 或任何写入子命令。

### 缺失目录与错误行为
- 缺失 `.pairtern` 根目录时：`pairtern pending` 输出空结果（`No pending runs.`）并以退出码 `0` 成功返回，且不创建任何目录；`pairtern status <RUN_ID>` 输出错误并以退出码 `1` 返回。
- 非法 CLI 参数、未知命令或非法 `<RUN_ID>`：输出清晰的英文错误并以退出码 `2` 返回（绝不 panic）。
- 检测到损坏/不一致的运行或存储错误：显式展示问题并以退出码 `1` 返回。
- CLI 输出绝不打印原始 payload、prompt 或敏感密钥。
