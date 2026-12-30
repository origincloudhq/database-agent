# A stand-in for object storage, over https: path-style PutObject, GetObject,
# HeadObject, ListObjects, ListObjectsV2 and multipart uploads, and no delete,
# ever. An upload cut off before its whole length keeps nothing. It takes only
# requests signed with the instance's credentials (tests/fixtures/stub.py).
#
# What it does is in the file /tmp/s3-mode, when there is one: `refuse` answers
# 403, `hang` does not answer. `drop:<text>` takes an upload whose path holds
# <text> and keeps nothing; `hang-put:<text>` holds such an upload until the mode
# changes, prints `s3-hung <path>`, and then fails it.
# `hang-after-put:<text>` does the same after it has kept the upload: the object
# is there, and whoever sent it never hears so. `hang-half:<text>` keeps half of
# the upload first, as storage that keeps an unfinished one would.
# `fail-get:<text>` answers
# 503 to reading an object whose path holds <text>.
# Each request is printed as `s3 <method> <path> <status>`.
import hashlib
import http.server
import os
import ssl
import time
import urllib.parse
import uuid
from email.utils import formatdate
from xml.sax.saxutils import escape

ACCESS_KEY = "STUBACCESSKEYID"
TOKEN = "stub-session-token"
ROOT = "/tmp/s3"
# The parts of the uploads that are not complete.
uploads = {}


def mode():
    try:
        with open("/tmp/s3-mode") as f:
            return f.read().strip()
    except FileNotFoundError:
        return ""


def stored(bucket, key):
    # One file for each object, so that a key is never a path.
    return os.path.join(ROOT, bucket, urllib.parse.quote(key, safe=""))


