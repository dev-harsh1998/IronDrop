// SPDX-License-Identifier: MIT

//! Handles HTTP request parsing, routing, and response generation.

use crate::error::AppError;
use crate::response::create_error_response;
use crate::router::Router;
use log::{error, info, trace};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Maximum size for request body (10GB) to prevent memory exhaustion attacks
const MAX_REQUEST_BODY_SIZE: usize = 10 * 1024 * 1024 * 1024;

/// Maximum size for request headers (8KB) to prevent header buffer overflow
const MAX_HEADERS_SIZE: usize = 8 * 1024;

/// Threshold for streaming request bodies to disk (2MB)
/// This ensures total memory usage stays well below 128MB
pub const STREAM_TO_DISK_THRESHOLD: usize = 2 * 1024 * 1024;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Represents a parsed incoming HTTP request.
#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Option<RequestBody>,
}

/// Request body can be either in memory or streamed to disk for large uploads
#[derive(Debug)]
pub enum RequestBody {
    /// Small bodies stored in memory
    Memory(Vec<u8>),
    /// Large bodies streamed to temporary file
    File { path: PathBuf, size: u64 },
}

impl RequestBody {
    /// Get the size of the request body in bytes
    pub fn len(&self) -> usize {
        let size = match self {
            RequestBody::Memory(data) => data.len(),
            RequestBody::File { size, .. } => *size as usize,
        };
        trace!("RequestBody size: {} bytes", size);
        size
    }

    /// Check if the request body is empty
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Represents an outgoing HTTP response.
pub struct Response {
    pub status_code: u16,
    pub status_text: String,
    pub headers: HashMap<String, String>,
    pub body: ResponseBody,
}

pub struct StreamBody {
    pub path: PathBuf,
    pub size: u64,
    pub chunk_size: usize,
    pub offset: u64,
    pub length: u64,
}

pub enum ResponseBody {
    Text(String),
    StaticText(&'static str),
    Binary(Vec<u8>),
    StaticBinary(&'static [u8]),
    Stream(StreamBody),
    AsyncStream(tokio::sync::mpsc::Receiver<Vec<u8>>),
}

struct PendingBuffer {
    data: Vec<u8>,
    start: usize,
}

impl PendingBuffer {
    fn new(data: Vec<u8>) -> Self {
        Self { data, start: 0 }
    }

    fn len(&self) -> usize {
        self.data.len().saturating_sub(self.start)
    }

    fn as_slice(&self) -> &[u8] {
        &self.data[self.start..]
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.start > 0 && (self.start >= 8192 || self.start * 2 >= self.data.len().max(1)) {
            self.compact();
        }
        self.data.extend_from_slice(bytes);
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        let end = self.start + count;
        let chunk = self.data[self.start..end].to_vec();
        self.start = end;
        if self.start == self.data.len() {
            self.data.clear();
            self.start = 0;
        }
        chunk
    }

    fn discard(&mut self, count: usize) {
        self.start += count;
        if self.start == self.data.len() {
            self.data.clear();
            self.start = 0;
        }
    }

    fn compact(&mut self) {
        if self.start == 0 {
            return;
        }
        self.data.drain(..self.start);
        self.start = 0;
    }
}

impl Request {
    /// Validates if the given method is a valid HTTP method
    fn is_valid_http_method(method: &str) -> bool {
        matches!(
            method,
            "GET"
                | "POST"
                | "PUT"
                | "DELETE"
                | "HEAD"
                | "OPTIONS"
                | "PATCH"
                | "TRACE"
                | "CONNECT"
                | "PROPFIND"
                | "MKCOL"
                | "COPY"
                | "MOVE"
                | "PROPPATCH"
                | "LOCK"
                | "UNLOCK"
        )
    }

    pub async fn from_async_stream<S>(stream: &mut S) -> Result<Self, AppError>
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        let (headers_data, remaining_bytes) = read_headers_with_remaining_async(stream).await?;
        let mut lines = headers_data.lines();

        let request_line = lines.next().ok_or(AppError::BadRequest)?;
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(AppError::BadRequest);
        }

        let method = parts[0].to_string();
        let raw_path = parts[1];
        let version = parts[2];

        if !Self::is_valid_http_method(&method) {
            return Err(AppError::BadRequest);
        }
        if raw_path.contains('\0') || raw_path.is_empty() {
            return Err(AppError::BadRequest);
        }

        let path = Self::decode_url(raw_path)?;
        if !version.starts_with("HTTP/1.") {
            return Err(AppError::BadRequest);
        }

        let mut headers = HashMap::new();
        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_lowercase();
                let value = value.trim().to_string();
                if let Some(existing) = headers.get(&key) {
                    headers.insert(key, format!("{existing}, {value}"));
                } else {
                    headers.insert(key, value);
                }
            }
        }

