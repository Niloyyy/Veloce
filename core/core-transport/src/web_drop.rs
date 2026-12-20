use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use core_protocol::ConnectionType;
use rand::RngCore;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::discovery::local_lan_addrs_with_overrides;
use crate::error::{Result, TransportError};
use crate::transfer::{TransferDirection, TransferProgress, TransferSummary};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const IO_CHUNK_SIZE: usize = 256 * 1024;
const MAX_CONCURRENT_CONNS: usize = 16;
const MAX_TEXT_CLIP_BYTES: usize = 256 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(120);

/// Mode of an active Browser Web Drop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebDropMode {
    Send,
    Receive,
}

impl WebDropMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Receive => "receive",
        }
    }
}

/// Summary of an individual file offered over Browser Web Drop.
#[derive(Debug, Clone)]
pub struct WebDropFileEntry {
    pub relative_path: String,
    pub size: u64,
}

/// Backing source for a file served by Browser Web Drop (`Path` or open zero-copy `File` slice).
pub enum WebDropSource {
    Path(PathBuf),
    Descriptor {
        file: Arc<File>,
        offset: u64,
        size: u64,
    },
}

/// Input item for starting a Browser Web Drop send session.
pub struct WebDropSendItem {
    pub name: String,
    pub source: WebDropSource,
}

/// Metadata describing a running Browser Web Drop session.
#[derive(Debug, Clone)]
pub struct WebDropInfo {
    pub session_id: String,
    pub mode: WebDropMode,
    pub url: String,
    pub alternate_urls: Vec<String>,
    pub port: u16,
    pub pin: Option<String>,
    pub file_count: u32,
    pub total_size: u64,
    pub files: Vec<WebDropFileEntry>,
}

/// Asynchronous transfer telemetry emitted by Browser Web Drop into `VeloceEngine`.
#[derive(Debug, Clone)]
pub enum WebDropEvent {
    Progress(TransferProgress),
    Completed {
        transfer_id: String,
        direction: TransferDirection,
        summary: TransferSummary,
    },
    Failed {
        transfer_id: String,
        direction: TransferDirection,
        error: String,
    },
}

#[derive(Clone)]
struct ServedFile {
    name: String,
    size: u64,
    mime: &'static str,
    source: Arc<ServedSource>,
}

enum ServedSource {
    Path(PathBuf),
    Descriptor { file: Arc<File>, offset: u64 },
}

enum DropState {
    Send {
        files: Vec<ServedFile>,
        text: Option<String>,
    },
    Receive {
        output_dir: PathBuf,
    },
}

struct SharedDrop {
    device_name: String,
    token: String,
    pin: Option<String>,
    state: DropState,
    events_tx: mpsc::UnboundedSender<WebDropEvent>,
    active: Mutex<HashMap<String, CancellationToken>>,
}

fn random_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

// One request per HTTP connection. Dropping a running request (including
// server stop) must always end its progress card and release its handle.
struct WebTransfer<'a> {
    ctx: &'a SharedDrop,
    id: String,
    direction: TransferDirection,
    cancel: CancellationToken,
}

impl<'a> WebTransfer<'a> {
    fn new(ctx: &'a SharedDrop, direction: TransferDirection) -> Self {
        let kind = match direction {
            TransferDirection::Send => "send",
            TransferDirection::Receive => "recv",
        };
        let id = format!("web-{kind}-{}", random_id());
        let cancel = CancellationToken::new();
        ctx.active
            .lock()
            .expect("web transfers")
            .insert(id.clone(), cancel.clone());
        Self {
            ctx,
            id,
            direction,
            cancel,
        }
    }

    // Cancellation and final publication compete for the same registration.
    // Once publishing begins we can no longer promise to discard the file.
    fn finish(&self) -> Result<()> {
        let mut active = self.ctx.active.lock().expect("web transfers");
        if self.cancel.is_cancelled() {
            return Err(TransportError::Cancelled("cancelled by user".into()));
        }
        active.remove(&self.id);
        Ok(())
    }

    async fn run(&self, operation: impl std::future::Future<Output = Result<()>>) -> Result<()> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Ok(()),
            result = operation => {
                // HEAD and validation responses never start a transfer.
                if self.ctx.active.lock().expect("web transfers").remove(&self.id).is_some() {
                    if let Err(error) = &result {
                        let _ = self.ctx.events_tx.send(WebDropEvent::Failed {
                            transfer_id: self.id.clone(),
                            direction: self.direction,
                            error: error.to_string(),
                        });
                    }
                }
                result
            },
        }
    }
}

impl Drop for WebTransfer<'_> {
    fn drop(&mut self) {
        if self
            .ctx
            .active
            .lock()
            .expect("web transfers")
            .remove(&self.id)
            .is_some()
        {
            let _ = self.ctx.events_tx.send(WebDropEvent::Failed {
                transfer_id: self.id.clone(),
                direction: self.direction,
                error: "Web transfer cancelled".into(),
            });
        }
    }
}

/// Ephemeral, token-gated local HTTP server enabling zero-install browser downloads and uploads
/// across LAN / Wi-Fi / Hotspot devices.
pub struct WebDropServer {
    info: WebDropInfo,
    shared: Arc<SharedDrop>,
    cancel: CancellationToken,
}

impl Drop for WebDropServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl WebDropServer {
    pub fn info(&self) -> &WebDropInfo {
        &self.info
    }

    pub fn cancel_transfer(&self, id: &str) -> bool {
        let active = self.shared.active.lock().expect("web transfers");
        let Some(token) = active.get(id) else {
            return false;
        };
        if token.is_cancelled() {
            return false;
        }
        token.cancel();
        true
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// Starts a Browser Web Drop **Send** server serving files, folders, descriptors, and/or text.
    pub async fn start_send(
        device_name: String,
        items: Vec<WebDropSendItem>,
        text: Option<String>,
        pin: Option<String>,
        override_lan_addrs: &[IpAddr],
        events_tx: mpsc::UnboundedSender<WebDropEvent>,
    ) -> Result<Self> {
        let clean_text = text.and_then(|t| {
            let trimmed = t.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        let served = tokio::task::spawn_blocking(move || collect_served_files(items))
            .await
            .map_err(|e| TransportError::Connection(e.to_string()))??;

        if served.is_empty() && clean_text.is_none() {
            return Err(TransportError::Connection(
                "Select at least one file or enter text to share via browser link".into(),
            ));
        }

        let files_meta: Vec<WebDropFileEntry> = served
            .iter()
            .map(|f| WebDropFileEntry {
                relative_path: f.name.clone(),
                size: f.size,
            })
            .collect();
        let total_size: u64 = served.iter().map(|f| f.size).sum();
        let file_count = served.len() as u32;

        Self::start_inner(
            device_name,
            WebDropMode::Send,
            DropState::Send {
                files: served,
                text: clean_text,
            },
            pin,
            override_lan_addrs,
            files_meta,
            file_count,
            total_size,
            events_tx,
        )
        .await
    }

    /// Starts a Browser Web Drop **Receive** server accepting file and text uploads into `output_dir`.
    pub async fn start_receive(
        device_name: String,
        output_dir: PathBuf,
        pin: Option<String>,
        override_lan_addrs: &[IpAddr],
        events_tx: mpsc::UnboundedSender<WebDropEvent>,
    ) -> Result<Self> {
        tokio::fs::create_dir_all(&output_dir).await?;
        Self::start_inner(
            device_name,
            WebDropMode::Receive,
            DropState::Receive { output_dir },
            pin,
            override_lan_addrs,
            Vec::new(),
            0,
            0,
            events_tx,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        device_name: String,
        mode: WebDropMode,
        state: DropState,
        pin: Option<String>,
        override_lan_addrs: &[IpAddr],
        files: Vec<WebDropFileEntry>,
        file_count: u32,
        total_size: u64,
        events_tx: mpsc::UnboundedSender<WebDropEvent>,
    ) -> Result<Self> {
        let clean_pin = pin.and_then(|p| {
            let trimmed = p.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.chars().take(16).collect())
            }
        });

        let listener = bind_web_listener().await?;
        let port = listener.local_addr()?.port();

        let mut token_bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut token_bytes);
        let token = hex::encode(token_bytes);
        let session_id = format!("web-{}", &token[..12]);

        let urls = build_candidate_urls(port, &token, override_lan_addrs);
        let primary_url = urls
            .first()
            .cloned()
            .unwrap_or_else(|| format!("http://127.0.0.1:{port}/{token}"));
        let alternate_urls = if urls.len() > 1 {
            urls[1..].to_vec()
        } else {
            Vec::new()
        };

        let shared = Arc::new(SharedDrop {
            device_name,
            token,
            pin: clean_pin.clone(),
            state,
            events_tx,
            active: Mutex::new(HashMap::new()),
        });
        let cancel = CancellationToken::new();
        let loop_cancel = cancel.clone();
        let server_state = Arc::clone(&shared);
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = loop_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let ctx = Arc::clone(&shared);
                        let conn_cancel = loop_cancel.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = tokio::select! {
                                _ = conn_cancel.cancelled() => Ok(()),
                                res = handle_connection(stream, ctx) => res,
                            };
                        });
                    }
                }
            }
        });

        let info = WebDropInfo {
            session_id,
            mode,
            url: primary_url,
            alternate_urls,
            port,
            pin: clean_pin,
            file_count,
            total_size,
            files,
        };

        Ok(Self {
            info,
            cancel,
            shared: server_state,
        })
    }
}

