# <img src="assets/icon.svg" width="40" align="center" alt=""> Clash Maid

Clash Maid 是 [mihomo](https://github.com/MetaCubeX/mihomo) 的桌面客户端，支持 Windows、Linux 和 macOS。界面用 Rust 和 [GPUI Kit](https://gpui-kit.com) 编写，由 GPU 渲染，不依赖 WebView。

> 项目处于开发阶段，尚未发布正式版本。

## 功能

- 订阅：导入链接或本地文件，自动更新，`clash://install-config` 一键导入；扩展配置（Merge）、扩展脚本（JavaScript）和可视化的规则、节点、代理组编辑
- 代理组和节点选择、延迟测试，连接、规则和日志查看
- 系统代理（含 PAC 和守护）、TUN 模式（通过独立的特权服务运行内核）
- 托盘菜单、全局快捷键、开机自启、静默启动
- 内置 mihomo 稳定版和 Alpha 版，可在应用中更新内核；Geo 数据自动下载和更新
- 从 Clash Verge Rev 导入订阅和设置
- 简体中文和英语界面，浅色和深色主题

## 系统要求

| 平台 | 要求 |
| --- | --- |
| Windows | Windows 10 1803 或更高版本，x64 |
| Linux | x86_64 或 aarch64，glibc 2.35 或更高，X11 或 Wayland，支持 Vulkan 或 OpenGL 的显卡驱动 |
| macOS | macOS 12.0 或更高版本，Apple Silicon (arm64) 或 Intel (x64) |

## 文档

- [安装与卸载](docs/user/install.md)：Windows 安装程序和便携版，Linux 的 deb、rpm、AppImage 和 tar.gz，macOS 的 dmg
- [使用指南](docs/user/guide.md)
- [常见问题](docs/user/faq.md)：包括如何反馈问题
- [设计文档](docs/README.md)：架构、内核管理、特权服务、配置、平台集成和路线图

## 从源码构建

需要 [rustup](https://rustup.rs/)，仓库中的 `rust-toolchain.toml` 会安装对应版本的 Rust。

Linux（Debian、Ubuntu）上另外需要：

```sh
sudo apt install pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libfontconfig-dev
```

Windows 上需要 Visual Studio 的 C++ 生成工具和 Windows SDK。macOS 上需要 Xcode Command Line Tools。

```sh
# 下载开发用的 mihomo 内核到 target/cores
cargo xtask fetch-core
# 构建并运行
cargo run
```

开发构建的数据目录是 `clash-maid-dev`，与正式版分开。

打包用 `cargo xtask bundle --format <格式>`，格式有 `deb`、`rpm`、`tar`、`appimage`（Linux）、`nsis`、`zip`（Windows）和 `dmg`（macOS），详见 [docs/07-platform.md](docs/07-platform.md)；不带参数运行 `cargo xtask` 可以看到全部命令。Windows 和 macOS 的发布包要在对应平台上构建。

## 许可证

Clash Maid 按 [GNU GPL v3](LICENSE)（仅第 3 版）发布。

- 发布包中内置的 mihomo 内核同样以 GPL-3.0 发布，许可证随包附带。
- Geo 数据不随发布包分发，由用户的电脑从 [MetaCubeX/meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat) 下载。
- 第三方库的许可证见 `assets/THIRD-PARTY-LICENSES.txt`。

本项目参考了 [Clash Verge Rev](https://github.com/clash-verge-rev/clash-verge-rev)（2.6.0）的功能和架构，导入功能也按这个版本的数据格式编写；代码、测试和图标等资源都是独立编写的，与它没有从属关系。
