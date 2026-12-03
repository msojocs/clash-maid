# 03 · 特权服务（clash-master-service）

## 1. 为什么需要服务

TUN 模式需要特权：Linux 上创建 tun 设备、改路由需要 `CAP_NET_ADMIN`；Windows 上 wintun 需要管理员权限。让整个 GUI 以管理员或 root 身份运行有两个问题：

- 安全上不可取。
- 体验很差：Windows 每次启动都会弹 UAC；Linux 下以 root 运行图形程序在 Wayland 上基本无法使用。

因此与 CVR 一样，我们引入一个常驻的特权服务。它**只负责以特权身份启动和停止 mihomo**，其他功能都留在主程序里。

替代方案：Linux 上可以给 mihomo 设置文件能力（`setcap`），免去服务。这作为 P2 的可选“能力模式”，见 §9。

## 2. 组件与命令行

`crates/service` 编译出单一二进制 `clash-master-service`：

```text
clash-master-service run                     # 服务入口（由 SCM / systemd 调用）
clash-master-service install   --allow <uid|SID> [--core <path> --sha256 <hex>] [--channel stable|alpha] [--geo <dir>]
clash-master-service repair    <与 install 相同的参数>   # 先 uninstall（清空全部状态），再 install
clash-master-service uninstall
clash-master-service allow-user <uid|SID> | deny-user <uid|SID>
clash-master-service core install --channel <c> --from <path> --sha256 <hex>
clash-master-service status                  # 供排障使用，输出可读文本
```

除 `run` 与 `status` 外，所有子命令都要求以管理员或 root 身份运行，否则直接报错。

所有子命令都接受 `--root <dir>`，供开发和测试使用：所有目录都放在 `<dir>` 下，以普通用户身份运行，不检查目录所有者，也不设置 ACL；`install` / `uninstall` 只放置文件，systemctl 和服务管理器的步骤只打印出来。主程序通过 UAC（`ShellExecuteExW`，`verb = "runas"`）或 `pkexec` 调用这些子命令。

依赖保持最小：`tokio`、`serde`、`ciborium`、`tokio-util`（codec）、`sha2`、`tracing`；Windows 额外依赖 `windows-service` 和 `windows-sys`；Unix 上只额外依赖 `libc`（POSIX ACL 直接写 `system.posix_acl_access` 扩展属性）。服务**不依赖** `cg-core` 和 `cg-config`，也不发起任何网络请求，以保证代码易于审计。

## 3. 平台落地

