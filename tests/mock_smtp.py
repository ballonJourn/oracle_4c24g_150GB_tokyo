#!/usr/bin/env python3
"""Minimal plaintext SMTP server on 127.0.0.1 for tests/e2e.sh: accepts AUTH PLAIN/LOGIN,
records the transcript (with the decoded credentials) to argv[2], one message, then exits."""
import base64
import socket
import sys

port, record = int(sys.argv[1]), sys.argv[2]
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", port))
srv.listen(1)
srv.settimeout(30)
conn, _ = srv.accept()
f = conn.makefile("rwb")
out = []


def send(line):
    f.write(line.encode() + b"\r\n")
    f.flush()


send("220 mock ESMTP")
while True:
    raw = f.readline()
    if not raw:
        break
    line = raw.decode(errors="replace").rstrip("\r\n")
    cmd = line.upper()
    if cmd.startswith("EHLO") or cmd.startswith("HELO"):
        send("250-mock")
        send("250 AUTH PLAIN LOGIN")
    elif cmd.startswith("AUTH PLAIN"):
        parts = line.split(" ", 2)
        if len(parts) < 3:
            send("334 ")
            parts.append(f.readline().decode().strip())
        user_pass = base64.b64decode(parts[2]).split(b"\0")
        out.append("AUTH " + b":".join(user_pass[1:]).decode())
        send("235 ok")
    elif cmd.startswith("AUTH LOGIN"):
        send("334 VXNlcm5hbWU6")
        u = base64.b64decode(f.readline().strip()).decode()
        send("334 UGFzc3dvcmQ6")
        p = base64.b64decode(f.readline().strip()).decode()
        out.append(f"AUTH {u}:{p}")
        send("235 ok")
    elif cmd.startswith("MAIL FROM") or cmd.startswith("RCPT TO"):
        out.append(line)
        send("250 ok")
    elif cmd == "DATA":
        send("354 go")
        data = []
        while True:
            l = f.readline().decode(errors="replace")
            if l in (".\r\n", ".\n", ""):
                break
            data.append(l)
        out.append("DATA\n" + "".join(data))
        send("250 queued")
    elif cmd == "QUIT":
        send("221 bye")
        break
    else:
        send("250 ok")
open(record, "w").write("\n".join(out))
