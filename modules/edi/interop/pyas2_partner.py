"""An AS2 partner played by pyas2lib, for the interoperability run of
README.md ("AS2 interoperability"). Not part of erpcraft or its build:
pyas2lib is GPL-3.0, so it is installed apart (pip install pyas2lib) and
run as a separate program that erpcraft only talks to over HTTP.

    python pyas2_partner.py PORT OUR_ID OUR_KEY_AND_CERT_PEM ERPCRAFT_ID ERPCRAFT_CERT_PEM

It serves:
- POST /as2: a message from erpcraft, opened, answered with a signed
  synchronous receipt (or posted to the Receipt-Delivery-Option address);
- GET /send?to=URL[&async=URL]: sends erpcraft a signed, encrypted and
  compressed X12 order, and answers with what erpcraft's receipt said;
- GET /status: what was received and every receipt read, as JSON.
"""
import json
import sys
import threading
import urllib.parse
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from pyas2lib import Mdn, Message, Organization, Partner

port, our_id, our_pem_path, their_id, their_cert_path = sys.argv[1:6]
our_pem = open(our_pem_path, "rb").read()
their_cert = open(their_cert_path, "rb").read()

org = Organization(as2_name=our_id, sign_key=our_pem, decrypt_key=our_pem)


def partner(**kw):
    return Partner(
        as2_name=their_id, verify_cert=their_cert, encrypt_cert=their_cert,
        validate_certs=False, sign=True, encrypt=True, enc_alg="aes_256_cbc",
        digest_alg="sha256", mdn_digest_alg="sha256", **kw)


def order(n):
    """An X12 order of Baxter's, numbered n."""
    return (
        "ISA*00*          *00*          *ZZ*BAXTERSUPPLY   *ZZ*CEDARHOLLOW    "
        f"*261214*1200*U*00401*{n:09d}*0*P*>~"
        f"GS*PO*BAXTERSUPPLY*CEDARHOLLOW*20261214*1200*{n}*X*004010~"
        f"ST*850*0001~BEG*00*SA*PY-{n}**20261214~"
        f"PO1*1*2*CA*12.00**UP*10400001000202~CTT*1~SE*5*0001~GE*1*{n}~IEA*1*{n:09d}~"
    ).encode()

state = {"received": [], "receipts": [], "sent": {}}
lock = threading.Lock()


def raw(headers, body):
    head = "".join(f"{k}: {v}\r\n" for k, v in headers.items())
    return head.encode() + b"\r\n" + body


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def answer(self, code, body, content_type="application/json", headers=None):
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        content = raw(dict(self.headers.items()), body)
        if self.path.startswith("/mdn"):
            # An asynchronous receipt from erpcraft.
            mdn = Mdn()
            status, detail = mdn.parse(content, lambda mid, rcpt: state["sent"].get(mid))
            with lock:
                state["receipts"].append({"async": True, "status": status, "detail": detail,
                                          "original": mdn.orig_message_id})
            return self.answer(200, b"{}")
        message = Message()
        status, exc, mdn = message.parse(
            content, find_org_cb=lambda h: org,
            find_partner_cb=lambda h: partner(mdn_mode="SYNC"))
        with lock:
            state["received"].append({
                "status": status, "error": str(exc[0]) if exc and exc[0] else None,
                "payload": message.payload.get_payload(decode=True).decode("latin-1")
                if message.payload is not None else None,
                "signed": message.signed, "encrypted": message.encrypted,
                "compressed": message.compressed,
                "mic": message.mic.decode() if message.mic else None,
            })
        if mdn is None:
            return self.answer(200, b"")
        if mdn.mdn_mode == "ASYNC":
            url = self.headers.get("Receipt-Delivery-Option")
            request = urllib.request.Request(url, data=mdn.content, headers=mdn.headers,
                                             method="POST")
            self.answer(200, b"")
            try:
                urllib.request.urlopen(request, timeout=30).read()
            except urllib.error.HTTPError as e:
                print("async receipt refused:", e.code, e.read(), flush=True)
            return
        self.answer(200, mdn.content, mdn.headers.get("Content-Type"),
                    {k: v for k, v in mdn.headers.items() if k.lower() != "content-type"})

    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        if url.path == "/status":
            with lock:
                return self.answer(200, json.dumps(state, default=str).encode())
        if url.path != "/send":
            return self.answer(404, b"{}")
        query = urllib.parse.parse_qs(url.query)
        to = query["to"][0]
        async_url = query.get("async", [None])[0]
        sender = Organization(as2_name=our_id, sign_key=our_pem, decrypt_key=our_pem,
                              mdn_url=async_url) if async_url else org
        msg = Message(sender, partner(compress=True, mdn_mode="ASYNC" if async_url else "SYNC"))
        with lock:
            n = 731 + len(state["sent"])
        msg.build(order(n), filename=f"po{n}.x12", content_type="application/edi-x12")
        with lock:
            state["sent"][msg.message_id] = msg
        request = urllib.request.Request(to, data=msg.content, headers=msg.headers,
                                         method="POST")
        response = urllib.request.urlopen(request, timeout=60)
        body = response.read()
        result = {"http": response.status, "message_id": msg.message_id}
        if not async_url:
            content = raw(dict(response.headers.items()), body)
            status, detail = Mdn().parse(content, lambda mid, rcpt: msg)
            result.update(status=status, detail=detail)
            with lock:
                state["receipts"].append({"async": False, "status": status, "detail": detail,
                                          "original": msg.message_id})
        self.answer(200, json.dumps(result).encode())


ThreadingHTTPServer(("127.0.0.1", int(port)), Handler).serve_forever()