| 项目 | Windows | Linux |
| --- | --- | --- |
| 服务管理器 | SCM，服务名 `clash-master-service`（显示名 Clash Master Service），以 LocalSystem 身份运行，自动启动；前两次失败后自动重启 | systemd：`clash-master-service.service`，`Type=notify`，`Restart=on-failure`，`KillMode=mixed`（模板在 `crates/service/dist/`）；OpenRC 列为 P2 |
| 服务二进制 | `%ProgramFiles%\clash-master-service\clash-master-service.exe` | 软件包安装时为 `/usr/lib/clash-master/clash-master-service`；AppImage / tar 包安装时为 `/usr/local/lib/clash-master-service/clash-master-service` |
| 可信内核目录 | `%ProgramFiles%\clash-master-service\cores\` | `/var/lib/clash-master-service/cores/`（root:root，0755） |
| 状态目录 | `%ProgramData%\clash-master-service\`（ACL 只允许 SYSTEM 和 Administrators，不继承上级；目录已存在而所有者不是这两者时拒绝安装） | `/var/lib/clash-master-service/`（0700） |
| 所有者工作目录 | `%ProgramData%\clash-master-service\owners\<SID>\` | `/var/lib/clash-master-service/owners/<uid>/` |
| IPC 入口 | `\\.\pipe\clash-master-service` | `/run/clash-master-service/service.sock`（0666，靠 `SO_PEERCRED` 鉴权） |
| 日志 | `%ProgramData%\clash-master-service\logs\` | journald 加 `/var/log/clash-master-service/` |

**关键约束：服务二进制和内核都不能放在普通用户可写的位置。** 应用如果按用户安装（例如 `%LOCALAPPDATA%\Programs`、AppImage），安装服务时必须把服务二进制和内核**复制**到上表的受保护目录，再从那里注册。否则普通用户替换掉这个文件，就能以 SYSTEM 或 root 身份执行任意代码。

## 4. 信任模型

本节参考了 clash-verge-service-ipc 的 `trusted_core_location`、`auth` 等模块，做法是收紧它们的规则。核心原则：**通过鉴权的普通用户，最多只能让服务运行管理员批准过的内核和本人的配置，不能借服务读写任意文件或执行任意程序。**

1. **可信内核**
   - 服务只执行 `cores/` 目录中、在 `cores/manifest.json` 登记过 sha256 的内核。
   - manifest 只能由 `install` 或 `core install` 子命令写入，这两个命令都需要提权，也就是需要管理员明确同意。
   - 每次启动内核前都重新计算一次 hash。由于目录本身不可被用户写入，不存在“检查完再被替换”的竞态（TOCTOU）。
   - 每个通道有两个文件（`mihomo`、`mihomo-b`）轮流使用，`core install` 写到当前登记的文件之外的那个。Windows 上运行中的内核文件被锁定（第 6 条），这样升级内核时不用先停止内核；旧文件留到下次升级时覆盖。
   - 提权运行的 `install` / `core install` 读取调用者指定的内核和 geo 数据时，只接受普通文件：不跟随最后一级符号链接（Windows 上为重解析点），不会卡在 FIFO 上，大小有上限。geo 数据随后会复制进各所有者的工作目录，不这样做就可能把只有 root 能读的文件交给用户。内核副本在核对 sha256 之前只有 root 可读，核对失败的错误信息也不带实际的 hash。
2. **不接受路径，只接受内容**
   - 客户端不能指定任何文件路径。它把运行时配置和依赖的本地文件打包成 `RuntimeBundle` 发给服务，由服务写入该所有者的工作目录。
   - 限制：总大小不超过 64 MiB；文件名只能是相对路径，不能包含 `..` 或绝对路径，也不能是符号链接。
3. **`SAFE_PATHS` 收口**
   - 服务启动 mihomo 时，`-d` 指向所有者工作目录，并把环境变量 `SAFE_PATHS` 置空。
   - 这样配置中的 `path:`、`external-ui`、ssh 私钥文件等，都只能引用工作目录内的文件。即使配置是恶意的，也无法让 root 权限的 mihomo 读取 `/etc/shadow` 之类的文件。
   - 订阅中的本地文件 provider 和 ssh 私钥，由主程序的 Enhancer 改写成相对路径，并把文件内容打进 bundle（见 [04-config.md](04-config.md#64-服务模式下的路径改写)）。
4. **调用方鉴权**
   - Linux：通过 `SO_PEERCRED` 取得对端 uid。
   - Windows：服务模拟客户端（`ImpersonateNamedPipeClient`），从线程令牌取用户 SID 后立即恢复自己的身份，恢复失败就终止进程。不用 `GetNamedPipeClientProcessId`，因为进程号可能被复用。
   - 只有 `allowed_users` 名单中的用户可以调用。名单在 `install` 时写入：主程序用 `--allow` 传入自己的 uid 或 SID，批准 pkexec / UAC 的管理员就是授权者。
   - 之后可以用 `allow-user` 增加用户，`deny-user` 撤销授权，同样需要提权。撤销不会停止对方正在运行的内核（服务重启或别人接管时停止）；对方留下的工作目录和控制器目录在服务下次启动时、运行任何内核之前删除。
   - 连接数：总共最多 64 条，每个用户最多 8 条（Linux 上连接建立时就能确定用户，Windows 上要等收到 `Hello`），超过时直接断开。`Hello` 必须在 5 秒内到达。
   - 未授权的连接单帧最大 64 KiB，从建立起最多保持 30 秒，期间的 `GetStatus` 不会延长它；授权之后单帧上限才放宽到 80 MiB（§6.1）。
5. **单一所有者**
   - 同一时刻只有一个所有者的内核在运行。
   - 另一个被授权的用户发起 `StartCore` 时，返回 `OwnerBusy`；对方选择“接管”（`force = true`）后，服务先校验新配置，再停止旧所有者的内核、启动新的，旧所有者收到 `TakenOver`。
   - 主程序只在需要 TUN 时询问用户是否接管；只是偏好服务模式时直接运行内核，不打扰对方（[02-core.md](02-core.md#41-service-模式)）。
6. **mihomo 自身的特权面**：所有者能完全控制配置和控制器 API，所以 mihomo 里会读写文件或改动系统的功能都要逐个收口。
   - **控制器地址**：`external-controller-unix` 不受 `SAFE_PATHS` 限制，mihomo 会先删除该路径，再在那里绑定 socket。服务始终用命令行参数覆盖它：Linux 传 `-ext-ctl-unix`；Windows 除了 `-ext-ctl-pipe`，也传一个工作目录内的 `-ext-ctl-unix`，因为 Windows 同样支持 unix socket。`PUT /configs` 不会重建控制器，`POST /restart` 会带着同样的参数重新启动，参数不会失效。
   - **内核自升级**：`POST /upgrade` 会从 GitHub 下载官方发行包，用它替换正在运行的内核文件。下载只信任系统根证书，所以换不成任意程序，但可信内核会因此与 manifest 不一致。为此：Linux 的 unit 用 `ReadOnlyPaths=` 把 `cores/` 设为只读；Windows 上服务在内核运行期间持有内核文件的句柄，且不与其他句柄共享写入和删除权限，改名和覆盖都会失败。
   - **系统时间**：`ntp.write-to-system` 会修改系统时间。Linux 的 unit 从能力集中去掉 `CAP_SYS_TIME`；Windows 服务启动时从自己的令牌中移除 `SeSystemtimePrivilege`，内核继承同样的令牌。
   - **环境变量**：`CLASH_POST_UP`、`CLASH_OVERRIDE_*` 这类环境变量会改变 mihomo 的行为，服务启动内核前清空全部环境变量。
   - **子进程**：Windows 上每个内核放进单独的 `KILL_ON_JOB_CLOSE` 作业对象。内核退出后关闭作业句柄，`POST /restart` 留下的新进程也随之结束，不会出现服务管不到的内核。
   - **有意保留的能力**：TUN、路由、`auto-redirect` 的 nftables 规则、绑定 1024 以下的端口、`find-process-mode` 查看其他用户的进程，这些都是 TUN 模式本身需要的，由管理员在安装服务时一并授权。
   - **unit 的其余加固**：`NoNewPrivileges`、`ProtectKernelModules`、`ProtectKernelLogs`、`ProtectControlGroups`、`RestrictNamespaces`、`RestrictSUIDSGID` 等；能力集再去掉加载模块、原始 I/O、审计等用不到的能力；地址族只留 unix、inet、inet6、netlink 和 packet；系统调用按 `@clock @debug @module @mount @raw-io @reboot` 等组拒绝，返回 `EPERM` 而不是杀死内核。没有用 `ProtectSystem=strict`（`iptables` 选项调用的 iptables 可能要创建 `/run/xtables.lock`）、`PrivateDevices` / `ProtectClock`（会挡住 `/dev/net/tun`）、`ProtectKernelTunables`（路由相关的 sysctl）和 `ProtectProc`（`find-process-mode`）。

7. **已知的残余风险**
   - **请求排队**：服务逐个处理会改变内核状态的请求。一个所有者启动内核或暂存配置时的 `mihomo -t` 检查（最长 60 秒），会让其他用户的请求等它完成。
   - **磁盘配额**：mihomo 以 root 身份下载 provider、写 `cache.db`，大小不受服务限制，所有者能借此写满状态目录所在的分区。
   - **TCP 控制器**：所有者在设置中开启的 `external-controller`（默认关闭）来自配置，服务不覆盖它（mihomo 的 `-ext-ctl` 传空值不会关闭它）。开启后，以 root 运行的内核的 API 只靠 secret 保护；主程序开启时生成随机 secret，secret 为空时警告。
   - **依赖 mihomo 的路径检查**：第 3 条依赖 mihomo 自己的 `SAFE_PATHS` 检查，某个版本的检查有缺陷时，配置仍可能让它读写工作目录之外的文件。缓解措施是服务只运行管理员批准的内核，换内核同样要提权。
   - **Windows 的目录位置**：服务的目录和 `netsh` 都从系统查询（`SHGetKnownFolderPath`、`GetSystemDirectoryW`），不读环境变量，因为提权运行的 `install` 继承的是调用者的环境变量。
   - **抢占管道名（Windows）**：服务停止期间，普通用户可以先创建同名的 IPC 管道。主程序连接时检查管道的所有者（§6.2），不会把配置交给它，服务也因 `FILE_FLAG_FIRST_PIPE_INSTANCE` 无法启动，结果只是拒绝服务。内核的控制器管道同理：被抢先创建时内核的控制器无法监听，主程序连上的是假控制器，只会得到错误的数据；主程序经控制器发出的只有切换节点、修改模式这类操作和配置文件的路径，不含节点密码。Linux 的 `/run/clash-master-service/` 只有 root 可写，没有这个问题。

## 5. 控制器通道

由服务启动的 mihomo，其控制器同样不校验 secret，因此访问控制必须做在文件系统或 ACL 上。

**Linux**

- socket 位于 `/run/clash-master-service/owners/<uid>/mihomo.sock`。
- **这个目录必须归 root 所有，且所有者不可写。** mihomo 启动时会先 `unlink`，再 `bind`，最后 `chmod 0666`（`os.Chmod` 会跟随符号链接）。如果目录可被用户写入，用户就可以在 `bind` 和 `chmod` 之间把 socket 换成指向系统文件的符号链接，从而提权。
- 目录模式为 `root:root 0700`，再通过 POSIX ACL 只给所有者 uid 授予执行（搜索）权限 `u:<uid>:--x`，这样所有者能连上 socket，其他用户进不了目录。
- 文件系统不支持 ACL 时，退化为 `root:<所有者主组> 0750`。如果所有者的主组是共享组（例如 openSUSE 默认的 `users`），服务拒绝启动并报告原因。
- 检查目录属主和修改权限、属主、ACL 都经同一个以 `O_DIRECTORY | O_NOFOLLOW` 打开的句柄进行（`fchmod`、`fchown`、`fsetxattr`），检查之后路径被换成符号链接也改不到别处。服务创建的其他目录同样如此。

**Windows**

- 管道名为 `\\.\pipe\clash-master-svc-mihomo-<sha256(SID)前 8 位>`。
- 服务启动 mihomo 时设置 `LISTEN_NAMEDPIPE_SDDL=D:PAI(A;;GA;;;<所有者 SID>)(A;;GA;;;SY)`。

服务在 `StartCore` 的响应中返回控制器地址，主程序用这个地址构建 `MihomoClient`。

## 6. IPC 协议

### 6.1 传输与编码

- Linux 用 unix socket，Windows 用命名管道，具体权限由 §4 第 4 条的鉴权决定。
- 命名管道的 DACL 为 `D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12018b;;;AU)`：Authenticated Users 只能读写，没有创建新服务端实例的权限。客户端以 `GENERIC_READ | FILE_WRITE_DATA` 打开管道，并带 `SECURITY_IDENTIFICATION`，服务只能识别客户端身份，不能冒用。
- 帧格式：`tokio_util::codec::LengthDelimitedCodec`，4 字节大端长度前缀，单帧最大 80 MiB；服务在连接通过授权之前只接受 64 KiB 以内的帧。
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
- Windows 上客户端连上默认管道后先检查管道对象的所有者是 SYSTEM 或 Administrators，防止普通用户抢先创建同名管道冒充服务、收走配置中的节点密码；服务创建管道时也带 `FILE_FLAG_FIRST_PIPE_INSTANCE`。`--root` 开发模式的管道由普通用户创建，不做这项检查。Linux 上 `/run/clash-master-service/` 只有 root 能创建，不存在这个问题。
- `StartCore` 在控制器能连上之后才返回，主程序拿到 `Started` 就可以直接使用控制器。
- `GetCoreLogs` 只返回给最近一次启动内核的用户。换所有者时服务清空日志，新所有者看不到上一个人的日志（其中可能有节点地址）。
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
    participant A as clash-master
    participant E as 提权（UAC / pkexec）
    participant S as clash-master-service
    U->>A: 打开 TUN / 点击“安装服务”
    A->>U: 说明对话框（将以管理员身份安装系统服务）
    U->>A: 确认
    A->>E: clash-master-service install --allow <me> --core <内核> --sha256 <h> --channel <c> --geo <dir>
    E->>S: 以管理员 / root 身份执行
    S->>S: 复制自身与内核到受保护目录 → 写 manifest 与 allowed_users → 注册并启动服务
    S-->>A: 退出码 0
    A->>S: Hello（轮询直到就绪，最多 10 秒）
    A->>A: ServiceHealth = Ready → CoreManager 把内核迁到服务
```

