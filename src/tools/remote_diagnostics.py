import hashlib
import json
import os
import selectors
import signal
import stat
import struct
import subprocess
import sys
import time


def frame(kind, data):
    output = sys.stdout.buffer
    output.write(kind + struct.pack("!I", len(data)) + data)
    output.flush()


def metadata(kind, value):
    frame(kind, json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode())


def fingerprint(root, name):
    maximum = 2 * 1024 * 1024
    directory = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open(root, directory)
    try:
        parts = name.split("/")
        if any(part in ("", ".", "..") for part in parts):
            return None
        for part in parts[:-1]:
            child = os.open(part, directory, dir_fd=parent)
            os.close(parent)
            parent = child
        descriptor = os.open(
            parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent
        )
        try:
            info = os.fstat(descriptor)
            if not stat.S_ISREG(info.st_mode) or info.st_size > maximum:
                return None
            with os.fdopen(descriptor, "rb", closefd=False) as stream:
                data = stream.read(maximum + 1)
            if len(data) <= maximum:
                return hashlib.sha256(data).hexdigest()
        finally:
            os.close(descriptor)
    except OSError:
        pass
    finally:
        os.close(parent)
    return None


def run(request):
    try:
        os.chdir(request["checkout"])
        checkout = os.getcwd()
        os.chdir(request["directory"] or ".")
        cwd = os.getcwd()
        if os.path.commonpath([checkout, cwd]) != checkout:
            raise OSError()
    except OSError:
        metadata(b"X", "cannot enter the configured remote working directory")
        return
    initial = {path: fingerprint(checkout, path) for path in request["files"]}
    try:
        process = subprocess.Popen(
            request["argv"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
    except OSError:
        metadata(b"X", "could not start the approved remote command")
        return
    complete = False
    try:
        metadata(b"B", {"host": os.uname().nodename, "cwd": cwd, "checkout": checkout})
        deadline = time.monotonic() + request["timeout"]
        with selectors.DefaultSelector() as streams:
            streams.register(process.stdout, selectors.EVENT_READ, b"O")
            streams.register(process.stderr, selectors.EVENT_READ, b"E")
            while streams.get_map():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError()
                for key, _ in streams.select(remaining):
                    data = os.read(key.fd, 32768)
                    if data:
                        frame(key.data, data)
                    else:
                        streams.unregister(key.fd)
                        key.fileobj.close()
        status = process.wait(timeout=max(0, deadline - time.monotonic()))
        complete = True
        stable = {
            name: digest
            for name, digest in initial.items()
            if digest is not None and fingerprint(checkout, name) == digest
        }
        metadata(b"F", {"status": status, "fingerprints": stable})
    finally:
        if not complete:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()


def interrupt(_signal, _frame):
    raise KeyboardInterrupt()


signal.signal(signal.SIGTERM, interrupt)
signal.signal(signal.SIGHUP, interrupt)
try:
    run(json.loads(sys.argv[1]))
except (BrokenPipeError, TimeoutError, subprocess.TimeoutExpired, KeyboardInterrupt):
    sys.exit(74)
