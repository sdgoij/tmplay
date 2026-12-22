use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

/// The request fields needed by transport tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub path: String,
    pub range: Option<String>,
    pub accept_encoding: Option<String>,
}

/// A test-owned gate that withholds a response until `release` is called.
/// The server drop path releases registered gates during cleanup.
#[derive(Debug, Default)]
pub struct StallGate {
    released: Mutex<bool>,
    condvar: Condvar,
}

impl StallGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            released: Mutex::new(false),
            condvar: Condvar::new(),
        })
    }

    pub fn release(&self) {
        if let Ok(mut released) = self.released.lock() {
            *released = true;
        }
        self.condvar.notify_all();
    }

    fn wait(&self) {
        let mut released = match self.released.lock() {
            Ok(released) => released,
            Err(_) => return,
        };
        while !*released {
            released = match self.condvar.wait(released) {
                Ok(released) => released,
                Err(_) => return,
            };
        }
    }
}

/// A deterministic response for the loopback server.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub stall: bool,
    pub omit_content_length: bool,
    release: Option<Arc<StallGate>>,
}

impl HttpResponse {
    pub fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            stall: false,
            omit_content_length: false,
            release: None,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn omit_content_length(mut self) -> Self {
        self.omit_content_length = true;
        self
    }

    /// Withholds this response until the test-owned gate is released.
    pub fn hold_until(mut self, gate: Arc<StallGate>) -> Self {
        self.release = Some(gate);
        self
    }

    /// Holds the connection open until the server is dropped. This lets the
    /// client's bounded read timeout fire without a test sleep.
    pub fn stall() -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: Vec::new(),
            stall: true,
            omit_content_length: true,
            release: None,
        }
    }
}

/// A test-owned HTTP server on an ephemeral loopback port.
pub struct HttpServer {
    addr: SocketAddr,
    inner: Arc<ServerInner>,
    listener: Option<JoinHandle<()>>,
}

struct ServerInner {
    requests: Mutex<Vec<HttpRequest>>,
    request_ready: Condvar,
    stop: Mutex<bool>,
    condvar: Condvar,
    connections: Mutex<Vec<JoinHandle<()>>>,
    gates: Mutex<Vec<Arc<StallGate>>>,
}

impl HttpServer {
    /// Starts a server whose handler is owned by this instance. No global
    /// handler, request log, or port is shared between tests.
    pub fn spawn<F>(handler: F) -> Result<Self>
    where
        F: Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind loopback HTTP server")?;
        let addr = listener.local_addr().context("read loopback HTTP address")?;
        let inner = Arc::new(ServerInner {
            requests: Mutex::new(Vec::new()),
            request_ready: Condvar::new(),
            stop: Mutex::new(false),
            condvar: Condvar::new(),
            connections: Mutex::new(Vec::new()),
            gates: Mutex::new(Vec::new()),
        });
        let handler = Arc::new(handler);
        let server_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("tmplay-loopback-http".to_owned())
            .spawn(move || accept_loop(listener, handler, server_inner))
            .context("spawn loopback HTTP server")?;
        Ok(Self {
            addr,
            inner,
            listener: Some(handle),
        })
    }

    /// The loopback URL for this server's media endpoint.
    pub fn url(&self) -> String {
        self.url_for("media")
    }

    /// The loopback URL for one deterministic endpoint.
    pub fn url_for(&self, path: &str) -> String {
        format!("http://{}/{}", self.addr, path)
    }

    /// A snapshot of requests owned by this server.
    pub fn requests(&self) -> Result<Vec<HttpRequest>> {
        let requests = self
            .inner
            .requests
            .lock()
            .map_err(|_| anyhow!("loopback request log is poisoned"))?;
        Ok(requests.clone())
    }

    /// Waits for a request count without sleeping; the timeout bounds a
    /// malformed server or a client that never sends its request.
    pub fn wait_for_requests(&self, count: usize) -> Result<usize> {
        let mut requests = self
            .inner
            .requests
            .lock()
            .map_err(|_| anyhow!("loopback request log is poisoned"))?;
        while requests.len() < count {
            let (guard, result) = self
                .inner
                .request_ready
                .wait_timeout(requests, Duration::from_secs(5))
                .map_err(|_| anyhow!("loopback request log is poisoned"))?;
            requests = guard;
            if result.timed_out() {
                return Err(anyhow!("loopback server did not record the requested requests"));
            }
        }
        Ok(requests.len())
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        if let Ok(mut stopped) = self.inner.stop.lock() {
            *stopped = true;
        }
        self.inner.condvar.notify_all();
        // Wake a blocking accept so the listener can be joined. If the wakeup
        // fails, detach it rather than blocking drop indefinitely.
        if let Ok(stream) = TcpStream::connect(self.addr) {
            drop(stream);
            if let Some(handle) = self.listener.take() {
                // Joining is best-effort during drop; a worker panic is already visible.
                if let Ok(()) = handle.join() {}
            }
        }
        let gates = match self.inner.gates.lock() {
            Ok(mut gates) => std::mem::take(&mut *gates),
            Err(_) => Vec::new(),
        };
        for gate in gates {
            gate.release();
        }
        let connections = match self.inner.connections.lock() {
            Ok(mut connections) => std::mem::take(&mut *connections),
            Err(_) => Vec::new(),
        };
        for handle in connections {
            // Joining is best-effort during drop; a worker panic is already visible.
            if let Ok(()) = handle.join() {}
        }
    }
}