        let body = read_request_body_async(stream, &headers, remaining_bytes).await?;

        Ok(Request {
            method,
            path,
            headers,
            body,
        })
    }

    fn has_chunked_transfer_encoding(headers: &HashMap<String, String>) -> bool {
        headers
            .get("transfer-encoding")
            .map(|encoding| {
                encoding
                    .split(',')
                    .map(|token| token.trim())
                    .any(|token| token.eq_ignore_ascii_case("chunked"))
            })
            .unwrap_or(false)
    }

    /// Simple URL decoding for percent-encoded paths
    fn decode_url(path: &str) -> Result<String, AppError> {
        let mut decoded = String::with_capacity(path.len());
        let mut chars = path.chars().peekable();

        while let Some(ch) = chars.next() {
            if ch == '%' {
                // Try to decode percent-encoded character
                let hex1 = chars.next().ok_or(AppError::BadRequest)?;
                let hex2 = chars.next().ok_or(AppError::BadRequest)?;

                if let (Some(d1), Some(d2)) = (hex1.to_digit(16), hex2.to_digit(16)) {
                    let byte_val = ((d1 << 4) | d2) as u8;
                    if let Some(decoded_char) = char::from_u32(byte_val as u32) {
                        decoded.push(decoded_char);
                        continue;
                    }
                }
                decoded.push(ch);
                decoded.push(hex1);
                decoded.push(hex2);
            } else {
                decoded.push(ch);
            }
        }

        Ok(decoded)
    }
}

// Static asset, favicon, upload, and health handlers moved to handlers.rs

#[allow(clippy::too_many_arguments)]
pub async fn handle_client_async<S>(
    mut stream: S,
    peer_addr: std::net::SocketAddr,
    base_dir: Arc<PathBuf>,
    allowed_extensions: Arc<Vec<glob::Pattern>>,
    _username: Arc<Option<String>>,
    _password: Arc<Option<String>>,
    chunk_size: usize,
    cli_config: Option<Arc<crate::cli::Cli>>,
    stats: Option<Arc<crate::server::ServerStats>>,
    router: Arc<Router>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let log_prefix = format!("[{}]", peer_addr);

    let mut request = match Request::from_async_stream(&mut stream).await {
        Ok(req) => req,
        Err(e) => {
            send_error_response_async(&mut stream, e, &log_prefix).await;
            if let Some(stats) = stats {
                stats.record_request(false, 0);
            }
            return;
        }
    };

    let cleanup_path = match &request.body {
        Some(RequestBody::File { path, .. }) => Some(path.clone()),
        _ => None,
    };

    let request_method = request.method.clone();
    let request_path = request.path.clone();

    let response_result = {
        let bp = crate::templates::base_path();
        let base_path_check: Result<(), AppError> = if !bp.is_empty() {
            let path_only = request
                .path
                .split('?')
                .next()
                .unwrap_or(&request.path)
                .to_string();
            if path_only == bp || path_only.starts_with(&format!("{bp}/")) {
                let stripped = request.path[bp.len()..].to_string();
                request.path = if stripped.is_empty() || !stripped.starts_with('/') {
                    format!("/{stripped}")
                } else {
                    stripped
                };
                Ok(())
            } else {
                Err(AppError::NotFound)
            }
        } else {
            Ok(())
        };
        if let Err(e) = base_path_check {
            Err(e)
        } else {
            let internal =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| router.route(&request)))
                    .unwrap_or_else(|_| {
                        Some(Err(AppError::InternalServerError(
                            "Client handler panicked".into(),
                        )))
                    });
            if let Some(res) = internal {
                res
            } else if request.path.starts_with("/_irondrop/") {
                Err(AppError::NotFound)
            } else {
                let request = request;
                let base_dir = base_dir.clone();
                let allowed_extensions = allowed_extensions.clone();
                let cli_config = cli_config.clone();
                let response_result = tokio::task::spawn_blocking(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::handlers::handle_file_request(
                            &request,
                            &base_dir,
                            &allowed_extensions,
                            chunk_size,
                            cli_config.as_deref(),
                        )
                    }))
                    .unwrap_or_else(|_| {
                        Err(AppError::InternalServerError(
                            "Client handler panicked".into(),
                        ))
                    })
                })
                .await;

                match response_result {
                    Ok(result) => result,
                    Err(_) => Err(AppError::InternalServerError("Join error".into())),
                }
            }
        }
    };

    match response_result {
        Ok(response) => {
            // Check if this is a Finder noise 404 before logging and stats
            let is_finder_noise = response.status_code == 404
                && crate::utils::is_macos_finder_noise_path(&request_path);

            log_request_line(
                &log_prefix,
                &request_method,
                &request_path,
                response.status_code,
            );
            match send_response_async(&mut stream, response, &log_prefix).await {
                Ok(body_bytes) =>
                {
                    #[allow(clippy::collapsible_if)]
                    if !is_finder_noise {
                        if let Some(stats) = stats {
                            stats.record_request(true, body_bytes);
                        }
                    }
                }
                Err(_) => {
                    if let Some(stats) = stats {
                        stats.record_request(false, 0);
                    }
                }
            }
        }
        Err(e) => {
            let is_finder_noise = matches!(e, AppError::NotFound)
                && request_method == "PROPFIND"
                && crate::utils::is_macos_finder_noise_path(&request_path);
            send_error_response_async(&mut stream, e, &log_prefix).await;
            #[allow(clippy::collapsible_if)]
            if !is_finder_noise {
                if let Some(stats) = stats {
                    stats.record_request(false, 0);
                }
            }
        }
    }

    if let Some(path) = cleanup_path {
        let _ = tokio::fs::remove_file(path).await;
    }
}

