//! One place that builds HTTP clients, so that every request trusts the certificates of the
//! system and goes through the proxy that the environment names. `ureq` knows no `NO_PROXY`,
//! takes one proxy for all addresses, and would send requests to this computer there too.

use std::net::IpAddr;
use std::time::Duration;

use url::{Host, Url};

/// Prepares a client for requests to `url`. The address decides about the proxy, so a client
/// must not be used for another host. Redirects keep the choice made for `url`.
pub fn agent_builder(url: &str, connect: Duration, read: Duration) -> ureq::AgentBuilder {
    builder_with(url, connect, read, |name| std::env::var(name).ok())
}

pub(crate) fn builder_with(
    url: &str,
    connect: Duration,
    read: Duration,
    env: impl Fn(&str) -> Option<String>,
) -> ureq::AgentBuilder {
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(connect)
        .timeout_read(read)
        .timeout_write(Duration::from_secs(30));
    match proxy_for(url, env).and_then(|proxy| ureq::Proxy::new(proxy).ok()) {
        Some(proxy) => builder.proxy(proxy),
        None => builder,
    }
}

/// The proxy for `url`, in the form `ureq` reads, or `None` for a direct connection.
fn proxy_for(url: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let host = url.host()?;
    if is_this_computer(&host) {
        return None;
    }
    let first = |names: [&str; 2]| {
        let mut values = names.into_iter().filter_map(&env);
        values.find(|value| !value.trim().is_empty())
    };
    let excluded = first(["no_proxy", "NO_PROXY"]).unwrap_or_default();
    if is_excluded(&host, url.port_or_known_default(), &excluded) {
        return None;
    }
    let proxy = match url.scheme() {
        "https" => first(["https_proxy", "HTTPS_PROXY"]),
        _ => first(["http_proxy", "HTTP_PROXY"]),
    };
    http_proxy(proxy.or_else(|| first(["all_proxy", "ALL_PROXY"]))?.trim())
}

fn is_this_computer(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(ip) => ip.is_loopback() || ip.is_unspecified(),
        Host::Ipv6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => ip.is_loopback() || ip.is_unspecified(),
            None => ip.is_loopback() || ip.is_unspecified(),
        },
    }
}

