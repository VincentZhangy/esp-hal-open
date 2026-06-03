//! HTTP 客户端模块 - 用于上传摄像头帧到 API
//!
//! 功能：
//! 1. 基于 embassy-net TCP 实现轻量级 HTTP POST 客户端
//! 2. 支持原始 JPEG 二进制数据上传
//! 3. 超时控制与错误重试机制
//! 4. 自动 DNS 解析（支持 IP 地址和域名）
//!
//! 注意：使用 TcpSocket + 静态缓冲区而非 TcpClient，以避免 SocketSet 槽位耗尽导致 panic

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use embassy_net::tcp::TcpSocket;
use embassy_net::{Stack, Ipv4Address};
use embassy_time::{Duration, Timer, with_timeout};
use embedded_io_async::Write;
use log::{debug, error, info, warn};

/// HTTP 上传响应
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status_code: u16,
    pub body: Vec<u8>,
}

/// HTTP 客户端错误
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpError {
    DnsFailed,
    ConnectFailed,
    WriteFailed,
    ReadFailed,
    Timeout,
    InvalidResponse,
    StackNotReady,
}

impl core::fmt::Display for HttpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::DnsFailed => write!(f, "DNS resolution failed"),
            Self::ConnectFailed => write!(f, "TCP connection failed"),
            Self::WriteFailed => write!(f, "HTTP write failed"),
            Self::ReadFailed => write!(f, "HTTP read failed"),
            Self::Timeout => write!(f, "Request timeout"),
            Self::InvalidResponse => write!(f, "Invalid HTTP response"),
            Self::StackNotReady => write!(f, "Network stack not ready"),
        }
    }
}

// ========== 静态缓冲区 ==========
// 使用静态缓冲区而非 TcpClientState，避免 SocketSet 槽位耗尽
const HTTP_RX_BUF_SIZE: usize = 1024;
const HTTP_TX_BUF_SIZE: usize = 2048; // 增大以适应 HTTP 请求头 + 分片数据

// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut HTTP_RX_BUF: [u8; HTTP_RX_BUF_SIZE] = [0; HTTP_RX_BUF_SIZE];
// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut HTTP_TX_BUF: [u8; HTTP_TX_BUF_SIZE] = [0; HTTP_TX_BUF_SIZE];

/// 获取 TCP 套接字（从静态缓冲区）
///
/// 安全：每次调用返回独占引用，前一个套接字已被 drop
/// Stack<'static> 内部只包含一个 &'static 引用，所以可以安全地复制
fn create_socket(stack: Stack<'static>) -> TcpSocket<'static> {
    // SAFETY: 前一个 socket 已 drop，没有其他并发借用
    let rx_buf = unsafe { &mut *(&raw mut HTTP_RX_BUF) };
    let tx_buf = unsafe { &mut *(&raw mut HTTP_TX_BUF) };
    // Stack<'static> 只包含一个 &'static RefCell<Inner> 指针，可以安全复制
    let stack_copy = unsafe { core::ptr::read(&stack) };
    TcpSocket::new(stack_copy, rx_buf, tx_buf)
}

/// HTTP 客户端配置
#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    pub host: &'static str,
    pub port: u16,
    pub path: &'static str,
    pub timeout_secs: u32,
    pub max_retries: u32,
    pub retry_delay_ms: u64,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            host: crate::config::HTTP_API_HOST,
            port: crate::config::get_http_api_port(),
            path: crate::config::HTTP_API_PATH,
            timeout_secs: 10,
            max_retries: 3,
            retry_delay_ms: 500,
        }
    }
}

/// HTTP 客户端
pub struct HttpClient {
    config: HttpClientConfig,
    stack: Stack<'static>,
}

impl HttpClient {
    /// 创建新的 HTTP 客户端
    pub fn new(stack: Stack<'static>, config: HttpClientConfig) -> Self {
        Self {
            config,
            stack,
        }
    }

