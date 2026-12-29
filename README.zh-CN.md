[English](README.md) | **简体中文**

# DroidPane 0.6.0

面向已授权 Android 设备的桌面投屏和交互工具。普通 Agent 与实验显示均以标准 ADB shell 用户 UID 2000 运行，不安装 APK。主机支持 Linux 与 Windows x64。同一个 Windows 进程内的多个窗口共享 D3D11 设备，独立执行解码、呈现和交互。视频输出为编码器原始 H.264 或 HEVC 访问单元。Windows 以命名共享内存公开从参数集和最新 IDR 开始、连续到最新发布帧的完整 Annex-B 码流。设计和权限模型见 [ARCHITECTURE.md](ARCHITECTURE.md)。

## 从 Windows 开始

授权目标设备的 ADB 连接，在同一目录运行以下命令。`doctor` 和 `displays` 只读。打开实时窗口时程序才部署临时 DEX，并按需使用独立的输入、视频和文件会话。关闭窗口后释放这些会话。

```powershell
.\droidlink.exe doctor
.\droidlink.exe displays
.\droidpane-gui.exe --display 0 --codec h264 --width 720 --height 1280 --fps 60
```

多台设备时在程序名后指定 `--serial SERIAL`。需要 HEVC 时改为 `--codec hevc`，Windows 需安装可用的 HEVC 解码器。默认使用 Media Foundation。遇到旧驱动可用 `--no-dxgi-zero-copy` 固定到系统内存 NV12 上传。运行 `droidpane-gui --help` 查看完整选项。

### 多屏、音频与录像

先用 `displays` 查询实际显示编号。下面假设设备上已有显示 0 和 2。多窗共用一个音频回放会话，每窗可以独立开始和结束录像。

```powershell
.\droidpane-gui.exe --displays 0,2 --audio --volume 65 --codec h264
.\droidpane-gui.exe --display 2 --record take.mp4 --codec hevc --audio
.\droidlink.exe --display 2 stream-bench --seconds 12 --record test.mp4 --audio
.\droidpane-gui.exe --displays 0,2 --audio-mode adaptive --record-dir takes --record-format fmp4 --telemetry session.jsonl --layout panes.layout
```

* `--display N` 与 `--displays A,B` 二选一。每个 ID 必须唯一，最多 16 个。可见窗口按显示器和各自的可用工作区平铺，每窗独立维护旋转、视口、输入队列、剪贴板请求和标题统计。关闭单窗只终止该窗的会话。控制台 Ctrl+C 同时停止整个进程。窗口内 Ctrl+C 仍表示复制。
* 音频默认关闭。`--audio` 请求设备允许复制的媒体和游戏等播放流，无需麦克风。`--volume 0..200` 或 `--mute` 也启用音频。主机用 WASAPI 共享模式的音频事件取数，缩放和静音仅作用于本地播放。日志中 `e2e_p50_ms` 等字段是到音频端点排队位置的估算，未测量扬声器出声时间。禁止捕获的内容可能静音。Android 权限或 Windows 播放端不可用时会提示，视频可继续。CLI 的 `stream` 和 `stream-bench` 仅在指定 `--record` 或 `--record-dir` 时接受 `--audio`，不在后台播放。
* `--audio-mode adaptive` 启用音频，按到包抖动 P95 调整播放目标，用 WASAPI 已排队的音频时间调度画面。内嵌 Agent 启用音频后默认使用此模式。需要尽快看到操作结果时可用 `--audio-mode legacy`，它使用旧采集和缓冲策略，画面不等待音频。外部 JAR 默认使用 legacy。
* `--record FILE.mp4` 沿用原有语义，只在首窗启动录制。`--record-dir DIR` 为每块显示新建独立的 `display-ID-dl-随机值.mp4`，两个选项互斥。Alt+R 仅切换当前窗口，等待下个 IDR 才开始写入可解码视频。后续片段使用新名称，优先放到指定目录或首个录像文件的目录，否则放到工作目录。录制不会覆盖已有文件。
* `--record-format mp4` 是默认格式，正常结束时写完整索引。需要应对进程中断可选 `--record-format fmp4`，通常每约 0.5 秒提交一次分片。已提交前缀可连续解码，中断时最后一个未提交分片可能丢失。首片提交前、介质损坏和设备未兑现同步写入时无恢复保证。分片使用 `avc3` 或 `hev1`，播放器还须支持录制中的尺寸变化。
* 视频取自进入解码器前的压缩访问单元。若启用音频，每个文件写入共用的设备混音，范围不限于当前显示。静音和本地音量不影响原始 PCM。播放器需支持 `ipcm`，48 kHz 单轨约 24 小时 51 分钟达到采样上限。分片录制开启音频后会预留音轨，采集不可用时可能没有音频样本。正常退出会等待 `mp4 finalized=true`。失败时标题显示 `Recording failed`，其他窗口继续。
* `--layout FILE` 在正常退出时保存手动放置的窗口。重启时按 Android 显示编号恢复并按当前 DPI 缩放，在已移除的显示器上的位置会重新安排。使用专属文件，已有的非布局文件会被拒绝。Alt+T 保留手动位置，Alt+Shift+T 让当前窗口重新参加平铺。剩余区域放不下时会提示。
* `--telemetry FILE` 将实时窗口事件按 JSON Lines 写入新文件，`--telemetry -` 将 JSON 输出到标准输出，同时把普通诊断转到标准错误。约每 500 ms 一次采样，另记录录制、档位和关闭事件。各行含 `schema=1`、`display`、`elapsed_ms`、`frames`、`fps_milli`、`video_kbps`、`mailbox_drops`、`sync_skipped`、`generation`、`profile`、`rejected_profile`、`recording`、`audio_mode` 和设备共用的 `audio` 统计。录制状态为 `idle`、`waiting_idr`、`recording`、`finalizing` 或 `failed`。同一进程的多窗音频计数不能相加。
* 默认对内嵌 Agent 启用 `--adaptive-bitrate`（同 `--abr`）。`--bitrate` 设置上限。窗口积压、邮箱覆盖率、到达抖动或往返时间连续升高时逐步降码率，负载恢复后逐步回升。缺少可解码参考帧或首次恢复带宽时会限频请求 IDR。编码器拒绝请求时仍可等周期关键帧恢复。`--no-abr` 固定码率便于对照。外部 `--jar` 需与宿主配套，可用 `--abr` 显式开启反馈。
* 息屏只对默认显示 0 请求系统面板覆盖，不执行锁屏、休眠或唤醒。`--turn-screen-off` 在第一幅有效画面后申请一次，Alt+P 可切换。视频断流或控制断连时释放，主机连续 6 秒无响应时由 Agent 释放。系统原有睡眠策略仍然生效。系统拒绝时保留当前状态并显示提示。

