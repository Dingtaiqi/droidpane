"""Standard-library client for a private DroidLink loopback endpoint."""

import socket
import subprocess


class DroidLink:
    """One host service per context. Each call opens a separate IPC socket."""

    def __init__(self, executable="droidlink", *, serial=None, display=0, timeout=120):
        cmd = [str(executable), "--display", str(display)]
        if serial is not None:
            cmd.extend(["--serial", str(serial)])
        self.timeout = timeout
        self.proc = subprocess.Popen(cmd + ["ipc"], stdout=subprocess.PIPE)
        try:
            message, port, self._token = self.proc.stdout.readline().decode().split()
            if message != "READY":
                raise RuntimeError("Unexpected IPC greeting")
            self._endpoint = ("127.0.0.1", int(port))
        except BaseException:
            self.proc.kill()
            self.proc.wait()
            self.proc.stdout.close()
            raise

    def call(self, *args):
        fields = [self._token, *map(str, args)]
        if any("\0" in field for field in fields):
            raise ValueError("Arguments cannot contain NUL")
        payload = "\0".join(fields).encode()
        if len(payload) > 524288:
            raise ValueError("Request exceeds 512 KiB")
        with socket.create_connection(self._endpoint, self.timeout) as stream:
            stream.sendall(payload)
            stream.shutdown(socket.SHUT_WR)
            with stream.makefile("rb") as reply:
                status, _, body = reply.read().decode().partition("\0")
        if status != "OK":
            raise RuntimeError(body or "IPC rejected request")
        return body

    def displays(self):
        return self.call("displays")

    def doctor(self):
        return self.call("doctor")

    def touch(self, x, y):
        return self.call("touch", x, y)

    def swipe(self, x, y, end_x, end_y, ms=250):
        return self.call("swipe", x, y, end_x, end_y, ms)

    def pinch(self, cx, cy, radius_from, radius_to, ms=250):
        return self.call("pinch", cx, cy, radius_from, radius_to, ms)

    def multi_touch(self, tracks, ms=250):
        return self.call("multi_touch", ms, *(v for path in tracks for v in path))

    def push(self, local, remote):
        return self.call("push", local, remote)

    def pull(self, remote, local):
        return self.call("pull", remote, local)

    def clip_get(self):
        return self.call("clip-get")

    def clip_set(self, text):
        return self.call("clip-set", text)

    def close(self):
        try:
            if self.proc.poll() is None:
                self.call("quit")
                self.proc.wait(timeout=5)
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            self.proc.stdout.close()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()
