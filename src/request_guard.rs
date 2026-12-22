//! Protects the local edition, which can browse the whole filesystem, from malicious websites
//! opened in the same web browser:
//! - Host: a website can point its own domain name at 127.0.0.1 (DNS rebinding)
//! - Origin: browsers let any website open WebSocket connections to localhost

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::header::{HOST, HeaderMap, HeaderName, ORIGIN};
use actix_web::middleware::Next;
use actix_web::{Error, web};
use std::net::{IpAddr, Ipv6Addr};

/// host names (lower-case, without a port) accepted besides localhost and plain IP addresses
#[derive(Clone, Default)]
pub struct AllowedHosts {
    /// names of this computer
    own: Vec<String>,
    /// names given with --allow-host; also accepted as an Origin behind a reverse proxy
    extra: Vec<String>,
}

/// strips the port, IPv6 brackets are retained
fn host_name(authority: &str) -> String {
    let name = match authority.rfind(':') {
        Some(pos) if !authority[pos..].contains(']') => &authority[..pos],
        _ => authority,
    };

    name.trim_end_matches('.').to_ascii_lowercase()
}

fn is_ip_address(name: &str) -> bool {
    match name.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        Some(ip) => ip.parse::<Ipv6Addr>().is_ok(),
        None => name.parse::<IpAddr>().is_ok(),
    }
}

fn system_host_name() -> Option<String> {
    let mut buffer = [0u8; 256];

    let ret =
        unsafe { libc::gethostname(buffer.as_mut_ptr() as *mut libc::c_char, buffer.len() - 1) };

    if ret != 0 {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0)?;
    std::str::from_utf8(&buffer[..len]).ok().map(host_name)
}

impl AllowedHosts {
    /// interface: the --interface option
    pub fn new(interface: &str) -> AllowedHosts {
        let mut own = vec![host_name(interface)];

        if let Some(name) = system_host_name() {
            // "name", "name.local" (mDNS) and a fully-qualified name, if there is any
            let short = name.split('.').next().unwrap_or("").to_string();
            own.push(format!("{}.local", short));
            own.push(short);
            own.push(name);
        }

        own.retain(|name| !name.is_empty() && name != ".local");

        AllowedHosts { own, extra: vec![] }
    }

    pub fn allow(&mut self, host: &str) {
        self.extra.push(host_name(host));
    }

    fn is_host_allowed(&self, host: &str) -> bool {
        let name = host_name(host);

        name == "localhost"
            || name.ends_with(".localhost")
            || is_ip_address(&name) // DNS rebinding needs a domain name
            || self.own.contains(&name)
            || self.extra.contains(&name)
    }

    /// the page has to come from this very server
    fn is_origin_allowed(&self, origin: &str, host: Option<&str>) -> bool {
        let Some((_, authority)) = origin.split_once("://") else {
            return false; // i.e. "null"
        };

        host.is_some_and(|host| host.eq_ignore_ascii_case(authority))
            || self.extra.contains(&host_name(authority))
    }

    fn check(&self, headers: &HeaderMap) -> Result<(), &'static str> {
        // more than one value or invalid characters: never sent by web browsers
        let get = |name: HeaderName| {
            let mut values = headers.get_all(name);

            match (values.next(), values.next()) {
                (None, _) => Ok(None),
                (Some(value), None) => value.to_str().map(Some).map_err(|_| "invalid header"),
                _ => Err("duplicate header"),
            }
        };

        let host = get(HOST)?;
        let origin = get(ORIGIN)?;

        if host.is_some_and(|host| !self.is_host_allowed(host)) {
            return Err(
                "unknown host name; if it belongs to this server restart it with --allow-host <name>",
            );
        }

        if origin.is_some_and(|origin| !self.is_origin_allowed(origin, host)) {
            return Err("cross-origin requests are not allowed");
        }

        Ok(())
    }
}

pub async fn check_request(
    allowed: web::Data<AllowedHosts>,
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, Error> {
    // The JVO server is public and has neither a directory browser nor user accounts:
    // there is nothing to gain from a victim's web browser. A reverse proxy may rewrite the Host.
    if cfg!(not(feature = "jvo")) {
        if let Err(reason) = allowed.check(req.headers()) {
            println!(
                "rejecting a request: {}; Host: {:?}, Origin: {:?}",
                reason,
                req.headers().get(HOST),
                req.headers().get(ORIGIN)
            );

            return Err(actix_web::error::ErrorForbidden(reason));
        }
    }

    next.call(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed() -> AllowedHosts {
        AllowedHosts {
            own: vec!["m6".into(), "m6.local".into()],
            extra: vec!["fits.example.org".into()],
        }
    }

    #[test]
    fn checks_host_names() {
        for host in [
            "localhost:8080",
            "LOCALHOST",
            "localhost.:8080",
            "127.0.0.1:8080",
            "192.168.1.5",
            "[::1]:8080",
            "[::1]",
            "M6.local:8080",
            "fits.example.org",
        ] {
            assert!(allowed().is_host_allowed(host), "{}", host);
        }

        for host in [
            "",
            "evil.example:8080",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "evil-localhost",
            "m6.evil.example",
            "[evil.example]",
        ] {
            assert!(!allowed().is_host_allowed(host), "{}", host);
        }
    }

    #[test]
    fn checks_origins() {
        let check = |origin: &str, host| allowed().is_origin_allowed(origin, Some(host));

        assert!(check("http://localhost:8080", "localhost:8080"));
        assert!(check("https://fits.example.org", "localhost:8080"));

        for origin in [
            "null",
            "",
            "http://evil.example",
            "http://localhost:3000",
            "http://localhost:8080.evil.example",
        ] {
            assert!(!check(origin, "localhost:8080"), "{}", origin);
        }

        assert!(!allowed().is_origin_allowed("http://localhost:8080", None));
    }
}
