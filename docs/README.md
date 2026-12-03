# Clash Master 设计文档

> 基于 **Rust + GPUI Kit** 的 mihomo 桌面客户端，支持 **Windows** 与 **Linux**（macOS 暂不支持）。
> 功能对标 [clash-verge-rev](https://github.com/clash-verge-rev/clash-verge-rev)，但界面层完全用原生 Rust（GPU 渲染）实现，不依赖 WebView。

- 状态：设计草案 v0.1（2026-12-02）
- 产品名：Clash Master；二进制名：`clash-master`；应用 ID：`io.github.msojocs.clash_master`；仓库：<https://github.com/msojocs/clash-master>
- 许可证：GPL-3.0。clash-verge-rev 只作为架构和功能的参考，本项目的代码、测试用例和图标等资源全部独立编写。

## 文档目录

| 文档 | 内容 |
| --- | --- |
| [01-overview.md](01-overview.md) | 目标与范围、与 clash-verge-rev 的取舍、技术选型、总体架构、工程结构、并发与数据流模型 |
| [02-core.md](02-core.md) | mihomo 内核管理：运行模式、生命周期状态机、控制通道、REST/WS 客户端、配置下发、内核升级 |
| [03-service.md](03-service.md) | 特权服务（TUN 所需）：Windows 服务 / systemd、IPC 协议、鉴权与信任模型、安装卸载 |
| [04-config.md](04-config.md) | 数据目录、配置模型、变更副作用（Effect）、持久化、运行时配置生成（增强管道、JS 脚本） |
| [05-profiles.md](05-profiles.md) | 订阅与配置文件：导入、下载、更新调度、deep link、增强项编辑 |
| [06-ui.md](06-ui.md) | 界面：GPUI Kit 应用骨架、窗口模型、页面清单与组件映射、状态模型、主题与国际化 |
| [07-platform.md](07-platform.md) | 平台集成：托盘、系统代理、TUN、全局快捷键、开机自启、单实例、通知、打包、自动更新 |
| [08-roadmap.md](08-roadmap.md) | 里程碑、测试与 CI、风险与对策、开放问题 |

建议阅读顺序：01 → 02 → 04 → 06，其余按需查阅。

面向用户的文档在 [user/](user/) 中：[安装与卸载](user/install.md)、[使用指南](user/guide.md)、[常见问题](user/faq.md)。

## 一图看懂

```text
┌──────────────────────────── clash-master 进程 ─────────────────────────────┐
│  GPUI 主线程（UI）                       tokio 运行时（后台 IO）            │
│  ┌─────────────────────────┐  命令/查询   ┌──────────────────────────────┐ │
│  │ Window + Pages (gpui-kit)│ ──────────▶ │ AppCore                      │ │
│  │ Models (Entity)          │ ◀────────── │  ├ CoreManager (actor)       │ │
│  │ Tray / Hotkey glue       │  事件/快照   │  ├ ConfigStore / Enhancer    │ │
│  └─────────────────────────┘             │  ├ ProfileService / Scheduler│ │
│                                          │  ├ SysProxy / Autostart ...  │ │
│                                          │  └ MihomoClient (REST + WS)  │ │
│                                          └──────────────┬───────────────┘ │
└─────────────────────────────────────────────────────────┼─────────────────┘
                     unix socket / named pipe（无 TCP）     │
            ┌───────────────────────────────┬──────────────┴───────────┐
            ▼ Sidecar 模式（普通权限）        ▼ Service 模式（TUN）        │
       mihomo 子进程                 clash-master-service（root/SYSTEM）     │
                                         └─ mihomo 子进程 ◀───────────────┘
```

## 参考的上游版本

| 项目 | 版本 / 提交 | 用途 |
| --- | --- | --- |
| clash-verge-rev | 2.6.0 @ `87de9bd`（2026-12-01） | 功能与架构参考 |
| GPUI Kit（原 gpui-component） | 0.12.0 @ `4e10c00`，锁定 `gpui-pre =0.3.15` | UI 框架 |
| mihomo | Meta 分支 @ `0455d0d` | 内核、REST API |
| sysproxy-rs | 0.7.2 @ `2c9d0a5`（MIT） | 系统代理行为参考 |
| clash-verge-service-ipc | 2.8.2 @ `e467717` | 特权服务设计参考 |
| tauri-plugin-mihomo | 0.7.1 @ `7e4fa86` | mihomo API 客户端设计参考 |
