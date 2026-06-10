//! WebSocket 客户端 - 用于通过 WebSocket 发送摄像头帧
//!
//! 核心架构（重构后）：
//! - TCP 缓冲区：16KB TX + 4KB RX（适应 ESP32-S3 DRAM 限制）
//! - 直接连接管理：WebSocketActor 直接调用 connect/send/disconnect，无中间 Channel
//! - 读写分离：process_server_frames() 短超时处理控制帧，send_frame_with_timeout() 发送数据
//! - 优雅/错误退出区分：优雅退出发送 Close 并等待，错误退出直接关闭
//! - 发送超时：单帧超过 2 秒未完成则主动断开重连
//! - 随机 masking key（RFC 6455 合规）
//! - 原子状态同步

use alloc::string::ToString;
use alloc::vec::Vec;
use embassy_futures::select::{Either, select};
use embassy_net::tcp::{State, TcpSocket};
use embassy_net::{IpAddress, Stack};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write;
use log::{debug, error, info, warn};
use sha1::Digest;

// ========== 静态缓冲区（PSRAM 中有足够空间） ==========
// ESP32-S3 有 PSRAM 可用，增大缓冲区以容纳更大的相机帧
const WS_RX_BUF_SIZE: usize = 8 * 1024;  // 8KB RX
const WS_TX_BUF_SIZE: usize = 16 * 1024; // 16KB TX（相机帧约 10.8KB）
// #[unsafe(link_section = ".ext_ram.bss")
#[unsafe(link_section = ".psram.bss")]
static mut WS_RX_BUF: [u8; WS_RX_BUF_SIZE] = [0; WS_RX_BUF_SIZE];
// #[unsafe(link_section = ".ext_ram.bss")]
#[unsafe(link_section = ".psram.bss")]
static mut WS_TX_BUF: [u8; WS_TX_BUF_SIZE] = [0; WS_TX_BUF_SIZE];

fn create_ws_socket(stack: Stack<'static>) -> TcpSocket<'static> {
    let rx_buf = unsafe { &mut *core::ptr::addr_of_mut!(WS_RX_BUF) };
    let tx_buf = unsafe { &mut *core::ptr::addr_of_mut!(WS_TX_BUF) };
    TcpSocket::new(stack, rx_buf, tx_buf)
}

/// WebSocket 客户端配置
#[derive(Debug, Clone)]
pub struct WebSocketConfig {
    pub host: &'static str,
    pub port: u16,
    pub path: &'static str,
    pub timeout_secs: u32,
    pub max_retries: u32,
    pub retry_delay_ms: u64,
    /// 心跳间隔（秒），0 = 禁用
    pub ping_interval_secs: u32,
    /// 网络慢时是否丢帧（实时视频推荐 true）
    pub drop_on_channel_full: bool,
    /// 单帧发送超时（秒），视频流推荐 2 秒
    pub frame_send_timeout_secs: u32,
    /// 设备 ID（用于 WebSocket 连接的 query 参数）
    pub device_id: &'static str,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            host: crate::config::WEB_SOCKET_HOST,
            port: crate::config::get_web_socket_port(),
            path: crate::config::WEB_SOCKET_PATH,
            timeout_secs: 10,
            max_retries: 3,
            retry_delay_ms: 1000,
            ping_interval_secs: 20,
            drop_on_channel_full: true,
            frame_send_timeout_secs: 2, // 从 5 秒降低到 2 秒
            device_id: "",              // 需要在创建时设置
        }
    }
}

/// WebSocket 错误类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSocketError {
    ConnectFailed,
    HandshakeFailed,
    /// 服务端在 HTTP 升级阶段关闭了 TCP 连接（与 HandshakeFailed 区分，便于重连策略判断）
    HandshakeConnectionClosed,
    HandshakeRejected(u16),
    WriteFailed,
    ReadFailed,
    Timeout,
    InvalidFrame,
    ChannelFull,
    NotConnected,
    DnsFailed,
}

impl From<embassy_net::tcp::Error> for WebSocketError {
    fn from(_: embassy_net::tcp::Error) -> Self {
        WebSocketError::ReadFailed
    }
}

