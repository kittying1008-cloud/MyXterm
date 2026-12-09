# MyXterm 简体中文版

基于 [adramelech/MyXterm](https://github.com/adramelech/MyXterm) v0.1.1 的非官方简体中文定制分支，用于在中文界面中管理 SSH 会话、终端、文件传输和网络工具。原项目采用 Apache-2.0 许可证，本分支保留原作者版权及许可声明。

当前仓库：[kittying1008-cloud/MyXterm](https://github.com/kittying1008-cloud/MyXterm)。汉化版本标识：`0.1.1+zh-CN.2`。

## 这个版本做了什么

- 将菜单、会话编辑、连接提示、认证界面、文件管理、设置和常用工具的界面文案改为简体中文。
- 保留协议参数、配置字段、快捷键、控件标识和终端输出的原有含义；终端中远端程序的输出不会被自动翻译。
- macOS 的配置与缓存使用 `MyXterm-zh-CN` 目录，便于与原版的文件分开保存。
- 修复系统 OpenSSH 控制套接字路径过长的问题：为临时监听文件名预留空间，必要时使用更短的私有目录。
- 构建时关闭官方更新检查，避免中文定制版被官方版本替换。

当前已在 **macOS Apple Silicon** 上进行本地编译与界面检查。Windows、Linux 和 Intel Mac 的汉化版尚未完成本地验证，不能直接沿用原项目的验证结论。少量系统菜单和技术术语保留英文，例如 GPUI 需要的原生 `Window` 菜单。

想了解代码怎么组织、SSH 如何连接、汉化修改在哪里，见 [中文项目解析](docs/zh-CN/PROJECT_GUIDE.md)。

## 安装与运行

**本仓库目前提供汉化源码，尚未发布中文安装包。** 原作者的 Homebrew、Scoop、官网及 Releases 下载入口提供的是原版，不是本仓库的汉化构建；不要通过替换命令中的用户名假设已有对应安装源。

### macOS 从源码运行

准备 Git、Xcode 命令行工具和 Rust。仓库的 `rust-toolchain.toml` 固定 Rust **1.100.0**，请按该版本构建。

```bash
git clone https://github.com/kittying1008-cloud/MyXterm.git MyXterm-zh-CN
cd MyXterm-zh-CN
MYXTERM_VERSION=0.1.1+zh-CN.2 \
MYXTERM_COMMIT="$(git rev-parse --short HEAD)" \
cargo run --profile fast -p myxterm-desktop --no-default-features
```

`fast` 是上游已有的优化开发配置。需要发布配置时，可将 `--profile fast` 改为 `--release`，编译时间会更长。保留 `--no-default-features`，它会关闭官方更新检查。

以上命令运行编译后的程序，不会自动向“应用程序”文件夹安装 `.app`。本地已有的中文 `.app` 是独立打包的定制构建，不代表本仓库已经发布经 Apple Developer ID 签名或公证的安装包。内嵌 RDP 还需要单独构建辅助程序，不能仅凭主程序构建成功判断所有远程协议均已验证。

通用构建依赖和上游打包流程见 [构建文档](docs/BUILD_GUIDE.md)；其中涉及官方发布、签名和商店的流程属于上游配置，不是本汉化分支的可用安装入口。

## 数据保存在哪里

macOS 普通模式的默认路径如下，`~` 代表当前用户的主目录：

| 内容 | 路径 |
|---|---|
| 设置、会话和工作区 | `~/Library/Application Support/MyXterm-zh-CN` |
| 默认日志 | `~/Library/Application Support/MyXterm-zh-CN/logs` |
| 缓存和临时文件 | `~/Library/Caches/MyXterm-zh-CN` |
| 系统 OpenSSH 已知主机 | `~/.ssh/known_hosts` |

这里只分离了 macOS 的配置和缓存目录；SSH 信任文件、系统密钥串及便携模式仍遵循上游机制，不表示所有凭据完全隔离。Windows 与 Linux 暂时沿用上游数据目录，尚未实现对应的汉化专用目录。更多说明见 [数据位置文档](docs/user/DATA_LOCATIONS.md)。

升级或替换程序前，请自行备份配置与会话。不要把自己的会话文件、密钥、密码、日志或连接截图提交到仓库。

## 修改与验证

界面翻译主要在 `apps/desktop/src/`，路径隔离在 `crates/paths/src/lib.rs`，OpenSSH 套接字修复在 `apps/desktop/src/connect.rs`。这是一份直接修改 Rust 文案的定制版，当前没有语言切换框架；同步上游时需要重新检查翻译和测试。

可从以下检查开始：

```bash
cargo fmt --all --check
cargo test --profile fast -p myxterm-paths
cargo test --profile fast -p myxterm-desktop --no-default-features control_
```

这些命令只覆盖格式、路径和部分相关测试，不能代替完整工作区测试或真实远程连接验证。平台验证及本次发布说明见 [中文项目解析](docs/zh-CN/PROJECT_GUIDE.md)。

## 来源与许可证

原项目由 **Pavel Stegnii** 开发；本仓库提供简体中文适配和相关修正，是独立维护的非官方分支。MyXterm 名称及原项目商标不因代码许可而转让。

保留 [LICENSE](LICENSE)、[NOTICE](NOTICE) 和 [第三方许可说明](THIRD_PARTY_LICENSES.md)。完整上游说明保存在 [README.upstream.md](README.upstream.md)，其中的官方安装方式和验证记录请按上游项目理解。

反馈汉化相关问题时，请注明使用的提交或版本，并使用虚构主机、路径和测试数据。