    /// 创建使用默认配置的客户端
    pub fn with_default_config(stack: Stack<'static>) -> Self {
        Self::new(stack, HttpClientConfig::default())
    }

    /// 上传 JPEG 帧数据
    pub async fn upload_frame(
        &self,
        jpeg_data: &[u8],
        frame_id: u32,
        timestamp: u64,
    ) -> Result<HttpResponse, HttpError> {
        let mut retry_count = 0;

        loop {
            debug!(
                "[HttpClient] Uploading frame {} ({} bytes, attempt {}/{})",
                frame_id,
                jpeg_data.len(),
                retry_count + 1,
                self.config.max_retries
            );

            match self._do_upload(jpeg_data, frame_id, timestamp).await {
                Ok(response) => {
                    info!(
                        "[HttpClient] Upload success: status={}",
                        response.status_code
                    );
                    return Ok(response);
                }
                Err(e) => {
                    retry_count += 1;
                    if retry_count >= self.config.max_retries {
                        error!(
                            "[HttpClient] Upload failed after {} attempts: {}",
                            retry_count, e
                        );
                        return Err(e);
                    }
                    warn!(
                        "[HttpClient] Upload attempt {} failed: {}, retrying...",
                        retry_count, e
                    );
                    Timer::after(Duration::from_millis(self.config.retry_delay_ms)).await;
                }
            }
        }
    }

    /// 执行实际的 HTTP 上传
    async fn _do_upload(
        &self,
        jpeg_data: &[u8],
        frame_id: u32,
        timestamp: u64,
    ) -> Result<HttpResponse, HttpError> {
        // 构建 HTTP POST 请求头
        let mut headers = Vec::new();

        let status_line = alloc::format!(
            "POST {} HTTP/1.1\r\n",
            self.config.path
        );
        headers.extend_from_slice(status_line.as_bytes());

        let host_header = alloc::format!("Host: {}\r\n", self.config.host);
        headers.extend_from_slice(host_header.as_bytes());

        headers.extend_from_slice(b"Content-Type: image/jpeg\r\n");

        let content_length = alloc::format!("Content-Length: {}\r\n", jpeg_data.len());
        headers.extend_from_slice(content_length.as_bytes());

        let frame_id_header = alloc::format!("X-Frame-ID: {}\r\n", frame_id);
        headers.extend_from_slice(frame_id_header.as_bytes());

        let timestamp_header = alloc::format!("X-Timestamp: {}\r\n", timestamp);
        headers.extend_from_slice(timestamp_header.as_bytes());

        headers.extend_from_slice(b"Connection: close\r\n");
        headers.extend_from_slice(b"\r\n");

        debug!("[HttpClient] Sending request to {}:{}", self.config.host, self.config.port);

        // 解析主机地址
        let addr = self._resolve_host().await?;

        // 创建 TCP socket 并连接
        let mut socket = create_socket(self.stack);

        socket
            .connect((addr, self.config.port))
            .await
            .map_err(|e| {
                error!("[HttpClient] Connect error: {:?}", e);
                HttpError::ConnectFailed
            })?;

        debug!("[HttpClient] TCP connected");

        // 发送请求头
        socket
            .write_all(&headers)
            .await
            .map_err(|e| {
                error!("[HttpClient] Write headers error: {:?}", e);
                HttpError::WriteFailed
            })?;

        // 发送 JPEG 数据
        socket
            .write_all(jpeg_data)
            .await
            .map_err(|e| {
                error!("[HttpClient] Write data error: {:?}", e);
                HttpError::WriteFailed
            })?;

        // Flush 确保数据发送完成
        socket
            .flush()
            .await
            .map_err(|e| {
                error!("[HttpClient] Flush error: {:?}", e);
                HttpError::WriteFailed
            })?;

        debug!("[HttpClient] Waiting for response...");

        // 读取响应（带超时）
        let response = with_timeout(
            Duration::from_secs(self.config.timeout_secs as u64),
            self._read_response(&mut socket)
        ).await
        .map_err(|_| {
            error!("[HttpClient] Response timeout");
            HttpError::Timeout
        })??;

        // 【关键修复】显式关闭 socket，释放 SocketSet 槽位
        socket.close();

        Ok(response)
    }

