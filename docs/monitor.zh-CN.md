# PairTern 离线观测与终端视图指南（Phase 1）

[English](monitor.md) · 简体中文 · [PairTern](../README.zh-CN.md)

PairTern 观测模块为 Windows 个人开发者提供严格只读、厂商中性的任务快照（`monitor-snapshot`）和每 2 秒刷新的终端视图（`monitor --cli`），用于解决异步隐藏派发期间无法观察进展的问题，全程不轮询 AI 接口、不联网、不写入任何正式协议记录。

## 分层架构（L0 / L1 / L2）

- **L0 · 正式协议事实（唯一真源）**：复用 `<store_root>/.pairtern/runs/<run_id>/` 下的正式记录、`.pairtern/artifacts/<run_id>/result.json` 的严格哈希与绑定校验，以及 `.pairtern/notifications/<run_id>/` 通知记录。观测模块绝不在 `runs/<run_id>/` 内新增任何文件，也不改变正式记录白名单与绑定约束。正式状态（`inconsistent`、`completed`、`ack_pending`、`review_claimed`、`explanation_claimed`、`awaiting_review`、`awaiting_explanation`）始终优先于临时观测侧车。
- **L1 · 厂商中性观测层（`src/monitor.rs`、`src/monitor_storage.rs`）**：`MonitorMeta`、`MonitorLive`、`ParsedMonitorEvent`、`NormalizedMonitorEvent`（含向后兼容的可选 `step_id` 与 `step_lifecycle`）、`MonitorSnapshot`、`DisplayStatus` 均保持厂商中性。步骤关联仅依据结构化 `(step_id, step_lifecycle)`，坚持完成优先、有界去重与未知安全降级（绝不从展示文案反解析）。全部监控文件 I/O（目录安全校验、`alive.lock` 获取与释放、`meta.json`、`live.json`）均隔离在独立后台线程内完成；正式调度/管道线程仅做有界内存操作、原子标记与 `try_send`，绝不等待落盘、持锁或线程退出。同一套查询与终端展示同时适用于 `Codex × Gemini`、`Claude × Codex CLI` 或未知双方。
- **L2 · AGY 实时翻译层（`src/live.rs`）**：仅限严格纯函数 `parse_agy_live_event(line: &[u8]) -> Option<ParsedMonitorEvent>`，绝不读取系统时钟或全局状态，相同输入必得相同输出；仅提取可选源时间戳（`source_at`）与结构化事实，无时间事件及超长行心跳由管道接收层在入队前记录采集时间，延迟处理不会刷新为新活动且避免时间回退。在真实执行 `stdout` 管道读取中按 8 KiB 分块增量扫描（单行上限 64 KiB，原始字节完整保留供既有正式流验证器复核），通过有界非阻塞 `try_send` 送交独立写入线程，绝不阻塞正式读取或改变正式交付结果。绝不分析 Shell 语义、绝不推断测试通过，也绝不把流内 `result` 当作正式交付。

## 侧车存储（`<store_root>/.pairtern/monitor/<run_id>/`）

仅在真实任务（`handoff worktree`、`handoff develop`、`handoff bundle`）完成正式 `create_run` 建档成功后才启动独立观测。`handoff doctor` 不建档、不写任何侧车；模拟任务（`simulate`、`handoff start`）不创建侧车并明确标注来源 `source: "simulation"`。

| 文件 | 模式与大小上限 | 说明 |
| --- | --- | --- |
| `meta.json` | `pairtern.monitor.meta.v1`，`<= 4096` 字节 | 建档后写一次，记录模式（`worktree`/`develop`/`bundle`）、编排端与执行端标签、安全工作区基名（纯提案留空）、`allowed_count`、最多 8 条安全相对路径预览、`timeout_secs` 与 `started_at`。 |
| `alive.lock` | Windows 安全 `OpenOptionsExt::share_mode(0)` 独占锁 | 严格由独立后台线程获取、持有并在退出/取消时关闭句柄并尽力清理自身锁（绝不在正式调度线程阻塞，绝不清理工作树锁）；初始化各潜在阻塞点后均复核取消状态，已结束禁止迟到建锁或写活动，并立即释放恰逢结束时已取得的自身句柄。只读探测以 OS 错误 32 判定持锁（仅证明调度端持锁，不能推断执行端仍在运行）；仅当残留锁可打开且复核正式状态仍为 `created` 无交付时才提示中断。 |
| `live.json` | `pairtern.monitor.live.v1`，`< 16384` 字节 | 临时可降级观测（`untrusted_provisional: true`），记录单调阶段（`starting`/`executing`/`verifying_worktree`/`recording_delivery`/`notifying`/`finished_success`/`finished_failure`）、观测步数、当前活动步、最多 15 条近期事件（每条 UTF-8 `<= 120` 字节，兼容无结构化步骤字段的旧 v1 数据）、截断计数与队列丢弃计数。普通事件至少间隔 1 秒刷新，活跃会话阶段切换与终态即时尽力发布（调用方 `finish` 非阻塞，不等待落盘或超时宽限）；采用同目录唯一临时文件原子替换，冲突跳过，绝不先删旧文件再覆盖。 |
| `last_preflight_error.json` | `pairtern.monitor.preflight_error.v1`，`<= 2048` 字节（可选） | 仅当存在合法文件、使用白名单诊断码、在 10 分钟内且晚于最新一次正式建档时间时展示提示。**为严格保持既有预检失败零写约定，Phase 1 默认省略自动写入该文件**，仅保留安全读写契约与只读展示支持。 |

