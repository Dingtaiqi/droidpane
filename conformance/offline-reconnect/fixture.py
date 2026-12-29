# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline Windows GUI recovery and telemetry test. Never talks to system adb or a device."""
import argparse
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import re
import select
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import threading
import time

MOCK_SHA = "c2c2420cf15f4e936c5fbb9c822dffabc56f068c5bfb4b06aa7cbb5aad278a94"
MOCK = Path(__file__).absolute().with_name("mock-adb.cmd")
HIDDEN = 0x08000000
HEADER = struct.Struct(">4sBBHIIQI")
DISPLAY = 17
CUTS = ["forward", "launch", "restart"] * 2
WIDTH, HEIGHT, FPS = 1280, 720, 30
COUNT = 24
MIN_SECONDS = 18


def require(value, text):
    if not value:
        raise ValueError(text)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sha256_argument(value):
    if not re.fullmatch("[0-9a-fA-F]{64}", value):
        raise argparse.ArgumentTypeError("expected a 64-digit hexadecimal SHA-256")
    return value.lower()


def mock_digest(raw):
    # Git may check out the batch file using CRLF. No other changes are accepted.
    return hashlib.sha256(raw.replace(b"\r\n", b"\n")).hexdigest()


def ffmpeg_path(value):
    found = value or shutil.which("ffmpeg.exe")
    require(found, "provide --ffmpeg or install an FFmpeg Windows build on PATH")
    path = Path(found).absolute()
    require(path.is_file() and path.name.lower() == "ffmpeg.exe", "expected ffmpeg.exe")
    return path


def synth(codec, ffmpeg, root):
    names = ["libopenh264", "libx264"] if codec == "h264" else ["libkvazaar", "libx265"]
    errors = []
    for encoder in names:
        opts = []
        if encoder == "libkvazaar":
            opts = ["-kvazaar-params", "preset=ultrafast,period=30,gop=0,open-gop=0,threads=2,owf=0,vps-period=1"]
        if encoder in ("libx264", "libx265"):
            opts = ["-preset", "ultrafast", "-tune", "zerolatency"]
        meta = codec + "_metadata=aud=insert:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0"
        cmd = [str(ffmpeg), "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi",
               "-i", f"testsrc2=s={WIDTH}x{HEIGHT}:r={FPS}", "-frames:v", str(COUNT),
               "-pix_fmt", "yuv420p", "-c:v", encoder, "-g", "30", "-bf", "0",
               "-threads", "2", "-b:v", "8M", *opts, "-bsf:v", meta, "-f", codec, "pipe:1"]
        env = dict(os.environ)
        env.pop("FFREPORT", None)
        out = subprocess.run(cmd, capture_output=True, stdin=subprocess.DEVNULL, env=env, cwd=root,
                             timeout=30, creationflags=HIDDEN)
        data = out.stdout
        starts = []
        for m in re.finditer(rb"\x00\x00\x00?\x01(.)", data, re.S):
            b = m.group(1)[0]
            if ((b & 31) == 9 if codec == "h264" else ((b >> 1) & 63) == 35):
                starts.append(m.start() if starts else 0)
        if out.returncode == 0 and len(starts) == COUNT:
            return [data[a:b] for a, b in zip(starts, starts[1:] + [len(data)])], encoder
        errors.append(f"{encoder} count={len(starts)} " + out.stderr[:250].decode("utf8", "replace"))
    raise RuntimeError(" | ".join(errors))


def read(sock, size):
    data = bytearray()
    while len(data) < size:
        buf = sock.recv(size - len(data))
        if not buf:
            raise EOFError
        data.extend(buf)
    return bytes(data)


def frame(sock):
    magic, v, k, flags, d, seq, pts, n = HEADER.unpack(read(sock, HEADER.size))
    require((magic, v, flags) == (b'DLNK', 1, 0) and n <= 128, "bad DLNK header")
    return k, d, seq, read(sock, n)


def send(sock, kind, display=0, seq=0, us=0, data=b"", flags=0):
    sock.sendall(HEADER.pack(b"DLNK", 1, kind, flags, display, seq, us, len(data)) + data)


def close_port(sock):
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass


def micros():
    return time.perf_counter_ns() // 1000