async fn bind_web_listener() -> Result<TcpListener> {
    if let Ok(listener) = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).await {
        return Ok(listener);
    }
    Ok(TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)).await?)
}

fn build_candidate_urls(port: u16, token: &str, override_lan_addrs: &[IpAddr]) -> Vec<String> {
    let addrs = local_lan_addrs_with_overrides(port, override_lan_addrs);
    let mut urls = Vec::new();
    // Prefer IPv4 LAN addresses first for maximum compatibility with phone cameras & browsers.
    for addr in addrs.iter().filter(|a| a.is_ipv4()) {
        let url = format!("http://{}:{port}/{token}", addr.ip());
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    for addr in addrs.iter().filter(|a| a.is_ipv6()) {
        let url = format!("http://[{}]:{port}/{token}", addr.ip());
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    if urls.is_empty() {
        urls.push(format!("http://127.0.0.1:{port}/{token}"));
    }
    urls
}

fn collect_served_files(items: Vec<WebDropSendItem>) -> Result<Vec<ServedFile>> {
    let mut out = Vec::new();
    for item in items {
        match item.source {
            WebDropSource::Descriptor { file, offset, size } => {
                let name = sanitize_filename(&item.name);
                let mime = guess_mime(&name);
                out.push(ServedFile {
                    name,
                    size,
                    mime,
                    source: Arc::new(ServedSource::Descriptor { file, offset }),
                });
            }
            WebDropSource::Path(path) => {
                let meta = fs::metadata(&path)?;
                if meta.is_file() {
                    let raw_name = if item.name.trim().is_empty() {
                        path.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("file")
                            .to_string()
                    } else {
                        item.name
                    };
                    let name = sanitize_filename(&raw_name);
                    let mime = guess_mime(&name);
                    out.push(ServedFile {
                        name,
                        size: meta.len(),
                        mime,
                        source: Arc::new(ServedSource::Path(path)),
                    });
                } else if meta.is_dir() {
                    let root_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("folder")
                        .to_string();
                    collect_dir_files(&path, &root_name, &mut out)?;
                }
            }
        }
    }
    Ok(out)
}

fn collect_dir_files(dir: &Path, prefix: &str, out: &mut Vec<ServedFile>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let seg = entry.file_name().to_string_lossy().to_string();
        if meta.is_file() {
            let display = format!("{prefix}/{seg}");
            let safe_leaf = sanitize_filename(&seg);
            let mime = guess_mime(&safe_leaf);
            out.push(ServedFile {
                name: display,
                size: meta.len(),
                mime,
                source: Arc::new(ServedSource::Path(path)),
            });
        } else if meta.is_dir() {
            collect_dir_files(&path, &format!("{prefix}/{seg}"), out)?;
        }
    }
    Ok(())
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, key: &str) -> Option<String> {
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == key {
                    return Some(percent_decode(v));
                }
            }
        }
        None
    }

    fn cookie_param(&self, key: &str) -> Option<String> {
        let cookie_hdr = self.header("cookie")?;
        for part in cookie_hdr.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == key {
                    return Some(percent_decode(v.trim()));
                }
            }
        }
        None
    }
}

async fn read_request_head(reader: &mut BufReader<TcpStream>) -> Result<Option<ParsedRequest>> {
    let mut total_read = 0usize;
    let mut request_line = String::new();
    let n = tokio::time::timeout(HEADER_TIMEOUT, reader.read_line(&mut request_line))
        .await
        .map_err(|_| TransportError::Timeout("HTTP header read timeout".into()))??;
    if n == 0 {
        return Ok(None);
    }
    total_read += n;
    if total_read > MAX_HEADER_BYTES {
        return Err(TransportError::Connection("HTTP header too large".into()));
    }

    let trimmed_line = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| TransportError::Connection("missing HTTP method".into()))?
        .to_string();
    let raw_target = parts
        .next()
        .ok_or_else(|| TransportError::Connection("missing HTTP target".into()))?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(HEADER_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| TransportError::Timeout("HTTP header read timeout".into()))??;
        if read == 0 {
            break;
        }
        total_read += read;
        if total_read > MAX_HEADER_BYTES {
            return Err(TransportError::Connection("HTTP header too large".into()));
        }
        let clean = line.trim_end_matches(['\r', '\n']);
        if clean.is_empty() {
            break;
        }
        if let Some((k, v)) = clean.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }

    Ok(Some(ParsedRequest {
        method,
        path,
        query,
        headers,
    }))
}

async fn handle_connection(stream: TcpStream, ctx: Arc<SharedDrop>) -> Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let Some(req) = read_request_head(&mut reader).await? else {
        return Ok(());
    };

    // Route strictly under `/<token>` (constant-time comparison).
    let trimmed_path = req.path.trim_start_matches('/');
    let (candidate_token, subpath) = match trimmed_path.split_once('/') {
        Some((tok, rest)) => (tok, rest),
        None => (trimmed_path, ""),
    };
    if !constant_time_eq(candidate_token.as_bytes(), ctx.token.as_bytes()) {
        write_simple_response(
            reader.get_mut(),
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"Not found",
            None,
        )
        .await?;
        return Ok(());
    }

    // Handle PIN authentication if configured.
    if let Some(ref expected_pin) = ctx.pin {
        if req.method == "POST" && subpath == "auth" {
            return handle_pin_auth(&mut reader, &req, &ctx, expected_pin).await;
        }
        let supplied = req
            .header("x-veloce-pin")
            .map(ToOwned::to_owned)
            .or_else(|| req.cookie_param("veloce_pin"))
            .or_else(|| req.query_param("pin"));

        let authorized = supplied
            .as_deref()
            .is_some_and(|p| constant_time_eq(p.as_bytes(), expected_pin.as_bytes()));
        if !authorized {
            if req.method == "GET" && subpath.is_empty() {
                let html = render_pin_page(&ctx.device_name, &ctx.token, false);
                write_html_response(reader.get_mut(), "200 OK", &html, None).await?;
            } else {
                write_simple_response(
                    reader.get_mut(),
                    "401 Unauthorized",
                    "text/plain; charset=utf-8",
                    b"PIN required",
                    None,
                )
                .await?;
            }
            return Ok(());
        }
    }

    match &ctx.state {
        DropState::Send { files, text } => match (req.method.as_str(), subpath) {
            ("GET", "") => {
                let html = render_send_page(&ctx.device_name, &ctx.token, files, text.as_deref());
                write_html_response(reader.get_mut(), "200 OK", &html, None).await?;
            }
            ("GET" | "HEAD", p) if p.starts_with("download/") => {
                let idx_str = p.trim_start_matches("download/");
                let Ok(idx) = idx_str.parse::<usize>() else {
                    write_simple_response(
                        reader.get_mut(),
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        b"File not found",
                        None,
                    )
                    .await?;
                    return Ok(());
                };
                let Some(file) = files.get(idx) else {
                    write_simple_response(
                        reader.get_mut(),
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        b"File not found",
                        None,
                    )
                    .await?;
                    return Ok(());
                };
                let transfer = WebTransfer::new(&ctx, TransferDirection::Send);
                transfer
                    .run(serve_file_download(
                        reader.get_mut(),
                        &req,
                        file,
                        &ctx,
                        req.method == "HEAD",
                        &transfer,
                    ))
                    .await?;
            }
            ("GET" | "HEAD", "download-all.zip") => {
                if files.is_empty() {
                    write_simple_response(
                        reader.get_mut(),
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        b"No files to archive",
                        None,
                    )
                    .await?;
                } else {
                    let transfer = WebTransfer::new(&ctx, TransferDirection::Send);
                    transfer
                        .run(serve_zip_download(
                            reader.get_mut(),
                            files,
                            &ctx,
                            req.method == "HEAD",
                            &transfer,
                        ))
                        .await?;
                }
            }
            _ => {
                write_simple_response(
                    reader.get_mut(),
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"Not found",
                    None,
                )
                .await?;
            }
        },
        DropState::Receive { output_dir } => match (req.method.as_str(), subpath) {
            ("GET", "") => {
                let html = render_receive_page(&ctx.device_name, &ctx.token);
                write_html_response(reader.get_mut(), "200 OK", &html, None).await?;
            }
            ("POST", "upload") => {
                let transfer = WebTransfer::new(&ctx, TransferDirection::Receive);
                transfer
                    .run(handle_file_upload(
                        &mut reader,
                        &req,
                        output_dir,
                        &ctx,
                        &transfer,
                    ))
                    .await?;
            }
            ("POST", "text") => {
                handle_text_upload(&mut reader, &req, output_dir, &ctx).await?;
            }
            _ => {
                write_simple_response(
                    reader.get_mut(),
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"Not found",
                    None,
                )
                .await?;
            }
        },
    }

    Ok(())
}

