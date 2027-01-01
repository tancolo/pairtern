# PairTern 离线观测、终端视图与内置 Local Web 看板指南

[English](monitor.md) · 简体中文 · [PairTern](../README.zh-CN.md)

PairTern 观测模块为 Windows 个人开发者提供严格只读、厂商中性的全链路观测能力——包括统一 JSON 快照（`monitor-snapshot`）、每 2 秒刷新的终端视图（`monitor --cli`），以及内置 IPv4 环回 Local Web 看板（`monitor` / `monitor --no-open`）——用于在隐藏异步派发期间直观查看进展，全程不轮询 AI 接口、不发起外部网络请求、不写入任何正式协议记录。

## 分层架构（L0 / L1 / L2 / Local Web）

- **L0 · 正式协议事实（唯一真源）**：复用 `<store_root>/.pairtern/runs/<run_id>/` 下的正式记录、`.pairtern/artifacts/<run_id>/result.json` 的严格哈希与绑定校验，以及 `.pairtern/notifications/<run_id>/` 通知记录。观测模块绝不在 `runs/<run_id>/` 内新增任何文件，也不改变正式记录白名单与绑定约束。正式状态（`inconsistent`、`completed`、`ack_pending`、`review_claimed`、`explanation_claimed`、`awaiting_review`、`awaiting_explanation`）始终优先于临时观测侧车。
- **L1 · 厂商中性观测层（`src/monitor.rs`、`src/monitor_storage.rs`）**：`MonitorMeta`、`MonitorLive`、`ParsedMonitorEvent`、`NormalizedMonitorEvent`（含向后兼容的可选 `step_id` 与 `step_lifecycle`）、`MonitorSnapshot`、`DisplayStatus` 均保持厂商中性。步骤关联仅依据结构化 `(step_id, step_lifecycle)`，坚持完成优先、有界去重与未知安全降级（绝不从展示文案反解析）。全部监控侧车 I/O 隔离在独立后台线程内完成；正式调度/管道线程绝不等待落盘、持锁或线程退出。同一套快照、终端与 Web 看板同时适用于 `Codex × Gemini`、`Claude × Codex CLI` 或未知双方。
- **L2 · AGY 实时翻译层（`src/live.rs`）**：仅限严格纯函数 `parse_agy_live_event(line: &[u8]) -> Option<ParsedMonitorEvent>`，绝不读取系统时钟或全局状态，仅提取可选源时间戳与结构化中性事实；在真实执行 `stdout` 管道按 8 KiB 增量读取并经非阻塞 `try_send` 投递，绝不阻塞正式读取、不分析 Shell 语义、不推断测试通过，也不把流内 `result` 当作正式交付。
- **内置 Local Web 与启动层（`src/monitor_web.rs`、`src/monitor_launch.rs`、`src/monitor_stores.rs`、`assets/monitor.html`）**：通过 `include_str!` 内嵌单页离线中文界面，仅用 `std::net::TcpListener` 绑定 `127.0.0.1:0`，仅提供 `GET /` 与 `GET /api/snapshot`。前端只消费 L1 JSON，不在浏览器解析厂商流或重建正式状态逻辑。

## 侧车存储（`<store_root>/.pairtern/monitor/<run_id>/`）

仅在真实任务（`handoff worktree`、`handoff develop`、`handoff bundle`）完成正式 `create_run` 建档成功后才启动独立观测。`handoff doctor` 不建档、不写任何侧车；模拟任务（`simulate`、`handoff start`）不创建侧车并明确标注来源 `source: "simulation"`。

