//! Downloads a file without an external tool. `curl` on Windows refuses a server whose
//! certificate it cannot check for revocation, which is every server on a company network that
//! inspects traffic.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

const ATTEMPTS: u32 = 3;

/// Writes at most `max_bytes` of `url` to `dest`. Check the size and the hash afterwards.
pub fn download(url: &str, dest: &Path, max_bytes: u64) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(true)
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .build();
    let mut attempt = 1;
    loop {
        let result = agent
            .get(url)
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, _) => (code >= 500, format!("HTTP {code}")),
                error => (true, error.to_string()),
            })
            .and_then(|response| {
                let mut body = response.into_reader().take(max_bytes);
                File::create(dest)
                    .and_then(|mut file| io::copy(&mut body, &mut file))
                    .map_err(|error| (true, error.to_string()))
            });
        match result {
            Ok(_) => return Ok(()),
            Err((true, _)) if attempt < ATTEMPTS => {
                std::thread::sleep(Duration::from_secs(u64::from(attempt)));
                attempt += 1;
            }
            Err((_, error)) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Answers one connection with each entry of `answers`.
    fn serve(answers: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        url
    }

    #[test]
    fn retries_a_server_error_and_stops_at_the_limit() {
        let dest = std::env::temp_dir().join(format!("dingo-download-{}", uuid::Uuid::new_v4()));
        let url = serve(vec![
            "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
        ]);
        download(&url, &dest, 4).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"0123");
        std::fs::remove_file(dest).unwrap();
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let dest = std::env::temp_dir().join(format!("dingo-download-{}", uuid::Uuid::new_v4()));
        let url = serve(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ]);
        assert_eq!(download(&url, &dest, 4).unwrap_err(), "HTTP 404");
        assert!(!dest.exists());
    }
}
