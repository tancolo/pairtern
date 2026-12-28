# PairTern

[English](README.md) · 简体中文

PairTern 帮助个人开发者跟踪两个 AI 助手之间的任务交接。目标是让你只授权一次，由一个助手执行任务，另一个助手在原会话中独立复核并反馈结论。

**W02 · 本地交接协议与只读命令行**

在 Windows x64 上，你可以查看单次运行的状态、找出待复核的结果，并识别缺失或损坏的记录。AI 接入、任务调度和自动交接仍在规划中。

## 从源码试用

安装 [Rust 和 Windows 构建工具](docs/development.zh-CN.md) 后，在仓库根目录打开 PowerShell，执行以下命令。首次构建可能需要下载依赖。

```powershell
cargo run --locked -- --help
cargo run --locked -- pending
```

刚克隆的仓库里，第二条命令会输出 `No pending runs.` 并正常退出。命令行读取当前目录下的 `.pairtern/runs/`，不会创建或修改该目录及其中的记录。

## 查看工作区

[将主程序和启动脚本放到 PATH 中](docs/development.zh-CN.md#使用两个命令名) 后，进入要查看的工作区。请将 `run-001` 换成已有的运行编号。

| 命令 | 显示内容 |
| --- | --- |
| `pairtern --help` | 用法和退出码 |
| `pairtern pending` | 按编号排序的未完成或状态异常的运行 |
| `pairtern status run-001` | 单次运行的状态、复核结论和确认情况 |

所有命令都可以用简写 `ptern`。Windows 启动脚本 `ptern.cmd` 将参数传给 `pairtern.exe`，并返回主程序的退出码。

## 交接如何进行

Rust 库依次记录运行、交付、原线程的独占认领、处理结论和确认（ACK）。记录由库写入。命令行仅供查询，不能发起任务或认领结果。

看到 `ack_pending` 时，处理结论已经保存。此时只需核对 ACK，避免重复复核。已完成的运行也可能是被拒绝的交付，或已经说明原因的失败。

[交接协议与运行状态](docs/protocol.zh-CN.md) · [Windows 开发指南](docs/development.zh-CN.md)

发布方式与许可证仍待确定。
