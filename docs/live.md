# Live development on Windows

[简体中文](live.zh-CN.md) · [Handoff](handoff.md)

Use the release binary from a trusted Codex Desktop conversation. Each `handoff develop` sends one UTF-8 request of up to 32 KiB to Gemini. Include only approved context. Ask for a function, tests or a proposed edit. PairTern does not upload the checkout, grant model tools, run the answer, apply changes or commit. Use a private working directory. Requests and proposals persist in plaintext under `.pairtern/`.

## Provision a local profile

Sign in to AGY CLI 1.6.5 using Google OAuth with subscription access to `gemini-4-neon-high`. Codex Desktop must support `queue`. Verify the installers, publisher signatures and approved hashes independently. Create a user-controlled `%USERPROFILE%\.pairtern-live\live.json` outside the project. Keep credentials out. Verify compatibility before replacing pins after an upgrade. AGY auto-update is disabled for these child processes.

~~~json
{
  "agy": "<absolute path to agy.exe>",
  "agy_sha512": "<128 lowercase hex digits>",
  "account_sha256": "<SHA-256 of exact UTF-8 OAuth account name without newline>",
  "codex": "<absolute path to codex.exe>",
  "codex_sha256": "<64 lowercase hex digits>"
}
~~~

The trusted launcher sets `CODEX_THREAD_ID` for routing. Processes that can change the environment, profile or records under this Windows account must be trusted. AGY uses a separate empty directory, a minimal environment, strict tool denials and CLI sandboxing. It needs network and account access. Use separate offline isolation without credentials to test reviewed code.

## Dispatch once

Build with `cargo build --release --locked` at the checkout root. In PowerShell, `doctor` checks local prerequisites, pins, account, model and quota without requesting a model response or sending a notification. Desktop queue availability is tested only on delivery.

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin handoff develop | ConvertFrom-Json
$start
~~~

Read both `delivery_outcome` and `notification_status`. Queue acceptance does not prove the conversation has resumed. If interrupted, check `pending` before taking action. Never replay an existing delivery. The fixed notification carries only identifiers. Inspect late notifications first.

## Review independently

Use the original conversation and working directory. On a later turn, set `$id` from the event. Only the first successful claim returns a receipt. Store it privately if continuing in another process. Stop if another consumer claimed the run.

~~~powershell
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id
~~~

Compare `untrusted_delivery_evidence.development` with `original_task_criteria`. Inspect before isolated testing. Supply your own `$decision`, nonempty `$reason` and `$evidence`. A successful delivery allows `accepted` or `rejected`. A failed one requires `failure_explained`.

~~~powershell
@{ claim_receipt = $grant.claim_receipt; decision = $decision
   reason = $reason; evidence = $evidence } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

Confirm `ack_status` is `recorded`. If a resolution exists without ACK, verify records without submitting another decision. Applying reviewed code is separate.