| 文件 | 模式与大小上限 | 说明 |
| --- | --- | --- |
| `meta.json` | `pairtern.monitor.meta.v1`，`<= 4096` 字节 | 建档后写一次，记录模式（`worktree`/`develop`/`bundle`）、编排端与执行端标签、安全工作区基名（纯提案留空）、可选显式业务任务编号 `task_code`（ASCII 字母数字开头，后续仅限字母数字及 `.`/`_`/`-`，至多 80 字节）与单行任务标题 `task_title`（支持中文，至多 120 字符且 360 UTF-8 字节）、`allowed_count`、最多 8 条安全相对路径预览、`timeout_secs` 与 `started_at`。无值时 JSON 省略，旧版 `meta.json` 保持直接可读。 |
| `alive.lock` | Windows 安全 `OpenOptionsExt::share_mode(0)` 独占锁 | 严格由独立后台线程获取与释放（绝不阻塞正式调度线程，绝不清理工作树锁）。只读探测以 OS 错误 32 判定持锁（仅证明调度端存活，不推断执行端活跃）；仅当残留锁可打开且复核正式状态仍为 `created` 无交付时才提示疑似中断。 |
| `live.json` | `pairtern.monitor.live.v1`，`< 16384` 字节 | 临时可降级观测（`untrusted_provisional: true`），记录单调阶段、观测步数、当前活动步、最多 15 条近期事件（每条 UTF-8 `<= 120` 字节）、截断与丢弃计数；采用同目录唯一临时文件原子替换。 |
| `last_preflight_error.json` | `pairtern.monitor.preflight_error.v1`，`<= 2048` 字节（可选） | 仅当存在合法文件、使用白名单诊断码、在 10 分钟内且晚于最新正式建档时间时只读展示；CLI 预检失败保持严格零写入。 |

读端严格校验根目录及其祖先、精确大小写组件名、常规文件属性、字节上限与跨 `run_id` 一致性，拒绝符号链接、联接点与重解析点，**绝不创建任何文件或目录**。损坏或异常侧车均安全降级，绝不影响正式状态。

### 显式任务元数据（`task_code` / `task_title`）边界与调用示例

- **显式传入、绝不推测**：`task_code` 与 `task_title` 仅在 `handoff worktree` 严格 JSON 请求中作为两个可独立省略的字符串字段接受，必须由生成/派发端显式传入；PairTern 绝不解析 `prompt`、工作树路径或 `run_id` 进行推测。其他入口（`handoff develop`、`handoff bundle`、`simulate`、`handoff start`）缺省不填，且不修改过往历史任务记录。
- **严格校验与安全隔离**：启动前拒绝未知键、重复键、`null`/非字符串类型、空值或首尾空白、换行/控制/双向字符、超限输入、凭据敏感串、会话 UUID 与路径样式字符串（退出码 `2`、零写入）。读入不可信或损坏 `meta.json` 同样重新校验并安全降级（`sidecar_degraded: true`），绝不改变正式状态。
- **纯观测标签**：`task_code` 与 `task_title` 经 `MonitorRunView` 暴露给 `monitor-snapshot` 与现有 Local Web `/api/snapshot`（无值时省略，不改变 `monitor --cli` 既有语义）；二者绝不作为关联键（同一 `task_code` 的多次运行仍按 `run_id` 独立展示），不影响工作树授权、任务绑定、模型输入、原会话、证据、裁决、通知或复核，也不在 `runs/<run_id>/` 新增文件。

```powershell
@{
  worktree = $LinkedWorktree
  prompt = "完成受限工作树修改并执行离线回归。"
  allowed = @("src/monitor.rs", "tests/monitor.rs")
  timeout_secs = 900
  task_code = "TASK-042-PTERN-M38C-METADATA-V1"
  task_title = "补齐业务任务编号与标题元数据"
} | ConvertTo-Json -Depth 4 -Compress | ptern --store-root $PrivateStore handoff worktree
```

## 命令行用法

以下监控命令均**无需 `CODEX_THREAD_ID`**、全程零写入，并对显式 `--store-root <DIR>` 以及省略时的当前工作目录（`cwd`）执行安全校验：

