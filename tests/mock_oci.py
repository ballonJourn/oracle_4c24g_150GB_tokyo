#!/usr/bin/env python3
"""Mock of the few OCI endpoints this deployment uses, for tests/e2e.sh.

Unlike a dumb stub it VERIFIES every request's OCI HTTP Signature (rsa-sha256)
against the test public key, so both the upstream binary and our bash signer
are checked for real. Unsigned or badly signed requests get 401.

Env:
  MOCK_PUBKEY     PEM public key to verify against (required)
  MOCK_FAILS      LaunchInstance answers "Out of host capacity" this many times (default 2)
  MOCK_LAUNCH     "ok" (default) | "limit" (400 LimitExceeded) | "auth" (401)
                  | "ansi" (500 whose text carries terminal escape sequences, then ok)
                  | "redirect" (307 to MOCK_REDIRECT_TO) | "ghost" (500, but the instance
                  now exists: shows up in ListInstances afterwards)
  MOCK_EXISTING   "" | "running" | "terminated" - an A1 instance on page 2 of ListInstances
  MOCK_SUBNET_NAME  display name of the public subnet (for discover injection tests)
  MOCK_REDIRECT_TO  URL for MOCK_LAUNCH=redirect
  MOCK_RECORD     file to append launch request bodies (JSON lines) to
"""
import base64
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding

REGION = "ap-tokyo-1"
AD = "Test:AP-TOKYO-1-AD-1"
PUBKEY = serialization.load_pem_public_key(open(os.environ["MOCK_PUBKEY"], "rb").read())
FAILS = int(os.environ.get("MOCK_FAILS", "2"))
LAUNCH = os.environ.get("MOCK_LAUNCH", "ok")
EXISTING = os.environ.get("MOCK_EXISTING", "")
RECORD = os.environ.get("MOCK_RECORD")
SUBNET_NAME = os.environ.get("MOCK_SUBNET_NAME", "public")
REDIRECT_TO = os.environ.get("MOCK_REDIRECT_TO", "http://127.0.0.1:9/stolen")
state = {"launches": 0, "ghost": False}


def instance(n, shape, lifecycle):
    return {"id": f"ocid1.instance.oc1.{REGION}.test{n}", "shape": shape,
            "lifecycleState": lifecycle, "displayName": f"vm{n}"}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, body, extra=None):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("opc-request-id", "mock")
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def signature_ok(self):
        auth = self.headers.get("authorization", "")
        if not auth.startswith("Signature "):
            return False
        fields = {}
        for part in auth[len("Signature "):].split(","):
            k, _, v = part.partition("=")
            fields[k.strip()] = v.strip().strip('"')
        lines = []
        for name in fields.get("headers", "").split():
            if name == "(request-target)":
                lines.append(f"(request-target): {self.command.lower()} {self.path}")
            else:
                value = self.headers.get(name)
                if value is None:
                    return False
                lines.append(f"{name}: {value}")
        if "date" not in fields.get("headers", "") or "(request-target)" not in fields.get("headers", ""):
            return False
        try:
            PUBKEY.verify(base64.b64decode(fields["signature"]), "\n".join(lines).encode(),
                          padding.PKCS1v15(), hashes.SHA256())
            return True
        except Exception:
            return False

    def deny(self):
        self.reply(401, {"code": "NotAuthenticated", "message": "bad signature (mock)"})

    def do_GET(self):
        if not self.signature_ok():
            return self.deny()
        url = urlparse(self.path)
        path, q = url.path, parse_qs(url.query)
        if path.endswith("/regionSubscriptions"):
            self.reply(200, [{"regionName": REGION, "isHomeRegion": True}])
        elif path.endswith("/availabilityDomains"):
            self.reply(200, [{"name": AD}])
        elif path.endswith("/subnets"):
            self.reply(200, [{"id": f"ocid1.subnet.oc1.{REGION}.testsubnet", "displayName": SUBNET_NAME,
                              "prohibitPublicIpOnVnic": False, "lifecycleState": "AVAILABLE"}])
        elif path.endswith("/images"):
            self.reply(200, [{"id": f"ocid1.image.oc1.{REGION}.testubuntu", "displayName":
                              "Canonical-Ubuntu-24.04-aarch64-2026.11.01-0",
                              "operatingSystem": "Canonical Ubuntu", "operatingSystemVersion": "24.04"}])
        elif path == "/20160918/instances":
            if RECORD:
                with open(RECORD + ".guard", "a") as f:
                    f.write("list\n")
            # two pages, to exercise opc-next-page handling
            if q.get("page") != ["p2+/="]:
                self.reply(200, [instance(1, "VM.Standard.E2.1.Micro", "RUNNING"),
                                 instance(2, "VM.Standard.A1.Flex", "TERMINATED")],
                           {"opc-next-page": "p2+/="})
            else:
                items = [instance(3, "VM.Standard.E2.1.Micro", "STOPPED")]
                if EXISTING == "running" or state["ghost"]:
                    items.append(instance(4, "VM.Standard.A1.Flex", "RUNNING"))
                elif EXISTING == "terminated":
                    items.append(instance(4, "VM.Standard.A1.Flex", "TERMINATED"))
                self.reply(200, items)
        else:
            self.reply(404, {"code": "NotAuthorizedOrNotFound", "message": path})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if not self.signature_ok():
            return self.deny()
        if RECORD:
            with open(RECORD, "a") as f:
                f.write(body.decode() + "\n")
        state["launches"] += 1
        if LAUNCH == "auth":
            return self.reply(401, {"code": "NotAuthenticated", "message": "key revoked (mock)"})
        if LAUNCH == "ghost":
            state["ghost"] = True
            return self.reply(500, {"code": "InternalError", "message": "Internal error (created anyway)"})
        if LAUNCH == "redirect":
            data = b""
            self.send_response(307)
            self.send_header("location", REDIRECT_TO)
            self.send_header("content-length", "0")
            self.end_headers()
            return
        if LAUNCH == "ansi" and state["launches"] == 1:
            return self.reply(500, {"code": "Internal\u001b[31mError",
                                    "message": "Out of host capacity.\u001b]0;pwned\u0007\u001b[2J\nFAKE: SUCCESS"})
        if LAUNCH == "limit":
            return self.reply(400, {"code": "LimitExceeded", "message": "standard-a1-core-count (mock)"})
        if state["launches"] <= FAILS:
            return self.reply(500, {"code": "InternalError", "message": "Out of host capacity."})
        self.reply(200, {"id": f"ocid1.instance.oc1.{REGION}.caught", "displayName": "tokyo-a1-4c24g",
                         "lifecycleState": "PROVISIONING", "region": REGION,
                         "availabilityDomain": AD, "shape": "VM.Standard.A1.Flex"})

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
