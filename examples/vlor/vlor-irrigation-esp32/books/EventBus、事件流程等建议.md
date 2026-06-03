这是一个非常典型的嵌入式 IoT 架构设计问题。ESP32-S3 性能较强（双核 240MHz，支持 AI 指令，通常带 PSRAM），使用 **Actor 模型 + Event Bus** 是一个很好的选择，因为它能很好地解耦模块，提高系统的可维护性和扩展性。

但是，**“Publish 发送给每个 Actor（广播模式）”** 在嵌入式资源受限环境下是一个**高风险**的设计。

下面我为你梳理事件流程，分析当前方案的优劣，并提供主流及优化的架构建议，最后专门讲解 Wi-Fi 重连策略。

---

### 一、当前架构的事件流程梳理

假设每个模块（蓝牙、Wi-Fi 等）都是一个独立的 Actor（通常对应一个 FreeRTOS 任务 + 私有消息队列），Event Bus 是一个中心化的消息分发器。

#### 1. 系统启动流程
1.  **System Actor** 初始化硬件（GPIO, Flash, PSRAM）。
2.  **System Actor** 发布 `EVENT_SYSTEM_INIT`。
3.  **Storage Actor** 收到消息，加载配置（Wi-Fi SSID, MQTT 信息）。
4.  **Wifi Actor** 收到配置，开始尝试连接。
5.  **Bt Actor** 开始广播 BLE 广告。
6.  **Sensor Actor** 初始化传感器，开始定时采样。

#### 2. 典型业务场景流程
*   **场景 A：按钮按下上传数据**
    1.  `Button Actor` 检测中断 -> 消抖 -> 生成 `EVENT_BUTTON_PRESSED` -> 发送给 Event Bus。
    2.  `Event Bus` 广播给所有 Actor。
    3.  `App Logic Actor` (或 MQTT Actor) 过滤出该消息。
    4.  `MQTT Actor` 检查 Wi-Fi 状态 -> 若连接则发布数据。
    5.  `Storage Actor` 记录操作日志。

*   **场景 B：传感器数据上报**
    1.  `Sensor Actor` 定时读取 -> 生成 `EVENT_SENSOR_DATA` -> 发送给 Event Bus。
    2.  `MQTT Actor` 订阅该主题 -> 打包发送。
    3.  `Display Actor` (如果有屏幕) -> 刷新 UI。

*   **场景 C：Wi-Fi 断开**
    1.  `Wifi Actor` 底层驱动上报断开 -> 生成 `EVENT_WIFI_DISCONNECTED`。
    2.  `MQTT Actor` 收到 -> 暂停发送，进入缓存模式。
    3.  `Bt Actor` 收到 -> 可能改变 BLE 广播内容（提示网络离线）。

---

### 二、对当前“广播给每个 Actor"方式的评估

**结论：这种方式在嵌入式系统中通常是不好的，除非 Actor 数量极少（<5 个）且消息极小。**

#### 缺点：
1.  **CPU 浪费**：ESP32 虽然性能不错，但如果每个传感器数据（比如 100ms 一次）都要唤醒 6 个 Actor 去判断“这消息跟我有没有关”，会消耗大量中断和上下文切换时间。
2.  **RAM 压力**：Event Bus 需要为每个订阅者复制一份消息 payload。如果消息体大（如传感器波形），PSRAM 会迅速爆满。
3.  **耦合与安全隐患**：蓝牙模块不需要知道存储模块的写入细节。广播导致所有模块都暴露在所有消息下，调试困难（不知道谁响应了消息）。
4.  **实时性降低**：高优先级消息（如看门狗、断电保存）会被低优先级消息（如日志打印）阻塞在总线队列中。

#### 主流的方式是什么？
在嵌入式领域（特别是 ESP-IDF 生态），主流方式是 **“基于主题的消息路由 (Topic-based Routing)"** 或 **“直接任务通知 (Direct Task Notification)"** 的混合模式。

