# DroidPane 0.4.1 Android 独立显示验证

使用已授权设备和同一版本的主机、Agent。普通 Agent 和实验入口均要求 shell UID 2000。实验入口运行于 Android 12 及以上，独立虚拟显示的 `setRotation` 需要 Android 16 及以上。实验不安装 APK，不启动 Activity，不设置常亮、唤醒、解锁或主屏旋转。

## 启动与识别

1. 在第一个终端运行 `droidlink --serial SERIAL display-lab 36 --codec-bars`。时长允许 4 至 52 秒。此命令会在所选设备上临时部署 JAR。
2. 等待当前进程的 `LAB_READY`。核对 `display=N` 大于 0、`source=codec-bars` 和本次随机名称 `DroidPaneLab-dl-<32 个小写十六进制字符>-codec`。同一时刻可能有多个虚拟显示，不能用列表顺序猜测 ID。
3. 保持第一个进程运行。在另一个终端将 `N` 替换为本轮 ID。例如 `droidlink --serial SERIAL --display N stream-bench --seconds 29 --width 540 --height 960 --fps 30 --codec h264 --retries 0`。如使用 Windows GUI，须同样指定序列号和本次 ID。在实验结束前停止采集。
4. 仅当本次 `LAB_READY` 同时报告 `LAB_LOCAL_INPUT=true keys=1 scroll=1` 时，可由 GUI 发送无修饰的方向键和滚轮。不要向实验屏发送系统快捷键、触控、文字、复制或粘贴。独立的 `clip-get` 和 `clip-set` 操作设备剪贴板，不能用于实验。
5. 等待 `LAB_RESULT`。正常结束时实验会关闭监听、释放显示和图像接收器，退出钩子只删除与自身 CLASSPATH 完全相同的随机 JAR。异常断电、强杀或断连时，仍需由主机核对本次 JAR 和转发是否清理。

## 双屏并发

在两个终端分别启动 `droidlink display-lab 24 --codec-bars 1920x1080`。固定尺寸模式接受 1280×720、1920×1080 及对应竖屏，不改变方向。取两条 `LAB_READY` 中经核验的正整数 ID，替换下例中的 `A,B`。

```powershell
.\droidpane-gui.exe --displays A,B --hidden --live-seconds 16 --lab-bars --lab-fixed --width 1920 --height 1080 --codec hevc --decoder mf --lab-close-first 9
```

先检查同一设备、管理器和各窗视频路径，再检查 `after_first_close` 与两个 `LAB_RESULT`。`--lab-close-first` 只向本进程的第一个隐藏窗口发送 WM_CLOSE。第二窗必须在第一窗清理完毕后仍有成功呈现的帧。固定模式每个窗口核对一次色卡和内存 PNG。方向变更回归仍用原来的四代模式。

`--lab-abr` 在第 2 至第 4 秒刻意降低第一个实验窗口的消费频率，以验证真实邮箱积压时的调码与恢复。只在固定的隐藏私屏会话中使用，至少运行 10 秒。确认 `abr` 与 `bitrate_ack` 行里有连续下调和后续恢复。测量正常渲染性能时应移除此选项。

## 隔离音频、分片录制和动态档位

以下命令均需替换为两个刚启动的独立私屏编号，并为每次实验使用新输出文件。音频只允许绑定第一个私屏名称的实验通道。设备端在读取后清零，宿主静音，保留真实的采样和传输时钟。实验路径在已具有 UID 0 的开发版 adbd 上会显式降至 2000，降权失败即退出。不要改变 adbd 模式。

双 1080p 显示各运行 22 秒，分别以 legacy 和 adaptive 运行以下命令。主动积压对照移除 `--record-dir`、`--record-format` 和 `--lab-close-first`，改为 14 秒并加 `--lab-abr`。

```powershell
.\droidpane-gui.exe --serial SERIAL --displays A,B --hidden --live-seconds 15 --lab-bars --lab-fixed --width 1920 --height 1080 --codec hevc --decoder mf --fps 60 --mute --audio-mode adaptive --record-dir takes --record-format fmp4 --lab-close-first 9 --telemetry adaptive.jsonl
```

另开两块固定 1280×720 试验屏各 23 秒。以下命令只向首个隐藏 HWND 发送自身处理的 Alt+1、Alt+R、Alt+2、Alt+3、Alt+R。第一窗应出现四代视频，第二窗保持初始配置。

```powershell
.\droidpane-gui.exe --serial SERIAL --displays A,B --hidden --live-seconds 16 --lab-bars --lab-fixed --width 1280 --height 720 --codec h264 --decoder mf --fps 60 --mute --audio-mode adaptive --record-dir switch --record-format fmp4 --lab-switch --lab-close-first 12 --telemetry -
```

## 结果含义

| 标记 | 可以判断的事实 |
| --- | --- |
| `LAB_READY` | 系统创建了 shell 所有且非默认的私有 OWN_CONTENT_ONLY 显示，已取得初始 DisplayInfo。 |
| `LAB_REQUEST` | 到达四分之一、二分之一或四分之三时刻，开始请求旋转 90°、复原或调整到 432×768。 |
| `LAB_STATE` | Android 的真实 DisplayInfo 已改变。旋转值采用 Surface 的 0、1、2、3 编号。旧系统若仅能改尺寸，会记录 `LAB_LIMIT capability=rotation`，不能将宽高互换视为旋转成功。 |
| `LAB_CODEC` | 编码器实际名称、硬件属性及输出格式中报告的宽高、色彩标准、范围和传递特性。缺失键记录为 -1。BT.709、有限范围和 SDR 对应 1、2、3。像素准确度仍需在解码和渲染后采样。 |
| `LAB_RESULT` | 实验进程退出状态、独立 ImageReader 的帧数与匹配次数，以及本地 View 收到的按键和滚轮计数。编码帧、解码帧、显示帧另看主机数据。 |

`--codec-bars` 在硬件 MediaCodec 的输入 Surface 上使用 EGL 绘制等宽黑、白、红、绿、蓝和 RGB 128 中灰，只有顶边标记随时间移动。颜色采样点位于画面半高和各列中心。显示 ID、尺寸和旋转来自实际虚拟显示。传输和解码使用普通视频通道。此模式不镜像设备画面，`verified` 也不衡量编码色差。普通视频会话若要匹配该测试源，必须同时通过名称、私有标志、UID、显示 ID 和活跃同名本地服务验证。验证失败会停止，不会改投主屏。

本地输入验证会在常规控制通道解析真实 Android KeyEvent 和 MotionEvent。两个同 UID 的进程只交换白名单中的数值字段，实验 UI 线程重建事件，校验显示 ID 后交给未附着窗口的 View。接收端确认后才返回 ACK。此项能验证方向键和滚轮的转换及消费，无法证明系统 InputManager 注入、应用焦点或剪贴板权限。

省略 `--codec-bars` 会申请私有演示窗口。此路径仅在独立接收器确实检出六色条后报告就绪。某些系统因 shell 进程未注册为应用而拒绝窗口会话，并报告 `LAB_ERROR step=add_view ... reason=unknown_pid_uid`。此时实验退出，不能将编码器测试结果计作窗口镜像成功。
