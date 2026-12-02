# 03 · 特权服务（clash-gpui-service）

## 1. 为什么需要服务

TUN 模式需要特权：Linux 上创建 tun 设备、改路由需要 `CAP_NET_ADMIN`；Windows 上 wintun 需要管理员权限。让整个 GUI 以管理员或 root 身份运行有两个问题：

- 安全上不可取。
- 体验很差：Windows 每次启动都会弹 UAC；Linux 下以 root 运行图形程序在 Wayland 上基本无法使用。

因此与 CVR 一样，我们引入一个常驻的特权服务。它**只负责以特权身份启动和停止 mihomo**，其他功能都留在主程序里。

替代方案：Linux 上可以给 mihomo 设置文件能力（`setcap`），免去服务。这作为 P2 的可选“能力模式”，见 §9。

## 2. 组件与命令行

`crates/service` 编译出单一二进制 `clash-gpui-service`：

```text
clash-gpui-service run                     # 服务入口（由 SCM / systemd 调用）
clash-gpui-service install   --allow <uid|SID> [--core <path> --sha256 <hex>] [--channel stable|alpha]
clash-gpui-service uninstall
clash-gpui-service allow-user <uid|SID> | deny-user <uid|SID>
clash-gpui-service core install --channel <c> --from <path> --sha256 <hex>
clash-gpui-service status                  # 供排障使用，输出 JSON
```

除 `run` 与 `status` 外，所有子命令都要求以管理员或 root 身份运行。主程序通过 UAC（`ShellExecuteExW`，`verb = "runas"`）或 `pkexec` 调用这些子命令。

依赖保持最小：`tokio`、`serde`、`ciborium`、`tokio-util`（codec）、`sha2`、`tracing`；Windows 额外依赖 `windows-service` 和 `windows`；Linux 额外依赖 `nix`、`posix-acl`。服务**不依赖** `cg-core` 和 `cg-config`，也不发起任何网络请求，以保证代码易于审计。

## 3. 平台落地