1.  **ESP-IDF Event Loop Library**（官方推荐）：
    *   支持基于 `event_base` 和 `event_id` 的订阅。
    *   不是广播给所有人，而是广播给**订阅了该 ID 的任务**。
    *   支持任务优先级，支持在 ISR（中断服务程序）中安全发送。
2.  **Actor 邮箱模式 (Mailbox)**：
    *   Actor 之间不直接广播，而是通过 `Send(Message, TargetActorID)`。
    *   只有特定的 Actor 接收消息。
3.  **请求 - 响应模式 (Request-Reply)**：
    *   用于存储、配置查询。发送者需要一个返回值，而不是发后即忘。

---

### 三、更好的架构优化建议

建议将架构从 **“纯广播”** 升级为 **“混合通信模型”**。

#### 1. 消息分类与路由策略
将消息分为三类，采用不同策略：

| 消息类型 | 示例 | 通信方式 | 理由 |
| :--- | :--- | :--- | :--- |
| **系统状态广播** | Wi-Fi 连接/断开、电量低、系统重启 | **Pub/Sub (主题订阅)** | 多个模块需要知道系统状态，但频率低。 |
| **业务数据流** | 传感器数据、按钮事件 | **Pub/Sub (特定 Topic)** | 只有 MQTT、存储、UI 需要，不要发给蓝牙或看门狗。 |
| **控制/查询指令** | 读取配置、写入 NVS、重启蓝牙 | **Request/Reply (点对点)** | 需要确保执行成功，需要返回结果。 |

#### 2. 改进的 Event Bus 设计
不要把所有 Actor 连在同一个总线上。建议实现一个 **Message Broker** 任务：
*   **订阅表**：`Map<Topic, List<ActorHandle>>`。
*   **发布**：`Publish(Topic, Payload)` -> Broker 查找订阅表 -> 仅投递给感兴趣的 Actor 队列。
*   **过滤**：在 Actor 内部再次过滤（双重保险）。

#### 3. 模块依赖关系图 (优化后)
*   **Storage Actor**: 核心服务。其他 Actor 向它发送 `REQ_READ` / `REQ_WRITE`，它回复 `RSP_DATA` / `RSP_OK`。**不要广播存储事件。**
*   **Wifi Actor**: 管理网络状态。只广播 `WIFI_STATE_CHANGED`。
*   **MQTT Actor**: 订阅 `WIFI_STATE_CHANGED` 和 `SENSOR_DATA`。依赖 Wifi Actor。
*   **Sensor Actor**: 独立运行，只发布 `SENSOR_DATA`。
*   **Button Actor**: 独立运行，只发布 `BUTTON_EVENT`。

---

### 四、Wi-Fi 断开重连的最佳实践

Wi-Fi 重连是嵌入式最容易出现“死锁”或“频繁重启”的地方。**绝对不要**在 Event Bus 里处理重连逻辑。

#### 1. Wifi Actor 内部状态机
`Wifi Actor` 内部必须维护一个状态机，而不是依赖外部消息触发重连。

```c
// Wifi Actor 内部伪代码
enum WifiState { IDLE, CONNECTING, CONNECTED, DISCONNECTED, FAILED };

void WifiActor_Loop() {
    switch (state) {
        case CONNECTED:
            if (收到底层断开事件) {
                state = DISCONNECTED;
                Publish(EVENT_WIFI_LOST); // 通知别人我断了
                StartReconnectTimer();    // 内部启动重连计时器
            }
            break;
        case DISCONNECTED:
            if (重连计时器到期) {
                state = CONNECTING;
                ESP32_Wifi_Connect();     // 调用底层驱动
            }
            break;
        // 处理连接成功/失败回调...
    }
}
```

