//! 供已校验域名的 HTTPS 图片与平台媒体使用。只有系统确实将目标交给本机
//! Fake-IP 隧道时才绑定该出口。不要把此规则放入通用公网地址判断。

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

fn in_pool(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, _, _])
}

/// 一个域名对应一个 IPv4 映射。混入其他地址时不猜测哪条结果可信。
pub(crate) fn destination(addrs: &[SocketAddr]) -> Option<Ipv4Addr> {
    let first = *addrs.first()?;
    let SocketAddr::V4(addr) = first else {
        return None;
    };
    (addr.port() == 443 && in_pool(*addr.ip()) && addrs.iter().all(|a| *a == first))
        .then_some(*addr.ip())
}

#[derive(PartialEq, Eq)]
pub(crate) struct Tunnel {
    source: Ipv4Addr,
    #[cfg(target_os = "macos")]
    interface: String,
}

impl Tunnel {
    pub(crate) fn bind(&self, client: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        #[cfg(target_os = "macos")]
        let client = client.interface(&self.interface);
        client.local_address(std::net::IpAddr::V4(self.source))
    }
}

pub(crate) fn tunnel(destination: Ipv4Addr) -> Option<Tunnel> {
    // UDP connect 只查询内核会选用的本地地址，不发送数据或探测包。
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((destination, 443)).ok()?;
    let SocketAddr::V4(local) = socket.local_addr().ok()? else {
        return None;
    };
    let source = *local.ip();
    if source == destination || !in_pool(source) {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some(Tunnel {
        source,
        interface: utun_for(source)?,
    });
    #[cfg(windows)]
    return windows_tunnel(destination).then_some(Tunnel { source });
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

#[cfg(target_os = "macos")]
fn utun_for(source: Ipv4Addr) -> Option<String> {
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs 成功后链表归本函数所有，复制接口名后统一释放。
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut current = list;
        let mut name = None;
        let flags = (libc::IFF_UP | libc::IFF_POINTOPOINT) as u32;
        while let Some(item) = current.as_ref() {
            current = item.ifa_next;
            if item.ifa_flags & flags != flags
                || item.ifa_name.is_null()
                || item.ifa_addr.is_null()
                || (*item.ifa_addr).sa_family as i32 != libc::AF_INET
            {
                continue;
            }
            let addr = &*item.ifa_addr.cast::<libc::sockaddr_in>();
            if addr.sin_addr.s_addr.to_ne_bytes() == source.octets() {
                let iface = std::ffi::CStr::from_ptr(item.ifa_name);
                if iface.to_bytes().starts_with(b"utun") {
                    name = iface.to_str().ok().map(str::to_owned);
                }
                break;
            }
        }
        libc::freeifaddrs(list);
        name
    }
}

#[cfg(windows)]
fn windows_tunnel(destination: Ipv4Addr) -> bool {
    use windows_sys::Win32::NetworkManagement::{
        IpHelper::{
            GetBestInterface, GetIfEntry2, IF_TYPE_PROP_VIRTUAL, IF_TYPE_TUNNEL, MIB_IF_ROW2,
        },
        Ndis::IfOperStatusUp,
    };
    let mut row = MIB_IF_ROW2::default();
    // SAFETY: 目标按网络字节序传入，两个输出参数均指向有效的本地存储。
    unsafe {
        GetBestInterface(
            u32::from_ne_bytes(destination.octets()),
            &mut row.InterfaceIndex,
        ) == 0
            && GetIfEntry2(&mut row) == 0
            && row.OperStatus == IfOperStatusUp
            && matches!(row.Type, IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_native_mapping_can_be_checked_for_a_tunnel() {
        let fake = "198.18.0.218:443".parse().unwrap();
        assert_eq!(
            destination(&[fake, fake]),
            Some(Ipv4Addr::new(198, 18, 0, 218))
        );
        assert!(destination(&["198.19.1.2:443".parse().unwrap()]).is_some());
        assert!(destination(&[]).is_none());
        for addr in [
            "127.0.0.1:443",
            "169.254.1.1:443",
            "192.168.0.2:443",
            "10.0.0.1:443",
            "198.17.255.255:443",
            "198.20.0.0:443",
            "198.18.0.218:80",
            "[::ffff:198.18.0.218]:443",
            "[::1]:443",
            "1.1.1.1:443",
        ] {
            let other = addr.parse().unwrap();
            assert!(destination(&[other]).is_none());
            assert!(destination(&[fake, other]).is_none());
            assert!(destination(&[other, fake]).is_none());
        }
        assert!(destination(&[fake, "198.18.0.219:443".parse().unwrap()]).is_none());
    }
}
