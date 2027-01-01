# PairTern

[English](README.md) · 简体中文

PairTern 是一款优先支持 Windows 的个人开发者工具：由一个 AI 助手在独立的链接 Git 工作树中执行受限任务，另一个助手在原会话中独立复核并确认收口。

## Windows 快速开始（M3.8-B）

完整步骤请参阅 [Windows 真实开发与工作树快速指南](docs/live.zh-CN.md) 与 [Windows 开发指南](docs/development.zh-CN.md)。核心闭环如下：

1. **开发终端与 Windows 构建**：打开 Windows x64 MSVC 开发者 PowerShell（确认 `Get-Command rustc.exe, link.exe` 以及匹配的 `LIB`/`INCLUDE`），执行格式校验并用 `cargo build --frozen` / `cargo build --release --frozen` 构建调试版与发布版（离线环境加 `--config .local/offline.toml`）。
2. **CLI 与配置档案升级（无账号依赖）**：运行 `pairtern handoff doctor --print-profile` 仅输出候选可执行文件路径与 SHA-512/SHA-256 哈希，不自动信任、不保存 `live.json`，也绝不执行未知程序。独立核验安装包、数字签名与 `agy --version` 后，手动写入 `%USERPROFILE%\.pairtern-live\live.json`（含 `agy`、`agy_sha512`、用户确认的 `agy_version`（旧配置缺省默认 `1.6.5`）、`codex`、`codex_sha256`，不含凭据或 `account_sha256`；旧版 `account_sha256` 字段仅兼容忽略）。再运行 `pairtern handoff doctor`——仅检查哈希、上下文隔离与版本，绝不查询登录态、账号、用量、配额或可用模型。
3. **准备干净链接工作树与稳定私人存储根目录**：创建干净、独占的链接 Git 工作树（`git worktree add ...`），与私人存储目录互不重叠。所有命令均支持可选 `--store-root <PRIVATE_DIR>`（省略时保留原 `cwd` 默认值）。工作树模式允许仓库内可信的 `AGENTS.md`/`GEMINI.md`，同时拦截钩子、`.gemini`/`.agent`/`.agents` 与祖先目录风险；纯提案模式保持最小隔离。
4. **异步单次受限派发与无轮询通知恢复**：使用 `Start-Process -WindowStyle Hidden -PassThru`、无 BOM UTF-8 唯一输入文件与私有 stdout/stderr 日志异步派发一次 `pairtern --store-root <DIR> handoff worktree`（严格遵守 P0-A/P0-B：不查账号/登录/配额/模型、禁止自动重试、禁止自动确认、强制 `useG1Credits: false`、冲突的支付/审批控制字段失败关闭；未变更规则下 Git 忽略的构建产物不计入交付且不误报，规则漂移立即拦截）。不要循环轮询，等待同会话固定标识符通知到达，或按 `pending --summary` -> `pending --json` -> `handoff inspect <RUN_ID>` 只读恢复。
5. **独占认领一次、查看证据或失败详情、独立复核并完成 ACK**：通过 `handoff claim <RUN_ID>` 独占认领一次，经 `handoff evidence <RUN_ID>` 读取证据（`pairtern.worktree.summary.v2` 仅含受限脱敏原生事实，`independent_proof: false`、`claims_final_verification: false`；失败运行在认领/取证后提供受限 `failure_details`），独立审查工作树差异并运行可信构建测试，经 `handoff finish <RUN_ID>` 提交裁决并确认 `ack_status: "recorded"`。PairTern 绝不自动合并、提交或切换分支，代码集成须另行人工授权。

## 离线交接

命令行提供基于规则的模拟复核。如果想自行复核并提交结论，可以使用 [Rust 交接 API](docs/handoff.zh-CN.md) 和进程内模拟宿主。

在 Windows x64 上，你可以用内置的闰年判断任务体验完整交接流程。模拟执行器交付结果，独立的规则复核器检查结果，PairTern 先保存结论，再写入确认记录（ACK）。模拟在本地运行，无需 AI 账号。

## 试一次含错交付

安装 [Rust 和 Windows 构建工具](docs/development.zh-CN.md) 后，在仓库根目录打开 PowerShell，执行以下命令。每次模拟都会在当前目录（或 `--store-root <DIR>`）的 `.pairtern/` 下创建一次新的运行。如需将示例数据保存在仓库外，请参考[临时工作区示例](docs/development.zh-CN.md#在临时工作区试用)。

```powershell
cargo run --locked -- simulate flawed
cargo run --locked -- pending
```

执行器只测试了 2023 年和 2024 年就报告成功。复核器发现 1900 年和 2100 年的判断有误，还指出测试遗漏了 1900、2000 和 2100 三个世纪年份。

```text
delivery_outcome: success
resolution: rejected
state: completed
```

为什么在全新的工作区里，`pending` 会显示 `No pending runs.`？**已完成表示这次交付已经处理完毕。** 是否通过复核要看 `resolution` 的值。

## 对比三种场景

[配置两个命令名](docs/development.zh-CN.md#使用两个命令名) 后，可以使用 `pairtern` 或它在 Windows 上的简写 `ptern`。

| 命令 | 模拟交付 | 处理结论 |
| --- | --- | --- |
| `ptern simulate correct` | 五个年份的判断均正确，测试覆盖完整 | `accepted` |
| `ptern simulate flawed` | 执行器遗漏世纪年份规则 | `rejected` |
| `ptern simulate failure` | 编译失败，未产生可供复核的候选 | `failure_explained` |

## 查看未完成的运行

```powershell
ptern simulate flawed --stop-after resolution
ptern pending
```

找到状态为 `ack_pending` 的运行。此时结论已经保存，只需核对 ACK。将 `ptern status <RUN_ID>` 中的占位符换成输出里的运行编号，即可查看详情。也可以在 `delivery` 或 `claim` 阶段停止。每次模拟都创建独立的运行，当前不支持自动续跑。

`status`、`pending`、`monitor-snapshot`、`monitor`、`monitor --no-open`、`monitor --cli` 和 `--help` 均为只读命令。请参阅[离线观测、终端视图与 Local Web 看板指南](docs/monitor.zh-CN.md)了解内置环回 Local Web 看板（`pairtern [--store-root <DIR>] monitor [--no-open]`）、双击模板（`Open-Monitor.example.cmd`）、厂商中性只读快照（`monitor-snapshot`）与每 2 秒刷新的终端视图（`monitor --cli`），参阅[模拟交付指南](docs/simulation.zh-CN.md)了解 `simulate` 写入的文件，参阅[交接协议](docs/protocol.zh-CN.md)了解记录格式，参阅[真实开发与工作树指南](docs/live.zh-CN.md)了解真实交接流程，或参阅[开发指南](docs/development.zh-CN.md)了解构建与测试步骤。

参阅 [Windows 自动检查与发布演练](docs/release.zh-CN.md)。

## 许可证

PairTern 采用 [MIT 许可证](LICENSE)。Copyright (c) 2026 tancolo。

Rust 依赖的许可与版权信息见[第三方声明](THIRD-PARTY-NOTICES.txt)。Windows ZIP 另附 Rust 标准库版权说明 `COPYRIGHT-library.html`。再次分发二进制文件时请一并保留这些文件。各厂商的 AI CLI 需另行安装，适用各自的条款。