```powershell
# 启动内置 Local Web 看板（监听 127.0.0.1 随机端口，按可信顺序拉起 Edge --app 独立窗口并支持回退）
pairtern --store-root D:\private-store monitor
pairtern monitor

# 仅启动 Local Web 并输出环回 URL，不自动拉起浏览器
pairtern --store-root D:\private-store monitor --no-open
pairtern monitor --no-open

# 输出厂商中性统一 JSON 快照（默认上限 50，活跃待办优先；退出码对齐 pending --json）
pairtern --store-root D:\private-store monitor-snapshot
pairtern monitor-snapshot --limit 25

# 只读终端视图，每 2 秒刷新（Ctrl+C 退出，无后台残留）
pairtern --store-root D:\private-store monitor --cli
```

### 退出码

- `0`：查询或 Local Web 正常运行并干净退出（`monitor-snapshot` 且 `has_inconsistent == false`）
- `1`：`has_inconsistent == true`（`monitor-snapshot`）、存储根不安全/无效（例如联接点、重解析点、非目录）、监听绑定失败或读取 I/O 失败
- `2`：CLI 参数无效（例如 `--web`、`--cli --extra`、`--no-open --extra`）、`--limit` 非法、相对路径或 UNC 路径（严格零写入）

## 内置 Local Web 安全与生命周期约束

- **仅 IPv4 环回与双路由白名单**：仅 `std::net::TcpListener::bind("127.0.0.1:0")`，仅允许 `GET /` 与 `GET /api/snapshot`（支持可选 `?store=<不透明标识>` 与轻量 `?keepalive=1`）。非 `GET` 方法一律返回 `405 Method Not Allowed`（`Allow: GET`）；拒绝请求体（`Content-Length`、`Transfer-Encoding` 或多余尾随字节）及重复/冲突关键头（`400`）；缺失或重复 `Host` 返回 `400`，`Host` 非精确 `127.0.0.1:<port>` 返回 `403`；非法 `Origin` 或跨站 `Sec-Fetch-Site`（仅允许 `same-origin` 或 `none`）返回 `403`。其他任意路径或参数均拒绝且绝不回显路径或敏感信息。
- **严苛安全响应头与全离线渲染**：禁止发送任何 CORS 头；全部响应均带 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer` 与严格 CSP（`default-src 'none'; connect-src 'self'; script-src 'sha256-...'; style-src 'sha256-...'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'`）。`assets/monitor.html` 全离线零外链、无第三方字体/CDN、无内联 `style` 属性、严禁 `innerHTML` 拼接（动态文本一律经 `createElement` + `textContent` 安全渲染）。
- **连接与防慢速攻击上限**：请求头上限 4096 字节（`431`），单请求绝对期限 3 秒（`408`），最多 8 个并发连接（第 9 个返回 `503`）。非法/被拒请求绝不延长服务寿命。
- **按根隔离的短周期共享缓存**：`/api/snapshot` 按规范存储根隔离维护短周期内存快照缓存，并发客户端同时刷新时共享一次磁盘扫描与哈希校验，绝不跨根串数据。
- **自动退出与页面隐藏/冻结处理**：启动后最多等待 30 秒首次有效连接；连接后距最后一次有效客户端活动满 60 秒自动退出并释放端口。页面可见时每 2.5 秒刷新；隐藏时暂停完整快照，仅通过既有 `GET /api/snapshot?keepalive=1` 低频轻量保活。若长时间后台冻结导致服务已退出，恢复前台时立即标记旧画面为“服务已退出 · 非实时”，明确提示重新双击打开，绝不把旧数据当作实时状态。关闭看板窗口绝不影响后台派发任务完成交付与通知。

## Windows 双击入口与已知根定位

