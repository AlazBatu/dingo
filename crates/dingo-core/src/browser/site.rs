//! What the browser of one run can reach: a proxy that all its traffic goes through.
//!
//! The proxy answers for its own port with files of the workspace, so a plain page needs no
//! server and no command. It passes on other loopback ports the user allowed, and nothing else.
//! It never answers a direct request: only a browser that uses it as its proxy gets files, so a
//! web page in the user's own browser cannot load them.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use url::Url;

use crate::permissions::PermissionPolicy;

const MAX_HEAD: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 128;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The answer names only a few refused addresses; a page can ask for any number.
const MAX_REFUSED: usize = 20;
/// Chrome asks these on its own. They are refused like the rest, but say nothing about the page.
const CHROME_ITSELF: [&str; 8] = [
    "accounts.google.com",
    "android.clients.google.com",
    "clients2.google.com",
    "content-autofill.googleapis.com",
    "optimizationguide-pa.googleapis.com",
    "update.googleapis.com",
    "www.google.com",
    "www.gstatic.com",
];

pub(super) struct Site {
    state: Arc<State>,
}

struct State {
    port: u16,
    workspace: PathBuf,
    /// The one file the browser may have, when it is not the whole workspace.
    only: Option<PathBuf>,
    policy: PermissionPolicy,
    /// Folder of the page that was opened last.
    folder: Mutex<Option<PathBuf>>,
    allowed: Mutex<BTreeSet<u16>>,
    refused: Mutex<BTreeSet<String>>,
    is_over: AtomicBool,
    connections: AtomicUsize,
}

impl Site {
    pub(super) fn start(workspace: &Path, policy: PermissionPolicy) -> std::io::Result<Self> {
        Self::serve(workspace, None, policy)
    }

    /// For a page outside of every workspace: nothing beside it can be read.
    pub(super) fn start_alone(page: &Path, policy: PermissionPolicy) -> std::io::Result<Self> {
        let page = page.canonicalize()?;
        let folder = page.parent().unwrap_or(&page).to_path_buf();
        Self::serve(&folder, Some(page), policy)
    }

    fn serve(
        workspace: &Path,
        only: Option<PathBuf>,
        policy: PermissionPolicy,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let state = Arc::new(State {
            port: listener.local_addr()?.port(),
            workspace: workspace.canonicalize()?,
            only,
            policy,
            folder: Mutex::default(),
            allowed: Mutex::default(),
            refused: Mutex::default(),
            is_over: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        });
        let accepting = Arc::clone(&state);
        std::thread::spawn(move || accept(&listener, &accepting));
        Ok(Self { state })
    }

    pub(super) fn port(&self) -> u16 {
        self.state.port
    }

    pub(super) fn allow(&self, port: u16) {
        lock(&self.state.allowed).insert(port);
    }

    pub(super) fn is_allowed(&self, port: u16) -> bool {
        port == self.state.port || lock(&self.state.allowed).contains(&port)
    }

    /// Makes a page of the workspace available and returns its address.
    pub(super) fn show(&self, path: &str) -> Result<String, String> {
        let state = &self.state;
        let mut file = state.workspace.join(path);
        if file.is_dir() {
            file.push("index.html");
        }
        let file = state
            .servable(&file)
            .ok_or_else(|| format!("'{path}' is not a page in this workspace"))?;
        let folder = file.parent().unwrap_or(&state.workspace).to_path_buf();
        *lock(&state.folder) = Some(folder);
        let mut url = Url::parse(&format!("http://127.0.0.1:{}/", state.port))
            .map_err(|err| err.to_string())?;
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        // A page that routes by address expects to be at the root.
        if name != "index.html" {
            url.set_path(&name.replace('%', "%25"));
        }
        Ok(url.into())
    }

