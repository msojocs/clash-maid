# 05 · 订阅与增强项

本章介绍 `cg-core::profiles`（ProfileService、UpdateScheduler）和 `cg-config::profile`（数据模型、下载、解析）。文件格式与 CVR 的 `profiles.yaml` 保持兼容，这样从 CVR 迁移时可以直接沿用订阅和增强项文件（按 uid 合并，见 [04-config.md](04-config.md#82-从-clash-verge-rev-迁移)），也方便用户回退到 CVR。

## 1. 概念

| itype | uid 前缀 | 文件 | 作用 |
| --- | --- | --- | --- |
| `remote` | `R` | `<uid>.yaml` | 远程订阅，可定时更新 |
| `local` | `L` | `<uid>.yaml` | 本地配置（导入的文件或新建的空白配置） |
| `merge` | `m` | `<uid>.yaml` | Merge 增强：YAML 深度合并 |
| `script` | `s` | `<uid>.js` | Script 增强：`main(config, profileName)` |
| `rules` | `r` | `<uid>.yaml` | 规则序列增强：`prepend` / `append` / `delete` |
| `proxies` | `p` | `<uid>.yaml` | 节点序列增强 |
| `groups` | `g` | `<uid>.yaml` | 代理组序列增强 |

- uid 由“前缀 + 11 位 nanoid”组成，与 CVR 的 `help::get_uid` 相同。
- **全局增强**：uid 固定为 `Merge` 和 `Script` 的两个项，对所有订阅生效，首次启动时自动创建。
- **订阅增强**：创建 remote 或 local 项时，同时创建 5 个配套的增强项（merge / script / rules / proxies / groups），并写入该订阅 `option` 的同名字段。这与 CVR 的 `ensure_companion_items` 一致。
- 增强管道的执行顺序见 [04-config.md](04-config.md#62-阶段)。

## 2. 数据模型

`profiles.yaml` 示例（字段与 CVR 相同）：

```yaml
current: RxXk3v9Qm2aZ
items:
  - uid: RxXk3v9Qm2aZ
    type: remote
    name: 我的机场
    file: RxXk3v9Qm2aZ.yaml
    url: https://example.com/sub?token=***
    home: https://example.com/user
    updated: 1764662400            # 秒级时间戳
    extra: { upload: 1073741824, download: 5368709120, total: 107374182400, expire: 1767196800 }
    selected:                      # 每个 Selector 组上次选择的节点
      - { name: 节点选择, now: 香港 01 }
    option:
      user_agent: null             # null 表示使用全局默认值
      with_proxy: false            # 通过系统代理下载
      self_proxy: false            # 通过本应用的内核下载
      update_interval: 1440        # 分钟；0 表示不自动更新
      timeout_seconds: 20
      danger_accept_invalid_certs: false
      allow_auto_update: true
      merge: mAbc..., script: sAbc..., rules: rAbc..., proxies: pAbc..., groups: gAbc...
  - { uid: Merge,  type: merge,  name: 全局扩展配置, file: Merge.yaml }
  - { uid: Script, type: script, name: 全局扩展脚本, file: Script.js }
```

```rust
pub struct Profiles { pub current: Option<Uid>, pub items: Vec<ProfileItem> }

pub struct ProfileItem {
    pub uid: Uid,
    #[serde(rename = "type")] pub kind: ProfileKind,
    pub name: String, pub desc: Option<String>, pub file: String,
    pub url: Option<Url>, pub home: Option<Url>,
    pub updated: Option<u64>,
    pub extra: Option<SubscriptionInfo>,
    pub selected: Vec<Selected>,
    pub option: ProfileOption,
    #[serde(flatten)] pub unknown: Mapping,   // 未识别的 CVR 字段原样保留
}
```

`profiles.yaml` 通过 `ConfigStore<Profiles>` 持久化（见 [04-config.md](04-config.md#4-configstore持久化与快照)），以 `watch<Arc<Profiles>>` 发布给 UI。订阅正文和增强项文件**不放进快照**，需要时由 ProfileService 按需读取。

### 2.1 节点选择的持久化

- 用户在 Selector 组中选择节点后，更新当前订阅的 `selected` 列表，写盘有 1 秒防抖。
- 内核启动后或重载之后，按这份记录恢复选择（见 [02-core.md](02-core.md#4-启动流程sidecar) 第 8 步）。如果记录的节点已不存在，就跳过，并且**不会删除这条记录**，因为订阅下次更新后这个节点可能会回来。
- 为什么不只依赖 mihomo 自身的 `profile.store-selected`：它存储在内核工作目录的 `cache.db` 里，而 Sidecar 和服务模式的工作目录不同，切换模式后选择就丢失了。两种机制同时开启，以应用自己的记录为准。

## 3. ProfileService

ProfileService 负责订阅的增删改查，接口一律返回 `CoreTask`：

| 操作 | 说明 |
| --- | --- |
| `import_url(url, opts)` | 下载 → 校验 → 新建 remote 项及其配套增强项。如果当前还没有订阅，就把它设为当前订阅 |
| `import_file(path)` / `create_local(name)` | 复制文件内容（不保留对原文件的引用），或者新建空白模板 |
| `update(uid, opts)` / `update_all()` | 重新下载。更新的是当前订阅时，还要重新生成运行时配置并应用 |
| `set_current(uid)` | 生成运行时配置并校验。失败则**不切换**，并报告错误（[04-config.md](04-config.md#65-产物校验与发布)） |
| `delete(uid)` | 同时删除配套增强项和文件。不能删除当前订阅，必须先切换到其他订阅 |
| `reorder(uids)` / `patch_meta(uid, patch)` | 调整排序；修改名称、描述、URL、选项等元数据 |
| `read_content(uid)` / `save_content(uid, text)` | 供编辑器使用。保存时先做 YAML 语法检查；如果是当前订阅的组成部分，还会执行一次完整的“生成 + 校验 + 应用”，失败则回滚文件 |

**并发控制**：每个 uid 有一把 `tokio::sync::Mutex`，保证同一订阅不会同时执行“更新”和“保存”。不同订阅之间可以并行。对 `profiles.yaml` 的写入由 `ConfigStore` 串行化。

## 4. 订阅下载

### 4.1 请求

- **客户端**：每种代理策略各一个 `reqwest::Client`（rustls），按需创建。开启 gzip/brotli 解压，最多跟随 10 次重定向，超时取 `option.timeout_seconds`（默认 20 秒）；连接 15 秒没有建立就换下一种策略，不等到整个请求超时。
- **User-Agent**：
  - 默认值为 `clash-master/v{版本} (mihomo; clash.meta)`。常见的机场面板通过 UA 中的 `clash`、`meta`、`mihomo` 等关键字决定返回什么格式，这个默认值能命中“Clash Meta”格式。
  - 也可以在设置中修改全局默认 UA，或者在单个订阅上覆盖。UI 提供几个常用预设，包括 `clash-verge/v2.x`，供只认 CVR UA 的服务使用。
- **下载策略与回退**：
  - 先使用用户设置的策略（直连、`self_proxy`，或者 `with_proxy`）。失败后按 `直连 → 内核代理 → 系统代理` 的顺序依次尝试，跳过已经试过的策略和当前不可用的策略（例如内核没有运行时跳过内核代理）。
  - 下次更新时优先使用上次成功的策略，这个信息记在运行期状态里，不会改写用户的选项。
  - 成功的通知中会说明用的是哪种策略。
  - 以上与 CVR 的 `try_strategies` 基本一致。
- **证书**：`danger_accept_invalid_certs` 开启时跳过证书校验。UI 上会用醒目的方式标出，并在下载日志中警告。
- **体积**：流式读取，正文超过 32 MiB 时中止，防止误填的 URL 指向大文件、把内存撑满。

### 4.2 响应解析

| 响应头 | 处理 |
| --- | --- |
| `subscription-userinfo`（以及任何以它结尾的头，例如 `x-subscription-userinfo`） | 解析 `upload=…; download=…; total=…; expire=…`，写入 `extra`；缺少的字段记为 0 |
| `content-disposition` | 先取 `filename*=UTF-8''…`（需要百分号解码），没有再取 `filename=`。只有在用户没有填写名称时，才用它作为订阅名 |
| `profile-update-interval` | 单位是小时，换算成分钟。只有在用户没有设置更新间隔时才采用 |
| `profile-web-page-url` | 只接受 http 和 https 链接，写入 `home`，供“打开订阅官网”使用 |

正文处理：

1. 去掉 UTF-8 BOM，然后解析成 YAML Mapping。
2. 必须包含 `proxies` 或 `proxy-providers`，否则报错“订阅内容不是有效的 Clash 配置”。
3. 如果正文看起来是 base64 编码的分享链接列表（通用订阅格式），就给出明确提示：在订阅地址后追加 `flag=clash`，或者更换 UA。自动转换这种格式列在 P2，会复用 §7.3 的分享链接解析器。
4. 写入 `profiles/<uid>.yaml`（原子写入），同时把上一个版本保留为 `<uid>.yaml.prev`。如果更新的是当前订阅，而新版本应用失败，就用 `.prev` 回滚，内核继续运行旧配置，订阅卡片显示“更新后的配置无效”以及详细错误。

**日志脱敏**：订阅 URL 写进日志前，查询参数和路径中类似 token 的片段都替换成 `***`（对应 CVR 的 `mask_url`）。

## 5. 定时更新（UpdateScheduler）

- 使用 `tokio_util::time::DelayQueue`。每个订阅的下次更新时间为 `updated + update_interval`；如果已经过期，就立即触发。这与 CVR 的 `Timer` 语义相同。
- 只有满足以下全部条件的订阅才会被调度：`kind == remote`、`allow_auto_update == true`、`update_interval > 0`。
- **启动时**：等内核进入 Running 后再延迟 10 秒才开始调度，这样“内核代理”这一回退策略在启动时也可用。到期的任务最多同时执行 2 个，避免启动时把网络挤满。
- **失败重试**：失败后按 1、5、15 分钟退避重试，最多 3 次。之后等到下一个正常周期，同时更新订阅卡片的“上次失败”状态。
- **重新调度**：订阅的增删改、间隔变化，以及 `Effects::SCHEDULER`，都会触发重新调度。调度器是一个独立的 actor，通过命令通道接收这些变更。
- **通知**：更新失败时，有窗口就在应用内提示，没有窗口就发系统通知。成功的情况只在更新的是当前订阅时提示一次。
- 同一个调度器还负责另外两类定时任务：
  - 自动测速：`latency.auto_detect`，间隔以分钟为单位；
  - 定时备份：`backup.schedule`，间隔以小时为单位。

  这样只有一套时间轮。

Proxy Provider 和 Rule Provider 由 mihomo 根据各自的 `interval` 自行更新，客户端只负责展示，并提供“立即更新”和“健康检查”入口（[02-core.md](02-core.md#82-接口)）。

## 6. 导入入口

| 入口 | 行为 |
| --- | --- |
| 订阅页的 URL 输入框 | 粘贴后回车导入。提供“从剪贴板粘贴”按钮，但**不会在后台自动读取剪贴板** |
| 文件 | 通过 GPUI 的 `prompt_for_paths` 打开文件对话框（可多选），也可以把 `.yaml` / `.yml` 文件拖到窗口上（GPUI 的 `on_drop::<ExternalPaths>`）。都作为 local 项导入 |
| deep link | `clash://install-config?url=<编码后的 URL>&name=<名称>`，以及等价的 `clash-master://install-config?...` |
| 托盘 / 主页 | “更新当前订阅”“更新全部订阅” |

**deep link 的处理流程：**

1. 链接通过 URL scheme 注册（见 [07-platform.md](07-platform.md)）启动本程序，再经单实例通道转发给主实例。
2. 解析参数。`url` 必须是 http 或 https 链接；兼容 CVR 对重复编码的 URL 的处理（`decode_subscription_url`）。
3. **一定先弹窗确认**：对话框中显示订阅来源的域名（用醒目字体）和名称，提供“导入”“导入并使用”“取消”三个按钮。如果窗口当前不存在，就先创建窗口。这样做是为了防止网页通过 deep link 悄悄塞入恶意订阅，CVR 是直接导入的。
4. 导入失败时，在应用内提示错误原因。

## 7. 编辑器

### 7.1 文本编辑

订阅卡片的菜单可以编辑订阅文件和它绑定的各个增强项，全局 Merge / Script 卡片点击即编辑。编辑器是一个随窗口高度伸缩的大对话框，标题是“类型 · 所属订阅”，顶部提示这个文件在增强链中的作用。

- **保存**：保存就是 `save_content`，失败时对话框保持打开并显示错误。
  - 非脚本文件先检查 YAML 语法。
  - 文件属于当前订阅的增强链（包括全局 Merge / Script）时，先用新内容生成、校验并下发，全部通过后才写入文件；否则直接写入。
  - 脚本出错不会导致保存失败：增强链会跳过出错的项并记一条错误日志。所以保存后会读取新配置中这一项的日志，有警告或错误就一并提示。
- **日志**：全局卡片和当前订阅卡片在有增强日志时显示日志按钮，图标颜色取最严重的级别，点开后按增强项分段列出。
- **YAML**：使用 GPUI Kit 的 `Editor`，加载 `tree-sitter-yaml`，支持语法高亮、折叠、搜索替换和行号。
  - 诊断分两级：输入时用 `serde_yaml_ng` 做语法检查（实时，标出行列）；保存时执行完整的“生成 + 校验”，把 mihomo `-t` 输出中的错误显示在问题面板中。
  - 大文件（超过 1 MiB）默认只读打开，需要点击“仍要编辑”才能修改。原因是订阅中可能有数万条规则，编辑器性能需要实测，见 [08-roadmap.md](08-roadmap.md)。
- **JS**：使用 `tree-sitter-javascript` 高亮。
  - “试运行”按钮：用当前订阅生成的、执行到该脚本之前的中间配置作为输入，运行脚本。结果展示 console 输出、报错，以及前后配置的差异（以顶层键为单位）。
    - 运行的是编辑框里尚未保存的代码，不写文件，也不下发配置。
    - 订阅自己的扩展脚本，用它所属的订阅作为输入，即使这个订阅不是当前订阅；全局扩展脚本用当前订阅。
    - 差异逐个列出新增、删除和修改的顶层键。列表和映射显示前后的项数，以及增、删、改的个数；列表元素按值计数，只调换顺序时标为“仅顺序变化”。
    - 修改了由设置决定的字段（端口、`mode` 等）时，在 console 输出后面加一条警告：实际生成时这些修改会被改回。
    - 脚本返回的配置可以只读查看。
- **补全**：利用 GPUI Kit 编辑器的 LSP trait（`CompletionProvider` 等），实现 mihomo 配置键的补全和悬停文档。补全数据来自一份手工维护的 schema JSON，列为 P2（M5）。

### 7.2 可视化编辑

对应 CVR 的 `rules-editor-viewer`、`proxies-editor-viewer`、`groups-editor-viewer`：

订阅菜单中的规则、节点和代理组增强项打开可视化编辑，分为“前置 / 原有 / 后置”三个区域：

- **原有条目**来自所属订阅文件（`rules`、`proxies` 或 `proxy-groups`），可以标记为删除或恢复，对应 `delete` 列表。
  - 规则：标记删除时写入这条规则；恢复时去掉 `delete` 中所有与它相同的条目（比较时忽略各段两端的空白）。
  - 节点和代理组：`delete` 中写名字，比较时也认整个条目的写法（取其中的 `name`）。
  - `delete` 中匹配不到原有条目的内容原样保留。
- **前置和后置**可以新增、修改、移除，也可以拖动排序，包括在两个区域之间拖动。
  - 新增到前置的放在最前，新增到后置的放在最后；一次添加多个时保持原来的顺序。
  - 修改时把条目填回表单，认不出的条目只能编辑文本。
- 列表虚拟化，可以按类型、内容和目标（节点按地址，代理组按成员）搜索。

- **规则**：
  - **表单**：类型、payload、目标，以及 `no-resolve`（只在 IP 类、`GEOIP`、`RULE-SET` 中显示）。
    - 类型下拉框可以搜索，内容为 mihomo 的规则类型：`DOMAIN*`、`GEOSITE`、`GEOIP`、`IP-CIDR*`、`IP-SUFFIX`、`IP-ASN`、`SRC-*`、`DST-PORT`、`IN-*`、`PROCESS-*`、`UID`、`NETWORK`、`DSCP`、`RULE-SET`、`AND`/`OR`/`NOT`、`SUB-RULE`、`MATCH`。类型表和校验在 `cg-config::rule`。
    - payload 按类型校验：CIDR 的地址和前缀长度、AS 号、`/` 分隔的端口或范围、DSCP 的取值、`tcp`/`udp`、逻辑规则的括号配对，其余只检查非空和不含逗号。更细的检查交给内核。
    - `RULE-SET` 的 payload 从 rule-provider 中选。
    - 目标从代理组、节点和内置策略中选，`SUB-RULE` 则从子规则中选。名字取自所属订阅生成的配置（不校验、不下发），所以包含 Merge、Script 等增强项加入的组。修改的规则指向配置中不存在的名字时，放在“不在配置中”一组里，保留原值。
    - 在 payload 中按回车等于“添加到前置”，修改时等于“更新”。
- **节点**：
  - 列表每行显示类型、名字和 `server:port`。
  - **表单**是一个多行编辑框。第一个非空行是分享链接时，每行解析一条（§7.3），出错时指出第几行；否则按 YAML 解析，可以是一个节点、节点的列表，或者带 `proxies` 列表的配置片段（例如从别的配置中复制来的）。每个节点必须有 `name` 和 `type`，其余字段交给内核校验。
  - 修改时填入节点的 YAML，只能写一个节点。
  - 新增的节点不能与其他新增的节点重名。与原有节点同名的，按增强的语义替换原节点：原有区域中这一行标为“已替换”，标题中计数。
  - 增强时新节点还会加入第一个 `select` 组，被删除的节点会从各组中去掉（[04-config.md](04-config.md#62-阶段)），提示中会说明。
- **代理组**：
  - 列表每行显示类型、组名和成员（`use` 的集合、为 true 的 `include-all*` 也列出）。
  - **表单**：
    - 第一行：类型（`select`、`url-test`、`fallback`、`load-balance`、`relay`）、组名、`icon`、`hidden`。
    - 第二行：成员和 proxy-provider 两个可搜索的多选框，以及 `filter`、`exclude-filter`。
    - 成员可选代理组、节点、内置策略，以及在这里添加的组；名字的来源与规则的目标相同，不在配置中的成员保留在“不在配置中”一组。选中的成员和集合以标签显示在下方，可以逐个移除，成员可以拖动排序（即 `proxies` 的顺序）。
    - 只有 `url-test`、`fallback`、`load-balance` 显示测速字段：`url`、`interval`（秒）、`lazy`，`url-test` 另有 `tolerance`（毫秒），`load-balance` 另有 `strategy`。
  - **写回**：
    - 修改时从原条目出发，只改表单中的字段，其余键（包括当前类型不显示的字段和 `include-all*`）保持原位置和原值。
    - 空的字段去掉；`lazy` 只在取消勾选时写 `false`，`hidden` 只在勾选时写 `true`。
    - 类型、`strategy` 认不出，或 `proxies`、`use` 不是名字列表的条目只能编辑文本。
  - **校验**：组名必填，不能是内置策略，不能包含自己；至少有一个成员或 proxy-provider（原条目有 `include-all*` 时除外）；`url` 以 `http://` 或 `https://` 开头；`interval`、`tolerance` 为整数。在输入框中按回车等于“添加到前置”，修改时等于“更新”。
  - 新增的组不能与其他新增的组重名。与原有组同名的替换原组，原有区域中标为“已替换”；被删除的组会从其他组的成员中去掉，提示中会说明。
- **保存与文本编辑**：
  - 保存时按 `prepend`、`append`、`delete` 的顺序写回，文件中的其他键原样保留，注释不保留。保存流程与文本编辑相同（§7.1），失败时对话框保持打开。没有修改时保存直接关闭。
  - “编辑文本”换成文本编辑器，并带上尚未保存的修改；没有修改时打开原文件，注释还在。
  - 文件不是这种格式（例如 `prepend` 不是列表）时，提示原因并直接打开文本编辑。

可视化编辑器的结果始终写回对应的 rules / proxies / groups 增强项文件，格式与 CVR 相同，两边可以互相打开。

### 7.3 分享链接解析

在 `cg-config::share_uri` 中实现，依据各协议的分享链接格式和 mihomo 的节点字段文档自行编写。支持 `ss`、`ssr`、`vmess`、`vless`、`trojan`、`hysteria`、`hysteria2`（`hy2`）、`tuic`、`wireguard`（`wg`）、`anytls`、`socks5`（`socks`）、`http(s)`，输出 mihomo 的 proxy Mapping。测试用例同样自行编写（[08-roadmap.md](08-roadmap.md#21-单元测试)）。

- `parse` 解析一条，`parse_lines` 每行一条；`is_link` 用来区分粘贴的是链接还是 YAML。
- 字段顺序固定为 `name`、`type`、`server`、`port`，然后是各协议的字段。没有名字时用 `地址:端口`。
- 参数值做百分号解码，但不把 `+` 当作空格，因为密码和密钥中常有 `+`。base64 接受标准和 URL 安全两种字母表，填充可有可无。
- 各协议的要点：
  - `ss`：方法和密码可以是 base64 或明文（2022 系列常用明文），也支持整体 base64 的旧格式；`plugin` 参数转换为 obfs、v2ray-plugin、shadow-tls 的 `plugin-opts`。
  - `vmess`：常见的是 base64 的 JSON，字段可能是字符串也可能是数字；也支持与 vless 相同的 URL 写法。开启 TLS 而没有写 `sni` 时，用伪装域名作为 `servername`。
  - `vless` / `trojan` / `vmess`：传输层支持 ws、httpupgrade、h2（xray 的 `type=http`）、grpc，以及 tcp 的 http 伪装；`pbk`、`sid` 转换为 `reality-opts`。
  - `hysteria2`：端口可以是 `443,20000-30000` 这样的范围，写入 `ports`；省略端口时为 443。
  - `tuic`：`uuid:password` 是 v5，只有一段时作为 v4 的 `token`。
  - `wireguard`：`address` 中的 IPv4 和 IPv6 去掉前缀长度后分别写入 `ip`、`ipv6`；`reserved` 都是数字时写成列表。
- 不认识的参数忽略。字段取值是否合法交给内核校验；mihomo 不支持的传输层原样写入，由内核报错。

## 8. 订阅卡片展示

- **流量**：`已用 = upload + download`，与 `total` 一起显示为进度条。用量超过 80% 时变为警告色，超过 95% 时变为错误色。
- **到期时间**：`expire` 为 0 表示不限期。距离到期不足 7 天时显示警告色。
- **更新时间**：`updated` 显示为相对时间，例如“3 小时前”，鼠标悬停时显示绝对时间。更新中显示进度指示器，可以取消。
- **操作**：点击卡片即使用。卡片上有日志（仅当前订阅）、更新（仅远程订阅）、删除三个按钮，以及“⋮”菜单：编辑信息、编辑文件、各增强项、用系统程序打开文件。
- **右键菜单**（键盘上是 Shift+F10）：使用、编辑信息、编辑文件、在文件管理器中显示；远程订阅还有更新、经内核代理更新（内核运行时可用，只这一次先用内核代理下载）、复制链接；`home` 是 http(s) 网址时有“打开订阅官网”；最后是删除。当前订阅不能删除，更新中的订阅不能再次更新或删除。
- **编辑信息**：名称和描述；远程订阅还可以改订阅链接、更新间隔（分钟，0 表示不定时更新，留空则下次更新时采用响应头给出的间隔，§4.2）、下载超时、User-Agent（留空用默认值）、优先的下载方式（直连 / 经内核代理 / 经系统代理，失败时依次尝试其余方式，§4.1）、自动更新、跳过证书校验（附风险说明）。只保存改过的字段；语义没变的开关保持文件中原来的写法（包括没写），便于与 CVR 互相导入。
- **排序**：订阅卡片可以拖到另一张卡片上，放到它的位置；顺序写回 `profiles.yaml` 的 `items`。
