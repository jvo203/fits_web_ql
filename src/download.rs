//! restrictions for downloading FITS files from user-supplied URLs

use curl::easy::Easy;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::raw::{c_int, c_long};
use std::sync::atomic::{AtomicBool, Ordering};

/// the maximum number of 2880-byte FITS header blocks accepted from a user-supplied URL
pub const MAX_HEADER_BLOCKS: i32 = 10_000;

/// set by the "--allow-private-urls" command-line option
pub static ALLOW_PRIVATE_URLS: AtomicBool = AtomicBool::new(false);

/// a cheap early check; the real enforcement takes place inside libcurl (see restrict_transfer)
pub fn is_http_url(url: &str) -> bool {
    let has_scheme = |scheme: &str| {
        url.get(..scheme.len())
            .is_some_and(|x| x.eq_ignore_ascii_case(scheme))
    };

    (has_scheme("http://") || has_scheme("https://")) && !url.chars().any(|c| c.is_control())
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();

    !(a == 0
        || a >= 224 // multicast, reserved, broadcast
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local() // includes cloud metadata services
        || ip.is_documentation()
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| Ipv4Addr::from(((hi as u32) << 16) | lo as u32);

    if let Some(ip) = ip.to_ipv4_mapped() {
        return is_public_ipv4(ip);
    }

    // NAT64
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_ipv4(embedded(s[6], s[7]));
    }

    // 6to4
    if s[0] == 0x2002 {
        return is_public_ipv4(embedded(s[1], s[2]));
    }

    // global unicast only, without Teredo and documentation addresses
    (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0xdb8))
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

unsafe fn peer_ip(address: *const curl_sys::curl_sockaddr) -> Option<IpAddr> {
    unsafe {
        let len = (*address).addrlen as usize;
        let addr = std::ptr::addr_of!((*address).addr);

        match (*address).family {
            libc::AF_INET if len >= std::mem::size_of::<libc::sockaddr_in>() => {
                let addr = std::ptr::read_unaligned(addr as *const libc::sockaddr_in);
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                    addr.sin_addr.s_addr,
                ))))
            }
            libc::AF_INET6 if len >= std::mem::size_of::<libc::sockaddr_in6>() => {
                let addr = std::ptr::read_unaligned(addr as *const libc::sockaddr_in6);
                Some(IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

/// called by libcurl for every connection (including redirects) with an already resolved address,
/// hence neither redirects nor DNS tricks can get around the check
extern "C" fn open_public_socket(
    _data: *mut c_void,
    _purpose: curl_sys::curlsocktype,
    address: *mut curl_sys::curl_sockaddr,
) -> curl_sys::curl_socket_t {
    unsafe {
        match peer_ip(address) {
            Some(ip) if is_public_ip(ip) => {}
            ip => {
                println!("refusing to connect to a non-public address: {:?}", ip);
                return curl_sys::CURL_SOCKET_BAD;
            }
        }

        let fd = libc::socket(
            (*address).family,
            (*address).socktype,
            (*address).protocol,
        );

        if fd >= 0 {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        fd
    }
}

/// allow only HTTP(S), also after redirects, and only public addresses unless told otherwise
pub fn restrict_transfer(easy: &Easy) -> Result<(), curl::Error> {
    let check = |code: curl_sys::CURLcode| match code {
        curl_sys::CURLE_OK => Ok(()),
        code => Err(curl::Error::new(code)),
    };

    let protocols = (curl_sys::CURLPROTO_HTTP | curl_sys::CURLPROTO_HTTPS) as c_int as c_long;

    unsafe {
        check(curl_sys::curl_easy_setopt(
            easy.raw(),
            curl_sys::CURLOPT_PROTOCOLS,
            protocols,
        ))?;

        check(curl_sys::curl_easy_setopt(
            easy.raw(),
            curl_sys::CURLOPT_REDIR_PROTOCOLS,
            protocols,
        ))?;

        if !ALLOW_PRIVATE_URLS.load(Ordering::Relaxed) {
            let callback: curl_sys::curl_opensocket_callback = open_public_socket;

            check(curl_sys::curl_easy_setopt(
                easy.raw(),
                curl_sys::CURLOPT_OPENSOCKETFUNCTION,
                callback,
            ))?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_http_urls() {
        assert!(is_http_url("http://example.org/a.fits"));
        assert!(is_http_url("HTTPS://example.org/a.fits"));

        for url in [
            "",
            "file:///etc/passwd",
            "ftp://example.org/a.fits",
            "gopher://example.org",
            "example.org/a.fits",
            " http://example.org",
            "http://example.org/\0",
            "http://example.org/\r\nX: y",
        ] {
            assert!(!is_http_url(url), "{:?}", url);
        }
    }

    #[test]
    fn recognises_public_addresses() {
        for ip in ["8.8.8.8", "133.40.1.1", "2001:4860:4860::8888", "64:ff9b::808:808"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{}", ip);
        }

        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{}", ip);
        }
    }
}
