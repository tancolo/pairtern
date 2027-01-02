# PairTern

[English](README.md) · 简体中文

PairTern 是一款优先支持 Windows 的个人开发者工具：由一个 AI 助手在独立的链接 Git 工作树中执行受限任务，另一个助手在原会话中独立复核并确认收口。

Windows 用户可以直接解压 ZIP 体验离线模拟，无需安装 Rust 或编译 PairTern。

**真实协作需要 Codex 和 Google Antigravity CLI (agy)。** PairTern 当前调用 `agy.exe`。仅安装 Antigravity 桌面应用、Antigravity IDE 或 Gemini CLI（`gemini`）不能保证已具备此程序。请先检查本机安装，缺少时参阅 [Google 官方安装指南](https://antigravity.google/docs/getting-started/?tab=cli)。

## 解压后试用

双击解压目录中的 **Start-PairTern.cmd** 打开引导。按 1 运行离线模拟，再按 2 查看任务看板。按 3 或 4 分别进入中文或英文配置，按 Q 退出。直接使用 `pairtern.exe` 时需在终端中输入命令。

将 ZIP 解压到新的可写目录，保持 `pairtern.exe` 与 `ptern.cmd` 同目录。在此目录打开普通 PowerShell。

~~~powershell
.\pairtern.exe --help
.\pairtern.exe simulate flawed
.\ptern.cmd pending --summary
~~~

模拟在当前目录创建 `.pairtern`。复核器发现错误并拒绝交付（`rejected`），流程已处理完毕（`completed`），新目录的待办数为 0。

如需单独存放记录，先创建可写的私人目录。模拟和查询使用同一目录，例如 `& 'D:\PairTern Tools\pairtern.exe' --store-root 'D:\Private Runs' simulate flawed` 和 `& 'D:\PairTern Tools\pairtern.exe' --store-root 'D:\Private Runs' pending --summary`。

## 真实协作前

中文界面请运行 `.\pairtern.exe setup --lang zh-CN`。尚未安装两个 CLI 时，程序会列出缺项并提示如何离线试用，不写配置。已有配置时可沿用或单独更换任一程序。

运行 `.\pairtern.exe setup`，按[配置指南](docs/live.zh-CN.md)核验并选择安装。PairTern 自动采集指纹及必要版本，升级后仍用同一命令。用 `.\pairtern.exe handoff doctor` 查看本地结果。**当前没有通过安全兼容性核验的 AGY 版本，真实派发暂停。** 配置成功不授予消费权限，账户与新增消费只能由用户本人在官方渠道处理。

## 离线交接

命令行提供基于规则的模拟复核。如果想自行复核并提交结论，可以使用 [Rust 交接 API](docs/handoff.zh-CN.md) 和进程内模拟宿主。

在 Windows x64 上，你可以用内置的闰年判断任务体验完整交接流程。模拟执行器交付结果，独立的规则复核器检查结果，PairTern 先保存结论，再写入确认记录（ACK）。模拟在本地运行，无需 AI 账号。

## 从源码构建并试用含错交付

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
