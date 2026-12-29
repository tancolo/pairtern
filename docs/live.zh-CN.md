# 在 Windows 上完成一次真实开发交接

[English](live.md) · [交接协议](handoff.zh-CN.md)

从受信任的 Codex 桌面原会话运行发布版。每次 `handoff develop` 消耗一次 Gemini 任务额度，最多发送 32 KiB UTF-8 纯文本。适合生成一个函数、测试或局部改动建议。只提交获准发送的内容。程序不收集仓库，不给模型命令和文件工具，不自动执行、应用或提交返回文本。请求和输出明文保存在当前目录的 `.pairtern/`。请使用私人可写目录并保护其访问权限。

## 首次配置

需要登录 Google OAuth 的 AGY CLI 1.6.5，订阅可用模型为 `gemini-4-neon-high`，另需支持 `queue` 的 Codex 桌面客户端。用受信安装来源、数字签名和独立确认的摘要核验工具。在当前用户的 `%USERPROFILE%\.pairtern-live\live.json` 创建下列配置，仅限当前用户控制。不要复制凭据，不要从工作项目加载配置。更新后若摘要不符，先核验新版本及兼容性，再更换摘要。运行时会为 AGY 子进程禁用自动更新。

~~~json
{
  "agy": "<absolute path to agy.exe>",
  "agy_sha512": "<128 lowercase hex digits>",
  "account_sha256": "<SHA-256 of exact UTF-8 OAuth account name without newline>",
  "codex": "<absolute path to codex.exe>",
  "codex_sha256": "<64 lowercase hex digits>"
}
~~~

身份来自宿主设置的 `CODEX_THREAD_ID`。这是路由绑定，同一 Windows 账号下能修改环境、配置或记录的进程仍需信任。AGY 在空目录中运行，使用精简环境、严格工具拒绝策略和 CLI 沙箱。它需要访问已登录的订阅和网络。外部代码执行应另用无网络、无凭据的隔离环境。

## 发送一次

在仓库根目录执行 `cargo build --release --locked`。以下示例适用于 PowerShell。单独执行 `doctor` 可检查本机权限、工具摘要、模型、账户和额度，不发起模型任务，不向会话发消息。它不能证明桌面队列可达。

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin handoff develop | ConvertFrom-Json
$start
~~~

确认 `delivery_outcome` 与 `notification_status`。队列接受仅表示通知已入队。失败或超时先运行 `pending`，已有运行不要重发。原会话收到的消息只含固定说明与标识符，不包含提案。若通知晚到，先检查状态。

## 独立验收

在同一目录和原会话操作。新一轮可用通知里的运行号设置 `$id`。仅第一个认领者能得到凭证，跨进程使用时请私密保管原始 JSON。没有新凭证时停止。

~~~powershell
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id
~~~

按 `original_task_criteria` 核对 `untrusted_delivery_evidence.development`，先审查再隔离验证。由复核者填写 `$decision`、`$reason` 和 `$evidence`。成功交付可选 `accepted` 或 `rejected`，执行失败仅可选 `failure_explained`。理由与证据均须非空。

~~~powershell
@{ claim_receipt = $grant.claim_receipt; decision = $decision
   reason = $reason; evidence = $evidence } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

确认 `ack_status` 为 `recorded`。若有裁决却缺少 ACK，只核查记录，禁止重新裁决。采纳代码是后续独立操作。
