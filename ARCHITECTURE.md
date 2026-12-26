# DroidLink v2 架构与验证计划

目标为 Linux/Windows x64 上的命令行引擎与 shell 身份的 Android Agent。设备必须由机主授权 ADB。默认命令 displays、doctor、adb-bench 只使用已有 adb，均不部署代码。连接真实设备的验收仅限这三项。

```text
Python 标准库 ─ loopback IPC ─┐
CLI ─────────────────────────┤
                  droidlink-host ─ adb shell / exec-out (只读探测)
                      │  └─ Win32 named mapping + mutex ─ 外部消费者
                  droidlink-proto
                      │  adb forward tcp:0 → 独立 localabstract socket
              droidlink-android / app_process / shell UID
                      ├─ DisplayManager → Surface → MediaCodec
                      ├─ MotionEvent → InputManager
                      └─ SHA-256 分块文件与剪贴板
```

## 会话与身份

普通会话按设备序列号选择 → 部署唯一临时 JAR → app_process → 随机抽象套接字 → 临时转发 → PING/PONG → 一项操作 → 关闭连接并回收转发与临时 JAR。并行进程可分别服务不同屏或数据通道，视频、输入、文件不共用阻塞队列。Windows 直接从 EXE 内存经本机 ADB server 的 sync: SEND 服务部署，不在宿主解压 JAR。支持显式指定预编译 JAR 用 adb push 部署。流连接断开时按 200 ms 起步的指数退避重启，最多等待 5 s。显式断点下载还会在传输错误时有限重试。写操作和触控不会自动重放。Android 端只接受 shell 或 adbd 的 UID。Agent 启动 15 秒看门狗后读取启动令牌并验证连接。等待 READY 使用可中止的非阻塞读取，启动输出上限 8192 字节，等待上限 12 秒。创建转发前再次检查退出标志。流模式使用心跳和 6 秒单次读取超时。STREAM 秒数为零表示显式的连续会话，非零表示 1 至 600 秒的定时会话。文件数据阶段关闭固定读写时限，依赖 EOF、连接错误或用户取消。仅 doctor --debug-root 能显式执行固定的额外只读探针。探针不参与一般会话。

## ABI 与状态机

* 帧头固定 28 字节，网络字节序。0..4 为 DLNK，4 为版本 1，5 为类型，6 为 u16 flags，8 为 u32 display_id，12 为 u32 seq，16 为 u64 pts_us，24 为 u32 payload_len。最大 8 MiB。长度校验先于分配。视频保留编码器时间与 key/config 位，控制消息以 PING/PONG 探测 RTT。文件和剪贴板按块递增序号，结束帧带 SHA-256，接收方核对后才提交。
* 触控传完整快照。DOWN 从空集建立 downTime，POINTER_DOWN 新增一个 ID，MOVE 保持 ID 集，POINTER_UP 事件仍含抬起者，事件后删除，最后 UP 清空。最多 10 指，ID 为 0..31。保序插值且移动至少有两个采样。Android 按单调时钟安排注入，异常退出尽力 CANCEL。
* Windows 64 位小端命名映射采用 64 字节元数据和最大 32 MiB 的完整 GOP。独立同名后缀互斥体保证读写互斥。消费者持锁检查同名 `-Retired` 事件未触发及映射头有效后直接读。退出时先标记失效，再限时获取写锁清空头部。写端遇到慢读者跳过该次发布，保留连续依赖，下次发布补齐缺口。Linux 提供协议接收、文件及 CLI，映射仅在 Windows 启用。
* Python 客户端仅访问回环，有限请求大小与超时。IPC 无远程 shell 或任意命令入口。

## 会话与数据恢复

* Ctrl+C、Ctrl+Break 或 Linux 终止信号设置原子退出标志。活动会话的监视线程可关停阻塞中的 TCP，RAII 释放转发和临时文件。清理时先比对 `adb forward --list` 的序列号、本地端口与抽象套接字，避免删除其他会话的转发。Android 正常退出和关机钩子仅删除与自身 CLASSPATH 一致的随机临时 JAR。断电、进程被强杀或设备离线无法保证远程清理。
* 显示轮询来自 AOSP [DisplayManagerGlobal](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/display/DisplayManagerGlobal.java)。各源屏维护独立的逻辑几何和旋转。源屏变化触发镜像及编码器换代，重置参数集与参考画面。GOP 缓存按配置、等待 IDR、连续追加的顺序工作。参考帧丢失时仅复用同代完整的参数集。MediaCodec 格式事件和编码缓冲共用同一对 STAMP/VIDEO 生成逻辑和视频序号，跨编码器重建保留计数及时间预算。见 README 的共享内存契约和重放方法。
* 28 字节 DLNK 信封仍标记为版本 1。v2 以新增类型 15 至 20 和额外的时钟采样扩展协议。新旧 Agent 不做版本协商，部署时应使用与宿主一起构建的 JAR。每个视频包携带同序号的独立时间帧，主机同时检查显示 ID、包序号、载荷边界和活动状态。
* 文件接收按私有临时文件、双方计算相同偏移的前缀 SHA-256、确认、顺序块、整文件 SHA-256、发布的顺序执行。取消时关闭会话让对端读取 EOF。仅显式续传的临时文件保留。恢复成本与现有前缀长度成正比，无需保存或信任序列化的哈希状态。

## 离线编译与测试矩阵

CT 104 已核验 JDK 21、Android 36/37.0、build-tools 36.0.0/36.1.0、Rust 1.100.1、Windows GNU target 与离线 Cargo 缓存。锁文件固定依赖。通过上级 serial 全局互斥构建，jobs=2。JDK → javac → D8 → JAR，Rust include_bytes! 嵌入。

1. Rust 测试覆盖黄金帧、短读、截断、类型与长度错误、多屏路由、指针顺序、插值端点、流校验与错误路径。
2. JVM 测试检查同一协议、状态机、传输分块与异常。离线 DEX 构建检查产物。
3. Linux/Windows 运行真实 TCP 模拟流、双向分块及多指测试。Win32 映射由独立消费者校验。clippy -D warnings 与 fmt 为门禁。
4. 真实设备仅只读探测与 ADB 内存回显。采集、注入、文件、剪贴板、Root 与厂商隐藏 API 兼容性需另行授权后在测试机验证。不得将模拟结果当作真机性能。

Android 实现参考 AOSP [DisplayManager](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/display/DisplayManager.java) 中指定源屏的镜像接口与 [InputManager](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/input/InputManager.java) 的同步注入入口。受平台权限与厂商实现限制，拒绝时明确返回错误。

ADB 二进制通道遵循 AOSP [本机 transport 选择](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/services.md)、[sync v1](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/sync.md) 和 [adbd 的 exec 原始管道](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/daemon/services.cpp)。只读回显通过固定命令 head -c N 将输入原样返回。普通部署使用同 adb push 的 SEND/DATA/DONE 协议，长度字段为小端，最大数据块 65536 字节。Agent 在原始通道上获取一次性随机会话令牌，网络帧开始前进行比对。