/// Whether a `NO_PROXY` list names `host`: `*`, a domain with everything below it, an address
/// or a network such as `10.0.0.0/8`, each optionally with a port.
fn is_excluded(host: &Host<&str>, port: Option<u16>, list: &str) -> bool {
    let ip = match host {
        Host::Domain(_) => None,
        Host::Ipv4(ip) => Some(IpAddr::V4(*ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(*ip)),
    };
    let entries = list.split([',', ' ']).map(str::trim);
    entries.filter(|entry| !entry.is_empty()).any(|entry| {
        if entry == "*" {
            return true;
        }
        if let Some(ip) = ip {
            let bare = entry.trim_start_matches('[').trim_end_matches(']');
            if let Some(matches) = network_contains(bare, ip) {
                return matches;
            }
        }
        let (name, wanted_port) = match entry.rsplit_once(':') {
            Some((name, digits)) if !digits.is_empty() => match digits.parse::<u16>() {
                Ok(digits) => (name, Some(digits)),
                Err(_) => (entry, None),
            },
            _ => (entry, None),
        };
        if wanted_port.is_some() && wanted_port != port {
            return false;
        }
        let name = name.trim_start_matches('[').trim_end_matches(']');
        match (host, ip) {
            (_, Some(ip)) => name.parse() == Ok(ip),
            (Host::Domain(host), _) => {
                let host = host.trim_end_matches('.').to_ascii_lowercase();
                let name = name.trim_start_matches('*').trim_matches('.');
                let name = name.to_ascii_lowercase();
                !name.is_empty()
                    && host
                        .strip_suffix(&name)
                        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
            }
            _ => false,
        }
    })
}

/// Whether `ip` is in `network`; `None` when `network` is not an address or a network.
fn network_contains(network: &str, ip: IpAddr) -> Option<bool> {
    let (base, bits) = match network.split_once('/') {
        Some((base, bits)) => (base, Some(bits.parse::<u32>().ok()?)),
        None => (network, None),
    };
    let (base, ip, width) = match (base.parse().ok()?, ip) {
        (IpAddr::V4(base), IpAddr::V4(ip)) => (base.to_bits().into(), ip.to_bits().into(), 32),
        (IpAddr::V6(base), IpAddr::V6(ip)) => (base.to_bits(), ip.to_bits(), 128),
        _ => return Some(false),
    };
    let ignored = width - bits.unwrap_or(width).min(width);
    let prefix = |address: u128| address.checked_shr(ignored).unwrap_or(0);
    Some(prefix(base) == prefix(ip))
}

/// `ureq` speaks plain HTTP to a proxy only, and neither decodes a user name or password nor
/// reads an IPv6 address. Another proxy is skipped instead of failing every request.
fn http_proxy(raw: &str) -> Option<String> {
    let url = match raw.contains("://") {
        true => Url::parse(raw),
        false => Url::parse(&format!("http://{raw}")),
    };
    let url = url.ok().filter(|url| url.scheme() == "http")?;
    let host = match url.host()? {
        Host::Ipv6(_) => return None,
        host => host.to_string(),
    };
    let port = url.port_or_known_default()?;
    if url.username().is_empty() {
        return Some(format!("http://{host}:{port}"));
    }
    let user = percent_decoded(url.username());
    let password = percent_decoded(url.password().unwrap_or_default());
    Some(format!("http://{user}:{password}@{host}:{port}"))
}

fn percent_decoded(text: &str) -> String {
    let pair = format!("={}", text.replace('+', "%2B").replace('&', "%26"));
    let mut pairs = url::form_urlencoded::parse(pair.as_bytes());
    pairs
        .next()
        .map_or_else(String::new, |(_, value)| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver};

    fn proxy(url: &str, env: &[(&str, &str)]) -> Option<String> {
        proxy_for(url, |name| {
            let found = env.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn requests_to_this_computer_never_use_a_proxy() {
        let env = [
            ("HTTP_PROXY", "http://proxy:3128"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("ALL_PROXY", "http://proxy:3128"),
        ];
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://127.1.2.3/",
            "http://localhost:8000/v1",
            "https://LOCALHOST/",
            "http://api.localhost/",
            "http://[::1]:8000/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0:11434/",
        ] {
            assert_eq!(proxy(url, &env), None, "{url}");
        }
        for url in ["http://example.com/", "https://localhost.example.com/"] {
            assert!(proxy(url, &env).is_some(), "{url}");
        }
    }

    #[test]
    fn picks_the_proxy_by_scheme() {
        let env = [
            ("HTTP_PROXY", "plain:1"),
            ("https_proxy", "http://us%5Cer:p%40+s@secure:2/"),
        ];
        assert_eq!(proxy("http://a.com", &env).unwrap(), "http://plain:1");
        let secure = "http://us\\er:p@+s@secure:2";
        assert_eq!(proxy("https://a.com", &env).unwrap(), secure);
        let env = [("HTTPS_PROXY", " "), ("ALL_PROXY", "http://all")];
        assert_eq!(proxy("https://a.com", &env).unwrap(), "http://all:80");
        assert_eq!(proxy("https://a.com", &[]), None);
        // `ureq` would fail every request with one of these.
        for other in ["socks5://proxy:1080", "https://proxy:443", "http://[::1]:1"] {
            assert_eq!(proxy("https://a.com", &[("HTTPS_PROXY", other)]), None);
        }
    }

    #[test]
    fn honours_no_proxy() {
        let excluded = |url: &str, list: &str| {
            let env = [("HTTPS_PROXY", "http://proxy:1"), ("NO_PROXY", list)];
            proxy(url, &env).is_none()
        };
        for (url, list) in [
            ("https://a.com", "*"),
            ("https://a.com", "b.com, A.com"),
            ("https://x.a.com", "a.com"),
            ("https://x.a.com", ".a.com"),
            ("https://x.a.com", "*.a.com"),
            ("https://a.com:8443", "a.com:8443"),
            ("https://10.1.2.3", "10.0.0.0/8"),
            ("https://10.1.2.3", "10.1.2.3"),
            ("https://10.1.2.3:8443", "10.1.2.3:8443"),
            ("https://[fd00::1]", "fd00::/8"),
        ] {
            assert!(excluded(url, list), "{url} {list}");
        }
        for (url, list) in [
            ("https://a.com", ""),
            ("https://ba.com", "a.com"),
            ("https://a.com.evil", "a.com"),
            ("https://a.com", "a.com:8443"),
            ("https://11.1.2.3", "10.0.0.0/8"),
            ("https://10.1.2.3", "10.1.2.30"),
            ("https://[fe80::1]", "fd00::/8, 10.0.0.0/8"),
        ] {
            assert!(!excluded(url, list), "{url} {list}");
        }
    }

    /// Answers one request and passes on its first line.
    fn server() -> (u16, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            tx.send(lines.next().unwrap().unwrap()).unwrap();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(answer.as_bytes()).unwrap();
        });
        (port, rx)
    }

    #[test]
    fn requests_go_through_the_proxy_or_around_it() {
        let (proxy_port, proxy_saw) = server();
        let (local_port, local_saw) = server();
        let second = Duration::from_secs(5);
        let get = |url: &str| {
            let env = |name: &str| {
                (name == "HTTP_PROXY").then(|| format!("http://127.0.0.1:{proxy_port}"))
            };
            let agent = builder_with(url, second, second, env).build();
            assert_eq!(agent.get(url).call().unwrap().status(), 200);
        };
        get(&format!("http://127.0.0.1:{local_port}/local"));
        assert_eq!(local_saw.recv().unwrap(), "GET /local HTTP/1.1");
        assert!(proxy_saw.try_recv().is_err());
        get("http://dingo.invalid/remote");
        let through = "GET http://dingo.invalid/remote HTTP/1.1";
        assert_eq!(proxy_saw.recv().unwrap(), through);
    }
}