async fn handle_pin_auth(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    ctx: &SharedDrop,
    expected_pin: &str,
) -> Result<()> {
    let content_len: usize = req
        .header("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
        .min(1024);
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).await?;
    }
    let body_str = String::from_utf8_lossy(&body);
    let submitted_pin = body_str
        .split('&')
        .find_map(|pair| pair.split_once('=').filter(|(k, _)| *k == "pin").map(|(_, v)| percent_decode(v)))
        .unwrap_or_default();

    if constant_time_eq(submitted_pin.trim().as_bytes(), expected_pin.as_bytes()) {
        let cookie = format!(
            "veloce_pin={}; Path=/{}; HttpOnly; SameSite=Strict",
            percent_encode(expected_pin),
            ctx.token
        );
        let resp = format!(
            "HTTP/1.1 303 See Other\r\nLocation: /{}\r\nSet-Cookie: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ctx.token, cookie
        );
        reader.get_mut().write_all(resp.as_bytes()).await?;
        reader.get_mut().flush().await?;
    } else {
        // Brief delay to deter brute-force PIN guessing.
        tokio::time::sleep(Duration::from_millis(350)).await;
        let html = render_pin_page(&ctx.device_name, &ctx.token, true);
        write_html_response(reader.get_mut(), "401 Unauthorized", &html, None).await?;
    }
    Ok(())
}

async fn serve_file_download(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    file: &ServedFile,
    ctx: &SharedDrop,
    head_only: bool,
    transfer: &WebTransfer<'_>,
) -> Result<()> {
    let total_size = file.size;
    let range = req.header("range").and_then(|h| parse_byte_range(h, total_size));
    if req.header("range").is_some() && range.is_none() && total_size > 0 {
        let resp = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total_size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    let (start, end, status) = match range {
        Some((s, e)) => (s, e, "206 Partial Content"),
        None => (0, total_size.saturating_sub(1), "200 OK"),
    };
    let send_len = if total_size == 0 {
        0
    } else {
        end - start + 1
    };

    let leaf = file
        .name
        .rsplit('/')
        .next()
        .unwrap_or("file");
    let ascii_fallback = ascii_filename(leaf);
    let utf8_encoded = percent_encode(leaf);
    let mut header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {mime}\r\n\
         Content-Length: {send_len}\r\n\
         Accept-Ranges: bytes\r\n\
         Content-Disposition: attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{utf8_encoded}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n",
        mime = file.mime,
    );
    if range.is_some() {
        header.push_str(&format!("Content-Range: bytes {start}-{end}/{total_size}\r\n"));
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes()).await?;
    if head_only || send_len == 0 {
        stream.flush().await?;
        return Ok(());
    }

    let transfer_id = transfer.id.clone();
    let total_chunks = send_len.div_ceil(IO_CHUNK_SIZE as u64).max(1) as u32;
    let started = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_INTERVAL;
    let mut sent = 0u64;
    let mut chunks = 0u32;

    let open_handle = match file.source.as_ref() {
        ServedSource::Path(path) => {
            let p = path.clone();
            let opened = tokio::task::spawn_blocking(move || File::open(p))
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))??;
            (Arc::new(opened), 0u64)
        }
        ServedSource::Descriptor { file, offset } => (Arc::clone(file), *offset),
    };

    let mut pos = start;
    while sent < send_len {
        let to_read = ((send_len - sent).min(IO_CHUNK_SIZE as u64)) as usize;
        let handle = Arc::clone(&open_handle.0);
        let read_offset = open_handle.1 + pos;
        let chunk = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; to_read];
            read_exact_at(&handle, read_offset, &mut buf)?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))??;

        if let Err(err) = stream.write_all(&chunk).await {
            transfer.finish()?;
            let _ = ctx.events_tx.send(WebDropEvent::Failed {
                transfer_id,
                direction: TransferDirection::Send,
                error: format!("Browser disconnected during download: {err}"),
            });
            return Err(err.into());
        }
        sent += chunk.len() as u64;
        pos += chunk.len() as u64;
        chunks = chunks.saturating_add(1).min(total_chunks);

        let now = Instant::now();
        if sent == send_len || now.duration_since(last_emit) >= PROGRESS_INTERVAL {
            let elapsed = now.duration_since(started);
            let speed = sent as f64 / elapsed.as_secs_f64().max(0.001);
            let _ = ctx.events_tx.send(WebDropEvent::Progress(TransferProgress {
                transfer_id: transfer_id.clone(),
                direction: TransferDirection::Send,
                bytes_transferred: sent,
                total_bytes: send_len,
                chunks_verified: chunks,
                total_chunks,
                speed_bytes_per_sec: speed,
                eta_seconds: (send_len - sent) as f64 / speed.max(1.0),
                elapsed_ms: elapsed.as_millis() as u64,
                connection_type: ConnectionType::Lan,
            }));
            last_emit = now;
        }
    }
    stream.flush().await?;

    let elapsed = started.elapsed();
    let speed = sent as f64 / elapsed.as_secs_f64().max(0.001);
    transfer.finish()?;
    let _ = ctx.events_tx.send(WebDropEvent::Completed {
        transfer_id: transfer_id.clone(),
        direction: TransferDirection::Send,
        summary: TransferSummary {
            transfer_id,
            total_bytes: sent,
            total_chunks,
            elapsed_ms: elapsed.as_millis() as u64,
            data_elapsed_ms: elapsed.as_millis() as u64,
            average_speed_bytes_per_sec: speed,
            steady_state_speed_bytes_per_sec: speed,
            finalized_paths: Vec::new(),
        },
    });
    Ok(())
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

fn current_dos_datetime() -> (u16, u16) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = (secs % 86_400) as u32;
    let hour = (sod / 3_600) as u16;
    let minute = ((sod % 3_600) / 60) as u16;
    let second = (sod % 60) as u16;

    // Howard Hinnant's civil-from-days algorithm (UTC Gregorian date).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u16;
    let year = (if month <= 2 { y + 1 } else { y }).clamp(1980, 2107) as u16;

    let dos_time = (hour << 11) | (minute << 5) | (second / 2);
    let dos_date = ((year - 1980) << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

fn sanitize_zip_entry_name(raw: &str) -> String {
    let mut parts = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        let cleaned: String = seg
            .chars()
            .map(|ch| {
                if ch.is_control() || ":<>?\"|*".contains(ch) {
                    '_'
                } else {
                    ch
                }
            })
            .collect();
        let trimmed = cleaned.trim().trim_end_matches([' ', '.']);
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    if parts.is_empty() {
        "file".into()
    } else {
        parts.join("/")
    }
}

fn deduplicate_zip_name(candidate: String, seen_lower: &mut HashSet<String>) -> String {
    if seen_lower.insert(candidate.to_ascii_lowercase()) {
        return candidate;
    }
    let (prefix, leaf) = match candidate.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, candidate.as_str()),
    };
    let (stem, ext) = leaf
        .rsplit_once('.')
        .filter(|(s, _)| !s.is_empty())
        .map_or((leaf, String::new()), |(s, e)| (s, format!(".{e}")));
    for idx in 1u64.. {
        let next_leaf = format!("{stem} ({idx}){ext}");
        let full = match prefix {
            Some(dir) => format!("{dir}/{next_leaf}"),
            None => next_leaf,
        };
        if seen_lower.insert(full.to_ascii_lowercase()) {
            return full;
        }
    }
    unreachable!()
}

fn zip_archive_filename(files: &[ServedFile]) -> String {
    let first_root = files.first().and_then(|f| {
        let norm = sanitize_zip_entry_name(&f.name);
        norm.split_once('/').map(|(root, _)| root.to_string())
    });
    if let Some(root) = first_root {
        let all_same_root = files.iter().all(|f| {
            let norm = sanitize_zip_entry_name(&f.name);
            norm.split_once('/')
                .is_some_and(|(r, _)| r.eq_ignore_ascii_case(&root))
        });
        if all_same_root && !root.is_empty() {
            return format!("{}.zip", sanitize_filename(&root));
        }
    }
    "veloce-files.zip".into()
}

struct ChunkedZipWriter<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    zip_offset: u64,
}

impl<'a> ChunkedZipWriter<'a> {
    fn new(stream: &'a mut TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(IO_CHUNK_SIZE),
            zip_offset: 0,
        }
    }

    fn offset(&self) -> u64 {
        self.zip_offset
    }

    async fn flush_chunk(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let header = format!("{:x}\r\n", self.buf.len());
        self.stream.write_all(header.as_bytes()).await?;
        self.stream.write_all(&self.buf).await?;
        self.stream.write_all(b"\r\n").await?;
        self.buf.clear();
        Ok(())
    }

    async fn write_zip(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.zip_offset += data.len() as u64;
        if self.buf.len() + data.len() > IO_CHUNK_SIZE {
            self.flush_chunk().await?;
        }
        if data.len() >= IO_CHUNK_SIZE {
            let header = format!("{:x}\r\n", data.len());
            self.stream.write_all(header.as_bytes()).await?;
            self.stream.write_all(data).await?;
            self.stream.write_all(b"\r\n").await?;
        } else {
            self.buf.extend_from_slice(data);
        }
        Ok(())
    }

    async fn finish(mut self) -> std::io::Result<()> {
        self.flush_chunk().await?;
        self.stream.write_all(b"0\r\n\r\n").await?;
        self.stream.flush().await
    }
}

struct ZipCentralEntry {
    name: String,
    crc32: u32,
    size: u64,
    local_offset: u64,
    need_zip64_size: bool,
}