fn log_request_line(log_prefix: &str, method: &str, path: &str, status_code: u16) {
    let path_only = path.split('?').next().unwrap_or(path);
    if is_monitor_path(path_only) {
        monitor_request_log_rate_limited(method, status_code);
        return;
    }
    // Suppress macOS Finder noise (._files, .Spotlight, .AU.*, etc.) to TRACE
    // level to keep logs clean. These are harmless 404s from Finder probing.
    if status_code == 404 && crate::utils::is_macos_finder_noise_path(path_only) {
        trace!("{log_prefix} {method} {path} -> {status_code} (finder noise)");
        return;
    }
    info!("{log_prefix} {method} {path} -> {status_code}");
}

fn is_monitor_path(path: &str) -> bool {
    let bp = crate::templates::base_path();
    if bp.is_empty() {
        path == "/monitor" || path.starts_with("/_irondrop/monitor")
    } else {
        path == format!("{bp}/monitor")
            || path.starts_with(&format!("{bp}/_irondrop/monitor"))
            || path == "/monitor"
            || path.starts_with("/_irondrop/monitor")
    }
}

fn monitor_request_log_rate_limited(method: &str, status_code: u16) {
    static STATE: OnceLock<Mutex<(Instant, u64)>> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        let now = Instant::now();
        let initial = now.checked_sub(Duration::from_secs(3600)).unwrap_or(now);
        Mutex::new((initial, 0))
    });
    if let Ok(mut st) = state.lock() {
        st.1 += 1;
        if st.0.elapsed() >= Duration::from_secs(45) {
            info!(
                "Monitor requests: method={method} status={status_code} count_since_last_log={}",
                st.1
            );
            st.0 = Instant::now();
            st.1 = 0;
        }
    }
}

async fn send_error_response_async<S>(stream: &mut S, error: AppError, log_prefix: &str)
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let (status_code, status_text) = match error {
        AppError::NotFound => (404, "Not Found"),
        AppError::Forbidden => (403, "Forbidden"),
        AppError::BadRequest => (400, "Bad Request"),
        AppError::Unauthorized => (401, "Unauthorized"),
        AppError::MethodNotAllowed => (405, "Method Not Allowed"),
        AppError::PayloadTooLarge(_) => (413, "Payload Too Large"),
        AppError::InvalidFilename(_) => (400, "Bad Request"),
        AppError::UploadDiskFull(_) => (507, "Insufficient Storage"),
        AppError::UnsupportedMediaType(_) => (415, "Unsupported Media Type"),
        AppError::UploadDisabled => (403, "Forbidden"),
        _ => (500, "Internal Server Error"),
    };

    info!("{log_prefix} {status_code} {status_text}");

    let http_response = create_error_response(status_code, status_text);
    let mut headers = HashMap::new();
    for (k, v) in http_response.headers {
        headers.insert(k, v);
    }

    let response = Response {
        status_code: http_response.status_code,
        status_text: http_response.status_text,
        headers,
        body: ResponseBody::Binary(http_response.body),
    };

    let _ = send_response_async(stream, response, log_prefix).await;
}

