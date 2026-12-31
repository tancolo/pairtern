# Windows 检查与发布演练

在 Windows x64 的仓库根目录使用 PowerShell 7.2 或更高版本。按[开发指南](development.zh-CN.md)准备 rustup、MSVC 和 Windows SDK。仓库的 rust-toolchain.toml 指定 Rust、Clippy 和 rustfmt。

~~~powershell
./scripts/ci.ps1
./scripts/ci.ps1 -Package
~~~

第二条命令重跑全部检查，再生成 ZIP、比对解压后每个文件、检查 ptern.cmd，并在独立目录运行离线错误交付模拟。产物位于输出所示的 target/package-*/assets 目录。已有本机离线源时可追加 -OfflineConfig .local/offline.toml。私人配置不要提交。

推送 main、向 main 发起拉取请求或手动启动均触发 CI。同一分支或拉取请求的新运行取消过时的 CI。直接推送后的检查失败不会撤销推送。若要在合入前拦截，需要另行配置拉取请求和必需检查规则。

在 GitHub 的 Actions → PairTern Release → Run workflow 选择 main。演练时保持 dry_run 开启，确认框留空。下载保留一天的产物，核对 ZIP 与 SHA256SUMS.txt。演练不登录 AI、不调用模型、不改变计费、不写标签或发布记录。

未来获得正式发布授权后，先确定并提交 LICENSE，审查包内容，同步更新 Cargo.toml、Cargo.lock 和 CHANGELOG 对应版本段落。关闭 dry_run 并输入带 v 前缀的准确版本号。独立发布任务核对 main 仍指向已验证提交，遇到已有标签则停止。发布目标为该提交的完整 SHA，带后缀的版本标为预发布。公开附件仅含 ZIP 与校验文件。发布中断时先人工核对已有标签及草稿，不移动已有标签。

使用二进制包时，解压后将 ptern.cmd 和 pairtern.exe 放在一起，运行 ./pairtern.exe --help。其他指南中的源码编译步骤适用于完整仓库。CI 无法证明真实厂商服务可用。