    /// 解析主机地址
    async fn _resolve_host(&self) -> Result<Ipv4Address, HttpError> {
        info!("[HttpClient] Resolving host: {}", self.config.host);
        
        // 尝试直接解析为 IP 地址
        if let Ok(ip) = self.config.host.parse::<Ipv4Address>() {
            info!("[HttpClient] Using IP address directly: {:?}", ip);
            return Ok(ip);
        }

        // 如果是域名，尝试 DNS 解析
        info!("[HttpClient] Host is not a valid IPv4, trying DNS resolution");
        
        // embassy-net 0.8 DNS 解析
        // 注意：需要确保 embassy-net 启用了 dns 特性
        match self.stack.dns_query(self.config.host, embassy_net::dns::DnsQueryType::A).await {
            Ok(addresses) => {
                for addr in addresses.iter() {
                    let embassy_net::IpAddress::Ipv4(v4) = addr;
                    info!("[HttpClient] DNS resolved to {:?}", *v4);
                    return Ok(*v4);
                }
                error!("[HttpClient] DNS returned no IPv4 addresses");
            }
            Err(e) => {
                error!("[HttpClient] DNS query failed: {:?}", e);
            }
        }
        
        // DNS 不可用或解析失败
        error!("[HttpClient] Cannot resolve host: {}. Invalid IP format or DNS unavailable", self.config.host);
        Err(HttpError::DnsFailed)
    }

    /// 读取 HTTP 响应
    async fn _read_response(
        &self,
        stream: &mut (impl embedded_io_async::Read + embedded_io_async::Write),
    ) -> Result<HttpResponse, HttpError> {
        let mut buffer = [0u8; 512];
        let mut response_body = Vec::new();
        let mut status_code: Option<u16> = None;
        let mut header_end = false;
        let mut total_bytes = 0;

        debug!("[HttpClient] Reading response...");

        loop {
            let n = stream
                .read(&mut buffer)
                .await
                .map_err(|e| {
                    error!("[HttpClient] Read error: {:?}", e);
                    HttpError::ReadFailed
                })?;

            if n == 0 {
                debug!("[HttpClient] Connection closed by server");
                break; // 连接关闭
            }

            total_bytes += n;

            // 解析状态码（只在第一块数据中解析）
            if status_code.is_none() {
                if let Ok(response_start) = core::str::from_utf8(&buffer[..n.min(100)]) {
                    if let Some(status_line) = response_start.lines().next() {
                        if status_line.starts_with("HTTP/1.") {
                            let parts: Vec<&str> = status_line.split_whitespace().collect();
                            if parts.len() >= 2 {
                                if let Ok(code) = parts[1].parse::<u16>() {
                                    status_code = Some(code);
                                    debug!("[HttpClient] Response status: {}", code);
                                }
                            }
                        }
                    }
                }
            }

            // 查找头部结束位置
            if !header_end {
                // 在缓冲区中查找 \r\n\r\n
                for i in 0..n.saturating_sub(3) {
                    if buffer[i..i+4] == [b'\r', b'\n', b'\r', b'\n'] {
                        header_end = true;
                        // 收集头部之后的数据
                        if i + 4 < n {
                            response_body.extend_from_slice(&buffer[i + 4..n]);
                        }
                        break;
                    }
                }
                
                // 如果找到头部结束，跳过本次循环的剩余部分
                if header_end {
                    continue;
                }
            }

            // 收集身体数据
            if header_end {
                // 限制响应体大小，避免内存溢出
                const MAX_BODY_SIZE: usize = 4096;
                if response_body.len() + n > MAX_BODY_SIZE {
                    warn!("[HttpClient] Response body too large, truncating");
                    let remaining = MAX_BODY_SIZE - response_body.len();
                    if remaining > 0 {
                        response_body.extend_from_slice(&buffer[..remaining]);
                    }
                    break;
                }
                response_body.extend_from_slice(&buffer[..n]);
            }
        }

        debug!(
            "[HttpClient] Response received: {} bytes total, body {} bytes",
            total_bytes,
            response_body.len()
        );

        Ok(HttpResponse {
            status_code: status_code.unwrap_or(0),
            body: response_body,
        })
    }

