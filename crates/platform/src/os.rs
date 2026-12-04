//! 操作系统的名称和版本，显示在首页的系统信息里

/// 例如 `Ubuntu 24.04.1 LTS`、`Windows 11 Pro 23H2 (22631)`、`macOS 15.3.1 (24D70)`；读不到时退回 `linux` / `windows` / `macos`
pub fn name() -> String {
    detect().unwrap_or_else(|| std::env::consts::OS.to_owned())
}

#[cfg(target_os = "linux")]
fn detect() -> Option<String> {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| pretty_name(&text))
}

#[cfg(target_os = "macos")]
fn detect() -> Option<String> {
    crate::cmd::run::<&str>("sw_vers", &[]).ok().and_then(|text| macos_name(&text))
}

#[cfg(windows)]
fn detect() -> Option<String> {
    let key = crate::reg::Key::open_machine(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion").ok()??;
    let get = |name: &str| key.get_string(name).ok().flatten();
    windows_name(get("ProductName")?, get("DisplayVersion"), get("CurrentBuild"))
}

/// 解析 os-release：优先 `PRETTY_NAME`，其次 `NAME VERSION_ID`
#[cfg(any(target_os = "linux", test))]
fn pretty_name(text: &str) -> Option<String> {
    let value = |key: &str| {
        text.lines()
            .filter_map(|line| line.trim().split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.trim().trim_matches(['"', '\'']).to_owned())
            .filter(|v| !v.is_empty())
    };
    value("PRETTY_NAME").or_else(|| {
        let name = value("NAME")?;
        Some(match value("VERSION_ID") {
            Some(version) => format!("{name} {version}"),
            None => name,
        })
    })
}

/// Windows 11 的 ProductName 仍然写着 Windows 10，只能看内部版本号
#[cfg(any(windows, test))]
fn windows_name(product: String, display: Option<String>, build: Option<String>) -> Option<String> {
    let product = product.trim();
    if product.is_empty() {
        return None;
    }
    let number = build.as_deref().and_then(|b| b.trim().parse::<u32>().ok());
    let mut name = match number {
        Some(n) if n >= 22000 => product.replacen("Windows 10", "Windows 11", 1),
        _ => product.to_owned(),
    };
    if let Some(display) = display.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        name = format!("{name} {display}");
    }
    if let Some(n) = number {
        name = format!("{name} ({n})");
    }
    Some(name)
}

/// 解析 `sw_vers` 的输出，拼成 `macOS 15.3.1 (24D70)`
#[cfg(any(target_os = "macos", test))]
fn macos_name(text: &str) -> Option<String> {
    let value = |key: &str| {
        text.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let mut name = value("ProductName")?;
    if let Some(version) = value("ProductVersion") {
        name = format!("{name} {version}");
    }
    if let Some(build) = value("BuildVersion") {
        name = format!("{name} ({build})");
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sw_vers() {
        let text = "ProductName:\t\tmacOS\nProductVersion:\t\t15.3.1\nBuildVersion:\t\t24D70\n";
        assert_eq!(macos_name(text).as_deref(), Some("macOS 15.3.1 (24D70)"));
        assert_eq!(macos_name("ProductName: macOS\nProductVersion: 15.0\n").as_deref(), Some("macOS 15.0"));
        assert_eq!(macos_name("BuildVersion: 24D70\n"), None);
    }

    #[test]
    fn parses_os_release() {
        let text = "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
        assert_eq!(pretty_name(text).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(pretty_name("NAME='Arch Linux'\nID=arch\n").as_deref(), Some("Arch Linux"));
        assert_eq!(pretty_name("NAME=Debian\nVERSION_ID=12\nPRETTY_NAME=\"\"\n").as_deref(), Some("Debian 12"));
        assert_eq!(pretty_name("# comment\nID=foo\n"), None);
    }

    #[test]
    fn names_windows() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            windows_name("Windows 10 Pro".into(), s("23H2"), s("22631")).as_deref(),
            Some("Windows 11 Pro 23H2 (22631)")
        );
        assert_eq!(
            windows_name("Windows 10 Home".into(), s("22H2"), s("19045")).as_deref(),
            Some("Windows 10 Home 22H2 (19045)")
        );
        assert_eq!(
            windows_name("Windows Server 2022 Datacenter".into(), None, s("20348")).as_deref(),
            Some("Windows Server 2022 Datacenter (20348)")
        );
        assert_eq!(windows_name(" ".into(), None, None), None);
    }
}
