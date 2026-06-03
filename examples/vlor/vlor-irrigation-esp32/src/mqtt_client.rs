use alloc::string::String;
use core::str;
use embassy_time::{Duration, Timer};
use embedded_io_async::{Error, ErrorKind, Read, Write};
use log::{error, info, debug, warn};

/// MQTT错误类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttError {
    /// 连接失败
    ConnectFailed,
    /// 网络错误
    NetworkError,
    /// 协议错误
    ProtocolError,
    /// 订阅失败
    SubscribeFailed,
    /// 发布失败
    PublishFailed,
    /// 未连接
    NotConnected,
    /// 报文格式错误
    InvalidPacket,
    /// 内存不足
    InsufficientMemory,
    /// 超时
    Timeout,
    /// 未知错误
    Unknow,
}

/// MQTT客户端状态
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MqttState {
    /// 已断开连接
    Disconnected,
    /// 正在连接
    Connecting,
    /// 已连接
    Connected,
    /// 正在断开连接
    Disconnecting,
}

/// MQTT QoS等级
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QoS {
    /// 最多一次
    AtMostOnce = 0,
    /// 至少一次
    AtLeastOnce = 1,
    /// 恰好一次
    ExactlyOnce = 2,
}

impl QoS {
    /// 从 u8 值创建 QoS
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(QoS::AtMostOnce),
            1 => Some(QoS::AtLeastOnce),
            2 => Some(QoS::ExactlyOnce),
            _ => None,
        }
    }

    /// 转换为 u8 值
    pub fn to_u8(self) -> u8 {
        match self {
            QoS::AtMostOnce => 0,
            QoS::AtLeastOnce => 1,
            QoS::ExactlyOnce => 2,
        }
    }
}

/// MQTT消息
pub struct MqttMessage<'a> {
    /// 主题
    pub topic: &'a str,
    /// 载荷
    pub payload: &'a [u8],
    /// QoS等级
    pub qos: QoS,
    /// 是否保留
    pub retain: bool,
    /// 是否重复
    pub dup: bool,
    /// 报文标识符（仅QoS 1或2）
    pub packet_id: Option<u16>,
}

/// MQTT客户端配置
pub struct MqttConfig<'a> {
    /// 客户端ID
    pub client_id: String,
    /// 用户名
    pub username: Option<&'a str>,
    /// 密码
    pub password: Option<&'a str>,
    /// 保持连接时间（秒）
    pub keep_alive: u16,
    /// 清理会话标志
    pub clean_session: bool,
    /// 遗嘱消息主题
    pub will_topic: Option<&'a str>,
    /// 遗嘱消息内容
    pub will_message: Option<&'a [u8]>,
    /// 遗嘱消息QoS
    pub will_qos: QoS,
    /// 遗嘱消息是否保留
    pub will_retain: bool,
}

impl<'a> MqttConfig<'a> {
    /// 创建默认配置
    pub fn new(client_id: String) -> Self {
        Self {
            client_id,
            username: None,
            password: None,
            keep_alive: 30,
            clean_session: true,
            will_topic: None,
            will_message: None,
            will_qos: QoS::AtMostOnce,
            will_retain: false,
        }
    }

    /// 设置用户名
    pub fn with_username(mut self, username: &'a str) -> Self {
        self.username = Some(username);
        self
    }

    /// 设置密码
    pub fn with_password(mut self, password: &'a str) -> Self {
        self.password = Some(password);
        self
    }

    /// 设置保持连接时间
    pub fn with_keep_alive(mut self, keep_alive: u16) -> Self {
        self.keep_alive = keep_alive;
        self
    }

    /// 设置清理会话
    pub fn with_clean_session(mut self, clean_session: bool) -> Self {
        self.clean_session = clean_session;
        self
    }

    /// 设置遗嘱
    pub fn with_will(mut self, topic: &'a str, message: &'a [u8], qos: QoS, retain: bool) -> Self {
        self.will_topic = Some(topic);
        self.will_message = Some(message);
        self.will_qos = qos;
        self.will_retain = retain;
        self
    }
}

/// MQTT客户端
pub struct MqttClient<T: Read + Write> {
    /// 网络传输层
    transport: T,
    /// 客户端配置
    config: MqttConfig<'static>,
    /// 客户端状态
    state: MqttState,
    /// 下一个报文标识符
    next_packet_id: u16,
    /// 最后一次ping时间
    last_ping_time: embassy_time::Instant,
}