    // ========== 分片上传方法 ==========

    /// 初始化分片上传
    async fn init_chunked_upload(
        &self,
        device_no: &'static str,
        filename: &'static str,
        total_chunks: u32,
        file_size: u32,
    ) -> Result<(String, u32), ChunkedUploadError> {
        info!("[ChunkedUpload] init_chunked_upload: device={}, file={}, chunks={}, size={}",
            device_no, filename, total_chunks, file_size);

        let json_body = alloc::format!(
            r#"{{"device_no":"{}","filename":"{}","total_chunks":{},"file_size":{}}}"#,
            device_no, filename, total_chunks, file_size
        );

        let mut headers = Vec::new();
        let status_line = alloc::format!("POST /media/chunked/init HTTP/1.1\r\n");
        headers.extend_from_slice(status_line.as_bytes());
        let host_header = alloc::format!("Host: {}\r\n", self.config.host);
        headers.extend_from_slice(host_header.as_bytes());
        headers.extend_from_slice(b"Content-Type: application/json\r\n");
        let content_length = alloc::format!("Content-Length: {}\r\n", json_body.len());
        headers.extend_from_slice(content_length.as_bytes());
        headers.extend_from_slice(b"Connection: close\r\n");
        headers.extend_from_slice(b"\r\n");

        let addr = self._resolve_host().await.map_err(ChunkedUploadError::from)?;

        // 检查网络栈状态
        if self.stack.config_v4().is_none() {
            error!("[ChunkedUpload] Network stack NOT ready - no IPv4 config");
            return Err(ChunkedUploadError::HttpFailed(HttpError::StackNotReady));
        }

        let mut socket = create_socket(self.stack);
        socket
            .connect((addr, self.config.port))
            .await
            .map_err(|e| {
                error!("[ChunkedUpload] Connect error: {:?}", e);
                ChunkedUploadError::HttpFailed(HttpError::ConnectFailed)
            })?;

        socket.write_all(&headers).await.map_err(|e| {
            error!("[ChunkedUpload] Write headers error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.write_all(json_body.as_bytes()).await.map_err(|e| {
            error!("[ChunkedUpload] Write data error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.flush().await.map_err(|e| {
            error!("[ChunkedUpload] Flush error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        let response = with_timeout(
            Duration::from_secs(self.config.timeout_secs as u64),
            self._read_response(&mut socket)
        ).await
        .map_err(|_| {
            error!("[ChunkedUpload] Init timeout");
            ChunkedUploadError::HttpFailed(HttpError::Timeout)
        })??;

        if response.status_code != 200 {
            error!("[ChunkedUpload] Init failed with status: {}", response.status_code);
            socket.close();
            return Err(ChunkedUploadError::ServerError);
        }

        // 【关键修复】显式关闭 socket，释放 SocketSet 槽位
        socket.close();

        let response_str = core::str::from_utf8(&response.body)
            .map_err(|_| ChunkedUploadError::ParseFailed)?;

        let upload_id = extract_json_string(response_str, "upload_id")
            .ok_or(ChunkedUploadError::ParseFailed)?;
        let chunk_size = extract_json_number(response_str, "chunk_size")
            .ok_or(ChunkedUploadError::ParseFailed)?;

        info!("[ChunkedUpload] Init success: upload_id={}, chunk_size={}", upload_id, chunk_size);
        Ok((upload_id, chunk_size))
    }

    /// 上传单个分片
    async fn upload_chunk(
        &self,
        upload_id: &str,
        chunk_index: u32,
        chunk_data: &[u8],
    ) -> Result<(), ChunkedUploadError> {
        let chunk_path = alloc::format!("/media/chunked/{}/{}", upload_id, chunk_index);

        let mut headers = Vec::new();
        let status_line = alloc::format!("POST {} HTTP/1.1\r\n", chunk_path);
        headers.extend_from_slice(status_line.as_bytes());
        let host_header = alloc::format!("Host: {}\r\n", self.config.host);
        headers.extend_from_slice(host_header.as_bytes());
        headers.extend_from_slice(b"Content-Type: application/octet-stream\r\n");
        let content_length = alloc::format!("Content-Length: {}\r\n", chunk_data.len());
        headers.extend_from_slice(content_length.as_bytes());
        headers.extend_from_slice(b"Connection: close\r\n");
        headers.extend_from_slice(b"\r\n");

        let addr = self._resolve_host().await.map_err(ChunkedUploadError::from)?;

        let mut socket = create_socket(self.stack);
        socket
            .connect((addr, self.config.port))
            .await
            .map_err(|e| {
                error!("[ChunkedUpload] Chunk connect error: {:?}", e);
                ChunkedUploadError::HttpFailed(HttpError::ConnectFailed)
            })?;

        socket.write_all(&headers).await.map_err(|e| {
            error!("[ChunkedUpload] Write chunk headers error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.write_all(chunk_data).await.map_err(|e| {
            error!("[ChunkedUpload] Write chunk data error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.flush().await.map_err(|e| {
            error!("[ChunkedUpload] Chunk flush error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        let response = with_timeout(
            Duration::from_secs(self.config.timeout_secs as u64),
            self._read_response(&mut socket)
        ).await
        .map_err(|_| {
            error!("[ChunkedUpload] Chunk upload timeout");
            ChunkedUploadError::HttpFailed(HttpError::Timeout)
        })??;

        if response.status_code != 200 {
            error!("[ChunkedUpload] Chunk {} upload failed with status: {}", chunk_index, response.status_code);
            socket.close();
            return Err(ChunkedUploadError::ServerError);
        }

        // 【关键修复】显式关闭 socket，释放 SocketSet 槽位
        socket.close();

        debug!("[ChunkedUpload] Chunk {} uploaded successfully", chunk_index);
        Ok(())
    }

    /// 完成分片上传
    async fn complete_chunked_upload(
        &self,
        upload_id: &str,
    ) -> Result<(), ChunkedUploadError> {
        info!("[ChunkedUpload] complete_chunked_upload: {}", upload_id);

        let json_body = alloc::format!(r#"{{"upload_id":"{}"}}"#, upload_id);

        let mut headers = Vec::new();
        let status_line = alloc::format!("POST /media/chunked/complete HTTP/1.1\r\n");
        headers.extend_from_slice(status_line.as_bytes());
        let host_header = alloc::format!("Host: {}\r\n", self.config.host);
        headers.extend_from_slice(host_header.as_bytes());
        headers.extend_from_slice(b"Content-Type: application/json\r\n");
        let content_length = alloc::format!("Content-Length: {}\r\n", json_body.len());
        headers.extend_from_slice(content_length.as_bytes());
        headers.extend_from_slice(b"Connection: close\r\n");
        headers.extend_from_slice(b"\r\n");

        let addr = self._resolve_host().await.map_err(ChunkedUploadError::from)?;

        let mut socket = create_socket(self.stack);
        socket
            .connect((addr, self.config.port))
            .await
            .map_err(|e| {
                error!("[ChunkedUpload] Complete connect error: {:?}", e);
                ChunkedUploadError::HttpFailed(HttpError::ConnectFailed)
            })?;

        socket.write_all(&headers).await.map_err(|e| {
            error!("[ChunkedUpload] Write complete headers error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.write_all(json_body.as_bytes()).await.map_err(|e| {
            error!("[ChunkedUpload] Write complete data error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        socket.flush().await.map_err(|e| {
            error!("[ChunkedUpload] Complete flush error: {:?}", e);
            ChunkedUploadError::HttpFailed(HttpError::WriteFailed)
        })?;

        let response = with_timeout(
            Duration::from_secs(self.config.timeout_secs as u64),
            self._read_response(&mut socket)
        ).await
        .map_err(|_| {
            error!("[ChunkedUpload] Complete timeout");
            ChunkedUploadError::HttpFailed(HttpError::Timeout)
        })??;

        if response.status_code != 200 {
            error!("[ChunkedUpload] Complete failed with status: {}", response.status_code);
            socket.close();
            return Err(ChunkedUploadError::ServerError);
        }

        // 【关键修复】显式关闭 socket，释放 SocketSet 槽位
        socket.close();

        info!("[ChunkedUpload] Upload completed: {}", upload_id);
        Ok(())
    }

    /// 辅助函数：从 JSON 中提取字符串值
    fn _extract_json_string(&self, json: &str, key: &str) -> Option<String> {
        let search_key = alloc::format!("\"{}\":", key);
        if let Some(start_pos) = json.find(&search_key) {
            let after_key = &json[start_pos + search_key.len()..];
            // 跳过空白字符
            let trimmed = after_key.trim_start();
            if trimmed.starts_with('"') {
                let value_start = 1; // 跳过开头的引号
                if let Some(value_end) = trimmed[value_start..].find('"') {
                    return Some(trimmed[value_start..value_start + value_end].to_string());
                }
            }
        }
        None
    }

    /// 辅助函数：从 JSON 中提取数字值
    fn _extract_json_number(&self, json: &str, key: &str) -> Option<u32> {
        let search_key = alloc::format!("\"{}\":", key);
        if let Some(start_pos) = json.find(&search_key) {
            let after_key = &json[start_pos + search_key.len()..];
            // 跳过空白字符
            let trimmed = after_key.trim_start();
            // 提取数字
            let num_str: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !num_str.is_empty() {
                return num_str.parse::<u32>().ok();
            }
        }
        None
    }

    /// 分片上传帧数据（完整流程）
    pub async fn chunked_upload_frame(
        &self,
        jpeg_data: &[u8],
        frame_id: u32,
        _timestamp: u64,
        device_no: &'static str,
    ) -> Result<(), ChunkedUploadError> {
        info!(
            "[ChunkedUpload] Starting chunked upload for frame {} ({} bytes)",
            frame_id,
            jpeg_data.len()
        );

        const CHUNK_SIZE: u32 = 32 * 1024; // 32KB per chunk
        let file_size = jpeg_data.len() as u32;
        let total_chunks = (file_size + CHUNK_SIZE - 1) / CHUNK_SIZE;

        info!(
            "[ChunkedUpload] File size: {}, chunks: {}",
            file_size, total_chunks
        );

        let mut retry_count = 0;
        let max_retries = self.config.max_retries;

        loop {
            match self._do_chunked_upload(
                jpeg_data,
                device_no,
                CHUNK_SIZE,
            ).await {
                Ok(_) => {
                    info!("[ChunkedUpload] Frame {} upload completed", frame_id);
                    return Ok(());
                }
                Err(e) => {
                    retry_count += 1;
                    if retry_count >= max_retries {
                        error!(
                            "[ChunkedUpload] Upload failed after {} attempts: {}",
                            retry_count, e
                        );
                        return Err(e);
                    }
                    warn!(
                        "[ChunkedUpload] Upload attempt {} failed: {}, retrying...",
                        retry_count, e
                    );
                    Timer::after(Duration::from_millis(self.config.retry_delay_ms)).await;
                }
            }
        }
    }

    /// 执行实际的分片上传流程
    async fn _do_chunked_upload(
        &self,
        jpeg_data: &[u8],
        device_no: &'static str,
        chunk_size: u32,
    ) -> Result<(), ChunkedUploadError> {
        let file_size = jpeg_data.len() as u32;
        let total_chunks = (file_size + chunk_size - 1) / chunk_size;

        // 步骤 1: 初始化上传
        let (upload_id, _) = self.init_chunked_upload(
            device_no,
            "frame.jpg",
            total_chunks,
            file_size,
        ).await?;

        info!("[ChunkedUpload] Init success: upload_id={}", upload_id);

        // 步骤 2: 上传所有分片
        let mut chunk_index = 1;
        let mut offset = 0;

        while offset < file_size {
            let end = (offset + chunk_size).min(file_size);
            let chunk_data = &jpeg_data[offset as usize..end as usize];

            info!("[ChunkedUpload] Uploading chunk {}/{} ({} bytes)", chunk_index, total_chunks, chunk_data.len());

            self.upload_chunk(&upload_id, chunk_index, chunk_data).await?;

            info!(
                "[ChunkedUpload] Chunk {}/{} uploaded successfully",
                chunk_index, total_chunks
            );

            offset = end;
            chunk_index += 1;

            Timer::after(Duration::from_millis(50)).await;
        }

        // 步骤 3: 完成上传
        info!("[ChunkedUpload] All chunks uploaded, completing...");
        self.complete_chunked_upload(&upload_id).await?;

        info!("[ChunkedUpload] _do_chunked_upload completed successfully");
        Ok(())
    }
}

/// 便捷的上传函数（使用全局默认配置）
pub async fn upload_frame_to_api(
    stack: Stack<'static>,
    jpeg_data: &[u8],
    frame_id: u32,
    timestamp: u64,
) -> Result<HttpResponse, HttpError> {
    let client = HttpClient::with_default_config(stack);
    client.upload_frame(jpeg_data, frame_id, timestamp).await
}

/// 便捷的分片上传函数（使用全局默认配置）
pub async fn chunked_upload_frame_to_api(
    stack: Stack<'static>,
    jpeg_data: &[u8],
    frame_id: u32,
    timestamp: u64,
    device_no: &'static str,
) -> Result<(), ChunkedUploadError> {
    let client = HttpClient::with_default_config(stack);
    client.chunked_upload_frame(jpeg_data, frame_id, timestamp, device_no).await
}

// ========== 分片上传错误类型 ==========

/// 分片上传错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkedUploadError {
    HttpFailed(HttpError),
    ParseFailed,
    InvalidUploadId,
    ServerError,
}

impl core::fmt::Display for ChunkedUploadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::HttpFailed(e) => write!(f, "HTTP error: {}", e),
            Self::ParseFailed => write!(f, "Response parse failed"),
            Self::InvalidUploadId => write!(f, "Invalid upload ID"),
            Self::ServerError => write!(f, "Server error"),
        }
    }
}

impl From<HttpError> for ChunkedUploadError {
    fn from(e: HttpError) -> Self {
        Self::HttpFailed(e)
    }
}

// ========== JSON 辅助函数 ==========

/// 从 JSON 中提取字符串值
fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let search_key = alloc::format!("\"{}\":", key);
    if let Some(start_pos) = json.find(&search_key) {
        let after_key = &json[start_pos + search_key.len()..];
        let trimmed = after_key.trim_start();
        if trimmed.starts_with('"') {
            let value_start = 1;
            if let Some(value_end) = trimmed[value_start..].find('"') {
                return Some(trimmed[value_start..value_start + value_end].to_string());
            }
        }
    }
    None
}

/// 从 JSON 中提取数字值
fn extract_json_number(json: &str, key: &str) -> Option<u32> {
    let search_key = alloc::format!("\"{}\":", key);
    if let Some(start_pos) = json.find(&search_key) {
        let after_key = &json[start_pos + search_key.len()..];
        let trimmed = after_key.trim_start();
        let num_str: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !num_str.is_empty() {
            return num_str.parse::<u32>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_http_error_display() {
        assert_eq!(
            alloc::format!("{}", HttpError::Timeout),
            "Request timeout"
        );
    }
}