| 操作 | 结果 |
| --- | --- |
| 鼠标左键、拖动、Ctrl 加左键拖动 | 单指点击或拖动。带 Ctrl 时以按下点为中心对称缩放，越界时收缩双指间距 |
| 滚轮、水平滚轮 | 按指针所在的源屏位置投递 Android 滚动事件，保留小于一格的增量 |
| 右键、Alt+B | 返回 |
| 中键、Alt+H | 主页 |
| 方向键、功能键、Enter、Backspace、Tab、修改键组合 | 发送 Android KeyEvent。在应用文本框中直接输入文字，IME 的 UTF-16 代理对会合成为一个 Unicode 字符 |
| Ctrl+C、Ctrl+V | 显式复制和粘贴。复制等待 Android 的新内容，粘贴先验证 Android 剪贴板写入。权限不足时提示，不粘贴上一次的内容 |
| Ctrl+Shift+C、Ctrl+Shift+V | 将 Android 当前文本复制到 Windows，或将 Windows 文本送入 Android 剪贴板。后者不触发粘贴 |
| 拖放 1 至 32 个普通文件 | 工作线程逐个上传至 `/sdcard/Download/`。标题显示文件名、进度与速率。重名拒绝覆盖 |
| Alt+F 或 F11 | 在当前显示器切换无边框全屏。Esc 退出全屏，实时窗口内的 Esc 交给 Android。关闭窗口可用 Alt+F4 |
| Alt+S | 按最后成功呈现的源图尺寸异步写 PNG 到当前目录，使用唯一文件名。截图不含窗口边框或标题 |
| Alt+M、Alt+加号、Alt+减号 | 本地静音或恢复，每次调节 5 个百分点。系统主音量和录音增益保持不变 |
| Alt+O | 开关当前窗口的独立性能面板。默认关闭，也可用 `--hud` 启动 |
| Alt+P | 申请息屏或恢复默认显示。仅在当前设备允许时生效 |
| Alt+R | 启停本窗录制，等待首个 IDR、收尾和故障均在标题中显示 |
| Alt+1、Alt+2、Alt+3 | 切换本屏的节省、均衡和原始档。按启动上限分别取 1/2、3/4、原始尺寸，最多 30、45、原始帧率，码率上限分别取 1/3、2/3、原值。仅内嵌 Agent 实时模式可用 |
| Alt+T、Alt+N、Alt+Shift+T | 重排自动窗口、将自动分配轮换至下一显示器、释放当前窗口手动位置并重排 |
| Alt+I | 切换标题栏的帧率、码率、解码与呈现模式、延迟和丢帧统计 |