| 项目 | Windows | Linux |
| --- | --- | --- |
| 服务管理器 | SCM，服务名 `ClashGpuiService`，以 LocalSystem 身份运行，自动启动 | systemd：`clash-gpui-service.service`，`Type=notify`，`Restart=on-failure`；OpenRC 列为 P2 |
| 服务二进制 | `%ProgramFiles%\clash-gpui-service\clash-gpui-service.exe` | 软件包安装时为 `/usr/lib/clash-gpui/clash-gpui-service`；AppImage / tar 包安装时为 `/usr/local/lib/clash-gpui-service/clash-gpui-service` |
| 可信内核目录 | `%ProgramFiles%\clash-gpui-service\cores\` | `/var/lib/clash-gpui-service/cores/`（root:root，0755） |
| 状态目录 | `%ProgramData%\clash-gpui-service\`（ACL 只允许 SYSTEM 和 Administrators） | `/var/lib/clash-gpui-service/`（0700） |
| 所有者工作目录 | `%ProgramData%\clash-gpui-service\owners\<SID>\` | `/var/lib/clash-gpui-service/owners/<uid>/` |
| IPC 入口 | `\\.\pipe\clash-gpui-service` | `/run/clash-gpui-service/service.sock`（0666，靠 `SO_PEERCRED` 鉴权） |
| 日志 | `%ProgramData%\clash-gpui-service\logs\` | journald 加 `/var/log/clash-gpui-service/` |

**关键约束：服务二进制和内核都不能放在普通用户可写的位置。** 应用如果按用户安装（例如 `%LOCALAPPDATA%\Programs`、AppImage），安装服务时必须把服务二进制和内核**复制**到上表的受保护目录，再从那里注册。否则普通用户替换掉这个文件，就能以 SYSTEM 或 root 身份执行任意代码。

## 4. 信任模型

本节参考了 clash-verge-service-ipc 的 `trusted_core_location`、`auth` 等模块，做法是收紧它们的规则。核心原则：**通过鉴权的普通用户，最多只能让服务运行管理员批准过的内核和本人的配置，不能借服务读写任意文件或执行任意程序。**

1. **可信内核**
   - 服务只执行 `cores/` 目录中、在 `cores/manifest.json` 登记过 sha256 的内核。
   - manifest 只能由 `install` 或 `core install` 子命令写入，这两个命令都需要提权，也就是需要管理员明确同意。
   - 每次启动内核前都重新计算一次 hash。由于目录本身不可被用户写入，不存在“检查完再被替换”的竞态（TOCTOU）。
2. **不接受路径，只接受内容**
   - 客户端不能指定任何文件路径。它把运行时配置和依赖的本地文件打包成 `RuntimeBundle` 发给服务，由服务写入该所有者的工作目录。
   - 限制：总大小不超过 64 MiB；文件名只能是相对路径，不能包含 `..` 或绝对路径，也不能是符号链接。
3. **`SAFE_PATHS` 收口**
   - 服务启动 mihomo 时，`-d` 指向所有者工作目录，并把环境变量 `SAFE_PATHS` 置空。
   - 这样配置中的 `path:`、`external-ui`、ssh 私钥文件等，都只能引用工作目录内的文件。即使配置是恶意的，也无法让 root 权限的 mihomo 读取 `/etc/shadow` 之类的文件。
   - 订阅中的本地文件 provider 和 ssh 私钥，由主程序的 Enhancer 改写成相对路径，并把文件内容打进 bundle（见 [04-config.md](04-config.md#64-服务模式下的路径改写)）。
4. **调用方鉴权**
   - Linux：通过 `SO_PEERCRED` 取得对端 uid。
   - Windows：`GetNamedPipeClientProcessId` → `OpenProcessToken` → 取用户 SID。
   - 只有 `allowed_users` 名单中的用户可以调用。名单在 `install` 时写入：Linux 取 `PKEXEC_UID`，Windows 由安装命令行传入 SID，因为批准 UAC 的管理员就是授权者。
   - 之后可以用 `allow-user` 增加用户，同样需要提权。
5. **单一所有者**
   - 同一时刻只有一个所有者的内核在运行。
   - 另一个被授权的用户发起 `StartCore` 时，返回 `OwnerBusy`；对方选择“接管”（`force = true`）后，服务先停止旧所有者的内核，再启动新的。

## 5. 控制器通道

由服务启动的 mihomo，其控制器同样不校验 secret，因此访问控制必须做在文件系统或 ACL 上。

**Linux**

- socket 位于 `/run/clash-gpui-service/owners/<uid>/mihomo.sock`。
- **这个目录必须归 root 所有，且所有者不可写。** mihomo 启动时会先 `unlink`，再 `bind`，最后 `chmod 0666`（`os.Chmod` 会跟随符号链接）。如果目录可被用户写入，用户就可以在 `bind` 和 `chmod` 之间把 socket 换成指向系统文件的符号链接，从而提权。
- 目录模式为 `root:root 0700`，再通过 POSIX ACL 只给所有者 uid 授予执行（搜索）权限 `u:<uid>:--x`，这样所有者能连上 socket，其他用户进不了目录。
- 文件系统不支持 ACL 时，退化为 `root:<所有者主组> 0750`。如果所有者的主组是共享组（例如 openSUSE 默认的 `users`），服务拒绝启动并报告原因。

**Windows**

- 管道名为 `\\.\pipe\clash-gpui-svc-mihomo-<sha256(SID)前 8 位>`。
- 服务启动 mihomo 时设置 `LISTEN_NAMEDPIPE_SDDL=D:PAI(A;;GA;;;<所有者 SID>)(A;;GA;;;SY)`。

服务在 `StartCore` 的响应中返回控制器地址，主程序用这个地址构建 `MihomoClient`。

## 6. IPC 协议

### 6.1 传输与编码

- Linux 用 unix socket，Windows 用命名管道。命名管道的 ACL 允许 Authenticated Users 读写，具体权限由 §4 第 4 条的鉴权决定。
- 帧格式：`tokio_util::codec::LengthDelimitedCodec`，4 字节大端长度前缀，单帧最大 80 MiB。
- 编码用 CBOR（`ciborium`）。选择它是因为能原生承载二进制文件内容，又与 serde 兼容。
- 协议类型定义在 `cg-service-ipc` 中，主程序和服务共用同一份代码。

### 6.2 消息

```rust
pub const PROTOCOL_VERSION: u32 = 1;

