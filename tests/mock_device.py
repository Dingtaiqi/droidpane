"""Protocol peer and fake ADB server. Only loopback sockets, no adb binary."""
import hashlib
import os
from pathlib import Path
import signal
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import traceback
import time

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
from droidlink import DroidLink

EXE = sys.argv[1]
HEADER = struct.Struct(">4sBBHIIQI")
PAYLOAD = bytes(range(256)) * 2100
ERRORS = []
UPLOADED = bytearray()


def read(sock, n):
    data = bytearray()
    while len(data) < n:
        b = sock.recv(n - len(data))
        if not b:
            raise EOFError
        data.extend(b)
    return bytes(data)


def frame(sock):
    magic, version, kind, flags, display, seq, us, n = HEADER.unpack(read(sock, 28))
    assert (magic, version, flags) == (b"DLNK", 1, 0)
    return kind, display, seq, us, read(sock, n)


def send(sock, kind, data=b"", display=0, seq=0, us=0, flags=0):
    sock.sendall(HEADER.pack(b"DLNK", 1, kind, flags, display, seq, us, len(data)) + data)


def respond(sock, launch):
    global restarted
    assert frame(sock) == (1, 0, 0, 0, b"")
    send(sock, 2)
    try:
        kind, display, seq, us, data = frame(sock)
    except EOFError:
        return  # Existing local destination was rejected.
    if kind == 1:
        for i in range(1,6):
            assert (kind, display, seq) == (1,0,i)
            send(sock,2,seq=i,us=time.monotonic_ns()//1000)
            kind,display,seq,us,data=frame(sock)
    assert seq == 0
    if kind == 8:
        assert (display, us, data[0]) == (17, 0, 0)
        moves = 0
        while data[0] != 1:
            next_frame = frame(sock)
            assert next_frame[:3] == (8, 17, seq + 1)
            assert next_frame[3] >= us
            kind, display, seq, us, data = next_frame
            moves += data[0] == 2
        assert moves >= 2
        send(sock, 3, display=17)
    elif kind in (17,18):
        keep,amount=struct.unpack(">BQ",data[:9])
        path=data[9:]
        if kind==17:
            assert amount==len(PAYLOAD)
            offset=0
            if keep:
                offset=len(UPLOADED)
        else:
            offset=amount
        assert 0<=offset<=len(PAYLOAD)
        digest=hashlib.sha256(PAYLOAD[:offset]).digest()
        send(sock,19,struct.pack(">Q",offset if kind==17 else len(PAYLOAD))+digest)
        try:
            assert frame(sock)==(20,0,0,0,b"")
            if kind==17:
                content=UPLOADED if keep else bytearray()
                while True:
                    opcode,d,s,_,chunk=frame(sock)
                    assert d==0 and s==seq
                    if opcode==12:
                        assert content==PAYLOAD and hashlib.sha256(content).digest()==chunk
                        send(sock,3)
                        break
                    assert opcode==11
                    content.extend(chunk)
                    seq+=1
            else:
                for start in range(offset,len(PAYLOAD),65536):
                    send(sock,11,PAYLOAD[start:start+65536],seq=seq)
                    seq+=1
                    if start == 0 and path in (b"/disconnect", b"/offline", b"/serial", b"/orphan"):
                        if path == b"/offline":
                            (root / "transport_offline").write_text("2")
                        elif path == b"/serial":
                            (root / "serial_offline").touch()
                        elif path == b"/orphan":
                            # ADB startup died but its independent forward
                            # remains open forever unless the host closes it.
                            launch.shutdown(socket.SHUT_WR)
                            sock.settimeout(3)
                            assert sock.recv(1) == b""
                        return
                if path == b"/late-final":
                    launch.shutdown(socket.SHUT_WR)
                    time.sleep(0.18)
                digest=bytes(32) if path==b"/bad" else hashlib.sha256(PAYLOAD).digest()
                send(sock,12,digest,seq=seq)
        except (EOFError,ConnectionResetError,BrokenPipeError):
            assert keep
    elif kind in (9, 13):
        body = bytearray()
        while True:
            opcode, d, s, _, chunk = frame(sock)
            assert d == 0 and s == seq
            if opcode == 12:
                assert hashlib.sha256(body).digest() == chunk
                break
            assert opcode == 11
            body.extend(chunk)
            seq += 1
        assert body == (PAYLOAD if kind == 9 else "你好\nAndroid".encode())
        send(sock, 3)
    elif kind in (10, 14):
        payload = "你好\nAndroid".encode() if kind == 14 else PAYLOAD
        for start in range(0, len(payload), 65536):
            send(sock, 11, payload[start:start+65536], seq=seq)
            seq += 1
        digest = bytes(32) if data == b"/bad" else hashlib.sha256(payload).digest()
        send(sock, 12, digest, seq=seq)
    elif kind == 5:
        config = struct.unpack(">6I", data)
        continuous = config[4] == 0
        assert display == 17 and config == (720, 1280, 60, 8000000, int(not continuous), 1)
        if not restarted:
            restarted = True
            return
        scene = [
           (17, 1,720,1280,0,720,1280), (21,1,100,300,0,100,300),
           (17, 3,900,1600,0,720,1280), (17,4,1600,900,1,1280,720),
           (21, 2,0,0,0,0,0), (17,2,0,0,0,0,0),
           (17, 1,720,1280,0,720,1280),
        ]
        for index,(screen,*event) in enumerate(scene):
            send(sock,16,struct.pack(">6I",*event),display=screen,seq=index)
        if not continuous and (root/"freeze").exists():
            (root/"capturing").touch()
            try:
                assert sock.recv(1)==b""
            except ConnectionResetError:
                pass  # Cancellation may terminate the socket via RST.
            return
        for packet,types in enumerate([(32,33,34),(19,)]):
            now=time.monotonic_ns()//1000
            payload=b"".join(bytes([0,0,0,1,t*2,1,9]) for t in types)
            send(sock,15,struct.pack(">Q",now),17,packet,now)
            send(sock,6,payload,17,packet,now-100,2 if packet==0 else 1)
        if continuous:
            once = root / "early-end"
            if once.exists():
                # The next heartbeat must report the new connection's counters.
                time.sleep(1.15)
                send(sock, 2, display=17, seq=2)
                try:
                    assert sock.recv(1) == b""
                except ConnectionResetError:
                    pass
                return
            once.touch()
        send(sock, 7, display=17, seq=2)
    else:
        raise AssertionError(kind)


class Smart(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            io = self.request
            io.settimeout(10)
            for i in range(2):
                cmd = read(io, int(read(io, 4), 16))
                if i == 0:
                    assert cmd == b"host:transport:TEST"
                    marker = root / "transport_offline"
                    if marker.exists():
                        remains = int(marker.read_text()) - 1
                        if remains:
                            marker.write_text(str(remains))
                        else:
                            marker.unlink()
                        io.sendall(b"FAIL000edevice offline")
                        return
                io.sendall(b"OKAY")
            if cmd.startswith(b"exec:head -c "):
                n = int(cmd.split()[-1])
                while n:
                    chunk = read(io, min(n, 16384))
                    io.sendall(chunk)
                    n -= len(chunk)
            elif cmd == b"sync:":
                assert read(io, 4) == b"SEND"
                name = read(io, int.from_bytes(read(io, 4), "little"))
                assert name.startswith(b"/data/local/tmp/dl-") and name.endswith(b".jar,33024")
                buf = bytearray()
                while True:
                    marker = read(io, 4)
                    n = int.from_bytes(read(io, 4), "little")
                    if marker == b"DONE":
                        break
                    assert marker == b"DATA" and 0 < n <= 65536
                    buf.extend(read(io, n))
                assert buf == (ROOT / "target/android/droidlink-agent.jar").read_bytes()
                io.sendall(b"OKAY" + bytes(4))
            else:
                assert cmd.startswith(b"exec:CLASSPATH=/data/local/tmp/dl-")
                assert b"app_process / link.Agent dl-" in cmd
                token = read(io, 32)
                if (root / "delay-ready").exists():
                    (root / "starting").touch()
                    io.settimeout(4)
                    try:
                        assert io.recv(1) == b""
                    except ConnectionResetError:
                        pass
                    return
                with socket.socket() as forward:
                    forward.bind(("127.0.0.1", 0))
                    forward.listen()
                    forward.settimeout(8)
                    (root / "port").write_text(str(forward.getsockname()[1]))
                    io.sendall(b"READY\n")
                    conn, _ = forward.accept()
                    with conn:
                        conn.settimeout(8)
                        assert read(conn, 32) == token
                        respond(conn, io)
        except Exception:
            ERRORS.append(traceback.format_exc())


def cli(*cmd):
    return subprocess.run([EXE, "--serial", "TEST", "--display", "17", *cmd],
                          check=True, capture_output=True, text=True, timeout=20).stdout


def exercise():
    with DroidLink(EXE, serial="TEST", display=17) as client:
        assert "displayId 17" in client.displays()
        assert "root=off" in client.doctor()
        assert "PASS" in client.call("adb-bench", 1)
        try:
            client.call("doctor", "--debug-root")
            raise AssertionError("privileged IPC allowed")
        except RuntimeError as err:
            assert "unavailable" in str(err)
        before = (root / "commands").read_text()
        assert all(x not in before for x in ("chmod", "forward", "rm ", "push", "debug-root"))
        assert "ACK" in client.pinch(500, 600, 80, 100)
        assert "ACK" in client.multi_touch([(0, 2, 4, 6), (8, 9, 10, 11), (21, 24, 28, 31)])
        assert "ACK" in client.clip_set("你好\nAndroid")
        assert client.clip_get() == "你好\nAndroid"
        local = root / "two words"
        assert "pull" in client.pull("/file", local)
        assert local.read_bytes() == PAYLOAD
        assert "push" in client.push(local, "/other file")
        for remote, dst in (("/file", local), ("/bad", root / "missing")):
            try:
                client.pull(remote, dst)
                raise AssertionError("bad pull accepted")
            except RuntimeError as err:
                assert "exists" in str(err) or "mismatch" in str(err)
        assert not (root / "missing").exists()
        assert not list(root.glob("*.part"))
        assert local.read_bytes() == PAYLOAD
        partial=root/"resumed"
        for operation in ("pull","push"):
            def cancel(phase,done,total,resumed):
                return phase!="Transfer" or done==0
            try:
                if operation=="pull":
                    client.pull("/file",partial,resume=True,progress=cancel)
                else:
                    client.push(local,"/new",resume=True,progress=cancel)
                raise AssertionError("cancellation ignored")
            except RuntimeError as e:
                assert "cancelled" in str(e)
        assert not partial.exists()
        assert len(UPLOADED)==262144
        seen=[]
        observe=lambda *args:seen.append(args)
        assert "resumed=65536" in client.pull("/file",partial,resume=True,progress=observe)
        assert "resumed=262144" in client.push(local,"/new",resume=True,progress=observe)
        assert partial.read_bytes()==PAYLOAD and seen[-1][1]==len(PAYLOAD)
        again=root/"again"
        assert "reconnects=1" in client.pull("/disconnect",again,resume=True)
        assert again.read_bytes()==PAYLOAD
        (root/".corrupt.droidlink.part").write_bytes(b"bad")
        try:
            client.pull("/file",root/"corrupt",resume=True)
            raise AssertionError("corrupt prefix accepted")
        except RuntimeError as e:
            assert "prefix SHA-256" in str(e)
        assert not (root/"corrupt").exists()
        assert (root/".corrupt.droidlink.part").read_bytes()==b"bad"
        print("Python callbacks + upload/download cancellation + SHA-256 resume + pull reconnect PASS")
    cmd=[EXE,"--serial","TEST","--display","17","stream-bench","--seconds","1","--codec","hevc"]
    summary=subprocess.run(cmd,timeout=20,check=True,capture_output=True,text=True)
    assert "frames=1" in summary.stdout and "reconnects=1" in summary.stdout
    assert "invalid_clock_samples=0" in summary.stdout
    for key in ("delay_ms=200","rotated","resized","removed","added"):
        assert key in summary.stderr
    (root/"freeze").touch()
    stalled=subprocess.Popen(cmd,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        deadline=time.monotonic()+5
        while not (root/"capturing").exists():
            assert time.monotonic()<deadline
            time.sleep(0.01)
        stalled.terminate()
        _,err=stalled.communicate(timeout=5)
        assert stalled.returncode==1 and "reconnect=" not in err
    finally:
        stalled.kill();stalled.wait()
    print("Mock ADB stream recovery + multi-display transitions + SIGTERM cleanup PASS")
    assert restarted
    assert "ACK" in cli("--jar", "target/android/droidlink-agent.jar", "touch", "0", "1")
    log = (root / "commands").read_text()
    assert log.count("forward tcp:0") == log.count("forward --remove") == 19
    assert log.count("chmod 400") == log.count("rm -f") == 19
    assert "debug-root" not in log
    result = subprocess.run([EXE, "doctor", "--debug-root"], check=True,
                            capture_output=True, text=True, timeout=20).stdout
    assert result.startswith("[base]") and "[debug-root]\nuid=0" in result
    assert (root / "selected").exists()
    (root / "selected").unlink()
    before = (root / "commands").read_text()
    gone = subprocess.run([EXE, "doctor", "--debug-root"], env=dict(os.environ, MOCK_GONE="1"),
                          capture_output=True, text=True, timeout=20)
    assert gone.returncode != 0
    assert (root / "commands").read_text() == before + "get-state\n"
    for invalid in ("", "uid=2000\n[display]\nx\n[input]\ny", "uid=0\n[display]\nx\n[input]\n"):
        result = subprocess.run([EXE, "--serial", "TEST", "doctor", "--debug-root"],
                                env=dict(os.environ, MOCK_REPORT=invalid),
                                capture_output=True, text=True, timeout=20)
        assert result.returncode != 0 and "did not confirm" in result.stderr
    log = (root / "commands").read_text()
    assert log.count("chmod 400") == log.count("rm -f") == 23
    print("Mock pinned device + disconnect + rejected root probe reports + cleanup PASS")

    for path, retries in (("offline", 3), ("serial", 2), ("orphan", 1), ("late-final", 0)):
        target = root / path
        result = subprocess.run(
            [EXE, "--serial", "TEST", "pull", "/" + path, str(target), "--resume"],
            capture_output=True, timeout=12, text=True, check=True,
        )
        assert target.read_bytes() == PAYLOAD and f"reconnects={retries}" in result.stdout
        for delay in (200, 400, 800)[:retries]:
            assert f"delay_ms={delay}" in result.stderr
    limit = root / "limit"
    cancelled = subprocess.run(
        [EXE, "--serial", "TEST", "pull", "/disconnect", str(limit),
         "--resume", "--cancel-after", "120000"],
        capture_output=True, timeout=8, text=True,
    )
    assert cancelled.returncode == 1 and "cancelled at 131072 bytes" in cancelled.stderr
    assert not limit.exists() and (root / ".limit.droidlink.part").read_bytes() == PAYLOAD[:131072]
    extra = (root / "commands").read_text()[len(log):]
    assert extra.count("forward tcp:0") == extra.count("forward --remove") == 9
    assert extra.count("chmod 400") == 9 and extra.count("rm -f") == 11
    print("Mock ADB offline 200/400/800 ms + launch EOF + late digest + cumulative cancellation PASS")

    with DroidLink(EXE, serial="TEST", display=17) as client:
        def abort_callback(phase, done, total, resumed):
            if phase == "Transfer" and done > 0:
                raise ValueError("observer stopped")
            return True
        before = (root / "commands").read_text()
        try:
            client.pull("/file", root / "observer", resume=True, progress=abort_callback)
            raise AssertionError("callback exception swallowed")
        except ValueError as exc:
            assert str(exc) == "observer stopped"
        assert "root=off" in client.doctor()
        assert (root / ".observer.droidlink.part").read_bytes() == PAYLOAD[:65536]
        after = (root / "commands").read_text()[len(before):]
        assert after.count("forward tcp:0") == after.count("forward --remove") == 1
        print("Python progress exception cancels once, no extra ADB deployments PASS")
        for verb in ("stream", "stream-bench"):
            try:
                client.call(verb)
                raise AssertionError("IPC allowed a capture command")
            except RuntimeError as exc:
                assert "unavailable over IPC" in str(exc)

    base = (root / "commands").read_text()
    continuous = subprocess.Popen(
        [EXE, "--serial", "TEST", "--display", "17", "stream", "--codec", "hevc", "--retries", "1"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    live = threading.Event()
    reports = []

    def telemetry():
        for line in continuous.stderr:
            reports.append(line)
            if line.startswith("live ") and {"reconnects=1", "frames=1"} <= set(line.split()):
                live.set()

    reader = threading.Thread(target=telemetry, daemon=True)
    reader.start()
    try:
        assert live.wait(8), reports
        assert continuous.poll() is None
        continuous.terminate()
        assert continuous.wait(timeout=5) == 0
        assert "stream stopped" in continuous.stdout.read()
        reader.join(timeout=2)
        assert not reader.is_alive()
        assert sum("continuous stream ended unexpectedly" in line for line in reports) == 1
        assert sum("reconnect=" in line for line in reports) == 1
    finally:
        if continuous.poll() is None:
            continuous.kill()
            continuous.wait()
        continuous.stdout.close()
        continuous.stderr.close()
    calls = (root / "commands").read_text()[len(base):]
    assert calls.count("forward tcp:0") == calls.count("forward --remove") == 2
    assert calls.count("chmod 400") == calls.count("rm -f") == 2
    print("Continuous STREAM, early END, live reconnects=1, IPC exclusion, SIGTERM and 2/2 cleanups PASS")

    base = (root / "commands").read_text()
    (root / "delay-ready").touch()
    launching = subprocess.Popen(
        [EXE, "--serial", "TEST", "--display", "17", "stream"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        deadline = time.monotonic() + 5
        while not (root / "starting").exists():
            assert time.monotonic() < deadline
            time.sleep(0.01)
        launching.send_signal(signal.SIGINT)
        out, err = launching.communicate(timeout=2)
        assert launching.returncode == 0 and "stream stopped" in out and "reconnect=" not in err
    finally:
        if launching.poll() is None:
            launching.kill()
            launching.wait()
    calls = (root / "commands").read_text()[len(base):]
    assert "forward" not in calls and calls.count("rm -f") == calls.count("chmod 400") == 1
    print("SIGINT before READY prevents port creation, cleans single deployment PASS")


restarted = False
with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
    root = Path(directory)
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Smart) as server:
        os.environ.update(MOCK_ROOT=directory, ADB=str(ROOT / "tests/mock_adb.py"),
                          ADB_SERVER_SOCKET=f"tcp:127.0.0.1:{server.server_address[1]}")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise()
        finally:
            server.shutdown()
            if ERRORS:
                raise AssertionError(ERRORS)
print("Mock ADB sync + raw echo + IPC + gestures + file integrity + reconnect + cleanup PASS")
