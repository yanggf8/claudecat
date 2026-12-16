#!/usr/bin/env python3
"""Test a disposable Codex home. Never resume user history or send a model turn."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile


def request(server, number, method, params):
    server.stdin.write(json.dumps(dict(id=number, method=method, params=params)) + "\n")
    server.stdin.flush()
    for line in server.stdout:
        reply = json.loads(line)
        if "id" in reply and "method" in reply:
            raise RuntimeError("unexpected server request: " + reply["method"])
        if reply.get("id") == number:
            if "error" in reply:
                raise RuntimeError(f"{method} failed ({reply['error']['code']})")
            return reply["result"]
    raise RuntimeError("Codex exited early")


@contextlib.contextmanager
def launch(work, env):
    server = subprocess.Popen(
        ["codex", "app-server"], cwd=work, env=env, text=True,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    try:
        request(server, 1, "initialize", {
            "clientInfo": {"name": "claudecat", "version": "1", "title": "test"},
            "capabilities": {"experimentalApi": True},
        })
        server.stdin.write('{"method":"initialized"}\n')
        yield server
    finally:
        server.stdin.close()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()
        server.stdout.close()


def check_thread(thread, operation):
    mode = thread["sandbox"]["type"]
    approval = thread["approvalPolicy"]
    if (mode, approval) != ("dangerFullAccess", "never"):
        raise RuntimeError(f"{operation} sandbox={mode} approval={approval}")
    print(f"{operation} sandbox={mode} approval={approval}")


def check_command(server, sentinel):
    # Only test network access to our own loopback socket. No external service.
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        program = (
            "import pathlib,socket,sys;"
            "data=pathlib.Path(sys.argv[1]).read_bytes();"
            "socket.create_connection(('127.0.0.1',int(sys.argv[2])),2).sendall(data)"
        )
        result = request(server, 5, "command/exec", {
            "command": [sys.executable, "-c", program, str(sentinel),
                        str(listener.getsockname()[1])],
            "timeoutMs": 5000,
        })
        if result["exitCode"] != 0:
            raise RuntimeError("outside-file/loopback test failed")
        listener.settimeout(3)
        with listener.accept()[0] as conn:
            conn.settimeout(3)
            if conn.makefile("rb").read() != sentinel.read_bytes():
                raise RuntimeError("unexpected loopback data")
        print("command/exec outside-file=ok loopback=ok approval-requests=0")


def verify(root, cli):
    home, work = root / "codex", root / "work"
    home.mkdir(mode=0o700)
    work.mkdir()
    sentinel = root / "sentinel"
    sentinel.write_bytes(os.urandom(32))
    env = dict(os.environ, CODEX_HOME=str(home))
    config = home / "config.toml"

    def manage(action):
        subprocess.run([str(cli), "fleet", "codex-access", action], cwd=work,
                       env=env, check=True, timeout=10, stdout=subprocess.DEVNULL)

    manage("apply")
    before = config.read_bytes()
    manage("apply")
    if config.read_bytes() != before:
        raise RuntimeError("second apply changed defaults")
    with launch(work, env) as server:
        check_thread(request(server, 2, "thread/start", {"ephemeral": True}), "new")
        check_command(server, sentinel)
    with launch(work, env) as server:
        check_thread(request(server, 3, "thread/start", {"ephemeral": True}), "restart")
        # Synthetic history avoids opening or appending to any real thread.
        history = [{"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "test"}]}]
        check_thread(request(server, 4, "thread/resume", {
            "threadId": "", "history": history,
        }), "resume")
    manage("restore")
    if config.exists() and b"claudecat codex-access" in config.read_bytes():
        raise RuntimeError("restore left a managed block")
    print("restore=ok")


def timeout(*_):
    raise TimeoutError("Codex check exceeded 60 seconds")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("claudecat", type=Path)
    args = parser.parse_args()
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(60)
    with tempfile.TemporaryDirectory() as tmp:
        verify(Path(tmp).resolve(), args.claudecat.resolve(strict=True))