默认 `--clipboard off`，保留显式操作。`--clipboard auto` 仅在前台实时窗口处理变化。Windows 使用剪贴板消息，独立工作线程每 500 ms 核对一次设备代次。连接时不导出已有内容。请只对可信设备启用，处理敏感信息时关闭自动同步。Unicode 文本投递可能使用设备剪贴板，成功后设备中保留此次文本。输入法、目标应用和 OEM 策略可能限制注入、复制或粘贴。纯文本最多 256 KiB。曾发送的写入和输入在断线后不会自动重复。

## 构建和离线复验

仓库 `.cargo/config.toml` 固定了 `CARGO_BUILD_JOBS=2` 与离线模式，使用已缓存依赖和 `Cargo.lock`，不依赖联网、Gradle 或 Android Studio。请预装 JDK 21、Android SDK/build-tools 与 Rust 工具链。

先构建 Java。脚本使用 JDK 21、Android SDK platform 36 和 build-tools 36.0.0，在 `target/android` 产生 `classes.dex` 和 `droidlink-agent.jar`。Rust 构建需要此 JAR，修改 Java 后必须重新运行脚本。集成测试还需 Python 3。

```bash
./droidlink-android/build.sh
cargo fmt --all -- --check
cargo test --offline --locked --workspace
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo clippy --offline --locked --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo build --release --offline --locked --workspace
cargo build --release --offline --locked --target x86_64-pc-windows-gnu
bash conformance/run.sh
cargo build --offline --locked --release --target x86_64-pc-windows-gnu --example codec-check
target/release/droidlink self-test 1024
target/release/droidlink self-test --stress 16384
```

Windows 使用 `target/x86_64-pc-windows-gnu/release/` 下的 `droidlink.exe` 和 `droidpane-gui.exe`，两者都内嵌同一 Agent。不需要将 JAR、源码或缓存拷到 Windows。CLI 使用 `PATH` 中的 adb，或将 `ADB` 环境变量设置为本机 adb 可执行文件全路径。支持本机默认 5037、`ANDROID_ADB_SERVER_PORT` 或 `ADB_SERVER_SOCKET=tcp:127.0.0.1:PORT`。

## 命令

```text
droidlink --help
droidlink self-test 1024
droidlink self-test --stress 16384
droidlink displays
droidlink doctor
droidlink doctor --stress
droidlink adb-bench 8
```

`self-test` 完全离线。普通模式接受 1 至 16384 帧，压力模式接受 128 至 16384 帧，默认 4096 帧。Windows 压力模式的独立读者在第 2 至 9、56 至 67 帧持锁，分别验证同一 GOP 内补齐与跨 IDR 重建。Linux 模拟相同的跳过区间。

`displays`、`doctor` 和 `adb-bench` 只读，不部署 JAR，不调用 su。`doctor --stress` 将设备固定后执行基础诊断、显示枚举和三次 8 MiB 内存回显。多设备时在命令前加 `--serial SERIAL`。回显测试通过本机 ADB 服务将 N MiB（1 至 64）从内存送到设备端的 `head -c N_BYTES`，并行读回并比较 SHA-256。计时包含连接与设备命令启动，哈希在计时外计算。有效载荷速率按 N/耗时计算，双向总量计两遍，MB 为十进制。

以下操作会临时部署 JAR，部分会改变设备或宿主状态，只能在获准的测试机执行。默认使用 ADB sync 在内存中完成上传。另可用 `--jar FILE` 选择受信任的本地 JAR 并通过 adb push 部署。每次只使用单个随机文件、单个随机抽象套接字以及动态端口转发。主机以 RAII 尽力清理。突然断电、物理拔线或强制结束程序可能令设备端残留 `/data/local/tmp/dl-<随机值>.jar` 或转发，恢复后应按本会话文件名及端口检查，避免影响其他会话。

```text
droidlink --display 0 stream --codec h264 --retries 4
droidlink --display 0 stream-bench --seconds 10 --width 720 --height 1280 --fps 60 --bitrate 8000000 --codec h264 --retries 1
droidlink --display 7 stream-bench --seconds 10 --codec hevc
droidlink --display 7 touch 300 400
droidlink swipe 500 900 500 200 350
droidlink pinch 500 600 70 230 300
droidlink multi_touch 300 200 300 150 250 400 300 450 250 300 500 300 600
droidlink push local.bin /sdcard/Download/new.bin --resume --progress
droidlink pull /sdcard/Download/new.bin fresh-copy.bin --resume --progress
droidlink clip-set "Hello"
droidlink clip-get
```

