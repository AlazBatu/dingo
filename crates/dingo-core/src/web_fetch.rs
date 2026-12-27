//! Where the `web_fetch` tool may connect. An agent can be talked into fetching any address, so
//! one on this computer or in the local network needs a yes of the user, and one that gives out
//! the credentials of a cloud server is refused. Each redirect counts as a new address.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::Value;
use url::{Host, Url};

/// For all requests of one call. The time in which the user thinks does not count.
const TIME: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reach {
    Public,
    /// On this computer or in the local network.
    Local,
    /// Hands credentials to whoever asks from a cloud server.
    Metadata,
}

const METADATA_V4: [Ipv4Addr; 7] = [
    Ipv4Addr::new(169, 254, 169, 254), // AWS, Google, Azure, Oracle and others
    Ipv4Addr::new(169, 254, 170, 2),   // AWS containers
    Ipv4Addr::new(169, 254, 170, 23),  // AWS Kubernetes
    Ipv4Addr::new(169, 254, 0, 23),    // Tencent
    Ipv4Addr::new(100, 100, 100, 200), // Alibaba
    Ipv4Addr::new(168, 63, 129, 16),   // Azure
    Ipv4Addr::new(192, 0, 0, 192),     // Oracle, older servers
];
const METADATA_V6: [Ipv6Addr; 3] = [
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254), // AWS
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23),  // AWS Kubernetes
    Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),  // Google
];
/// A proxy may know these names although this computer does not.
const METADATA_NAMES: [&str; 3] = [
    "metadata.google.internal",
    "metadata.goog",
    "metadata.tencentyun.com",
];

fn reach_of(ip: IpAddr) -> Reach {
    match ip {
        IpAddr::V4(ip) => reach_of_v4(ip),
        IpAddr::V6(ip) => reach_of_v6(ip),
    }
}

/// 198.18.0.0/15 stays public: some VPN clients answer every name with an address from it.
fn reach_of_v4(ip: Ipv4Addr) -> Reach {
    let [first, second, ..] = ip.octets();
    let shared = first == 100 && (64..128).contains(&second);
    if METADATA_V4.contains(&ip) {
        Reach::Metadata
    } else if first == 0
        || shared
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        Reach::Local
    } else {
        Reach::Public
    }
}

fn reach_of_v6(ip: Ipv6Addr) -> Reach {
    if METADATA_V6.contains(&ip) {
        return Reach::Metadata;
    }
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return Reach::Local;
    }
    let v4 = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        reach_of_v4(Ipv4Addr::new(a, b, c, d))
    };
    match ip.segments() {
        // An IPv4 address in one of its IPv6 forms: compatible, mapped, translated, NAT64, 6to4.
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low]
        | [0, 0, 0, 0, 0xffff, 0, high, low]
        | [0x64, 0xff9b, 0, 0, 0, 0, high, low]
        | [0x2002, high, low, ..] => v4(high, low),
        // NAT64 inside one network, unique local, link-local and the older site-local.
        [0x64, 0xff9b, 1, ..] | [0xfc00..=0xfdff | 0xfe80..=0xfeff, ..] => Reach::Local,
        _ => Reach::Public,
    }
}

/// What the address says by itself, without asking for the name.
fn reach_by_name(url: &Url) -> Reach {
    match url.host() {
        Some(Host::Ipv4(ip)) => reach_of_v4(ip),
        Some(Host::Ipv6(ip)) => reach_of_v6(ip),
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if METADATA_NAMES.contains(&name.as_str()) {
                Reach::Metadata
            } else if name == "localhost" || name.ends_with(".localhost") {
                Reach::Local
            } else {
                Reach::Public
            }
        }
        None => Reach::Public,
    }
}

/// Where a call of `web_fetch` leads as far as its input tells. [`fetch`] adds the `address` that
/// a name turned out to have.
pub(crate) fn reach_of_call(input: &Value) -> Reach {
    let url = input["url"].as_str().and_then(|url| Url::parse(url).ok());
    let address = input["address"].as_str().and_then(|ip| ip.parse().ok());
    let by_name = url.as_ref().map_or(Reach::Public, reach_by_name);
    by_name.max(address.map_or(Reach::Public, reach_of))
}

/// The world outside, which tests replace.
pub(crate) struct Web<'a> {
    /// The addresses of `host:port`.
    pub resolve: &'a dyn Fn(&str) -> io::Result<Vec<SocketAddr>>,
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

