# Windows 开发环境

[English](development.md) · 简体中文

## W01 基线

Windows x64，Rust 1.101.0，MSVC，Rust 2024 edition。需要可用的 Visual Studio C++ 构建工具和 Windows SDK。仓库中的 rust-toolchain.toml 固定 Rust、rustfmt 和 Clippy。Cargo.lock 固定依赖图，当前没有第三方依赖。

在同机使用多套 Rust 时，请先进入项目专用终端，再打开编辑器或调用 Cargo。普通终端的 rustup 可能根据仓库的工具链声明，在其默认目录下载缺失版本。希望隔离时，先在独立终端设置 RUSTUP_HOME、CARGO_HOME 和 CARGO_TARGET_DIR，并将该环境的 Cargo bin 目录置于 PATH 最前。不要把个人路径提交到仓库。

## 环境检查

在仓库根目录执行以下只读检查，确认 rustup 和实际编译器属于预期环境。

```powershell
Get-Command rustup, rustc, cargo | Select-Object Name, Source
rustup show home
rustup show active-toolchain
rustup which rustc
rustup which cargo
```

## 构建与验证

工具链预先安装后，以下命令可离线执行。每一步成功后再进行下一步。

```powershell
cargo build --frozen
cargo fmt --all -- --check
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
```

在当前 Windows x64 配置下，调试程序位于 Cargo 目标目录的 `debug\pairtern.exe`。未指定 CARGO_TARGET_DIR 时，目标目录默认为仓库内的 target。W01 只验证工具、编译、链接、测试框架及空入口。当前测试用例数为 0。

## 工作区边界

示例与测试数据应自行创建。个人运行记录、凭据、本机配置及其他仓库资料均应留在版本控制之外。不要将调试程序、订阅配置或真实会话记录提交进仓库。