* 显示编号应取自 displays。坐标是目标屏当前逻辑像素，不会随编码分辨率自动映射。命令行坐标与 GUI 不同，GUI 会按当前可见内容映射。多指每四个数字为一条轨迹的起止坐标，最多十指，共同持续 2 至 60000 ms。端点之间约每 8 ms 一次 MOVE。非常短的物理位移仍受 Android 应用触控阈值约束。
* 每个视频会话选择已有的源屏。使用 `--displays` 可以在同一 GUI 进程内打开多个源屏。CLI 也可独立启动多个进程。断线可重建会话和映射并重新计时，允许重试 0 至 10 次，默认 4 次。退避依次为 200、400、800、1600、3200 ms，之后上限 5 秒。同一序列号上 `pull --resume` 可在传输断开后重试 3 次。输入、上传和剪贴板操作均不自动重放。遇到错误应核对设备端实际状态再决定是否重试。
* 接收端完成 SHA-256 校验才发布文件，拒绝覆盖已有文件。宿主使用同目录硬链接发布，目标文件系统需支持硬链接。Android 依赖 shell 文件权限。剪贴板仅传输 UTF-8 文本，上限 256 KiB，受 Android 系统策略约束。不要在命令行中放敏感内容。
* 仅显式 `droidlink doctor --debug-root` 触发单独的特权探针，在基础检查前即固定设备序列号，断开时不会自动切换设备。基础检查与额外探针分段显示。探针通过设备已有的 su 命令确认实际 UID 为 0，并要求 display 和 input 两组过滤结果均非空，任一失败或超时均报错。普通会话和 IPC 均无此功能。
* DEX 的最低 API 为 29。镜像、输入和剪贴板依赖 Android 非公开接口与 shell 权限，目标是支持相应 API 的较新版本。低版本或 OEM 限制下会返回错误。镜像需要支持给定几何尺寸与帧率的硬件编码器。受保护内容可能空白。Linux 使用命令行或外部消费者，Windows 另有原生渲染窗口。

## 流式文件

文件以最多 256 KiB 一块传输。`--resume` 在目标同一目录保留 `.目标名.droidlink.part`，中断后重复原命令即可续传。双方重新读完现有前缀，按字节偏移核对 SHA-256，允许非整块偏移。前缀不符时停止，保留原部分文件。整文件摘要通过后才发布。上传最后的确认若在断线时丢失，应先检查远端目标是否已经生成。默认不保留未完成的临时文件。

`--progress` 输出校验和传输两个阶段的字节进度。`Ctrl+C` 请求关闭连接，`--cancel-after N` 可在本次新增字节达到阈值后的块边界模拟中断。文件数据和前缀校验没有总时限，启动通道 EOF 后为已发送的摘要或确认留出 750 ms，仍未结束时中断残留转发。其他网络静默且未返回断连时可用 Ctrl+C 退出。重连时保留本次调用的取消阈值，进度回调报错会取消传输并原样抛出异常。CLI 的 payload_MBps 只计本轮新增字节，耗时包含前缀校验。

## 视频和实时统计

`stream` 连续采集到用户中止或重试耗尽。`Ctrl+C` 触发协作退出和本次会话清理。`stream-bench` 每轮默认采集 5 秒，可通过 `--seconds` 指定 1 至 600 秒。两种命令共享编码参数，均只在 CLI 可用。`reconnects` 是本次命令已尝试的累计重连次数，包含设备暂时离线时失败的尝试。重连会重置本轮帧率、时延、缓冲和映射。连续模式提前收到 END 时也会按重连策略处理。

每 250 ms 左右轮询显示列表，输出 added、removed、resized、rotated 事件。目标移除时等待原 ID 重新出现，其他屏变化不重启当前编码器。分辨率或旋转变化后按当前屏比例重新选择编码尺寸，宽高参数是可随方向交换的边界，实际尺寸对齐到偶数。屏幕切换会重置缓冲并等待新的参数集与 IDR。硬件编码器还须支持所选尺寸。

实时行约每秒输出一次，FPS 与 MBps 从本次流启动累计，分位数基于最近 4096 个可用样本。encode 是源帧 PTS 到编码输出出队的估计，transport 是发送至接收完整访问单元，buffer 是宿主收到单元到完成 GOP 处理及发布，end_to_end 截止到宿主发布，未计外部解码和显示。模拟流的 encode 仅是构造测试数据的耗时。每次连接另发五次校时 PING，选最小 RTT 的中点估计宿主与 Android 单调时钟之差。uncertainty_est_us 包含半个校准 RTT、2 微秒舍入和假设 200 ppm 的相对漂移，实际网络不对称和休眠可能超出该估计。负值在容差内按 0 计，不合理 PTS 单独计入 invalid_clock_samples，缺失样本显示 n/a。

## 共享内存

Windows `stream` 和 `stream-bench` 会在每次建立会话时向 stdout 输出 `mapping=Local\DroidLink-...`。用另一进程执行 `droidlink frame-info NAME` 可在会话期间抽查元数据和负载 SHA-256。外部程序使用 OpenFileMappingW 和 MapViewOfFile 只读映射 64 + 33554432 字节，OpenMutexW 打开名称附加 `-Mutex` 的同步对象。只有在 WaitForSingleObject 返回 WAIT_OBJECT_0 时才读取，持锁期间可直接消费字节，结束后 ReleaseMutex。锁废弃或映射重建时必须重新打开。