读端严格校验根目录及其祖先、精确大小写组件名、常规文件属性、字节上限与跨 `run_id` 一致性，拒绝符号链接、联接点与重解析点，**绝不创建任何文件或目录**。半写、损坏、超大或错版本的侧车均安全降级，绝不影响正式状态。

## 命令行用法

以下两条命令均**无需 `CODEX_THREAD_ID`**、全程零写入，并对显式 `--store-root <DIR>` 以及省略时的默认当前工作目录（`cwd`）同时执行安全校验：

```powershell
# 输出厂商中性统一 JSON 快照（默认上限 50，活跃待办优先保留；退出码对齐 pending --json）
pairtern --store-root D:\private-store monitor-snapshot
pairtern monitor-snapshot --limit 25

# 只读终端视图，每 2 秒刷新（按 Ctrl+C 或关闭窗口退出，无后台残留）
pairtern --store-root D:\private-store monitor --cli
```

### 退出码（`monitor-snapshot`）

- `0`：查询成功且 `has_inconsistent == false`
- `1`：`has_inconsistent == true`、存储根不安全/无效（例如联接点、重解析点、非目录）或读取 I/O 失败
- `2`：CLI 参数无效、`--limit` 非法、相对路径或 UNC 路径（零写入）

## 状态展示与隐私边界

- **持锁长静默（`>= 90` 秒）**：`created` 且持锁状态下，`< 90` 秒显示 `running`，`>= 90` 秒转为 `running_silent`，绝不误报失败。进入 `verifying_worktree` 阶段后如实展示为主机验证工作树（`next_actor: "host"`），绝不误判为执行端开发。
- **疑似中断（`interrupted`）**：仅在确认残留 `alive.lock` 可打开且复核正式记录仍为 `created` 无交付时提示，明确建议回到原会话核查现有记录、不要自动重派。
- **待确认（`ack_pending`）**：设置 `verify_ack_only: true`，明确提示仅补确认 ACK、禁止重审。
- **已完成（`completed_accepted` / `completed_rejected` / `completed_failure_explained`）**：展示裁决类别及 `resolved_at` / `acknowledged_at` 时间戳，绝不泄露裁决理由或证据原文，并明确说明已接受/已处理不代表已合并或已提交。
- **通知独立展示**：准确区分 `accepted`、`rejected`、`uncertain`、`missing_unknown`、`conflict`（同时以 `binding_valid` 与 `detail_code` 区分回执冲突和绑定错误），且不改变正式运行状态。
- **零敏感信息泄漏与显示标识脱敏**：展示的 `run_id` 同时校验运行号语法、控制/双向字符与敏感模式（包含语法合法但含 `sk-`/`ghp_`/`bearer` 等敏感模式的标识），拒绝项替换为固定安全占位符（`[invalid-run-id-N]` / `[redacted-run-id-N]`），同时保留异常计数、状态、退出码与内部真实绑定及路径查找。输出绝不泄露原始 Prompt、提案正文、回答、推理、命令参数、凭据/密钥、`CODEX_THREAD_ID`/会话 UUID、绝对工作树路径、原始错误或终端控制字符。
- **中文兜底终端体验（`monitor --cli`）**：展示中文主状态、动态当前责任方、四阶段流程（`建档→执行→原会话复核→结束`）、静默 ≥90 秒非失败提示、中断勿重派提示、待 ACK 不重审提示、通知非验收提示与裁决和合并整合分离说明，同时保持每 2 秒刷新、最近 8 条活动、最近 5 条历史与终端安全。

## Phase 1 非目标

本阶段明确不做 Web 页面、GUI（egui/Tk）、自动弹窗、存储根登记、Shell 语义分类、状态写接口、自动审批或清锁功能。