class State:
    def __init__(self, codec, aus, jar_sha256):
        self.jar_sha256 = jar_sha256
        self.codec, self.aus = codec, aus
        self.start = micros()
        self.limit = MIN_SECONDS
        self.feedback = False
        self.rates = []
        self.refresh = []
        self.lock = threading.RLock()
        self.retry = threading.Condition(self.lock)
        self.retried = {}
        self.launches = {}
        self.control = {}
        self.videos = []
        self.cuts = []
        self.presented = {}
        self.checks = 0
        self.controls = 0
        self.reaped = 0
        self.pings = 0
        self.errors = []
        self.stop = threading.Event()
        self.trace = []

    def log(self, line):
        now = micros()
        with self.lock:
            self.trace.append(f"{(now-self.start)/1e6:.6f} {line}")
            m = re.search(r"present_generation=(\d+) path=dxgi-zero-copy", line)
            if m:
                self.presented[int(m[1])] = now
            m = re.search(r"video retry=(\d+) delay_ms=", line)
            if m:
                self.retried[int(m[1])] = now
                self.retry.notify_all()

    def error(self, message):
        with self.lock:
            self.errors.append(message)
            self.log("ERROR " + message)


class Base(socketserver.BaseRequestHandler):
    def handle(self):
        self.state = self.server.state
        try:
            self.request.settimeout(self.state.limit + 30)
            self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.session(self.request, self.state)
        except (EOFError, ConnectionError):
            pass
        except OSError as e:
            if not self.state.stop.is_set() and getattr(e, "winerror", 0) not in (10038, 10053, 10054, 10058):
                self.state.error(f"{type(self).__name__} {e}")
        except Exception as e:
            self.state.error(f"{type(self).__name__} {type(e).__name__} {e}")


class Smart(Base):
    def session(self, sock, state):
        for i in range(2):
            cmd = read(sock, int(read(sock, 4), 16))
            if i == 0:
                require(cmd == b'host:transport:PANE_OFFLINE', "unexpected serial")
            sock.sendall(b"OKAY")
        if cmd == b"sync:":
            require(read(sock, 4) == b"SEND", "expected SEND")
            n = int.from_bytes(read(sock, 4), "little")
            require(n < 128 and re.fullmatch(rb"/data/local/tmp/dl-[a-f0-9]{32}\.jar,33024", read(sock, n)), "unexpected SEND target")
            received = hashlib.sha256()
            while True:
                op = read(sock, 4)
                n = int.from_bytes(read(sock, 4), "little")
                if op == b"DONE":
                    break
                require(op == b"DATA" and 0 < n <= 65536, "bad DATA")
                received.update(read(sock, n))
            require(received.hexdigest() == state.jar_sha256, "embedded JAR mismatch")
            with state.lock:
                state.checks += 1
            sock.sendall(b"OKAY" + bytes(4))
            return
        require(re.fullmatch(rb"exec:CLASSPATH=/data/local/tmp/(dl-[a-f0-9]{32})\.jar app_process / link\.Agent \1", cmd), "unexpected smart service")
        tag = read(sock, 32)
        with state.lock:
            state.launches[tag] = sock
        try:
            sock.sendall(b"READY\n")
            require(sock.recv(1) == b"", "unexpected agent data")
        finally:
            with state.lock:
                state.launches.pop(tag, None)


class Feedback:
    """A bounded responder only for the isolated feedback regression."""
    def __init__(self, state, sock, generation):
        self.state, self.sock, self.generation = state, sock, generation
        self.next = {1: 1, 34: 1, 47: 1}
        self.sync = False

    def pump(self, deadline):
        while not self.state.stop.is_set():
            delay = max(0, deadline - time.perf_counter())
            if not select.select([self.sock], [], [], delay)[0]:
                return
            k, display, seq, data = frame(self.sock)
            require(k in self.next and display == DISPLAY and seq == self.next[k],
                    "bad per-stream feedback command or sequence")
            self.next[k] += 1
            if k == 1:
                require(not data, "unexpected probe payload")
                send(self.sock, 2, DISPLAY, seq, micros())
            elif k == 34:
                require(len(data) == 4, "bad bitrate payload")
                rate, = struct.unpack(">I", data)
                require(1_600_000 <= rate <= 8_000_000, "bitrate outside source bounds")
                self.state.rates.append((self.generation, rate))
                self.state.log(f"fixture_rate generation={self.generation} seq={seq} bps={rate}")
                send(self.sock, 35, DISPLAY, seq, micros(), data)
            else:
                require(not data, "unexpected sync request payload")
                self.state.refresh.append((self.generation, seq))
                self.state.log(f"fixture_idr generation={self.generation} seq={seq}")
                self.sync = True
                send(self.sock, 48, DISPLAY, seq, micros(), struct.pack(">I", 1))


