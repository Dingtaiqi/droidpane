# DroidLink

面向已授权 Android 设备的 Rust 宿主和 shell 身份 DEX Agent。主机支持 Linux 与 Windows x64。多屏通过独立会话并发，视频输出为编码器原始 H.264 或 HEVC 访问单元。Windows 以命名共享内存公开最新一帧。设计和权限模型见 [ARCHITECTURE.md](ARCHITECTURE.md)。

## 构建和离线复验

CT 104 的工作目录为 `/root/work/pve-projects/droidlink-rs`。使用上级目录的 `serial` 串行执行所有构建和测试。它持有跨仓库文件锁并设置 `CARGO_BUILD_JOBS=2`。仓库 `.cargo/config.toml` 也固定 jobs 与离线模式。使用已缓存的依赖和 Cargo.lock，不依赖联网、Gradle 或 Android Studio。其他机器需预装这些工具和依赖，在单独构建时可移除命令前的 `../serial`。

先构建 Java。脚本使用 JDK 21、Android SDK platform 36 和 build-tools 36.0.0，在 `target/android` 产生 `classes.dex` 和 `droidlink-agent.jar`。Rust 构建需要此 JAR，修改 Java 后必须重新运行脚本。集成测试还需 Python 3。

```bash
../serial ./droidlink-android/build.sh
cargo fmt --all -- --check
../serial cargo test --offline --locked --workspace
../serial cargo clippy --offline --locked --workspace --all-targets -- -D warnings
../serial cargo clippy --offline --locked --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
../serial cargo build --release --offline --locked --workspace
../serial cargo build --release --offline --locked --target x86_64-pc-windows-gnu
../serial target/release/droidlink self-test 1024
```

Windows 仅需 `target/x86_64-pc-windows-gnu/release/droidlink.exe`。不需要将 JAR、源码或缓存拷到 Windows。CLI 使用 `PATH` 中的 adb，或将 `ADB` 环境变量设置为本机 adb 可执行文件全路径。支持本机默认 5037、`ANDROID_ADB_SERVER_PORT` 或 `ADB_SERVER_SOCKET=tcp:127.0.0.1:PORT`。

## 命令

```text
droidlink --help
droidlink self-test 1024
droidlink displays
droidlink doctor
droidlink adb-bench 8
```

`self-test` 完全离线。后面三项只读，不部署 JAR，不调用 su。多设备时在命令前加 `--serial SERIAL`。回显测试通过本机 ADB 服务将 N MiB（1 至 64）从内存送到设备端的 `head -c N_BYTES`，并行读回并比较 SHA-256。计时包含连接与设备命令启动，哈希在计时外计算。有效载荷速率按 N/耗时计算，双向总量计两遍，MB 为十进制。

以下操作会临时部署 JAR，部分会改变设备或宿主状态，只能在获准的测试机执行。默认使用 ADB sync 在内存中完成上传。另可用 `--jar FILE` 选择受信任的本地 JAR 并通过 adb push 部署。每次只使用单个随机文件、单个随机抽象套接字以及动态端口转发。主机以 RAII 尽力清理。突然断电、物理拔线或强制结束程序可能令设备端残留 `/data/local/tmp/dl-<随机值>.jar` 或转发，恢复后应按本会话文件名及端口检查，避免影响其他会话。

```text
droidlink --display 0 stream-bench --seconds 10 --width 720 --height 1280 --fps 60 --bitrate 8000000 --codec h264 --retries 1
droidlink --display 7 stream-bench --seconds 10 --codec hevc
droidlink --display 7 touch 300 400
droidlink swipe 500 900 500 200 350
droidlink pinch 500 600 70 230 300
droidlink multi_touch 300 200 300 150 250 400 300 450 250 300 500 300 600
droidlink push local.bin /sdcard/Download/new.bin
droidlink pull /sdcard/Download/new.bin fresh-copy.bin
droidlink clip-set "Hello"
droidlink clip-get
```

* 显示编号应取自 displays。坐标是目标屏当前逻辑像素，不会随编码分辨率自动映射。多指每四个数字为一条轨迹的起止坐标，最多十指，共同持续 2 至 60000 ms。端点之间约每 8 ms 一次 MOVE。非常短的物理位移仍受 Android 应用触控阈值约束。
* 每个视频会话选择已有的源屏。独立启动多个进程可并行采集，无需共享文件或输入通道。断线可重建会话和映射，允许重试 0 至 3 次。输入及文件操作不会自动重放。遇到错误应核对设备端实际状态再决定是否重试。
* 接收端完成 SHA-256 校验才发布文件，拒绝覆盖已有文件。宿主使用同目录硬链接发布，目标文件系统需支持硬链接。Android 依赖 shell 文件权限。剪贴板仅传输 UTF-8 文本，上限 256 KiB，受 Android 系统策略约束。不要在命令行中放敏感内容。
* 仅显式 `droidlink doctor --debug-root` 触发单独的特权探针，在基础检查前即固定设备序列号，断开时不会自动切换设备。基础检查与额外探针分段显示。探针通过设备已有的 su 命令确认实际 UID 为 0，并要求 display 和 input 两组过滤结果均非空，任一失败或超时均报错。普通会话和 IPC 均无此功能。
* DEX 的最低 API 为 29。镜像、输入和剪贴板依赖 Android 非公开接口与 shell 权限，目标是支持相应 API 的较新版本。低版本或 OEM 限制下会返回错误。镜像需要支持给定几何尺寸与帧率的硬件编码器。受保护内容可能空白。这里没有视频解码或 GUI。