pub(crate) fn resolve(host_and_port: &str) -> io::Result<Vec<SocketAddr>> {
    Ok(host_and_port.to_socket_addrs()?.collect())
}

/// Gets `start` and follows its redirects. `allow` decides about each local address. With
/// `start_is_judged` it is not asked about a `start` that [`reach_of_call`] knows as local.
///
/// The connection goes to the addresses that were checked, not to those of a second look at the
/// name. Only a proxy looks for itself.
pub(crate) fn fetch(
    start: &str,
    start_is_judged: bool,
    web: &Web,
    allow: &dyn Fn(&Url, IpAddr) -> Result<(), String>,
) -> Result<ureq::Response, String> {
    let failed = |why: String| format!("web_fetch request failed: {why}");
    let mut url = Url::parse(start).map_err(|err| failed(err.to_string()))?;
    let mut allowed: HashSet<SocketAddr> = HashSet::new();
    let mut time = TIME;
    for step in 0..=MAX_REDIRECTS {
        let (Some(host), Some(port), "http" | "https") =
            (url.host_str(), url.port_or_known_default(), url.scheme())
        else {
            return Err("web_fetch only allows http:// or https:// URLs".to_owned());
        };
        let target = format!("{host}:{port}");
        let found = (web.resolve)(&target);
        let addresses = found.as_deref().unwrap_or_default();
        let named = reach_by_name(&url);
        if named == Reach::Metadata
            || (addresses.iter()).any(|address| reach_of(address.ip()) == Reach::Metadata)
        {
            return Err(format!("web_fetch refused {url}: {}", metadata_reason()));
        }
        let judged = step == 0 && start_is_judged && named == Reach::Local;
        let new_local = addresses.iter().find(|address| {
            reach_of(address.ip()) == Reach::Local && !allowed.contains(address) && !judged
        });
        if let Some(address) = new_local {
            allow(&url, address.ip())
                .map_err(|why| format!("web_fetch did not open {url}: {why}"))?;
        }
        allowed.extend(addresses);

        let started = Instant::now();
        let response = crate::http::builder_with(url.as_str(), time, time, web.env)
            .timeout(time)
            .redirects(0)
            .resolver(move |wanted: &str| {
                if wanted != target {
                    // The proxy.
                    return resolve(wanted);
                }
                match &found {
                    Ok(addresses) => Ok(addresses.clone()),
                    Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                }
            })
            .build()
            .get(url.as_str())
            .set("User-Agent", "dingo-agent/0.1")
            .call()
            .map_err(|err| failed(err.to_string()))?;
        time = time.saturating_sub(started.elapsed());
        let next = response
            .header("location")
            .filter(|_| (300..400).contains(&response.status()));
        let Some(next) = next else {
            return Ok(response);
        };
        url = url
            .join(next)
            .map_err(|err| failed(format!("bad redirect to {next}: {err}")))?;
        if time.is_zero() {
            return Err(failed("timed out".to_owned()));
        }
    }
    Err(failed("too many redirects".to_owned()))
}