impl<T> MqttClient<T>
where
    T: Read + Write,
{
    /// 创建新的MQTT客户端
    pub fn new(transport: T, config: MqttConfig<'static>) -> Self {
        Self {
            transport,
            config,
            state: MqttState::Disconnected,
            next_packet_id: 1,
            last_ping_time: embassy_time::Instant::now(),
        }
    }

    /// 优雅断开连接
    pub async fn graceful_disconnect(&mut self) -> Result<(), MqttError> {
        if self.state == MqttState::Connected {
            // 发送 DISCONNECT 报文
            let disconnect_packet = [0xE0, 0x00];
            let _ = self.transport.write_all(&disconnect_packet).await;

            // 等待一段时间让服务器处理
            Timer::after(Duration::from_millis(500)).await;
        }

        self.state = MqttState::Disconnected;
        Ok(())
    }

    /// 检查连接状态
    pub async fn check_connection(&mut self) -> Result<bool, MqttError> {
        if self.state != MqttState::Connected {
            return Ok(false);
        }

        // 尝试发送 PINGREQ
        match self.check_ping().await {
            Ok(_) => Ok(true),
            Err(_) => {
                self.state = MqttState::Disconnected;
                Ok(false)
            }
        }
    }

    /// 连接到MQTT服务器
    pub async fn connect(&mut self) -> Result<(), MqttError> {
        if self.state != MqttState::Disconnected {
            return Err(MqttError::ProtocolError);
        }

        self.state = MqttState::Connecting;

        // 使用局部缓冲区构建CONNECT报文
        let mut buffer = [0u8; 512];
        let connect_packet = Self::build_connect_packet(&self.config, &mut buffer)?;

        // 发送CONNECT报文
        self.transport
            .write_all(connect_packet)
            .await
            .map_err(|e| {
                error!("Failed to send CONNECT packet: {:?}", e);
                MqttError::NetworkError
            })?;

        // 等待CONNACK响应
        debug!("等待CONNACK响应...");
        let mut rx_buffer = [0u8; 1024];
        let connack = match self
            .receive_packet_internal(&mut rx_buffer, Some(Duration::from_secs(10)))
            .await
        {
            Ok(connack) => {
                debug!("收到CONNACK响应，长度: {}", connack.len());
                if connack.len() >= 4 {
                    debug!(
                        "CONNACK报文内容: {:?}",
                        &connack[..core::cmp::min(connack.len(), 10)]
                    );
                }
                connack
            }
            Err(e) => {
                error!("接收CONNACK失败: {:?}", e);
                return Err(e);
            }
        };

        if connack.len() >= 4 && connack[0] == 0x20 {
            let return_code = connack[3];
            match return_code {
                0x00 => {
                    info!("MQTT连接成功");
                    self.state = MqttState::Connected;
                    self.last_ping_time = embassy_time::Instant::now();
                    Ok(())
                }
                0x01 => {
                    error!("MQTT连接失败: 不支持的协议版本");
                    Err(MqttError::ProtocolError)
                }
                0x02 => {
                    error!("MQTT连接失败: 客户端标识符无效");
                    Err(MqttError::ProtocolError)
                }
                0x03 => {
                    error!("MQTT连接失败: 服务器不可用");
                    Err(MqttError::NetworkError)
                }
                0x04 => {
                    error!("MQTT连接失败: 用户名或密码错误");
                    Err(MqttError::ProtocolError)
                }
                0x05 => {
                    error!("MQTT连接失败: 未授权");
                    Err(MqttError::ProtocolError)
                }
                _ => {
                    error!("MQTT连接失败: 未知返回码 0x{:02X}", return_code);
                    Err(MqttError::ProtocolError)
                }
            }
        } else {
            Err(MqttError::ProtocolError)
        }
    }

    /// 断开连接
    pub async fn disconnect(&mut self) -> Result<(), MqttError> {
        if self.state != MqttState::Connected {
            return Err(MqttError::NotConnected);
        }

        self.state = MqttState::Disconnecting;

        // 发送DISCONNECT报文
        let disconnect_packet = [0xE0, 0x00];
        self.transport
            .write_all(&disconnect_packet)
            .await
            .map_err(|_| MqttError::NetworkError)?;

        self.state = MqttState::Disconnected;
        Ok(())
    }

    /// 发布消息
    pub async fn publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        qos: QoS,
        retain: bool,
    ) -> Result<(), MqttError> {
        if self.state != MqttState::Connected {
            warn!("publish: not connected, state = {:?}", self.state);
            return Err(MqttError::NotConnected);
        }

        // 先发送心跳检查
        self.keep_alive().await?;

        debug!(
            "publish: topic = {}, payload len = {}, qos = {:?}, retain = {}",
            topic,
            payload.len(),
            qos,
            retain
        );

        let topic_len = topic.as_bytes().len();
        let total_len =
            1 + 1 + 2 + topic_len + (if qos.to_u8() > 0 { 2 } else { 0 }) + payload.len();

        if total_len > 512 {
            error!("publish: buffer too small, needed {} bytes", total_len);
            return Err(MqttError::InsufficientMemory);
        }

        // 构建PUBLISH报文
        let packet_id = if qos.to_u8() > 0 {
            let pid = self.next_packet_id();
            debug!("publish: assigned packet_id = {}", pid);
            Some(pid)
        } else {
            None
        };

        // 使用局部缓冲区
        let mut buffer = [0u8; 512];
        let publish_packet =
            Self::build_publish_packet(topic, payload, qos, retain, packet_id, &mut buffer)?;

        // 发送PUBLISH报文
        self.transport
            .write_all(publish_packet)
            .await
            .map_err(|e| {
                error!("publish: write_all failed, error = {:?}", e);
                MqttError::NetworkError
            })?;

        // 如果是QoS 1，等待PUBACK
        if qos == QoS::AtLeastOnce {
            debug!(
                "publish: waiting for PUBACK for packet_id = {:?}",
                packet_id
            );
            let mut rx_buffer = [0u8; 1024];
            self.wait_for_puback(packet_id.unwrap(), &mut rx_buffer)
                .await?;
            debug!("publish: received PUBACK");
        }

        debug!("publish: success");
        Ok(())
    }

    /// 订阅主题
    pub async fn subscribe(&mut self, topic: &str, qos: QoS) -> Result<(), MqttError> {
        if self.state != MqttState::Connected {
            return Err(MqttError::NotConnected);
        }

        let packet_id = self.next_packet_id();

        // 使用局部缓冲区
        let mut buffer = [0u8; 128];
        let subscribe_packet = Self::build_subscribe_packet(topic, qos, packet_id, &mut buffer)?;

        // 发送SUBSCRIBE报文
        self.transport
            .write_all(subscribe_packet)
            .await
            .map_err(|e| {
                error!("Failed to send SUBSCRIBE packet: {:?}", e);
                MqttError::NetworkError
            })?;

        // 等待SUBACK响应
        let mut rx_buffer = [0u8; 1024];
        self.wait_for_suback(packet_id, &mut rx_buffer).await?;

        Ok(())
    }

    // 在 mqtt_client.rs 中
    pub async fn receive<'a>(
        &mut self,
        rx_buffer: &'a mut [u8],
    ) -> Result<Option<MqttMessage<'a>>, MqttError> {
        if self.state != MqttState::Connected {
            return Err(MqttError::NotConnected);
        }

        // 1. 先检查是否有可用数据（非阻塞）
        let mut peek_buf = [0u8; 1];
        loop {
            match self.transport.read(&mut peek_buf).await {
                Ok(0) => {
                    // 连接关闭
                    self.state = MqttState::Disconnected;
                    return Err(MqttError::NetworkError);
                }
                Ok(1) => {
                    // 有数据，放回缓冲区并读取完整报文
                    // 这里需要将字节放回去，但 embedded-io 可能不支持
                    // 改为直接处理这个字节
                    rx_buffer[0] = peek_buf[0];

                    // 读取剩余部分
                    let packet = self.read_remaining_packet(rx_buffer, peek_buf[0]).await?;
                    return self.process_received_packet(packet).await.map(Some)
                }
                Err(e) if e.kind() == ErrorKind::WriteZero => {
                    // 没有数据可读
                    continue;
                }
                Err(_e) => {
                    return Err(MqttError::Unknow);
                },
                _ => {}
            }
        }
    }

    async fn read_remaining_packet<'a>(
        &mut self,
        buffer: &'a mut [u8],
        first_byte: u8,
    ) -> Result<&'a [u8], MqttError> {
        let mut pos = 1; // 第一个字节已经在 buffer[0]
        buffer[0] = first_byte;

        // 读取剩余长度
        let mut remaining_len_bytes = 0;
        let mut remaining_len = 0;
        let mut multiplier = 1;

        loop {
            if pos >= buffer.len() {
                return Err(MqttError::InsufficientMemory);
            }

            match self.transport.read(&mut buffer[pos..pos + 1]).await {
                Ok(1) => {
                    let byte = buffer[pos];
                    remaining_len += (byte as u32 & 0x7F) * multiplier;
                    multiplier *= 128;
                    pos += 1;
                    remaining_len_bytes += 1;

                    if (byte & 0x80) == 0 {
                        break;
                    }

                    if remaining_len_bytes >= 4 {
                        return Err(MqttError::InvalidPacket);
                    }
                }
                Ok(0) => {
                    self.state = MqttState::Disconnected;
                    return Err(MqttError::NetworkError);
                }
                Err(_) => {
                    return Err(MqttError::NetworkError);
                }
                _ => {
                    return Err(MqttError::NetworkError);
                }
            }
        }

        // 读取剩余数据
        let total_len = pos + remaining_len as usize;
        if total_len > buffer.len() {
            return Err(MqttError::InsufficientMemory);
        }

        while pos < total_len {
            match self.transport.read(&mut buffer[pos..total_len]).await {
                Ok(n) => pos += n,
                // Ok(0) => {
                //     self.state = MqttState::Disconnected;
                //     return Err(MqttError::NetworkError);
                // }
                Err(_) => return Err(MqttError::NetworkError),
            }
        }

        Ok(&buffer[..pos])
    }

    async fn receive_packet_internal<'a>(
        &mut self,
        buffer: &'a mut [u8],
        timeout: Option<Duration>,
    ) -> Result<&'a [u8], MqttError> {
        let start = embassy_time::Instant::now();
        let mut pos = 0;

        // 步骤1：读取固定报头的第一个字节
        loop {
            match self.transport.read(&mut buffer[pos..pos + 1]).await {
                Ok(0) => {
                    debug!("MqttClient::receive_packet_internal: 连接已关闭");
                    return Err(MqttError::NetworkError);
                }
                Ok(1) => {
                    pos += 1;
                    break;
                }
                Err(e) => {
                    debug!("MqttClient::receive_packet_internal: 读取错误: {:?}", e);
                    if let Some(timeout) = timeout {
                        if start.elapsed() > timeout {
                            warn!("MqttClient::receive_packet_internal: 读取超时");
                            return Err(MqttError::Timeout);
                        }
                    }
                    Timer::after(Duration::from_millis(10)).await;
                }
                _ => {
                    error!("MqttClient::receive_packet_internal: 未知读取错误");
                }
            }
        }

        // 步骤2：读取剩余长度编码
        loop {
            if pos >= buffer.len() {
                warn!("MqttClient::receive_packet_internal: 缓冲区不足");
                return Err(MqttError::InsufficientMemory);
            }

            match self.transport.read(&mut buffer[pos..pos + 1]).await {
                Ok(0) => {
                    debug!("MqttClient::receive_packet_internal: 连接已关闭（读取剩余长度时）");
                    return Err(MqttError::NetworkError);
                }
                Ok(1) => {
                    pos += 1;
                    // 检查当前字节的最高位是否为0，表示结束
                    if (buffer[pos - 1] & 0x80) == 0 {
                        break;
                    }
                    // 最多4个字节
                    if pos >= 5 {
                        error!("MqttClient::receive_packet_internal: 剩余长度编码超过4字节");
                        return Err(MqttError::InvalidPacket);
                    }
                }
                Err(e) => {
                    debug!(
                        "MqttClient::receive_packet_internal: 读取剩余长度错误: {:?}",
                        e
                    );
                    if let Some(timeout) = timeout {
                        if start.elapsed() > timeout {
                            warn!("MqttClient::receive_packet_internal: 读取剩余长度超时");
                            return Err(MqttError::Timeout);
                        }
                    }
                    Timer::after(Duration::from_millis(10)).await;
                }
                _ => {
                    debug!("MqttClient::receive_packet_internal: 读取剩余长度时发生未知错误");
                }
            }
        }

        // 步骤3：解码剩余长度
        let (remaining_len, _len_bytes) = Self::decode_remaining_length(&buffer[1..pos])?;

        // 步骤4：读取剩余的数据
        let total_len = pos + remaining_len as usize;
        if total_len > buffer.len() {
            warn!(
                "MqttClient::receive_packet_internal: 缓冲区不足，需要 {} 字节",
                total_len
            );
            return Err(MqttError::InsufficientMemory);
        }

        debug!(
            "MqttClient::receive_packet_internal: 需要读取 {} 字节数据",
            total_len - pos
        );

        while pos < total_len {
            match self.transport.read(&mut buffer[pos..total_len]).await {
                Ok(n) => {
                    debug!("MqttClient::receive_packet_internal: 读取到 {} 字节", n);
                    pos += n;
                }
                Err(e) => {
                    debug!("MqttClient::receive_packet_internal: 读取数据错误: {:?}", e);
                    if let Some(timeout) = timeout {
                        if start.elapsed() > timeout {
                            warn!("MqttClient::receive_packet_internal: 读取数据超时");
                            return Err(MqttError::Timeout);
                        }
                    }
                    Timer::after(Duration::from_millis(10)).await;
                }
            }
        }

        Ok(&buffer[..pos])
    }

    /// 保持连接活跃
    pub async fn keep_alive(&mut self) -> Result<(), MqttError> {
        if self.state != MqttState::Connected {
            return Err(MqttError::NotConnected);
        }

        self.check_ping().await
    }

    /// 获取客户端状态
    pub fn state(&self) -> MqttState {
        self.state
    }

    // --- 私有方法 ---

    /// 检查并发送PINGREQ - 修复版
    async fn check_ping(&mut self) -> Result<(), MqttError> {
        let now = embassy_time::Instant::now();
        let elapsed = now - self.last_ping_time;

        debug!(
            "[HEARTBEAT] 检查心跳: elapsed = {:?}, keep_alive = {}秒",
            elapsed, self.config.keep_alive
        );

        // 在 keep_alive * 1.5 时间内发送心跳
        let ping_interval = Duration::from_secs(self.config.keep_alive as u64);

        if elapsed >= ping_interval {
            debug!("[HEARTBEAT] 发送 PINGREQ");

            // 发送PINGREQ
            let pingreq = [0xC0, 0x00];
            match self.transport.write_all(&pingreq).await {
                Ok(_) => {
                    debug!("[HEARTBEAT] PINGREQ 发送成功");
                    self.last_ping_time = now;
                }
                Err(e) => {
                    error!("[HEARTBEAT] 发送 PINGREQ 失败: {:?}", e);
                    return Err(MqttError::NetworkError);
                }
            }

            debug!("[HEARTBEAT] 等待 PINGRESP");
            // 等待PINGRESP（缩短超时时间）
            let mut rx_buffer = [0u8; 1024];
            match embassy_time::with_timeout(
                Duration::from_secs(5),
                self.wait_for_pingresp(&mut rx_buffer),
            )
            .await
            {
                Ok(Ok(_)) => {
                    debug!("[HEARTBEAT] PINGRESP 接收成功");
                    Ok(())
                }
                Ok(Err(e)) => {
                    error!("[HEARTBEAT] PINGRESP 接收错误: {:?}", e);
                    Err(e)
                }
                Err(_) => {
                    warn!("[HEARTBEAT] 等待 PINGRESP 超时");
                    Err(MqttError::Timeout)
                }
            }
        } else {
            // 不需要发送心跳
            Ok(())
        }
    }

    /// 构建CONNECT报文
    fn build_connect_packet<'a>(
        config: &MqttConfig<'static>,
        buffer: &'a mut [u8],
    ) -> Result<&'a [u8], MqttError> {
        let mut pos = 0;

        // 固定报头
        buffer[pos] = 0x10; // CONNECT
        pos += 1;
        let remaining_len_pos = pos;
        pos += 1; // 为剩余长度预留

        // 可变报头 - 协议名
        buffer[pos] = 0x00;
        pos += 1;
        buffer[pos] = 0x04;
        pos += 1;
        buffer[pos..pos + 4].copy_from_slice(b"MQTT");
        pos += 4;

        // 协议级别
        buffer[pos] = 0x04; // MQTT 3.1.1
        pos += 1;

        // 连接标志
        let mut connect_flags = 0x00;

        if config.clean_session {
            connect_flags |= 0x02;
        }

        if config.will_topic.is_some() {
            connect_flags |= 0x04;
            connect_flags |= config.will_qos.to_u8() << 3;
            if config.will_retain {
                connect_flags |= 0x20;
            }
        }

        if config.password.is_some() {
            connect_flags |= 0x40;
        }

        if config.username.is_some() {
            connect_flags |= 0x80;
        }

        buffer[pos] = connect_flags;
        pos += 1;

        // 保持连接时间
        buffer[pos] = (config.keep_alive >> 8) as u8;
        pos += 1;
        buffer[pos] = config.keep_alive as u8;
        pos += 1;

        // 载荷 - 客户端ID
        let client_id_bytes = config.client_id.as_bytes();
        if client_id_bytes.len() > 65535 {
            return Err(MqttError::InsufficientMemory);
        }

        buffer[pos] = (client_id_bytes.len() >> 8) as u8;
        pos += 1;
        buffer[pos] = client_id_bytes.len() as u8;
        pos += 1;
        buffer[pos..pos + client_id_bytes.len()].copy_from_slice(client_id_bytes);
        pos += client_id_bytes.len();

        // 遗嘱主题和消息
        if let Some(will_topic) = config.will_topic {
            let will_topic_bytes = will_topic.as_bytes();
            buffer[pos] = (will_topic_bytes.len() >> 8) as u8;
            pos += 1;
            buffer[pos] = will_topic_bytes.len() as u8;
            pos += 1;
            buffer[pos..pos + will_topic_bytes.len()].copy_from_slice(will_topic_bytes);
            pos += will_topic_bytes.len();

            if let Some(will_message) = config.will_message {
                buffer[pos] = (will_message.len() >> 8) as u8;
                pos += 1;
                buffer[pos] = will_message.len() as u8;
                pos += 1;
                buffer[pos..pos + will_message.len()].copy_from_slice(will_message);
                pos += will_message.len();
            }
        }

        // 用户名
        if let Some(username) = config.username {
            let username_bytes = username.as_bytes();
            buffer[pos] = (username_bytes.len() >> 8) as u8;
            pos += 1;
            buffer[pos] = username_bytes.len() as u8;
            pos += 1;
            buffer[pos..pos + username_bytes.len()].copy_from_slice(username_bytes);
            pos += username_bytes.len();
        }

        // 密码
        if let Some(password) = config.password {
            let password_bytes = password.as_bytes();
            buffer[pos] = (password_bytes.len() >> 8) as u8;
            pos += 1;
            buffer[pos] = password_bytes.len() as u8;
            pos += 1;
            buffer[pos..pos + password_bytes.len()].copy_from_slice(password_bytes);
            pos += password_bytes.len();
        }

        // 设置剩余长度
        let remaining_len = pos - remaining_len_pos - 1;
        let (len_bytes, encoded_len) = Self::encode_remaining_length(remaining_len as u32);

        // 移动数据为长度编码腾出空间
        if len_bytes > 1 {
            buffer.copy_within(remaining_len_pos..pos, remaining_len_pos + len_bytes - 1);
        }
        buffer[remaining_len_pos..remaining_len_pos + len_bytes]
            .copy_from_slice(&encoded_len[0..len_bytes]);

        if len_bytes > 1 {
            pos += len_bytes - 1;
        }

        Ok(&buffer[..pos])
    }

    /// 构建PUBLISH报文
    fn build_publish_packet<'a>(
        topic: &str,
        payload: &[u8],
        qos: QoS,
        retain: bool,
        packet_id: Option<u16>,
        buffer: &'a mut [u8],
    ) -> Result<&'a [u8], MqttError> {
        let mut pos = 0;

        // 固定报头
        let mut fixed_header = 0x30; // PUBLISH
        fixed_header |= qos.to_u8() << 1;
        if retain {
            fixed_header |= 0x01;
        }

        buffer[pos] = fixed_header;
        pos += 1;

        let remaining_len_pos = pos;
        pos += 1; // 为剩余长度预留

        // 可变报头 - 主题名
        let topic_bytes = topic.as_bytes();
        if topic_bytes.len() > 65535 {
            return Err(MqttError::InsufficientMemory);
        }

        buffer[pos] = (topic_bytes.len() >> 8) as u8;
        pos += 1;
        buffer[pos] = topic_bytes.len() as u8;
        pos += 1;
        buffer[pos..pos + topic_bytes.len()].copy_from_slice(topic_bytes);
        pos += topic_bytes.len();

        // 报文标识符（仅QoS 1或2）
        if let Some(pid) = packet_id {
            buffer[pos] = (pid >> 8) as u8;
            pos += 1;
            buffer[pos] = pid as u8;
            pos += 1;
        }

        // 载荷
        buffer[pos..pos + payload.len()].copy_from_slice(payload);
        pos += payload.len();

        // 设置剩余长度
        let remaining_len = pos - remaining_len_pos - 1;
        debug!("build_publish_packet: remaining_len = {}", remaining_len);
        let (len_bytes, encoded_len) = Self::encode_remaining_length(remaining_len as u32);
        debug!(
            "build_publish_packet: len_bytes = {}, encoded_len = {:?}",
            len_bytes,
            &encoded_len[..len_bytes]
        );

        if len_bytes > 1 {
            // 确保有足够的空间移动数据
            if pos + (len_bytes - 1) > buffer.len() {
                return Err(MqttError::InsufficientMemory);
            }
            buffer.copy_within(remaining_len_pos..pos, remaining_len_pos + len_bytes - 1);
        }
        buffer[remaining_len_pos..remaining_len_pos + len_bytes]
            .copy_from_slice(&encoded_len[0..len_bytes]);

        if len_bytes > 1 {
            pos += len_bytes - 1;
        }

        debug!("build_publish_packet: final packet length = {}", pos);
        Ok(&buffer[..pos])
    }

    /// 构建SUBSCRIBE报文
    fn build_subscribe_packet<'a>(
        topic: &str,
        qos: QoS,
        packet_id: u16,
        buffer: &'a mut [u8],
    ) -> Result<&'a [u8], MqttError> {
        let mut pos = 0;

        // 固定报头
        buffer[pos] = 0x82; // SUBSCRIBE + QoS 1
        pos += 1;

        let remaining_len_pos = pos;
        pos += 1; // 为剩余长度预留

        // 可变报头 - 报文标识符
        buffer[pos] = (packet_id >> 8) as u8;
        pos += 1;
        buffer[pos] = packet_id as u8;
        pos += 1;

        // 载荷 - 主题过滤器
        let topic_bytes = topic.as_bytes();
        buffer[pos] = (topic_bytes.len() >> 8) as u8;
        pos += 1;
        buffer[pos] = topic_bytes.len() as u8;
        pos += 1;
        buffer[pos..pos + topic_bytes.len()].copy_from_slice(topic_bytes);
        pos += topic_bytes.len();

        // 请求的QoS
        buffer[pos] = qos.to_u8();
        pos += 1;

        // 设置剩余长度
        let remaining_len = pos - remaining_len_pos - 1;
        let (len_bytes, encoded_len) = Self::encode_remaining_length(remaining_len as u32);

        if len_bytes > 1 {
            buffer.copy_within(remaining_len_pos..pos, remaining_len_pos + len_bytes - 1);
        }
        buffer[remaining_len_pos..remaining_len_pos + len_bytes]
            .copy_from_slice(&encoded_len[0..len_bytes]);

        if len_bytes > 1 {
            pos += len_bytes - 1;
        }

        Ok(&buffer[..pos])
    }

    /// 处理接收到的报文
    async fn process_received_packet<'a>(
        &mut self,
        packet: &'a [u8],
    ) -> Result<MqttMessage<'a>, MqttError> {
        if packet.is_empty() {
            return Err(MqttError::InvalidPacket);
        }

        let packet_type = packet[0] & 0xF0;

        match packet_type {
            0x30 => {
                // PUBLISH
                self.handle_publish(packet).await
            }
            _ => Err(MqttError::InvalidPacket),
        }
    }

    /// 处理PUBLISH报文
    async fn handle_publish<'a>(&mut self, packet: &'a [u8]) -> Result<MqttMessage<'a>, MqttError> {
        // 解析固定报头
        let fixed_header = packet[0];

        // 解析QoS
        let qos_value = (fixed_header & 0x06) >> 1;
        let qos = QoS::from_u8(qos_value).ok_or(MqttError::InvalidPacket)?;

        let retain = (fixed_header & 0x01) != 0;
        let dup = (fixed_header & 0x08) != 0;

        // 解析剩余长度
        let (remaining_len, len_bytes) = Self::decode_remaining_length(&packet[1..])?;
        let mut pos = 1 + len_bytes;

        // 解析主题名
        if pos + 2 > packet.len() {
            return Err(MqttError::InvalidPacket);
        }
        let topic_len = ((packet[pos] as usize) << 8) | packet[pos + 1] as usize;
        pos += 2;

        if pos + topic_len > packet.len() {
            return Err(MqttError::InvalidPacket);
        }
        let topic_bytes = &packet[pos..pos + topic_len];
        let topic = str::from_utf8(topic_bytes).map_err(|_| MqttError::InvalidPacket)?;
        pos += topic_len;

        // 解析报文标识符（仅QoS 1或2）
        let packet_id = if qos.to_u8() > 0 {
            if pos + 2 > packet.len() {
                return Err(MqttError::InvalidPacket);
            }
            let pid = ((packet[pos] as u16) << 8) | packet[pos + 1] as u16;
            pos += 2;
            Some(pid)
        } else {
            None
        };

        // 解析载荷
        let payload_len = remaining_len - (pos - (1 + len_bytes) as usize) as u32;
        let payload = if payload_len > 0 && pos < packet.len() {
            let payload_end = pos + payload_len as usize;
            if payload_end > packet.len() {
                return Err(MqttError::InvalidPacket);
            }
            &packet[pos..payload_end]
        } else {
            &[]
        };

        // 如果是QoS 1，发送PUBACK
        if qos == QoS::AtLeastOnce {
            if let Some(pid) = packet_id {
                let mut buffer = [0u8; 4];
                let puback = [0x40, 0x02, (pid >> 8) as u8, pid as u8];
                buffer[..4].copy_from_slice(&puback);
                self.transport
                    .write_all(&buffer[..4])
                    .await
                    .map_err(|_| MqttError::NetworkError)?;
            }
        }

        Ok(MqttMessage {
            topic,
            payload,
            qos,
            retain,
            dup,
            packet_id,
        })
    }

    /// 等待PUBACK响应
    async fn wait_for_puback(
        &mut self,
        expected_packet_id: u16,
        rx_buffer: &mut [u8],
    ) -> Result<(), MqttError> {
        let timeout = Duration::from_secs(5);
        let start = embassy_time::Instant::now();

        debug!(
            "wait_for_puback: waiting for PUBACK for packet_id = {}",
            expected_packet_id
        );

        loop {
            if start.elapsed() > timeout {
                warn!("wait_for_puback: timeout");
                return Err(MqttError::Timeout);
            }

            // 使用较短的超时，以便可以循环检查
            match self
                .receive_packet_internal(rx_buffer, Some(Duration::from_millis(100)))
                .await
            {
                Ok(packet) => {
                    debug!(
                        "wait_for_puback: received packet type = 0x{:02x}, len = {}",
                        packet[0],
                        packet.len()
                    );
                    if packet.len() >= 4 && packet[0] == 0x40 {
                        let packet_id = ((packet[2] as u16) << 8) | packet[3] as u16;
                        debug!(
                            "wait_for_puback: received packet_id = {}, expected = {}",
                            packet_id, expected_packet_id
                        );
                        if packet_id == expected_packet_id {
                            debug!("wait_for_puback: matching PUBACK received");
                            return Ok(());
                        }
                    }
                }
                Err(MqttError::Timeout) => {
                    // 检查是否超时
                    if start.elapsed() > timeout {
                        warn!("wait_for_puback: overall timeout");
                        return Err(MqttError::Timeout);
                    }
                    continue;
                }
                Err(e) => {
                    error!("wait_for_puback: error = {:?}", e);
                    return Err(e);
                }
            }
        }
    }

    /// 等待SUBACK响应
    async fn wait_for_suback(
        &mut self,
        expected_packet_id: u16,
        rx_buffer: &mut [u8],
    ) -> Result<(), MqttError> {
        let timeout = Duration::from_secs(5);
        let start = embassy_time::Instant::now();

        loop {
            if start.elapsed() > timeout {
                return Err(MqttError::Timeout);
            }

            match self
                .receive_packet_internal(rx_buffer, Some(Duration::from_millis(100)))
                .await
            {
                Ok(packet) if packet.len() >= 5 && packet[0] == 0x90 => {
                    let packet_id = ((packet[2] as u16) << 8) | packet[3] as u16;
                    if packet_id == expected_packet_id {
                        let return_code = packet[4];
                        return if return_code <= 0x02 {
                            Ok(())
                        } else {
                            Err(MqttError::SubscribeFailed)
                        };
                    }
                }
                Ok(_) => {}
                Err(MqttError::Timeout) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// 等待PINGRESP响应
    async fn wait_for_pingresp(&mut self, rx_buffer: &mut [u8]) -> Result<(), MqttError> {
        let timeout = Duration::from_secs(5);
        let start = embassy_time::Instant::now();

        debug!("wait_for_pingresp: 等待PINGRESP响应");

        loop {
            if start.elapsed() > timeout {
                warn!("wait_for_pingresp: 等待PINGRESP超时");
                return Err(MqttError::Timeout);
            }

            match self
                .receive_packet_internal(rx_buffer, Some(Duration::from_millis(100)))
                .await
            {
                Ok(packet) if packet.len() == 2 && packet[0] == 0xD0 => {
                    debug!("wait_for_pingresp: 收到PINGRESP响应");
                    return Ok(());
                }
                Ok(packet) => {
                    debug!(
                        "wait_for_pingresp: 收到非PINGRESP报文，类型=0x{:02X}，长度={}",
                        packet.get(0).cloned().unwrap_or(0),
                        packet.len()
                    );
                }
                Err(MqttError::Timeout) => {
                    debug!("wait_for_pingresp: 接收报文超时，继续等待");
                    continue;
                }
                Err(e) => {
                    error!("wait_for_pingresp: 接收报文错误: {:?}", e);
                    return Err(e);
                }
            }
        }
    }

    /// 获取下一个报文标识符
    fn next_packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1);
        if self.next_packet_id == 0 {
            self.next_packet_id = 1;
        }
        id
    }

    /// 解码剩余长度
    fn decode_remaining_length(data: &[u8]) -> Result<(u32, usize), MqttError> {
        let mut remaining_len = 0u32;
        let mut multiplier = 1u32;
        let mut pos = 0;

        for i in 0..4 {
            if pos >= data.len() {
                return Err(MqttError::InvalidPacket);
            }

            let byte = data[pos];
            remaining_len += (byte as u32 & 0x7F) * multiplier;
            multiplier *= 128;
            pos += 1;

            if (byte & 0x80) == 0 {
                return Ok((remaining_len, pos));
            }

            if i == 3 {
                return Err(MqttError::InvalidPacket);
            }
        }

        Err(MqttError::InvalidPacket)
    }

    /// 编码剩余长度
    fn encode_remaining_length(mut length: u32) -> (usize, [u8; 4]) {
        let mut buffer = [0u8; 4];
        let mut pos = 0;

        loop {
            let mut digit = (length % 128) as u8;
            length /= 128;

            if length > 0 {
                digit |= 0x80;
            }

            buffer[pos] = digit;
            pos += 1;

            if length == 0 {
                break;
            }
        }

        debug!(
            "encode_remaining_length: input = {}, output = {:?} (len = {})",
            length,
            &buffer[..pos],
            pos
        );
        (pos, buffer)
    }
}