**应用一侧**（`cg-core::core::service_admin`，入口 `AppCore::manage_service`）

- 交给服务的内核是设置中所选通道当前解析到的那个（用户升级的副本或内置内核，见 [02-core.md](02-core.md#11-分发与定位)），附上它的 sha256 和 `--channel`；geo 数据所在的内核工作目录用 `--geo` 传入，之前先把缺少的文件下载好（[02-core.md](02-core.md#101-geo-数据)）；服务只复制认识的文件名。卸载不带文件。
- AppImage：root 读不到当前用户的 FUSE 挂载目录，所以先把服务程序、内核和 geo 数据复制到 `$XDG_RUNTIME_DIR/clash-master/service-install/`（0700），提权运行那里的副本，结束后删除。
- 提权见 [07-platform.md](07-platform.md#72-提权)。用户取消认证时什么都不做；服务程序失败时显示它输出的 `error: …` 那一行（Windows 上经 UAC 拿不到输出，只有退出码）。没有认证代理时给出手动命令，暂存的文件保留给这条命令，用户运行后点“重新检查”。
- 安装、修复、卸载期间服务会停止，内核的租约随之断开。这段时间里断开不算崩溃，不发通知，立即重新启动内核（服务不可用时按 [02-core.md](02-core.md#2-运行模式) 暂时直接运行），服务就绪后再迁回。给出手动命令时这个窗口保持 10 分钟。
- 开发：设置 `CLASH_MASTER_SERVICE_ROOT=<dir>` 时以普通权限运行 `clash-master-service --root <dir> …`，不提权。这种安装不会启动服务，需要另外运行 `clash-master-service --root <dir> run`，并用 `CLASH_MASTER_SERVICE_ENDPOINT=<dir>/run/service.sock` 让应用连接它。

**Windows**

- 应用内安装：`ShellExecuteExW` 以 `runas` 提权运行安装目录中的 `clash-master-service.exe install ...`，然后等待进程结束并读取退出码。
- 安装程序目前只按当前用户安装，不提供“安装 TUN 服务”选项（[07-platform.md](07-platform.md#101-产物)）。
- `install` 先停止已有的服务（运行中的二进制和内核不能替换），把自己复制到 `%ProgramFiles%\clash-master-service\`，创建或更新服务配置，再启动并等待进入运行状态。中途失败时尝试启动原来的服务。
- `install` 同时为受保护目录中的内核添加入站防火墙规则（名为 `clash-master-service-core`，stable 和 alpha 的两个文件各一条，路径固定，升级内核不用改）。服务在会话 0 中运行，Windows 不会为它弹出防火墙提示，没有这条规则时，开启 `allow-lan` 后局域网的入站连接会被直接拦截（[07-platform.md](07-platform.md#3-tun-的平台事项)）。`uninstall` 时删除这些规则。
- `uninstall` 停止并删除服务、防火墙规则、状态目录和程序目录。从程序目录里的那份二进制执行时，它删不掉自己，会提示在退出后手动删除，所以应用的卸载程序询问用户后，提权执行安装目录中的那份（静默卸载时不执行，[07-platform.md](07-platform.md#102-windows)）。

**Linux**

- 通过 deb/rpm 安装时：包里自带 `/usr/lib/clash-master/clash-master-service` 和 `/usr/lib/systemd/system/clash-master-service.service`，但**默认不启用**。应用内“安装服务”执行 `pkexec /usr/lib/clash-master/clash-master-service install --allow <uid> …`。`install` 发现自己就是包里的二进制、且包里的 unit 存在时，不复制文件，只授权并启用服务；以前用复制方式装过的话，先删掉那份文件和 `/etc` 下会盖住包里 unit 的那份 unit。
- 通过 AppImage 或 tar 包安装时：`install` 会把二进制复制到 `/usr/local/lib/clash-master-service/`，由模板生成 unit 写到 `/etc/systemd/system/`。
- 两种方式最后都执行 `daemon-reload`、`enable` 和 `restart`。unit 是 `Type=notify`，`restart` 在服务就绪后才返回，失败时 `install` 报错。
- 没有 `pkexec`（无 polkit 代理）时，不代为收集 sudo 密码，而是展示一条可复制的 `sudo ...` 命令，让用户在终端中执行。
- `uninstall` 执行 `disable --now`，删除复制安装的文件、状态目录（授权名单、可信内核、所有者工作目录）和日志。包里的文件只由包管理器删除，`uninstall` 不碰。
- deb 的 `prerm`（参数为 `remove` 时）和 rpm 的 `%preun`（`$1 -eq 0` 时）调用 `clash-master-service uninstall`；升级软件包时不调用，服务继续使用原来的状态。

**升级**：主程序版本升级后，如果握手返回 `ProtocolMismatch`，或者服务版本低于主程序内置的版本，就提示“更新服务”，再执行一遍 `install`。`install` 是幂等的：停止服务、替换文件、保留 `allowed_users`、重新启动。

**修复**：设置页提供“修复服务”入口，执行 `repair`：在同一次提权里先卸载再安装，用户只需确认一次。授权名单也随状态一起清空，只剩当前用户。Windows 上刚删除的服务在句柄全部关闭前处于“待删除”状态，创建时遇到 `ERROR_SERVICE_MARKED_FOR_DELETE` 会稍等重试。

## 8. 服务内部结构

```text
clash-master-service run
 ├─ ServiceHost       Windows：service_dispatcher + 控制处理器（Stop / PreShutdown），日志写 logs\service.log
 │                    Linux：sd_notify(READY=1 / STOPPING=1)；处理 SIGTERM / SIGINT
 ├─ IpcServer         接受连接 → 鉴权 → 每个连接一个任务处理 Request
 ├─ OwnerRegistry     allowed_users、当前所有者、租约计时器
 ├─ CoreSupervisor    以特权启动和监督 mihomo（与主程序 Sidecar 的逻辑相同：Job Object / SIGTERM→SIGKILL、退避重启）
 ├─ BundleWriter      校验后逐个原子替换文件，配置最后写（工作目录里有 cache.db、geo 数据和 provider，不能整体替换）
 └─ LogRing           内核输出环形缓冲（2000 行，带递增 seq），同时写入日志文件
```

系统关机时（Windows 的 `PreShutdown`，Linux 的 `SIGTERM`），服务先停止 mihomo 再退出，确保路由表和 DNS 被清理。

## 9. 备选：Linux 能力模式（P2）

另一种方案是不安装服务，直接给内核加文件能力：

```sh
install -o root -g root -m 0755 mihomo /usr/local/lib/clash-master/cap/mihomo
setcap cap_net_admin,cap_net_raw,cap_net_bind_service=+ep /usr/local/lib/clash-master/cap/mihomo
```

- **优点**：没有常驻进程；内核以普通用户身份运行，主程序可以像 Sidecar 一样直接管理它。
- **缺点**：
  - 机器上任何用户都能以这些能力运行该文件；
  - 每次升级内核都要重新 `setcap`，也就是每次都要提权；
  - 部分发行版的文件系统（如 NFS 挂载的 `/usr/local`）不支持文件能力。

结论：首版只实现服务模式。能力模式作为高级选项列在路线图 P2 中，默认关闭。