class Forward(Base):
    def session(self, sock, state):
        tag = read(sock, 32)
        with state.lock:
            launch = state.launches.get(tag)
        require(launch is not None, "unpaired forward")
        require(frame(sock) == (1, 0, 0, b""), "missing ping")
        send(sock, 2)
        msg = frame(sock)
        if msg == (21, DISPLAY, 0, b""):
            with state.lock:
                state.controls += 1
                state.control[sock] = launch
                state.log(f"control_connected={state.controls}")
            try:
                send(sock, 3, DISPLAY)
                while not state.stop.is_set():
                    k, d, seq, data = frame(sock)
                    if (k, d, seq, data) == (1, 0, 0, b""):
                        send(sock, 2)
                        with state.lock:
                            state.pings += 1
                    elif (k, d, data) == (30, DISPLAY, b""):
                        send(sock, 3, DISPLAY, seq)
                    elif k == 7:
                        return
                    else:
                        raise ValueError(f"unexpected control opcode {k}")
            finally:
                with state.lock:
                    state.control.pop(sock, None)
            return
        for index in range(1, 6):
            require(msg == (1, 0, index, b""), "unexpected clock request")
            send(sock, 2, seq=index, us=micros())
            msg = frame(sock)
        cid = int(state.codec == "hevc")
        expected = struct.pack(">6I", WIDTH, HEIGHT, FPS, 8000000, 0, cid)
        require(msg == (5, DISPLAY, 0, expected), "unexpected STREAM")
        with state.lock:
            state.videos.append(micros())
            number = len(state.videos)
            state.log(f"video_connected={number}")
        require(number <= len(CUTS) + 1, "excess reconnects")
        body = (WIDTH, HEIGHT, 0, WIDTH, HEIGHT)
        send(sock, 16, DISPLAY, data=struct.pack(">6I", 1, *body))
        send(sock, 29, DISPLAY, data=struct.pack(">6I", cid, *body))
        seq = 0
        start = time.perf_counter()
        control_link = Feedback(state, sock, number) if state.feedback else None
        stressed = state.feedback and number == len(CUTS)+1
        # Withhold the initial key picture from the last generation only.
        # Its very first wire frame is still sequence 0. Reject recovery by
        # the next periodic IDR if no host request was actually observed.
        i = 1 if stressed else 0
        waiting = stressed
        while not state.stop.is_set():
            due = start + seq/FPS
            if control_link is not None:
                delay = .029 if stressed and seq % 2 and 8 <= seq < 98 else 0
                control_link.pump(due + delay)
                if control_link.sync:
                    i = 0
                    control_link.sync = False
                    waiting = False
                require(not waiting or seq < 18, "host did not request an early IDR")
                t = round(due*1e6)
            else:
                t = micros()
            send(sock, 15, DISPLAY, seq, t, struct.pack(">Q", t-100))
            send(sock, 6, DISPLAY, seq, t-500, state.aus[i], int(i == 0))
            i = (i + 1) % len(state.aus)
            seq += 1
            if control_link is None:
                state.stop.wait(max(0, start + seq/FPS - time.perf_counter()))
            else:
                control_link.pump(start + seq/FPS)
            if number <= len(CUTS) and seq >= COUNT and number in state.presented:
                break
        if state.stop.is_set() or number > len(CUTS):
            return
        mode = CUTS[number - 1]
        with state.lock:
            state.cuts.append(micros())
            state.log(f"cut={number} target={mode} after_aus={seq}")
            control = list(state.control.items())
        if mode == "launch":
            # Force only launch EOF. The watcher must release the independent forward.
            launch.shutdown(socket.SHUT_WR)
            cut = state.cuts[number - 1]
            deadline = cut + 3_000_000
            sock.settimeout(max(0, deadline - micros()) / 1e6)
            try:
                require(sock.recv(1) == b"", "forward still active after launch EOF")
            except ConnectionError:
                pass
            closed = micros()
            require(closed <= deadline, "forward closure exceeded three seconds")
            with state.retry:
                state.log(f"watcher_closed_forward_ms={(closed-cut)/1000:.2f}")
                if "launch" in CUTS[:number - 1]:
                    # On this pass, withhold the reciprocal FIN. Returning from
                    # session() would close the socket and could wake a stranded
                    # Windows recv even if the viewer never cancelled it.
                    state.retry.wait_for(lambda: number in state.retried,
                                         max(0, deadline - micros()) / 1e6)
                    retry = state.retried.get(number)
                    require(retry is not None and cut <= retry <= deadline,
                            "viewer failed to retry while the forward remained open")
                    state.log(f"held_forward_retry_ms={(retry-cut)/1000:.2f} cut={number}")
                state.reaped += 1
        elif mode == "restart":
            require(control, "missing control session before restart")
            for c, owner in control:
                close_port(c)
                close_port(owner)
            close_port(sock)
            close_port(launch)
        else:
            sock.shutdown(socket.SHUT_WR)


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def __init__(self, handler, state):
        self.state = state
        super().__init__(("127.0.0.1", 0), handler)
        self.port = self.server_address[1]
        require(self.port != 5037, "refusing standard ADB port")
        threading.Thread(target=self.serve_forever, args=(.05,), daemon=True).start()

    def __exit__(self, *args):
        self.shutdown()
        self.server_close()


