# A stand-in for the metadata service (http :8080) and the database service
# (https :8443) next to the agent's container, for tests/engine.rs.
# Answers the desired state from /stub/desired.json, 404 without the file, and
# prints each report.
import http.server
import ssl
import sys
import threading


class Handler(http.server.BaseHTTPRequestHandler):
    def answer(self, status, body=b""):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_PUT(self):
        self.answer(200, b"session")

    def do_GET(self):
        if self.path.startswith("/latest/meta-data/"):
            return self.answer(200, b"stub-token")
        try:
            with open("/stub/desired.json", "rb") as f:
                self.answer(200, f.read())
        except FileNotFoundError:
            self.answer(404)

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        print("report " + body.decode(), flush=True)
        self.answer(204)

    def log_message(self, *args):
        pass


metadata = http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Handler)
threading.Thread(target=metadata.serve_forever, daemon=True).start()
api = http.server.ThreadingHTTPServer(("0.0.0.0", 8443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/stub/cert.pem", "/stub/key.pem")
api.socket = context.wrap_socket(api.socket, server_side=True)
print("ready", file=sys.stderr, flush=True)
api.serve_forever()
