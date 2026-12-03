# 04 · 配置模型与运行时配置生成

本章介绍 `cg-config` 和 `cg-core::settings`，内容包括：数据放在哪里、设置项如何建模，修改设置后如何生效，以及怎样从“订阅 + 增强项 + 用户设置”得到最终交给 mihomo 的运行时配置。

## 1. 数据目录

| 平台 | 默认位置 | 说明 |
| --- | --- | --- |
| Linux | `$XDG_DATA_HOME/clash-master`，即 `~/.local/share/clash-master` | 运行期 socket 放在 `$XDG_RUNTIME_DIR/clash-master/`（见 [02-core.md](02-core.md#71-地址与安全)） |
| Windows | `%APPDATA%\clash-master` | 漫游目录，与 CVR 一致；内核缓存 `cache.db` 体积很小，不影响漫游 |
| 便携模式 | `<exe 所在目录>/data` | 可执行文件旁边存在 `.portable` 标记文件时启用，适用于 Windows zip 包和 Linux tar 包 |

- 环境变量 `CLASH_MASTER_DATA_DIR` 可以覆盖数据目录，供开发和测试使用。开发构建默认使用 `clash-master-dev`，避免与正式版互相干扰。
- 首次启动时创建整个目录，Linux 上权限设为 `0700`。所有文件以 `0600` 写入，因为其中可能包含订阅 token、控制器 secret 等敏感信息。

## 2. 目录布局

```text
<data>/
├── settings.yaml          # AppSettings：应用设置（对应 CVR verge.yaml）
├── clash-base.yaml        # 用户可调的 mihomo 基础字段（对应 CVR config.yaml）
├── dns.yaml               # DNS / hosts 覆写（对应 CVR dns_config.yaml）
├── profiles.yaml          # 订阅索引，格式与 CVR 兼容（见 05-profiles.md）
├── profiles/              # 订阅正文与增强项：<uid>.yaml / <uid>.js
├── state.yaml             # 非设置类的界面状态：窗口尺寸、上次停留的页面、表格的列宽和隐藏的列、是否隐藏 IP、已提示过的崩溃记录等
├── mihomo/                # Sidecar 模式下的内核工作目录（-d）
│   ├── config.yaml        #   当前生效的运行时配置
│   ├── check.yaml         #   校验用的临时配置
│   ├── cache.db           #   mihomo 自己的缓存（节点选择、fake-ip 映射）
│   ├── Country.mmdb  ASN.mmdb  GeoIP.dat  GeoSite.dat
│   ├── providers/         #   proxy/rule provider 的缓存文件
│   └── ui/                #   external-ui 面板
├── cores/                 # 用户升级的内核：stable/ alpha/ .staging/
├── icons/                 # 代理组图标缓存 group-<icon 的哈希>.<扩展名>，以及从 CVR 复制来的图标
├── themes/                # 自定义主题（GPUI Kit 的主题 JSON），修改后自动加载
├── logs/                  # app.log*、core.log*
└── backups/               # 本地备份 zip；从 CVR 导入前的备份是目录 cvr-import-<时间>/
```

`state.yaml` 与 `settings.yaml` 分开存放。原因是界面状态变化频繁，而且不需要备份、不触发任何副作用。

## 3. 配置模型

### 3.1 AppSettings

CVR 的 `IVerge` 是一个扁平结构，有 100 多个 `Option<T>` 字段。本方案改为**分组的强类型结构**，每个字段都有 `Default`，并在反序列化时使用 `#[serde(default)]`，这样缺少的字段自动取默认值，也就不需要到处写 `unwrap_or`。

```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "kebab-case")]
pub struct AppSettings {
    pub version: u32,                 // 结构版本，用于迁移（§8.1）
    pub general: GeneralSettings,     // 语言、主题模式、浅色和深色主题、强调色、字体和字号、起始页、静默启动、开机自启、关闭窗口行为、检查更新
    pub system_proxy: SysProxySettings, // 开关、守护及间隔、绕过列表、是否使用默认绕过、PAC 及其内容、代理主机
    pub tun: TunSettings,             // 开关（TUN 参数本身在 clash-base.yaml 中）
    pub core: CoreSettings,           // 内核渠道、prefer_service、各端口开关、外部控制器、Web 面板列表
    pub dns: DnsSettings,             // 是否启用覆写，以及按订阅记录的确认指纹（§7）
    pub latency: LatencySettings,     // 默认测试 URL、超时、并发、自动测速及间隔
    pub ui: UiSettings,               // 代理页列数、组图标、流量图、内存显示、主页卡片、测试列表
    pub tray: TraySettings,           // 单击行为、代理组显示方式、托盘图标
    pub hotkeys: HotkeySettings,      // 总开关 + 动作到按键的绑定
    pub backup: BackupSettings,       // WebDAV 地址与用户名（密码存 keyring）、定时备份、变更时备份、保留份数
    pub logging: LoggingSettings,     // 应用日志级别、单文件大小、文件数、自动清理天数
    pub behavior: BehaviorSettings,   // 切换节点后断开旧连接、自动切换 Selector、内置增强脚本
    #[serde(flatten)]
    pub unknown: serde_yaml_ng::Mapping, // 未识别的键原样保留，便于降级后再升级
}
```

主要默认值（与 CVR 对齐，方便迁移）：

| 字段 | 默认值 |
| --- | --- |
| `core.channel` | `stable` |
| `core.prefer_service` | `true` |
| 端口（写在 `clash-base.yaml` 中） | mixed `7897`；socks `7898`、http `7899`（默认关闭）；redir `7895`、tproxy `7896`（仅 Linux，默认关闭） |
| `core.external_controller` | 关闭；开启后为 `127.0.0.1:9097`，secret 随机生成（见 [02-core.md](02-core.md#72-可选的-tcp-控制器)） |
| `latency.test_url` | `https://cp.cloudflare.com/generate_204`，超时 10000 ms，并发 10 |
| `system_proxy.guard` | 关闭；开启后每 30 秒检查一次 |
| `general.close_behavior` | `ToTray`：关闭窗口只是销毁窗口，应用常驻托盘 |
| `general.language` | 跟随系统，取 `sys_locale` 后回退到 `en` |

### 3.2 clash-base.yaml

这个文件保存**用户可以修改的** mihomo 顶层字段，以原始 `Mapping` 的形式存储，不做强类型化，这样 mihomo 新增字段时客户端无需跟着改。

- **端口与网络**：`mixed-port`、`socks-port`、`port`、`redir-port`、`tproxy-port`、`allow-lan`、`bind-address`、`ipv6`、`mode`、`log-level`、`unified-delay`、`tcp-concurrent`、`find-process-mode`、`keep-alive-interval`、`geodata-mode`、`geox-url`、`geo-auto-update`、`geo-update-interval`、`profile`（`store-selected` / `store-fake-ip`）、`interface-name`。
- **`tun`**：`stack`、`device`、`auto-route`、`strict-route`、`auto-detect-interface`、`dns-hijack`、`mtu`、`route-exclude-address` 等。默认值为 `stack: mixed`、`auto-route: true`、`strict-route: false`、`auto-detect-interface: true`、`dns-hijack: [any:53]`、`mtu: 1500`。
- **不属于这个文件的内容**：控制器相关的键（`external-controller*`、`secret`、`external-ui`）由 `CoreSettings` 推导，每次生成运行时配置时注入，**不会**从 `clash-base.yaml` 读取。这样用户手工编辑文件时，不会把控制器配错。

### 3.3 设置页与字段的对应关系

设置页上的每个控件都对应一个 `SettingKey`，可能指向 `AppSettings` 的某个字段，也可能指向 `clash-base.yaml` 的某个路径。修改都通过统一的 `SettingsService::update(patch)` 完成，由它把修改分派给对应的 store，并汇总副作用。这样 UI 层不需要关心某个字段到底存在哪个文件里。

## 4. ConfigStore：持久化与快照

```rust
pub struct ConfigStore<T> {
    path: PathBuf,
    current: ArcSwap<T>,              // 无锁读
    tx: watch::Sender<Arc<T>>,        // 发布给 UI 和其他服务
    write: tokio::sync::Mutex<()>,    // 写操作串行
}

impl<T: Persist> ConfigStore<T> {
    pub fn get(&self) -> Arc<T>;
    pub fn subscribe(&self) -> watch::Receiver<Arc<T>>;
    /// 克隆当前值 → 修改 → 校验 → 原子落盘 → 发布；返回新旧两份快照，由调用者计算副作用
    pub async fn update<F: FnOnce(&mut T)>(&self, f: F) -> Result<Change<T>>;
    /// 副作用执行失败时，把值恢复到修改前（同样落盘并发布）
    pub async fn revert(&self, change: Change<T>) -> Result<()>;
}
```

- **原子写入**：先写 `<file>.tmp`，`fsync` 后 `rename` 覆盖原文件。Windows 上使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`。每次写入成功后，把上一份文件保留为 `<file>.bak`。
- **加载失败的处理**：依次尝试 `<file>` 和 `<file>.bak`。如果两者都无法解析，就把坏文件改名为 `<file>.broken-<时间戳>`，改用默认值启动，并在 UI 上提示用户。绝不能因为配置文件损坏而无法启动。
- **不监听文件变化**：文件只由应用自己写。如果用户手工编辑了配置文件，可以在设置页“高级”中点击“重新读取设置”。

## 5. 变更副作用（Effects）

CVR 的做法是：`patch_verge` 先判断哪些字段变了，再依次调用 `update_core_config`、`update_systray`、`sysopt` 等函数，同时用 `Draft` 支持回滚。本方案把“字段对应哪些副作用”声明成一张表，再由一个执行器统一调度：

```rust
bitflags! {
    pub struct Effects: u32 {
        const RUNTIME_CONFIG = 1 << 0;  // 重新生成运行时配置，CoreManager 决定用 Patch 还是 Reload（02-core.md §6）
        const RESTART_CORE   = 1 << 1;  // 内核渠道、运行模式、控制器地址发生变化
        const SYSPROXY       = 1 << 2;  // 重新应用系统代理（地址、绕过列表、PAC）
        const SYSPROXY_GUARD = 1 << 3;
        const PAC_SERVER     = 1 << 4;
        const AUTOSTART      = 1 << 5;
        const HOTKEYS        = 1 << 6;
        const TRAY           = 1 << 7;  // 托盘菜单或图标
        const THEME          = 1 << 8;
        const LANGUAGE       = 1 << 9;  // 同时会触发 TRAY
        const SCHEDULER      = 1 << 10; // 订阅更新、自动测速、定时备份
        const LOGGING        = 1 << 11; // 应用日志级别
    }
}
```

每个设置分组实现 `fn effects(old: &Self, new: &Self) -> Effects`，具体映射写成一张由 `macro_rules!` 生成的“字段 → Effects”表。单元测试会遍历所有字段，保证每个字段都在表里声明过，避免新增字段后忘了处理副作用。部分映射示例：

| 修改 | Effects |
| --- | --- |
| `mixed-port` | `RUNTIME_CONFIG \| SYSPROXY \| TRAY` |
| `mode` | `RUNTIME_CONFIG \| TRAY` |
| `tun.enable` | `RUNTIME_CONFIG \| TRAY`（如果运行模式也要改变，由 CoreManager 自行升级为 `RESTART_CORE`） |
| `core.channel` | `RESTART_CORE` |
| `core.external_controller` | `RESTART_CORE`；控制器关着时修改其他字段不影响内核，没有副作用 |
| `system_proxy.bypass` / `pac` | `SYSPROXY`（`pac` 还包括 `PAC_SERVER`） |
| `dns.enable_override` 或 `dns.yaml` | `RUNTIME_CONFIG` |
| `general.language` | `LANGUAGE \| TRAY` |
| `hotkeys.enable_global` / `bindings` | `HOTKEYS`；`hotkeys.notify` 用到时才读，没有副作用 |

**EffectRunner 的规则：**

1. 合并：多次修改的 Effects 会按位或在一起。`RUNTIME_CONFIG` 有 300 ms 防抖，其他副作用立即执行。
2. 顺序：配置相关的副作用先于系统代理执行，例如先让内核监听新端口，再把系统代理指向它。
3. 事务性：`RUNTIME_CONFIG`、`RESTART_CORE`、`SYSPROXY`、`AUTOSTART`、`HOTKEYS` 失败时，调用 `ConfigStore::revert` 回滚这次修改，并把错误返回给 UI（例如“端口 7897 已被占用”“两个入站用了同一个端口”“快捷键已被其他程序注册”）。其余副作用失败时只记日志并提示，不回滚。
4. 设置变化以 `watch` 快照的形式发布，UI 的 `SettingsModel` 自动刷新。因为 UI 收到的始终是最终的快照，所以回滚后界面会自然恢复到原来的值。

## 6. 运行时配置生成（增强管道）

### 6.1 输入与输出

```rust
pub struct EnhanceInput<'a> {
    pub profile: Option<LoadedProfile>,       // 当前订阅：uid、名称、Mapping
    pub chain: ProfileChain,                  // 订阅绑定的 Merge / Script / Rules / Proxies / Groups（uid + 文件内容）
    pub global: GlobalChain,                  // 全局 Merge（uid "Merge"）、全局 Script（uid "Script"）
    pub base: &'a Mapping,                    // clash-base.yaml
    pub settings: &'a AppSettings,
    pub dns: &'a DnsConfig,                   // dns.yaml；是否使用由设置和确认指纹决定（§7）
    pub controller: &'a LocalController,      // 应用自己用的 unix socket 或命名管道
    pub script_limits: ScriptLimits,
}

pub struct EnhanceOutput {
    pub config: Mapping,
    pub exists_keys: BTreeSet<String>,        // 订阅和增强项中出现过、且仍在最终配置中的顶层键，供“运行时配置”页高亮
    pub chain_logs: BTreeMap<Uid, Vec<ChainLog>>, // 每个增强项的日志：console 输出、报错、被忽略的修改
    pub discarded_keys: Vec<String>,          // 被设置项强制覆盖、增强项写入无效的键
    pub dns_override: DnsOverrideState,
    pub warnings: Vec<String>,                // 规范化阶段对配置做的修正
}
```

增强管道 `enhance(input) -> EnhanceOutput` 是一个**纯函数**，除了执行 JS 之外没有 IO，并且总能产出配置：任何一个增强项失败都只跳过它自己。订阅文件和增强项文件由调用方预先读好，这样可以直接对它做黄金样本测试（golden test）。第 13 步（服务模式路径改写，§6.4）需要读文件，不属于这个纯函数，由 cg-core 在其后执行。

### 6.2 阶段

语义与 CVR `enhance/mod.rs` 的 `enhance()` 一一对应，文件格式和执行顺序都保持兼容：

| # | 阶段 | 说明 | CVR 对应 |
| --- | --- | --- | --- |
| 1 | 载入 | 读入当前订阅的 Mapping；没有订阅时用空 Mapping | `collect_profile_items` |
| 2 | 序列增强 | 依次对 `rules`、`proxies`、`proxy-groups` 应用 `prepend` / `append` / `delete`。删除节点时，同步从各个组的 `proxies` 中移除；新增的节点自动加入第一个 `select` 组的开头 | `use_seq` |
| 3 | 记录键 | 记录订阅中出现的顶层键，写入 `exists_keys` | `use_keys` |
| 4 | 合入基础配置 | 把 `clash-base.yaml` 覆盖到订阅上。`tun` 只合并非空的子键。端口开关关闭时删除对应端口；Windows 上去掉 `redir-port` 和 `tproxy-port`。注入控制器字段：`external-controller-unix` 或 `external-controller-pipe`；外部控制器关闭时 `external-controller: ""` | `merge_default_config` |
| 5 | 内置脚本 | 开启 `behavior.builtin_enhance` 时，把 hysteria 节点字符串形式的 `alpn` 转成数组 | `apply_builtin_scripts` |
| 6 | TUN | 写入 `tun.enable`。TUN 开启且 DNS 为 fake-ip（或未指定）时，补全 `dns.enable`、`enhanced-mode`、`fake-ip-range: 198.18.0.1/16`；开启 IPv6 时再补 `fake-ip-range6: 2001:2::0/64` | `use_tun` |
| 7 | DNS 覆写 | 覆写已启用且已确认时，用 `dns.yaml` 中的 `dns` 浅合并到配置的 `dns` 上，并整体替换 `hosts`（§7） | `apply_dns_settings` |
| 8 | 记录权威字段 | 对“由设置决定”的字段做快照并计算指纹：控制面字段（见下文）、用户在设置中填写过的 `tun.*`、DNS 覆写写入的字段 | `AuthoritativeFields::capture` |
| 9 | 全局增强 | 先执行全局 Merge，再执行全局 Script | `process_override_items` |
| 10 | 订阅增强 | 先执行订阅的 Merge，再执行订阅的 Script | 同上 |
| 11 | 强制权威字段 | 把第 8 步的快照写回配置。第 9、10 步中对这些字段的修改作废，在 `discarded_keys` 和对应增强项的日志里记一条警告 | `AuthoritativeFields::enforce` |
| 12 | 规范化 | `tun.mtu` 缺省时设为 1500；`allow-lan` 开启而 `bind-address` 是回环地址时改为 `*`；清理代理组中引用了不存在的节点、组或 provider 的项（`DIRECT`、`REJECT`、`REJECT-DROP`、`PASS`、`PASS-RULE` 除外）；最后按固定顺序排列顶层键 | `ensure_*`、`cleanup_proxy_groups`、`use_sort` |
| 13 | 服务模式路径改写 | 见 §6.4 | —（本方案新增） |

控制面字段与 CVR 的 `CONTROL_PLANE_KEYS` 相同：`external-controller`、`external-controller-unix`（Linux）、`external-controller-pipe`（Windows）、`external-controller-cors`、`secret`、`mixed-port`、`socks-port`、`port`、`redir-port`、`tproxy-port`（Linux）、`mode`、`allow-lan`、`log-level`、`ipv6`、`unified-delay`。

与 CVR 不同的一点：订阅没有绑定某种增强项时，CVR 会退回去使用全局 uid（`"Merge"`、`"Script"`），导致全局增强实际执行两次。本方案在这种情况下直接跳过，不做回退。

### 6.3 Merge 与 Script 的语义

**Merge**（YAML 文件）：

- 顶层键先转成小写。
- Mapping 递归深度合并；序列和标量直接替换。
- `dns` 只做一层浅合并：子键整体替换，不再递归。
- `hosts` 整体替换。
- 以上与 CVR `use_merge` 一致。旧版 CVR 中 `prepend-rules`、`append-proxies` 这类键已被 Rules / Proxies / Groups 增强项取代，管道不会特殊处理它们；从 CVR 迁移时（§8.2）会把它们转成对应的序列增强项。

**Script**（JS 文件）：

```js
// profileName：当前订阅的名称
function main(config, profileName) {
  config["rules"].unshift("DOMAIN-SUFFIX,example.com,DIRECT");
  return config;
}
```

- **引擎**：`boa_engine`，在 `spawn_blocking` 中执行。`config` 以 JSON 的形式传入；返回值必须是一个对象，否则视为失败。
- **资源限制**：与 CVR 相同。
  - 循环迭代上限 1000 万次（boa 按单次函数调用累计，函数内所有循环共用这个额度），同时设置递归深度上限和栈大小上限；
  - 总时限 5 秒；
  - 输入和输出的 JSON 都不能超过 10 MiB；
  - `console.*` 最多记录 1000 条、共 1 MiB。
- **能力隔离**：只注入 `console.log/info/warn/error`。不注入 `fetch`、文件系统或定时器，脚本无法访问网络和磁盘。
- **失败处理**：脚本失败（抛异常、超时、超出限制、返回值不合法）时，**跳过该脚本**，配置保持脚本执行前的状态。错误写进该增强项的 `chain_logs`，UI 在增强项卡片上显示红点。
- **超时的实现**：boa 无法从外部中断。超时后放弃等待结果，后台线程由迭代上限保证最终会停下来。如果 boa 的性能或兼容性不够用，可以换成 `rquickjs`（支持 interrupt handler），接口保持不变。

### 6.4 服务模式下的路径改写

服务模式下，mihomo 运行在服务为所有者准备的工作目录中，`SAFE_PATHS` 为空（见 [03-service.md](03-service.md#4-信任模型)），因此无法访问用户目录里的任何文件。第 13 步的工作是把配置中引用的本地文件都变成工作目录内的相对路径，并把文件内容收集进 `bundle_files`：

| 引用 | 处理 |
| --- | --- |
| `proxy-providers.*` / `rule-providers.*` 中 `type: file` 的 `path` | 读取文件内容（相对路径按 `<data>/mihomo/` 解析）→ 放到 `providers/<name 的哈希>.<ext>` → 改写 `path` |
| `type: http` provider 的 `path` | 统一改写成 `providers/<name 的哈希>.<ext>`。如果 Sidecar 侧已有缓存，且小于 4 MiB，就一并放进 bundle，避免切换模式后重新下载 |
| 节点的 `certificate`、`private-key`、`ca`（是路径而不是 PEM 内容时；wireguard 的 `private-key` 是密钥本身，跳过），`listeners` 和顶层 `tls` 中的证书和私钥 | 读取后放进 `files/<内容哈希>.<ext>`（单个不超过 1 MiB，内容相同的只放一份），并改写路径 |
| `external-controller-unix` / `external-controller-pipe` | 删除。服务用命令行参数指定控制器地址 |
| `external-ui` | 固定为 `ui`。由 mihomo 根据 `external-ui-url` 自行下载 |
| geo 数据 | **不放进 bundle**。服务在安装时把应用下载好的 geo 数据复制到受保护目录，为新的所有者创建工作目录时再复制一份，之后由 mihomo 自行更新 |

- 如果某个路径无法读取，或者指向数据目录以外的地方（解析符号链接之后判断）：provider 文件视为错误，不启动内核，并告诉用户是哪个字段；证书等可选文件只给出警告，路径保持原样。
- `type: file` 的 provider 每次都覆盖写入；http provider 的缓存只在服务侧还没有这个文件时写入（`seed`），不覆盖内核运行中下载的新内容。
- bundle 总大小超过 64 MiB 时报错，并在错误信息中列出体积最大的几个文件。
- Sidecar 模式不需要这一步。mihomo 的工作目录本身就是 `<data>/mihomo/`，用户的本地文件放在这个目录下即可通过 `SAFE_PATHS` 检查。

### 6.5 产物、校验与发布

1. 将 `config` 序列化成 YAML。这一步在 tokio 的 `spawn_blocking` 中执行，因为订阅可能有上万条规则。
2. 用 `mihomo -t` 校验（见 [02-core.md](02-core.md#4-启动流程sidecar)）；服务模式下由服务负责校验。
3. 校验通过后交给 CoreManager 的 `Apply`。
4. 以 `watch<Arc<RuntimeSnapshot>>` 发布 `{ yaml, exists_keys, chain_logs, discarded_keys, profile_uid, generated_at }`。UI 的“运行时配置”查看器和增强项日志都读取这份快照。

**切换订阅失败时**（订阅解析失败、脚本导致校验失败）不切换：`profiles.current` 保持原值，错误详情中附上 mihomo 的输出。这与 CVR 的行为一致。

## 7. DNS 覆写

- `dns.yaml` 包含两个键：`dns`（mihomo 的 dns 配置）和 `hosts`。设置页的“DNS”中有覆写开关、配置摘要，以及当前订阅的覆写状态。
- 编辑对话框有表单和 YAML 两种视图，切换时互相带上尚未保存的修改：
  - 表单分为常规（开关、`enhanced-mode`、`fake-ip-range`、`listen` 等）、服务器列表、fallback-filter、域名（`fake-ip-filter`、`nameserver-policy`、`hosts`）四组。开关是“沿用订阅 / true / false”的下拉框；列表每行一项；`nameserver-policy` 和 `hosts` 每行一条“键 = 值, 值”，只有一个值时写成字符串。
  - 表单中留空的字段不写入，沿用订阅自己的设置；表单之外的键原样保留。
  - 有表单表示不了的值（例如列表中有非字符串、下拉框中没有的取值）时，只能用 YAML 编辑，打开时直接进入 YAML 视图。YAML 中只能有 `dns` 和 `hosts` 两个映射。
  - 保存时，覆写生效的情况下会重新生成并校验运行配置，失败则不保存，对话框保持打开并显示内核的错误。“恢复默认”填入默认配置，保存后才生效。
- 是否覆写有一个总开关（`dns.enable_override`），但还需要**按订阅确认**：
  - 如果订阅自己定义了 `nameserver-policy`、`proxy-server-nameserver` 或 `proxy-server-nameserver-policy`，覆写可能会把它们清掉，导致订阅失效。
  - 因此遇到这类订阅时，先弹窗请用户确认，并记录指纹 `sha256(uid ‖ 0x00 ‖ 规范化 JSON(这三个字段))`。弹窗中取消后，也可以在设置页的当前订阅状态处确认。
  - 订阅更新后如果这些字段变了，指纹就对不上，该订阅的覆写自动失效，直到用户再次确认，同时给出提示。
  - 以上逻辑与 CVR 的 `DnsOverrideState` 一致。
- 合并语义：`dns` 浅合并，`hosts` 整体替换。开启 IPv6 且使用 fake-ip 时，自动补全 `fake-ip-range6`。

## 8. 迁移

### 8.1 结构版本

- 每个持久化文件都带一个 `version` 字段。加载时先解析成原始 `Mapping`，依次执行 `MIGRATIONS[version..]` 中的迁移函数（`fn(&mut Mapping) -> Result<()>`），然后再反序列化成强类型结构。
- 迁移前备份原文件为 `<file>.v<旧版本>.bak`。
- 如果文件版本比程序认识的版本还新（用户降级了），以只读方式运行：可以使用，但不写回；并提示“设置由更新版本创建”。

### 8.2 从 Clash Verge Rev 迁移

首次启动（数据目录是新建的）时，如果检测到 CVR 的数据目录，就询问用户是否导入，可以选“以后再说”。设置页“高级”中也有“从 Clash Verge Rev 导入”的入口：检测到默认目录时直接确认，否则让用户选择目录（目录中要有 `verge.yaml` 或 `profiles.yaml`）。同一时间只进行一次导入；导入前先提交设置页中尚未保存的修改。

- **CVR 数据目录**：Linux 为 `~/.local/share/io.github.clash-verge-rev.clash-verge-rev`，Windows 为 `%APPDATA%\io.github.clash-verge-rev.clash-verge-rev`。
- **只读导入**：绝不修改 CVR 的目录。实现分两层：`cg-config::cvr` 只读取 CVR 的文件并算出导入计划，不写文件；`cg-core` 负责备份、写入和生效。
- **先备份**：把本应用会被改动的文件（`settings.yaml`、`clash-base.yaml`、`dns.yaml`、`profiles.yaml`、`profiles/`，以及上次导入生成的 `themes/clash-verge-rev.json`）复制到 `backups/cvr-import-<时间>/`。备份失败就不导入。
- **分开生效**：订阅、DNS、基础配置、主题、设置、内核、快捷键、图标各自生效，某一部分失败不影响其他部分，失败原因写进报告。

| CVR 文件 | 导入方式 |
| --- | --- |
| `profiles.yaml` + `profiles/*` | 按 uid 合并到本应用的订阅索引：uid 相同的项被替换（报告中列出），其余保留。文件名被本应用的其他项占用时改用默认文件名，仍然冲突就跳过。文件丢失或无法读取时：本应用已有同一项就保留本应用的，增强项导入为空白模板，远程订阅只导入条目（更新后才能使用），本地订阅不导入，都在报告中说明。导入后切换到 CVR 的当前订阅，失败时保留原来的订阅 |
| `verge.yaml` | 按映射表转换成 `AppSettings`，没有对应设置的键列入报告；`hotkeys` 中的 `"func,key"` 转换为本应用的动作名和按键写法，无法识别的条目列入报告。系统代理、TUN、开机自启的开关不导入，需要用户自己打开 |
| `verge.yaml` 的 `theme_setting` | `primary_color` 作为强调色（去掉透明度），`font_family` 取 CSS 字体列表中第一个不是通用字体族的字体。文字颜色（`primary_text`、`secondary_text`）和状态颜色（`info_color`、`error_color`、`warning_color`、`success_color`）生成 `themes/clash-verge-rev.json`（再次导入时覆盖）并在设置中选上：浅色主题“Clash Verge Rev Light”带全部颜色；CVR 的文字颜色是配浅色背景的，深色主题“Clash Verge Rev Dark”只带状态颜色，没有状态颜色时不生成。只认 `#rgb`、`#rrggbb` 这类十六进制颜色；`secondary_color`、`css_injection`、背景图等没有对应设置，和写法认不出的值一起以 `theme_setting.<键>` 列入报告。主题文件没写成时不换主题 |
| `config.yaml` | 去掉控制面字段（`external-controller*`、`secret`）和 `dns`、`hosts` 后合并进 `clash-base.yaml`；`tun` 只取参数，不取开关。外部控制器的地址和 secret 写入设置，CORS 来源只取 http(s) 网页来源并与本应用的取并集。CVR 默认的 secret `set-your-secret` 不导入 |
| `dns_config.yaml` | `dns`、`hosts` 写入 `dns.yaml`；`hosts` 不是映射时跳过并提示。`verge.yaml` 的 `profile_dns_settings` 转换为按订阅的确认指纹 |
| WebDAV 与自动备份 | 暂不导入（M5），已配置时在报告中提示。CVR 用其目录下 `.encryption_key` 中的 32 字节密钥，以 AES-256-GCM 加密 `webdav_url`、`webdav_username`、`webdav_password`；以后导入时解密，把密码存入 keyring |
| `icons/` | 复制，已有的同名文件不覆盖，单个文件不超过 4 MiB |

- 订阅 Merge 中旧式的 `prepend-rules`、`append-rules`、`prepend-proxies`、`append-proxies`、`prepend-proxy-groups`、`append-proxy-groups` 键，会移到该订阅对应的 Rules / Proxies / Groups 增强项（prepend 放最前，append 放最后，没有时新建）。全局 Merge 没有对应的增强项，旧式键原样保留，并在报告中提示。
- **端口**：CVR 仍在运行时，两者默认端口相同（都是 7897），会发生冲突。导入时检查端口：CVR 的端口被占用（本应用自己的内核占用的不算）而本应用原来的端口不同时，保留原来的端口；仍然被占用时提示。外部控制器的地址同样处理。
- 导入完成后显示一份报告：导入的订阅和增强项、被替换的项、设置数量、没有对应设置的键，以及需要注意的事项（备份位置、端口、跳过的开关等）。导入时窗口已关闭的，报告写进日志，只发一条通知。
