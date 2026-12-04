# 安装与卸载

## 系统要求

| 平台 | 要求 |
| --- | --- |
| Windows | Windows 10 1803 或更高版本（含 Windows 11），x64；显卡和驱动支持 Direct3D 11 |
| Linux | x86_64 或 aarch64，glibc 2.35 或更高（Debian 12、Ubuntu 22.04、Fedora 等较新的发行版）；X11 或 Wayland 桌面；显卡驱动支持 Vulkan 或 OpenGL |
| macOS | macOS 12.0 或更高版本，Apple Silicon (arm64) 或 Intel (x64) |

暂时没有 Windows arm64 版本。

## 下载

在 [GitHub 发布页](https://github.com/msojocs/clash-maid/releases) 下载。每个版本有这些文件（`<ver>` 是版本号）：

| 文件 | 用途 |
| --- | --- |
| `clash-maid_<ver>_x64-setup.exe` | Windows 安装程序 |
| `clash-maid_<ver>_x64-portable.zip` | Windows 便携版，解压即用 |
| `clash-maid_<ver>_amd64.deb`、`…_arm64.deb` | Debian、Ubuntu 及其衍生版 |
| `clash-maid-<ver>-1.x86_64.rpm`、`…aarch64.rpm` | Fedora、openSUSE 等 |
| `clash-maid_<ver>_x86_64.AppImage`、`…_aarch64.AppImage` | 大多数 Linux 发行版，不需要安装 |
| `clash-maid_<ver>_linux-x86_64.tar.gz`、`…_linux-aarch64.tar.gz` | 手工安装 |
| `clash-maid_<ver>_arm64.dmg`、`…_x64.dmg` | macOS 磁盘映像（Apple Silicon / Intel） |
| `SHA256SUMS` | 以上文件的 sha256 |

预发布版本（例如 `0.2.0-alpha.1`）的 deb 和 rpm 文件名中，版本号里的 `-` 显示为 `.`。

下载后可以核对 sha256：

```sh
# Linux：在下载目录中执行，只检查已经下载的文件
sha256sum -c SHA256SUMS --ignore-missing
```

```powershell
# Windows PowerShell：把输出与 SHA256SUMS 中对应的一行比较
Get-FileHash .\clash-maid_<ver>_x64-setup.exe -Algorithm SHA256
```

每个安装包都内置了 mihomo 内核，不需要另外下载。Geo 数据不随安装包分发，第一次启动内核前自动下载。

## Windows

### 安装程序

1. 运行 `clash-maid_<ver>_x64-setup.exe`。
2. 本项目没有代码签名，首次运行时 SmartScreen 可能提示“Windows 已保护你的电脑”。点击“更多信息”，确认应用名是安装程序的文件名后，点击“仍要运行”。
3. 选择为谁安装：
   - **仅为我安装**（默认）：安装到 `%LOCALAPPDATA%\Programs\clash-maid`，不需要管理员权限。
   - **为这台电脑的所有用户安装**：安装到 `C:\Program Files\clash-maid`。点击“下一步”后会弹出 UAC，需要管理员权限。
4. 选择是否创建桌面快捷方式和安装位置，然后安装。

**升级**：直接运行新版本的安装程序。程序正在运行时，安装程序会先让它退出；升级沿用原来的安装方式和位置，你删掉的桌面快捷方式不会再建回来。为所有用户安装的，升级时同样需要管理员权限。

**静默安装**：`clash-maid_<ver>_x64-setup.exe /S`，默认为当前用户安装。为所有用户安装时加上 `/ALLUSERS`，并在管理员权限的命令提示符中运行，否则安装程序以退出码 740 退出。要指定位置时，在最后加上 `/D=<目录>`（目录不加引号，必须是最后一个参数）。

TUN 模式需要的特权服务不在安装时安装，而是在应用中按需安装，见[使用指南](guide.md#tun-模式)。

### 便携版

把 zip 解压到一个当前用户可以写入的目录（不要放在 `C:\Program Files` 下），运行其中的 `clash-maid.exe`。订阅、设置和日志都保存在同一目录的 `data\` 中，整个目录可以直接拷到别的电脑上使用。

升级时退出程序，用新版本的文件覆盖旧文件，保留 `data\` 目录即可。

### 卸载

- **安装版**：在“设置 → 应用 → 已安装的应用”（或“控制面板 → 程序和功能”）中卸载 Clash Maid。为所有用户安装的，卸载需要管理员权限。
  - 卸载程序的组件页中有“删除订阅、设置和日志”，默认不勾选，数据保留在 `%APPDATA%\clash-maid`，以后重新安装可以继续使用。勾选时删除的只是你自己的数据，其他用户的不受影响。
  - 如果安装过 TUN 服务，会询问是否一并卸载，这一步需要管理员权限。选择不卸载时，以后可以以管理员身份运行 `C:\Program Files\clash-maid-service\clash-maid-service.exe uninstall` 卸载。
  - 静默卸载：`"%LOCALAPPDATA%\Programs\clash-maid\uninstall.exe" /S`，为所有用户安装的是 `"C:\Program Files\clash-maid\uninstall.exe" /S`（在管理员权限的命令提示符中运行）。静默卸载保留数据和 TUN 服务。
- **便携版**：如果安装过 TUN 服务，先在应用中卸载服务，然后退出程序并删除整个目录。

## Linux

### deb（Debian、Ubuntu）

```sh
sudo apt install ./clash-maid_<ver>_amd64.deb
```

### rpm（Fedora、openSUSE）

```sh
sudo dnf install ./clash-maid-<ver>-1.x86_64.rpm      # Fedora
sudo zypper install ./clash-maid-<ver>-1.x86_64.rpm   # openSUSE
```

rpm 需要 rpm 4.14 或更高版本。软件包同一个文件适用于各个发行版。

deb 和 rpm 都会安装 TUN 服务的程序和 systemd unit，但**不会启用**服务。需要 TUN 模式时在应用中安装服务，见[使用指南](guide.md#tun-模式)。

升级时用同样的命令安装新版本的软件包。

### AppImage

```sh
chmod +x clash-maid_<ver>_x86_64.AppImage
./clash-maid_<ver>_x86_64.AppImage
```

AppImage 需要 FUSE（`fusermount3` 或 `fusermount`，大多数桌面发行版已自带），但不需要旧的 libfuse2。没有 FUSE 的环境（例如某些容器）可以加上 `--appimage-extract-and-run` 运行。

要在应用菜单中显示 Clash Maid 并用它打开导入订阅的链接，在“设置 → 常规 → 桌面 → 集成到桌面”中点击“集成”。之后移动了 AppImage 文件也没关系，从新位置启动一次，菜单项会自动更新。

### tar.gz

解压到任意目录，运行其中的 `clash-maid/clash-maid`：

```sh
tar -xzf clash-maid_<ver>_linux-x86_64.tar.gz -C ~/.local/opt
~/.local/opt/clash-maid/clash-maid
```

在 `clash-maid` 程序旁边新建一个名为 `.portable` 的空文件，数据就会放在同一目录的 `data/` 中，而不是 `~/.local/share/clash-maid`。

和 AppImage 一样，可以在“设置 → 常规 → 桌面 → 集成到桌面”中把它加入应用菜单。

### 卸载

- deb：`sudo apt remove clash-maid`；rpm：`sudo dnf remove clash-maid` 或 `sudo zypper remove clash-maid`。卸载软件包时会一并卸载已经启用的 TUN 服务，升级时不会。
- AppImage 和 tar.gz：如果安装过 TUN 服务，先在应用中卸载服务；集成过桌面的，在“集成到桌面”中点击“移除”；然后删除文件。

卸载不会删除数据。不再需要时可以手工删除 `~/.local/share/clash-maid`。

## macOS

1. 打开对应架构的 `.dmg`（Apple Silicon 选 `arm64`，Intel 选 `x64`），把 `Clash Maid.app` 拖进“应用程序”。
2. 本项目仅使用 ad-hoc 签名，未经过 Apple 公证；首次打开若提示“已损坏”或“无法验证开发者”，可以在终端执行 `xattr -dr com.apple.quarantine "/Applications/Clash Maid.app"` 后再打开。
3. TUN 模式需要的特权服务通过 `launchd` 按需在应用中安装。

### 卸载

如果安装过 TUN 服务，先在应用中卸载服务（或以管理员身份运行 `/usr/local/lib/clash-maid-service/clash-maid-service uninstall`），关闭开机自启后删除 `/Applications/Clash Maid.app`。数据保留在 `~/Library/Application Support/clash-maid`。

## 数据位置

| 安装方式 | 位置 |
| --- | --- |
| Windows 安装版 | `%APPDATA%\clash-maid` |
| Linux（deb、rpm、AppImage、tar.gz） | `~/.local/share/clash-maid`（设置了 `XDG_DATA_HOME` 时为 `$XDG_DATA_HOME/clash-maid`） |
| macOS（dmg） | `~/Library/Application Support/clash-maid` |
| 便携模式（Windows 便携版，或程序旁有 `.portable` 的 tar.gz） | 程序所在目录的 `data/` |

目录中有订阅、设置、日志（`logs/`）和内核的工作目录，其中可能含有订阅链接和密钥，不要随意分享。需要反馈问题时，请使用应用导出的诊断包，见[常见问题](faq.md#反馈问题)。
