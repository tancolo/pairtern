# PairTern

[English](README.md) · 简体中文

PairTern 是一款优先支持 Windows 的个人开发者工具。目标是由一个 AI 助手执行任务，另一个助手在原会话中独立复核。

## Windows 真实开发

请先[配置真实交接](docs/live.zh-CN.md)，并用 `pairtern handoff doctor` 检查环境。使用 `handoff worktree` 让 Gemini 在已有的独立 Git 工作树中直接修改文件并运行测试，或用 `handoff develop` 和 `handoff bundle` 仅生成提案。原 Codex 会话收到通知后需独立复核。PairTern 不会自动合并或提交。

## 离线交接

命令行提供基于规则的模拟复核。如果想自行复核并提交结论，可以使用 [Rust 交接 API](docs/handoff.zh-CN.md) 和进程内模拟宿主。

在 Windows x64 上，你可以用内置的闰年判断任务体验完整交接流程。模拟执行器交付结果，独立的规则复核器检查结果，PairTern 先保存结论，再写入确认记录（ACK）。模拟在本地运行，无需 AI 账号。

## 试一次含错交付

安装 [Rust 和 Windows 构建工具](docs/development.zh-CN.md) 后，在仓库根目录打开 PowerShell，执行以下命令。首次构建可能需要下载依赖。每次模拟都会在当前目录的 `.pairtern/` 下创建一次新的运行。如需将示例数据保存在仓库外，请参考[临时工作区示例](docs/development.zh-CN.md#在临时工作区试用)。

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

`status`、`pending` 和 `--help` 均为只读命令。请参阅[模拟交付指南](docs/simulation.zh-CN.md)了解 `simulate` 写入的文件，参阅[交接协议](docs/protocol.zh-CN.md)了解记录格式，或参阅[开发指南](docs/development.zh-CN.md)了解构建与测试步骤。

发布方式与许可证仍待确定。
