<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Windows 隐藏窗口断流复测

这个可选试验在 Windows GPU 上运行真实的 `droidpane-gui.exe`。每个编码启动一个隐藏窗口，在同一进程、同一窗口内连续恢复六次视频。测试使用模拟的本机 ADB 服务、合成视频和固定的虚拟显示号。无需连接设备，也无需运行系统 ADB。结果覆盖 Windows 解码与呈现、连接监视和控制通道重建。Android 系统服务、USB、设备权限、音频和动态码率需单独验证。

## 准备

- Windows x64 需支持 D3D11、Media Foundation 硬件解码和目标编码的 DXGI 表面。安装 Python 3.9 或更高版本即可运行脚本，无需第三方 Python 包。
- 使用可信的本机 FFmpeg。H.264 需要 `libopenh264` 或 `libx264`，HEVC 需要 `libkvazaar` 或 `libx265`。使用 FFmpeg 的 `testsrc2` 在内存中合成 1280 × 720、30 fps、限幅 BT.709 视频。脚本只读取编码输出，不采集桌面、麦克风或扬声器。
- 准备一个可写的专用运行目录，放入待测的 `droidpane-gui.exe`。从同一份可信构建记录取得该 EXE 和编入它的 `droidlink-agent.jar` 的 SHA-256。两项均为必填的 64 位十六进制值。Windows 运行端只需要 JAR 的摘要。
- 保持 `fixture.py` 和 `mock-adb.cmd` 相邻。从只读视图运行时，建议先缓存两个小文件，避免重复读取脚本超过程序自身的清理超时。

以下 PowerShell 示例从仓库根目录执行。将运行目录和构建记录中的两个摘要分别传入所示环境变量。FFmpeg 在 PATH 上时可省略 `--ffmpeg`。

```powershell
python -B .\conformance\offline-reconnect\fixture.py `
  --bin $env:DROIDPANE_TEST_BIN `
  --gui-sha256 $env:DROIDPANE_GUI_SHA256 `
  --jar-sha256 $env:DROIDPANE_JAR_SHA256 `
  --ffmpeg (Get-Command ffmpeg.exe).Source
if ($LASTEXITCODE -ne 0) { throw "Offline reconnect test failed" }
```

默认依次运行两种编码。可追加 `--codec h264` 或 `--codec hevc` 单独复测。脚本校验 GUI 和模拟命令文件的摘要，确保两个 TCP 监听端点都绑定到 `127.0.0.1` 的临时端口，再向子进程传入固定的模拟序列号、测试端口和模拟命令的绝对路径。模拟命令只返回固定响应，不执行收到的远程命令。每次模拟上传均在内存中计算 JAR 摘要并核对。测试期间不操作其他进程、真实转发或系统设置。

## 断开与验收

每轮至少发送 24 个访问单元并等待一次零拷贝呈现。下列顺序重复两遍。

| CSV 中的模式 | 模拟断开 | 要求 |
| --- | --- | --- |
| `forward` | 只关闭视频流 | 再次拉起视频通道，保留独立控制通道 |
| `launch` | 只关闭启动连接的发送端 | GUI 的监视线程主动结束仍然打开的转发，再恢复视频 |
| `restart` | 同时断开视频、控制及其启动连接 | 两个通道都自动重建 |

两次 `launch` 都要求转发在断开后 3 秒内结束。第二次还保留模拟服务器的发送端，等待同一代视频线程在这 3 秒内实际报告重试。这样可检出 Windows 上已经收到客户端 FIN、但客户端仍在等待数据的情况。日志中的 `watcher_closed_forward_ms` 表示服务端看到转发关闭的时刻，`held_forward_retry_ms` 表示服务端保持写端打开时观察到主机重试的时刻。

每种编码必须观察到七次独立的 MF 解码器初始化、七次 DXGI 零拷贝首帧、六次 200 ms 重试、三次控制会话和十次 JAR 校验。还会检查有效限幅 BT.709 状态、所有已呈现帧均为直接呈现、没有设备移除或未清理会话、窗口正常关闭、进程退出码为零。色彩检查依据解码器报告的有效参数，像素级色块验证见仓库中的私有显示试验。

每种编码按模拟命令的预热耗时选择 18 至 150 秒的运行时限。该预算不改变 GUI 的重连退避或清理超时。进程超时或任一检查失败时，脚本返回非零值。

## 遥测复核

本夹具使用从 0.4.1 起提供的 `--telemetry -` 接口。每个编码分别保留标准输出的 JSON Lines 和标准错误中的呈现日志。测试逐行读取 JSON，检查显示编号、关闭音频、原始档位、帧数与代次单调性。最后一行必须是该窗口唯一的 `closed` 事件，代次为 7，帧数与 `viewer` 报告一致。断流期间可能没有新画面到达，测试不按固定样本数量推断恢复次数。

## 读取结果

运行目录的 `review` 子目录只写入本测试的日志、JSONL 与 CSV。重复运行将更新同名报告。完整试验生成 `offline-reconnect-h264.log`、`offline-reconnect-hevc.log`、`offline-reconnect-h264.jsonl`、`offline-reconnect-hevc.jsonl` 和 `offline-reconnect.csv`。仅测单一编码时，CSV 文件名也带编码后缀。

- `stream_reopened_us` 从断开开始计时，终点为模拟服务收到下一次视频流请求。
- `first_present_observed_us` 的终点为测试程序读到恢复后的首帧呈现日志，包含重试、模拟命令、解码、呈现和读取日志的时间。
- `run_direct_frames` 和 `run_max_gap_us` 是该编码整次运行的直接呈现帧数和最长相邻呈现间隔。每行重复这些值以便核对，统计总帧数时每个编码只计一次。

这些时间受本机调度和命令启动耗时影响，不代表真实 USB 断连时长或 Android 端到端延迟。

## 自适应与关键帧回归

在前面的命令末尾附加 `--feedback`，另可用 `--output DIR` 指定已有的测试输出父目录。程序仍使用相同的六次断流、半关保持与 3 秒清理门槛。第七个视频连接省去初始 IDR，从连续编号的预测帧开始，等待主机明确请求 IDR。模拟对端在请求被接受后发送包含实际参数集和关键帧的访问单元。再为连续画面交替增加 29 ms 链路延迟。在稳定阶段检查降码率和恢复上限。额外负载将运行时长下限设为 26 秒。

结果写入 `review/offline-feedback*.log`、`.csv` 和 `.jsonl`。检查 `idr_request`、`idr_status`、`idr_picture` 与最终码率，不能仅凭状态回复认定画面已恢复。模拟端对码率命令回送确认，预编码素材的码率本身不随命令重新编码。真实编码器反馈须在设备上另行测量。
