# 01 · 总体设计

## 1. 背景与目标

clash-verge-rev（下称 **CVR**）是目前最流行的 mihomo 桌面客户端，采用 Tauri 2 + React。它功能完整，但也带来了以下负担：

- WebView 本身有开销：每个平台的 WebView 版本各不相同，Linux 上 WebKitGTK 还有 NVIDIA/Wayland 的兼容问题（CVR 专门写了 `utils/linux/workarounds.rs`）。
- 前后端分离的成本高：约 92 个 Tauri 命令、十余种事件，外加 TS 绑定生成（specta），同一个状态要维护两份。
- 后端出于历史原因有若干巨型模块：`service.rs` 2400 行、`enhance/mod.rs` 1900 行、`proxy_control.rs` 1400 行，到处都是代次计数器（generation）和锁顺序约束。

本项目的目标是**用纯 Rust 原生 UI 重新实现一个同等功能的 mihomo 客户端**：

1. **UI**：Rust + [GPUI Kit](https://gpui-kit.com)（原 gpui-component），GPU 渲染，不用 WebView。
2. **平台**：Windows 10 1803+（x64，后续加 arm64）、Linux（x64/arm64，X11 与 Wayland）。macOS 暂不支持。
3. **内核**：mihomo（Clash.Meta）。内核以独立进程运行，客户端只负责编排它。
4. **兼容**：订阅、扩展配置（Merge）、扩展脚本（Script）、规则/节点/代理组增强项的格式与 CVR 兼容，并提供从 CVR 一键迁移。

**参考方式**：CVR 只作为架构和功能的参考。本项目采用 GPL-3.0 许可证，代码、测试用例和图标等资源全部独立编写，不复制 CVR 的任何内容。文中所说的“与 CVR 一致”“与 CVR 兼容”，指的是行为和文件格式一致，不是代码复用。

## 2. 范围

### 2.1 功能范围

| 模块 | 功能 | 优先级 |
| --- | --- | --- |
| 内核 | 启停/重启、崩溃自恢复、配置校验与热重载、切换稳定版/Alpha 内核、内核升级、GeoData 更新 | P0 |
| 订阅 | URL / 本地文件导入、更新（直连→内核代理→系统代理回退）、定时更新、流量与到期信息、deep link 导入 | P0 |
| 代理 | 代理组浏览、节点选择与持久化、单节点/组延迟测试、排序与过滤、Provider 更新与健康检查 | P0 |
| 系统代理 | 开关、绕过列表、PAC 模式、守护（被篡改后自动恢复） | P0 |
| 托盘 | 状态图标、模式切换、代理开关、订阅切换、代理组菜单、退出 | P0 |
| 主页 | 流量图、当前节点、模式切换、代理/TUN 开关、订阅卡片、IP 信息、网站测速 | P1 |
| 连接 | 连接表（虚拟化）、关闭单个/全部、过滤搜索、详情、由连接一键生成规则 | P1 |
| 日志 | 实时日志、级别过滤、搜索、暂停 | P1 |
| 规则 | 规则列表、Rule Provider 更新 | P1 |
| TUN | 特权服务安装/卸载/修复、TUN 参数配置 | P1 |
| 增强 | 全局与订阅级 Merge / Script，规则、节点、代理组可视化编辑，DNS 覆写 | P1 |
| 设置 | 端口、局域网、IPv6、日志级别、外部控制器与 Web 面板、主题、语言、快捷键、开机自启、静默启动 | P1 |
| 备份 | 本地 / WebDAV 备份与恢复、定时备份 | P2 |
| 更新 | 应用自动更新 | P2 |
| 其他 | 流媒体解锁检测、链式代理、Tunnels、Windows UWP 回环豁免 | P2 |

### 2.2 非目标

- macOS、Android、iOS；Web 版（虽然 GPUI Kit 支持 wasm，但代理客户端在浏览器里没有意义）。
- 支持 mihomo 以外的内核（Clash Premium、sing-box 等）。
- Flatpak / Snap 分发：沙箱与修改系统代理、TUN、安装服务这些操作冲突，首版不支持。
- 多个操作系统用户同时使用同一个特权服务：同一时刻只服务一个“所有者”会话，与 CVR 相同。
- 在 Linux 托盘图标上显示实时网速：SNI 协议不支持文字。

## 3. 与 clash-verge-rev 的取舍

| 方面 | CVR 现状 | 本方案 |
| --- | --- | --- |
| UI 技术 | Tauri 2 + React + MUI + Monaco | GPUI Kit 原生组件，编辑器用 GPUI Kit `Editor`（tree-sitter） |
| 前后端通信 | Tauri 命令 + `verge://refresh-*` 事件；mihomo 数据经插件转发 | 同进程直接调用 Rust API；UI 通过 Entity 观察与快照订阅获得数据 |
| 内核控制通道 | Unix socket / 命名管道（`-ext-ctl-unix` / `-ext-ctl-pipe`） | **沿用**；默认关闭 TCP 控制器，开启时随机生成 secret（CVR 默认是 `set-your-secret`） |
| 内核生命周期 | `CoreManager` 加多把锁，规定锁顺序，用代次计数器防止竞态 | **单 actor 状态机**：所有命令串行执行，状态通过 `watch` 发布（[02-core.md](02-core.md)） |
| 配置事务 | `Draft<T>` 加 `DraftTransaction` 的多层草稿 | `ConfigStore<T>`：ArcSwap 快照、原子落盘、Effect 差分（[04-config.md](04-config.md)） |
| 增强管道 | Seq → 默认配置 → TUN → DNS → Merge/Script → 强制字段 → 清理 | **保持语义与文件格式兼容**，拆成可单测的阶段 |
| 特权服务 | clash-verge-service-ipc，Windows/Linux 通用 | 参考其信任模型自研 `clash-master-service`，协议更小（[03-service.md](03-service.md)） |
| deep link | `clash://install-config` 直接导入 | 先弹窗**让用户确认**后再导入，防止被动注入订阅 |
| 轻量模式 | 销毁 WebView 窗口以节省内存 | 关闭窗口时**直接销毁窗口**（GPUI 在 Windows/Linux 上本来就不能隐藏窗口），数据模型常驻内存 |
| 单实例 | 文件锁 + 127.0.0.1 HTTP（warp）+ token | 本地 socket / 命名管道，不监听 TCP |
| PAC | 内嵌 warp HTTP 服务器 | 保留一个只在 127.0.0.1 监听的轻量 HTTP 服务，**只在 PAC 模式下启动** |
| macOS 专属代码 | DNS 改写、launch guard、Dock 等 | 全部删除 |

## 4. 技术选型

| 领域 | 选型 | 说明 |
| --- | --- | --- |
| UI 框架 | `gpui-kit = "0.12"` | 唯一 UI 依赖。它通过 `gpui-pre =0.3.15` 精确锁定 GPUI 快照，应用自己不要直接依赖 gpui。可选 `gpui-fast` 后端 |
| 工具链 | Rust 2024 edition，stable 1.100.1 | 用 `rust-toolchain.toml` 固定版本（`gpui-pre 0.3.15` 用到了 1.100 才稳定的 `str::trim_prefix`）；Windows 只用 MSVC 工具链；沿用 GPUI Kit 的 `/STACK:8000000` 链接参数 |
| 异步 | tokio（后台 IO）+ GPUI executor（UI） | 两者的桥接规则见 §7 |
| HTTP | `reqwest 0.13`（rustls） | 通过 `ClientBuilder::unix_socket()` / `windows_named_pipe()` 访问内核，同一个库也用于下载订阅 |
| WebSocket | `tokio-tungstenite` | 用 `client_async` 跑在自定义流（`UnixStream` / `NamedPipeClient`）上 |
| YAML | `serde_yaml_ng 0.10` | 用 `Mapping` 保留键顺序，未知字段原样透传 |
| JS 引擎 | `boa_engine 0.22` | 纯 Rust 实现，便于交叉编译；运行 CVR 的 `main(config, profileName)` 脚本 |
| 编辑器 | GPUI Kit `Editor` + `tree-sitter-yaml` / `tree-sitter-javascript` | YAML/JS 高亮、折叠、诊断 |
| 图表 | GPUI Kit `AreaChart` / `LineChart` | 流量曲线，参考 `examples/system_monitor` |
| 日志 | `tracing` + `tracing-subscriber` + `tracing-appender` | 按大小与天数滚动，内核日志单独存一个文件 |
| 国际化 | `rust-i18n 4` | 与 gpui-component 相同；需要 `rust_i18n::extend!(gpui_component)` |
| 系统代理 | 自己实现（Windows：`windows-sys` 调用 WinINet；Linux：gsettings / kwriteconfig） | 行为参考 sysproxy-rs，见 [07-platform.md](07-platform.md#2-系统代理) |
| 托盘 | Windows：`tray-icon`（含 muda 菜单）；Linux：`ksni`（StatusNotifierItem over D-Bus） | Linux 不引入 GTK，见 [07-platform.md](07-platform.md#1-托盘) |
| 全局快捷键 | `global-hotkey` | Windows 与 Linux X11 可用；Wayland 后续走 xdg-desktop-portal GlobalShortcuts（`ashpd`） |
| 单实例 | 标准库文件锁 + tokio | 本地 socket / 命名管道，见 [07-platform.md](07-platform.md#62-主实例选举与通信) |
| 文件对话框 | GPUI 内置 `cx.prompt_for_paths` | Linux 走 xdg-desktop-portal，Windows 是系统对话框；不再引入 `rfd` |
| 系统通知 | GPUI 内置 `cx.show_system_notification` | Windows 需要先 `cx.set_app_identity` |
| 特权服务 | `windows-service`（SCM）、systemd unit | 见 [03-service.md](03-service.md) |
| 凭据 | `keyring`（Windows Credential Manager / Secret Service） | 存 WebDAV 密码等；不可用时退回到 AES-GCM 加密文件 |
| 备份 | `reqwest_dav`、`zip` | |
| 应用更新 | 自研：签名的 `latest.json`（minisign）+ 平台安装器 | 见 [07-platform.md](07-platform.md#9-应用自动更新) |

## 5. 总体架构

### 5.1 分层

```text
┌───────────────────────────────────────────────────────────────────┐
│ 表现层  crates/app  (唯一依赖 gpui-kit 的 crate)                    │
│   Window / TitleBar / Sidebar / Pages / Widgets                    │
│   Models (Entity<...>)：订阅 cg-core 的快照与事件，驱动重绘          │
│   托盘、快捷键、单实例消息 → 转成 Action                             │
├───────────────────────────────────────────────────────────────────┤
│ 应用服务层  crates/core  (cg-core, 无 UI)                           │
│   AppCore：对外门面；命令 API + 事件总线 + 快照                       │
│   CoreManager(actor) · ProfileService · UpdateScheduler            │
│   SysProxyService · StreamHub(traffic/logs/conns) · BackupService  │
├───────────────────────────────────────────────────────────────────┤
│ 领域与基础设施层                                                     │
│   cg-config  配置模型 / 持久化 / 迁移 / 增强管道 / JS 脚本             │
│   cg-mihomo  mihomo REST + WebSocket 客户端与数据模型                │
│   cg-platform 系统代理 / 自启 / 单实例 / URL scheme / 托盘 / 热键 / 权限 │
│   cg-service-ipc  与特权服务通信的协议与客户端                        │
└───────────────────────────────────────────────────────────────────┘
            独立进程：clash-master-service（cg-service）、mihomo
```

### 5.2 设计原则

1. **UI 与业务分离**：`cg-core` 及以下的 crate 都不依赖 GPUI，可以无界面运行和测试，也给将来做 CLI 或无头模式留了余地。
2. **单一事实来源**：设置、订阅、运行时配置只存在于 `cg-core` 中。UI 拿到的是只读快照（`Arc<T>`），要修改只能发命令。
3. **串行化有状态操作**：内核生命周期、配置应用、系统代理这类有状态操作，各由一个 actor（单个 tokio 任务加命令队列）负责，避免锁顺序问题。
4. **最小权限**：主程序以普通用户权限运行。只有 TUN 需要特权，由独立服务承担，且该服务只执行可信位置中的内核（见 [03-service.md](03-service.md)）。
5. **不监听 TCP**：内核控制器、单实例通信、服务 IPC 一律走本地 socket 或命名管道。只有两处例外，且都由用户显式开启：PAC 服务，以及供第三方面板使用的外部控制器。

## 6. 工程结构

```text
clash-master/
├── Cargo.toml                  # [workspace] + [workspace.dependencies]
├── rust-toolchain.toml
├── .cargo/config.toml          # Windows 栈大小、静态 CRT 等
├── crates/
│   ├── app/                    # [bin] clash-master
│   │   ├── src/main.rs         # 入口：单实例检查 → 日志 → AppCore → GPUI Application
│   │   ├── src/app/            # bootstrap、全局状态、actions、快捷键表、窗口管理
│   │   ├── src/models/         # Entity 模型：settings / profiles / proxies / connections / logs / traffic / runstate
│   │   ├── src/pages/          # home / proxies / profiles / connections / rules / logs / tests / settings
│   │   ├── src/widgets/        # 复用组件：DelayBadge、TrafficChart、ProxyCard、ProfileCard、YamlEditor ...
│   │   ├── src/tray.rs         # 状态 → TrayModel；TrayEvent → Action
│   │   └── locales/            # rust-i18n：zh-CN.yml / en.yml ...
│   ├── core/                   # cg-core：AppCore、CoreManager、ProfileService、调度、StreamHub
│   ├── mihomo/                 # cg-mihomo：REST/WS 客户端（纯库）
│   ├── config/                 # cg-config：模型、ConfigStore、迁移、enhance、script
│   ├── platform/               # cg-platform：sysproxy / autostart / single_instance / scheme / tray / hotkey / elevation / paths
│   ├── service/                # [bin] clash-master-service
│   └── service-ipc/            # cg-service-ipc：协议类型 + 客户端
├── assets/                     # 应用图标、托盘图标（ico/png）、内置主题 json、默认 PAC、第三方许可证清单
├── packaging/                  # NSIS 脚本、deb/rpm 元数据、.desktop、systemd unit 模板
├── xtask/                      # cargo xtask：golden、licenses、deps、fetch-core、bundle、release-manifest
└── docs/
```

依赖方向是严格的，CI 用 `cargo xtask deps` 检查（允许的依赖列在 `xtask/src/deps.rs` 中）：

```text
app ──▶ core ──▶ config
  │       ├────▶ mihomo
  │       ├────▶ platform
  │       └────▶ service-ipc ◀── service
  ├──▶ config、mihomo、platform（直接使用它们的类型）
  └──▶ gpui-kit（只有 app 依赖）
```

- `service` 不依赖 `core`、`config`，以保持特权二进制小而可审计。
- `mihomo`、`config` 不依赖 tokio 运行时以外的任何平台代码，可以跑纯单元测试。
- 除 `app` 以外，任何成员的依赖树（不含 dev 依赖）中都不能出现 GPUI。

## 7. 并发与数据流模型

### 7.1 线程

| 线程 | 职责 |
| --- | --- |
| GPUI 主线程 | 渲染、事件处理、Entity 更新。Windows 上同时承担托盘和热键的 Win32 消息循环 |
| GPUI 后台线程池 | `cx.background_spawn`：CPU 密集的 UI 侧计算，例如大列表过滤排序 |
| tokio 多线程运行时（2–4 个 worker） | 内核进程管理、HTTP/WS、订阅下载、文件 IO、定时器、IPC；Linux 托盘（ksni）的 D-Bus 服务 |
| `spawn_blocking` | JS 脚本执行、`mihomo -t` 校验、zip 打包 |
| 平台辅助线程 | Linux：信号处理（`signal-hook`）、X11 全局热键；Windows：注册表变化监听（托盘深浅色、系统代理守护） |

### 7.2 tokio 与 GPUI 的桥接规则

GPUI 有自己的执行器，不提供 tokio reactor。如果在 `cx.spawn` 里直接 `await` 一个 reqwest 的 future，会 panic（`there is no reactor running`）。约定如下：

1. **`cg-core` 的公开 async API 一律在内部 `spawn` 到 tokio 上，然后返回 `JoinHandle`**（与执行器无关的 future）。这样 UI 侧可以在任意执行器里安全地 `await`。
2. `tokio::sync`（`watch`、`broadcast`、`mpsc`、`oneshot`）与执行器无关，可以直接在 GPUI 任务里 `await`。
3. 时间相关的逻辑（防抖、轮询）放在 tokio 侧。UI 侧只用 `cx.background_executor().timer()` 做纯 UI 动画或节流。

```rust
// cg-core：对外 API 的统一模式
impl AppCore {
    pub fn import_profile(&self, url: Url, opts: ImportOptions) -> CoreTask<ProfileUid> {
        let svc = self.profiles.clone();
        CoreTask(self.rt.spawn(async move { svc.import(url, opts).await }))
    }
}
/// JoinHandle 的薄包装：把 JoinError 展平进 CoreError
pub struct CoreTask<T>(tokio::task::JoinHandle<Result<T, CoreError>>);
impl<T> Future for CoreTask<T> { type Output = Result<T, CoreError>; /* ... */ }

// app：页面里调用
fn on_import(&mut self, url: Url, window: &mut Window, cx: &mut Context<Self>) {
    let core = AppCore::global(cx).clone();
    self.import_task = Some(cx.spawn_in(window, async move |this, cx| {
        let result = core.import_profile(url, ImportOptions::default()).await;
        this.update_in(cx, |page, window, cx| {
            page.importing = false;
            match result {
                Ok(_) => window.push_notification(Notification::success(t!("profiles.import_ok")), cx),
                Err(e) => window.push_notification(Notification::error(e.localized()), cx),
            }
            cx.notify();
        })
    }));
}
```

### 7.3 三类数据通道

| 通道 | 实现 | 语义 | 例子 |
| --- | --- | --- | --- |
| **命令** | `AppCore` 方法 → `CoreTask<T>` | 请求/响应，可失败 | 导入订阅、切换节点、修改设置 |
| **快照** | `tokio::sync::watch<Arc<T>>` | 只保留最新值，UI 可随时读当前值 | `RunState`、`Settings`、`Profiles`、`ProxyView`、`Traffic` |
| **事件** | `broadcast<CoreEvent>` / 有界 `mpsc` | 一次性通知，或需要累积的流 | 通知消息、订阅更新开始/结束、日志批次、连接快照 |

UI 侧的 `app::models` 为每类快照维护一个 `Entity<XxxModel>`。启动时为每个 watch 起一个前台泵任务，`changed().await` 之后执行 `model.update(cx, |m, cx| { m.data = new; cx.notify() })`。页面在 `render` 里读取 model，或者用 `cx.observe(&model, ...)` 订阅。这取代了 CVR 的 `verge://refresh-*` 事件加全量重新拉取的做法。

### 7.4 高频数据与背压

| 数据 | 频率 | 策略 |
| --- | --- | --- |
| 流量 `/traffic` | 1 Hz | watch 只保留最新值；`TrafficModel` 自己维护 10 分钟环形缓冲供曲线使用 |
| 内存 `/memory` | 1 Hz | 同上；只在主页可见时订阅 |
| 连接 `/connections?interval=1000` | 1 Hz | 只有连接页或主页可见时才订阅（引用计数）；用 watch 推送整份快照，速率由后端根据前后两次快照计算 |
| 日志 `/logs?level=` | 突发 | 后端每 100 ms 或每满 200 条合并成一批发送；有界 mpsc，满了就丢弃最旧的并计数；UI 环形缓冲上限 5000 条 |

**订阅引用计数**：`StreamHub` 为每个流维护订阅者计数。计数从 0 变 1 时建立 WS 连接，降回 0 并经过 5 秒宽限期后断开。窗口销毁（轻量模式）后，只剩托盘需要的流量与运行状态仍在运行。

### 7.5 取消与过期结果

- GPUI 的 `Task` 被 drop 时自动取消，所以页面把任务保存在字段里，页面销毁时任务一并取消。
- 被丢弃的 `JoinHandle` 不会取消 tokio 任务。对于需要取消的长任务（订阅下载、批量测速、内核升级），用 `CancellationToken`（tokio-util），把它传给 `CoreTask` 并在 drop 时触发。
- 防止过期结果：凡是“后发起的请求覆盖先发起的”这类场景（切换订阅、搜索），由 model 保存一个递增的 request id，结果返回时比对，不一致就丢弃。

## 8. 错误处理与日志

- 库 crate 用 `thiserror` 定义错误；`cg-core` 对外统一成 `CoreError { kind: ErrorKind, detail: String, source: Option<...> }`。
- `ErrorKind` 对应一个 i18n key（例如 `error.core.start_failed`），UI 通过 `e.localized()` 显示，`detail` 放进可展开的详情。
- 错误展示：窗口存在时用 `window.push_notification`（应用内 toast）；没有窗口时，重要错误（内核崩溃、订阅更新失败）用系统通知，其余只写日志。
- 日志文件放在 `<data>/logs/`：
  - `app.log`：tracing，按大小滚动，默认单个 8 MB、保留 5 个旧文件；级别跟随设置，环境变量 `CLASH_MASTER_LOG`（写法同 `RUST_LOG`）可以覆盖；
  - `core.log`：mihomo 的 stdout/stderr，单独滚动，限制与 `app.log` 相同；
  - 启动时删除超过保留天数（默认 7 天）的旧文件，正在写的文件不删；
  - `service.log`：只由服务写入，保存在服务自己的目录中，UI 通过 IPC 读取。
- 内存里保留最近 200 行内核输出。内核启动失败时把它们附在错误详情里，避免用户还要去翻日志文件。
- 设置页提供**导出诊断信息**：系统信息、版本、脱敏后的设置、最近日志，打成一个 zip（`cg-core::app::diagnostics`，只写自己需要的最小 zip）。
  - 默认存到下载目录；没有文件选择门户时直接存到那里，提示保存位置；
  - `info.yaml`：系统（OS、架构、内核版本、桌面、代理环境变量）、界面补充的版本 / GPU / 缩放、内核与系统代理的状态、运行配置的生成结果；
  - `settings.yaml`、`clash-base.yaml`、`dns.yaml`、`profiles.yaml`，以及运行配置（节点只留名字和类型，规则和内联 provider 只留条数）；
  - 日志：`app.log` 最后 2 MB、`core.log` 最后 1 MB（不够时接着取滚动出去的旧文件），最近 5 份崩溃记录；
  - 脱敏（`cg-config::redact`）：`secret`、`password`、`uuid`、`*-key` 这类键的值换成 `***`（空值保留，看得出有没有设置）；文本中的链接隐藏用户信息、查询参数和像 token 的路径段，分享链接（`vmess://` 等）整个隐藏；用户目录换成 `~`；
  - `core.log` 中记录连接、DNS 查询、嗅探的行整行去掉，文件开头写明去掉了多少行，避免泄露访问过的网站。
