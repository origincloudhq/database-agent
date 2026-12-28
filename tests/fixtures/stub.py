# A stand-in for the metadata service (http :8080) and the database service
# (https :8443) next to the agent's container, for tests/engine.rs, with object
# storage (https :9000, s3.py).
# Answers the desired state from /stub/desired.json, 404 without the file, and
# prints each report. It prints each certificate request too, and answers the nth
# (from 0) from /stub/certificate-n.json, 404 when the file does not come.
import http.server
import itertools
import json
import os
import ssl
import sys
import threading
import time

import s3

certificate_requests = itertools.count()


class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self, status, body=b""):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_PUT(self):
        self.answer(200, b"session")

    def do_GET(self):
        # The instance's credentials for object storage.
        role = "/latest/meta-data/iam/security-credentials/"
        if self.path == role:
            return self.answer(200, b"database")
        if self.path == role + "database":
            credentials = {
                "Code": "Success",
                "AccessKeyId": s3.ACCESS_KEY,
                "SecretAccessKey": "stub-secret-key",
                "Token": s3.TOKEN,
                "Expiration": "2099-01-01T00:00:00Z",
            }
            return self.answer(200, json.dumps(credentials).encode())
        if self.path.startswith("/latest/meta-data/"):
            return self.answer(200, b"stub-token")
        try:
            with open("/stub/desired.json", "rb") as f:
                self.answer(200, f.read())
        except FileNotFoundError:
            self.answer(404)

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/v1/agent/certificates":
            return self.certificate(body)
        print("report " + body.decode(), flush=True)
        self.answer(204)

    def certificate(self, body):
        answer = "/stub/certificate-%d.json" % next(certificate_requests)
        print("csr " + body.decode(), flush=True)
        # Less than the agent waits for an answer.
        for _ in range(80):
            if os.path.exists(answer):
                with open(answer, "rb") as f:
                    return self.answer(200, f.read())
            time.sleep(0.1)
        self.answer(404)

    def log_message(self, *args):
        pass


metadata = http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Handler)
threading.Thread(target=metadata.serve_forever, daemon=True).start()
api = http.server.ThreadingHTTPServer(("0.0.0.0", 8443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/stub/cert.pem", "/stub/key.pem")
api.socket = context.wrap_socket(api.socket, server_side=True)
threading.Thread(target=s3.serve, args=[("0.0.0.0", 9000)], daemon=True).start()
print("ready", file=sys.stderr, flush=True)
api.serve_forever()