- **可信 Edge `--app` 独立窗口与回退链**：仅在用户手动执行 `pairtern monitor` 时，依次检查 `ProgramFiles(x86)`、`ProgramFiles`、`LOCALAPPDATA` 下的 `Microsoft\Edge\Application\msedge.exe`（逐级校验非符号链接/联接点/重解析点），直接以独立参数 `--app=<本机 URL>` 启动无地址栏窗口。若 Edge 缺失、路径不安全或启动失败，自动回退至可信系统默认浏览器启动器（`%SYSTEMROOT%\System32\rundll32.exe` 传 `url.dll,FileProtocolHandler` 与自身生成的环回 URL）；若仍失败，则输出本地 URL 与 `pairtern monitor --cli` 兜底命令。后台派发绝不自动弹窗。
- **双击脚本模板（`Open-Monitor.example.cmd`）**：仓库仅提供不含个人路径的模板。请复制到私人目录命名为 `Open-Monitor.cmd`，将 `PAIRTERN_EXE` 与 `PAIRTERN_STORE_ROOT` 替换为带引号的本地绝对路径（支持空格）。脚本通过 `start "" /min` 异步启动并立即退出，避免残留阻塞命令行窗口。
- **显式根优先与方案 B 异步登记（`known_stores.json`）**：
  - 显式传入 `--store-root <DIR>` 时始终优先且严格锁定该根，拒绝任意切根请求（`403`）。
  - 无参启动 `pairtern monitor` 时先校验 `cwd`：若 `<cwd>\.pairtern` 存在则打开当前目录；否则仅展示已知根选择列表或空态，绝不静默混选其他根。前端切根仅允许发送本次服务端签发的不透明标识（`st_<16位十六进制>`），拒绝任意原始路径。
  - 仅真实显式 `--store-root` 的 `handoff develop`、`handoff bundle`、`handoff worktree` 在正式 `backend.create_run` 建档成功后、调用 worker 之前，向独立后台线程发出异步登记信号，尽力更新 `%USERPROFILE%\.pairtern-live\known_stores.json`（首个任务仍在执行时无参空态看板刷新即可发现该根，用户明确选择后才查看）。正式路径不等锁、不等磁盘、不 join，登记失败绝不影响交付与通知。文件上限 10 条（大小写无关去重、`<= 16 KiB`），采用有界锁与同目录原子替换。省略 `--store-root`、预检或建档失败、`simulate`、`handoff start`、`handoff doctor` 及全部查询/监控命令均严格零登记。

## 状态展示与隐私边界

- **持锁长静默（`>= 90` 秒）**：`created` 且持锁状态下，`< 90` 秒显示 `running`，`>= 90` 秒转为 `running_silent`，明确提示非失败且不显示虚假进度百分比。进入 `verifying_worktree` 阶段如实展示为主机验证工作树（`next_actor: "host"`）。
- **疑似中断（`interrupted`）**：仅当确认残留锁可打开且复核正式记录仍为 `created` 无交付时提示，明确建议先查原会话、中断勿重派。
- **待确认（`ack_pending`）**：标注 `verify_ack_only: true`，明确提示仅补确认 ACK、禁止重审。
- **已完成（`completed_accepted` / `completed_rejected` / `completed_failure_explained`）**：展示裁决类别及 `resolved_at`/`acknowledged_at`，绝不泄露裁决理由或证据原文，并明确说明已接受/已处理与代码合并/提交分离。
- **通知独立展示**：区分 `accepted`、`rejected`、`uncertain`、`missing_unknown`、`conflict`（含 `binding_valid` 与 `detail_code`），明确标注“通知非验收”。
- **零敏感信息泄漏**：展示 `run_id` 与文本均过滤控制/双向字符与敏感模式，绝不暴露原始 Prompt、提案正文、回答、推理、完整命令、凭据、`CODEX_THREAD_ID`/会话 UUID、绝对工作树路径或未经校验的理由正文。

## 非目标边界

本模块明确不做桌面 GUI 框架（egui/Tk）、后台自动弹窗、Shell 语义分类、任何状态写接口、自动审批、清锁操作、全盘扫描或读取厂商账号配置。