读者持有数据互斥锁后，按次用 OpenEventW 和 SYNCHRONIZE 权限打开同名加 `-Retired` 的手动复位事件。只有 WaitForSingleObject 零等待返回 WAIT_TIMEOUT、映射头有效且来源仍是当前会话时才可消费。每次检查后立即关闭事件句柄。事件不存在、已触发、检查失败或发布进程已退出时应停止读取并丢弃旧解码状态。宿主正常退出时先发出失效信号，再用最多 100 ms 尝试清空头部。若读者长期持锁，旧字节可能仍在，不能仅凭魔数判定发布者存活。进程突遭强杀时无法保证发出失效信号，读者应同时观察发布进程退出和新的映射名。

| 小端偏移 | 字段 |
| --- | --- |
| 0 | 4 字节 DLFB |
| 4, 8, 12 | u32 版本 2、display_id、最新 seq |
| 16, 20 | u32 flags、payload_len |
| 24, 28 | u32 宽、高 |
| 32 | u64 编码器时间戳，微秒 |
| 40 | u32 codec，0 为 H.264，1 为 HEVC |
| 44, 48 | u32 首个 IDR 的 seq、开头参数集总字节数 |
| 52, 56, 60 | u32 旋转四分之一圈数、源逻辑宽高 |
| 64 | 长度为 payload_len 的码流 |

Android 在 MediaCodec 输出格式变化时读取当前缓冲区可读范围内的 `csd-0`、`csd-1` 及 HEVC 的 `csd-2`，单次合计上限 1 MiB。编码器另外发出的普通配置包、图像包及混合包仍按原顺序发送。Rust 以 NAL 内容判断边界，首个 IDR 前出现重复的相同配置子集时保留已收齐的配置。参数发生冲突或开始新的配置序列时，重新收齐所需参数后才允许发布 IDR。只发送变化部分且不再补齐其他参数的编码器可能持续等待。

flags 的低两位为最新访问单元的关键帧和配置标志。缓冲器检查实际 NAL 单元，H.264 需要 SPS/PPS 和 IDR 类型 5，HEVC 需要 VPS/SPS/PPS 和 IDR 类型 19 或 20。只支持按访问单元分帧的 Annex-B 或四字节长度前缀。共享内存内容统一为 Annex-B。容量 32 MiB，超限后不再追加依赖帧，直到下个 IDR。参数集按常见单编码配置处理，不支持任意多路参数集切换或跨包拼装 NAL。

互斥等待超过 2 ms 时仅跳过这一次发布，计入 shm_skipped。宿主仍缓存所有依赖帧，下次成功加锁时补齐同一 GOP 的全部欠缺字节，或替换为新 GOP。dropped_waiting_idr 记录缺失配置或等待可解码 IDR 时被抑制的帧。读取端每次都能从有效快照开头独立解码。若保留解码状态，仅当映射、首序号及配置保持一致时才可从上次观察到的字节长度继续追加。换代、重新连接或无法确认连续性时丢弃解码状态并从快照开头重放，魔数无效时等待下一次发布。该机制允许跳过旧 GOP，不适合作无损归档。

## Python 与协议

`python/droidlink.py` 仅依赖 Python 标准库。客户端启动本地 IPC 子进程，使用随机端口和随机令牌。每个请求是一组以 NUL 分隔的 UTF-8 字段，令牌在前，半关闭写端表示结束。响应首字段为 OK 或 ERR。IPC 用于控制命令，视频和特权探针仅由 CLI 启动。IPC 保留精确字段值 `--debug-root`，剪贴板内容恰为该字符串时同样会拒绝。

```python
from droidlink import DroidLink

with DroidLink("./target/release/droidlink", display=0) as host:
    print(host.doctor())
    print(host.displays())
    # 获准传输时取消或继续。回调明确返回 False 表示取消。
    def progress(phase, done, total, resumed):
        print(phase, done, total, resumed)
        return True

    # host.pull("/sdcard/Download/demo.bin", "demo.bin", resume=True, progress=progress)
```

带进度回调的文件请求改用双向 IPC，在请求前加 ASCII @ 和大端 u32 长度。每块由服务端发送 PROGRESS 行，客户端 30 秒内回复 + 继续或 - 取消。传输期间不会强制使用 Python 默认 120 秒的单次调用超时。

网络帧头见架构文档。下表中的控制字段均为大端，PCM 采样值为小端。每条新数据流从 seq 0 开始，视频和文件结束帧的序号为下一序号。

