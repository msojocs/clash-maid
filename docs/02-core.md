# 02 · mihomo 内核管理

本章描述 `cg-core::core_manager` 和 `cg-mihomo` 两部分：内核以什么方式运行、如何启停与恢复、配置如何下发，以及客户端如何与内核控制器通信。

## 1. 内核二进制

### 1.1 分发与定位

| 来源 | 路径 | 说明 |
| --- | --- | --- |
| 随安装包内置 | `<install>/cores/mihomo[.exe]`、`<install>/cores/mihomo-alpha[.exe]` | 由 `cargo xtask fetch-core` 在打包时下载，不入 git；稳定版固定在 `packaging/mihomo.json` 记录的版本 |
| 用户升级后的副本 | `<data>/cores/<channel>/mihomo[.exe]` | 内核升级只写到这里，不修改安装目录（安装目录可能只读，见 §7） |
| 服务模式的可信副本 | 服务自己的受保护目录（见 [03-service.md](03-service.md#4-信任模型)） | 只能由管理员写入 |

解析顺序（`CoreLocator::resolve(channel)`）：先找用户升级副本，找不到再用内置副本。用户副本必须同时满足三个条件：存在、可执行、`-v` 能输出版本号，并且版本号不低于内置副本，否则忽略。

`channel` 取 `Stable` 或 `Alpha`，对应 CVR 的 `verge-mihomo` / `verge-mihomo-alpha`。

### 1.2 发行包命名

mihomo 发行包的命名规则是 `mihomo-{os}-{arch}[-{variant}]-{version}.{ext}`：

| 平台 | 资产 | 格式 |
| --- | --- | --- |
| Windows x64 | `mihomo-windows-amd64-v3` / `-v2` / `-v1` / `-compatible` | `.zip` |
| Windows arm64 | `mihomo-windows-arm64` | `.zip` |
| Linux x64 | `mihomo-linux-amd64-v3` / `-v2` / `-v1` / `-compatible` | `.gz` |
| Linux arm64 | `mihomo-linux-arm64` | `.gz` |

- 版本号来自 `https://github.com/MetaCubeX/mihomo/releases/latest/download/version.txt`；Alpha 版来自 `.../releases/download/Prerelease-Alpha/version.txt`。
- 打包时内置 `amd64-v2`（与 CVR 一致，兼容面最广）。在线升级时，用 `is_x86_feature_detected!("avx2")` 等检测出 CPU 支持的最高 x86-64 级别，再选择对应变体；用户也可以在设置里手动指定。

## 2. 运行模式

```rust
pub enum RunMode {
    /// 普通权限子进程，由 clash-master 直接管理
    Sidecar,
    /// 由 clash-master-service（SYSTEM/root）代为启动，可使用 TUN
    Service,
}
```

启动时按下表决定运行模式（`decide_run_mode`）：

| 条件 | 结果 |
| --- | --- |
| 服务已安装、协议版本匹配、健康，且（开启了 TUN，或设置 `prefer_service = true`，默认 true） | `Service` |
| 开启了 TUN，但服务不可用，且主进程本身已提权（Windows 管理员 / Linux root） | `Sidecar`，可以使用 TUN |
| 开启了 TUN，但服务不可用，进程也没有提权 | `Sidecar`，**自动关闭 TUN**，并通知用户“需要安装服务” |
| 其他情况 | `Sidecar` |

服务可用时默认用服务模式，这样开关 TUN 只需重载配置，不用在两种模式之间切换，也就不会造成连接中断。

服务健康状态（`ServiceHealth`）：`Unknown`、`NotInstalled`、`Ready`、`Unauthorized`（服务在运行，但当前用户不在允许列表里）、`VersionMismatch { service, expected }`、`Unavailable(reason)`。每次启动内核前检查一次，之后每 30 秒检查一次，结果作为 `RunState` 快照的一部分发布给 UI。客户端一侧的实现在 `cg-core::core::service::ServiceClient`：每个请求单独连接，租约（`Watch`）是一条长连接；服务侧的内核输出每 0.5 秒拉取一次，并入本地的内核输出缓冲。

## 3. 生命周期状态机（CoreManager actor）

`CoreManager` 是一个独占状态的 tokio 任务。所有对内核的操作都通过它的命令队列串行执行，所以不需要锁顺序，也不需要代次计数器。

```rust
pub enum CoreCommand {
    Start,
    Stop { reason: StopReason },
    Restart,
    /// 应用新的运行时配置；队列中连续的多个 Apply 只执行最后一个（latest-wins）
    Apply { config: Arc<RuntimeConfig>, reply: oneshot::Sender<Result<ApplyReport>> },
    SwitchRunMode(RunMode),
    SwitchChannel(CoreChannel),
    /// 应用退出：停止内核，必要时先恢复系统代理
    Shutdown { reply: oneshot::Sender<()> },
}

pub enum CoreState {
    Stopped,
    Starting { mode: RunMode },
    Running { mode: RunMode, pid: Option<u32>, version: String, since: SystemTime },
    Reloading { mode: RunMode },
    Stopping,
    /// 意外退出，等待自动重启
    Crashed { error: CoreError, retry_at: Instant, attempt: u32 },
    /// 多次重启失败，等待用户处理
    Failed { error: CoreError, last_output: Vec<String> },
}
```

```mermaid
stateDiagram-v2
    [*] --> Stopped
    Stopped --> Starting: Start
    Starting --> Running: 就绪探测成功
    Starting --> Failed: 配置无效 / 超时
    Running --> Reloading: Apply(Reload)
    Reloading --> Running: 成功 / 回滚成功
    Reloading --> Starting: 重载失败 → 重启
    Running --> Crashed: 进程意外退出
    Crashed --> Starting: 退避到期
    Crashed --> Failed: 60 秒内崩溃超过 3 次
    Running --> Stopping: Stop / Restart / SwitchRunMode / SwitchChannel
    Stopping --> Stopped
    Failed --> Starting: 用户点击“重试” / 修改配置
```

运行状态通过 `watch<Arc<RunState>>` 发布：

```rust
pub struct RunState {
    pub core: CoreState,
    pub service: ServiceHealth,
    pub service_version: Option<String>,
    pub is_elevated: bool,
    pub tun_capable: bool,          // is_elevated || service == Ready
    pub controller: ControllerEndpoint,
    pub core_version: Option<String>,
}
```

## 4. 启动流程（Sidecar）

```text
Start
 ├─ 1. CoreLocator::resolve(channel)
 ├─ 2. Enhancer 生成 RuntimeConfig（见 04-config.md §6），写入 <data>/mihomo/config.yaml（原子写）
 ├─ 3. Validator::check(config)：命中指纹缓存就跳过，否则运行 `mihomo -t -d <home> -f check.yaml`
 ├─ 4. ControllerEndpoint::prepare()：创建 socket 目录（0700），删除残留的 socket
 ├─ 5. spawn：mihomo -d <home> -f config.yaml -ext-ctl-unix <sock> | -ext-ctl-pipe <pipe>
 │       Linux：umask 077；pre_exec 中 setsid() + prctl(PR_SET_PDEATHSIG, SIGTERM)
 │       Windows：CREATE_NO_WINDOW；放入设置了 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 的 Job Object；
 │                环境变量 LISTEN_NAMEDPIPE_SDDL=<仅当前用户>
 ├─ 6. stdout/stderr → 逐行读取 → core.log + 内存环形缓冲（200 行）
 ├─ 7. 就绪探测：GET /version，指数退避 50ms→800ms，总时限 15 秒；
 │       日志中出现 "RESTful API ... listening at" 时立即开始探测
 ├─ 8. 恢复节点选择：按当前订阅的 selected 记录，对 Selector 组执行 PUT /proxies/{group}
 └─ 9. 发布 Running；SysProxyService 观察到 Running 后应用系统代理
```

关键点：

- **mihomo 工作目录**是 `<data>/mihomo/`，用于存放 `config.yaml`、`cache.db`、geo 数据、`providers/`、`ui/`。订阅中 provider 的相对路径都相对于这个目录解析，也满足 mihomo 的 `SAFE_PATHS` 检查。
- **配置校验**：命令行是 `mihomo -t -d <home> -f <home>/check.yaml`。退出码非 0，或者 stderr 中出现 `level=fatal` / `Parse config error`，都视为无效。指纹为 `hash(yaml) + 内核路径与 mtime + geo 文件 mtime`，缓存最近 16 条结果。
- **geo 数据**不随安装包分发。启动内核之前先把缺少的文件下载到 `<home>`（[§10.1](#101-geo-数据)），下载失败时提示并照常启动。

### 4.1 Service 模式

```text
Start（Service）
 ├─ 1. 重新检查服务健康状态，按 §2 决定运行模式
 ├─ 2. 把运行时配置和它引用的本地文件打包成 RuntimeBundle（见 04-config.md §6.4），读文件在阻塞线程上进行
 ├─ 3. Watch：先建立租约再启动，避免内核在宽限期里被停止
 ├─ 4. 记下服务日志的当前序号，之后每 0.5 秒把服务侧的内核输出拉进本地缓冲
 ├─ 5. StartCore { channel, bundle, force: false }：服务用可信内核校验配置并启动，控制器可以连接时回复
 ├─ 6. MihomoClient::retarget(服务分配的控制器地址)，之后与 Sidecar 第 7–9 步相同
 └─    启动被取消时（例如用户停止内核），等服务回复后再发 StopCore
```

- **回退到 Sidecar**：只是偏好服务模式（没有开启 TUN）时，服务一侧的问题（服务出错、打包失败、服务里没有可信内核、内核启动失败、另一个用户占用服务）不妨碍使用，改为直接运行内核。开启了 TUN 时不回退，错误照常报告。配置无效时直接运行也一样会失败，同样不回退。
- **另一个用户占用服务**：`StartCore` 返回 `OwnerBusy`，对应 `ErrorKind::ServiceBusy`。开启了 TUN 时由用户决定是否接管：UI 弹出确认框（窗口不在前台时发通知，通知上的按钮打开确认框），确认后 `CoreManager::take_over()` 以 `force: true` 启动，服务先停止对方的内核。
- **被别人接管**：收到 `TakenOver` 事件。没有开启 TUN 时立即改为直接运行，并提示一次；开启了 TUN 时进入 `Failed`，同样询问是否接管回来。
- **服务变为可用**：周期检查发现服务刚变为 `Ready`（例如用户刚安装了服务），而内核正以 Sidecar 运行、按设置应该用服务模式时，自动重启到服务。

## 5. 停止、重启与崩溃恢复

- **停止**：
  - Linux：先发 `SIGTERM` 并等待 3 秒，让 mihomo 清理 auto-route 的 ip rule/nft 规则，超时再发 `SIGKILL`。
  - Windows：`TerminateProcess`。wintun 适配器随句柄关闭自动销毁。
  - 等待进程退出的上限是 5 秒。
- **停止前的系统代理处理**：如果停止原因是“用户关闭内核”或“应用退出”，并且系统代理当前指向本应用，就先恢复系统代理再停止内核，否则用户会断网。`Restart`、`SwitchChannel` 这类短暂中断不恢复。
- **崩溃恢复**：退出监视任务发现进程意外退出后，进入 `Crashed` 状态，按 1 秒、2 秒、4 秒退避重启。60 秒内崩溃超过 3 次就进入 `Failed`，同时：
  - 用系统通知告知用户，错误详情里附上最后 200 行内核输出；
  - 如果系统代理开启，自动恢复系统代理（避免断网），在 UI 上标记“因内核故障已临时关闭”；内核恢复后自动重新开启。
- **Service 模式的崩溃恢复**：服务按同样的退避自己重启内核，CoreManager 不安排重试，只跟随租约上的事件：
  - `CoreExited { restarting: true }` → `Crashed`；
  - `CoreRestarted { pid }` → 就绪探测、恢复选择、回到 `Running`。服务重启的内核加载最近一次暂存的配置；内核不在运行期间又有新配置时，随后补上；
  - `CoreExited { restarting: false }`（服务放弃了）→ `Failed`，错误详情用服务带来的最后几行输出；
  - 租约断开（服务停止或崩溃）按普通崩溃处理：退避后重新启动，这时服务不可用，所以按 §2 改为 Sidecar。
  - 应用自己在安装、修复、卸载服务时（`CoreManager::service_maintenance` 返回的守卫存在期间，释放后再宽限 5 秒），租约断开不算崩溃：不发 `CoreCrashed`，立即重新启动。服务就绪后由周期检查迁回服务。
- **应用退出**：`Shutdown` 命令依次执行：恢复系统代理 → 停止内核（服务模式下通知服务停止）→ 回复。主进程收到回复后才真正退出。退出入口包括：托盘“退出”、Linux 的 `SIGTERM`/`SIGINT`/`SIGHUP`（`signal-hook`），以及 Windows 会话结束（`WM_QUERYENDSESSION` / `WM_ENDSESSION`，见 [07-platform.md](07-platform.md#8-会话结束与关机)）。

## 6. 配置下发策略

每次配置变化时，Enhancer 生成新的 `RuntimeConfig`，CoreManager 把它与当前生效的配置做顶层键差分，然后选择代价最小的方式下发：

| 策略 | 触发条件 | 做法 |
| --- | --- | --- |
| `Patch` | 只有 PATCH 白名单里的键发生变化 | `PATCH /configs`。白名单：`mode`、`log-level`、`allow-lan`、`bind-address`、`ipv6`、`port`/`socks-port`/`mixed-port`/`redir-port`/`tproxy-port`、`tun.*`、`sniffing`、`tcp-concurrent`、`find-process-mode`、`interface-name` |
| `Reload` | 其他配置内容变化 | 先校验，再写文件，最后 `PUT /configs?force=true`，body 为 `{"path": "<home>/config.yaml"}` |
| `Restart` | 内核二进制、运行模式或控制器地址变化；或者 `Reload` 失败 | 完整的停止加启动 |

- **防抖**：UI 上的连续修改（例如拖动 MTU 数值）在 `ConfigStore` 一侧做 300 ms 防抖。CoreManager 队列里积压的多个 `Apply` 只执行最后一个。
- **Patch 之后同样写盘**：`Patch` 成功后也要更新 `config.yaml`，保证下次启动的配置一致。
- **回滚**：`Reload` 失败时，用内存中的上一份配置重写文件并再次重载；还是失败就走 `Restart`。整个过程通过 `ApplyReport { strategy, warnings, discarded_keys }` 报告给 UI。
- **重载后恢复选择**：`Reload` 会重建代理组，所以之后同样要执行启动流程第 8 步。
- **Service 模式**：“校验并写文件”换成 `StageRuntime`，由服务校验后写进所有者工作目录，`PUT /configs` 使用服务返回的路径。`Patch` 之后同样暂存一次，回滚时暂存上一份配置。新配置要求的运行模式与当前不同时（例如开启了 TUN 而服务可用，或者关闭了服务偏好），按 `Restart` 处理。

## 7. 控制通道

### 7.1 地址与安全

mihomo 对 unix socket 和命名管道上的请求**不校验 secret**（见 `hub/route/server.go` 中的 `startUnix` / `startPipe`），因此访问控制完全依赖文件系统权限或管道 ACL：

| 平台 | 地址 | 访问控制 |
| --- | --- | --- |
| Linux | `$XDG_RUNTIME_DIR/clash-master/mihomo.sock`；没有 `XDG_RUNTIME_DIR` 时用 `<data>/run/mihomo.sock` | mihomo 会把 socket `chmod 0666`，所以**由父目录 0700 兜底**。注意路径长度不能超过 107 字节（`sun_path` 限制），`XDG_RUNTIME_DIR` 一般能满足 |
| Windows | `\\.\pipe\clash-master-mihomo-<sha256(user SID)前 8 位>` | mihomo 默认的 SDDL 是 `D:PAI(A;OICI;GWGR;;;BU)(A;OICI;GWGR;;;SY)`，允许所有用户访问。启动时设置环境变量 `LISTEN_NAMEDPIPE_SDDL=D:PAI(A;;GA;;;<当前用户 SID>)(A;;GA;;;SY)`，只允许当前用户和 SYSTEM 访问 |
| 服务模式 | 由服务按所有者分配，见 [03-service.md](03-service.md#5-控制器通道) | 服务为所有者创建专属目录或管道，并设置相应 ACL |

### 7.2 可选的 TCP 控制器

TCP 控制器只用于第三方 Web 面板（metacubexd、zashboard、yacd），默认关闭。开启后：

- 默认监听 `127.0.0.1:9097`；
- secret 首次开启时随机生成（32 字节，base64url 编码），UI 提供复制和重新生成；
- `external-controller-cors.allow-origins` 默认只包含已配置面板的 origin，编辑面板列表时自动加入新面板的 origin；
- 修改监听地址时，与入站端口一样在下发前检查：端口与入站端口重复或已被占用时报错并回滚；
- 支持把面板下载到 `<home>/ui`（`external-ui`），也可以用 URL 模板 `%host`、`%port`、`%secret` 在浏览器中打开在线面板（与 CVR 的 `web_ui_list` 兼容）。

无论 TCP 控制器是否开启，客户端自己始终通过本地 socket 或管道通信。

## 8. cg-mihomo：API 客户端

### 8.1 结构

```rust
pub enum Endpoint {
    #[cfg(unix)]    Unix(PathBuf),
    #[cfg(windows)] Pipe(String),
    Tcp { base: Url, secret: Option<String> },   // 仅供调试或连接远程内核
}

pub struct MihomoClient {
    target: Arc<ArcSwap<Target>>,   // Target { http, endpoint }：http 由 Endpoint 构建（.unix_socket(p) / .windows_named_pipe(n) / 普通客户端）
    timeout: Duration,              // 默认 5 秒；测速请求单独指定
}
```

- HTTP 请求的 URL 统一写成 `http://localhost/<path>`，由 reqwest 的连接器决定实际传输方式。
- 路径中的组名和节点名必须做百分号编码，因为它们可能含有 emoji、空格或 `/`。
- WebSocket：先按 `Endpoint` 建立底层流（`tokio::net::UnixStream` 或 `tokio::net::windows::named_pipe::ClientOptions::open`），再用 `tokio_tungstenite::client_async("ws://localhost/<path>", stream)` 握手。命名管道忙时（`ERROR_PIPE_BUSY`）重试，最多 1 秒。
- `MihomoClient` 可以 clone，所有克隆共享同一个 `Target`。控制器地址改变时（切换到服务模式或回到 Sidecar），CoreManager 调用 `retarget(endpoint)`，所有持有克隆的模块随之改用新地址；已经建立的 WebSocket 在内核离开 Running 时由 `StreamHub` 断开，之后按新地址重连。

### 8.2 接口

| 分组 | 方法 | mihomo 端点 |
| --- | --- | --- |
| 基础 | `version()`、`configs()`、`patch_configs(&Value)`、`reload_configs(path, force)`、`restart()` | `GET /version`、`GET/PATCH/PUT /configs`、`POST /restart` |
| 代理 | `proxies()`、`proxy(name)`、`select(group, name)`、`unfix(group)`、`proxy_delay(name, url, timeout, expected)` | `GET /proxies`、`PUT/DELETE /proxies/{name}`、`GET /proxies/{name}/delay` |
| 代理组 | `group_delay(group, url, timeout)` | `GET /group/{name}/delay` |
| Provider | `proxy_providers()`、`update_proxy_provider(n)`、`healthcheck_provider(n)`、`provider_proxy_delay(p, name, url, timeout)`、`rule_providers()`、`update_rule_provider(n)` | `/providers/proxies[/{n}[/healthcheck \| /{proxy}/healthcheck]]`、`/providers/rules[/{n}]` |
| 规则 | `rules()`、`disable_rules(&[index])` | `GET /rules`、`PATCH /rules/disable` |
| 连接 | `connections()`、`close_connection(id)`、`close_all()` | `GET/DELETE /connections[/{id}]` |
| DNS / 缓存 | `dns_query(name, ty)`、`flush_fakeip()`、`flush_dns()` | `GET /dns/query`、`POST /cache/fakeip/flush`、`POST /cache/dns/flush` |
| Geo | `update_geo()` | `POST /configs/geo` |
| 流 | `traffic()`、`memory()`、`connections_stream(interval)`、`logs(level, structured)` | WS `/traffic`、`/memory`、`/connections?interval=`、`/logs?level=&format=structured` |

数据模型（serde，字段名与 mihomo JSON 一致，未知字段忽略）：

```rust
pub struct Traffic { pub up: u64, pub down: u64, #[serde(default)] pub up_total: u64, #[serde(default)] pub down_total: u64 }
pub struct Memory  { pub inuse: u64, pub oslimit: u64 }
pub struct Proxy {
    pub name: String, #[serde(rename = "type")] pub kind: ProxyKind,
    pub now: Option<String>, pub all: Vec<String>, pub fixed: Option<String>,
    pub history: Vec<DelayHistory>, pub alive: bool, pub hidden: bool, pub icon: Option<String>,
    pub test_url: Option<String>, pub udp: bool, pub xudp: bool, pub tfo: bool, pub mptcp: bool, pub smux: bool,
}
pub struct Connection {
    pub id: String, pub metadata: ConnMetadata, pub upload: u64, pub download: u64,
    pub start: DateTime<Utc>, pub chains: Vec<String>, pub provider_chains: Vec<String>,
    pub rule: String, pub rule_payload: String,
}
pub struct ConnectionsSnapshot { pub download_total: u64, pub upload_total: u64, pub connections: Vec<Connection>, pub memory: u64 }
```

### 8.3 ProxyView：给 UI 用的代理视图

`GET /proxies` 返回的是无序的 map。CVR 为此专门实现了 `get_proxy_view`。我们在 `cg-core::proxies` 中做同样的聚合：

1. 组的顺序取自 `GLOBAL.all`。mihomo 会按配置文件中 `proxy-groups` 的顺序填充这个列表。
2. 组成员分三类：`Group`（引用另一个组）、`Node`（普通节点，可能来自 provider）、`Unresolved`。
3. 合并 `GET /providers/proxies` 的数据，给 provider 节点加上 `provider` 字段，供测速时走 provider 健康检查。
4. 记录 `mode`。在 `rule` 模式下过滤掉 `hidden` 组；`global` 模式下只展示 `GLOBAL` 组。
5. 结果以 `watch<Arc<ProxyView>>` 发布。刷新时机：Running 之后、Reload 之后、选择节点之后、测速完成后；另外在代理页可见时每 15 秒刷新一次（与 CVR 相同）。

### 8.4 延迟测试

- 测试 URL 的优先级：页面临时输入 > 组的 `testUrl` > 设置中的 `default_latency_test` > `https://cp.cloudflare.com/generate_204`。
- 超时默认 10000 ms；`expected` 状态码默认不传。
- 批量测试用 `Semaphore` 限制并发，默认 10。结果按 `(name, url)` 缓存 30 分钟，写入 `DelayStore`，以 `watch` 发布给 UI。
- 测单个组时，Selector 组逐个测节点（这样能显示进度）；URLTest/Fallback 组直接调用 `/group/{name}/delay`，因为这会触发 mihomo 重新选择节点。
- 结果显示：未测为 `-`，`0` 表示超时，超过 1e5 视为错误。颜色分级：小于 250 ms 为成功色，250–399 ms 为主色，400 ms 及以上为警告色，超时/错误为错误色。

## 9. StreamHub：实时流管理

```rust
pub struct StreamHub { /* 每个流一个 Slot */ }
impl StreamHub {
    pub fn traffic(&self) -> watch::Receiver<Traffic>;                 // 常驻（托盘提示与主页需要）
    pub fn memory(&self) -> Subscription<watch::Receiver<Memory>>;     // 引用计数
    pub fn connections(&self) -> Subscription<watch::Receiver<Arc<ConnectionsView>>>;
    pub fn logs(&self, level: LogLevel) -> Subscription<mpsc::Receiver<Vec<LogEntry>>>;
}
```

- `Subscription<T>` 被 drop 时引用计数减 1。计数归零后再经过 5 秒宽限期才断开 WS，避免切换页面时反复重连。
- 内核进入 Running 时连接（或重连）所有活跃的流；离开 Running 时断开所有流，并发布一次空值或断开状态。
- 断线重连：退避 0.5 秒到 5 秒。期间 UI 显示“重新连接中”。
- `ConnectionsView` 由后端在相邻两次快照之间计算出每个连接的上下行速率，并维护最近关闭的 500 条连接（供连接页“已关闭”标签页使用）。这样 UI 不需要自己做差分。
- 日志的级别变化会触发重连（`level` 是 WS 的查询参数）。

## 10. 内核升级与 Geo 数据

**不使用 mihomo 的 `/upgrade` 接口**。它会在运行中截断自身的可执行文件（CVR #6834），而且会绕过服务模式的信任模型。我们的升级流程：

```text
1. 拉取 version.txt，与当前版本比较（稳定版比较版本号，Alpha 版不同即为有更新）
2. 按 §1.2 的规则选择资产并下载（显示进度，可取消）。内核在运行时先走内核代理，失败后依次尝试直连、系统代理
3. 解压到 <data>/cores/.staging/（Windows 为 zip，Linux 为 gz，靠压缩格式自带的 CRC 发现损坏），
   然后运行 `<staged> -v`，输出的版本必须与 version.txt 一致（发行页没有校验和文件）
4. Sidecar 模式：把旧副本重命名为 mihomo.old → 把 staged 文件重命名为 mihomo → 重启内核
   Linux 和 Windows 都允许给运行中的可执行文件改名，所以不用先停止内核，中断只有重启的那一下。
   升级的渠道没有在使用，或者内核已停止时，只替换文件。
   新内核启动失败（原来在运行）则换回 .old（原来没有用户副本时删掉新文件，回到内置内核）并报告错误。
   .old 保留到下次升级
5. 服务也在用这个通道时（服务登记了这个通道的其他版本，或者还没有登记、但按设置会经服务运行它），
   第 4 步换好用户副本之后、重启之前，发起提权（UAC / pkexec）运行
   `clash-master-service core install --channel <c> --from <用户副本> --sha256 <hash>`，
   由管理员确认后，服务把内核复制进受保护目录并登记，之后照常重启内核
```

- **不用先停止内核**：Windows 上服务在内核运行期间锁定内核文件（[03-service.md](03-service.md#4-信任模型) 第 6 条），所以每个通道在受保护目录里有两个文件（`mihomo`、`mihomo-b`），`core install` 写到当前登记的那个之外的文件，重启时服务才换用新文件。
- **用户取消或授权失败**：用户副本也换回旧的，两边保持一致，内核不重启。
- **没有认证代理**：用户副本已经换好，UI 展示可复制的命令，用户在终端里运行后点“重启内核”。
- **新内核启动失败**：除了换回用户副本，还把换回的内核再交给服务一次（需要再授权一次）；这一步失败只记日志，服务模式启动失败时按 §4.1 暂时直接运行。
- 进度里多一个 `Authorizing` 阶段，提示用户正在等待授权。

### 10.1 Geo 数据

安装包**不内置** geo 数据。其中的 GeoLite 数据要求使用者在新版本发布后 30 天内换用新版本并销毁旧版本，转交给他人也有限制；冻结在安装包里的副本做不到这些，所以改为每台电脑自己下载，本项目不再分发这些数据。

`cg-core::geo::GeoData` 管理 `<home>` 中的四个文件。本地文件名与 mihomo 默认的 `geox-url` 对应，内核之后自动更新时换上的是同一份数据，所以不需要改写 `geox-url`：

| 本地文件 | meta-rules-dat 中的文件 | 格式检查 |
| --- | --- | --- |
| `Country.mmdb` | `geoip.metadb` | 末尾 128 KiB 内有 MaxMind DB 的元数据标记 |
| `ASN.mmdb` | `GeoLite2-ASN.mmdb` | 同上 |
| `GeoIP.dat` | `geoip.dat` | 第一个字节为 `0x0A` |
| `GeoSite.dat` | `geosite.dat` | 同上 |

- **下载**：依次尝试 `https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest` 和 jsDelivr 镜像 `https://cdn.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@release`，先取同一来源的 `<文件>.sha256sum`，下载后核对 sha256 和格式，再原子写入（0600）。网络策略为直连，失败后走系统代理；这时内核还没有运行，不能走内核代理。连接 15 秒没有建立就换下一种策略；上次成功的来源和策略优先，所以 GitHub 连不上、或者要走代理时只有第一个文件要等。单个文件上限 256 MiB。
- **何时下载**：启动内核（开机启动、手动启动、切换到服务）和安装、修复服务之前，只下载缺少的文件；正在下载时等它结束。一个文件失败不影响其他文件，最后汇总成一个 `GeoData` 错误，作为提示发出，内核照常启动（用不到 geo 数据的订阅不受影响）。
- **已有的文件**：mihomo 查找时不区分大小写，`geosite.DAT` 这样的文件视为已有，更新时写回原来的文件名。
- **手动更新**：内核在运行时调用 `POST /configs/geo`，由 mihomo 下载到它自己的工作目录并重新加载（服务模式下是服务那边的副本）；内核没有运行时由应用重新下载全部文件，可以取消。
- **导入**：设置页可以选择本地文件，按文件名认出是哪个文件（本地名、上游名，以及 `GeoLite2-Country.mmdb`），检查格式后写入；有一个文件不对时什么都不写。内核重启后生效。
- **自动更新**：内置的 clash-base 默认 `geo-auto-update: true`、`geo-update-interval: 24`，由 mihomo 自己定期更新；设置页可以关闭。
- **服务模式**：安装、修复服务时把 `<home>` 中认识的文件用 `--geo` 交给服务（[03-service.md](03-service.md#7-应用内安装)），服务为新的所有者创建工作目录时复制一份，之后由那边的 mihomo 自己更新。
- 关于页和 `NOTICE` 写明数据来源和 MaxMind 的署名：“This product includes GeoLite Data created by MaxMind, available from https://www.maxmind.com.”