def check(state, result):
    raw = "\n".join(state.trace)
    ids = list(range(1, 2 + len(CUTS)))
    decoder_ids = re.findall(r"decoder_generation=(\d+) decoder=mf-" + state.codec +
                             " codec=" + state.codec + " coded=1280x720", raw)
    retry_ids = re.findall(r"video retry=(\d+) delay_ms=200\b", raw)
    viewer = re.search(r"viewer frames=(\d+) generations=(\d+) .*direct=(\d+) upload=0 bgra=0 .*path=dxgi-zero-copy .*display=17 max_gap_us=(\d+)", raw)
    def test(ok, msg):
        if not ok:
            state.error(msg)
    test(result == 0, f"GUI exit {result}")
    if state.feedback:
        last = len(CUTS)+1
        rates = [x for generation, x in state.rates if generation == last]
        requests = [x for generation, x in state.refresh if generation == last]
        test(bool(requests) and requests[0] == 1 and "reason=references" in raw,
             "missing reference recovery request")
        test(len(rates) >= 2 and min(rates) < 8_000_000 and rates[-1] == 8_000_000,
             "missing bitrate backoff or recovery")
        test(raw.count("idr_picture display=17") >= 1 and "complete=true" in raw,
             "sync acknowledged but no decodable IDR")
        test("idr_timeout" not in raw and "feedback timeout" not in raw, "feedback timeout")
        state.log(f"feedback_summary final_rates={rates} idr_commands={len(requests)}")
    test(len(state.cuts) == len(CUTS), "missing cut")
    test(len(state.videos) == len(ids), "unexpected session count")
    test(list(map(int, decoder_ids)) == ids, "missing MF decoder generation")
    test(list(state.presented) == ids, "missing zero-copy presents")
    colors = [line for line in state.trace if "mf_color coded=" in line]
    test(len(colors) >= len(ids) and all("effective_bt709=true effective_full=false" in line
                                       for line in colors), "expected limited-range BT.709")
    test(all(state.presented.get(i + 1, 0) < when < state.presented.get(i + 2, 0)
             for i, when in enumerate(state.cuts)), "cut did not separate two presentations")
    test(list(map(int, retry_ids)) == ids[:-1], "unexpected retry delays")
    test(state.reaped == CUTS.count("launch"), "watcher did not release data sockets")
    test(state.controls == 1 + CUTS.count("restart") and state.pings > 0, "control recovery failed")
    test(state.checks == state.controls + len(state.videos), "agent checks mismatch")
    test(not state.launches and not state.control, "dangling sessions")
    test("gpu_pool windows=1 devices=1 managers=1 driver=d3d11-hw multithread=true" in raw, "GPU unavailable")
    test("window_closed display=17 ok=true" in raw, "unclean window close")
    test(not any(x in raw for x in ["cleanup pending", "panicked", "worker stopped unexpectedly"]), "unexpected exit")
    frames, gap = 0, 0
    if viewer:
        frames, generations, direct, gap = map(int, viewer.groups())
        test(frames == direct and frames >= 6 * len(ids), "insufficient hardware frames")
        test(generations == len(ids), "incorrect generation total")
        test(f"pane display=17 frames={frames} overlapping=0 after_first_close=0 device_removed=false" in raw, "device status")
    else:
        state.error("missing all-direct viewer stats")
    return frames, gap


