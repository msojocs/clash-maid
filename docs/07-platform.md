# 07 · 平台集成（Windows / Linux）

本章介绍 `cm-platform`，以及 `crates/app` 中直接和操作系统打交道的部分：托盘、系统代理、TUN 的平台事项、全局快捷键、开机自启、单实例与 URL scheme、通知与提权、会话结束、应用自动更新和打包分发。macOS 不在范围内，代码里也不保留 `cfg(target_os = "macos")` 分支。

## 0. 模块总览

| 模块 | Windows | Linux |
| --- | --- | --- |
| `tray` | `tray-icon 0.27`，菜单使用它依赖的 `muda` | `ksni 0.3`：StatusNotifierItem + DBusMenu，纯 D-Bus 实现，不依赖 GTK |
| `sysproxy` | 自己实现：WinINet（§2.2） | 自己实现：gsettings / kwriteconfig（§2.2） |
| `hotkey` | `global-hotkey 0.10` | X11 使用 `global-hotkey`；Wayland 使用命令行 `--action`，之后接入 portal（§4） |
| `autostart` | `HKCU\…\Run` | `$XDG_CONFIG_HOME/autostart/*.desktop` |
| `single_instance` | 文件锁 + 命名管道（tokio） | 文件锁 + unix socket（tokio） |
| `scheme` | `HKCU\Software\Classes\<scheme>` | `.desktop` 的 `MimeType` + `xdg-mime` |
| `elevation` | `TokenElevation`；`ShellExecuteExW`（`runas`） | `geteuid`；`pkexec` |
| `session` | GPUI 已处理 `WM_ENDSESSION`，我们挂 `on_app_quit` | `signal-hook`；P2：logind inhibitor |
| `paths` | Known Folders | XDG Base Directory |
| `uwp` | AppContainer 回环豁免（P2） | — |

系统通知和打开文件、目录、URL 直接使用 GPUI 的内置能力（§7），不在 `cm-platform` 里再封装。

`APP_ID` 是贯穿全章的标识：Windows 用作 AUMID（通知、任务栏分组），Linux 用作 `.desktop` 文件名、Wayland `app_id` 和托盘 id。定为 `io.github.msojocs.clash_maid`，与仓库 `github.com/msojocs/clash-maid` 对应。最后一段用下划线，是因为 D-Bus 和 `.desktop` 文件 ID 的规范不建议使用连字符。它决定了 `.desktop` 文件名、AUMID、托盘 id 和 polkit 策略名，发布后不再修改。

**线程约定**

- **Windows**：`tray-icon` 和 `global-hotkey` 都会在调用线程上创建一个隐藏的消息窗口，依赖该线程的 Win32 消息循环。GPUI 主线程的消息循环会分发本线程的所有消息，所以两者直接在 GPUI 主线程（`app::init`）中创建，不另开线程。
- **Linux**：`ksni` 使用默认的 tokio 后端，托盘服务作为一个任务跑在我们的 tokio 运行时上。`global-hotkey` 在 X11 下自己开一个线程监听按键。
- **回调只转发**：托盘、菜单、热键的事件回调（`TrayIconEvent::set_event_handler`、`MenuEvent::set_event_handler`、`GlobalHotKeyEvent::set_event_handler`、ksni 的 `activate`）只做一件事：把事件送进 `async_channel`。一个 GPUI 前台任务从 channel 取事件并派发 Action。回调中不访问任何 GPUI 状态。

## 1. 托盘

### 1.1 数据模型

托盘内容由一个纯函数从各个 Model 计算出来，两个平台后端只负责把它“画”出来：

```rust
pub struct TrayModel {
    pub icon: TrayIconKind,          // Idle / SysProxy / Tun / Error，再分浅色和深色两套
    pub tooltip: String,
    pub menu: Vec<MenuEntry>,
}

pub enum MenuEntry {
    Item { id: MenuId, label: String, enabled: bool, checked: Option<bool> },
    Radio { items: Vec<(MenuId, String)>, selected: usize },   // 代理模式
    Submenu { label: String, enabled: bool, items: Vec<MenuEntry> },
    Separator,
}

pub enum MenuId {
    Action(&'static str),                       // Action 名，例如 "ToggleSystemProxy"
    SelectProxy { group: String, node: String },
    UseProfile(Uid),
    OpenDir(DirKind),                           // 数据目录 / 日志目录 / 内核目录
}

pub enum TrayEvent { Activate, Menu(MenuId) }

pub trait TrayBackend {
    fn update(&mut self, model: &TrayModel) -> anyhow::Result<()>;
}
```

- `app::tray::build(inputs, locale) -> TrayModel` 的输入是 `RunState`、`Settings`、`Profiles`、`ProxyView`、`DelayStore` 的快照。它不依赖平台，可以直接做单元测试。
- **更新时机**：观察上述 Model，任何一个变化后防抖 200 ms 再重建。新菜单的哈希与上次相同时跳过，不触碰平台 API。
- **tooltip 单独刷新**：tooltip 中含有实时速率，按 1 Hz 刷新，内容没变时跳过。菜单不会因为流量变化而重建。
- **菜单 id 映射**：muda 和 DBusMenu 的 id 是字符串或整数。每次重建时依次分配 `m0`、`m1`……，同时生成一张 `id → MenuId` 表。这样组名和节点名里的任意字符（emoji、逗号、斜杠）都不需要转义。

### 1.2 菜单布局

```text
Clash Maid · 规则 · 我的机场              （禁用的标题行：当前模式与订阅）
显示主窗口
──────────
◉ 规则模式   ○ 全局模式   ○ 直连模式
──────────
节点选择  ▸  ✓ 香港 01   123 ms        （tray.proxy_groups：隐藏 / 子菜单 / 平铺）
             日本 02   87 ms
             …
             更多…                      （超过 100 项时出现，打开代理页并定位到该组）
订阅      ▸  ✓ 我的机场 / 备用订阅 / ── / 更新当前订阅 / 更新全部订阅
──────────
☑ 系统代理                              （mixed 和 http 端口都关闭时灰显）
☐ TUN 模式（需要安装服务）               （tun_capable 为 false 时灰显并标注原因）
──────────
更多      ▸  关闭所有连接 / 复制终端代理命令 / 重启内核 / ── /
             打开数据目录 / 打开日志目录 / 打开内核目录 / ── / 重启应用
──────────
退出
```

