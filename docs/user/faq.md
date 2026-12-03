# 常见问题

## 反馈问题

在 [GitHub Issues](https://github.com/msojocs/clash-master/issues) 中报告问题，请写明系统版本、安装方式和复现步骤，并附上诊断包：

1. 打开“设置 → 高级 → 导出诊断信息”，点击“导出”。
2. 诊断包保存在“下载”目录，文件名是 `clash-master-diagnostics-<日期>-<时间>.zip`。

诊断包中有系统信息、各组件的版本、运行状态、设置和生成的内核配置、应用日志的最后 2 MB、内核日志的最后 1 MB，以及最近 5 份崩溃日志。导出时会去掉密码、密钥、链接中的 token 和访问过的网站，用户目录写成 `~`。上传前仍然建议打开看一眼。

**不要**直接上传数据目录中的文件，订阅文件和设置里有订阅链接和密钥。

日志在数据目录的 `logs/` 中（数据目录见[安装与卸载](install.md#数据位置)），也可以从托盘菜单“更多 → 打开日志目录”打开：

- `app.log`：应用日志；`core.log`：内核日志。每份最大 8 MB，最多保留 5 份，超过 7 天的删除。
- `panic-<日期>-<时间>.log`：应用崩溃时写入。

需要更详细的日志时，在“设置 → 高级”中把应用日志级别调到 debug，或者用环境变量 `CLASH_MASTER_LOG=debug` 启动。

## 启动和崩溃

**提示“Clash Master 上次运行时出错了”**：应用上次崩溃了，详细信息写在日志目录的 `panic-*.log` 中。按提示导出诊断信息并[反馈](#反馈问题)。

**提示“内核意外退出，正在重启”**：内核崩溃后应用会自动重启它；1 分钟内崩溃超过 3 次就不再重启，提示“内核启动失败”。这时可以在通知中点“查看日志”，找到原因后点“重试”。常见原因：

- 端口被占用，见下一节。
- 订阅的配置有错误。换一个订阅试试，或者在“订阅”页中检查增强项（扩展配置、扩展脚本）。
- 杀毒软件删除或拦截了内核程序（`cores/mihomo.exe`），见 [Windows](#windows)。

**Linux 上窗口打不开或一闪而过**：Clash Master 用 GPU 渲染界面，需要可用的 Vulkan 或 OpenGL 驱动。

- 在终端中运行 `clash-master`，查看输出的错误。
- 虚拟机和没有显卡驱动的环境可能无法运行，请安装显卡驱动或启用虚拟机的 3D 加速。
- 多显卡的电脑可以用环境变量 `ZED_DEVICE_ID` 指定显卡，值是 `lspci -nn` 中方括号里冒号后面的设备号，例如 `ZED_DEVICE_ID=0x1234 clash-master`。
- AppImage 无法启动时，先确认系统有 FUSE，或者加上 `--appimage-extract-and-run` 运行，见[安装与卸载](install.md#appimage)。

**看不到托盘图标**：Linux 上托盘图标需要桌面支持 StatusNotifierItem。KDE、Xfce、Cinnamon 等一般直接支持；GNOME 需要安装 AppIndicator 扩展（例如 Ubuntu 自带的 “Ubuntu AppIndicators”）。没有托盘时，关闭窗口只会把它最小化；静默启动 10 秒后仍然没有托盘图标的话，会打开窗口。再次运行 `clash-master` 也会显示已经在运行的窗口。

## 端口被占用

提示“mixed-port 的端口 7897 正被占用”之类的消息，通常是因为 Clash Verge Rev 还在运行：两个客户端默认都用 `7897`。退出 Clash Verge Rev，或者在“设置 → 网络”中换一个端口（可以点“随机选择空闲端口”），然后重启内核。

外部控制器（默认 `127.0.0.1:9097`）的地址被占用时，应用保留原来的地址，并给出提示。

## 系统代理不起作用

- 先确认“首页”中内核在运行，所选节点的延迟测试能通过。
- **Linux**：只有 KDE 和 GNOME 及其衍生桌面会读取应用写入的代理设置。在其他桌面上，或者对于不读取系统设置的程序（大多数命令行工具），可以：
  - 使用托盘菜单“更多 → 复制代理环境变量”，把复制的命令粘贴到终端中执行，之后在这个终端中运行的程序会走代理。命令的格式（bash、fish、PowerShell 等）在“设置 → 常规”中选择。
  - 或者使用 [TUN 模式](guide.md#tun-模式)，它不依赖程序是否遵循代理设置。
- **Windows**：部分程序（例如一些游戏和命令行工具）不读取系统代理，同样可以用 TUN 模式。
- 代理设置被其他程序（例如另一个代理客户端）改掉时，可以打开“设置 → 系统代理 → 守护”自动改回。

## TUN 模式

**Linux 上安装服务时没有弹出密码框**：系统没有运行图形认证程序（polkit 认证代理），一些窗口管理器（例如 Sway、Hyprland）默认没有。应用会显示“在终端中完成”和一条 `sudo` 命令，复制到终端中运行，完成后点“重新检查”。也可以安装并启动一个 polkit 认证代理（例如 `polkit-gnome` 或 `lxqt-policykit`）。

**提示“服务正被其他用户使用”**：这台电脑上的另一个用户正在通过服务运行内核。点“接管”会停止对方的内核，改为运行你的；点“暂不”则不使用 TUN 模式，内核以普通权限运行。

**打开 TUN 后上不了网**：

- 打开过“严格路由”的，先关闭它再试（默认关闭）。严格路由会阻止流量绕过 TUN，局域网中的设备也可能无法访问本机的服务。
- 其他 VPN 或代理软件的虚拟网卡可能与它冲突，先关闭它们。
- 把 DNS 劫持保持为默认的 `any:53`。

**Windows 上的 UAC 对话框显示“未知发布者”**：本项目没有代码签名，这是正常的。

## Windows

- **SmartScreen 提示“Windows 已保护你的电脑”**：程序没有代码签名，下载量少的新版本尤其容易出现。点击“更多信息”，然后点击“仍要运行”。可以先按[安装与卸载](install.md#下载)中的方法核对 sha256。
- **杀毒软件报毒或删除了文件**：代理内核（mihomo）常被误报。可以把安装目录（默认 `%LOCALAPPDATA%\Programs\clash-master`）加入杀毒软件的排除列表。
- **系统版本不支持**：需要 Windows 10 1803 或更高版本，更早的系统上安装程序会提示后退出。

## Geo 数据下载失败

第一次启动时要从 GitHub 下载 Geo 数据，失败时再尝试 jsDelivr 镜像。都失败时内核照常启动，但 `GEOIP`、`GEOSITE` 规则可能无效。

- 网络恢复后，在“设置 → 内核 → Geo 数据”中重试。
- 也可以在别处下载 [MetaCubeX/meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat/releases) 发布的 `Country.mmdb`、`ASN.mmdb`、`GeoIP.dat`、`GeoSite.dat`，在同一处点击“导入”，然后重启内核。

## 订阅更新失败

- 订阅下载依次尝试直连、经内核代理、经系统代理。全部失败时，先在浏览器中打开订阅链接，确认它本身可以访问。
- 有的机场按 User-Agent 决定返回什么内容，只给认识的客户端返回 Clash 配置。可以在订阅的信息中把 User-Agent 改成机场推荐的客户端。
- 提示证书错误的，确认地址可信后可以打开“跳过证书校验”。
- 订阅返回的必须是 Clash（mihomo）格式的配置。只有分享链接（`vmess://`、`ss://` 等）的订阅无法导入，请使用机场提供的 Clash 订阅链接。

## 全局快捷键不起作用

- **Wayland**：Wayland 不允许应用注册全局快捷键，这些快捷键只在窗口内有效。在桌面的快捷键设置中绑定设置页给出的命令（`clash-master --action <名称>`）即可。
- 设置页显示“未生效：该快捷键已被其他程序占用”时，换一个组合键。

## 卸载后留下的东西

- 数据目录（订阅、设置和日志）默认保留，位置见[安装与卸载](install.md#数据位置)，不再需要时手工删除。
- TUN 服务：Windows 安装版和 deb、rpm 卸载时会处理；其他方式需要先在应用中卸载服务。Windows 上服务程序在 `C:\Program Files\clash-master-service\`，Linux 上（AppImage、tar.gz 安装的）在 `/usr/local/lib/clash-master-service/`。
- Linux 的 AppImage 和 tar.gz 集成过桌面的，菜单项在 `~/.local/share/applications/io.github.msojocs.clash_master.desktop`。
- 开机自启打开过的：Windows 卸载程序会删除注册表项；Linux 上在卸载前关闭开机自启，或者删除 `~/.config/autostart/io.github.msojocs.clash_master.desktop`。

## 已知的限制

- 不支持 macOS，暂时没有 Windows arm64 版本。
- 程序没有代码签名。
- 应用更新只提示新版本，需要手动下载安装。
- Linux 上系统代理只对 KDE 和 GNOME 系的桌面有效；Wayland 下没有全局快捷键。
- WebDAV 备份暂时没有界面。
- 界面语言只有简体中文和英语。