impl core::fmt::Display for WebSocketError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ConnectFailed => write!(f, "TCP connection failed"),
            Self::HandshakeFailed => write!(f, "WebSocket handshake failed"),
            Self::HandshakeConnectionClosed => write!(f, "WebSocket handshake connection closed by server"),
            Self::HandshakeRejected(code) => write!(f, "WebSocket handshake rejected (HTTP {})", code),
            Self::WriteFailed => write!(f, "WebSocket write failed"),
            Self::ReadFailed => write!(f, "WebSocket read failed"),
            Self::Timeout => write!(f, "Operation timeout"),
            Self::InvalidFrame => write!(f, "Invalid WebSocket frame"),
            Self::ChannelFull => write!(f, "Send channel full"),
            Self::NotConnected => write!(f, "Not connected to server"),
            Self::DnsFailed => write!(f, "DNS resolution failed"),
        }
    }
}

/// 控制帧事件（供上层处理）
#[derive(Debug, PartialEq, Eq)]
pub enum ControlEvent {
    Pong,
    Close(u16),
}

/// WebSocket 连接状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WebSocketState {
    Disconnected = 0,
    Connecting = 1,
    Connected = 2,
    Error = 3,
}

impl WebSocketState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Disconnected,
            1 => Self::Connecting,
            2 => Self::Connected,
            _ => Self::Disconnected,
        }
    }
}

/// 原子状态存储
struct AtomicState {
    inner: core::sync::atomic::AtomicU8,
}

impl AtomicState {
    const fn new(initial: WebSocketState) -> Self {
        Self {
            inner: core::sync::atomic::AtomicU8::new(initial as u8),
        }
    }
    fn store(&self, state: WebSocketState) {
        self.inner
            .store(state as u8, core::sync::atomic::Ordering::Relaxed);
    }
    fn load(&self) -> WebSocketState {
        WebSocketState::from_u8(self.inner.load(core::sync::atomic::Ordering::Relaxed))
    }
}

/// 全局状态实例
static WS_STATE: AtomicState = AtomicState::new(WebSocketState::Disconnected);

/// 获取当前 WebSocket 连接状态（供其他模块查询）
/// 
/// 这是一个轻量级的原子操作，可以在不持有 WebSocketClient 实例的情况下查询状态
pub fn get_ws_state() -> WebSocketState {
    WS_STATE.load()
}

/// WebSocket 客户端
pub struct WebSocketClient {
    config: WebSocketConfig,
    stack: Stack<'static>,
    socket: Option<TcpSocket<'static>>,
    state: WebSocketState,
}

impl WebSocketClient {
    pub fn new(stack: Stack<'static>, config: WebSocketConfig) -> Self {
        Self {
            config,
            stack,
            socket: None,
            state: WebSocketState::Disconnected,
        }
    }

    pub fn with_default_config(stack: Stack<'static>) -> Self {
        Self::new(stack, WebSocketConfig::default())
    }

    /// 获取当前连接状态（原子读取，与全局状态同步）
    pub fn state(&self) -> WebSocketState {
        self.state
    }

    /// 是否已连接
    pub fn is_connected(&self) -> bool {
        self.state == WebSocketState::Connected
    }

