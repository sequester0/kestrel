//! Minimal loopback HTTP server used by updater unit tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub(crate) struct RecordedRequest {
    pub(crate) path: String,
    pub(crate) headers: HashMap<String, String>,
}

pub(crate) struct TestServer {
    pub(crate) base_url: String,
    pub(crate) requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

pub(crate) struct TestResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    chunks: Option<Vec<Vec<u8>>>,
    declared_content_length: Option<u64>,
}

impl TestResponse {
    pub(crate) fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            chunks: None,
            declared_content_length: None,
        }
    }

    pub(crate) fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            headers: vec![("Location".to_string(), location.to_string())],
            body: Vec::new(),
            chunks: None,
            declared_content_length: None,
        }
    }

    pub(crate) fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            chunks: None,
            declared_content_length: None,
        }
    }

    pub(crate) fn chunks(mut self, chunks: Vec<Vec<u8>>) -> Self {
        self.chunks = Some(chunks);
        self
    }

    pub(crate) fn declared_content_length(mut self, length: u64) -> Self {
        self.declared_content_length = Some(length);
        self
    }
}

pub(crate) async fn start_server(
    handler: impl Fn(&str) -> TestResponse + Send + Sync + 'static,
) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback test server");
    let address = listener.local_addr().expect("test server address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_handle = Arc::clone(&requests);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            let requests = Arc::clone(&requests_handle);
            tokio::spawn(async move {
                let mut buffer = Vec::with_capacity(4096);
                let mut chunk = [0u8; 2048];
                loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) => return,
                        Ok(read) => {
                            buffer.extend_from_slice(&chunk[..read]);
                            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                            if buffer.len() > 64 * 1024 {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }

                let text = String::from_utf8_lossy(&buffer);
                let mut lines = text.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                    }
                }
                requests.lock().unwrap().push(RecordedRequest {
                    path: path.clone(),
                    headers,
                });

                let response = handler(&path);
                let mut head = format!(
                    "HTTP/1.1 {} {}\r\nConnection: close\r\n",
                    response.status,
                    reason_phrase(response.status)
                );
                for (name, value) in &response.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                let chunks = response.chunks.unwrap_or_else(|| {
                    if response.body.is_empty() {
                        Vec::new()
                    } else {
                        vec![response.body]
                    }
                });
                let default_length: usize = chunks.iter().map(Vec::len).sum();
                let content_length = response
                    .declared_content_length
                    .unwrap_or(default_length as u64);
                head.push_str(&format!("Content-Length: {content_length}\r\n\r\n"));
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for piece in chunks {
                    if socket.write_all(&piece).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });

    TestServer {
        base_url: format!("http://{address}"),
        requests,
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    }
}