async fn send_response_async<S>(
    stream: &mut S,
    response: Response,
    log_prefix: &str,
) -> Result<u64, std::io::Error>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let mut response_str = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status_code, response.status_text
    );

    response_str.push_str(&format!("Server: irondrop/{}\r\n", crate::VERSION));
    response_str.push_str("Connection: close\r\n");

    for (key, value) in &response.headers {
        response_str.push_str(&format!("{key}: {value}\r\n"));
    }

    let has_content_length = response
        .headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("content-length"));
    if !has_content_length {
        let length_opt = match &response.body {
            ResponseBody::Text(text) => Some(text.len()),
            ResponseBody::StaticText(text) => Some(text.len()),
            ResponseBody::Binary(bytes) => Some(bytes.len()),
            ResponseBody::StaticBinary(bytes) => Some(bytes.len()),
            ResponseBody::Stream(stream_body) => Some(stream_body.length as usize),
            ResponseBody::AsyncStream(_) => None,
        };
        if let Some(length) = length_opt {
            response_str.push_str(&format!("Content-Length: {length}\r\n"));
        } else {
            response_str.push_str("Transfer-Encoding: chunked\r\n");
        }
    }

    response_str.push_str("\r\n");
    stream.write_all(response_str.as_bytes()).await?;

    let mut body_sent: u64 = 0;
    match response.body {
        ResponseBody::Text(text) => {
            let bytes = text.as_bytes();
            stream.write_all(bytes).await?;
            body_sent += bytes.len() as u64;
        }
        ResponseBody::StaticText(text) => {
            let bytes = text.as_bytes();
            stream.write_all(bytes).await?;
            body_sent += bytes.len() as u64;
        }
        ResponseBody::Binary(bytes) => {
            stream.write_all(&bytes).await?;
            body_sent += bytes.len() as u64;
        }
        ResponseBody::StaticBinary(bytes) => {
            stream.write_all(bytes).await?;
            body_sent += bytes.len() as u64;
        }
        ResponseBody::Stream(stream_body) => {
            use tokio::io::AsyncSeekExt;
            let mut file = tokio::fs::File::open(&stream_body.path).await?;
            file.seek(std::io::SeekFrom::Start(stream_body.offset))
                .await?;
            // Read at least 64 KiB per syscall for large files to cut async
            // scheduling and syscall overhead, but never buffer more than the
            // bytes still left to send. A larger user-configured chunk size is
            // still honoured.
            const MIN_STREAM_BUFFER: usize = 64 * 1024;
            let buffer_size = stream_body
                .chunk_size
                .max(MIN_STREAM_BUFFER)
                .min(stream_body.length.max(1) as usize);
            let mut remaining = stream_body.length;
            let mut buffer = vec![0; buffer_size];
            loop {
                if remaining == 0 {
                    break;
                }
                let want = (buffer.len() as u64).min(remaining) as usize;
                let bytes_read = file.read(&mut buffer[..want]).await?;
                if bytes_read == 0 {
                    break;
                }
                stream.write_all(&buffer[..bytes_read]).await?;
                body_sent += bytes_read as u64;
                remaining -= bytes_read as u64;
            }
        }
        ResponseBody::AsyncStream(mut receiver) => {
            while let Some(chunk) = receiver.recv().await {
                if chunk.is_empty() {
                    continue;
                }
                let hex_size = format!("{:X}\r\n", chunk.len());
                stream.write_all(hex_size.as_bytes()).await?;
                stream.write_all(&chunk).await?;
                stream.write_all(b"\r\n").await?;
                body_sent += chunk.len() as u64;
            }
            stream.write_all(b"0\r\n\r\n").await?;
        }
    }

    stream.flush().await?;
    trace!("{log_prefix} sent {body_sent} bytes");
    Ok(body_sent)
}