    pub fn into_stack(self) -> Stack<'static> {
        self.stack
    }

    /// TCP 连接 + WS 握手。成功后设置 state = Connected。
    pub async fn connect(&mut self) -> Result<(), WebSocketError> {
        info!(
            "[WebSocketClient] Connecting to ws://{}:{}{}",
            self.config.host, self.config.port, self.config.path
        );

        // 【关键修复】重连前等待，让旧 TCP 状态完全清理
        // 避免快速重连导致服务端拒绝握手（旧 session 未 timeout）
        Timer::after(Duration::from_millis(500)).await;

        WS_STATE.store(WebSocketState::Connecting);
        self.state = WebSocketState::Connecting;

        let addr = resolve_host(
            &self.stack,
            self.config.host,
            Duration::from_secs(self.config.timeout_secs as u64),
        )
        .await?;

        let socket = create_ws_socket(self.stack.clone());
        let mut socket = socket;

        if let Err(e) = with_timeout(
            Duration::from_secs(self.config.timeout_secs as u64),
            socket.connect((addr, self.config.port)),
        )
        .await
        {
            error!("[WebSocketClient] TCP connect failed: {:?}", e);
            socket.close();
            return Err(WebSocketError::ConnectFailed);
        }
        info!("[WebSocketClient] TCP connect returned, waiting for Established state");

        // 等待 TCP 状态变为 Established
        let connect_deadline = Instant::now() + Duration::from_secs(self.config.timeout_secs as u64);
        loop {
            let tcp_state = socket.state();
            debug!("[WebSocketClient] TCP state: {:?}", tcp_state);
            match tcp_state {
                State::Established => {
                    info!("[WebSocketClient] TCP connection established");
                    break;
                }
                State::Closed | State::Listen | State::SynSent | State::SynReceived
                | State::FinWait1 | State::FinWait2 | State::Closing | State::TimeWait
                | State::CloseWait | State::LastAck => {
                    if Instant::now() >= connect_deadline {
                        error!("[WebSocketClient] TCP connection timeout in state {:?}", tcp_state);
                        socket.close();
                        return Err(WebSocketError::ConnectFailed);
                    }
                    Timer::after(Duration::from_millis(50)).await;
                }
            }
        }

        if let Err(e) = do_handshake(&mut socket, &self.config).await {
            error!("[WebSocketClient] WebSocket handshake failed: {}", e);
            socket.close();
            return Err(e);
        }

        WS_STATE.store(WebSocketState::Connected);
        self.state = WebSocketState::Connected;
        self.socket = Some(socket);
        info!("[WebSocketClient] WebSocket connection established");
        Ok(())
    }

    /// 优雅关闭 TCP socket。设置 state = Disconnected。
    pub fn disconnect(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            WS_STATE.store(WebSocketState::Disconnected);
            self.state = WebSocketState::Disconnected;
            socket.close();
            debug!("[WebSocketClient] TCP socket closed");
        }
    }

    /// 处理待处理的服务端帧（ping/pong/close），短超时返回。
    ///
    /// 返回：
    /// - `Ok(Some(ControlEvent::Close(code)))`：收到服务端 Close 帧
    /// - `Ok(Some(ControlEvent::Pong))`：收到 Pong 帧（标准或文本）
    /// - `Ok(None)`：无控制帧或只有 Ping（Ping 已自动回复）
    /// - `Err(e)`：读错误
    pub async fn process_server_frames(&mut self) -> Result<Option<ControlEvent>, WebSocketError> {
        let socket = self.socket.as_mut().ok_or(WebSocketError::NotConnected)?;
        let mut rx_buf = [0u8; 256];

        let read_result =
            with_timeout(Duration::from_millis(5), read_server_frame(socket, &mut rx_buf)).await;

        match read_result {
            Ok(Ok(frame)) => match frame {
                ServerFrame::Close { code } => {
                    info!("[WebSocketClient] Server Close (code={})", code);
                    return Ok(Some(ControlEvent::Close(code)));
                }
                ServerFrame::Ping(payload) => {
                    debug!("[WebSocketClient] Ping received ({} bytes)", payload.len());
                    // 发送 Pong 控制帧响应
                    if let Err(e) = send_pong_frame(socket, &payload).await {
                        warn!("[WebSocketClient] Pong send failed: {}", e);
                    }
                    Ok(None)  // Ping 不需要通知上层
                }
                ServerFrame::Pong(_payload) => {
                    debug!("[WebSocketClient] Pong control received");
                    Ok(Some(ControlEvent::Pong))
                }
                ServerFrame::TextPing => {
                    debug!("[WebSocketClient] Text-frame ping received, sending text pong");
                    // 回复文本帧 {"type":"pong"}
                    if let Err(e) = send_text_pong_frame(socket).await {
                        warn!("[WebSocketClient] Text pong send failed: {}", e);
                    }
                    Ok(None)
                }
                ServerFrame::TextPong => {
                    debug!("[WebSocketClient] Text-frame pong received");
                    Ok(Some(ControlEvent::Pong))  // 文本 Pong 也视为心跳回复
                }
            },
            Ok(Err(e)) => {
                // InvalidFrame（数据帧跳过）是预期行为，返回 None 继续
                if e != WebSocketError::InvalidFrame {
                    return Err(e);
                }
                Ok(None)
            }
            Err(_) => {
                // 读取超时（预期内），无控制帧
                Ok(None)
            }
        }
    }

    /// 发送二进制帧，带超时。
    pub async fn send_frame_with_timeout(
        &mut self,
        data: &'static [u8],
        timeout: Duration,
    ) -> Result<(), WebSocketError> {
        let socket = self.socket.as_mut().ok_or(WebSocketError::NotConnected)?;
        match with_timeout(timeout, send_binary_frame(socket, data)).await {
            Ok(Ok(())) => {
                debug!("[WebSocketClient] Frame sent ({} bytes)", data.len());
                Ok(())
            }
            Ok(Err(e)) => {
                warn!("[WebSocketClient] Frame send failed: {}", e);
                Err(e)
            }
            Err(_) => {
                warn!(
                    "[WebSocketClient] Frame send timeout ({}ms)",
                    timeout.as_millis()
                );
                Err(WebSocketError::Timeout)
            }
        }
    }

    /// 发送 Ping 帧（内部心跳用）
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<(), WebSocketError> {
        let socket = self.socket.as_mut().ok_or(WebSocketError::NotConnected)?;
        send_ping_frame(socket, payload).await
    }

    /// 发送 Pong 响应
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<(), WebSocketError> {
        let socket = self.socket.as_mut().ok_or(WebSocketError::NotConnected)?;
        send_pong_frame(socket, payload).await
    }
}