| Opcode | 载荷 |
| --- | --- |
| 1 PING, 2 PONG, 3 ACK, 7 END | 空 |
| 4 ERROR | UTF-8 错误，最多 4096 字节 |
| 5 STREAM | 六个 u32，宽、高、fps、bps、秒数、codec。秒数为 0 表示连续采集，1 至 600 表示定时采集 |
| 6 VIDEO | 编码帧或配置，最多 8 MiB |
| 8 TOUCH | u8 action、action_index、pointer_count、保留 0，然后逐指 u8 id、u32 x、u32 y。pts_us 为相对 DOWN 的微秒数 |
| 9 PUSH, 10 PULL | UTF-8 绝对路径 |
| 11 BLOCK, 12 DIGEST | 最多 256 KiB 数据块、32 字节 SHA-256 |
| 13 SET_CLIP, 14 GET_CLIP | 空，随后使用 BLOCK/DIGEST |
| 15 STAMP | 与后续 VIDEO 同序号，载荷为 u64 出队时间，头内 pts_us 为发送时间 |
| 16 DISPLAY | 六个 u32，事件码 1 新增、2 移除、3 改尺寸、4 旋转，源宽高、旋转、编码宽高，事件独立编号 |
| 17 FILE_PUT, 18 FILE_GET | u8 是否续传、u64 上传总长或下载偏移、UTF-8 绝对路径 |
| 19 PREFIX | u64 上传偏移或下载总长、32 字节前缀摘要 |
| 20 PROCEED | 空，前缀一致后允许发送 BLOCK，结束时 DIGEST 覆盖整个文件 |
| 21 LIVE_TOUCH | 空，开启低延迟持久交互触控会话（`TOUCH` 即时注入，`ACK` 按抬起边界返回，`PING`/`PONG` 保活，`END` 关闭） |
| 22 KEY | 两个 u32，Android 键码和修饰键位。每个请求配对按下和抬起 |
| 23 TEXT | 有效 UTF-8，1 至 262144 字节。普通可映射字符通过虚拟键盘，其他文字经校验后粘贴 |
| 24 COPY、25 CLIP_TEXT | 空请求和本次复制产生的 UTF-8 文本，禁止 NUL |
| 26 REJECTED | u32，1 表示文本或剪贴板不可用，2 表示输入被拒绝。连接仍可继续使用 |
| 27 SCROLL | 逻辑位置 x、y 各一个 u32，竖向和横向增量各一个 i32，每格 120 |
| 28 PASTE | UTF-8 文本，先写入设备剪贴板并回读确认，再执行粘贴 |
| 29 VIDEO_CONFIG | 六个 u32，编码、逻辑宽高、旋转四分之一圈数、编码宽高。沿用下一帧序号，不消耗 VIDEO 序列 |
| 30 CANCEL_TOUCH | 空载荷，在旧窗口失去捕获或源屏变化时取消尚未结束的触控 |
| 31 AUDIO | 空载荷，在独立已认证连接上请求系统回放混音 |
| 32 AUDIO_CONFIG | 四个 u32，48000 Hz、2 声道、16 位、每包 480 个立体声采样帧 |
| 33 PCM | 1920 字节，交错小端有符号 16 位左右声道。pts_us 代表首个采样帧 |
| 34 BITRATE | u32，目标 bps。每个视频连接的命令序号从 1 递增 |
| 35 BITRATE_STATUS | 同序号、同显示，u32 为被接受的 bps，0 表示拒绝 |
| 36 SCREEN_POWER | 在 LIVE_TOUCH 会话中发一个字节，0 申请关闭面板，1 释放覆盖 |
| 37 PROFILE | 视频连接内四个大端 u32，宽、高、帧率和码率上限。序号独立，从 1 递增并跳过 0 |
| 38 PROFILE_STATUS | 成功时回显原 16 字节，拒绝时 16 字节全零。同屏同序号，成功后新 VIDEO_CONFIG 先于媒体 |
| 39 ADAPTIVE_AUDIO | 空载荷，在独立音频连接请求自适应批处理，继续使用 32 和 33 返回格式与样本 |
| 40 LAB_AUDIO | 仅绑定私屏的音频连接。大端 u32，0 为 legacy，1 为 adaptive。只允许 shell 混音，返回静音 PCM 与实际时间戳 |
| 41 CLIP_OPEN | 新连接握手，只建立代次，不回传之前的内容 |
| 42 CLIP_POLL、43 CLIP_READ | 只请求新文本或显式读取，空载荷 |
| 44 CLIP_WRITE、45 CLIP_UPDATE | 1 至 262144 字节 UTF-8 纯文本，禁止 NUL |
| 46 CLIP_TRIAL | 显式设备自检，16 字节随机标记。原内容仅留在设备上 |
| 47 REQUEST_IDR | 当前视频连接的同步帧请求，空载荷，独立非零序号 |
| 48 IDR_STATUS | 同显示和序号，四字节大端整数 1 表示已交给编码器，0 表示拒绝。要等收到实际 IDR 和完整参数集才恢复发布 |