async fn read_with_timeout<S>(stream: &mut S, buf: &mut [u8]) -> Result<usize, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    match tokio::time::timeout(Duration::from_secs(30), stream.read(buf)).await {
        Ok(result) => result.map_err(AppError::Io),
        Err(_) => Err(AppError::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "read timeout",
        ))),
    }
}

async fn read_headers_with_remaining_async<S>(stream: &mut S) -> Result<(String, Vec<u8>), AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = vec![0; MAX_HEADERS_SIZE];
    let mut total_read = 0;

    loop {
        let bytes_read = read_with_timeout(stream, &mut buffer[total_read..]).await?;
        if bytes_read == 0 {
            if total_read == 0 {
                return Err(AppError::BadRequest);
            }
            break;
        }
        total_read += bytes_read;

        let double_crlf = b"\r\n\r\n";
        let double_lf = b"\n\n";

        if let Some(pos) = buffer[0..total_read]
            .windows(4)
            .position(|window| window == double_crlf)
        {
            let headers_end = pos;
            let body_start = pos + 4;
            let headers_data =
                std::str::from_utf8(&buffer[0..headers_end]).map_err(|_| AppError::BadRequest)?;
            let remaining_bytes = buffer[body_start..total_read].to_vec();
            return Ok((headers_data.to_string(), remaining_bytes));
        }

        if let Some(pos) = buffer[0..total_read]
            .windows(2)
            .position(|window| window == double_lf)
        {
            let headers_end = pos;
            let body_start = pos + 2;
            let headers_data =
                std::str::from_utf8(&buffer[0..headers_end]).map_err(|_| AppError::BadRequest)?;
            let remaining_bytes = buffer[body_start..total_read].to_vec();
            return Ok((headers_data.to_string(), remaining_bytes));
        }

        if total_read >= buffer.len() {
            return Err(AppError::BadRequest);
        }
    }

    let data = std::str::from_utf8(&buffer[0..total_read]).map_err(|_| AppError::BadRequest)?;
    Ok((data.to_string(), Vec::new()))
}

async fn read_request_body_async<S>(
    stream: &mut S,
    headers: &HashMap<String, String>,
    remaining_bytes: Vec<u8>,
) -> Result<Option<RequestBody>, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let has_content_length = headers.contains_key("content-length");
    let has_chunked_transfer = Request::has_chunked_transfer_encoding(headers);

    if has_content_length && has_chunked_transfer {
        return Err(AppError::BadRequest);
    }

    if has_chunked_transfer {
        let body = read_chunked_body_async(stream, remaining_bytes).await?;
        return Ok(Some(body));
    }

    let content_length = match headers.get("content-length") {
        Some(length_str) => length_str
            .parse::<usize>()
            .map_err(|_| AppError::BadRequest)?,
        None => return Ok(None),
    };

    if content_length == 0 {
        return Ok(Some(RequestBody::Memory(Vec::new())));
    }

    if content_length > MAX_REQUEST_BODY_SIZE {
        return Err(AppError::PayloadTooLarge(MAX_REQUEST_BODY_SIZE as u64));
    }

    if content_length <= STREAM_TO_DISK_THRESHOLD {
        let body = read_body_to_memory_async(stream, content_length, remaining_bytes).await?;
        Ok(Some(RequestBody::Memory(body)))
    } else {
        let (path, size) = read_body_to_disk_async(stream, content_length, remaining_bytes).await?;
        Ok(Some(RequestBody::File { path, size }))
    }
}