async fn serve_zip_download(
    stream: &mut TcpStream,
    files: &[ServedFile],
    ctx: &SharedDrop,
    head_only: bool,
    transfer: &WebTransfer<'_>,
) -> Result<()> {
    let archive_name = zip_archive_filename(files);
    let ascii_fallback = ascii_filename(&archive_name);
    let utf8_encoded = percent_encode(&archive_name);
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/zip\r\n\
         Transfer-Encoding: chunked\r\n\
         Content-Disposition: attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{utf8_encoded}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes()).await?;
    if head_only {
        stream.flush().await?;
        return Ok(());
    }

    let transfer_id = transfer.id.clone();
    let total_payload: u64 = files.iter().map(|f| f.size).sum();
    let total_chunks = total_payload.div_ceil(IO_CHUNK_SIZE as u64).max(1) as u32;
    let started = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_INTERVAL;
    let mut sent_payload = 0u64;
    let mut chunks_done = 0u32;

    let (dos_time, dos_date) = current_dos_datetime();
    let mut writer = ChunkedZipWriter::new(stream);
    let mut seen_names = HashSet::with_capacity(files.len());
    let mut central_entries = Vec::with_capacity(files.len());

    for file in files {
        let entry_name = deduplicate_zip_name(sanitize_zip_entry_name(&file.name), &mut seen_names);
        let name_bytes = entry_name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap_or(u16::MAX);
        let name_slice = &name_bytes[..name_len as usize];
        let need_zip64_size = file.size >= u32::MAX as u64;
        let local_offset = writer.offset();

        // Local File Header (STORE + Data Descriptor bit 3 + UTF-8 bit 11).
        let mut lfh = Vec::with_capacity(30 + name_slice.len() + if need_zip64_size { 20 } else { 0 });
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        lfh.extend_from_slice(&(if need_zip64_size { 45u16 } else { 20u16 }).to_le_bytes());
        lfh.extend_from_slice(&0x0808u16.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes()); // STORE
        lfh.extend_from_slice(&dos_time.to_le_bytes());
        lfh.extend_from_slice(&dos_date.to_le_bytes());
        lfh.extend_from_slice(&0u32.to_le_bytes()); // crc32 in data descriptor
        lfh.extend_from_slice(&0u32.to_le_bytes()); // comp_size in data descriptor
        lfh.extend_from_slice(&0u32.to_le_bytes()); // uncomp_size in data descriptor
        lfh.extend_from_slice(&name_len.to_le_bytes());
        lfh.extend_from_slice(&(if need_zip64_size { 20u16 } else { 0u16 }).to_le_bytes());
        lfh.extend_from_slice(name_slice);
        if need_zip64_size {
            lfh.extend_from_slice(&0x0001u16.to_le_bytes());
            lfh.extend_from_slice(&16u16.to_le_bytes());
            lfh.extend_from_slice(&0u64.to_le_bytes());
            lfh.extend_from_slice(&0u64.to_le_bytes());
        }
        if let Err(err) = writer.write_zip(&lfh).await {
            transfer.finish()?;
            let _ = ctx.events_tx.send(WebDropEvent::Failed {
                transfer_id,
                direction: TransferDirection::Send,
                error: format!("Browser disconnected during ZIP download: {err}"),
            });
            return Err(err.into());
        }

        let mut crc_state = 0xFFFF_FFFFu32;
        if file.size > 0 {
            let open_handle = match file.source.as_ref() {
                ServedSource::Path(path) => {
                    let p = path.clone();
                    let opened = tokio::task::spawn_blocking(move || File::open(p))
                        .await
                        .map_err(|e| TransportError::Connection(e.to_string()))??;
                    (Arc::new(opened), 0u64)
                }
                ServedSource::Descriptor { file, offset } => (Arc::clone(file), *offset),
            };

            let mut file_pos = 0u64;
            while file_pos < file.size {
                let to_read = ((file.size - file_pos).min(IO_CHUNK_SIZE as u64)) as usize;
                let handle = Arc::clone(&open_handle.0);
                let read_offset = open_handle.1 + file_pos;
                let chunk = tokio::task::spawn_blocking(move || {
                    let mut buf = vec![0u8; to_read];
                    read_exact_at(&handle, read_offset, &mut buf)?;
                    Ok::<Vec<u8>, std::io::Error>(buf)
                })
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))??;

                crc_state = crc32_update(crc_state, &chunk);
                if let Err(err) = writer.write_zip(&chunk).await {
                    transfer.finish()?;
                    let _ = ctx.events_tx.send(WebDropEvent::Failed {
                        transfer_id,
                        direction: TransferDirection::Send,
                        error: format!("Browser disconnected during ZIP download: {err}"),
                    });
                    return Err(err.into());
                }

                file_pos += chunk.len() as u64;
                sent_payload += chunk.len() as u64;
                chunks_done = chunks_done.saturating_add(1).min(total_chunks);

                let now = Instant::now();
                if sent_payload == total_payload
                    || now.duration_since(last_emit) >= PROGRESS_INTERVAL
                {
                    let elapsed = now.duration_since(started);
                    let speed = sent_payload as f64 / elapsed.as_secs_f64().max(0.001);
                    let _ = ctx.events_tx.send(WebDropEvent::Progress(TransferProgress {
                        transfer_id: transfer_id.clone(),
                        direction: TransferDirection::Send,
                        bytes_transferred: sent_payload,
                        total_bytes: total_payload,
                        chunks_verified: chunks_done,
                        total_chunks,
                        speed_bytes_per_sec: speed,
                        eta_seconds: total_payload.saturating_sub(sent_payload) as f64
                            / speed.max(1.0),
                        elapsed_ms: elapsed.as_millis() as u64,
                        connection_type: ConnectionType::Lan,
                    }));
                    last_emit = now;
                }
            }
        }
        let final_crc = crc_state ^ 0xFFFF_FFFF;

        // Data Descriptor (ZIP64 24 bytes when >= 4 GiB, standard 16 bytes otherwise).
        let mut dd = Vec::with_capacity(24);
        dd.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        dd.extend_from_slice(&final_crc.to_le_bytes());
        if need_zip64_size {
            dd.extend_from_slice(&file.size.to_le_bytes());
            dd.extend_from_slice(&file.size.to_le_bytes());
        } else {
            dd.extend_from_slice(&(file.size as u32).to_le_bytes());
            dd.extend_from_slice(&(file.size as u32).to_le_bytes());
        }
        if let Err(err) = writer.write_zip(&dd).await {
            transfer.finish()?;
            let _ = ctx.events_tx.send(WebDropEvent::Failed {
                transfer_id,
                direction: TransferDirection::Send,
                error: format!("Browser disconnected during ZIP download: {err}"),
            });
            return Err(err.into());
        }

        central_entries.push(ZipCentralEntry {
            name: String::from_utf8_lossy(name_slice).into_owned(),
            crc32: final_crc,
            size: file.size,
            local_offset,
            need_zip64_size,
        });
    }

    // Central Directory
    let cd_offset = writer.offset();
    for entry in &central_entries {
        let name_bytes = entry.name.as_bytes();
        let need_zip64_offset = entry.local_offset >= u32::MAX as u64;
        let entry_zip64 = entry.need_zip64_size || need_zip64_offset;

        let mut zip64_extra = Vec::new();
        if entry_zip64 {
            let mut payload = Vec::new();
            if entry.need_zip64_size {
                payload.extend_from_slice(&entry.size.to_le_bytes());
                payload.extend_from_slice(&entry.size.to_le_bytes());
            }
            if need_zip64_offset {
                payload.extend_from_slice(&entry.local_offset.to_le_bytes());
            }
            zip64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
            zip64_extra.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            zip64_extra.extend_from_slice(&payload);
        }

        let ver = if entry_zip64 { 45u16 } else { 20u16 };
        let version_made_by = (3u16 << 8) | ver;
        let size_u32 = if entry.need_zip64_size {
            u32::MAX
        } else {
            entry.size as u32
        };
        let offset_u32 = if need_zip64_offset {
            u32::MAX
        } else {
            entry.local_offset as u32
        };

        let mut cdfh = Vec::with_capacity(46 + name_bytes.len() + zip64_extra.len());
        cdfh.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cdfh.extend_from_slice(&version_made_by.to_le_bytes());
        cdfh.extend_from_slice(&ver.to_le_bytes());
        cdfh.extend_from_slice(&0x0808u16.to_le_bytes());
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // STORE
        cdfh.extend_from_slice(&dos_time.to_le_bytes());
        cdfh.extend_from_slice(&dos_date.to_le_bytes());
        cdfh.extend_from_slice(&entry.crc32.to_le_bytes());
        cdfh.extend_from_slice(&size_u32.to_le_bytes());
        cdfh.extend_from_slice(&size_u32.to_le_bytes());
        cdfh.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cdfh.extend_from_slice(&(zip64_extra.len() as u16).to_le_bytes());
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // disk number
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cdfh.extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // Unix -rw-r--r--
        cdfh.extend_from_slice(&offset_u32.to_le_bytes());
        cdfh.extend_from_slice(name_bytes);
        cdfh.extend_from_slice(&zip64_extra);
        writer.write_zip(&cdfh).await?;
    }
    let cd_size = writer.offset() - cd_offset;
    let entry_count = central_entries.len() as u64;

    let need_zip64_eocd = entry_count >= u16::MAX as u64
        || cd_size >= u32::MAX as u64
        || cd_offset >= u32::MAX as u64;

    if need_zip64_eocd {
        let zip64_eocd_offset = writer.offset();
        let mut z64 = Vec::with_capacity(56);
        z64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&((3u16 << 8) | 45u16).to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&entry_count.to_le_bytes());
        z64.extend_from_slice(&entry_count.to_le_bytes());
        z64.extend_from_slice(&cd_size.to_le_bytes());
        z64.extend_from_slice(&cd_offset.to_le_bytes());
        writer.write_zip(&z64).await?;

        let mut loc = Vec::with_capacity(20);
        loc.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        loc.extend_from_slice(&0u32.to_le_bytes());
        loc.extend_from_slice(&zip64_eocd_offset.to_le_bytes());
        loc.extend_from_slice(&1u32.to_le_bytes());
        writer.write_zip(&loc).await?;
    }

    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    let count_u16 = entry_count.min(u16::MAX as u64) as u16;
    eocd.extend_from_slice(&count_u16.to_le_bytes());
    eocd.extend_from_slice(&count_u16.to_le_bytes());
    eocd.extend_from_slice(&(cd_size.min(u32::MAX as u64) as u32).to_le_bytes());
    eocd.extend_from_slice(&(cd_offset.min(u32::MAX as u64) as u32).to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    writer.write_zip(&eocd).await?;
    writer.finish().await?;

    let elapsed = started.elapsed();
    let speed = sent_payload as f64 / elapsed.as_secs_f64().max(0.001);
    transfer.finish()?;
    let _ = ctx.events_tx.send(WebDropEvent::Completed {
        transfer_id: transfer_id.clone(),
        direction: TransferDirection::Send,
        summary: TransferSummary {
            transfer_id,
            total_bytes: sent_payload,
            total_chunks,
            elapsed_ms: elapsed.as_millis() as u64,
            data_elapsed_ms: elapsed.as_millis() as u64,
            average_speed_bytes_per_sec: speed,
            steady_state_speed_bytes_per_sec: speed,
            finalized_paths: Vec::new(),
        },
    });
    Ok(())
}