/// 解析主机地址（支持 DNS）
async fn resolve_host(
    stack: &Stack<'static>,
    host: &str,
    timeout: Duration,
) -> Result<IpAddress, WebSocketError> {
    if let Ok(ip) = host.parse::<IpAddress>() {
        debug!("[WebSocketBG] Using IP address: {}", ip);
        return Ok(ip);
    }

    info!("[WebSocketBG] Resolving host: {}", host);
    let result = with_timeout(
        timeout,
        stack.dns_query(host, embassy_net::dns::DnsQueryType::A),
    )
        .await;
    match result {
        Ok(Ok(ips)) => {
            if let Some(addr) = ips.first() {
                debug!("[WebSocketBG] Resolved {} -> {}", host, addr);
                Ok(*addr)
            } else {
                error!("[WebSocketBG] No IP found for {}", host);
                Err(WebSocketError::DnsFailed)
            }
        }
        Ok(Err(e)) => {
            error!("[WebSocketBG] DNS error: {:?}", e);
            Err(WebSocketError::DnsFailed)
        }
        Err(_) => {
            error!("[WebSocketBG] DNS timeout");
            Err(WebSocketError::Timeout)
        }
    }
}

/// 服务器帧类型（控制帧 + 文本心跳帧）
enum ServerFrame {
    Close { code: u16 },
    Ping(Vec<u8>),       // 标准 Ping 控制帧 (opcode 0x9)
    Pong(Vec<u8>),       // 标准 Pong 控制帧 (opcode 0xA)
    TextPing,            // 文本帧 {"type":"ping"} 应用层心跳
    TextPong,            // 文本帧 {"type":"pong"} 应用层心跳响应
}