pub enum Request {
    Hello { protocol: u32, client_version: String },
    GetStatus,
    StartCore { channel: CoreChannel, bundle: RuntimeBundle, force: bool },
    /// 为热重载写入新配置；返回服务侧的 config 路径，客户端再通过控制器 PUT /configs
    StageRuntime { bundle: RuntimeBundle },
    StopCore,
    GetCoreLogs { since_seq: u64, max: u32 },
    ListCores,
    /// 长连接：服务持续推送 Event，连接即“租约”
    Watch,
}

pub struct RuntimeBundle {
    pub config_yaml: Vec<u8>,
    pub files: Vec<BundleFile>,          // 相对路径加内容
}

pub struct BundleFile {
    pub path: String,                    // 相对于工作目录，用 `/` 分隔
    pub content: Vec<u8>,
    pub seed: bool,                      // 只在文件不存在时写入（http provider 的缓存）
}

pub enum Response {
    HelloAck { protocol: u32, service_version: String },
    Status(ServiceStatus),
    Started { pid: u32, controller: ControllerAddr, core_version: String },
    Staged { config_path: String },
    Ok,
    CoreLogs { lines: Vec<LogLine>, next_seq: u64 },
    Cores(Vec<CoreInfo>),
    Error { code: ErrorCode, message: String },
}

pub enum Event {
    CoreExited { code: Option<i32>, last_lines: Vec<String>, restarting: bool },
    CoreRestarted { pid: u32 },
    TakenOver,                           // 另一个用户接管了服务
}

pub enum ErrorCode {
    ProtocolMismatch, Unauthorized, OwnerBusy, UntrustedCore,
    InvalidBundle, ConfigInvalid, SpawnFailed, NotRunning, Internal,
}
```

- 每个连接必须先完成 `Hello` 握手。协议版本不一致时，服务在 `HelloAck` 中报告自己的协议和版本后断开，主程序把服务状态标为 `ServiceHealth::VersionMismatch`，并提示用户更新服务。因此 `Hello` / `HelloAck` 的形状在任何版本中都不能改。
- `GetStatus` 不要求授权，供排障使用；它只告诉调用方自己是否被授权、当前所有者是不是自己，不透露其他用户的身份。
- Windows 上客户端连上管道后先检查管道对象的所有者是 SYSTEM 或 Administrators，防止普通用户抢先创建同名管道冒充服务、收走配置中的节点密码；服务创建管道时也带 `FILE_FLAG_FIRST_PIPE_INSTANCE`。Linux 上 `/run/clash-gpui-service/` 只有 root 能创建，不存在这个问题。
- bundle 的路径规则（`cg-service-ipc::bundle`）：每段都是普通文件名，不能有 `.`、`..`、空段、盘符、反斜杠、控制字符和 Windows 设备名；按不区分大小写去重；`config.yaml`、`check.yaml` 由服务自己写，bundle 不能占用。
- 配置校验（`mihomo -t`）在服务侧也会执行一次，使用可信内核和所有者工作目录。服务不信任客户端给出的校验结果。

### 6.3 租约

主程序在服务模式下始终保持一条 `Watch` 长连接：

- 连接断开（主程序退出或崩溃）后，服务等待 30 秒宽限期。期间如果同一所有者重新连上，就接管现有内核；超时则停止内核，避免留下一个无人管理的 TUN 接管全部流量。
- 主程序正常退出时会先发送 `StopCore`，所以宽限期只在异常情况下生效。
- 内核在服务侧意外退出时，服务自己按退避策略重启，最多 3 次，并通过 `Event` 通知主程序。主程序的 CoreManager 据此更新状态，逻辑与 Sidecar 模式一致。

## 7. 安装、升级、卸载

```mermaid
sequenceDiagram
    participant U as 用户
    participant A as clash-gpui
    participant E as 提权（UAC / pkexec）
    participant S as clash-gpui-service
    U->>A: 打开 TUN / 点击“安装服务”
    A->>U: 说明对话框（将以管理员身份安装系统服务）
    U->>A: 确认
    A->>E: clash-gpui-service install --allow <me> --core <bundled> --sha256 <h>
    E->>S: 以管理员 / root 身份执行
    S->>S: 复制自身与内核到受保护目录 → 写 manifest 与 allowed_users → 注册并启动服务
    S-->>A: 退出码 0
    A->>S: Hello（轮询直到就绪，最多 10 秒）
    A->>A: ServiceHealth = Ready → CoreManager.SwitchRunMode(Service)