def keys(bucket):
    try:
        return sorted(urllib.parse.unquote(n) for n in os.listdir(os.path.join(ROOT, bucket)))
    except FileNotFoundError:
        return []


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self, status, body=b"", headers=()):
        print("s3 %s %s %d" % (self.command, self.path, status), flush=True)
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        if not any(name == "Content-Length" for name, _ in headers):
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def error(self, status, code):
        body = "<Error><Code>%s</Code><Message>%s</Message></Error>" % (code, code)
        self.answer(status, body.encode(), [("Content-Type", "application/xml")])

    def refused(self):
        while mode() == "hang":
            time.sleep(0.1)
        signed = "Credential=%s/" % ACCESS_KEY in self.headers.get("Authorization", "")
        if not signed or self.headers.get("X-Amz-Security-Token") != TOKEN or mode() == "refuse":
            self.error(403, "AccessDenied")
            return True
        return False

    def held(self, when="hang-put"):
        how, _, text = mode().partition(":")
        if how != when or text not in urllib.parse.unquote(self.path):
            return False
        print("s3-hung %s" % urllib.parse.unquote(self.path), flush=True)
        while mode() == when + ":" + text:
            time.sleep(0.1)
        self.error(503, "SlowDown")
        return True

    def dropped(self):
        how, _, text = mode().partition(":")
        return how == "drop" and text in urllib.parse.unquote(self.path)

    def failed(self):
        how, _, text = mode().partition(":")
        if how != "fail-get" or text not in urllib.parse.unquote(self.path):
            return False
        self.error(503, "SlowDown")
        return True

    def target(self):
        url = urllib.parse.urlsplit(self.path)
        bucket, _, key = urllib.parse.unquote(url.path).lstrip("/").partition("/")
        return bucket, key, urllib.parse.parse_qs(url.query, keep_blank_values=True)

    def do_PUT(self):
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length)
        # The sender was killed: object storage keeps no part of an object.
        if len(body) < length:
            self.close_connection = True
            return self.error(400, "IncompleteBody")
        if self.refused() or self.held():
            return
        bucket, key, query = self.target()
        etag = [("ETag", '"%s"' % hashlib.md5(body).hexdigest())]
        if "partNumber" in query:
            part = (query["uploadId"][0], int(query["partNumber"][0]))
            uploads[part] = body
            return self.answer(200, headers=etag)
        # The SDK names the operation in the query.
        if set(query) - {"x-id"}:
            return self.error(501, "NotImplemented")
        if mode().startswith("hang-half:") and self.held_half(bucket, key, body):
            return
        if not self.dropped():
            self.keep(bucket, key, body)
        if self.held("hang-after-put"):
            return
        self.answer(200, headers=etag)

    def held_half(self, bucket, key, body):
        if mode().partition(":")[2] not in urllib.parse.unquote(self.path):
            return False
        self.keep(bucket, key, body[: len(body) // 2])
        return self.held("hang-half")

    def keep(self, bucket, key, body):
        os.makedirs(os.path.join(ROOT, bucket), exist_ok=True)
        with open(stored(bucket, key), "wb") as f:
            f.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.refused():
            return
        bucket, key, query = self.target()
        if "uploads" in query:
            body = "<InitiateMultipartUploadResult><Bucket>%s</Bucket><Key>%s</Key><UploadId>%s</UploadId></InitiateMultipartUploadResult>" % (escape(bucket), escape(key), uuid.uuid4().hex)
        elif "uploadId" in query:
            upload = query["uploadId"][0]
            parts = sorted(p for p in uploads if p[0] == upload)
            if not self.dropped():
                self.keep(bucket, key, b"".join(uploads.pop(p) for p in parts))
            body = "<CompleteMultipartUploadResult><Key>%s</Key><ETag>\"multipart\"</ETag></CompleteMultipartUploadResult>" % escape(key)
        else:
            # DeleteObjects is a POST.
            return self.error(403, "AccessDenied")
        self.answer(200, body.encode(), [("Content-Type", "application/xml")])

    def do_GET(self):
        if self.refused() or self.failed():
            return
        bucket, key, query = self.target()
        if "versioning" in query:
            # The instance may read, write and list objects, and nothing else.
            return self.error(403, "AccessDenied")
        if not key:
            return self.list(bucket, query)
        try:
            with open(stored(bucket, key), "rb") as f:
                body = f.read()
        except FileNotFoundError:
            return self.error(404, "NoSuchKey")
        self.answer(200, body, [("Last-Modified", formatdate(usegmt=True))])

    def do_HEAD(self):
        if self.refused() or self.failed():
            return
        bucket, key, _ = self.target()
        try:
            size = os.path.getsize(stored(bucket, key))
        except FileNotFoundError:
            return self.answer(404)
        headers = [("Content-Length", str(size)), ("Last-Modified", formatdate(usegmt=True))]
        self.answer(200, headers=headers)

    def list(self, bucket, query):
        prefix = query.get("prefix", [""])[0]
        delimiter = query.get("delimiter", [""])[0]
        objects, prefixes = [], []
        for key in keys(bucket):
            if not key.startswith(prefix):
                continue
            rest = key[len(prefix):]
            if delimiter and delimiter in rest:
                common = prefix + rest.split(delimiter)[0] + delimiter
                if common not in prefixes:
                    prefixes.append(common)
            else:
                objects.append(key)
        xml = "<ListBucketResult><Name>%s</Name><IsTruncated>false</IsTruncated>" % escape(bucket)
        xml += "<KeyCount>%d</KeyCount>" % (len(objects) + len(prefixes))
        for key in objects:
            xml += "<Contents><Key>%s</Key><Size>%d</Size>" % (escape(key), os.path.getsize(stored(bucket, key)))
            xml += "<LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>"
        for common in prefixes:
            xml += "<CommonPrefixes><Prefix>%s</Prefix></CommonPrefixes>" % escape(common)
        xml += "</ListBucketResult>"
        self.answer(200, xml.encode(), [("Content-Type", "application/xml")])

    def refuse_delete(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.error(403, "AccessDenied")

    do_DELETE = refuse_delete

    def log_message(self, *args):
        pass


def serve(address):
    server = http.server.ThreadingHTTPServer(address, Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("/stub/cert.pem", "/stub/key.pem")
    server.socket = context.wrap_socket(server.socket, server_side=True)
    server.serve_forever()