async fn handle_file_upload(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    output_dir: &Path,
    ctx: &SharedDrop,
    transfer: &WebTransfer<'_>,
) -> Result<()> {
    let Some(content_len) = req
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok())
    else {
        write_simple_response(
            reader.get_mut(),
            "411 Length Required",
            "text/plain; charset=utf-8",
            b"Content-Length header is required",
            None,
        )
        .await?;
        return Ok(());
    };

    let raw_name = req
        .header("x-file-name")
        .map(percent_decode)
        .or_else(|| req.query_param("name"))
        .unwrap_or_else(|| "uploaded-file".to_string());
    let filename = sanitize_filename(&raw_name);
    let transfer_id = transfer.id.clone();
    let total_chunks = content_len.div_ceil(IO_CHUNK_SIZE as u64).max(1) as u32;
    let started = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_INTERVAL;

    let out_dir_clone = output_dir.to_path_buf();
    let temp = tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(".veloce-web-")
            .suffix(".part")
            .tempfile_in(&out_dir_clone)
    })
    .await
    .map_err(|e| TransportError::Connection(e.to_string()))??;

    let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(8);
    let mut temp_file = temp.reopen()?;
    let writer_task = tokio::task::spawn_blocking(move || {
        while let Some(buf) = write_rx.blocking_recv() {
            temp_file.write_all(&buf)?;
        }
        temp_file.sync_all()?;
        Ok::<(), std::io::Error>(())
    });

    let mut received = 0u64;
    let mut chunks = 0u32;
    let mut read_err: Option<String> = None;

    while received < content_len {
        let to_read = ((content_len - received).min(IO_CHUNK_SIZE as u64)) as usize;
        let mut buf = vec![0u8; to_read];
        match reader.read_exact(&mut buf).await {
            Ok(_) => {
                received += to_read as u64;
                chunks = chunks.saturating_add(1).min(total_chunks);
                if write_tx.send(buf).await.is_err() {
                    read_err = Some("Disk writer stopped unexpectedly".into());
                    break;
                }
                let now = Instant::now();
                if received == content_len || now.duration_since(last_emit) >= PROGRESS_INTERVAL {
                    let elapsed = now.duration_since(started);
                    let speed = received as f64 / elapsed.as_secs_f64().max(0.001);
                    let _ = ctx.events_tx.send(WebDropEvent::Progress(TransferProgress {
                        transfer_id: transfer_id.clone(),
                        direction: TransferDirection::Receive,
                        bytes_transferred: received,
                        total_bytes: content_len,
                        chunks_verified: chunks,
                        total_chunks,
                        speed_bytes_per_sec: speed,
                        eta_seconds: (content_len - received) as f64 / speed.max(1.0),
                        elapsed_ms: elapsed.as_millis() as u64,
                        connection_type: ConnectionType::Lan,
                    }));
                    last_emit = now;
                }
            }
            Err(err) => {
                read_err = Some(format!("Browser upload interrupted: {err}"));
                break;
            }
        }
    }

    drop(write_tx);
    let writer_res = writer_task
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))?;

    if let Some(err_msg) = read_err {
        drop(temp);
        transfer.finish()?;
        let _ = ctx.events_tx.send(WebDropEvent::Failed {
            transfer_id,
            direction: TransferDirection::Receive,
            error: err_msg.clone(),
        });
        let _ = write_simple_response(
            reader.get_mut(),
            "400 Bad Request",
            "text/plain; charset=utf-8",
            err_msg.as_bytes(),
            None,
        )
        .await;
        return Ok(());
    }
    if let Err(err) = writer_res {
        drop(temp);
        let msg = format!("Failed writing uploaded file: {err}");
        transfer.finish()?;
        let _ = ctx.events_tx.send(WebDropEvent::Failed {
            transfer_id,
            direction: TransferDirection::Receive,
            error: msg.clone(),
        });
        let _ = write_simple_response(
            reader.get_mut(),
            "500 Internal Server Error",
            "text/plain; charset=utf-8",
            msg.as_bytes(),
            None,
        )
        .await;
        return Ok(());
    }

    transfer.finish()?;
    let out_dir_publish = output_dir.to_path_buf();
    let publish_name = filename.clone();
    // The commit and its terminal event must stay together even if the
    // HTTP connection is stopped while the blocking rename is running.
    let events = ctx.events_tx.clone();
    let published = tokio::task::spawn_blocking(move || {
        // Close the open NamedTempFile handle before renaming so Windows never fails with
        // ERROR_SHARING_VIOLATION, while TempPath still auto-cleans on error or panic.
        let temp_path = temp.into_temp_path();
        let published = publish_noclobber(&temp_path, &out_dir_publish, &publish_name);
        let elapsed = started.elapsed();
        let speed = received as f64 / elapsed.as_secs_f64().max(0.001);
        let event = match &published {
            Ok(path) => WebDropEvent::Completed {
                transfer_id: transfer_id.clone(),
                direction: TransferDirection::Receive,
                summary: TransferSummary {
                    transfer_id,
                    total_bytes: received,
                    total_chunks,
                    elapsed_ms: elapsed.as_millis() as u64,
                    data_elapsed_ms: elapsed.as_millis() as u64,
                    average_speed_bytes_per_sec: speed,
                    steady_state_speed_bytes_per_sec: speed,
                    finalized_paths: vec![path.clone()],
                },
            },
            Err(err) => WebDropEvent::Failed {
                transfer_id,
                direction: TransferDirection::Receive,
                error: err.to_string(),
            },
        };
        let _ = events.send(event);
        published
    })
    .await
    .map_err(|e| TransportError::Connection(e.to_string()))??;

    let saved_leaf = published
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&filename);
    let body = format!(
        "{{\"ok\":true,\"savedAs\":\"{}\",\"bytes\":{received}}}",
        json_escape(saved_leaf)
    );
    write_simple_response(
        reader.get_mut(),
        "200 OK",
        "application/json; charset=utf-8",
        body.as_bytes(),
        None,
    )
    .await?;
    Ok(())
}

async fn handle_text_upload(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    output_dir: &Path,
    ctx: &SharedDrop,
) -> Result<()> {
    let Some(content_len) = req
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    else {
        write_simple_response(
            reader.get_mut(),
            "411 Length Required",
            "text/plain; charset=utf-8",
            b"Content-Length required",
            None,
        )
        .await?;
        return Ok(());
    };
    if content_len == 0 || content_len > MAX_TEXT_CLIP_BYTES {
        write_simple_response(
            reader.get_mut(),
            "413 Payload Too Large",
            "text/plain; charset=utf-8",
            b"Text must be between 1 byte and 256 KB",
            None,
        )
        .await?;
        return Ok(());
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).await?;
    let Ok(raw_text) = std::str::from_utf8(&body) else {
        write_simple_response(
            reader.get_mut(),
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"Text must be valid UTF-8",
            None,
        )
        .await?;
        return Ok(());
    };
    let text = raw_text.trim();
    if text.is_empty() {
        write_simple_response(
            reader.get_mut(),
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"Text cannot be empty",
            None,
        )
        .await?;
        return Ok(());
    }

    let id = random_id();
    let transfer_id = format!("web-text-{id}");
    let clip_path = output_dir.join(format!("veloce-clip-{id}.txt"));
    let mut clip = tokio::fs::File::create_new(&clip_path).await?;
    clip.write_all(format!("Veloce-Clip/1 {id}\n{text}").as_bytes())
        .await?;
    clip.flush().await?;
    drop(clip);

    let bytes = text.len() as u64;
    let _ = ctx.events_tx.send(WebDropEvent::Completed {
        transfer_id: transfer_id.clone(),
        direction: TransferDirection::Receive,
        summary: TransferSummary {
            transfer_id,
            total_bytes: bytes,
            total_chunks: 1,
            elapsed_ms: 1,
            data_elapsed_ms: 1,
            average_speed_bytes_per_sec: bytes as f64 * 1000.0,
            steady_state_speed_bytes_per_sec: bytes as f64 * 1000.0,
            finalized_paths: vec![clip_path],
        },
    });

    write_simple_response(
        reader.get_mut(),
        "200 OK",
        "application/json; charset=utf-8",
        b"{\"ok\":true}",
        None,
    )
    .await?;
    Ok(())
}

