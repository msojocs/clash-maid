# 08 · 路线图、测试与风险

## 1. 里程碑

优先级与 [01-overview.md](01-overview.md#21-功能范围) 的功能表对应：P0 在 M1 完成，P1 在 M2、M3 完成，P2 放到 M5。

| 里程碑 | 范围 | 完成标准 |
| --- | --- | --- |
| **M0 技术验证** | 用一次性原型验证高风险点，详见下表 | 每一项都有明确结论。不可行的项，先更新本设计文档再进入 M1 |
| **M1 最小可用**（Sidecar） | `cm-mihomo`；CoreManager（仅 Sidecar，含渠道切换、内核升级、GeoData 更新）；ConfigStore 与 Effects；增强管道及黄金样本测试；ProfileService（URL / 文件导入、更新回退、定时更新、deep link 与 URL scheme）；代理页（节点选择、延迟测试、排序与筛选、Provider）；订阅页；基础设置页；系统代理（Windows、GNOME 系、KDE，含 PAC 与守护）；托盘；单实例；开机自启；日志 | P0 功能全部可用；不使用 TUN 的情况下，可以替代 CVR 完成日常使用 |
| **M2 功能补齐** | 主页、连接、日志、规则、测试页；Merge / Script 编辑器与试运行；规则、节点、代理组可视化编辑；DNS 覆写；完整的设置页；全局快捷键（Windows、X11，以及 Wayland 下的 `--action`）；系统通知；从 CVR 迁移；`zh-CN` 与 `en` 翻译补全 | P1 中除 TUN 以外的功能全部可用 |
| **M3 TUN 与服务** | `clash-maid-service`（SCM、systemd）；IPC 与信任模型；安装、修复、卸载界面；服务模式；服务模式下的内核升级；Windows 防火墙规则；服务代码的安全审查 | 普通用户在 Windows 和 Linux 上都能一键开启 TUN；§2 中服务相关的负面用例全部通过 |
| **M4 发布** | 全部打包格式（[07-platform.md](07-platform.md#10-打包与分发)）；更新检查与提示（只提示并给出下载链接）；崩溃兜底与诊断包导出；用户文档；公开 Beta，然后发布 1.0 | 发布前按 §2.5 的手工矩阵测试一遍，没有 P0 级问题 |
| **M5 增强**（P2） | 按安装方式原地自动更新（[07-platform.md](07-platform.md#9-应用自动更新)）；Wayland portal 全局快捷键；配置补全与悬停文档；本地与 WebDAV 备份；UWP 回环豁免；logind inhibitor；Linux 能力模式；流媒体解锁检测；链式代理与 Tunnels；命令面板；分享链接订阅自动转换；其余语言；Windows arm64；OpenRC | 按需排期 |

**M0 验证项**

| 验证项 | 内容 | 关联章节 |
| --- | --- | --- |
| 应用骨架 | `QuitMode::Explicit`；关闭窗口即销毁、再从托盘重建；`TitleBar` 与 Linux 客户端装饰 | [06-ui.md](06-ui.md#2-窗口模型) |
| 渲染兼容 | Windows 10 / 11（包括没有独立显卡的虚拟机）；Linux 的 X11 与 Wayland（GNOME、KDE），Intel / AMD 的 mesa 驱动、NVIDIA 闭源驱动、只有 llvmpipe 的虚拟机 | [07-platform.md](07-platform.md#103-linux) |
| 中文输入法 | 微软拼音、搜狗；fcitx5、ibus 在 X11 和 Wayland 下的表现 | [06-ui.md](06-ui.md#10-输入法与无障碍) |
| 托盘 | Windows 上在 GPUI 主线程创建 tray-icon；Linux 上 ksni 在 GNOME（AppIndicator）、KDE、Xfce、waybar 下的表现 | [07-platform.md](07-platform.md#1-托盘) |
| 控制通道 | reqwest 经 unix socket / 命名管道访问 mihomo；WebSocket 跑在自定义流上 | [02-core.md](02-core.md#8-cm-mihomoapi-客户端) |
| 列表性能 | 代理页 50 个组、5000 个节点；连接页 2000 条连接、1 Hz 刷新 | [06-ui.md](06-ui.md#9-性能目标与手段) |
| 编辑器 | `Editor` 打开 5 万行规则的 YAML 时的加载、滚动和编辑性能 | [05-profiles.md](05-profiles.md#71-文本编辑) |
| JS 引擎 | boa 运行几份常见的社区 Script 脚本，比较兼容性和耗时（只在本地验证，脚本不入库） | [04-config.md](04-config.md#63-merge-与-script-的语义) |

## 2. 测试策略

### 2.1 单元测试

- **cm-config**：增强管道的每个阶段；Merge 语义（深度合并、`dns` 浅合并、`hosts` 整体替换）；序列增强；权威字段的强制写回；结构版本迁移；CVR 导入的字段映射；Effects 表完整性检查（[04-config.md](04-config.md#5-变更副作用effects)）。
- **分享链接解析**：按各协议的分享链接格式自行编写测试用例，覆盖每种协议的常见参数和异常输入。
- **订阅下载**：响应头解析（`subscription-userinfo`、`content-disposition` 的两种写法、`profile-update-interval`）；URL 脱敏；base64 正文的识别。
- **JS 脚本**：资源限制的负面用例，包括死循环、深递归、超大返回值、日志刷屏、返回值不是对象。
- **平台无关的纯函数**：托盘模型生成、绕过列表格式化、PAC 端口替换、ProxyView 聚合、连接速率计算。

### 2.2 黄金样本测试

增强管道是一个纯函数（[04-config.md](04-config.md#61-输入与输出)），所以用目录形式的样本做测试：

```text
tests/golden/<case>/
├── profile.yaml            # 订阅
├── chain/                  # merge.yaml / script.js / rules.yaml / proxies.yaml / groups.yaml
├── global/                 # Merge.yaml / Script.js
├── base.yaml  settings.yaml  dns.yaml
└── expected.yaml           # 期望的运行时配置（以及 expected-logs.json）
```

- 样本全部自行编写：增强管道的每个阶段（[04-config.md](04-config.md#62-阶段)）至少有一个最小样本，再加若干个多阶段组合的场景。不使用其他项目的测试用例，也不使用真实订阅。
- 与 CVR 的兼容性用对照的方式检查：在 CVR 中使用同样的订阅和增强项，比较它生成的运行时配置与本项目的输出。这是开发时的手工检查，CVR 生成的文件不进入仓库。
- `cargo xtask golden --bless` 用当前输出更新期望文件，变更需要在代码审查中逐个确认。

### 2.3 集成测试

- **真实内核**：CI 下载固定版本的 mihomo（stable 和 alpha 各一个，带缓存），以 Sidecar 方式启动，覆盖 REST 接口、各个 WebSocket 流、`Patch` / `Reload` / `Restart` 三种下发策略、配置无效时的回滚、`kill -9` 内核后的崩溃恢复。
- **模拟订阅服务器**：用 axum 起一个本地服务，模拟各种响应头、重定向、超大正文、证书错误、超时，验证下载策略回退。
- **特权服务**：GitHub 的 Linux runner 可以免密 sudo，Windows runner 本身就是管理员，所以可以在 CI 中真正安装服务。覆盖安装、升级、卸载流程，以及信任模型的负面用例：未登记的内核、bundle 中的 `..` 和绝对路径、符号链接、未授权的 uid / SID、另一个用户抢占（`OwnerBusy`）、协议版本不匹配。Linux 上额外验证 TUN 设备确实被创建。
- **系统代理**：Windows 上对 WinINet 做读写往返测试；Linux 上在 `dbus-run-session` 中对 gsettings 做读写往返测试。测试结束后恢复原设置。
- **模糊测试**：用 `cargo-fuzz` 测服务端的 CBOR 请求解码和 bundle 校验，作为 CI 的定时任务。目标在 `fuzz/` 中，它是单独的工作区：`request` 把任意字节解码为请求，解码成功的再编码、解码一次，结果应当不变；`bundle` 检查通过校验的路径都是普通的相对路径，不区分大小写时也不重复，并且没有一个文件同时是另一个文件的上级目录。本地运行 `cargo +nightly fuzz run request -- -dict=fuzz/request.dict`（用 musl 版的 cargo-fuzz 时加上 `--target x86_64-unknown-linux-gnu`）。

### 2.4 UI 测试

- 用 `#[gpui_kit::test]` 测试：快照泵、设置的乐观更新与回滚、页面切换后任务被取消、Action 派发、关键页面的交互（导入订阅、选择节点、修改端口）。
- **模拟内核**：`cargo xtask mock-core` 在本地 socket 上提供一个假的 mihomo 控制器，可以生成任意规模的 `/proxies`、`/connections` 和日志流。它用于 UI 开发、性能测量，以及在没有网络的环境中演示。

### 2.5 性能与手工测试

- **基准**：用 criterion 测增强管道（5 万条规则的订阅）、ProxyView 聚合（5000 个节点）、连接差分（2000 条连接）。CI 中性能下降超过 20% 时给出警告。
- **UI 性能**：每次发布前用模拟内核按 [06-ui.md](06-ui.md#9-性能目标与手段) 的指标测一遍。
- **手工测试矩阵**（发布前）：
  - Windows 10 22H2、Windows 11 最新版；100% / 150% / 200% 缩放；多显示器；安装、升级、卸载（仅为我安装和为所有用户安装两种方式，后者分别用管理员账户和需要输入管理员密码的标准账户），任务栏固定的图标与窗口归为一组（快捷方式的 AUMID）。
  - Ubuntu 22.04 与 24.04 GNOME（X11、Wayland）；Fedora KDE（Wayland）；Debian 12 Xfce；Arch + Hyprland。
  - 中文输入法；托盘；开机自启；注销与关机时系统代理是否被恢复；睡眠唤醒后的流与系统代理。

## 3. CI 与发布

| Job | Runner | 内容 |
| --- | --- | --- |
| lint | ubuntu-22.04、windows-latest | `cargo fmt --check`；`cargo clippy --workspace --all-targets -D warnings`（两个平台都跑，因为有大量 `cfg` 代码）；`cargo xtask licenses --check`（打包进程序的依赖的许可证都在白名单中，白名单只包含与 GPL-3.0 兼容的许可证，例如 MIT、BSD、Apache-2.0、MPL-2.0、LGPL、GPL-3.0，拒绝 GPL-2.0-only 等不兼容的许可证；第三方许可证清单是否最新）；`cargo deny check advisories bans sources`（安全公告、撤回的版本、禁止的依赖、依赖的来源，重复依赖只提示，配置在 `deny.toml`）；`cargo xtask deps`（crate 之间的依赖方向，[01-overview.md](01-overview.md#6-工程结构)） |
| test | ubuntu-22.04、windows-latest | 单元测试、黄金样本、集成测试（真实内核、模拟订阅服务器、特权服务） |
| build | `x86_64-pc-windows-msvc`（windows-latest）；`x86_64-unknown-linux-gnu`（ubuntu-22.04 容器）；`aarch64-unknown-linux-gnu`（ubuntu-22.04-arm） | release 构建，产物上传为 artifact |
| release | 推送 `v<version>` tag 时发布正式版或预发布版；推送到 main 时发布预览版（见下） | `cargo xtask bundle` 生成全部格式 → 计算 sha256 → `cargo xtask release-manifest` 生成并签名 `latest.json` → 上传到 GitHub Release |
| fuzz | 每周定时 | 运行模糊测试，各目标限时 |

- 使用 `Swatinem/rust-cache` 缓存构建；mihomo 按版本号缓存。
- 更新清单的 minisign 私钥只存在于 release 环境的 secrets 中，PR 构建无法访问。它只用于校验应用更新（[07-platform.md](07-platform.md#9-应用自动更新)），不是代码签名；本项目不做代码签名。
- 工作流在 `.github/workflows/` 中：`ci.yml` 是 lint 和 test，`release.yml` 是 build 和 release，`fuzz.yml` 是 fuzz；前两者共用 `.github/actions/setup`（Linux 构建库、打包工具、`rust-toolchain.toml` 指定的工具链、缓存）。

**发布步骤**

1. 运行 `cargo xtask set-version <version>`，它改写 `Cargo.toml`、`Cargo.lock`、`fuzz/Cargo.lock` 中的版本，并在 metainfo 中加上该版本的 `<release>`（`bundle` 会检查）。提交并推送到 main，CI 通过后再在这个提交上打 `v<version>` tag 并推送。完整流程和失败处理见 `.claude/skills/release/SKILL.md`。
2. `release.yml` 检查 tag 与版本一致，在 Linux 的 x86_64 和 aarch64 上分别生成 deb、rpm、tar.gz 和 AppImage，在 Windows 上生成 x64 的安装程序和便携版 zip，按 GitHub 附件的命名规则改名（预发布版本号中的 `~` 换成 `.`），连同 `SHA256SUMS` 上传并直接发布，发布说明自动生成；版本号带 `-` 的标记为预发布。
3. `manifest` job 接着下载附件，以发布说明为 `notes` 生成 `latest.json`，上传到该发布和 `updater-alpha`（没有时建立，标记为预发布，不会成为 latest）。

**预览版**：推送到 main 时，如果 `Cargo.toml` 的版本是 `0.2.0-alpha.1` 这样的预发布版本，`release.yml` 以“版本号.运行序号”（例如 `0.2.0-alpha.1.57`）自动发布，不用打 tag：构建前用 `cargo xtask set-version` 把这个版本写进 `Cargo.toml`、两个 `Cargo.lock` 和 metainfo（只在 CI 中，不提交），之后同样按上面第 2、3 步发布，tag 建在该提交上。按语义化版本它比 `0.2.0-alpha.1` 和之前的预览版都新，比 `0.2.0` 旧。版本是正式版时 main 上的推送不发布，正式版只通过 tag 发布。同一分支的运行排队执行，排队中的被更新的推送替换。手动运行 `release.yml` 只构建，产物保留在 artifact 中。

预发布版本被标记为预发布，不会成为 latest，所以只有 Alpha 渠道（读取 `updater-alpha` 下的清单）收到更新提示。

## 4. 风险与对策

| 风险 | 影响 | 对策 |
| --- | --- | --- |
| GPUI 和 GPUI Kit 尚未稳定，API 变化快 | 升级时大量改动；上游问题会阻塞我们 | 通过 gpui-kit 精确锁定 `gpui-pre` 版本；每个里程碑集中升级一次，单独提交；只有 `crates/app` 依赖 UI 框架；问题优先向上游反馈和提交修复 |
| Linux 渲染兼容性 | wgpu 优先 Vulkan、回退 GL；虚拟机、老显卡、NVIDIA 驱动下可能黑屏或无法启动 | M0 的测试矩阵；文档中说明 `ZED_DEVICE_ID` 等环境变量；找不到适配器时给出明确报错（[07-platform.md](07-platform.md#103-linux)） |
| 中文输入法 | 无法在输入框中输入中文，基本不可用 | M0 专门验证；发现问题向上游提交修复（[06-ui.md](06-ui.md#10-输入法与无障碍)） |
| Linux 托盘碎片化 | GNOME 默认没有托盘，用户关闭窗口后找不回应用 | 检测托盘宿主，缺失时改为最小化而不是销毁窗口，并给出安装扩展的提示（[07-platform.md](07-platform.md#15-linux-后端)） |
| Wayland 的限制 | 全局快捷键、抢占焦点、无窗口时写剪贴板都受限；窗口位置无法由程序设置，`state.yaml` 中的位置只能在 Windows 和 X11 上恢复 | 命令行 `--action`，之后接入 portal；剪贴板改为对话框复制；位置恢复在 Wayland 下只恢复尺寸 |
| 特权服务的安全性 | 以 root / SYSTEM 运行并接受本地 IPC，一旦有漏洞就是本地提权 | 信任模型（[03-service.md](03-service.md#4-信任模型)）；服务依赖最少、代码独立；CI 覆盖负面用例并做模糊测试；1.0 前请外部人员审查 |
| CVR 格式演进 | 订阅、增强项格式与 CVR 逐渐不一致，迁移和互相切换出问题 | README 中固定参考的 CVR 版本；黄金样本；未知字段原样保留；每个大版本前与 CVR 同步一次 |
| mihomo API 变化 | 字段改名或语义变化导致界面异常 | serde 忽略未知字段；CI 同时测 stable 和 alpha 内核；通过 `/version` 检查最低支持版本，过低时提示 |
| boa 的兼容性与性能 | 部分社区脚本无法运行或很慢 | 脚本引擎放在 trait 后面，必要时换成 `rquickjs`（[04-config.md](04-config.md#63-merge-与-script-的语义)） |
| 杀毒软件误报与 SmartScreen | 代理工具会安装服务、修改系统设置，容易被误报；程序没有代码签名，首次运行会被 SmartScreen 拦截 | 发布说明中写明 SmartScreen 的处理方式（[07-platform.md](07-platform.md#102-windows)）；发布页列出每个产物的 sha256；被误报时向杀毒厂商提交申诉 |
| 许可证 | 本项目采用 GPL-3.0，与 mihomo 和 CVR 相同。分发二进制时要履行 GPL 的义务；依赖的许可证必须与 GPL-3.0 兼容 | 每个发布都对应一个 tag，发布页提供完整源码；所有安装包附带本项目和 mihomo 的 `LICENSE`，以及第三方依赖的许可证清单 `assets/THIRD-PARTY-LICENSES.txt`（程序也内嵌一份，“关于”页可以查看）；`cargo xtask licenses --check` 拦截不兼容的依赖；CVR 只作为架构和功能的参考，不复制它的代码、测试用例和图标等资源 |

## 开放问题

1. **Linux 能力模式**：是否实现 `setcap` 方案作为服务模式的替代（[03-service.md](03-service.md#9-备选linux-能力模式p2)）。
2. **默认端口**：目前与 CVR 相同（mixed 端口 7897），好处是迁移后浏览器插件等外部配置不用改，坏处是两者同时运行时会冲突。另一种做法是首次启动时检测到冲突就换一个随机端口。
3. **默认 User-Agent**：`clash-maid/v{版本} (mihomo; clash.meta)` 是否会被只认白名单 UA 的机场拒绝？是否应该默认使用 `clash-verge/v2.x`？需要在 Beta 期间收集反馈（[05-profiles.md](05-profiles.md#41-请求)）。
4. **Windows 数据目录**：目前与 CVR 一样放在漫游的 `%APPDATA%` 下。但 `cores/`（内核约 30 MB）和 `logs/` 放在漫游配置文件中并不合适，在域环境中会拖慢登录。考虑把这两个目录移到 `%LOCALAPPDATA%`（[04-config.md](04-config.md#1-数据目录)）。
5. **软件源**：是否提供 APT / RPM 仓库（例如 OBS、Copr），让 deb / rpm 用户可以通过系统更新升级。
6. **最低系统版本**：Linux 以 glibc 2.35 为基线会把 RHEL 9 排除在外，是否可以接受。Windows 已定为 Windows 10 1803（[07-platform.md](07-platform.md#102-windows)）。
7. **无界面模式**：`cm-core` 不依赖 UI，可以做一个服务器上用的命令行版本。是否有这个需求，是否放进路线图。
