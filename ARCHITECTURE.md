# DroidPane 0.3.0 架构与验收边界

宿主提供 Linux / Windows x64 命令行和 Windows 原生 D3D11 窗口。设备必须由机主授权 ADB。默认命令 displays、doctor、adb-bench 只使用已有 adb，均不部署代码。实时会话临时部署内嵌的 DEX，要求设备端普通进程身份为 shell UID 2000。

```text
Python 标准库 ─ loopback IPC ─┐
CLI ─────────────────────────┤
Win32 GUI ─ 消息泵及后台会话 ┤
                  droidlink-host ─ adb shell / exec-out (只读探测)
                      │  ├─ Win32 named mapping + mutex ─ 外部消费者
                      │  ├─ PCM 接收 → 有界队列 → WASAPI 共享事件
                      │  ├─ 压缩 AU 与原始 PCM → 录像线程 → MP4
                      │  └─ MF 解码 → 单槽邮箱 → D3D11 视频处理器 → DXGI
                  droidlink-proto
                      │  adb forward tcp:0 → 独立 localabstract socket
              droidlink-android / app_process / shell UID
                      ├─ AudioPolicy + AudioRecord → PCM
                      ├─ DisplayManager → Surface → MediaCodec
                      ├─ KeyEvent / MotionEvent → InputManager
                      └─ SHA-256 分块文件与剪贴板
```

## 会话与身份

普通会话按设备序列号选择 → 部署唯一临时 JAR → app_process → 随机抽象套接字 → 临时转发 → PING/PONG → 一项操作 → 关闭连接并回收转发与临时 JAR。并行进程可分别服务不同屏或数据通道，视频、输入、文件不共用阻塞队列。Windows 直接从 EXE 内存经本机 ADB server 的 sync: SEND 服务部署，不在宿主解压 JAR。支持显式指定预编译 JAR 用 adb push 部署。流连接断开时按 200 ms 起步的指数退避重启，最多等待 5 s。显式断点下载还会在传输错误时有限重试。写操作和触控不会自动重放。Android 端只接受 shell 或 adbd 的 UID。Agent 启动 15 秒看门狗后读取启动令牌并验证连接。等待 READY 使用可中止的非阻塞读取，启动输出上限 8192 字节，等待上限 12 秒。创建转发前再次检查退出标志。流模式使用心跳和 6 秒单次读取超时。STREAM 秒数为零表示显式的连续会话，非零表示 1 至 600 秒的定时会话。文件数据阶段关闭固定读写时限，依赖 EOF、连接错误或用户取消。仅 doctor --debug-root 能显式执行固定的额外只读探针。探针不参与一般会话。

## Windows 渲染与热切换

视频解码线程、窗口呈现线程、持久输入线程和文件上传线程各自只处理一条工作流。每次窗口调用会固定目标设备。视频会话和 LIVE_TOUCH 分开使用动态端口，文件上传时再建立 FilesV2 会话。重连退避分开计算，上传和输入不会在重连时自动重放。每个窗口有独立的取消标志，启动时传给会话监视线程。窗口销毁或出错时只关停该组套接字，控制台信号则触发进程范围的取消。

主线程创建一个 D3D11 设备和受 `ID3D11Multithread` 保护的即时上下文。硬件路径只创建一次 `IMFDXGIDeviceManager`，只在初始化时调用 `ResetDevice`。每个解码线程初始化 MTA、解析同一个敏捷引用并绑定自己的 MFT。交换链与解码纹理均校验设备身份。每窗拥有独立的退化标志、处理器、事件查询、帧延迟等待句柄和 HWND 消息泵。所有者线程分别等待自己的交换链，网络读取和 UI 等待不占用公共临界区。焦点移出时撤销该窗未完成的输入与复制代次。