    /// Addresses the page asked for and did not get, since the last call.
    pub(super) fn take_refused(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.state.refused))
            .into_iter()
            .collect()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.state.is_over.store(true, Ordering::SeqCst);
        // The accept loop wakes only for a connection.
        let own = SocketAddr::from((Ipv4Addr::LOCALHOST, self.state.port));
        let _ = TcpStream::connect_timeout(&own, CONNECT_TIMEOUT);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn accept(listener: &TcpListener, state: &Arc<State>) {
    for stream in listener.incoming() {
        if state.is_over.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else { continue };
        if state.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            state.connections.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let state = Arc::clone(state);
        std::thread::spawn(move || {
            let _ = state.answer(stream);
            state.connections.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// The start of a request, and what already arrived of its body.
struct Head {
    method: String,
    target: String,
    /// Header lines without the request line, each with its line end.
    headers: Vec<String>,
    rest: Vec<u8>,
}

fn read_head(stream: &mut TcpStream) -> std::io::Result<Head> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    stream.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 || raw.len() > MAX_HEAD {
            return Err(invalid());
        }
        raw.extend_from_slice(&chunk[..read]);
    };
    stream.set_read_timeout(None)?;
    let text = std::str::from_utf8(&raw[..end]).map_err(|_| invalid())?;
    let mut lines = text.split("\r\n");
    let mut request = lines.next().ok_or_else(invalid)?.split(' ');
    let method = request.next().ok_or_else(invalid)?.to_owned();
    let target = request.next().ok_or_else(invalid)?.to_owned();
    Ok(Head {
        method,
        target,
        headers: lines.map(|line| format!("{line}\r\n")).collect(),
        rest: raw[end + 4..].to_vec(),
    })
}

impl State {
    fn answer(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let head = read_head(&mut stream)?;
        let is_tunnel = head.method == "CONNECT";
        let url = if is_tunnel {
            Url::parse(&format!("http://{}/", head.target))
        } else {
            Url::parse(&head.target)
        };
        let Some((host, port)) = url
            .as_ref()
            .ok()
            .and_then(|url| Some((url.host_str()?.to_owned(), url.port_or_known_default()?)))
        else {
            return respond(&mut stream, "403 Forbidden", "text/plain", b"");
        };
        // `Url` leaves out the usual port of a scheme, but CONNECT always names one.
        let port = match head.target.rsplit_once(':') {
            Some((_, named)) if is_tunnel => named.parse().unwrap_or(port),
            _ => port,
        };
        let is_local = matches!(host.as_str(), "localhost" | "127.0.0.1");
        if is_local && port == self.port && !is_tunnel {
            let path = url.map(|url| url.path().to_owned()).unwrap_or_default();
            return self.serve_file(&mut stream, &head.method, &path);
        }
        if !is_local || !lock(&self.allowed).contains(&port) {
            let mut refused = lock(&self.refused);
            if refused.len() < MAX_REFUSED && !CHROME_ITSELF.contains(&host.as_str()) {
                refused.insert(format!("{host}:{port}"));
            }
            drop(refused);
            return respond(&mut stream, "403 Forbidden", "text/plain", b"");
        }
        let Some(mut server) = connect(port) else {
            return respond(&mut stream, "502 Bad Gateway", "text/plain", b"");
        };
        if is_tunnel {
            stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
        } else {
            let url = url.map_err(std::io::Error::other)?;
            server.write_all(forwarded(&head, &url).as_bytes())?;
        }
        server.write_all(&head.rest)?;
        pump(stream, server)
    }

    fn serve_file(&self, stream: &mut TcpStream, method: &str, path: &str) -> std::io::Result<()> {
        if !matches!(method, "GET" | "HEAD") {
            return respond(stream, "405 Method Not Allowed", "text/plain", b"");
        }
        let Some(file) = self.find(path) else {
            return respond(stream, "404 Not Found", "text/plain", b"Not found");
        };
        let body = std::fs::read(&file)?;
        respond(stream, "200 OK", content_type(&file), &body)
    }

    /// Looks next to the opened page first, then in each folder above it up to the workspace.
    /// So `/style.css` and `../shared/style.css` both work wherever the page lies.
    fn find(&self, path: &str) -> Option<PathBuf> {
        let folder = lock(&self.folder).clone()?;
        let path = decode(path.trim_start_matches('/'))?;
        folder
            .ancestors()
            .take_while(|dir| dir.starts_with(&self.workspace))
            .find_map(|dir| {
                let mut file = dir.join(&path);
                if file.is_dir() {
                    file.push("index.html");
                }
                self.servable(&file)
            })
    }

    /// The real path of a file the browser may have: inside the workspace, not hidden, and not
    /// one the permission rules keep from agents.
    fn servable(&self, file: &Path) -> Option<PathBuf> {
        let real = file.canonicalize().ok()?;
        let inside = real.strip_prefix(&self.workspace).ok()?;
        let is_plain = inside.components().all(|part| {
            matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.'))
        });
        let is_meant = self.only.as_ref().map_or(true, |only| *only == real);
        (is_plain
            && is_meant
            && real.is_file()
            && !self.policy.is_path_denied(&real, &self.workspace))
        .then_some(real)
    }
}

/// Decodes `%20` and the like. `None` for text that is no path inside a folder.
fn decode(path: &str) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%' {
            let digits = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(digits, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    let path = PathBuf::from(String::from_utf8(bytes).ok()?);
    let is_inside = path
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    (is_inside && !path.to_string_lossy().contains('\0')).then_some(path)
}

/// Servers on this machine listen on one of the two loopback addresses, often only on IPv6.
pub(super) fn connect(port: u16) -> Option<TcpStream> {
    [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .find_map(|ip| TcpStream::connect_timeout(&SocketAddr::new(ip, port), CONNECT_TIMEOUT).ok())
}

/// The request as the server expects it. One request per connection, so that the next one is
/// checked again.
fn forwarded(head: &Head, url: &Url) -> String {
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let mut request = format!("{} {}{query} HTTP/1.1\r\n", head.method, url.path());
    for line in &head.headers {
        let name = line.split(':').next().unwrap_or_default().trim();
        let is_ours = ["connection", "proxy-connection", "keep-alive"]
            .iter()
            .any(|own| name.eq_ignore_ascii_case(own));
        if !is_ours {
            request.push_str(line);
        }
    }
    request.push_str("Connection: close\r\n\r\n");
    request
}

fn pump(browser: TcpStream, server: TcpStream) -> std::io::Result<()> {
    let (mut from_browser, mut to_server) = (browser.try_clone()?, server.try_clone()?);
    let upload = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_browser, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
    });
    let (mut from_server, mut to_browser) = (server, browser);
    let _ = std::io::copy(&mut from_server, &mut to_browser);
    let _ = to_browser.shutdown(Shutdown::Both);
    let _ = from_server.shutdown(Shutdown::Both);
    let _ = upload.join();
    Ok(())
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

fn content_type(file: &Path) -> &'static str {
    let extension = file.extension().unwrap_or_default().to_string_lossy();
    match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" | "webmanifest" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Workspace(PathBuf);

    impl Workspace {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("dingo-site-{}", uuid::Uuid::new_v4()));
            for (name, text) in [
                ("ws/shared/style.css", "shared"),
                ("ws/pages/index.html", "page"),
                ("ws/pages/a b.html", "spaced"),
                ("ws/pages/app.js", "script"),
                ("ws/.env", "SECRET"),
                ("ws/.git/config", "SECRET"),
                ("ws/server.pem", "SECRET"),
                ("outside.html", "SECRET"),
            ] {
                let file = dir.join(name);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(dir.join("outside.html"), dir.join("ws/pages/link.html"))
                .unwrap();
            Self(dir)
        }

        fn site(&self) -> Site {
            Site::start(&self.0.join("ws"), PermissionPolicy::default()).unwrap()
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn send(site: &Site, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, site.port())).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8_lossy(&answer).into_owned()
    }

    fn get(site: &Site, path: &str) -> String {
        let own = site.port();
        send(
            site,
            &format!("GET http://127.0.0.1:{own}{path} HTTP/1.1\r\nHost: x\r\n\r\n"),
        )
    }

    #[test]
    fn a_page_gets_its_files_wherever_it_lies() {
        let workspace = Workspace::new();
        let site = workspace.site();
        assert!(
            get(&site, "/").starts_with("HTTP/1.1 404"),
            "nothing is open yet"
        );
        let root = format!("http://127.0.0.1:{}/", site.port());
        assert_eq!(site.show("pages").unwrap(), root);
        assert_eq!(
            site.show("pages/a b.html").unwrap(),
            format!("{root}a%20b.html")
        );
        assert!(get(&site, "/").ends_with("page"));
        assert!(get(&site, "/a%20b.html").ends_with("spaced"));
        assert!(get(&site, "/app.js").contains("text/javascript"));
        assert!(get(&site, "/shared/style.css?v=2").ends_with("shared"));
    }

    #[test]
    fn secrets_and_files_outside_the_workspace_stay_private() {
        let workspace = Workspace::new();
        let site = workspace.site();
        site.show("pages").unwrap();
        for path in [
            "/.env",
            "/%2eenv",
            "/.git/config",
            "/server.pem",
            "/link.html",
            "/..%2f..%2foutside.html",
            "/%2e%2e/%2e%2e/outside.html",
            "//etc/hosts",
            "/%2fetc/hosts",
        ] {
            let answer = get(&site, path);
            assert!(answer.starts_with("HTTP/1.1 404"), "{path}: {answer}");
        }
        for path in ["../outside.html", ".env", "/etc/hosts", "pages/link.html"] {
            assert!(site.show(path).is_err(), "{path}");
        }
    }

    #[test]
    fn a_page_outside_the_workspace_gets_nothing_beside_it() {
        let workspace = Workspace::new();
        let page = workspace.0.join("ws/pages/a b.html");
        let site = Site::start_alone(&page, PermissionPolicy::default()).unwrap();
        site.show("a b.html").unwrap();
        assert!(get(&site, "/a%20b.html").ends_with("spaced"));
        for path in ["/", "/app.js", "/shared/style.css"] {
            let answer = get(&site, path);
            assert!(answer.starts_with("HTTP/1.1 404"), "{path}: {answer}");
        }
    }

    #[test]
    fn only_the_proxy_way_and_allowed_ports_get_through() {
        let workspace = Workspace::new();
        let site = workspace.site();
        site.show("pages").unwrap();
        let direct = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", site.port());
        assert!(
            send(&site, &direct).starts_with("HTTP/1.1 403"),
            "direct request"
        );

        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let echo = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = server.accept().unwrap();
                let head = read_head(&mut stream).unwrap();
                seen.push(format!(
                    "{} {} {}",
                    head.method,
                    head.target,
                    head.headers.concat()
                ));
                respond(&mut stream, "200 OK", "text/plain", b"from the server").unwrap();
            }
            seen
        });
        let plain = format!(
            "GET http://localhost:{port}/x?y=1 HTTP/1.1\r\nHost: localhost\r\nProxy-Connection: keep-alive\r\n\r\n"
        );
        let tunnel = format!(
            "CONNECT localhost:{port} HTTP/1.1\r\n\r\nGET /ws HTTP/1.1\r\nHost: localhost\r\n\r\n"
        );
        for request in [&plain, &tunnel] {
            assert!(
                send(&site, request).starts_with("HTTP/1.1 403"),
                "{request}"
            );
        }
        for request in [
            "GET http://example.com/ HTTP/1.1\r\n\r\n",
            "CONNECT example.com:443 HTTP/1.1\r\n\r\n",
            "CONNECT 192.168.1.9:80 HTTP/1.1\r\n\r\n",
        ] {
            assert!(
                send(&site, request).starts_with("HTTP/1.1 403"),
                "{request}"
            );
        }
        assert_eq!(
            site.take_refused(),
            [
                "192.168.1.9:80",
                "example.com:443",
                "example.com:80",
                &format!("localhost:{port}"),
            ]
        );
        assert!(site.take_refused().is_empty());

        site.allow(port);
        assert!(send(&site, &plain).ends_with("from the server"));
        assert!(send(&site, &tunnel).ends_with("from the server"));
        let seen = echo.join().unwrap();
        assert!(seen[0].starts_with("GET /x?y=1 "), "{}", seen[0]);
        assert!(seen[0].contains("Connection: close"), "{}", seen[0]);
        assert!(!seen[0].contains("keep-alive"), "{}", seen[0]);
        assert!(seen[1].starts_with("GET /ws "), "{}", seen[1]);
    }

    #[test]
    fn the_port_closes_with_the_site() {
        let workspace = Workspace::new();
        let site = workspace.site();
        let port = site.port();
        drop(site);
        std::thread::sleep(Duration::from_millis(100));
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }
}