fn accept_loop<F>(listener: TcpListener, handler: Arc<F>, inner: Arc<ServerInner>)
where
    F: Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static,
{
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let stopped = match inner.stop.lock() {
            Ok(stopped) => *stopped,
            Err(_) => true,
        };
        if stopped {
            drop(stream);
            return;
        }
        let handler = Arc::clone(&handler);
        let connection_inner = Arc::clone(&inner);
        let handle = match thread::Builder::new()
            .name("tmplay-loopback-connection".to_owned())
            .spawn(move || connection_loop(stream, handler, connection_inner))
        {
            Ok(handle) => handle,
            Err(_) => return,
        };
        match inner.connections.lock() {
            Ok(mut connections) => connections.push(handle),
            Err(_) => return,
        }
    }
}

fn connection_loop<F>(mut stream: TcpStream, handler: Arc<F>, inner: Arc<ServerInner>)
where
    F: Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static,
{
    // Bound malformed-client reads as well; normal test requests finish before
    // this timeout and no sleep is involved.
    if stream.set_read_timeout(Some(Duration::from_secs(5))).is_err() {
        return;
    }
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(_) => return,
    };
    match inner.requests.lock() {
        Ok(mut requests) => requests.push(request.clone()),
        Err(_) => return,
    }
    inner.request_ready.notify_all();
    let response = handler(request);
    if let Some(gate) = response.release.as_ref() {
        if let Ok(mut gates) = inner.gates.lock() {
            gates.push(Arc::clone(gate));
        }
        gate.wait();
    }
    if response.stall {
        wait_for_stop(&inner);
        return;
    }
    // A write failure ends this connection; the test server does not retry it.
    if write_response(&mut stream, response).is_err() {}
}

fn read_request(stream: &mut TcpStream) -> io::Result<HttpRequest> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    while !bytes.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request ended before its headers",
            ));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers are too large",
            ));
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request line is missing"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request method is missing"))?;
    let path = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request path is missing"))?;
    if method != "GET" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "only GET is supported"));
    }
    let mut range = None;
    let mut accept_encoding = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request header is malformed"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("Range") {
            range = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("Accept-Encoding") {
            accept_encoding = Some(value.to_owned());
        }
    }
    Ok(HttpRequest {
        path: path.to_owned(),
        range,
        accept_encoding,
    })
}

fn write_response(stream: &mut TcpStream, response: HttpResponse) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status)).into_bytes();
    for (name, value) in &response.headers {
        head.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !response.omit_content_length && !has_header(&response.headers, "Content-Length") {
        head.extend_from_slice(format!("Content-Length: {}\r\n", response.body.len()).as_bytes());
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    stream.write_all(&head)?;
    stream.write_all(&response.body)?;
    stream.flush()
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(header, _)| header.eq_ignore_ascii_case(name))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Response",
    }
}

fn wait_for_stop(inner: &ServerInner) {
    let mut stopped = match inner.stop.lock() {
        Ok(stopped) => stopped,
        Err(_) => return,
    };
    while !*stopped {
        stopped = match inner.condvar.wait(stopped) {
            Ok(stopped) => stopped,
            Err(_) => return,
        };
    }
}