1. Android 每约 250 ms 读取显示器元数据。仅目标屏的身份、逻辑尺寸、方向或存在状态改变时重建镜像。旧编码器、Surface 和 VirtualDisplay 在退出当前采集循环时释放，视频连接及包序号延续。编码器启动后发 VIDEO_CONFIG，附目标屏的六项参数。主机对照 DISPLAY 的已知状态及后继包序号确认，重新收集该代的参数集与 IDR。
2. 宿主第一次接到新代的完整图像时，以实际编码尺寸在解码线程创建 MF 对象。桌面上继续保留最后成功呈现的图像，直到新图像到达。失效时旧的触控、滚轮、文字、复制和粘贴队列清空。已发出的操作不能撤回，异步复制若已换屏，结果不会覆盖 Windows 剪贴板。
3. MFT 输入声明 BT.709、SDR、16–235。输出显式范围和矩阵分别优先，缺失时沿用 Android 的约定。不能使用宽高判断矩阵，960×540 的 HEVC 输出确实可能省略矩阵。可见孔径与编码纹理分开处理，使用实际子资源序号。真实直连、CPU 上传和纯软件退化的路径及测量细节见 [GPU.md](GPU.md)。
4. IMFSample 保留在解码线程，纹理和存活标记随帧进入单槽邮箱。下一幅图像覆盖尚未消费的图像才增加丢帧计数，配置通知不算图像。相同 GOP 只喂入新增的完整字节。硬件路径的视频处理器一次完成 NV12 裁剪、缩放与 BGRA 颜色转换。按需截图才回读源图，用 WIC 内存流生成 PNG，最后按唯一名称创建文件。
5. 单窗在工作区居中。多个可见窗口按工作区分格，首次收到画面前用户已经移动的窗口保留当前位置。转向时保留中心或接近边缘的停靠位置，使用带符号的监视器坐标。Per-Monitor-V2 DPI、窗口缩放和全屏恢复分别执行，重新读取客户区后调整后缓冲区。输入映射采用最新呈现帧所携带的逻辑宽高。Android 已经按旋转后的方向报告坐标，主机不再重复旋转。黑边拒绝指针按下。
6. 5 个 PING 取最小 RTT 估计单调时间偏移。GUI 按输出 PTS 关联输入源时间，滚动统计最近 240 个有效样本，从 PTS 到 Present 返回的估计值不包含桌面最终扫描。SHM 或缺失 PTS 时显示 n/a。CLI 另按 4096 个样本统计到宿主发布为止的时间。标题栏 Mbit/s 用收到的编码负载字节差计算。