async fn write_html_response(
    stream: &mut TcpStream,
    status: &str,
    html: &str,
    extra_header: Option<&str>,
) -> std::io::Result<()> {
    let mut resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'self'\r\n\
         Connection: close\r\n",
        html.len()
    );
    if let Some(h) = extra_header {
        resp.push_str(h);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(html.as_bytes()).await?;
    stream.flush().await
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    extra_header: Option<&str>,
) -> std::io::Result<()> {
    let mut resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n",
        body.len()
    );
    if let Some(h) = extra_header {
        resp.push_str(h);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while streaming file",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while streaming file",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

fn publish_noclobber(staged_path: &Path, output_dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(staged_path, fs::Permissions::from_mode(0o644));
    }
    let (stem, ext) = name
        .rsplit_once('.')
        .filter(|(s, _)| !s.is_empty())
        .map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
    for index in 0u64.. {
        let dest = if index == 0 {
            output_dir.join(name)
        } else {
            output_dir.join(format!("{stem} ({index}){ext}"))
        };
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(placeholder) => {
                drop(placeholder);
                match fs::rename(staged_path, &dest) {
                    Ok(()) => return Ok(dest),
                    Err(err) => {
                        let _ = fs::remove_file(&dest);
                        return Err(err);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn parse_byte_range(header: &str, total_size: u64) -> Option<(u64, u64)> {
    if total_size == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    // Only handle a single contiguous range (multi-range falls back to full content).
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_size.saturating_sub(suffix);
        return Some((start, total_size - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_size {
        return None;
    }
    let end = if end_s.is_empty() {
        total_size - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total_size - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sanitize_filename(raw: &str) -> String {
    // Strip any directory prefixes first so traversal like `../../etc/passwd` becomes `passwd`.
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = leaf
        .chars()
        .map(|ch| {
            if ch.is_control() || "/\\:<>?\"|*".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "file".into()
    } else {
        trimmed.chars().take(180).collect()
    }
}

fn ascii_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';') {
                ch
            } else if ch == ' ' {
                ' '
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "file".into()
    } else {
        trimmed.to_string()
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) = u8::from_str_radix(
                &String::from_utf8_lossy(&bytes[i + 1..i + 3]),
                16,
            ) {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn guess_mime(filename: &str) -> &'static str {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "zip" | "apks" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

const SHARED_PAGE_CSS: &str = r#"
:root{color-scheme:dark;--bg:#0b0f17;--card:#131a26;--border:#233046;--text:#e6edf7;--muted:#8ea0b8;--accent:#3b82f6;--ok:#10b981;--err:#ef4444;}
*{box-sizing:border-box;font-family:system-ui,-apple-system,Segoe UI,Roboto,sans-serif;}
body{margin:0;min-height:100vh;background:var(--bg);color:var(--text);display:flex;justify-content:center;padding:24px 14px;}
.wrap{width:100%;max-width:560px;display:flex;flex-direction:column;gap:14px;}
.card{background:var(--card);border:1px solid var(--border);border-radius:16px;padding:18px;}
.brand{display:flex;align-items:center;justify-content:space-between;gap:10px;}
.badge{font-size:12px;font-weight:600;padding:4px 10px;border-radius:999px;background:rgba(59,130,246,.16);color:#93c5fd;}
h1{font-size:19px;margin:0;}
.muted{color:var(--muted);font-size:13px;margin:4px 0 0;}
.btn{display:inline-flex;align-items:center;justify-content:center;gap:6px;padding:10px 15px;border-radius:10px;border:none;font-size:14px;font-weight:600;cursor:pointer;text-decoration:none;background:var(--accent);color:#fff;}
.btn:disabled{opacity:.5;cursor:not-allowed;}
.btn-sec{background:#1d283a;color:var(--text);border:1px solid var(--border);}
.list{display:flex;flex-direction:column;gap:8px;margin-top:12px;}
.row{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:10px 12px;border-radius:12px;background:#0f1520;border:1px solid var(--border);}
.name{font-size:14px;font-weight:600;word-break:break-word;}
.size{font-size:12px;color:var(--muted);}
.drop{border:2px dashed var(--border);border-radius:14px;padding:26px 16px;text-align:center;cursor:pointer;transition:.15s border-color,.15s background;}
.drop.over{border-color:var(--accent);background:rgba(59,130,246,.08);}
.bar-wrap{width:100%;height:7px;background:#1e293b;border-radius:999px;overflow:hidden;margin-top:8px;}
.bar{height:100%;width:0;background:var(--accent);transition:width .12s;}
textarea,input[type=password],input[type=text]{width:100%;background:#0f1520;color:var(--text);border:1px solid var(--border);border-radius:10px;padding:10px 12px;font-size:14px;}
.status{font-size:13px;margin-top:10px;color:var(--muted);}
.ok{color:var(--ok);} .err{color:var(--err);}
pre{white-space:pre-wrap;word-break:break-word;margin:10px 0 0;background:#0f1520;padding:12px;border-radius:10px;border:1px solid var(--border);font-size:13px;}
"#;

fn render_pin_page(device_name: &str, token: &str, wrong: bool) -> String {
    let dev = html_escape(device_name);
    let err_html = if wrong {
        "<p class=\"status err\">Incorrect PIN. Please try again.</p>"
    } else {
        ""
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Veloce — Enter PIN</title><style>{SHARED_PAGE_CSS}</style></head><body>\
         <main class=\"wrap\"><section class=\"card\">\
         <div class=\"brand\"><h1>Veloce Web Drop</h1><span class=\"badge\">{dev}</span></div>\
         <p class=\"muted\">Enter the PIN shown in Veloce to continue.</p>\
         <form method=\"POST\" action=\"/{token}/auth\" style=\"margin-top:14px;display:flex;gap:8px;\">\
         <input type=\"password\" name=\"pin\" inputmode=\"numeric\" autocomplete=\"one-time-code\" placeholder=\"PIN\" required autofocus>\
         <button class=\"btn\" type=\"submit\">Unlock</button>\
         </form>{err_html}</section></main></body></html>"
    )
}

fn render_send_page(
    device_name: &str,
    token: &str,
    files: &[ServedFile],
    text: Option<&str>,
) -> String {
    let dev = html_escape(device_name);
    let total_size: u64 = files.iter().map(|f| f.size).sum();
    let mut rows = String::new();
    for (idx, file) in files.iter().enumerate() {
        let name = html_escape(&file.name);
        let size = format_bytes_human(file.size);
        rows.push_str(&format!(
            "<div class=\"row\"><div><div class=\"name\">{name}</div><div class=\"size\">{size}</div></div>\
             <a class=\"btn\" href=\"/{token}/download/{idx}\">Download</a></div>"
        ));
    }

    let text_section = if let Some(note) = text {
        let escaped = html_escape(note);
        format!(
            "<section class=\"card\"><div class=\"brand\"><strong>Shared Text / Link</strong>\
             <button class=\"btn btn-sec\" type=\"button\" id=\"copyBtn\">Copy</button></div>\
             <pre id=\"sharedNote\">{escaped}</pre></section>"
        )
    } else {
        String::new()
    };

    let files_section = if !files.is_empty() {
        let summary = format!(
            "{} {} • {}",
            files.len(),
            if files.len() == 1 { "file" } else { "files" },
            format_bytes_human(total_size)
        );
        let all_btn = if files.len() > 1 {
            format!("<a class=\"btn\" href=\"/{token}/download-all.zip\">Download All (.zip)</a>")
        } else {
            String::new()
        };
        format!(
            "<section class=\"card\"><div class=\"brand\"><div><strong>Available Files</strong>\
             <div class=\"muted\">{summary}</div></div>{all_btn}</div>\
             <div class=\"list\">{rows}</div></section>"
        )
    } else {
        String::new()
    };

    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Veloce — Download from {dev}</title><style>{SHARED_PAGE_CSS}</style></head><body>\
         <main class=\"wrap\"><section class=\"card\">\
         <div class=\"brand\"><h1>Veloce Web Drop</h1><span class=\"badge\">From {dev}</span></div>\
         <p class=\"muted\">Direct local Wi-Fi transfer — no cloud upload, no app install required.</p>\
         </section>{text_section}{files_section}</main>\
         <script>\
         const cb=document.getElementById('copyBtn');\
         if(cb)cb.onclick=async()=>{{await navigator.clipboard.writeText(document.getElementById('sharedNote').textContent);cb.textContent='Copied!';setTimeout(()=>cb.textContent='Copy',1500);}};\
         </script></body></html>"
    )
}

fn render_receive_page(device_name: &str, token: &str) -> String {
    let dev = html_escape(device_name);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Veloce — Send to {dev}</title><style>{SHARED_PAGE_CSS}</style></head><body>\
         <main class=\"wrap\">\
         <section class=\"card\">\
         <div class=\"brand\"><h1>Veloce Web Drop</h1><span class=\"badge\">To {dev}</span></div>\
         <p class=\"muted\">Send files or text straight to {dev} over local Wi-Fi.</p>\
         </section>\
         <section class=\"card\">\
         <div class=\"drop\" id=\"dropZone\">\
         <strong>Drop files here or tap to choose</strong>\
         <p class=\"muted\">Streams directly to {dev} at LAN speed</p>\
         <input type=\"file\" id=\"fileInput\" multiple style=\"display:none\">\
         </div>\
         <div class=\"bar-wrap\" id=\"barWrap\" style=\"display:none\"><div class=\"bar\" id=\"bar\"></div></div>\
         <div class=\"status\" id=\"status\"></div>\
         <div class=\"list\" id=\"doneList\"></div>\
         </section>\
         <section class=\"card\">\
         <strong>Send Text or Link</strong>\
         <textarea id=\"note\" rows=\"3\" placeholder=\"Paste a URL, Wi-Fi password, or note...\" style=\"margin-top:8px;\"></textarea>\
         <div style=\"margin-top:10px;display:flex;justify-content:space-between;align-items:center;\">\
         <span class=\"status\" id=\"textStatus\" style=\"margin:0\"></span>\
         <button class=\"btn\" type=\"button\" id=\"sendText\">Send Text</button>\
         </div></section></main>\
         <script>\
         const tok='{token}';\
         const dz=document.getElementById('dropZone'),fi=document.getElementById('fileInput');\
         const barWrap=document.getElementById('barWrap'),bar=document.getElementById('bar'),st=document.getElementById('status'),dl=document.getElementById('doneList');\
         dz.onclick=()=>fi.click();\
         dz.ondragover=e=>{{e.preventDefault();dz.classList.add('over');}};\
         dz.ondragleave=()=>dz.classList.remove('over');\
         dz.ondrop=e=>{{e.preventDefault();dz.classList.remove('over');if(e.dataTransfer.files.length)uploadAll([...e.dataTransfer.files]);}};\
         fi.onchange=()=>{{if(fi.files.length)uploadAll([...fi.files]);fi.value='';}};\
         function uploadOne(file){{return new Promise((res,rej)=>{{const x=new XMLHttpRequest();x.open('POST','/'+tok+'/upload');x.setRequestHeader('X-File-Name',encodeURIComponent(file.name));x.upload.onprogress=e=>{{if(e.lengthComputable){{const p=Math.round((e.loaded/e.total)*100);bar.style.width=p+'%';st.textContent='Sending '+file.name+' ('+p+'%)';}}}};x.onload=()=>x.status>=200&&x.status<300?res(JSON.parse(x.responseText)):rej(new Error(x.responseText||'Upload failed'));x.onerror=()=>rej(new Error('Network error'));x.send(file);}});}}\
         async function uploadAll(files){{barWrap.style.display='block';for(const f of files){{bar.style.width='0%';st.className='status';st.textContent='Sending '+f.name+'...';try{{const r=await uploadOne(f);const row=document.createElement('div');row.className='row';row.innerHTML='<span class=\"name\"></span><span class=\"size ok\">Sent</span>';row.firstChild.textContent=r.savedAs||f.name;dl.prepend(row);}}catch(e){{st.className='status err';st.textContent='Failed: '+e.message;return;}}}}st.className='status ok';st.textContent='All files sent to {dev}!';bar.style.width='100%';}}\
         document.getElementById('sendText').onclick=async()=>{{const el=document.getElementById('note'),ts=document.getElementById('textStatus'),v=el.value.trim();if(!v)return;ts.className='status';ts.textContent='Sending...';try{{const r=await fetch('/'+tok+'/text',{{method:'POST',body:v}});if(!r.ok)throw new Error(await r.text());el.value='';ts.className='status ok';ts.textContent='Sent!';}}catch(e){{ts.className='status err';ts.textContent=e.message;}}}};\
         </script></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn http_exchange(port: u16, raw_request: &[u8]) -> (String, Vec<u8>) {
        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(raw_request).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response separator");
        let head = String::from_utf8_lossy(&resp[..sep]).into_owned();
        let body = resp[sep + 4..].to_vec();
        (head, body)
    }

    #[tokio::test]
    async fn cancelling_browser_download_interrupts_both_file_and_zip_responses() {
        use tokio::time::timeout;

        let dir = tempdir().unwrap();
        let path = dir.path().join("large.bin");
        let size = 32 * 1024 * 1024;
        File::create(&path).unwrap().set_len(size).unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let server = WebDropServer::start_send(
            "Sender".into(),
            vec![WebDropSendItem {
                name: "large.bin".into(),
                source: WebDropSource::Path(path),
            }],
            None,
            None,
            &[],
            tx,
        )
        .await
        .unwrap();
        let token = server.info().url.rsplit('/').next().unwrap();
        for route in ["download/0", "download-all.zip"] {
            let mut socket = TcpStream::connect(("127.0.0.1", server.info().port))
                .await
                .unwrap();
            let request = format!("GET /{token}/{route} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            socket.write_all(request.as_bytes()).await.unwrap();
            let evt = timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            let WebDropEvent::Progress(progress) = evt else {
                panic!("{evt:?}")
            };
            assert!(server.cancel_transfer(&progress.transfer_id));
            let evt = timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(evt, WebDropEvent::Failed { transfer_id, error, .. }
                if transfer_id == progress.transfer_id && error.contains("cancel"))
            );
            let mut response = Vec::new();
            let _ = timeout(Duration::from_secs(5), socket.read_to_end(&mut response))
                .await
                .unwrap();
            assert!((response.len() as u64) < size);
        }
    }

    #[tokio::test]
    async fn web_drop_send_supports_range_pin_and_descriptor_streaming() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("sample.bin");
        let payload: Vec<u8> = (0..600_000u32).map(|i| ((i * 29) % 251) as u8).collect();
        fs::write(&file_path, &payload).unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let raw_file = Arc::new(File::open(&file_path).unwrap());
        let server = WebDropServer::start_send(
            "Test-Laptop".into(),
            vec![WebDropSendItem {
                name: "sample.bin".into(),
                source: WebDropSource::Descriptor {
                    file: raw_file,
                    offset: 0,
                    size: payload.len() as u64,
                },
            }],
            Some("hello browser".into()),
            Some("4829".into()),
            &[],
            tx,
        )
        .await
        .unwrap();

        let port = server.info().port;
        let token = server
            .info()
            .url
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();

        // 1. Wrong token returns 404.
        let (head404, _) =
            http_exchange(port, b"GET /wrongtoken HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(head404.starts_with("HTTP/1.1 404"));

        // 2. Missing PIN on download returns 401.
        let req_unauth = format!("GET /{token}/download/0 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let (head401, _) = http_exchange(port, req_unauth.as_bytes()).await;
        assert!(head401.starts_with("HTTP/1.1 401"));

        // 3. Partial Range request with valid PIN returns 206 + exact slice.
        let req_range = format!(
            "GET /{token}/download/0 HTTP/1.1\r\nHost: localhost\r\nX-Veloce-Pin: 4829\r\nRange: bytes=100-199\r\n\r\n"
        );
        let (head206, body206) = http_exchange(port, req_range.as_bytes()).await;
        assert!(head206.starts_with("HTTP/1.1 206"));
        assert_eq!(body206, &payload[100..200]);

        // 4. Full download returns 200 + complete bytes + Completed event.
        let req_full = format!(
            "GET /{token}/download/0 HTTP/1.1\r\nHost: localhost\r\nX-Veloce-Pin: 4829\r\n\r\n"
        );
        let (head200, body200) = http_exchange(port, req_full.as_bytes()).await;
        assert!(head200.starts_with("HTTP/1.1 200"));
        assert_eq!(body200, payload);

        let mut saw_completed = false;
        while let Ok(evt) = rx.try_recv() {
            if matches!(evt, WebDropEvent::Completed { summary, .. } if summary.total_bytes == payload.len() as u64)
            {
                saw_completed = true;
            }
        }
        assert!(saw_completed);
        server.stop();
    }

    #[tokio::test]
    async fn web_drop_receive_sanitizes_paths_disambiguates_and_accepts_text() {
        let out_dir = tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let server = WebDropServer::start_receive(
            "Test-Phone".into(),
            out_dir.path().to_path_buf(),
            None,
            &[],
            tx,
        )
        .await
        .unwrap();

        let port = server.info().port;
        let token = server
            .info()
            .url
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();

        // 1. Traversal attempt `../../evil.txt` must sanitize to `evil.txt` inside output_dir.
        let body1 = b"first upload bytes";
        let mut req1 = format!(
            "POST /{token}/upload HTTP/1.1\r\nHost: localhost\r\nX-File-Name: ..%2F..%2Fevil.txt\r\nContent-Length: {}\r\n\r\n",
            body1.len()
        )
        .into_bytes();
        req1.extend_from_slice(body1);
        let (h1, _) = http_exchange(port, &req1).await;
        assert!(h1.starts_with("HTTP/1.1 200"));
        assert_eq!(fs::read(out_dir.path().join("evil.txt")).unwrap(), body1);

        // 2. Second upload with same name disambiguates to `evil (1).txt` without clobbering.
        let body2 = b"second upload bytes";
        let mut req2 = format!(
            "POST /{token}/upload HTTP/1.1\r\nHost: localhost\r\nX-File-Name: evil.txt\r\nContent-Length: {}\r\n\r\n",
            body2.len()
        )
        .into_bytes();
        req2.extend_from_slice(body2);
        let (h2, _) = http_exchange(port, &req2).await;
        assert!(h2.starts_with("HTTP/1.1 200"));
        assert_eq!(fs::read(out_dir.path().join("evil.txt")).unwrap(), body1);
        assert_eq!(fs::read(out_dir.path().join("evil (1).txt")).unwrap(), body2);

        // 3. Text upload creates a marked Quick Text file and emits Completed event.
        let note = b"https://veloce.dev/web-drop";
        let mut req3 = format!(
            "POST /{token}/text HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            note.len()
        )
        .into_bytes();
        req3.extend_from_slice(note);
        let (h3, _) = http_exchange(port, &req3).await;
        assert!(h3.starts_with("HTTP/1.1 200"));

        let mut clip_received = false;
        while let Ok(evt) = rx.try_recv() {
            if let WebDropEvent::Completed { summary, .. } = evt {
                if let Some(p) = summary.finalized_paths.first() {
                    if let Some(id) = summary.transfer_id.strip_prefix("web-text-") {
                        assert_eq!(
                            p.file_name().unwrap().to_str().unwrap(),
                            format!("veloce-clip-{id}.txt")
                        );
                        assert_eq!(
                            fs::read_to_string(p).unwrap(),
                            format!("Veloce-Clip/1 {id}\nhttps://veloce.dev/web-drop")
                        );
                        clip_received = true;
                    }
                }
            }
        }
        assert!(clip_received);

        // 4. Invalid UTF-8 posted to /text must be rejected with 400 (no size-expanding lossy save).
        let bad_utf8: &[u8] = &[0xFF, 0xFE, 0xFD];
        let mut req4 = format!(
            "POST /{token}/text HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            bad_utf8.len()
        )
        .into_bytes();
        req4.extend_from_slice(bad_utf8);
        let (h4, _) = http_exchange(port, &req4).await;
        assert!(h4.starts_with("HTTP/1.1 400"), "{h4}");
        // Ensure no stray `.veloce-web-*.part` staging files remain after uploads.
        for entry in fs::read_dir(out_dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".veloce-web-"), "stray temp file: {name}");
        }
        server.stop();
    }

    fn decode_http_chunked(mut raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let crlf = raw
                .windows(2)
                .position(|w| w == b"\r\n")
                .expect("chunk size CRLF");
            let size_hex = std::str::from_utf8(&raw[..crlf]).unwrap().trim();
            let size = usize::from_str_radix(size_hex, 16).unwrap();
            raw = &raw[crlf + 2..];
            if size == 0 {
                break;
            }
            out.extend_from_slice(&raw[..size]);
            assert_eq!(&raw[size..size + 2], b"\r\n");
            raw = &raw[size + 2..];
        }
        out
    }

    #[tokio::test]
    async fn web_drop_send_streams_valid_zip_archive_from_paths_and_descriptors() {
        // Verify IEEE 802.3 CRC-32 standard test vector first.
        assert_eq!(crc32_update(0xFFFF_FFFF, b"123456789") ^ 0xFFFF_FFFF, 0xCBF4_3926);

        let dir = tempdir().unwrap();
        let nested = dir.path().join("album");
        fs::create_dir_all(&nested).unwrap();
        let f1 = nested.join("photo.jpg");
        let f2 = dir.path().join("empty.txt");
        let f3_backing = dir.path().join("backing.bin");
        let payload1: Vec<u8> = (0..310_000u32).map(|i| ((i * 17) % 251) as u8).collect();
        fs::write(&f1, &payload1).unwrap();
        fs::write(&f2, b"").unwrap();
        fs::write(&f3_backing, b"PREFIX--descriptor-zip-payload--SUFFIX").unwrap();

        let fd = Arc::new(File::open(&f3_backing).unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let server = WebDropServer::start_send(
            "Zip-Host".into(),
            vec![
                WebDropSendItem {
                    name: "album".into(),
                    source: WebDropSource::Path(nested),
                },
                WebDropSendItem {
                    name: "empty.txt".into(),
                    source: WebDropSource::Path(f2),
                },
                // Duplicate filename + non-zero descriptor offset to test disambiguation & zero-copy!
                WebDropSendItem {
                    name: "empty.txt".into(),
                    source: WebDropSource::Descriptor {
                        file: fd,
                        offset: 8,
                        size: 22,
                    },
                },
            ],
            None,
            None,
            &[],
            tx,
        )
        .await
        .unwrap();

        let port = server.info().port;
        let token = server
            .info()
            .url
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();

        // Landing HTML exposes the direct `.zip` link when multiple files are offered.
        let (page_head, page_body) =
            http_exchange(port, format!("GET /{token} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await;
        assert!(page_head.starts_with("HTTP/1.1 200"));
        let html = String::from_utf8(page_body).unwrap();
        assert!(html.contains(&format!("/{token}/download-all.zip")));

        // HEAD returns 200 with application/zip and empty body.
        let (head_zip, head_body) = http_exchange(
            port,
            format!("HEAD /{token}/download-all.zip HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(head_zip.starts_with("HTTP/1.1 200"));
        assert!(head_zip.contains("Content-Type: application/zip"));
        assert!(head_body.is_empty());

        // GET streams chunked ZIP archive with exact payloads, CRCs, and deduplicated names.
        let (zip_head, zip_chunked) = http_exchange(
            port,
            format!("GET /{token}/download-all.zip HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(zip_head.starts_with("HTTP/1.1 200"));
        assert!(zip_head.contains("Transfer-Encoding: chunked"));
        let zip = decode_http_chunked(&zip_chunked);

        // Locate EOCD at the end of the archive.
        let eocd_pos = zip.len() - 22;
        assert_eq!(&zip[eocd_pos..eocd_pos + 4], &0x0605_4b50u32.to_le_bytes());
        let entry_count = u16::from_le_bytes([zip[eocd_pos + 10], zip[eocd_pos + 11]]) as usize;
        assert_eq!(entry_count, 3);
        let cd_size = u32::from_le_bytes(zip[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
        let cd_offset = u32::from_le_bytes(zip[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
        assert_eq!(cd_offset + cd_size, eocd_pos);

        // Parse every Central Directory entry and verify its Local File Header, Data Descriptor,
        // CRC-32, and stored payload bytes!
        let mut cursor = cd_offset;
        let mut extracted: Vec<(String, Vec<u8>)> = Vec::new();
        for _ in 0..entry_count {
            assert_eq!(&zip[cursor..cursor + 4], &0x0201_4b50u32.to_le_bytes());
            let crc = u32::from_le_bytes(zip[cursor + 16..cursor + 20].try_into().unwrap());
            let size = u32::from_le_bytes(zip[cursor + 24..cursor + 28].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes([zip[cursor + 28], zip[cursor + 29]]) as usize;
            let extra_len = u16::from_le_bytes([zip[cursor + 30], zip[cursor + 31]]) as usize;
            let comment_len = u16::from_le_bytes([zip[cursor + 32], zip[cursor + 33]]) as usize;
            let lfh_off = u32::from_le_bytes(zip[cursor + 42..cursor + 46].try_into().unwrap()) as usize;
            let name = String::from_utf8(zip[cursor + 46..cursor + 46 + name_len].to_vec()).unwrap();
            cursor += 46 + name_len + extra_len + comment_len;

            assert_eq!(&zip[lfh_off..lfh_off + 4], &0x0403_4b50u32.to_le_bytes());
            let lfh_name_len = u16::from_le_bytes([zip[lfh_off + 26], zip[lfh_off + 27]]) as usize;
            let lfh_extra_len = u16::from_le_bytes([zip[lfh_off + 28], zip[lfh_off + 29]]) as usize;
            let data_start = lfh_off + 30 + lfh_name_len + lfh_extra_len;
            let data = zip[data_start..data_start + size].to_vec();
            assert_eq!(crc32_update(0xFFFF_FFFF, &data) ^ 0xFFFF_FFFF, crc);

            // Data descriptor immediately follows data.
            let dd_off = data_start + size;
            assert_eq!(&zip[dd_off..dd_off + 4], &0x0807_4b50u32.to_le_bytes());
            assert_eq!(
                u32::from_le_bytes(zip[dd_off + 4..dd_off + 8].try_into().unwrap()),
                crc
            );
            assert_eq!(
                u32::from_le_bytes(zip[dd_off + 8..dd_off + 12].try_into().unwrap()) as usize,
                size
            );
            extracted.push((name, data));
        }
        assert_eq!(cursor, eocd_pos);
        assert_eq!(extracted[0].0, "album/photo.jpg");
        assert_eq!(extracted[0].1, payload1);
        assert_eq!(extracted[1].0, "empty.txt");
        assert!(extracted[1].1.is_empty());
        assert_eq!(extracted[2].0, "empty (1).txt");
        assert_eq!(extracted[2].1, b"descriptor-zip-payload");

        let mut saw_completed = false;
        while let Ok(evt) = rx.try_recv() {
            if matches!(evt, WebDropEvent::Completed { summary, .. } if summary.total_bytes == payload1.len() as u64 + 22)
            {
                saw_completed = true;
            }
        }
        assert!(saw_completed);
        server.stop();
    }
}