- 代理组的范围与代理页一致：`rule` 模式下不显示 `hidden` 组，`global` 模式下只显示 `GLOBAL` 组（[02-core.md](02-core.md#83-proxyview给-ui-用的代理视图)）。
- 只有 Selector 组的节点可以点选。URLTest、Fallback 等组也列出来，便于查看当前节点，但其中的项是禁用状态。
- 节点后面显示上次测速结果。菜单只在 `DelayStore` 变化时重建，不会主动发起测速。
- “单选”在 ksni 上用 `RadioGroup` 实现；muda 没有单选项，用三个 `CheckMenuItem` 模拟。
- 切换语言后（`Effects::LANGUAGE | TRAY`）整个菜单重建。

### 1.3 单击行为

`tray.click_action` 的取值与 CVR 的 `tray_event` 一一对应，迁移时直接转换：

| 本应用 | CVR | 行为 |
| --- | --- | --- |
| `ToggleWindow`（默认） | `main_window` | 主窗口存在且有焦点时关闭它（按 `close_behavior` 处理），否则打开并激活 |
| `ToggleSystemProxy` | `system_proxy` | 切换系统代理 |
| `ToggleTun` | `tun_mode` | 切换 TUN |
| `ShowMenu` | `tray_menu` | 左键也弹出菜单 |

不处理双击。原因是 Windows 上双击之前一定会先收到一次单击，如果单击是 `ToggleWindow`，双击就会把窗口开了又关。

### 1.4 Windows 后端

- **图标**：使用多尺寸 `.ico`（16、20、24、32 px，对应 100%–200% 缩放）。深浅色跟随**任务栏**的颜色，也就是 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\SystemUsesLightTheme`，而不是应用主题用的 `AppsUseLightTheme`。用一个后台线程对该键执行 `RegNotifyChangeKeyValue`，变化后通知主线程换图标。
- **tooltip**：Windows 限制为 127 个 UTF-16 字符，超出部分截断。内容示例：`Clash Maid · 我的机场\n香港 01\n↑ 1.2 MB/s  ↓ 3.4 MB/s`。
- **Explorer 重启**：tray-icon 会处理 `TaskbarCreated` 消息并重新添加图标，我们不需要额外处理。
- **不设置 `with_guid`**：Windows 会把托盘图标的 GUID 与可执行文件路径绑定，便携版移动目录或自动更新改名后，再用同一个 GUID 注册会失败。
- 菜单重建时调用 `set_menu` 整体替换，不逐项修改。

### 1.5 Linux 后端

- **托盘宿主**：KDE Plasma、Xfce（需要 `xfce4-statusnotifier-plugin`）、Cinnamon、Budgie、LXQt，以及 waybar 等 Wayland 面板都原生支持 SNI。GNOME 需要 AppIndicator 扩展：Ubuntu 默认安装，Fedora 等发行版需要用户自己安装。
- **启动**：使用 `assume_sni_available(true)` 启动 ksni 服务。这样开机自启时，即使面板还没有就绪也不会失败；`StatusNotifierWatcher` 上线后 ksni 会自动注册。
- **没有托盘宿主**：`watcher_offline` 回调中返回 `true`（保持服务，等待宿主上线），同时发布 `TrayHost::Missing`。为了避免开机时误判，启动后 10 秒内的离线不算数。确认缺失后：
  - 如果主窗口不存在，就打开它，因为用户没有其他入口可以找回应用；
  - 设置页显示提示，说明如何安装 AppIndicator 扩展；
  - `close_behavior == ToTray` 时，关闭窗口改为最小化窗口（`window.minimize_window()`），而不是销毁。
- **图标**：始终提供 `icon_pixmap`（由内置 PNG 生成 22、32、48 px 的 ARGB32 数据），保证 AppImage 和 tar 包也能显示。通过软件包安装时，hicolor 主题中有我们的 symbolic 图标，再额外提供 `icon_name`，让面板可以按自己的配色重新着色。
- **单击**：SNI 的左键对应 `Activate`。部分宿主（例如 GNOME 的 AppIndicator 扩展）左键直接弹出菜单，根本不发送 `Activate`。因此**所有功能都必须能从菜单中找到**，“显示主窗口”固定放在菜单前部。SNI 没有双击事件。
- **`ShowMenu`**：ksni 用常量 `Tray::MENU_ON_ACTIVATE` 声明“左键弹出菜单”。它是编译期常量，所以实现两个托盘类型，切换这个设置时重建托盘服务。
- **tooltip**：通过 SNI 的 `ToolTip` 提供。KDE 会显示；GNOME 扩展忽略它。按 [01-overview.md](01-overview.md#22-非目标)，Linux 不在图标上显示网速。

## 2. 系统代理

### 2.1 SysProxyService

`cm-core::sysproxy` 是一个 actor，负责计算目标状态、调用平台实现、守护和恢复。平台实现（`cm-platform::sysproxy`）只管读写：

```rust
pub trait SystemProxy: Send + Sync {
    fn backend(&self) -> ProxyBackend;                  // WinInet / Gnome / Kde / Unsupported
    fn honored(&self) -> bool;                          // 当前桌面环境会不会读取这些设置（§2.2）
    fn read(&self) -> io::Result<OsProxyState>;         // 手动代理、绕过列表、PAC URL、自动检测
    fn write(&self, state: &OsProxyState) -> io::Result<()>;
}
```

读出的 `OsProxyState` 可以原样写回，所以“恢复原设置”就是把接管前读到的值再写一次。

- **目标状态**：`system_proxy.enable` 为真时，内核 Running 或 Reloading 就写入手动代理或 PAC；Stopped 或 Failed 时恢复。Starting、Stopping、Crashed（等待自动重启）是短暂状态，保持不动，所以重启内核不会反复改系统设置。内核还没就绪时不会改系统设置（[02-core.md](02-core.md#4-启动流程sidecar) 第 9 步），内核进入 Failed 时会自动恢复（[02-core.md](02-core.md#5-停止重启与崩溃恢复)）。用户停止内核和应用退出时，由 `StopHook` 在停止内核之前恢复，应用退出之后不再接管。
- **端口**：优先使用 mixed 端口，mixed 关闭时用 http 端口。两者都关闭时，开关灰显，并提示“需要开启 mixed 或 http 端口”。主机取 `system_proxy.host`，默认 `127.0.0.1`。Linux 上使用 mixed 端口时同时写入 `socks`；Windows 不写，因为 WinINet 的 `socks=` 只支持 SOCKS4。
- **保存与恢复原设置**：第一次写入前读取系统当前的设置，与本应用要写入的设置一起记在 `state.yaml` 的 `sysproxy`（`prev` 和 `applied`）中。**先记录再写入**，写入失败时撤销记录，这样任何时候异常退出，下次启动都知道要恢复什么。端口变化后重新写入时，`prev` 保持不变。关闭或退出时：
  - 只有系统设置**仍然指向我们**（手动代理中有一项与 `applied` 的主机和端口一致，或者 PAC URL 除查询参数外与 `applied` 相同），才会动它；被其他程序改过就不碰，只清除记录。
  - 恢复为 `prev`。例如用户原来配置了公司代理，就还原成公司代理，而不是像 CVR 那样一律关闭。
  - 例外：如果 `prev` 开启的部分全都指向回环地址（多半是另一个已经不在运行的代理客户端），就保留地址、关闭开关，以免恢复成一个无效代理导致断网。
- **紧急退出**（§8.2）：`SysProxyService::restore_blocking` 在当前线程同步恢复，不经过 actor，也不写 `state.yaml`；下次启动时自检发现系统设置已经不指向本应用，清除记录即可。

### 2.2 平台实现

| | Windows | Linux：GNOME 系 | Linux：KDE Plasma |
| --- | --- | --- | --- |
| 写入方式 | WinINet：`InternetSetOptionW(INTERNET_OPTION_PER_CONNECTION_OPTION)`，同时写局域网连接和所有 RAS 条目（拨号、VPN），再用 `INTERNET_OPTION_SETTINGS_CHANGED` 和 `INTERNET_OPTION_REFRESH` 通知其他程序 | `gsettings set org.gnome.system.proxy`：`mode`（`none` / `manual` / `auto`）、`http`、`https`、`socks` 子键、`ignore-hosts`、`autoconfig-url` | `kwriteconfig5/6 --file kioslaverc --group 'Proxy Settings'`；然后发送 D-Bus 信号 `org.kde.KIO.Scheduler.reparseSlaveConfiguration`，让已经运行的 KDE 程序重新读取。同时也写一份 gsettings，供 GTK 程序和 Firefox 使用 |
| 读取方式 | `InternetQueryOptionW` | `gsettings get` | `kreadconfig5/6` |
| 生效范围 | 使用系统代理的程序：WinINet、WinHTTP 自动代理、Chromium、Edge 等；不影响 `netsh winhttp` 的静态设置 | GNOME、Cinnamon、Budgie、Unity、Pantheon 下的 GTK 程序和 Chromium；Firefox 读 GSettings | KDE 程序；Chromium 在 KDE 下读 kioslaverc |

- **两个平台都自己实现**，不使用 sysproxy-rs：Windows 上直接调用 WinINet，同时处理 RAS 条目；Linux 上 sysproxy-rs 只在 `XDG_CURRENT_DESKTOP` 恰好等于 `"KDE"` 时走 KDE 分支，其他情况一律用 gsettings，而且写完 kioslaverc 后不会通知已运行的程序。
- 同时开启多种模式时，按 自动检测 > PAC > 手动代理 的优先级读出和写入，与浏览器的取舍一致。
- Linux 桌面环境判断：
  1. 把 `XDG_CURRENT_DESKTOP` 按 `:` 切分，其中有 `KDE`，或者 `KDE_SESSION_VERSION` 存在，就判定为 KDE；
  2. 否则，只要系统中有 `org.gnome.system.proxy` schema（`gsettings list-keys org.gnome.system.proxy` 成功），就使用 gsettings；
  3. 以上都不满足时为 `Unsupported`，开关灰显并说明原因。
- **gsettings 可用但不在 GNOME 系桌面**（例如 Sway、Hyprland、Xfce）：照常写入，但在开关旁提示“当前桌面环境可能不读取系统代理设置”。原因是 Chromium 按桌面环境决定读哪里，在这些桌面上它只读 `http_proxy` 等环境变量。同时推荐使用 TUN，或者“复制终端代理命令”（§7.4）。

### 2.3 绕过列表

- 默认值覆盖本机和私有网段，与 CVR 的默认行为一致：
  - Windows：`localhost;127.*;192.168.*;10.*;172.16.*;…;172.31.*;*.local;<local>`（`172.16` 到 `172.31` 逐个列出，因为 WinINet 不支持 CIDR）；
  - Linux：`localhost,127.0.0.1,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,::1`。
- 组合规则与 CVR 的 `format_bypass` 相同：自定义列表为空时使用默认值；`use_default_bypass` 开启时使用“默认值 + 自定义”；否则只用自定义。
- 设置页的输入框接受逗号、分号和换行作为分隔符，内部存为列表，写入时再按平台格式输出：Windows 用 `;` 拼接；gsettings 用字符串数组；kioslaverc 用 `,` 拼接。

### 2.4 PAC 模式

- **PAC 服务**：直接基于 tokio 的最小 HTTP 服务（只有一个路径，不值得引入 hyper），只监听 `127.0.0.1`。系统设置指向它期间一直运行，包括内核重启期间和上次异常退出留下的设置；恢复之后停止。
  - 只响应 `GET` / `HEAD /pac`，`Content-Type: application/x-ns-proxy-autoconfig`，`Cache-Control: no-store`。每个连接处理一个请求，请求头不超过 8 KiB，5 秒内完成。
  - 校验 `Host` 头必须是唯一的，并且是 `127.0.0.1:<端口>` 或 `localhost:<端口>`，防止 DNS 重绑定攻击。
  - 端口：第一次随机分配，之后记在 `state.yaml` 的 `pac-port` 中并一直复用，保证 PAC URL 稳定。端口被占用时再换一个新的。
  - 内核还没就绪、不知道代理端口时返回 503。
- **内容**：`system_proxy.pac_content`，默认值是本项目内置的 `assets/default.pac`：所有请求返回 `PROXY 127.0.0.1:%mixed-port%; SOCKS5 127.0.0.1:%mixed-port%; DIRECT`。内容或端口变化时把 `%mixed-port%` 替换为当前实际使用的端口（§2.1）。占位符的写法与 CVR 相同，从 CVR 导入的自定义 PAC 可以直接使用。
- **URL**：写入系统的是 `http://127.0.0.1:<端口>/pac?t=<内容哈希前 8 位>`。内容变化时 URL 随之变化，迫使 WinINet 丢弃已缓存的 PAC 脚本。
- **校验**：保存 PAC 内容时，用 boa 解析一遍（与 Script 增强相同的资源限制），确认 `FindProxyForURL` 是一个函数，语法错误直接拒绝保存。

### 2.5 守护

`system_proxy.guard` 默认关闭，开启后检查间隔默认为 30 秒。比较时忽略写法差异（大小写、绕过列表的顺序），只看生效的内容。

第一版只做定时检查。之后可以加上事件驱动，尽早发现篡改：

| 平台 | 变化通知 |
| --- | --- |
| Windows | 后台线程对 `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings\Connections` 执行 `RegNotifyChangeKeyValue` |
| Linux（gsettings） | 在 session bus 上监听 dconf 的 `ca.desrt.dconf.Writer.Notify` 信号，前缀为 `/system/proxy/` |
| Linux（KDE） | 用 inotify 监听 `kioslaverc` |

- 收到通知或定时器到期后，防抖 1 秒，再读一次系统设置。与目标状态不一致时重新写入，并记录日志。
- **防止互相争抢**：1 分钟内被篡改超过 5 次，就暂停本次运行期间的守护，并发出通知（§7.1），提示“系统代理被其他程序反复修改，可能有另一个代理客户端在运行”。否则两个都开了守护的客户端会无休止地互相覆盖。通知上的“重新启用”按钮，或者修改守护设置，都会重新开始守护并立即检查一次。

### 2.6 启动自检

启动时 `state.yaml` 中还有 `sysproxy` 记录，说明上次没有恢复（崩溃、被强杀，或者紧急退出）。先读一次系统设置：

- 已经不指向本应用（§2.1 的判断）：只清除记录。
- 系统代理开关打开，并且上次退出时内核在运行（`running` 标记，决定这次是否自动启动内核）：先保持不动，内核就绪后由正常流程接管，写入的值相同就不再写。启动流程结束时再同步一次，内核没有启动时按 §2.1 恢复。
- 其他情况：立即按 §2.1 恢复。

记录中保存了当时写入的值，所以即使这次的端口与上次不同，也能正确判断。

## 3. TUN 的平台事项

TUN 本身由 mihomo 实现，客户端负责的是“谁来启动内核”（[03-service.md](03-service.md)）和以下平台差异：

**Windows**

- wintun 由 mihomo 内嵌并在运行时加载，客户端不需要分发 `wintun.dll`。CVR 同样不分发。
- **防火墙**：开启 `allow-lan` 时，Sidecar 模式下 mihomo 第一次监听 `0.0.0.0` 会触发 Windows 防火墙的提示。内核升级后路径改变（`<data>/cores/`），会再提示一次。服务模式下的 mihomo 在会话 0 中运行，**不会弹出提示，入站连接直接被拦截**。因此服务在安装时为受保护目录中的内核添加一条入站防火墙规则，卸载时删除。
- **DNS 泄漏**：Windows 会向所有网卡的 DNS 并行查询。设置页在 Windows 上提示开启 `strict-route`，sing-tun 会据此添加防火墙规则，阻止经由其他网卡的 DNS 查询。

**Linux**

- `/dev/net/tun` 必须存在。在部分容器和精简系统中不存在，服务启动内核前会检查，不存在时返回明确的错误。
- **路由冲突**：`auto-route` 会接管路由，可能影响 Docker 网桥和 Tailscale 等。设置页的“排除地址”提供预设：Docker（`172.17.0.0/16`）、Tailscale（`100.64.0.0/10`、`fd7a:115c:a1e0::/48`），以及本机所有局域网网段。

**两个平台通用**

- TUN 和系统代理同时开启时不会出错，只是系统代理多余了。UI 给出一个可以关闭的提示，但不强制关闭系统代理。
- `tun_capable` 为 false 时，打开 TUN 开关（主页、设置页、快捷键）会先打开“安装服务”说明对话框（[03-service.md](03-service.md#7-安装升级卸载)），服务就绪后自动打开 TUN；这个构建没有服务程序时开关灰显，快捷键只提示。托盘菜单里的 TUN 项仍然灰显。

## 4. 全局快捷键

### 4.1 动作与存储

| Action | CVR 函数名 | 说明 |
| --- | --- | --- |
| `ToggleWindow` | `open_or_close_dashboard` | |
| `ModeRule` / `ModeGlobal` / `ModeDirect` | `clash_mode_rule` / `clash_mode_global` / `clash_mode_direct` | |
| `ToggleSystemProxy` | `toggle_system_proxy` | |
| `ToggleTun` | `toggle_tun_mode` | |
| `CloseMainWindow` | `entry_lightweight_mode` | 本应用没有单独的轻量模式，关闭窗口就是轻量模式（[06-ui.md](06-ui.md#2-窗口模型)） |
| `ReloadConfig` | `reactivate_profiles` | 重新生成运行时配置并应用 |
| `Quit` | `quit` | |
| `CopyProxyEnv`、`UpdateCurrentProfile`、`UpdateAllProfiles`、`RestartCore`、`CloseAllConnections` | — | 本应用新增，默认不绑定 |

- **存储**：`hotkeys.bindings` 是 `BTreeMap<动作名, 按键>`，按键以规范字符串保存，例如 `Ctrl+Alt+P`：修饰键按 `Ctrl`、`Alt`、`Shift`、`Super` 的顺序排列，字母大写，功能键写作 `F1`–`F24`，其余键写作 `Space`、`PageUp` 等。读取时放宽大小写和修饰键的写法（`control`、`win`、`cmd` 等），无法解析的条目在设置页标为“无效”。CVR 的 `"func,key"` 列表在迁移时转换（[04-config.md](04-config.md#82-从-clash-verge-rev-迁移)）。
- **`hotkeys.enable_global`**（默认 true）：关闭后，这些绑定不注册为系统热键，只在本应用窗口有焦点时生效。这与 CVR 关闭全局热键时的行为一致。窗口内的绑定由 GPUI 的按键拦截器（`intercept_keystrokes`）处理，它在按键分发之前运行，命中后停止传播；输入框正在接收字符（例如用 AltGr 组合输入）时不拦截。
- **录入**：点“设置”后进入录入状态，同样由按键拦截器捕获下一个按键组合，Esc 取消。离开快捷键页、切换页面或窗口失去焦点时自动结束录入。录入期间暂时注销所有系统热键，否则按下已绑定的组合会被系统热键截走。
  - 要求至少包含 Ctrl、Alt 或 Super 之一；F13–F24 平时用不到，可以单独使用。
  - 按住 Shift 的符号键，GPUI 报告的是符号本身（`!`），按美式键盘布局换回键本身并加上 Shift（`Shift+1`）。
  - 与其他动作的绑定冲突，或者与应用内的单键绑定相同（[06-ui.md](06-ui.md#6-action-与按键)，例如 `Ctrl+Q`、输入框的 `Ctrl+C`）时，提示后继续录入。

### 4.2 注册（Windows 与 X11）

- `GlobalHotKeyManager` 在 GPUI 主线程中创建（§0）。设置变化时比较新旧绑定，注销被删除的、注册新增的，只处理 `HotKeyState::Pressed` 事件。
- 注册失败属于事务性副作用（`Effects::HOTKEYS`），整个修改会回滚，并把错误告诉用户（[04-config.md](04-config.md#5-变更副作用effects)）。只有这次修改过的绑定失败才回滚；其他绑定（例如启动后才被别的程序占用的）失败不影响这次修改。被其他程序占用时，Windows（`ERROR_HOTKEY_ALREADY_REGISTERED`）和 X11（`BadAccess`）都返回 `Error::AlreadyRegistered`，UI 显示“该快捷键已被其他程序占用”。
- 启动时注册失败不回滚设置，只把对应条目标为“未生效”，并在设置页显示原因：无效、与另一个动作重复（先出现的生效）、被占用或其他错误。
- global-hotkey 0.10 在 X11 上注销时只把 `XUngrabKey` 放进 x11rb 的发送缓冲区，要等下一个需要回复的请求才真正发出，在那之前按键仍被抓走。所以每批注销之后再注销一次刚注销的键，借它查询键码时的往返把缓冲区送出去。

### 4.3 Wayland

Wayland 不允许普通程序全局抓键。global-hotkey 在 XWayland 下只有 X11 窗口获得焦点时才能收到按键，等于不可用。所以检测到 Wayland 会话（GPUI 的合成器是 Wayland，或者设置了 `WAYLAND_DISPLAY`）时不注册系统热键，“全局快捷键”开关灰显，绑定只在窗口内生效（§4.1）。

- **M2：命令行动作**。`clash-maid --action <name>` 通过单实例通道（§6）把动作转发给正在运行的实例，然后立即退出。设置页的快捷键页面在 Wayland 下改为显示每个动作对应的命令（可以一键复制），并说明如何在桌面环境中绑定：GNOME（设置 → 键盘 → 自定义快捷键）、KDE（系统设置 → 快捷键 → 自定义快捷键）、Sway（`bindsym … exec clash-maid --action toggle-system-proxy`）、Hyprland（`bind = …, exec, clash-maid --action …`）。
- **M5：xdg-desktop-portal GlobalShortcuts**。使用 `ashpd 0.13`：
  1. 非沙箱程序先调用 `ashpd::register_host_app(APP_ID)`，让 portal 把本进程和 `APP_ID.desktop` 对应起来；
  2. `GlobalShortcuts::create_session()`，再用 `bind_shortcuts` 提交动作列表，按键只作为建议值（`preferred_trigger`），由系统弹窗让用户确认；
  3. 通过 `receive_activated()` 接收触发事件，转成 Action；
  4. 设置页提供“在系统中修改”按钮，调用 `configure_shortcuts`。
  - 支持情况：KDE Plasma 5.27+、GNOME 48+、Hyprland（xdg-desktop-portal-hyprland）。portal 不支持时退回到命令行方式。

## 5. 开机自启

| | Windows | Linux |
| --- | --- | --- |
| 方式 | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，值名为 `APP_ID`，内容为 `"<exe>" --silent` | `$XDG_CONFIG_HOME/autostart/<APP_ID>.desktop`，`Exec` 中带 `--silent` |
| 便携版 / AppImage | 写入当前 exe 的路径 | AppImage 写入 `$APPIMAGE` 的路径，而不是挂载后的临时路径 |
| 被系统禁用 | 用户在任务管理器的“启动”页禁用后，`Explorer\StartupApproved\Run` 中有相应标记。界面显示“已被系统禁用”，不强行改回 | 用户删除了文件，就视为关闭 |

- **不用计划任务**：CVR 在 Windows 上以管理员身份运行时会改用计划任务。本应用从不以管理员身份运行（需要特权的部分由服务承担），所以只用 `Run` 键。
- **路径修正**：每次启动时，如果开机自启是开启的，但登记的路径与当前 exe 不一致（便携版移动了目录，或者自动更新后路径变化），就重新写入。
- **`--silent`**：不打开主窗口，其余行为与正常启动相同。Linux 上自启时面板可能还没有就绪，托盘服务的处理见 §1.5。

## 6. 单实例、命令行与 URL scheme

### 6.1 命令行

```text
clash-maid [选项] [URL]
  --silent              启动时不打开主窗口（开机自启使用）
  --show                显示主窗口（没有参数时的默认行为）
  --action <NAME>       让正在运行的实例执行一个动作，例如 toggle-system-proxy
  --quit                让正在运行的实例退出
  URL                   clash://install-config?... 或 clash-maid://install-config?...

隐藏选项：
  --relaunch            重启或更新后由旧进程拉起；抢锁失败时重试最多 10 秒，而不是转发给旧实例
  --apply-loopback-exemptions <FILE>   §7.3 的提权子进程入口，执行完即退出
```

`--action` 的名称是 Action 名的 kebab-case 形式，例如 `toggle-window`、`mode-rule`、`close-main-window`。

### 6.2 主实例选举与通信

1. **选举**：对 `<data>/.instance.lock` 加独占锁（标准库的 `File::try_lock`），锁在进程整个生命周期内保持。锁以数据目录为单位，因此便携版和安装版可以各自运行一个实例（端口是否冲突由用户负责），同一个数据目录则绝不会被两个进程同时使用。
2. **主实例**：删除可能残留的 socket 文件（持有锁时这样做是安全的），然后监听：
   - Linux：运行期目录中的 `instance.sock`，与 `mihomo.sock` 位于同一个 0700 目录。默认数据目录的运行期目录是 `$XDG_RUNTIME_DIR/clash-maid`，便携版和 `CLASH_MAID_DATA_DIR` 指定的数据目录用 `<data>/run`，所以不同数据目录不会冲突；
   - Windows：`\\.\pipe\clash-maid-instance-<hash(用户 SID ‖ 数据目录)前 8 位>`，用 tokio 的命名管道创建，设置只允许当前用户访问的 DACL，并拒绝远程客户端。
3. **第二实例**：加锁失败后连接 socket，发送一行 JSON，例如 `{"v":1,"argv":["--action","toggle-tun"]}`，等待 `{"ok":true}` 回复后以 0 退出。主实例可能正在启动、还没开始监听，所以连接失败时重试，总共 3 秒，超时以非 0 退出，并把错误写到 stderr。
   `--quit` 收到回复后还要等主实例释放锁（最多 20 秒），超时以非 0 退出。安装和卸载程序靠这一点确认文件不再被占用。数据目录不存在时说明从没运行过，直接以 0 退出，不创建目录。
4. **主实例处理**：`--show` → `ShowWindow`；`--action` → 对应 Action；`--quit` → `Quit`；URL → deep link 流程（[05-profiles.md](05-profiles.md#6-导入入口)）。

Wayland 不允许程序自己抢占焦点。从第二实例或托盘唤起时，如果合成器不认可，窗口可能只在任务栏上提示，而不会跳到最前面。

### 6.3 URL scheme

- `clash-maid://` 始终注册。
- `clash://`：首次启动时，如果系统中还没有程序注册它，就注册；如果已被其他程序（例如 CVR）注册，就不抢。设置页提供“设为 clash:// 的默认处理程序”按钮。

**Windows**（启动时检查并修正路径，卸载程序负责删除）：

```text
HKCU\Software\Classes\clash-maid
    (默认)        = "URL:Clash Maid"
    URL Protocol  = ""
    DefaultIcon\(默认)         = "<exe>",0
    shell\open\command\(默认)  = "<exe>" "%1"
```

**Linux**：软件包把 `.desktop` 文件安装到 `/usr/share/applications/`；AppImage 和 tar 包由设置页的“集成到桌面”写到 `~/.local/share/applications/`，然后执行 `update-desktop-database`，以及 `xdg-mime default <APP_ID>.desktop x-scheme-handler/clash-maid`（需要时再加上 `clash`）。

```ini
[Desktop Entry]
Type=Application
Name=Clash Maid
Exec=clash-maid %u
Icon=io.github.msojocs.clash_maid
Categories=Network;
Terminal=false
StartupWMClass=io.github.msojocs.clash_maid
MimeType=x-scheme-handler/clash-maid;x-scheme-handler/clash;
```

`StartupWMClass` 必须和窗口的 `app_id`（[06-ui.md](06-ui.md#2-窗口模型)）一致，任务栏才能把窗口和图标对应起来。

## 7. 通知、提权与其他

### 7.1 通知

使用 GPUI 内置的系统通知：`cx.show_system_notification(SystemNotification { tag, title, body, actions })`。按钮的 id 就是 Action 名（§6.1 的 kebab-case 形式），点击后通过 `cx.on_system_notification_response` 回来，转成 Action 执行；点通知正文（没有 `action_id`）时打开主窗口。gpui-component 初始化时也注册了这个回调，但只处理它自己发出的通知（tag 以 `gpui-component/notification/` 开头）；本应用不经过它发系统通知，所以直接替换掉。

**统一规则**：主窗口打开并且在前台时显示为应用内提示（没有按钮），否则发系统通知。Windows 上相同 tag 的新通知替换旧通知；Linux 的 GPUI 后端做不到，会叠在一起。

| 场景 | tag | 何时发送 | 按钮 |
| --- | --- | --- | --- |
| 内核多次崩溃，进入 Failed | `core-failed` | 统一规则 | 查看日志、重试 |
| 定时更新订阅失败 | `profile-<uid>` | 没有窗口时；同一个订阅重试时不重复发 | 打开订阅页 |
| 定时更新之前失败过的订阅，这次成功 | `profile-<uid>` | 没有窗口时 | — |
| 系统代理守护暂停（§2.5） | `sysproxy-guard` | 统一规则 | 重新启用（`resume-sysproxy-guard`，并立即检查一次） |
| TUN 不可用，已自动关闭 | `tun-unavailable` | 统一规则；安装、修复服务期间不发 | 安装服务（`install-service`，打开确认对话框；这个构建没有服务程序时没有按钮） |
| 发现新版本（§9） | `app-update` | 没有窗口时 | 查看 |
| 通过快捷键或 `--action` 切换了系统代理、TUN、代理模式 | `hotkey-toggle` | `hotkeys.notify` 开启时；修改成功之后才发，内容是新状态 | — |

- **订阅**：用户手动更新的结果照常显示在窗口里，不发系统通知；只有定时更新会在没有窗口时发通知。
- **Windows**：`cx.set_app_identity` 会在 `HKCU\Software\Classes\AppUserModelId\<APP_ID>` 下登记显示名称和图标，toast 依赖它。安装程序创建的开始菜单快捷方式也设置同一个 AUMID。
- **Linux**：走 `org.freedesktop.Notifications`。并非所有通知服务都支持按钮，所以按钮只是捷径，每个操作在应用内都有其他入口。通知关闭后 GPUI 不再处理它的按钮，所以每条通知只能点一次。

### 7.2 提权

```rust
pub fn is_elevated() -> bool;   // Windows：GetTokenInformation(TokenElevation)；Linux：geteuid() == 0

pub async fn run_elevated(program: &Path, args: &[OsString]) -> Result<Elevated, ElevationError>;

pub struct Elevated {
    pub code: i32,                  // 程序的退出码，由调用方判断成败
    pub stderr: String,             // Windows 经 UAC 启动时拿不到，为空
}

pub enum ElevationError {
    Cancelled,                      // 用户取消了 UAC 或认证对话框
    NoAgent { command: String },    // Linux：没有 polkit 认证代理，附上可复制的 sudo 命令
    Failed(std::io::Error),
}
```

- **已经提权**：直接运行，不再弹认证（Windows 加 `CREATE_NO_WINDOW`）。
- **Windows**：`ShellExecuteExW`，`lpVerb = "runas"`，`fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI`，`nShow = SW_HIDE`，然后等待进程句柄并取退出码。在阻塞线程上调用，调用前初始化 COM。返回 `ERROR_CANCELLED`（1223）时为 `Cancelled`。参数按 `CommandLineToArgvW` 的规则加引号。runas 拿不到子进程的输出，失败时只能报告退出码。
- **Linux**：`pkexec <program> <args>`（程序用绝对路径），stderr 一并收集。退出码 126 表示用户关闭了认证对话框（`Cancelled`）；127 表示未授权或认证失败，这时再看 stderr 中是否有 “No authentication agent”，有就返回 `NoAgent`。系统里没有 `pkexec` 时也返回 `NoAgent`。sudo 命令里的每个词按 POSIX shell 规则加单引号。
- **polkit 策略**：deb/rpm 包安装 `/usr/share/polkit-1/actions/<APP_ID>.policy`，为 `/usr/lib/clash-maid/clash-maid-service` 设置 `org.freedesktop.policykit.exec.path`，并要求 `auth_admin`（不缓存）。这样认证对话框显示的是“Clash Maid 需要管理 TUN 服务”，而不是 pkexec 的通用文案。AppImage 和 tar 包没有这个文件，只能显示通用文案。
- 主程序以 root 身份启动时（Linux），给出警告：Wayland 下基本无法显示，数据也会写到 `/root` 中。

### 7.3 UWP 回环豁免（Windows，P2）

UWP 和其他 AppContainer 应用默认不能连接 `127.0.0.1`，所以系统代理对它们不起作用。CVR 的做法是附带第三方工具 `enableLoopback.exe`。本应用改为原生实现：

1. 设置页列出所有 AppContainer（`NetworkIsolationEnumAppContainers`）和当前已豁免的项（`NetworkIsolationGetAppContainerConfig`），用户勾选。
2. 修改豁免需要管理员权限：把选中的 SID 列表写入临时文件，通过 `run_elevated(当前 exe, ["--apply-loopback-exemptions", 文件])` 启动一个无界面的提权子进程，由它调用 `NetworkIsolationSetAppContainerConfig` 后退出。

### 7.4 复制终端代理命令

`CopyProxyEnv` 按 `general.env_type` 生成命令，格式与 CVR 相同。Windows 默认 `powershell`，Linux 默认 `bash`：

| env_type | 内容（`<p>` = `http://<host>:<port>`） |
| --- | --- |
| `bash` | `export https_proxy=<p> http_proxy=<p> all_proxy=socks5://<host>:<port>` |
| `cmd` | `set http_proxy=<p>` 和 `set https_proxy=<p>`，两行 |
| `powershell` | `$env:HTTP_PROXY="<p>"; $env:HTTPS_PROXY="<p>"` |
| `nushell` | `load-env { http_proxy: "<p>", https_proxy: "<p>" }` |
| `fish` | `set -x http_proxy <p>; set -x https_proxy <p>` |

- 端口规则与 §2.1 相同。使用 http 端口时，`bash` 格式中不输出 `all_proxy`，因为 http 端口不接受 socks5。
- 复制使用 `cx.write_to_clipboard`。在 Wayland 下，只有拥有焦点的窗口才能设置剪贴板。从托盘触发且没有聚焦窗口时，改为打开主窗口，并弹出一个显示命令文本的对话框，由用户点击复制。

### 7.5 打开文件与目录

- 打开目录（数据、日志、内核）：`cx.open_with_system(path)`。
- 在文件管理器中定位某个文件（例如订阅文件、诊断包）：`cx.reveal_path(path)`。
- 打开网页（订阅官网、项目主页、Web 面板）：`cx.open_url(url)`。

## 8. 会话结束与关机

### 8.1 退出路径

| 场景 | 入口 | 处理 |
| --- | --- | --- |
| 托盘、菜单、快捷键、`--quit` | `Quit` Action | 完整流程：显示“正在退出”，等待 `core.shutdown()`（最多 5 秒），然后 `cx.quit()`（[06-ui.md](06-ui.md#1-应用骨架)） |
| Linux 收到 `SIGTERM` / `SIGINT` / `SIGHUP` | `signal-hook` 线程 → channel → `Quit` | 同上。再次收到信号时，执行紧急清理后立即退出 |
| Windows 注销、关机、重启 | GPUI 处理 `WM_QUERYENDSESSION`（返回允许）和 `WM_ENDSESSION` | 见 §8.2 |
| Linux 注销、关机 | 会话结束时，systemd 向会话内的进程发送 `SIGTERM` | 走信号路径；P2 改用 logind inhibitor（§8.3） |
| 崩溃、被强杀、显示服务器先退出 | — | 依赖兜底机制（§8.4） |

### 8.2 Windows

GPUI 收到 `WM_ENDSESSION` 后，会依次执行所有 `on_app_quit` 回调，**每个回调返回的 future 最多只等 200 ms**，然后直接调用 `std::process::exit(0)`。200 ms 不够完成正常的退出流程，所以在回调里同步完成最关键的清理：

```rust
// app::init 中
let core = core.clone();
cx.on_app_quit(move |_cx| {
    // 已经走过正常的 Quit 流程时立即返回
    if !core.is_shut_down() {
        // 在 GPUI 主线程上阻塞执行，总时限 2 秒；内部是 rt_handle.block_on(timeout(...))
        core.emergency_shutdown(Duration::from_secs(2));
    }
    async {}
})
.detach();
```

`emergency_shutdown` 按重要性依次执行：

1. **恢复系统代理**：只是同步写注册表，几十毫秒就能完成。这一步最重要：如果下次开机时没有启用开机自启，系统代理会一直指向一个不存在的端口，导致断网。
2. **停止内核**：服务模式下向服务发送 `StopCore`，超时 1 秒；失败也没关系，服务会在 `PreShutdown` 中自己停止内核（[03-service.md](03-service.md#8-服务内部结构)），租约到期也会停止。Sidecar 模式下，进程退出时 Job Object 会结束 mihomo。
3. **写入状态**：写 `state.yaml`（窗口状态、清除 `running` 标记），并刷新日志。

### 8.3 Linux

GPUI 在 Linux 上不处理信号，所以由我们自己处理：

```rust
let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])?;
std::thread::Builder::new().name("cm-signal".into()).spawn(move || {
    let mut first = true;
    for _ in signals.forever() {
        if first {
            first = false;
            let _ = quit_tx.send_blocking(());     // 前台任务收到后派发 Quit
        } else {
            core.emergency_shutdown(Duration::from_secs(1));
            std::process::exit(130);
        }
    }
})?;
```

- **P2：logind delay inhibitor**。通过 `org.freedesktop.login1.Manager.Inhibit("shutdown:sleep", …, "delay")` 持有一个延迟锁，收到 `PrepareForShutdown(true)` 时执行关闭流程，再释放锁。好处是此时 session bus 和 dconf 还在，gsettings 一定能写成功；等到 `SIGTERM` 才处理时，session bus 可能已经退出。logind 默认最多延迟 5 秒（`InhibitDelayMaxSec`）。
- X11 会话结束时，X server 可能先退出，GPUI 失去连接后进程会直接结束，来不及走信号流程。这种情况由 §8.4 兜底。

### 8.4 崩溃兜底

| 资源 | 兜底方式 |
| --- | --- |
| Sidecar 模式的 mihomo | Windows：`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`；Linux：`PR_SET_PDEATHSIG`（[02-core.md](02-core.md#4-启动流程sidecar)） |
| 服务模式的 mihomo | `Watch` 连接断开后 30 秒租约到期，服务停止内核（[03-service.md](03-service.md#63-租约)） |
| 系统代理 | 下次启动时自检（§2.6） |
| 现场信息 | panic hook（`cm-core::crash`）先把版本、线程、位置和 backtrace 写到 `logs/panic-<时间>.log`（同一秒内的追加到同一个文件，一次运行最多记 5 次），再交给默认的 hook。下次启动时，有比 `state.yaml` 的 `reported-panic` 更新的记录就提示一次：窗口打开时在窗口里提示，带“导出诊断信息”按钮；静默启动时发系统通知，按钮打开设置页。崩溃记录和其他旧日志一样按保留天数清理，诊断包带上最近 5 份 |

### 8.5 睡眠与唤醒

GPUI 提供 `cx.on_system_sleep` 和 `cx.on_system_wake`：Windows 上来自电源广播消息，Linux 上来自 logind 的 `PrepareForSleep` 信号。唤醒后：

- StreamHub 主动重连所有 WebSocket，因为睡眠前的连接可能已经半开；
- 刷新 ProxyView，把延迟测试结果标为过期；
- 立即做一次系统代理检查（部分 VPN 客户端或网络切换会重置代理设置）；
- 调用 `POST /cache/dns/flush`，丢弃换网之前的 DNS 缓存；
- UpdateScheduler 按**墙上时间**重新计算所有任务的到期时间。tokio 的 `Instant` 基于单调时钟，在 Linux 上挂起期间不前进，不重新计算的话，到期任务会推迟一个睡眠时长。

## 9. 应用自动更新

M4 只实现了检查与提示（§9.2）：读取清单，有新版本时提示并给出发布页链接，不下载安装包。清单的签名校验和按安装方式原地更新（§9.3）在 M5 实现，在那之前不使用清单中的下载地址。

### 9.1 更新清单

每次发布时用 `cargo xtask release-manifest`（§10.4）生成 `latest.json`，并用 minisign（Ed25519）签名得到 `latest.json.minisig`（签名在 M5 加上）：

```json
{
  "version": "0.3.0",
  "channel": "stable",
  "pub_date": "2027-03-01T08:00:00Z",
  "notes": "## 新功能\n- ...",
  "service_protocol": 1,
  "artifacts": {
    "windows-x86_64-setup":    { "url": "https://…/clash-maid_0.3.0_x64-setup.exe", "sha256": "…", "size": 21345678 },
    "windows-x86_64-portable": { "url": "…", "sha256": "…", "size": 0 },
    "linux-x86_64-appimage":   { "url": "…", "sha256": "…", "size": 0 },
    "linux-x86_64-deb":        { "url": "…", "sha256": "…", "size": 0 },
    "linux-x86_64-rpm":        { "url": "…", "sha256": "…", "size": 0 },
    "linux-x86_64-tar":        { "url": "…", "sha256": "…", "size": 0 }
  }
}
```

- **验证**（M5）：用 `minisign-verify` 校验签名。程序内置两把公钥（主钥和备用钥），任意一把验证通过即可，便于轮换密钥。下载的安装包按清单中的 `sha256` 校验，清单本身已经签过名，所以安装包不需要单独签名。原地更新必须先通过签名校验。
- **M4 读取的字段**：清单还没有校验，只读取 `version`、`pub_date`、`notes`（超过 32 KiB 截断）和 `service_protocol`，其余字段忽略。链接总是本项目的发布页 `https://github.com/msojocs/clash-maid/releases/tag/v<version>`，`version` 会拼进链接，所以必须是语义化版本（可以带 `v` 前缀）。
- **拒绝降级**：`version` 必须大于当前版本，防止重放旧清单。按语义化版本的优先级比较：预发布版本早于同号的正式版，构建元数据不参与比较。
- **地址**：稳定版使用 GitHub Releases 的 `releases/latest/download/latest.json`；Alpha 版使用固定 tag `updater-alpha` 下的同名文件。发布稳定版时也更新 `updater-alpha` 下的清单，让 Alpha 渠道的用户收到更新的正式版。两个渠道的版本都发布在 `v<version>` tag 下。当前版本是预发布版本（如 `0.1.0-beta.1`）时，不论设置都读取 Alpha 渠道的清单：稳定版的清单收不到下一个预发布版本，在第一个正式版发布之前也不存在。清单限制为 256 KiB。
- **下载策略**：与订阅相同的策略回退（[05-profiles.md](05-profiles.md#41-请求)），但内核在运行时先走内核代理（有些网络直连 GitHub 很慢），之后是直连和系统代理。

### 9.2 检查与提示

- **定时检查**：由 UpdateScheduler 调度。调度器在内核进入 Running 10 秒后（内核一直没有启动时为 60 秒后）开始，再过 20 秒做第一次检查，合计约在启动 30 秒后，之后每 24 小时一次。相关设置在“设置 → 通用 → 更新”中：`general.auto_check_update`（默认开启，关闭后不再定时检查）、`general.update_channel`（`stable` / `alpha`，预发布版本总是 Alpha，设置中会说明）。定时检查失败只写日志。
- **手动检查**：“设置 → 关于”中版本号旁的“检查更新”。手动检查不理会跳过的版本；已是最新时给一条提示，失败时显示错误。发现新版本后，按钮变成“查看”，重新打开对话框。
- **提示**：定时检查发现新版本、并且不是用户跳过的版本时，核心发出 `AppUpdateAvailable` 事件，界面弹出对话框。窗口没有打开（只在托盘中）时先记下，等窗口打开后再弹出；窗口不在前台时另发一条系统通知。
- **对话框**：显示当前版本、新版本和发布日期，用 GPUI Kit 的 markdown 组件（`TextView::markdown`）显示更新说明。说明中只有 http(s) 链接可以点击，图片一律不加载：加载图片不经过内核代理，还会让说明中的任意地址看到本机 IP。如果服务协议有变化并且已经装了服务，提前说明更新后要重新安装服务。按钮有“跳过此版本”“稍后提醒”和“前往下载”（打开发布页），M5 把“前往下载”换成“立即更新”。跳过的版本记在 `state.yaml` 的 `skipped-version` 中。
- 下载显示进度，可以取消（M5）。

### 9.3 按安装方式更新

M5 实现。打包时在可执行文件旁写入 `install-kind` 标记文件，内容为 `nsis`、`portable`、`deb`、`rpm`、`tar` 或 `distro`。AppImage 通过环境变量 `$APPIMAGE` 识别。

| 安装方式 | 更新方式 |
| --- | --- |
| NSIS 安装包 | 下载 setup.exe 并校验 → 走完整的 `Quit` 流程（恢复系统代理、停止内核）→ 以 `/S` 静默运行安装程序；为所有用户的安装要以 `runas` 运行，否则安装程序以 740 退出（§10.2）。安装程序完成后用 `--relaunch` 重新启动应用 |
| Windows 便携版 | 下载 zip → 解压到 `<exe 目录>/.update/` → 把正在运行的 exe 重命名为 `clash-maid.exe.old`（Windows 允许重命名运行中的 exe）→ 移入新文件 → `Quit` → 以 `--relaunch` 启动新版本 |
| AppImage | 把新文件下载到 `$APPIMAGE` 所在目录的临时文件 → `chmod +x` → `rename` 覆盖 `$APPIMAGE`（当前进程已经挂载了旧文件，不受影响）→ `Quit` → `--relaunch` |
| tar 包 | 与便携版相同。Linux 上重命名正在运行的可执行文件是安全的 |
| deb / rpm | 下载安装包 → 通知用户 → 用 `xdg-open` 交给系统的软件中心安装，同时给出 `sudo apt install ./…deb` 或 `sudo dnf install ./…rpm` 命令。不自己调用 pkexec 安装 |
| 发行版仓库、AUR | 只提示有新版本，不下载 |

- **`.old` 文件**：保留到新版本第一次成功运行（内核进入 Running，或者运行满 60 秒）后再删除。如果新版本无法启动，用户可以手动改回。自动回滚列为 P2。
- **服务协议**：如果新版本的 `service_protocol` 与已安装服务的协议版本不同，更新对话框中提前说明“此次更新后需要重新安装 TUN 服务（需要管理员权限）”。更新完成后，握手返回 `ProtocolMismatch`，按 [03-service.md](03-service.md#7-安装升级卸载) 提示更新服务。
- mihomo 内核的升级与应用更新相互独立（[02-core.md](02-core.md#10-内核升级与-geo-数据)）。新版应用内置的内核如果比用户升级的副本更新，`CoreLocator` 会自动选用内置的那份。

## 10. 打包与分发

### 10.1 产物

| 平台 | 产物 | 说明 |
| --- | --- | --- |
| Windows x64（arm64 后续） | `clash-maid_<ver>_x64-setup.exe` | NSIS。默认为当前用户安装到 `%LOCALAPPDATA%\Programs\clash-maid`，不需要管理员权限；也可以为所有用户安装到 `%ProgramFiles%\clash-maid`，需要管理员权限。在安装程序中勾选“安装 TUN 服务”暂不提供，TUN 服务在应用中安装（[03-service.md](03-service.md#7-安装升级卸载)） |
| | `clash-maid_<ver>_x64-portable.zip` | 解压后是一个 `clash-maid/` 目录，带 `.portable` 标记，数据放在其中的 `data/` 下（[04-config.md](04-config.md#1-数据目录)） |
| Linux x64 / arm64 | `.deb` | Debian 12+、Ubuntu 22.04+ |
| | `.rpm` | Fedora、openSUSE Tumbleweed |
| | `.AppImage` | 通用 |
| | `.tar.gz` | 通用，适合手工安装 |
| | AUR `clash-maid-bin` | 提供 PKGBUILD，由社区维护 |

### 10.2 Windows

- **最低版本**：Windows 10 1803（build 17134）。GPUI 创建图形设备时要用 `IDXGIFactory6`，更早的版本没有，程序无法启动；安装程序会检查版本和架构。GPUI 还用到系统自带的 ICU（`icuuc.dll`，Windows 10 1703 起才有），Wine 没有这个文件，所以程序不能在 Wine 中运行，安装程序可以。
- **在 Windows 上构建**：GPUI 的 release 构建用 Windows SDK 的 `fxc` 预编译着色器，从 Linux 交叉编译时没有这一步，构建会失败。本地测试时可以设置 `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true`，改为运行时编译着色器，这样的包不能发布。
- 静态链接 CRT（`+crt-static`），不需要安装 VC++ 运行库。
- GPUI 在 Windows 上使用 D3D11 + DirectComposition 渲染，不需要额外的运行时。
- **exe 资源**：GPUI 嵌入应用清单（Common Controls 6、`asInvoker`、Per-Monitor V2 DPI）。`clash-maid.exe` 另外嵌入 ID 为 1 的图标（GPUI 从这里加载窗口和任务栏图标，资源管理器也显示它）和版本信息（任务管理器显示其中的“Clash Maid”），由 `crates/app/build.rs` 用 `cm_platform::icon` 的画法生成，不使用图片文件。构建需要资源编译器：MSVC 工具链用 Windows SDK 的 `rc.exe`，GNU 工具链用 `windres`。
- **安装程序**：脚本是 `packaging/windows/clash-maid.nsi`。`bundle` 按安装后的布局准备好文件，生成图标和完成页的图片，传入版本等参数调用 makensis。界面有英语和简体中文，按系统界面语言选择。页面依次是安装方式（仅为我安装、为所有用户安装）、组件（程序、桌面快捷方式）、安装位置、安装和完成（可以勾选启动程序）；升级时跳过安装方式和安装位置，沿用原来的，用户删掉的桌面快捷方式也不再建回来。卸载信息写在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\<APP_ID>`，为所有用户安装时写在 HKLM 的同一位置（64 位视图）。安装和卸载都支持 `/S` 静默运行。
- **为所有用户安装**：安装程序以普通权限启动（`RequestExecutionLevel user`），选择为所有用户安装后，以 `runas` 带上 `/ALLUSERS` 重新运行自己，这一页的“下一步”按钮上显示 UAC 盾牌；用户在 UAC 中取消时留在这一页。程序装在 `%ProgramFiles%\clash-maid`，快捷方式放在所有用户的开始菜单和公用桌面。
  - 命令行的 `/ALLUSERS`、`/CURRENTUSER` 指定安装方式，不再显示选择页；`/D=` 指定位置。没有指定时，升级先找当前用户的安装，再找为所有用户的安装。
  - 升级为所有用户的安装、卸载它（卸载程序所在的目录就是 HKLM 中登记的位置）时同样提权重新运行。静默运行时没法弹出 UAC，没有管理员权限就以 740（`ERROR_ELEVATION_REQUIRED`）退出，调用方要在管理员权限下运行。
  - 完成页启动程序时，已经提权的安装程序交给 `explorer.exe` 打开程序，程序才以用户的普通权限运行。
- 开始菜单和桌面快捷方式通过 `IPropertyStore` 设置 `System.AppUserModel.ID = APP_ID`（§7.1）。
- 安装和卸载之前先执行 `clash-maid.exe --quit`，它等主实例退出后才返回；然后检查程序、服务程序和内核文件是否仍被占用，每 0.5 秒一次，10 秒后提示用户从托盘退出程序再重试（静默运行时直接放弃，退出码为 2）。
- **卸载**：
  - 装了 TUN 服务时询问是否一并卸载，同意后以 `runas` 运行安装目录中的 `clash-maid-service.exe uninstall`（需要 UAC）；静默卸载时保留服务。没有卸载掉时给出手动卸载的命令。
  - 删除开机自启的 `Run` 值和 `StartupApproved` 记录、`clash-maid` 和 `clash` 两个 URL scheme，都只在它们指向本次安装时删除；删除 AUMID 注册表项。这些都在 HKCU 中，为所有用户安装时只能删掉运行卸载程序的用户的。
  - 只逐个删除安装的文件，安装目录中别的文件保留。
  - 数据目录 `%APPDATA%\clash-maid` 是否删除由用户在卸载程序的组件页中选择，默认保留，删除的也只是运行卸载程序的用户的；`CLASH_MAID_DATA_DIR` 指定的目录和便携版的数据不删除。
- **便携版**：zip 解压后是一个 `clash-maid/` 目录，其中有程序、服务程序、`cores/`、`install-kind`、`.portable` 标记、空的 `data/` 目录和许可证文件。zip 由 `bundle` 自己写出，不依赖外部工具。
- Windows 上附带的文本文件加 `.txt` 后缀：`LICENSE.txt`、`LICENSE.mihomo.txt`、`THIRD-PARTY-LICENSES.txt` 和 `NOTICE.txt`。
- 不做 Authenticode 代码签名。因此首次运行安装包时，SmartScreen 会提示“Windows 已保护你的电脑”，需要点“更多信息 → 仍要运行”；安装服务时，UAC 对话框中的发布者显示为“未知”。发布说明和安装文档中写明这两处提示，发布页同时列出每个产物的 sha256。

### 10.3 Linux

- **构建基线**：在 Ubuntu 22.04 容器中构建，glibc 基线为 2.35。Debian 12、Ubuntu 22.04 及更新的发行版都可以运行；RHEL 9（glibc 2.34）不支持。
- **依赖**：动态库依赖由 `dpkg-shlibdeps` 和 rpm 的自动依赖生成。wgpu 在运行时用 `dlopen` 加载 Vulkan loader、EGL 和 Wayland 的库，它们不会被自动识别，需要在包元数据中手工声明；deb 中是 `libvulkan1, libegl1, libwayland-client0, libwayland-egl1`，rpm 中按 soname 写成 `libvulkan.so.1()(64bit)` 等，不依赖各发行版的包名。deb 另外推荐（Recommends）`pkexec | policykit-1`（安装服务时提权）和 `xdg-utils`（打开网页、登记 URL scheme），rpm 推荐 `polkit` 和 `xdg-utils`。
- **文件布局**（安装包中 `<install>` 解析为 `/usr/lib/clash-maid`）：

```text
/usr/bin/clash-maid
/usr/lib/clash-maid/clash-maid-service
/usr/lib/clash-maid/cores/{mihomo,mihomo-alpha}
/usr/lib/clash-maid/install-kind
/usr/lib/systemd/system/clash-maid-service.service   # 默认不启用（03-service.md §7）
/usr/share/applications/io.github.msojocs.clash_maid.desktop
/usr/share/icons/hicolor/{16x16,…,512x512,scalable}/apps/io.github.msojocs.clash_maid.{png,svg}
/usr/share/metainfo/io.github.msojocs.clash_maid.metainfo.xml
/usr/share/polkit-1/actions/io.github.msojocs.clash_maid.policy
/usr/share/doc/clash-maid/{copyright,THIRD-PARTY-LICENSES.txt.gz}             # deb
/usr/share/licenses/clash-maid/{LICENSE,LICENSE.mihomo,THIRD-PARTY-LICENSES.txt,NOTICE}   # rpm
```

- **安装脚本**：`postinst` 只执行 `systemctl daemon-reload`，不启动或重启服务（图标缓存和桌面数据库由发行版的 trigger 更新）；`prerm` 只在卸载（参数为 `remove`）时调用 `clash-maid-service uninstall`，升级时不调用（[03-service.md](03-service.md#7-安装升级卸载)）。rpm 中对应 `%post`、`%postun`（都是 `daemon-reload`）和 `%preun`（参数为 `0` 时才卸载服务）。
- **rpm**：spec 模板是 `packaging/linux/rpm/clash-maid.spec.in`，`bundle` 填入版本和文件清单后交给 `rpmbuild` 打包已经构建好的文件，不从源码构建，也不生成 debuginfo 包（release 构建已去掉调试信息）。`Release` 固定为 `1`，不带发行版后缀，同一个包用于各发行版；只拥有 `/usr/lib/clash-maid` 等自己的目录，`hicolor` 等目录属于系统的包。载荷用 zstd 压缩，需要 rpm 4.14 以上。设置了 `SOURCE_DATE_EPOCH` 时，用它作为构建时间和文件时间的上限。
- **tar.gz**：解压后是一个 `clash-maid/` 目录，程序和 `<install>` 中的文件在同一层，另有 `LICENSE`、`LICENSE.mihomo`、`THIRD-PARTY-LICENSES.txt` 和 `NOTICE`。
- **AppImage**：使用静态链接的新版 type2 runtime（版本和各架构的 sha256 记录在 `packaging/linux/appimage-runtime.json`），不依赖宿主的 libfuse2，但仍需要 FUSE（`fusermount3` 或 `fusermount`）；没有 FUSE 的环境可以用 `--appimage-extract-and-run` 运行。文件系统是 zstd 压缩的 squashfs，布局与软件包相同（`usr/bin/clash-maid` 加 `usr/lib/clash-maid/`），根目录的 `AppRun` 是指向 `usr/bin/clash-maid` 的符号链接，另有桌面文件和图标。程序根据 runtime 设置的 `APPIMAGE`、`APPDIR` 环境变量认出自己运行在 AppImage 中。内含 mihomo 和服务二进制，不含 polkit 策略；安装服务时，服务二进制会被复制到 `/usr/local/lib/clash-maid-service/`。runtime 的许可证（MIT，另列出静态链接的库）放在 `usr/share/doc/clash-maid/LICENSE.appimage-runtime`。
- **渲染**：GPUI 在 Linux 上通过 wgpu 渲染，优先 Vulkan，不可用时回退到 GL/GLES；它可能跳过软件渲染的适配器。多显卡机器可以用环境变量 `ZED_DEVICE_ID` 指定显卡。虚拟机、只有 llvmpipe 的环境、NVIDIA 闭源驱动、X11 和 Wayland 的组合，需要在 M0 实测（[08-roadmap.md](08-roadmap.md)）。找不到可用的图形适配器时，把错误写到 stderr 和日志，并尽量通过 D-Bus 发一条通知，而不是静默退出。
- Flatpak 和 Snap 不支持（[01-overview.md](01-overview.md#22-非目标)）。

### 10.4 xtask

| 命令 | 作用 |
| --- | --- |
| `cargo xtask fetch-core` | 下载内置的 mihomo，默认放到 `target/cores/`（开发构建也在这里查找），缓存在 `target/downloads/`。稳定版内核的版本和各平台发行包的 sha256 记录在 `packaging/mihomo.json` 中，下载后按它校验，`fetch-core --update` 改为上游最新版；Alpha 内核在上游原地覆盖，无法固定，只检查压缩包自带的 CRC。geo 数据不随安装包分发，由应用在本机下载（[02-core.md](02-core.md#101-geo-数据)） |
| `cargo xtask bundle --format nsis\|zip\|deb\|rpm\|appimage\|tar [--target <triple>] [--cores <dir>] [--out <dir>]` | 生成安装包，nsis 和 zip 用于 Windows 目标，其余用于 Linux 目标。先做 `licenses --check`，再用 `--locked` 做 release 构建，内核默认取 `fetch-core` 的输出目录；写入 `install-kind` 和 `.portable` 标记，附带本项目和 mihomo 的 `LICENSE`、第三方许可证清单 `assets/THIRD-PARTY-LICENSES.txt` 和 `packaging/NOTICE`。产物放在 `target/bundle/`，例如 `clash-maid_<ver>_amd64.deb`、`clash-maid-<ver>-1.x86_64.rpm`（这两种包的预发布版本号中的 `-` 换成 `~`）、`clash-maid_<ver>_linux-x86_64.tar.gz`、`clash-maid_<ver>_x86_64.AppImage`、`clash-maid_<ver>_x64-setup.exe` 和 `clash-maid_<ver>_x64-portable.zip`；设置了 `SOURCE_DATE_EPOCH` 时，用它作为包内文件的时间。为其他架构打 deb 时，`dpkg-shlibdeps` 需要该架构的库；打 rpm 需要 `rpmbuild`（Debian/Ubuntu 上在 `rpm` 包里）；打 AppImage 需要 `mksquashfs`（squashfs-tools，支持 zstd），runtime 下载到 `target/downloads/` 并按记录的 sha256 校验；打 NSIS 安装包需要 makensis 3（CI 中固定为 3.13），依次查找环境变量 `MAKENSIS`、`%ProgramFiles(x86)%\NSIS` 和 PATH |
| `cargo xtask licenses [--check]` | 用 `cargo metadata` 找出各发布目标打包进程序的依赖（不含 dev 依赖），确认许可证都与 GPL-3.0 兼容（SPDX 表达式中 OR 任选其一），再把它们包里的许可证文件写进 `assets/THIRD-PARTY-LICENSES.txt`，内容相同的只写一次；包里没有许可证正文的，附上 `xtask/licenses/` 中的 SPDX 标准文本。`--check` 只检查文件是否最新，CI 中运行，依赖变化后需要重新生成 |
| `cargo xtask release-manifest [--notes <file>] [--dir <dir>] [--out <file>]` | 汇总产物目录（默认 `target/bundle/`）中本版本各平台产物的 sha256 和大小，生成 `latest.json`（§9.1）；`--notes` 是 Markdown 格式的更新说明，`pub_date` 取 `SOURCE_DATE_EPOCH`，没有设置时取当前时间。下载地址用 GitHub 保存附件时的文件名（字母、数字和 `._+-` 以外的字符换成 `.`，例如预发布 deb、rpm 版本号中的 `~`），产物目录中的文件用原名或这个名字都可以。用 CI 中的私钥签名在 M5 实现 |