#### 2. 指数退避算法 (Exponential Backoff)
不要断开后立即重连，这会阻塞射频并耗电。
*   第 1 次重连：等待 1 秒
*   第 2 次重连：等待 2 秒
*   第 3 次重连：等待 4 秒
*   ...
*   最大等待：60 秒
*   **关键点**：只有在 `CONNECTED` 状态维持超过一定时间（如 5 分钟）后，才将等待时间重置为 1 秒。防止网络波动导致频繁重置计数器。

#### 3. 通知策略
*   **重连过程中**：**不要** 频繁发送 `EVENT_WIFI_CONNECTING` 给总线。这会导致 MQTT Actor 反复重置，Storage Actor 反复读写。
*   **重连成功后**：发送 `EVENT_WIFI_CONNECTED`。
*   **重连彻底失败**：例如尝试 10 次后，发送 `EVENT_WIFI_PERMANENT_FAILURE`，此时 MQTT Actor 应进入“离线缓存模式”，Button Actor 可能触发红灯闪烁提示用户。

---

### 五、代码结构建议 (C/C++ ESP-IDF 风格)

为了支持后续增加 Actor，建议定义统一的消息头。

#### 1. 消息定义
```c
typedef enum {
    TOPIC_WIFI_STATUS,
    TOPIC_SENSOR_DATA,
    TOPIC_BUTTON_EVENT,
    TOPIC_MQTT_COMMAND,
    TOPIC_STORAGE_REQ,   // 点对点
    TOPIC_STORAGE_RSP    // 点对点
} TopicType;

typedef struct {
    TopicType topic;
    uint32_t  timestamp;
    uint8_t   priority;      // 0: Low, 255: Critical
    uint16_t  payload_len;
    void*     payload;       // 指针或内联小数据
    ActorID   source_id;     // 谁发的
    ActorID   target_id;     // 如果是点对点，填具体 ID；广播填 BROADCAST
} SystemEvent;
```

#### 2. Actor 模板
```c
void Actor_Task(void* pvParameters) {
    ActorContext* ctx = (ActorContext*)pvParameters;
    
    // 1. 初始化
    ctx->Init();
    
    // 2. 订阅感兴趣的主题
    EventBus_Subscribe(ctx->handle, TOPIC_WIFI_STATUS);
    EventBus_Subscribe(ctx->handle, TOPIC_MQTT_COMMAND);

    // 3. 主循环
    while(1) {
        SystemEvent* msg = xQueueReceive(ctx->mailbox, portMAX_DELAY);
        
        // 4. 分发处理
        switch(msg->topic) {
            case TOPIC_WIFI_STATUS:
                HandleWifiStatus(msg);
                break;
            case TOPIC_MQTT_COMMAND:
                HandleMqttCmd(msg);
                break;
            // ...
        }
        
        // 5. 释放消息内存 (如果 payload 是动态分配的)
        EventBus_Ack(msg); 
    }
}
```

### 六、总结与建议

1.  **放弃全员广播**：改为 **基于 Topic 的订阅/发布**。ESP32-S3 资源虽多，但也要用在刀刃上。
2.  **采用 ESP-IDF Event Loop**：如果不想自己写 Event Bus，ESP-IDF 自带的 `esp_event_loop` 非常成熟，支持多任务订阅、ISR 安全、优先级，完全符合你的需求。
3.  **Wi-Fi 重连内聚**：重连逻辑必须封装在 `Wifi Actor` 内部，使用指数退避，仅将“最终状态变化”通知给外部。
4.  **存储使用请求 - 响应**：涉及 Flash 读写，务必使用同步或带回调的异步请求，确保数据一致性，不要只用广播。
5.  **扩展性**：定义好 `Topic` 枚举和 `Payload` 结构体，后续增加新 Actor（如 OTA、LED 灯效）时，只需订阅相关 Topic 即可，无需修改现有代码。

这种架构在 ESP32 上非常稳健，既能享受 Actor 模型的解耦优势，又能避免广播风暴带来的性能陷阱。