直连 NV12 渲染在实际提交前按当前后缓冲区重算覆盖范围。只有不透明图像无裁切偏移、尺寸完全一致、视口覆盖目标时才省略预清屏。遇到旋转、缩放、解码器重建、上传或回退时重新判定。等待句柄、纹理租用、完成查询、颜色转换与 Present 均保留。见[逐帧像素对照](GPU.md#nv12-后缓冲区覆盖)。

## 码率反馈与视频时序

视频读取器每约 500 ms 在完整访问单元后发送带独立序号的 PING，测量到对应 PONG 抵达的往返时间。PONG 含非零 Android 单调时间戳，区别于空闲保活。队列压力取套接字可读字节按当前码率换算的排队时间与平均处理耗时之和，并分别报告 `backlog_bytes`、`sink_us` 和 `queue_us`。单次采样可能遇到下一次写入或大 IDR，连续两次出现压力才将码率下调约四分之一。下限为初始值的五分之一且至少 64 kbit/s。连续三个健康周期后按上限的八分之一恢复，此后连续健康时每两个周期再恢复一步。

Android 独立接收线程只排队调整请求，编码线程在两帧之间调用 `MediaCodec.setParameters`。STAMP 与 VIDEO 成对发出。每次只允许一个在途调整。拒绝或反馈超时会停止调整并保留视频流，重连后重新采样。`BITRATE_STATUS` 证明编码器接受了请求，输出的实际比特率仍取决于画面内容。

## 系统音频与文件封装

每个启用音频的进程使用一个独立的已认证会话。Android 借助 shell 包的上下文注册 `LOOP_BACK | RENDER` 回放混音，按策略匹配媒体、游戏和未分类播放，保留设备本地输出。只读取已注册混音，失败时直接报告不支持或被拒绝，不使用麦克风。首样本取 AudioTimestamp 的单调时基并校正硬件位置，缺失时按读出时刻与帧数估算。每包 10 ms，序号从零递增。视频和音频对同一设备单调时基分别做最小 RTT 中点校准。多个窗口共用一个音频输出，跟随列表中第一块仍在呈现的显示。

渲染线程独自持有 COM 和 WASAPI 对象，优先按设备支持的周期使用 `IAudioClient3`，必要时重新激活 `IAudioClient` 并使用默认共享周期。渲染只由系统音频事件驱动，停止事件可随时唤醒线程。按混音格式进行声道布局、增益饱和和线性插值。初始设备目标是一周期加不超过 3 ms 的余量，设备积压清零时允许扩大至两周期。源队列按到包批次与缺样增补缓冲，超过范围才丢弃旧包。比较首样本的设备时间与最近一次视频呈现的外推 PTS，以队列水位约束校正，最大 ±6000 ppm。视频停顿超过 250 ms 后音频独立推进。退出时先停止端点，再清理转发。

`audio_rx` 报告包数、时间戳间断、到包间隔和采集到主机的均值。`audio_render` 区分源欠载、欠缺采样帧数、重缓冲静音帧、主动丢包、设备队列空和退出时尚未消费的包。端到端估计以采集时刻、当前包内采样偏移和 WASAPI 已排队时长计算，按毫秒统计 P50/P95/P99，250 ms 及以上归入最后一桶。蓝牙传输、硬件输出和扬声器声学延迟未计入。`av_abs_mean_us` 使用有新鲜视频时钟的事件样本。

录制线程在视频邮箱之前获取增量 Annex-B 访问单元。新 IDR 带入完整的当前参数集。音频在本地静音和缩放前分流。写入队列最多 384 包、32 MiB，超过任一限制会报告录制失败，并尝试完成有效前缀，播放线程无需等待磁盘。录像写入失败会改变窗口标题，即使隐藏性能统计也能看到失败提示。封装只转换 NAL 长度和描述信息，按原始时序写入 `ftyp`、扩展长度 `mdat` 及末尾 `moov`。`co64` 保留 64 位偏移。时间表和随机访问索引随录制时长增长。流启用低延迟无 B 帧编码，支持 H.264 与 HEVC，IDR 切换配置时更新样本描述。录像端最多保留两秒先到的音频，依据设备时间裁掉视频前后的 PCM。若编码器给出相对 PTS，则根据可信出队时刻、发送时刻或校时后的接收时刻确定首帧锚点，尽量保留原始帧间距。时间倒退或偏移超过 250 ms 时重建锚点。只将校正值用于录像和音频参考，解码时间戳和 HUD 的有效性判据保持独立。音轨使用 `ipcm` 和 `pcmC`，按立体声采样帧建索引。首包晚于画面时用编辑列表保留偏移。正向缺口超过 20 ms 时补静音，大于 5 秒的断流停止追加该轨。单轨采样数为 32 位，48 kHz PCM 约 24 小时 51 分钟达到上限。控制台信号只设置原子标志，所有者在正常控制流内等待后台完成并检查索引写入结果。

## 交互、所有权和错误处理

- 消息泵只做窗口操作、键位和坐标转换、剪贴板所有权转移及有界排队。不会在窗口状态借用期间同步调用能重新进入窗口过程的系统操作。输入通道最多缓存 64 个操作，连续移动合并，预留释放位置。拖动失去鼠标捕获时取消当前触控。普通输入用系统 KeyEvent 或 MotionEvent 并检查投递结果，实验屏仅接收白名单中的本地测试事件。
- 控制序号独立于手势，非零请求的显示编号和返回序号必须匹配。错误 UTF-8、NUL、过大文本或无效修饰键在执行前拒绝。Android 拒绝后返回不含内容的 REJECTED，后续请求可以继续使用同一通道。Ctrl+C 等待设备剪贴板出现新时间戳，回写 Windows 前核对原 Windows 序列号。Ctrl+V 取得 CF_UNICODETEXT，Android 写入后回读一致才派发粘贴。读锁、系统分配块及 HDROP 都有作用域清理。
- WM_DROPFILES 接受 1–32 个路径，最多挂起 4 批，每次仅传一个普通文件。不递归、不跟随显式符号链接，不覆盖远端目标，取 Windows 文件名拼到固定 Download 目录。文件上传和窗口渲染由不同线程驱动，文件回调更新标题栏状态和本次传输速率。临时断开后先核对远端文件，确认丢失可能发生在对端提交之后。
- 诊断入口 `display-lab` 不经过 IPC。仅在授权设备执行。普通桌面输入使用真实系统服务。实验模式启动时固定私屏的随机名称。每次建立视频和交互会话都在设备上检查该名称、私有标志与所有者，防止编号复用导致重连到其他显示。实验模式在独立显示上保留真实 DisplayInfo 和硬件编码器，EGL 色条直送 MediaCodec，方向键和滚轮由独立测试 View 消费。它不代表真实应用获得焦点或系统注入成功。设备端所有权、清理和适用范围见 [独立显示实验](droidlink-android/DISPLAY-LAB.md)。

## ABI 与状态机

* 帧头固定 28 字节，网络字节序。0..4 为 DLNK，4 为版本 1，5 为类型，6 为 u16 flags，8 为 u32 display_id，12 为 u32 seq，16 为 u64 pts_us，24 为 u32 payload_len。最大 8 MiB。长度校验先于分配。视频保留编码器时间与 key/config 位，控制消息以 PING/PONG 探测 RTT。文件和剪贴板按块递增序号，结束帧带 SHA-256，接收方核对后才提交。
* 触控传完整快照。DOWN 从空集建立 downTime，POINTER_DOWN 新增一个 ID，MOVE 保持 ID 集，POINTER_UP 事件仍含抬起者，事件后删除，最后 UP 清空。最多 10 指，ID 为 0..31。保序插值且移动至少有两个采样。Android 按单调时钟安排注入，异常退出尽力 CANCEL。
* Windows 64 位小端命名映射采用 64 字节元数据和最大 32 MiB 的完整 GOP。独立同名后缀互斥体保证读写互斥。消费者持锁检查同名 `-Retired` 事件未触发及映射头有效后直接读。退出时先标记失效，再限时获取写锁清空头部。写端遇到慢读者跳过该次发布，保留连续依赖，下次发布补齐缺口。Linux 提供协议接收、文件及 CLI，映射仅在 Windows 启用。
* Python 客户端仅访问回环，有限请求大小与超时。IPC 无远程 shell 或任意命令入口。

## 会话与数据恢复

* Ctrl+C、Ctrl+Break 或 Linux 终止信号设置原子退出标志。活动会话的监视线程可关停阻塞中的 TCP，RAII 释放转发和临时文件。清理时先比对 `adb forward --list` 的序列号、本地端口与抽象套接字，避免删除其他会话的转发。Android 正常退出和关机钩子仅删除与自身 CLASSPATH 一致的随机临时 JAR。断电、进程被强杀或设备离线无法保证远程清理。
* 显示轮询来自 AOSP [DisplayManagerGlobal](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/display/DisplayManagerGlobal.java)。各源屏维护独立的逻辑几何和旋转。源屏变化触发镜像及编码器换代，重置参数集与参考画面。GOP 缓存按配置、等待 IDR、连续追加的顺序工作。参考帧丢失时仅复用同代完整的参数集。MediaCodec 格式事件和编码缓冲共用同一对 STAMP/VIDEO 生成逻辑和视频序号，跨编码器重建保留计数及时间预算。见 README 的共享内存契约和重放方法。
* 28 字节 DLNK 信封仍标记为版本 1。当前实现保留类型 1 至 21，22 至 30 对应交互和编码器配置，31 至 36 用于音频、动态码率与面板电源。新旧 Agent 不做版本协商，部署时应使用与宿主一起构建的 JAR。每个视频包携带同序号的独立时间帧，主机同时检查显示 ID、包序号、载荷边界和活动状态。
* 文件接收按私有临时文件、双方计算相同偏移的前缀 SHA-256、确认、顺序块、整文件 SHA-256、发布的顺序执行。取消时关闭会话让对端读取 EOF。仅显式续传的临时文件保留。恢复成本与现有前缀长度成正比，无需保存或信任序列化的哈希状态。

## 离线编译与测试矩阵

参考构建环境：JDK 21、Android SDK 36/37.0、build-tools 36.0.0/36.1.0、Rust 1.100.1、Windows GNU target 与离线 Cargo 缓存。锁文件固定依赖，构建并发限制 `jobs=2`。JDK → javac → D8 → JAR，Rust include_bytes! 嵌入。

1. Rust 测试覆盖黄金帧、短读、截断、类型与长度错误、多屏路由、指针顺序、插值端点、流校验与错误路径。
2. JVM 测试检查同一协议、状态机、传输分块与异常。离线 DEX 构建检查产物。
3. Linux/Windows 运行真实 TCP 模拟流、双向分块及多指测试。Win32 映射由独立消费者校验。clippy -D warnings 与 fmt 为门禁。
4. Windows 隐藏窗口进行 720p、1080p 两种编码及两条路径的实测。独立 WIC 内存编码检查截图尺寸，实际操作只在用户按下 Alt+S 时落盘。
5. 真机验证限定在名为 DroidPaneLab 的私有显示。私有实验屏的方向和尺寸变化、硬件色卡、输入回执及测试文件分别核验。结束后按初始清单核对转发和临时 JAR，校验并清理自有测试文件。

Android 实现参考 AOSP [DisplayManager](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/display/DisplayManager.java) 中指定源屏的镜像接口与 [InputManager](https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/core/java/android/hardware/input/InputManager.java) 的同步注入入口。受平台权限与厂商实现限制，拒绝时明确返回错误。

ADB 二进制通道遵循 AOSP [本机 transport 选择](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/services.md)、[sync v1](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/sync.md) 和 [adbd 的 exec 原始管道](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/daemon/services.cpp)。只读回显通过固定命令 head -c N 将输入原样返回。普通部署使用同 adb push 的 SEND/DATA/DONE 协议，长度字段为小端，最大数据块 65536 字节。Agent 在原始通道上获取一次性随机会话令牌，网络帧开始前进行比对。
