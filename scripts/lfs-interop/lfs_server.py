#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
#
# Minimal Git LFS server for the interoperability check (rgit #112): the
# batch API (basic transfer), object upload/download and verify, storing the
# objects in a directory. No authentication; listens on 127.0.0.1 only.
#
# Usage: lfs_server.py STORE_DIR PORT_FILE
import hashlib
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

store = os.path.abspath(sys.argv[1])
os.makedirs(store, exist_ok=True)
CT = "application/vnd.git-lfs+json"


def path_of(oid):
    return os.path.join(store, oid)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("lfs-server: " + fmt % args + "\n")

    def reply(self, code, body=b"", ctype=CT):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def base(self):
        return "http://127.0.0.1:%d" % self.server.server_address[1]

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        data = self.rfile.read(length)
        if self.path.endswith("/objects/batch"):
            req = json.loads(data)
            objs = []
            for o in req["objects"]:
                oid, size = o["oid"], o["size"]
                have = os.path.exists(path_of(oid))
                entry = {"oid": oid, "size": size}
                href = "%s/objects/%s" % (self.base(), oid)
                if req["operation"] == "upload":
                    if not have:
                        entry["actions"] = {
                            "upload": {"href": href},
                            "verify": {"href": self.base() + "/verify"},
                        }
                elif have:
                    entry["actions"] = {"download": {"href": href}}
                else:
                    entry["error"] = {"code": 404, "message": "not found"}
                objs.append(entry)
            self.reply(200, json.dumps({"transfer": "basic", "objects": objs}).encode())
        elif self.path == "/verify":
            req = json.loads(data)
            p = path_of(req["oid"])
            ok = os.path.exists(p) and os.path.getsize(p) == req["size"]
            self.reply(200 if ok else 404)
        else:
            self.reply(404)

    def do_PUT(self):
        oid = self.path.rsplit("/", 1)[-1]
        length = int(self.headers.get("Content-Length", 0))
        data = self.rfile.read(length)
        if hashlib.sha256(data).hexdigest() != oid:
            self.reply(422)
            return
        with open(path_of(oid), "wb") as f:
            f.write(data)
        self.reply(200)

    def do_GET(self):
        oid = self.path.rsplit("/", 1)[-1]
        if not os.path.exists(path_of(oid)):
            self.reply(404)
            return
        with open(path_of(oid), "rb") as f:
            self.reply(200, f.read(), "application/octet-stream")


httpd = HTTPServer(("127.0.0.1", 0), Handler)
with open(sys.argv[2], "w") as f:
    f.write(str(httpd.server_address[1]))
httpd.serve_forever()