async fn read_chunked_body_async<S>(
    stream: &mut S,
    remaining_bytes: Vec<u8>,
) -> Result<RequestBody, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    const CHUNK_LINE_LIMIT: usize = 8 * 1024;

    let mut pending = PendingBuffer::new(remaining_bytes);
    let mut total_size: usize = 0;
    let mut memory_body: Vec<u8> = Vec::new();
    let mut file_sink: Option<(PathBuf, tokio::fs::File)> = None;

    loop {
        let line = read_crlf_line_async(stream, &mut pending, CHUNK_LINE_LIMIT).await?;
        let line_str = std::str::from_utf8(&line).map_err(|_| AppError::BadRequest)?;
        let size_token = line_str
            .split(';')
            .next()
            .ok_or(AppError::BadRequest)?
            .trim();
        if size_token.is_empty() {
            return Err(AppError::BadRequest);
        }

        let chunk_size = usize::from_str_radix(size_token, 16).map_err(|_| AppError::BadRequest)?;
        if chunk_size == 0 {
            consume_chunked_trailers_async(stream, &mut pending).await?;
            break;
        }

        let next_total = total_size
            .checked_add(chunk_size)
            .ok_or(AppError::PayloadTooLarge(MAX_REQUEST_BODY_SIZE as u64))?;
        if next_total > MAX_REQUEST_BODY_SIZE {
            return Err(AppError::PayloadTooLarge(MAX_REQUEST_BODY_SIZE as u64));
        }

        let chunk_data = read_exact_from_buffer_async(stream, &mut pending, chunk_size).await?;
        consume_expected_crlf_async(stream, &mut pending).await?;

        if file_sink.is_none() && next_total <= STREAM_TO_DISK_THRESHOLD {
            memory_body.extend_from_slice(&chunk_data);
        } else {
            if file_sink.is_none() {
                let (temp_path, mut temp_file) = create_temp_body_file_async().await?;
                if !memory_body.is_empty() {
                    temp_file.write_all(&memory_body).await.map_err(|e| {
                        let _ = std::fs::remove_file(&temp_path);
                        AppError::from(e)
                    })?;
                    memory_body.clear();
                }
                file_sink = Some((temp_path, temp_file));
            }
            if let Some((temp_path, temp_file)) = file_sink.as_mut() {
                temp_file.write_all(&chunk_data).await.map_err(|e| {
                    let _ = std::fs::remove_file(temp_path);
                    AppError::from(e)
                })?;
            }
        }

        total_size = next_total;
    }

    if let Some((temp_path, temp_file)) = file_sink.as_mut() {
        temp_file.sync_all().await.map_err(|e| {
            let _ = std::fs::remove_file(temp_path);
            AppError::from(e)
        })?;
    }

    if let Some((temp_path, _)) = file_sink {
        Ok(RequestBody::File {
            path: temp_path,
            size: total_size as u64,
        })
    } else {
        Ok(RequestBody::Memory(memory_body))
    }
}

async fn create_temp_body_file_async() -> Result<(PathBuf, tokio::fs::File), AppError> {
    let temp_filename = format!(
        "irondrop_request_{}_{:x}_{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let temp_path = std::env::temp_dir().join(temp_filename);
    let temp_file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)
        .await
        .map_err(|e| {
            error!("Failed to create temporary file {temp_path:?}: {e}");
            AppError::from(e)
        })?;
    Ok((temp_path, temp_file))
}

async fn read_crlf_line_async<S>(
    stream: &mut S,
    pending: &mut PendingBuffer,
    max_line_len: usize,
) -> Result<Vec<u8>, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    loop {
        if let Some(pos) = pending.as_slice().windows(2).position(|w| w == b"\r\n") {
            let line = pending.take(pos);
            pending.discard(2);
            return Ok(line);
        }

        if pending.len() > max_line_len + 2 {
            return Err(AppError::BadRequest);
        }

        let mut buffer = [0u8; 8192];
        let n = read_with_timeout(stream, &mut buffer).await?;
        if n == 0 {
            return Err(AppError::BadRequest);
        }
        pending.extend_from_slice(&buffer[..n]);
    }
}

async fn read_exact_from_buffer_async<S>(
    stream: &mut S,
    pending: &mut PendingBuffer,
    count: usize,
) -> Result<Vec<u8>, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    while pending.len() < count {
        let mut buffer = [0u8; 8192];
        let n = read_with_timeout(stream, &mut buffer).await?;
        if n == 0 {
            return Err(AppError::BadRequest);
        }
        pending.extend_from_slice(&buffer[..n]);
    }
    Ok(pending.take(count))
}

async fn consume_expected_crlf_async<S>(
    stream: &mut S,
    pending: &mut PendingBuffer,
) -> Result<(), AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let crlf = read_exact_from_buffer_async(stream, pending, 2).await?;
    if crlf != b"\r\n" {
        return Err(AppError::BadRequest);
    }
    Ok(())
}

async fn consume_chunked_trailers_async<S>(
    stream: &mut S,
    pending: &mut PendingBuffer,
) -> Result<(), AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut total_trailer_size = 0usize;
    loop {
        let line = read_crlf_line_async(stream, pending, MAX_HEADERS_SIZE).await?;
        total_trailer_size += line.len() + 2;
        if total_trailer_size > MAX_HEADERS_SIZE {
            return Err(AppError::BadRequest);
        }
        if line.is_empty() {
            break;
        }
    }
    Ok(())
}

