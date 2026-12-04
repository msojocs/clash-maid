//! 本机网卡的地址：允许局域网连接时显示在设置页，方便其他设备填写；TUN 的排除地址也用它所在的网段

use std::net::Ipv4Addr;

/// 已启用的网卡上可以给局域网设备用的 IPv4 地址，去掉回环、链路本地、容器网桥和 TUN 常用的 198.18.0.0/15
pub fn lan_ipv4() -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = lan_interfaces().into_iter().map(|(ip, _)| ip).collect();
    addrs.sort();
    addrs.dedup();
    addrs
}

/// 这些地址所在的网段，写成 `a.b.c.d/n`
pub fn lan_ipv4_networks() -> Vec<String> {
    let mut networks: Vec<(Ipv4Addr, u8)> =
        lan_interfaces().into_iter().map(|(ip, prefix)| (network(ip, prefix), prefix)).collect();
    networks.sort();
    networks.dedup();
    networks.into_iter().map(|(ip, prefix)| format!("{ip}/{prefix}")).collect()
}

fn lan_interfaces() -> Vec<(Ipv4Addr, u8)> {
    match interface_ipv4() {
        Ok(mut addrs) => {
            addrs.retain(|(ip, _)| usable(*ip));
            addrs
        }
        Err(e) => {
            tracing::debug!("cannot list network interfaces: {e}");
            Vec::new()
        }
    }
}

fn network(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix.min(32))).unwrap_or(0);
    Ipv4Addr::from(u32::from(ip) & mask)
}

fn usable(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let benchmark = a == 198 && (b & 0xfe) == 18;
    !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || benchmark)
}

/// 容器、虚拟机或系统内部通道的网卡，只有本机能访问
#[cfg(unix)]
const HOST_ONLY_PREFIXES: [&str; 7] = ["docker", "br-", "veth", "virbr", "utun", "awdl", "llw"];

/// 地址和前缀长度
#[cfg(unix)]
fn interface_ipv4() -> std::io::Result<Vec<(Ipv4Addr, u8)>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: 成功时 list 指向一条链表，用完由 freeifaddrs 释放
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addrs = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: 链表在 freeifaddrs 之前一直有效
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;
        let up = entry.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
        if !up || entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
            continue;
        }
        // SAFETY: ifa_name 是以 NUL 结尾的网卡名
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }.to_string_lossy();
        if HOST_ONLY_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
            continue;
        }
        // SAFETY: ifa_addr 非空；族为 AF_INET 时就是 sockaddr_in
        unsafe {
            if i32::from((*entry.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let sin = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
            // 掩码和地址同族；没有掩码时当作单个地址
            let prefix = if entry.ifa_netmask.is_null() {
                32
            } else {
                (*entry.ifa_netmask.cast::<libc::sockaddr_in>()).sin_addr.s_addr.count_ones() as u8
            };
            addrs.push((Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()), prefix));
        }
    }
    // SAFETY: list 来自 getifaddrs
    unsafe { libc::freeifaddrs(list) };
    Ok(addrs)
}

#[cfg(windows)]
fn interface_ipv4() -> std::io::Result<Vec<(Ipv4Addr, u8)>> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let flags =
        GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size: u32 = 16 * 1024;
    // 网卡在两次调用之间可能变多，所以重试几次
    for _ in 0..4 {
        // u64 保证结构体需要的 8 字节对齐
        let mut buf = vec![0u64; size.div_ceil(8) as usize];
        let head = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: 缓冲区大小由 size 给出，函数在空间不足时只更新 size
        let ret = unsafe { GetAdaptersAddresses(u32::from(AF_INET), flags, std::ptr::null(), head, &mut size) };
        if ret == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if ret != NO_ERROR {
            return Err(std::io::Error::from_raw_os_error(ret as i32));
        }
        let mut addrs = Vec::new();
        let mut adapter = head;
        while !adapter.is_null() {
            // SAFETY: 链表都在 buf 里，buf 在此期间有效
            let a = unsafe { &*adapter };
            adapter = a.Next;
            if a.OperStatus != IfOperStatusUp || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let mut unicast = a.FirstUnicastAddress;
            while !unicast.is_null() {
                // SAFETY: 同上
                let u = unsafe { &*unicast };
                unicast = u.Next;
                let sa = u.Address.lpSockaddr;
                // SAFETY: lpSockaddr 非空；族为 AF_INET 时就是 SOCKADDR_IN
                unsafe {
                    if sa.is_null() || (*sa).sa_family != AF_INET {
                        continue;
                    }
                    let sin = &*sa.cast::<SOCKADDR_IN>();
                    addrs.push((Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes()), u.OnLinkPrefixLength));
                }
            }
        }
        return Ok(addrs);
    }
    Err(std::io::Error::from_raw_os_error(ERROR_BUFFER_OVERFLOW as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_addresses() {
        assert!(usable(Ipv4Addr::new(192, 168, 1, 5)));
        assert!(usable(Ipv4Addr::new(10, 0, 0, 2)));
        assert!(!usable(Ipv4Addr::LOCALHOST));
        assert!(!usable(Ipv4Addr::new(169, 254, 3, 4)));
        assert!(!usable(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!usable(Ipv4Addr::new(198, 19, 255, 1)));
        assert!(usable(Ipv4Addr::new(198, 20, 0, 1)));
    }

    #[test]
    fn networks() {
        assert_eq!(network(Ipv4Addr::new(192, 168, 1, 5), 24), Ipv4Addr::new(192, 168, 1, 0));
        assert_eq!(network(Ipv4Addr::new(10, 20, 30, 40), 12), Ipv4Addr::new(10, 16, 0, 0));
        assert_eq!(network(Ipv4Addr::new(10, 20, 30, 40), 32), Ipv4Addr::new(10, 20, 30, 40));
        assert_eq!(network(Ipv4Addr::new(10, 20, 30, 40), 0), Ipv4Addr::UNSPECIFIED);
    }

    #[test]
    fn lists_interfaces() {
        // 过滤后的结果取决于机器；Unix 上至少能读到回环网卡，Windows 上读取时就跳过了回环网卡
        let all = interface_ipv4().unwrap();
        assert_eq!(all.contains(&(Ipv4Addr::LOCALHOST, 8)), cfg!(unix), "{all:?}");
        assert!(lan_ipv4().iter().all(|ip| usable(*ip)));
        for net in lan_ipv4_networks() {
            let (ip, prefix) = net.split_once('/').unwrap();
            let (ip, prefix): (Ipv4Addr, u8) = (ip.parse().unwrap(), prefix.parse().unwrap());
            assert_eq!(network(ip, prefix), ip);
        }
    }
}