## 共享内存

Windows `stream-bench` 会在 stdout 先输出 `mapping=Local\DroidLink-...`。用另一进程执行 `droidlink frame-info NAME` 可在会话期间抽查元数据和负载 SHA-256。外部程序使用 OpenFileMappingW 和 MapViewOfFile 只读映射 64 + 8388608 字节，OpenMutexW 打开名称附加 `-Mutex` 的同步对象。只有在 WaitForSingleObject 返回 WAIT_OBJECT_0 时才读取，持锁期间可直接消费字节，结束后 ReleaseMutex。锁废弃或映射重建时必须重新打开。

| 小端偏移 | 字段 |
| --- | --- |
| 0 | 4 字节 DLFB |
| 4, 8, 12 | u32 版本 1、display_id、seq |
| 16, 20 | u32 flags、payload_len |
| 24, 28 | u32 宽、高 |
| 32 | u64 编码器时间戳，微秒 |
| 40 | u32 codec，0 为 H.264，1 为 HEVC |
| 44..64 | 保留 |
| 64 | 长度为 payload_len 的码流 |

flags 的低两位分别表示关键帧和编解码配置。发布器持锁复制一次，外部读取可零拷贝。单槽只保留最近的访问单元，互斥等待超过 2 ms 会跳过该次发布并计入 shm_skipped。慢读者可能错过配置、关键帧或其他帧，不能以这个单槽作为无损录制队列。

## Python 与协议

`python/droidlink.py` 仅依赖 Python 标准库。客户端启动本地 IPC 子进程，使用随机端口和随机令牌。每个请求是一组以 NUL 分隔的 UTF-8 字段，令牌在前，半关闭写端表示结束。响应首字段为 OK 或 ERR。IPC 用于控制命令，视频和特权探针仅由 CLI 启动。IPC 保留精确字段值 `--debug-root`，剪贴板内容恰为该字符串时同样会拒绝。

```python
from droidlink import DroidLink

with DroidLink("./target/release/droidlink", display=0) as host:
    print(host.doctor())
    print(host.displays())
```

网络帧头见架构文档。下表中所有多字节数值均为大端。每条新数据流从 seq 0 开始，视频和文件结束帧的序号为下一序号。

| Opcode | 载荷 |
| --- | --- |
| 1 PING, 2 PONG, 3 ACK, 7 END | 空 |
| 4 ERROR | UTF-8 错误，最多 4096 字节 |
| 5 STREAM | 六个 u32，宽、高、fps、bps、秒数、codec |
| 6 VIDEO | 编码帧或配置，最多 8 MiB |
| 8 TOUCH | u8 action、action_index、pointer_count、保留 0，然后逐指 u8 id、u32 x、u32 y。pts_us 为相对 DOWN 的微秒数 |
| 9 PUSH, 10 PULL | UTF-8 绝对路径 |
| 11 BLOCK, 12 DIGEST | 最多 256 KiB 数据块、32 字节 SHA-256 |
| 13 SET_CLIP, 14 GET_CLIP | 空，随后使用 BLOCK/DIGEST |

## 验收边界

Rust 测试包含协议黄金字节、分片读取、坏长度、状态机、插值、块损坏、参数边界、TCP 回环，以及在 Linux 上由模拟 ADB 服务驱动的 Python IPC 、11 次普通会话清理、重连、拒绝覆盖和拒绝损坏文件。JVM 测试覆盖 Java 帧编码、文件摘要、触控状态以及用模拟命令验证探针实际 UID、空结果和管道错误。模拟 ADB 另验证默认设备变更、原设备断开、无效探针报告及失败清理。构建脚本用 dexdump 检查入口类。

修订前基线（`dce10f2`）的 Windows `self-test 1024` 实测 1024 个模拟视频帧及 1 个配置包，共 67,174,400 字节。单次样本为 1,988.385 MB/s，PING 往返 132 µs，映射跳过 0 次，独立读取进程 SHA 校验通过。TCP 文件回显为 333.994 MB/s。模拟负载没有编码成本。真实设备的只读显示枚举与诊断通过，8 MiB ADB 回显耗时 1.111968 秒，有效载荷 7.544 MB/s，双向合计 15.088 MB/s。真实设备没有部署 Agent，实际硬编、触控注入、文件、剪贴板和提权探针均未实测。
