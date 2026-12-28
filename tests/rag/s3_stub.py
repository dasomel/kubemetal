"""In-memory, loopback-only stand-in for the few S3 calls DVC makes. Test double, no auth."""

import functools
import hashlib
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit
from xml.sax.saxutils import escape


@functools.lru_cache(maxsize=None)
def _etag(data):
    return hashlib.md5(data).hexdigest()


class S3Stub:
    def __init__(self):
        self.objects = {}  # "bucket/key" -> bytes
        self.parts = {}
        self.access_keys = set()
        self.fail_puts = False
        self.drop_puts = False  # answer 200 and keep nothing
        self.hang = threading.Event()  # set: accept connections and never answer
        self.multiparts = 0
        self.delay = 0  # seconds before each request is handled, like a remote that is not next door
        self.events = []  # "start" and "end" of the requests, in order
        self.denied = set()  # "HEAD", "LIST": answered 403, as for credentials without that right
        self.no_bucket = False
        self.refused = []  # what was answered because of the two above
        self.closing = threading.Event()
        stub = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _target(self):
                stub.events.append("start")
                if stub.hang.is_set():
                    stub.closing.wait()
                if stub.delay:
                    stub.closing.wait(stub.delay)
                url = urlsplit(self.path)
                auth = self.headers.get("Authorization", "")
                if "Credential=" in auth:
                    stub.access_keys.add(auth.split("Credential=")[1].split("/")[0])
                return unquote(url.path).lstrip("/"), parse_qs(url.query, keep_blank_values=True)

            def _reply(self, status, body=b"", headers=()):
                stub.events.append("end")
                self.send_response(status)
                for key, value in headers:
                    self.send_header(key, value)
                if not any(k == "Content-Length" for k, _ in headers):
                    self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(body)

            def _body(self):
                data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                if "STREAMING" not in self.headers.get("x-amz-content-sha256", ""):
                    return data
                out = b""  # aws-chunked: "<hex size>[;ext]\r\n<bytes>\r\n", ending with size 0
                while data:
                    head, data = data.split(b"\r\n", 1)
                    size = int(head.split(b";")[0], 16)
                    if size == 0:
                        break
                    out, data = out + data[:size], data[size + 2:]
                return out

            def _refused(self, kind):
                if stub.no_bucket:
                    status, code = 404, "NoSuchBucket"
                elif kind in stub.denied:
                    status, code = 403, "AccessDenied"
                else:
                    return False
                stub.refused.append(kind)
                self._reply(status, f"<Error><Code>{code}</Code><Message>{code}</Message></Error>".encode())
                return True

            def _object_headers(self, data):
                return [("ETag", f'"{_etag(data)}"'),
                        ("Last-Modified", "Mon, 01 Jan 2024 00:00:00 GMT"),
                        ("Accept-Ranges", "bytes")]

            def do_HEAD(self):
                key, _ = self._target()
                if self._refused("HEAD"):
                    return
                if "/" not in key.rstrip("/"):
                    return self._reply(200)
                data = stub.objects.get(key)
                if data is None:
                    return self._reply(404)
                self._reply(200, headers=self._object_headers(data) + [("Content-Length", str(len(data)))])

            def do_GET(self):
                key, query = self._target()
                listing = "list-type" in query or "/" not in key.rstrip("/")
                if self._refused("LIST" if listing else "GET"):
                    return
                if listing:
                    return self._list(key.rstrip("/"), query)
                data = stub.objects.get(key)
                if data is None:
                    return self._reply(404, b"<Error><Code>NoSuchKey</Code></Error>")
                wanted = self.headers.get("Range")
                if wanted:
                    start, end = wanted.split("=")[1].split("-")
                    part = data[int(start):int(end) + 1 if end else len(data)]
                    span = f"bytes {start}-{int(start) + len(part) - 1}/{len(data)}"
                    return self._reply(206, part, self._object_headers(data) + [("Content-Range", span)])
                self._reply(200, data, self._object_headers(data))

            def _list(self, bucket, query):
                prefix = query.get("prefix", [""])[0]
                delimiter = query.get("delimiter", [""])[0]
                contents, prefixes = [], set()
                wanted = f"{bucket}/{prefix}"
                for full, data in sorted(pair for pair in list(stub.objects.items())
                                         if pair[0].startswith(wanted)):
                    key = full.partition("/")[2]
                    rest = key[len(prefix):]
                    if delimiter and delimiter in rest:
                        prefixes.add(prefix + rest.split(delimiter)[0] + delimiter)
                    else:
                        contents.append(
                            f"<Contents><Key>{escape(key)}</Key><Size>{len(data)}</Size>"
                            f"<LastModified>2024-01-01T00:00:00Z</LastModified>"
                            f"<ETag>&quot;{_etag(data)}&quot;</ETag></Contents>")
                common = "".join(f"<CommonPrefixes><Prefix>{escape(p)}</Prefix></CommonPrefixes>"
                                 for p in sorted(prefixes))
                self._reply(200, (
                    f"<ListBucketResult><Name>{bucket}</Name><Prefix>{escape(prefix)}</Prefix>"
                    f"<KeyCount>{len(contents) + len(prefixes)}</KeyCount><IsTruncated>false</IsTruncated>"
                    f"{''.join(contents)}{common}</ListBucketResult>").encode())

            def do_PUT(self):
                key, query = self._target()
                data = self._body()
                if self._refused("PUT"):
                    return
                if stub.fail_puts:
                    return self._reply(403, b"<Error><Code>AccessDenied</Code><Message>denied</Message></Error>")
                if "partNumber" in query:
                    stub.parts.setdefault(query["uploadId"][0], {})[int(query["partNumber"][0])] = data
                elif "/" in key.rstrip("/") and not stub.drop_puts:
                    stub.objects[key] = data
                self._reply(200, headers=self._object_headers(data))

            def do_POST(self):
                key, query = self._target()
                self._body()
                if self._refused("POST"):
                    return
                bucket, _, name = key.partition("/")
                if "uploads" in query:
                    return self._reply(200, (
                        f"<InitiateMultipartUploadResult><Bucket>{bucket}</Bucket><Key>{escape(name)}</Key>"
                        f"<UploadId>{len(stub.parts)}</UploadId></InitiateMultipartUploadResult>").encode())
                stub.multiparts += 1
                parts = stub.parts.pop(query["uploadId"][0])
                stub.objects[key] = b"".join(parts[n] for n in sorted(parts))
                self._reply(200, (
                    f"<CompleteMultipartUploadResult><Key>{escape(name)}</Key>"
                    f"<ETag>&quot;done&quot;</ETag></CompleteMultipartUploadResult>").encode())

            def do_DELETE(self):
                key, _ = self._target()
                stub.objects.pop(key, None)
                self._reply(204)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda *args: None  # a client that was stopped mid-request
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.closing.set()
        self.server.shutdown()
        self.server.server_close()