/// 读取服务器帧（RFC 6455 合规）
/// 
/// 【修改】只处理控制帧（Ping/Pong/Close），数据帧直接跳过不接收
async fn read_server_frame(
    socket: &mut TcpSocket<'_>,
    buf: &mut [u8],
) -> Result<ServerFrame, WebSocketError> {
    read_exact(socket, &mut buf[..2]).await?;
    let first_byte = buf[0];
    let second_byte = buf[1];
    let fin = (first_byte & 0x80) != 0;
    let opcode = first_byte & 0x0F;
    let masked = (second_byte & 0x80) != 0;

    if masked {
        error!("[WebSocketBG] Server frame has mask bit set");
        return Err(WebSocketError::InvalidFrame);
    }

    let payload_len = match second_byte & 0x7F {
        126 => {
            read_exact(socket, &mut buf[..2]).await?;
            ((buf[0] as usize) << 8) | (buf[1] as usize)
        }
        127 => {
            read_exact(socket, &mut buf[..8]).await?;
            ((buf[4] as usize) << 24)
                | ((buf[5] as usize) << 16)
                | ((buf[6] as usize) << 8)
                | (buf[7] as usize)
        }
        n => n as usize,
    };

    if opcode >= 0x08 && payload_len > 125 {
        error!(
            "[WebSocketBG] Control frame payload too large: {}",
            payload_len
        );
        return Err(WebSocketError::InvalidFrame);
    }

    if opcode >= 0x08 && !fin {
        error!("[WebSocketBG] Control frame with FIN=0");
        return Err(WebSocketError::InvalidFrame);
    }

    // 【关键修改】数据帧（opcode 0x01/0x02/0x00）通常跳过，但需检测文本心跳
    // 服务端可能发 {"type":"pong"} 或 {"type":"ping"} 文本帧而非标准控制帧
    if opcode == 0x01 || opcode == 0x02 || opcode == 0x00 {
        if opcode == 0x01 {
            let mut payload = Vec::new();
            let read_len = payload_len.min(256);
            if read_len > 0 {
                payload.resize(read_len, 0);
                read_exact(socket, &mut payload).await?;
            }
            if payload_len > 256 {
                skip_bytes(socket, payload_len - 256).await?;
            }
            if let Ok(text) = core::str::from_utf8(&payload) {
                let is_pong = text.contains(r#""type":"pong""#)
                    || text.contains(r#""type": "pong""#)
                    || text.trim() == "pong";
                if is_pong {
                    debug!("[WebSocketBG] Text-frame pong detected");
                    return Ok(ServerFrame::TextPong);
                }
                let is_ping = text.contains(r#""type":"ping""#)
                    || text.contains(r#""type": "ping""#)
                    || text.contains(r#""type":"heartbeat""#)
                    || text.contains(r#""type": "heartbeat""#)
                    || text.trim() == "ping";
                if is_ping {
                    debug!("[WebSocketBG] Text-frame ping detected, sending text pong");
                    return Ok(ServerFrame::TextPing);
                }
            }
        } else {
            skip_bytes(socket, payload_len).await?;
        }
        return Err(WebSocketError::InvalidFrame);
    }

    // 控制帧必须 FIN=1
    if !fin {
        error!("[WebSocketBG] Control frame with FIN=0");
        skip_bytes(socket, payload_len).await?;
        return Err(WebSocketError::InvalidFrame);
    }

    // 只处理控制帧（Close/Ping/Pong）
    match opcode {
        0x8 => {
            // Close 帧：读取 payload
            let mut payload = Vec::new();
            if payload_len > 0 {
                payload.resize(payload_len, 0);
                read_exact(socket, &mut payload).await?;
            }
            let code = if payload.len() >= 2 {
                ((payload[0] as u16) << 8) | (payload[1] as u16)
            } else if payload.is_empty() {
                1005
            } else {
                return Err(WebSocketError::InvalidFrame);
            };
            Ok(ServerFrame::Close { code })
        }
        0x9 => {
            // Ping 帧：读取 payload
            let mut payload = Vec::new();
            if payload_len > 0 {
                payload.resize(payload_len, 0);
                read_exact(socket, &mut payload).await?;
            }
            Ok(ServerFrame::Ping(payload))
        }
        0xA => {
            // Pong 帧：读取 payload
            let mut payload = Vec::new();
            if payload_len > 0 {
                payload.resize(payload_len, 0);
                read_exact(socket, &mut payload).await?;
            }
            Ok(ServerFrame::Pong(payload))
        }
        _ => {
            // 未知帧：跳过 payload
            debug!("[WebSocketBG] Unknown opcode: 0x{:02X}, skipping", opcode);
            skip_bytes(socket, payload_len).await?;
            Err(WebSocketError::InvalidFrame)
        }
    }
}

/// 跳过指定数量的字节（用于忽略不需要的数据帧）
async fn skip_bytes(socket: &mut TcpSocket<'_>, count: usize) -> Result<(), WebSocketError> {
    let mut buf = [0u8; 256];
    let mut remaining = count;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = socket.read(&mut buf[..to_read]).await.map_err(|_| WebSocketError::ReadFailed)?;
        if n == 0 {
            return Err(WebSocketError::ReadFailed);
        }
        remaining -= n;
    }
    Ok(())
}

/// 读取精确数量的字节
async fn read_exact(socket: &mut TcpSocket<'_>, buf: &mut [u8]) -> Result<(), WebSocketError> {
    let mut offset = 0;
    while offset < buf.len() {
        match socket.read(&mut buf[offset..]).await {
            Ok(0) => return Err(WebSocketError::ReadFailed),
            Ok(n) => offset += n,
            Err(_) => return Err(WebSocketError::ReadFailed),
        }
    }
    Ok(())
}

/// 优雅/错误关闭
///
/// graceful = true：收到服务器 Close 帧，发送 Close 响应并等待
/// graceful = false：网络错误/超时，直接关闭 socket（不尝试发送 Close）
async fn graceful_close(socket: &mut TcpSocket<'_>, graceful: bool) {
    WS_STATE.store(WebSocketState::Disconnected);

    if !graceful {
        // 错误退出：直接关闭，不尝试发送 Close
        debug!("[WebSocketBG] Error exit, closing socket without Close frame");
        socket.close();
        return;
    }

    // 优雅退出：发送 Close 帧并等待响应
    if let Err(e) = send_close_frame(socket, Some(1000)).await {
        debug!("[WebSocketBG] Failed to send Close: {}", e);
        socket.close();
        return;
    }

    // 等待服务器 Close 响应，最多 2 秒
    let mut buf = [0u8; 128];
    let start = Instant::now();
    let timeout = Duration::from_secs(2);
    loop {
        if Instant::now() - start >= timeout {
            debug!("[WebSocketBG] No Close response from server within 2s, closing TCP");
            break;
        }
        match with_timeout(Duration::from_millis(100), socket.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => {
                if n >= 2 && (buf[0] & 0x0F) == 0x8 {
                    info!("[WebSocketBG] Received Close response from server");
                    break;
                }
            }
            _ => {}
        }
    }

    socket.close();
    debug!("[WebSocketBG] TCP socket closed");
}

/// 发送 Close 帧
async fn send_close_frame(
    socket: &mut TcpSocket<'_>,
    status_code: Option<u16>,
) -> Result<(), WebSocketError> {
    let mask_key = generate_mask_key();
    let mut frame = Vec::new();
    frame.push(0x88);

    if let Some(code) = status_code {
        frame.push(0x80 | 2);
        frame.extend_from_slice(&mask_key);
        frame.push((code >> 8) as u8 ^ mask_key[0]);
        frame.push(code as u8 ^ mask_key[1]);
    } else {
        frame.push(0x80);
        frame.extend_from_slice(&mask_key);
    }

    socket
        .write_all(&frame)
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    socket
        .flush()
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    debug!("[WebSocketBG] Sent Close frame");
    Ok(())
}

/// 发送 Ping 帧（带 payload）
async fn send_ping_frame(socket: &mut TcpSocket<'_>, payload: &[u8]) -> Result<(), WebSocketError> {
    assert!(payload.len() <= 125, "Ping payload must be <= 125 bytes");
    let mask_key = generate_mask_key();
    let mut frame = Vec::new();
    frame.push(0x89);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask_key);

    let start = frame.len();
    frame.extend_from_slice(payload);
    for i in 0..payload.len() {
        frame[start + i] ^= mask_key[i % 4];
    }

    socket
        .write_all(&frame)
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    socket
        .flush()
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    debug!("[WebSocketBG] Sent Ping frame ({} bytes)", payload.len());
    Ok(())
}

/// 发送 Pong 帧（必须带回 Ping payload，RFC 6455 Section 5.5.3）
async fn send_pong_frame(socket: &mut TcpSocket<'_>, payload: &[u8]) -> Result<(), WebSocketError> {
    assert!(payload.len() <= 125, "Pong payload must be <= 125 bytes");
    let mask_key = generate_mask_key();
    let mut frame = Vec::new();
    frame.push(0x8A);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask_key);

    let start = frame.len();
    frame.extend_from_slice(payload);
    for i in 0..payload.len() {
        frame[start + i] ^= mask_key[i % 4];
    }

    socket
        .write_all(&frame)
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    socket
        .flush()
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    debug!("[WebSocketBG] Sent Pong frame ({} bytes)", payload.len());
    Ok(())
}

/// 发送文本帧 {"type":"pong"}（用于回复应用层心跳）
async fn send_text_pong_frame(socket: &mut TcpSocket<'_>) -> Result<(), WebSocketError> {
    let payload = br#"{"type":"pong"}"#;
    let mask_key = generate_mask_key();
    let mut frame = Vec::new();
    // 0x81 = FIN=1 + opcode 0x1 (text)
    frame.push(0x81);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask_key);

    let start = frame.len();
    frame.extend_from_slice(payload);
    for i in 0..payload.len() {
        frame[start + i] ^= mask_key[i % 4];
    }

    socket
        .write_all(&frame)
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    socket
        .flush()
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;
    debug!("[WebSocketBG] Sent text pong frame");
    Ok(())
}

/// 生成随机 masking key（RFC 6455 Section 5.3）
fn generate_mask_key() -> [u8; 4] {
    use core::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0x9E3779B9);

    let now = Instant::now().as_ticks() as u32;
    let val = COUNTER.fetch_add(now.wrapping_add(0x12345678), Ordering::Relaxed);

    let mut x = val ^ now;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;

    x.to_le_bytes()
}

/// 简单的伪随机数生成器（用于重连抖动）
fn rand_u32() -> u32 {
    use core::sync::atomic::{AtomicU32, Ordering};
    static SEED: AtomicU32 = AtomicU32::new(0xDEADBEEF);

    let mut val = SEED.load(Ordering::Relaxed);
    val ^= val << 13;
    val ^= val >> 17;
    val ^= val << 5;
    val = val.wrapping_add(Instant::now().as_ticks() as u32);
    SEED.store(val, Ordering::Relaxed);
    val
}

/// 握手（RFC 6455 合规，验证 Sec-WebSocket-Accept）
async fn do_handshake(
    socket: &mut TcpSocket<'_>,
    config: &WebSocketConfig,
) -> Result<(), WebSocketError> {
    // 生成随机 Sec-WebSocket-Key
    let mut nonce_bytes = [0u8; 16];
    let now = embassy_time::Instant::now().as_millis();
    for i in 0..16 {
        nonce_bytes[i] = ((now >> (i * 4)) ^ (now.wrapping_mul(6364136223846793005 + i as u64) >> 32)) as u8;
    }
    let ws_key = base64_encode(&nonce_bytes);

    // 构建带 device_id query param 的 URL path
    let path_with_params = if config.device_id.is_empty() {
        alloc::format!("{}", config.path)
    } else {
        alloc::format!("{}?device_id={}", config.path, config.device_id)
    };

    // RFC 6455: Host header must include port for non-standard ports
    let host_header = if config.port == 80 || config.port == 443 {
        alloc::format!("{}", config.host)
    } else {
        alloc::format!("{}:{}", config.host, config.port)
    };

    let request = alloc::format!(
        "GET {} HTTP/1.1\r\n\
Host: {}\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: {}\r\n\
Sec-WebSocket-Version: 13\r\n\
\r\n",
        path_with_params, host_header, ws_key
    );

    socket.write_all(request.as_bytes()).await.map_err(|e| {
        error!("[WebSocketBG] Handshake write failed: {:?}", e);
        WebSocketError::WriteFailed
    })?;
    socket.flush().await.map_err(|e| {
        error!("[WebSocketBG] Handshake flush failed: {:?}", e);
        WebSocketError::WriteFailed
    })?;
    debug!("[WebSocketBG] Handshake request sent");

    // 读取响应头部（动态分配，避免缓冲区过小）
    let mut response = Vec::new();
    let mut buf = [0u8; 256];
    let mut headers_end = false;
    let timeout = Duration::from_secs(config.timeout_secs as u64);
    let mut read_attempts = 0;

    while !headers_end {
        read_attempts += 1;
        debug!("[WebSocketBG] Reading handshake response (attempt {})", read_attempts);
        let n = with_timeout(timeout, socket.read(&mut buf))
            .await
            .map_err(|_| {
                error!("[WebSocketBG] Handshake read timeout after {} attempts", read_attempts);
                WebSocketError::Timeout
            })??;
        if n == 0 {
            error!("[WebSocketBG] Handshake connection closed by server during headers (read {} bytes total)", response.len());
            return Err(WebSocketError::HandshakeConnectionClosed);
        }
        response.extend_from_slice(&buf[..n]);
        debug!("[WebSocketBG] Read {} bytes, total: {}", n, response.len());
        // 查找 \r\n\r\n
        for i in 0..response.len().saturating_sub(3) {
            if response[i] == b'\r' && response[i+1] == b'\n' && response[i+2] == b'\r' && response[i+3] == b'\n' {
                headers_end = true;
                break;
            }
        }
        // 防止响应过大（最多 4096 字节）
        if response.len() > 4096 {
            error!("[WebSocketBG] Handshake response too large: {} bytes", response.len());
            return Err(WebSocketError::HandshakeFailed);
        }
    }

    let response_str = core::str::from_utf8(&response).map_err(|_| WebSocketError::HandshakeFailed)?;
    info!("[WebSocketBG] Handshake response:\n{}", &response_str[..response_str.find("\r\n\r\n").unwrap_or(response_str.len())]);

    // 解析状态行
    let mut lines = response_str.split("\r\n");
    let status_line = lines.next().ok_or(WebSocketError::HandshakeFailed)?;
    if !status_line.starts_with("HTTP/1.1 101") {
        // 提取 HTTP 状态码
        let http_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        error!(
            "[WebSocketBG] Server rejected handshake: {} (HTTP {})",
            status_line, http_code
        );
        return Err(WebSocketError::HandshakeRejected(http_code));
    }

    // 解析头部（不区分大小写）
    let mut accept_header = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some(colon_pos) = line.find(':') {
            let header_name = line[..colon_pos].trim().to_ascii_lowercase();
            let header_value = line[colon_pos+1..].trim();
            if header_name == "sec-websocket-accept" {
                accept_header = Some(header_value.to_string());
            }
        }
    }

    // 计算期望的 Accept 值
    let expected_accept = {
        let concatenated = alloc::format!("{}{}", ws_key, "258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let hash = sha1::Sha1::digest(concatenated.as_bytes());
        base64_encode(&hash)
    };

    match accept_header {
        Some(actual) if actual == expected_accept => {
            info!("[WebSocketBG] Sec-WebSocket-Accept verified");
        }
        Some(actual) => {
            error!("[WebSocketBG] Sec-WebSocket-Accept mismatch: expected={}, actual={}", expected_accept, actual);
            return Err(WebSocketError::HandshakeFailed);
        }
        None => {
            error!("[WebSocketBG] Missing Sec-WebSocket-Accept header");
            return Err(WebSocketError::HandshakeFailed);
        }
    }

    info!("[WebSocketBG] WebSocket handshake successful");
    Ok(())
}

/// 简单的 base64 编码（仅用于 WebSocket key）
fn base64_encode(input: &[u8]) -> alloc::string::String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = alloc::string::String::new();

    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };

        let triple = (b0 << 16) | (b1 << 8) | b2;

        output.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        output.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            output.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            output.push('=');
        }
    }

    output
}