剪贴板独立连接使用 `pts_us` 表示代次，握手从 1 开始。写入后回读确认，ACK 推进代次。过期请求、跨连接响应和重复推送均不发布。普通交互与剪贴板通道分别维护序号。

输入请求序号从 1 递增，跳过 0。ACK、拒绝和文本回复均须匹配请求的显示编号与序号。握手和一组手势结束的 ACK 仍用 0。生产宿主与 Agent 必须配套更新。

## 性能面板与链路自检

```powershell
.\droidpane-gui.exe --hud --adaptive-bitrate --bitrate 8000000 --codec h264
.\droidlink.exe abr-check 16 > feedback.csv
```

每个窗口的面板单独开关。FPS、码率、解码与呈现耗时的 P50/P99、累计平均绝对音画时钟差、录制和剪贴板状态来自当前会话已有计数。时间单位为毫秒，暂无采样时显示短横线。关闭后释放独立绘制线程与 GDI 资源。面板不进入 PNG 或码流。

`abr-check` 接受 1 至 64 个周期，输出固定码率和反馈开启时的 CSV。每个周期有 72 组，每组 30 帧。模型在本地 GOP 消费端省略完整访问单元，模拟带宽下降和交替延迟。线上协议仍会严格检查帧头、序号、时间配对和载荷长度。模拟值与真机时延分开解读。

## 免安装交互自检

在 Windows 上可用 `droidlink screenshot frame.png --codec hevc --width 1920 --height 1080` 启动有时限的隐藏单窗截图。也可使用 `droidpane-gui --screenshot frame.png`。PNG 使用实际解码分辨率及方向，拒绝覆盖已有文件。窗口变化、文件操作和编码失败不会触发自动重放。

`droidpane-gui --clipboard-self-test` 使用独立的不可见窗口站。仅在测试手机已解锁、剪贴板为空或只含普通测试文本时运行 `droidlink clipboard-check`。该命令会短暂替换设备剪贴板，结束时仅在仍持有本次标记时回填原项。用户中途修改的内容优先。Android 优先使用 `IClipboard`，仅在对应接口不存在且设备公开了兼容子命令时才尝试 `cmd clipboard`。应用策略与敏感标记会限制可用范围。

`droidlink panel-check manual` 会短暂关闭主屏并主动恢复。`disconnect`、`silent` 和 `interrupt` 分别测试控制连接断开、续期停止和独立控制台中断。只在可用、亮屏的测试手机上执行。系统拒绝时不会模拟电源键。设备掉电或系统服务崩溃时无法保证恢复。

## 原生窗口与性能复现

全幅、不透明、无裁切且大小与后缓冲区相同的 NV12 直连帧会省去重复清屏。每窗在旋转、档位切换和 DPI 重排后按当前尺寸判断。裁切、缩放、黑边和回退路径均保留清屏。不同显示器、窗口尺寸和 GPU 驱动的结果可能不同。请结合 `direct`、`upload`、`bgra` 和 `color_ok` 查看实际路径。[GPU 检查](GPU.md)列出双窗与逐像素复验方法，[断流回归](conformance/offline-reconnect/README.md)说明如何在不接触设备的情况下检查两个编码的重新连接。

可直接使用 `droidpane-gui.exe`，或经 `droidlink.exe gui [options]` 启动。同一台机器使用相同帧数、尺寸和 VSync 设置比较。示例中的基准依赖 PATH 的 FFmpeg 在内存生成压缩流，播放手机画面走原生 MF 时无需 FFmpeg。

```powershell
.\droidpane-gui.exe --ui-self-test
.\droidpane-gui.exe --demo --seconds 2
.\droidpane-gui.exe --hidden --bench --codec h264 --width 1280 --height 720 --decoder mf
.\droidpane-gui.exe --hidden --bench --codec h264 --width 1280 --height 720 --decoder mf --no-dxgi-zero-copy
.\droidpane-gui.exe --shm Local\DroidLink-EXAMPLE
```

`--bench` 默认计时 300 帧，另有 8 帧预热，`--bench-frames N` 可调整。`--hidden` 不激活窗口。隐藏的实时会话还须加 `--live-seconds N`（1 至 600 秒）。SHM 模式只读，名称来自另一个进程的 `mapping=` 输出。编码字节在读锁内复制，DXGI 零拷贝指解码后的 NV12 纹理到视频处理器之间的路径。

### Windows 11 单窗基线数据（0.2.0）