def check_telemetry(path, frames):
    """Check the live writer independently of the diagnostics on stderr."""
    records = [json.loads(line) for line in path.read_text(encoding="utf8").splitlines()]
    require(len(records) >= 2, "missing periodic telemetry")
    require(any(row["event"] == "sample" for row in records), "missing live sample")
    require([row["event"] for row in records].count("closed") == 1, "expected one close event")
    for row in records:
        require(row["schema"] == 1 and row["display"] == DISPLAY, "incorrect telemetry stream")
        require(row["audio_mode"] == "off" and row["audio"] is None, "unexpected audio session")
        require(row["profile"] == 3 and row["rejected_profile"] == 0, "unexpected profile change")
    for a, b in zip(records, records[1:]):
        for field in ("elapsed_ms", "frames", "generation"):
            require(a[field] <= b[field], f"telemetry regressed for {field}")
    last = records[-1]
    require(last["event"] == "closed" and last["recording"] == "idle", "unclean final event")
    require(last["frames"] == frames and last["generation"] == len(CUTS) + 1,
            "final telemetry disagrees with presented frames or generation")
    return len(records)


def calibrate(root, env, state):
    # Warm the read-only mock on the same view. Time command startup and
    # lookup separately from the first rendered picture following each cut.
    cmd = str(Path(os.environ["SystemRoot"]) / "System32" / "cmd.exe")
    samples = []
    for args, expected in [
        (["get-serialno"], b"PANE_OFFLINE"),
        (["forward", "--list"], b""),
        (["shell", "chmod"], b""),
    ]:
        before = micros()
        proc = subprocess.run([cmd, "/d", "/c", str(MOCK), "-s", "PANE_OFFLINE", *args],
                              stdin=subprocess.DEVNULL, capture_output=True, env=env,
                              cwd=root, creationflags=HIDDEN, timeout=10)
        require(proc.returncode == 0 and proc.stdout.strip() == expected, "offline command warmup failed")
        samples.append(micros() - before)
    # 7 initial commands + 6 video and 2 control reconnects x 5 commands.
    # Reserve 60 command slots plus playout, watcher grace, backoff and drain.
    # Neither the GUI's per-command timeout nor any pass criteria are changed.
    state.limit = max(MIN_SECONDS, min(150, math.ceil(15 + 60 * max(samples) / 1e6)))
    state.log(f"mock_warmup_us={','.join(map(str, samples))} live_seconds={state.limit}")


def run(args, codec, rows):
    root = args.bin
    aus, encoder = synth(codec, args.ffmpeg, root)
    state = State(codec, aus, args.jar_sha256)
    state.feedback = args.feedback
    prefix = "offline-feedback" if args.feedback else "offline-reconnect"
    state.log(f"fixture=loopback-only display=17 hidden=true audio=false codec={codec} encoder={encoder} source=testsrc2/1280x720/30/bt709")
    state.log(f"gui_sha256={args.gui_sha256} mock_lf_sha256={MOCK_SHA} embedded_jar_expected={args.jar_sha256}")
    with Server(Smart, state) as adb, Server(Forward, state) as video:
        # Never resolve a system adb. Use both the batch stub and dedicated
        # loopback service, overriding all existing host/client preferences.
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("ADB", "ANDROID_"))}
        env.update(ADB=str(MOCK), ADB_SERVER_SOCKET=f"tcp:127.0.0.1:{adb.port}",
                   ANDROID_ADB_SERVER_ADDRESS="127.0.0.1", ANDROID_ADB_SERVER_PORT=str(adb.port),
                   ANDROID_SERIAL="PANE_OFFLINE", DP_FIXTURE_PORT=str(video.port),
                   PATH=str(Path(os.environ["SystemRoot"]) / "System32"))
        calibrate(root, env, state)
        if args.feedback:
            state.limit = max(26, state.limit)
            state.log(f"feedback_test seconds={state.limit} missing_key=true alternating_delay_ms=29")
        telemetry = report_path(args.output, f"{prefix}-{codec}.jsonl")
        gui = [str(root / "droidpane-gui.exe"), "--hidden", "--adaptive-bitrate" if args.feedback else "--no-abr", "--no-audio",
                "--bitrate", "8000000", "--telemetry", "-",
                "--serial", "PANE_OFFLINE", "--display", str(DISPLAY), "--fps", str(FPS),
                "--width", str(WIDTH), "--height", str(HEIGHT), "--decoder", "mf",
                "--codec", codec, "--live-seconds", str(state.limit)]
        info = subprocess.STARTUPINFO()
        info.dwFlags = subprocess.STARTF_USESHOWWINDOW
        info.wShowWindow = subprocess.SW_HIDE
        with telemetry.open("wb") as output, subprocess.Popen(
            gui, env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=output,
            stderr=subprocess.PIPE, creationflags=HIDDEN, startupinfo=info
        ) as proc:
            def capture():
                for buf in proc.stderr:
                    line = buf.decode("utf8", "replace").rstrip()
                    state.log(re.sub(r"dl-[0-9a-f]{32}", "dl-<fixture>", line))
            reader = threading.Thread(target=capture, daemon=True)
            reader.start()
            try:
                proc.wait(timeout=state.limit + 35)
            except subprocess.TimeoutExpired:
                state.error("timeout waiting for GUI")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                reader.join(2)
                state.stop.set()
            result = proc.returncode
    frames, gap = check(state, result)
    try:
        count = check_telemetry(telemetry, frames)
        state.log(f"telemetry_records={count} final_generation={len(CUTS)+1} closed=true")
    except (KeyError, OSError, TypeError, ValueError) as error:
        state.error(f"invalid telemetry: {error}")
    ok = not state.errors
    durations = []
    for i, cut in enumerate(state.cuts):
        if len(state.videos) > i+1 and i+2 in state.presented:
            restore = state.presented[i+2] - cut
            durations.append(restore)
            rows.writerow([codec, i+1, CUTS[i], i+2, state.videos[i+1]-cut, restore,
                           frames, gap, result, "PASS" if ok else "FAIL"])
    msg = (f"{'PASS' if ok else 'FAIL'} codec={codec} forced_cuts={len(state.cuts)} "
           f"recovered={len(durations)} presented_generations={len(state.presented)} frames={frames} "
           f"max_gap_us={gap} max_recovery_us={max(durations,default=0)} controls={state.controls} "
           f"control_pongs={state.pings} watcher_cleanups={state.reaped} jars_checked={state.checks} "
           f"exit={result} errors={len(state.errors)}")
    state.log(msg)
    report_path(args.output, f"{prefix}-{codec}.log").write_text("\n".join(state.trace)+"\n", encoding="utf8")
    print(msg, flush=True)
    if not ok:
        print("\n".join(state.trace[-32:]), flush=True)
    return ok