pub(crate) fn metadata_reason() -> &'static str {
    "it is a cloud metadata address, which gives out credentials"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver};

    /// Answers every request with `head` and passes on its first line.
    fn server(head: &str) -> (SocketAddr, Receiver<String>) {
        let answer = format!("HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                let _ = tx.send(first);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (address, rx)
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_name_that_leads_to_a_local_address_needs_a_yes() {
        let (address, requests) = server("200 OK");
        let web = Web {
            resolve: &|_| Ok(vec![address]),
            env: &no_env,
        };
        let asked = RefCell::new(Vec::new());
        let answer = |yes: bool| {
            let asked = &asked;
            move |url: &Url, ip: IpAddr| {
                asked.borrow_mut().push(format!("{url} {ip}"));
                yes.then_some(()).ok_or_else(|| "no".to_owned())
            }
        };
        // Also when the first address was judged: that check did not know where the name leads.
        let refused = fetch("http://dev.example/a", true, &web, &answer(false));
        assert_eq!(
            refused.unwrap_err(),
            "web_fetch did not open http://dev.example/a: no"
        );
        assert_eq!(asked.take(), ["http://dev.example/a 127.0.0.1"]);
        assert!(requests.try_recv().is_err());

        let opened = fetch("http://dev.example/a", true, &web, &answer(true));
        assert_eq!(opened.unwrap().status(), 200);
        assert_eq!(requests.recv().unwrap(), "GET /a HTTP/1.1");
    }

    #[test]
    fn one_local_address_among_public_ones_is_enough_to_ask() {
        let public: SocketAddr = "8.8.8.8:80".parse().unwrap();
        let web = Web {
            resolve: &|_| Ok(vec![public, "[fd00::5]:80".parse().unwrap()]),
            env: &no_env,
        };
        let refuse = |_: &Url, ip: IpAddr| Err(ip.to_string());
        let refused = fetch("http://mixed.example/", true, &web, &refuse);
        assert!(refused.unwrap_err().ends_with("fd00::5"));
    }

    #[test]
    fn the_connection_uses_the_address_that_was_checked() {
        let (checked, requests) = server("200 OK");
        let (other, other_requests) = server("200 OK");
        let looks = Cell::new(0);
        let web = Web {
            resolve: &|_| {
                looks.set(looks.get() + 1);
                Ok(vec![if looks.get() == 1 { checked } else { other }])
            },
            env: &no_env,
        };
        let allow = |_: &Url, _: IpAddr| Ok(());
        fetch("http://rebind.example/", true, &web, &allow).unwrap();
        assert_eq!(looks.get(), 1);
        assert!(requests.try_recv().is_ok());
        assert!(other_requests.try_recv().is_err());
    }

    #[test]
    fn metadata_is_refused_by_name_by_address_and_after_a_redirect() {
        let (address, _requests) =
            server("302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/");
        let web = Web {
            resolve: &|target: &str| match target {
                "sneaky.example:80" => Ok(vec!["169.254.169.254:80".parse().unwrap()]),
                "start.example:80" => Ok(vec![address]),
                literal => resolve(literal),
            },
            env: &no_env,
        };
        let allow = |_: &Url, _: IpAddr| Ok(());
        for url in [
            "http://169.254.169.254/",
            "http://sneaky.example/",
            "http://start.example/",
        ] {
            let refused = fetch(url, true, &web, &allow).unwrap_err();
            assert!(refused.contains("cloud metadata"), "{url}: {refused}");
        }
    }

    #[test]
    fn redirects_stay_on_http_and_end() {
        let allow = |_: &Url, _: IpAddr| Ok(());
        for (head, reason) in [
            ("302 Found\r\nLocation: file:///etc/passwd", "only allows"),
            ("302 Found\r\nLocation: /again", "too many redirects"),
        ] {
            let (address, _requests) = server(head);
            let web = Web {
                resolve: &|_| Ok(vec![address]),
                env: &no_env,
            };
            let failed = fetch("http://loop.example/", true, &web, &allow).unwrap_err();
            assert!(failed.contains(reason), "{failed}");
        }
    }

    #[test]
    fn a_redirect_on_the_same_local_server_does_not_ask_again() {
        let (address, _requests) = server("302 Found\r\nLocation: /again");
        let web = Web {
            resolve: &|_| Ok(vec![address]),
            env: &no_env,
        };
        let asked = Cell::new(0);
        let allow = |_: &Url, _: IpAddr| {
            asked.set(asked.get() + 1);
            Ok(())
        };
        let _ = fetch("http://dev.example/", true, &web, &allow);
        assert_eq!(asked.get(), 1);
    }

    /// In a company network often only the proxy knows the names outside.
    #[test]
    fn a_name_that_only_the_proxy_knows_goes_through_the_proxy() {
        let (proxy, requests) = server("200 OK");
        let web = Web {
            resolve: &|_| Err(io::Error::other("unknown name")),
            env: &|name| (name == "HTTP_PROXY").then(|| format!("http://{proxy}")),
        };
        let refuse = |_: &Url, _: IpAddr| Err("asked".to_owned());
        fetch("http://dingo.invalid/", true, &web, &refuse).unwrap();
        let through = "GET http://dingo.invalid/ HTTP/1.1";
        assert_eq!(requests.recv().unwrap(), through);
        let direct = Web {
            env: &no_env,
            ..web
        };
        let failed = fetch("http://dingo.invalid/", true, &direct, &refuse).unwrap_err();
        assert!(failed.contains("unknown name"), "{failed}");
    }
}