2026-12-27 在同一 Windows 11 x64 主机按 8 种组合各测 3 轮、每轮 300 帧。表中列出各轮 FPS 的中位数，均用隐藏窗口、匹配源尺寸的渲染区域和关闭的 VSync。24 轮全部通过色卡校验，最大通道误差 2。此处为本机吞吐，不能推算手机采集或屏幕刷新速率。计时及真实路径判据见 [GPU.md](GPU.md)。

| 编码 | 尺寸 | DXGI 直连 FPS | CPU 上传 FPS |
| --- | --- | ---: | ---: |
| H.264 | 1280×720 | 711.97 | 351.56 |
| H.264 | 1920×1080 | 398.15 | 170.97 |
| HEVC | 1280×720 | 664.85 | 222.62 |
| HEVC | 1920×1080 | 398.05 | 133.66 |

### 设备验收

先看 [私有显示实验说明](droidlink-android/DISPLAY-LAB.md)。在第一个终端运行 `droidlink display-lab 36 --codec-bars`，以本次 `LAB_READY` 返回的非零显示编号替换第二个终端命令中的 `N`。

```powershell
.\droidpane-gui.exe --display N --hidden --live-seconds 33 --lab-bars --codec hevc --decoder mf --fps 30
```

该检查要求每代实际呈现后核对颜色及内存 PNG，至少四代。只有在 `LAB_LOCAL_INPUT=true keys=1 scroll=1` 时才附加 `--lab-controls`。它向本进程隐藏 HWND 发送方向键和滚轮消息，核对实验 View 的 ACK。`--lab-drop PATH` 会经真实 WM_DROPFILES 和 FilesV2 将指定文件上传到设备 Download 目录，请只选择明确允许上传的测试文件。普通窗口不会自动发测试事件。

固定分辨率和双窗口测试见[双屏并发](droidlink-android/DISPLAY-LAB.md#双屏并发)。校验录像时，可用下面的命令检查容器、轨道、颜色和完整解码。音频轨是否存在取决于 `--audio` 与设备协商结果。

```powershell
ffprobe -v error -show_entries format=duration:stream=codec_name,width,height,color_range,color_space,color_transfer,color_primaries,sample_rate,channels,duration -of json test.mp4
ffmpeg -v error -xerror -i test.mp4 -map 0 -fps_mode:v passthrough -enc_time_base:v 1:1000000 -f null -
```

### 离线中断恢复验证

带 FFmpeg 的 Windows 主机可执行 `droidpane-gui.exe --record-probe sample.mp4 h264 fmp4`。也可改用 `hevc`。该入口只生成 640×360 合成画面和静音 PCM，约 4 秒完成，使用与实时录制相同的异步封装线程。每次指定新的文件名。在一次独立测试中，等到标准错误出现 `fmp4 committed=3` 后仅终止这个离线写入进程。用上面的 ffprobe 和 ffmpeg 命令分别检查正常文件和中断文件。不要通过强停真实设备会话来模拟录像损坏。

## 验收范围

* 运行 `conformance/run.sh` 检查 Rust 与 JVM 双向兼容性，覆盖触控、原有控制、媒体操作码、剪贴板和同步帧请求、截断和损坏输入、空文件和双向 134217901 字节文件。Java 文件回归限制堆为 32 MiB，上传中断后从 524288 字节恢复，下载从 12345 字节恢复。JVM 视频输出还交给 Rust 逐包核验两种编码的 STAMP、VIDEO、END 和换代前后的快照字节。Linux 模拟 ADB 检查主动断开、Python 回调取消、连续和定时模式、提前 END、实时重连数、SIGINT 打断 READY、SIGTERM 期间的转发清理和设备热插拔。
* `droidlink-proto/examples/codec-check.rs` 编译为 `codec-check.exe`，依赖系统 PATH 中带 libopenh264 与 libkvazaar 的 FFmpeg。测试在内存中生成 48 帧视频，分别对 H.264、HEVC 的 Annex-B 重复配置和四字节长度前缀启动配置进行解码。四组各故意丢失 2 帧，抑制后续 15 个依赖帧，对 10 个恢复快照合计 48 帧逐像素比对完整流的解码结果。
* Windows 的 16384 帧合成压力样本处理 1073741836 字节，跳过 20 次发布，独立进程在两次恢复点和最后一个完整 GOP 核对 SHA-256。实时分位数与吞吐受机器负载影响，模拟结果不代表真机编码或 USB 传输性能。
* GNU Windows 目标固定 PE 时间戳为零，同一工具链和目录重链接两次的 CLI 与 codec-check 各自哈希一致。该比较不保证换路径、编译器版本或依赖后逐字节一致。
* 本版本使用私有显示检查真实方向与尺寸变化、双路硬件编码和端到端色卡，无须操作物理主屏。方向键及滚轮发送到设备上未附着的实验 View，不改变前台应用。普通应用焦点和系统剪贴板权限仍依赖设备策略。
