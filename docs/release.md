# 构建与发布

## 日常发版（自动）

1. 把 `agent/Cargo.toml` 和 `app/src-tauri/Cargo.toml` 的 `version` 改成新版本（两者须一致），随功能一起合并到 `main`。
2. `build` 工作流在 main 上编译全部平台；若 `vX.Y.Z` 标签还不存在，全部任务通过后自动在这次提交上建标签、发 GitHub Release（附全部产物和 `SHA256SUMS.txt`，说明自动生成）。
3. 版本号没变的合并只构建、不发布。某个平台编译失败则不发布，修好后再合并一次（版本号不用改）即可。

工作流用 `GITHUB_TOKEN` 建标签，不会再触发一轮构建。仍保留两种手动方式：推送 `v*` 标签，或 Actions → build → Run workflow 填 tag。

## Mac 编译机（可选，自托管）

GitHub 托管的 `macos-15` 机器经常排不上队，Mac 任务等很久后被取消，导致整次发布失败。可以让自己的 Mac（如 Mac mini）当编译机：

1. Mac 上装好 Xcode 命令行工具（`xcode-select --install`）、Node.js（`npx` 打包桌面 App 用）。Rust 由工作流自动安装。
2. 仓库 Settings → Actions → Runners → New self-hosted runner，选 macOS / ARM64，按页面上的命令下载并 `./config.sh`；
   然后 `./svc.sh install && ./svc.sh start` 作为后台服务运行（开机自启）。默认标签 `self-hosted, macOS, ARM64`。
3. 仓库 Settings → Secrets and variables → Actions → Variables 新建变量 `MACOS_RUNNER`，值为 runner 的标签，如 `rdesk-mac`（注册时加的自定义标签），或 JSON 数组 `["self-hosted","macOS","ARM64"]`。

设了变量后，push 和手动运行的 darwin-arm64 / darwin-amd64 任务（x64 在 Apple 芯片上交叉编译）都在这台 Mac 上跑；
Pull Request 的构建仍用 GitHub 托管机，避免外部 PR 的代码在自己的 Mac 上执行。删掉变量即恢复托管机。
Mac 需要开机联网；关机时 Mac 任务会一直排队，发布也会等它。

## 托管 Mac 排不上队时

- `retry-macos.yml`：build 结束时如果只有 macOS 任务被取消（排队超时，不是编译失败），自动重跑这些任务，最多 2 次；重跑成功后 release 任务照常发布。
- 还是不行：在自己的 Mac 上运行 `scripts/mac-release.sh`（本机架构）或 `--arch x64`，产物放在 `dist-mac/`；
  加 `--upload` 直接传到 `v<版本>` 的 Release（需要对仓库有写权限的 `gh` 登录，Release 不存在会新建）。