def report_path(root, filename):
    review = root / "review"
    review.mkdir(exist_ok=True)
    path = review / filename
    require(review.resolve().parent == root.resolve() and path.resolve().parent == review.resolve(),
            "report path must stay inside the test directory")
    require(not path.is_symlink() and (not path.exists() or path.stat().st_nlink == 1),
            "a report may not replace a linked file")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path, help="test directory with droidpane-gui.exe")
    parser.add_argument("--gui-sha256", required=True, type=sha256_argument, help="trusted GUI build hash")
    parser.add_argument("--jar-sha256", required=True, type=sha256_argument, help="trusted embedded agent hash")
    parser.add_argument("--ffmpeg", type=Path, help="path to ffmpeg.exe (default: search PATH)")
    parser.add_argument("--codec", choices=["h264", "hevc", "both"], default="both")
    parser.add_argument("--feedback", action="store_true", help="Exercise jitter, backoff and actual IDR recovery")
    parser.add_argument("--output", type=Path, help="Dedicated existing parent for the review directory")
    args = parser.parse_args()
    require(os.name == "nt" and sys.dont_write_bytecode, "requires Windows python -B")
    args.bin = args.bin.absolute()
    args.output = (args.output or args.bin).absolute()
    require(args.output.is_dir() and args.output.parent != args.output and not args.output.is_symlink(),
            "provide an existing test output directory")
    require(args.bin.is_dir() and args.bin.parent != args.bin, "provide a dedicated test directory")
    require(digest(args.bin / "droidpane-gui.exe") == args.gui_sha256, "unexpected GUI binary")
    require(MOCK.is_absolute() and not re.search(r"[!%&^|<>]", str(MOCK)), "unsupported mock command path")
    args.ffmpeg = ffmpeg_path(args.ffmpeg)
    with MOCK.open("rb") as source:
        require(mock_digest(source.read()) == MOCK_SHA, "unexpected mock command")
        return run_all(args)


def run_all(args):
    codecs = ["h264", "hevc"] if args.codec == "both" else [args.codec]
    name = ("offline-feedback" if args.feedback else "offline-reconnect") + ("" if len(codecs) == 2 else "-" + args.codec)
    with report_path(args.output, name + ".csv").open("w", encoding="utf8", newline="") as report:
        writer = csv.writer(report)
        writer.writerow(["codec", "cut", "mode", "generation", "stream_reopened_us", "first_present_observed_us",
                         "run_direct_frames", "run_max_gap_us", "gui_exit", "verdict"])
        results = [run(args, codec, writer) for codec in codecs]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