```

**Windows**

- 应用内安装：`ShellExecuteExW` 以 `runas` 提权运行安装目录中的 `clash-gpui-service.exe install ...`，然后等待进程结束并读取退出码。
- 使用 NSIS/Inno 安装包按“所有用户”安装时，安装器里可以勾选“安装 TUN 服务”，执行同一条命令。
- `install` 同时为受保护目录中的内核添加一条入站防火墙规则。服务在会话 0 中运行，Windows 不会为它弹出防火墙提示，没有这条规则时，开启 `allow-lan` 后局域网的入站连接会被直接拦截（[07-platform.md](07-platform.md#3-tun-的平台事项)）。`uninstall` 时删除这条规则。
- 卸载程序先执行 `clash-gpui-service uninstall`。

**Linux**

- 通过 deb/rpm 安装时：包里自带 `/usr/lib/clash-gpui/clash-gpui-service` 和 `/usr/lib/systemd/system/clash-gpui-service.service`，但**默认不启用**。应用内“安装服务”执行 `pkexec /usr/lib/clash-gpui/clash-gpui-service install --allow <uid>`，只做 `systemctl enable --now` 和授权，不需要复制文件。
- 通过 AppImage 或 tar 包安装时：`install` 会把二进制复制到 `/usr/local/lib/clash-gpui-service/`，生成 unit 文件写到 `/etc/systemd/system/`，然后执行 `daemon-reload` 和 `enable --now`。
- 没有 `pkexec`（无 polkit 代理）时，不代为收集 sudo 密码，而是展示一条可复制的 `sudo ...` 命令，让用户在终端中执行。
- deb 的 `prerm` 或 rpm 的 `%preun` 调用 `clash-gpui-service uninstall --keep-package-files`。

**升级**：主程序版本升级后，如果握手返回 `ProtocolMismatch`，或者服务版本低于主程序内置的版本，就提示“更新服务”，再执行一遍 `install`。`install` 是幂等的：停止服务、替换文件、保留 `allowed_users`、重新启动。

**修复**：设置页提供“修复服务”入口，依次执行卸载和安装。

## 8. 服务内部结构

```text
clash-gpui-service run
 ├─ ServiceHost       Windows：service_dispatcher + 控制处理器（Stop / Shutdown / PreShutdown）
 │                    Linux：sd_notify(READY=1)；处理 SIGTERM
 ├─ IpcServer         接受连接 → 鉴权 → 每个连接一个任务处理 Request
 ├─ OwnerRegistry     allowed_users、当前所有者、租约计时器
 ├─ CoreSupervisor    以特权启动和监督 mihomo（与主程序 Sidecar 的逻辑相同：Job Object / SIGTERM→SIGKILL、退避重启）
 ├─ BundleWriter      校验并原子写入所有者工作目录（先写 tmp 目录，再整体 rename）
 └─ LogRing           内核输出环形缓冲（2000 行，带递增 seq），同时写入日志文件
```

系统关机时（Windows 的 `PreShutdown`，Linux 的 `SIGTERM`），服务先停止 mihomo 再退出，确保路由表和 DNS 被清理。

## 9. 备选：Linux 能力模式（P2）

另一种方案是不安装服务，直接给内核加文件能力：

```sh
install -o root -g root -m 0755 mihomo /usr/local/lib/clash-gpui/cap/mihomo
setcap cap_net_admin,cap_net_raw,cap_net_bind_service=+ep /usr/local/lib/clash-gpui/cap/mihomo
```

- **优点**：没有常驻进程；内核以普通用户身份运行，主程序可以像 Sidecar 一样直接管理它。
- **缺点**：
  - 机器上任何用户都能以这些能力运行该文件；
  - 每次升级内核都要重新 `setcap`，也就是每次都要提权；
  - 部分发行版的文件系统（如 NFS 挂载的 `/usr/local`）不支持文件能力。

结论：首版只实现服务模式。能力模式作为高级选项列在路线图 P2 中，默认关闭。