/// 发送二进制帧（使用随机 masking key）
async fn send_binary_frame(socket: &mut TcpSocket<'_>, data: &[u8]) -> Result<(), WebSocketError> {
    let mask_key = generate_mask_key();
    let header_byte: u8 = 0x82;
    let len = data.len();

    // 写入头部
    if len < 126 {
        socket
            .write_all(&[header_byte, 0x80 | (len as u8)])
            .await
            .map_err(|_| WebSocketError::WriteFailed)?;
    } else if len < 65536 {
        socket
            .write_all(&[
                header_byte,
                0x80 | 126,
                ((len >> 8) & 0xFF) as u8,
                (len & 0xFF) as u8,
            ])
            .await
            .map_err(|_| WebSocketError::WriteFailed)?;
    } else {
        let len_u64 = len as u64;
        socket
            .write_all(&[
                header_byte,
                0x80 | 127,
                (len_u64 >> 56) as u8,
                (len_u64 >> 48) as u8,
                (len_u64 >> 40) as u8,
                (len_u64 >> 32) as u8,
                (len_u64 >> 24) as u8,
                (len_u64 >> 16) as u8,
                (len_u64 >> 8) as u8,
                len_u64 as u8,
            ])
            .await
            .map_err(|_| WebSocketError::WriteFailed)?;
    }

    // 写入 masking key
    socket
        .write_all(&mask_key)
        .await
        .map_err(|_| WebSocketError::WriteFailed)?;

    // 写入 masking 后的数据（分块发送，避免内存分配）
    const CHUNK_SIZE: usize = 512;
    let mut chunk_buf = [0u8; CHUNK_SIZE];
    let mut global_idx = 0usize;
    for chunk in data.chunks(CHUNK_SIZE) {
        for i in 0..chunk.len() {
            chunk_buf[i] = chunk[i] ^ mask_key[(global_idx + i) % 4];
        }
        socket
            .write_all(&chunk_buf[..chunk.len()])
            .await
            .map_err(|_| WebSocketError::WriteFailed)?;
        global_idx += chunk.len();
    }

    // 【关键修复】使用超时避免 flush() 永久阻塞
    // flush() 会等待 TCP ACK，如果服务器响应慢会一直阻塞
    debug!("[WebSocketBG] Flushing {} bytes", len);
    match select(
        socket.flush(),
        Timer::after(Duration::from_secs(1)),
    )
    .await
    {
        Either::First(Ok(())) => {
            debug!("[WebSocketBG] Flush completed");
        }
        Either::First(Err(_)) => {
            warn!("[WebSocketBG] Flush failed");
            // flush 失败不返回错误，心跳检测会处理
        }
        Either::Second(()) => {
            warn!("[WebSocketBG] Flush timeout after 1s, TCP buffer may be full");
            // 超时不代表连接断开，继续尝试发送下一帧
            // 但如果持续超时，心跳检测会断开连接
        }
    }
    
    Ok(())
}