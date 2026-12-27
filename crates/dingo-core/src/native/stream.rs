//! Sends a request and reads the answer while it is written. The user can stop it at any time.
use super::{Emit, NativeAgent, Reply, Talk};
use crate::adapter::live::Pieces;
use crate::adapter::AdapterError;
use crate::providers::Provider;
use crate::tools::is_run_cancelled;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

pub(super) struct Post {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

enum Part {
    /// One event of a streamed answer.
    Event(Value),
    /// The provider said that the answer is complete.
    Done,
    /// The answer at once, from a provider that does not stream.
    Whole(Value),
}

const LOOK: Duration = Duration::from_millis(100);

pub(super) fn sleep(time: Duration) -> Result<(), AdapterError> {
    let end = Instant::now() + time;
    while Instant::now() < end {
        if is_run_cancelled() {
            return Err(AdapterError::Cancelled);
        }
        std::thread::sleep(LOOK.min(end - Instant::now()));
    }
    Ok(())
}

pub(super) fn answer(
    agent: &NativeAgent,
    talk: &dyn Talk,
    post: Post,
    emit: &mut Emit,
) -> Result<Reply, AdapterError> {
    let (send, parts) = channel();
    let client = crate::http::agent_builder(&post.url, agent.connect, agent.read)
        .redirects(0)
        .build();
    let provider = agent.provider;
    // On its own thread, since nothing else can end a request that waits for the first word. It
    // ends with the next line after the receiver is gone.
    std::thread::spawn(move || {
        let sent = read(&client, provider, post, &mut |part| {
            send.send(Ok(part)).is_ok()
        });
        if let Err(err) = sent {
            let _ = send.send(Err(err));
        }
    });
    let mut body = Value::Null;
    let mut pieces = Pieces::default();
    let mut streamed = false;
    let mut done = false;
    let mut failure = None;
    loop {
        if is_run_cancelled() {
            pieces.flush(emit);
            return Err(AdapterError::Cancelled);
        }
        match parts.recv_timeout(LOOK) {
            Ok(Ok(Part::Event(event))) => {
                if let Some(err) = said_error(provider, &event) {
                    failure = Some(err);
                    break;
                }
                streamed = true;
                talk.event(&mut body, &event, &mut pieces, emit);
            }
            Ok(Ok(Part::Whole(whole))) => body = whole,
            Ok(Ok(Part::Done)) => done = true,
            Ok(Err(err)) => {
                failure = Some(err);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    pieces.flush(emit);
    if let Some(err) = failure.or_else(|| said_error(provider, &body)) {
        return Err(err);
    }
    if streamed && !done && !talk.is_complete(&body) {
        return Err(AdapterError::Transient(format!(
            "{} ended its answer early",
            provider.id
        )));
    }
    talk.reply(body, streamed, emit)
}

fn read(
    client: &ureq::Agent,
    provider: &'static Provider,
    post: Post,
    give: &mut dyn FnMut(Part) -> bool,
) -> Result<(), AdapterError> {
    let mut request = client.post(&post.url);
    for (name, value) in &post.headers {
        request = request.set(name, value);
    }
    let response = request
        .send_json(post.body)
        .map_err(|err| http_error(provider, err))?;
    let broken = |err: &dyn std::fmt::Display| {
        AdapterError::Transient(format!("{} ended its answer early: {err}", provider.id))
    };
    if !response.content_type().contains("event-stream") {
        let whole = response.into_json().map_err(|err| broken(&err))?;
        give(Part::Whole(whole));
        return Ok(());
    }
    for line in BufReader::new(response.into_reader()).lines() {
        let line = line.map_err(|err| broken(&err))?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            give(Part::Done);
            break;
        }
        if let Ok(event) = serde_json::from_str(data) {
            if !give(Part::Event(event)) {
                break;
            }
        }
    }
    Ok(())
}

/// An error that came with a status of success.
fn said_error(provider: &Provider, body: &Value) -> Option<AdapterError> {
    let error = body.get("error").filter(|error| !error.is_null())?;
    let message = error["message"].as_str().or_else(|| error.as_str());
    let message = message.map_or_else(|| error.to_string(), str::to_owned);
    let sign = |key: &str| error[key].as_str().unwrap_or_default().to_ascii_lowercase();
    let status = error["code"]
        .as_u64()
        .or_else(|| match (sign("type"), sign("status")) {
            (kind, status) if kind == "rate_limit_error" || status == "resource_exhausted" => {
                Some(429)
            }
            (kind, status)
                if ["overloaded_error", "api_error"].contains(&kind.as_str())
                    || ["unavailable", "internal"].contains(&status.as_str()) =>
            {
                Some(503)
            }
            _ => None,
        });
    Some(by_status(
        provider,
        status.unwrap_or(0) as u16,
        message,
        None,
    ))
}

fn http_error(provider: &Provider, err: ureq::Error) -> AdapterError {
    match err {
        ureq::Error::Status(status, response) => {
            let wait = response
                .header("retry-after")
                .and_then(crate::credentials::parse_retry_after_header);
            let body = response.into_string().unwrap_or_default();
            by_status(provider, status, format!("HTTP {status}: {body}"), wait)
        }
        ureq::Error::Transport(err) => {
            AdapterError::Transient(format!("{} cannot be reached: {err}", provider.id))
        }
    }
}

fn by_status(
    provider: &Provider,
    status: u16,
    message: String,
    retry_after: Option<Duration>,
) -> AdapterError {
    let id = provider.id;
    match status {
        429 => AdapterError::RateLimited {
            retry_after,
            message: format!("{id}: {message}"),
        },
        408 | 500 | 502 | 503 | 504 | 529 => AdapterError::Transient(format!("{id}: {message}")),
        _ => AdapterError::ProcessFailed {
            binary: id.name().to_owned(),
            exit_code: (status > 0).then_some(i32::from(status)),
            signal: None,
            stderr: message,
        },
    }
}