async fn read_body_to_memory_async<S>(
    stream: &mut S,
    content_length: usize,
    remaining_bytes: Vec<u8>,
) -> Result<Vec<u8>, AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut body = Vec::with_capacity(content_length);
    let bytes_from_headers = remaining_bytes.len().min(content_length);
    body.extend_from_slice(&remaining_bytes[..bytes_from_headers]);
    let bytes_needed = content_length - bytes_from_headers;

    if bytes_needed > 0 {
        let mut bytes_read = 0;
        let chunk_size = 8192;
        let mut buffer = vec![0; chunk_size];
        while bytes_read < bytes_needed {
            let to_read = (bytes_needed - bytes_read).min(chunk_size);
            let n = read_with_timeout(stream, &mut buffer[..to_read]).await?;
            if n == 0 {
                return Err(AppError::BadRequest);
            }
            body.extend_from_slice(&buffer[..n]);
            bytes_read += n;
        }
    }

    if body.len() != content_length {
        return Err(AppError::BadRequest);
    }
    Ok(body)
}

async fn read_body_to_disk_async<S>(
    stream: &mut S,
    content_length: usize,
    remaining_bytes: Vec<u8>,
) -> Result<(PathBuf, u64), AppError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let temp_filename = format!(
        "irondrop_request_{}_{:x}_{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );

    let temp_path = std::env::temp_dir().join(&temp_filename);
    let mut temp_file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)
        .await
        .map_err(|e| {
            error!("Failed to create temporary file {temp_path:?}: {e}");
            AppError::from(e)
        })?;

    let mut total_written: usize = 0;
    if !remaining_bytes.is_empty() {
        let bytes_to_write = remaining_bytes.len().min(content_length);
        temp_file
            .write_all(&remaining_bytes[..bytes_to_write])
            .await
            .map_err(|e| {
                let _ = std::fs::remove_file(&temp_path);
                AppError::from(e)
            })?;
        total_written += bytes_to_write;
    }

    let bytes_needed = content_length - total_written;
    if bytes_needed > 0 {
        let mut bytes_read = 0usize;
        let chunk_size = 64 * 1024;
        let mut buffer = vec![0; chunk_size];
        while bytes_read < bytes_needed {
            let to_read = (bytes_needed - bytes_read).min(chunk_size);
            let n = read_with_timeout(stream, &mut buffer[..to_read]).await?;
            if n == 0 {
                let _ = std::fs::remove_file(&temp_path);
                return Err(AppError::BadRequest);
            }
            temp_file.write_all(&buffer[..n]).await.map_err(|e| {
                let _ = std::fs::remove_file(&temp_path);
                AppError::from(e)
            })?;
            bytes_read += n;
            total_written += n;
        }
    }

    if total_written != content_length {
        let _ = std::fs::remove_file(&temp_path);
        return Err(AppError::BadRequest);
    }

    temp_file.sync_all().await.map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        AppError::from(e)
    })?;

    Ok((temp_path, total_written as u64))
}

#[cfg(test)]
mod perf_tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, duplex};

    #[tokio::test]
    #[ignore]
    async fn perf_chunked_body_parsing() {
        let chunk = vec![b'a'; 64 * 1024];
        let mut payload = Vec::new();
        for _ in 0..128 {
            payload.extend_from_slice(format!("{:X}\r\n", chunk.len()).as_bytes());
            payload.extend_from_slice(&chunk);
            payload.extend_from_slice(b"\r\n");
        }
        payload.extend_from_slice(b"0\r\n\r\n");

        let (mut writer, mut reader) = duplex(payload.len() + 1024);
        writer.write_all(&payload).await.unwrap();
        drop(writer);

        let start = Instant::now();
        let body = read_chunked_body_async(&mut reader, Vec::new())
            .await
            .unwrap();
        let elapsed_ms = start.elapsed().as_millis();

        match body {
            RequestBody::File { size, .. } => {
                assert_eq!(size, (64 * 1024 * 128) as u64);
            }
            RequestBody::Memory(data) => panic!("expected file-backed body, got {}", data.len()),
        }

        println!(
            "PERF chunked_body_parse size_bytes={} elapsed_ms={}",
            64 * 1024 * 128,
            elapsed_ms
        );
    }
}
