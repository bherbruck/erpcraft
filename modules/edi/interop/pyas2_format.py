"""erpcraft's AS2 format layer against pyas2lib, file by file, as two
programs (README.md, "AS2 interoperability"). Not part of erpcraft or its
build: pyas2lib is GPL-3.0 and is installed apart.

Usage: python pyas2_format.py DIR TOOL
DIR holds rust/{cert,key}.pem and py/{cert,key}.pem (as2_tool make) and
payload.edi; TOOL is the example `as2_tool` (cargo build -p erpcraft-edi
--example as2_tool).
"""
import subprocess
import sys
import os

from pyas2lib import Message, Mdn, Organization, Partner

d, tool = sys.argv[1], sys.argv[2]
rd = lambda p: open(os.path.join(d, p), "rb").read()

PAYLOAD = (b"ISA*00*          *00*          *ZZ*PYSENDER       *ZZ*ERPCRAFT       "
           b"*261201*1200*U*00401*000000123*0*P*>~IEA*0*000000123~")

org = Organization(as2_name="PYAS2", sign_key=rd("py/key.pem") + rd("py/cert.pem"),
                   decrypt_key=rd("py/key.pem") + rd("py/cert.pem"))


def partner(**kw):
    return Partner(as2_name="ERPCRAFT", verify_cert=rd("rust/cert.pem"),
                   encrypt_cert=rd("rust/cert.pem"), validate_certs=False, **kw)


ok = True
# 1. pyas2lib sends, erpcraft opens.
for name, kw in [
    ("signed+encrypted aes256", dict(sign=True, encrypt=True, enc_alg="aes_256_cbc", digest_alg="sha256")),
    ("signed+encrypted+compressed aes128", dict(sign=True, encrypt=True, compress=True, enc_alg="aes_128_cbc")),
    ("signed only sha512", dict(sign=True, digest_alg="sha512")),
    ("encrypted only aes192", dict(encrypt=True, enc_alg="aes_192_cbc")),
    ("plain", dict()),
    ("oaep key transport", dict(sign=True, encrypt=True, enc_alg="aes_256_cbc", key_enc_alg="rsaes_oaep")),
]:
    msg = Message(org, partner(mdn_mode="SYNC", mdn_digest_alg="sha256", **kw))
    msg.build(PAYLOAD, filename="po.edi", content_type="application/edi-x12")
    with open(os.path.join(d, "in_headers"), "w") as f:
        for k, v in msg.headers.items():
            f.write(f"{k}: {v}\n")
    with open(os.path.join(d, "in_body"), "wb") as f:
        f.write(msg.content)
    r = subprocess.run([tool, "unpack", os.path.join(d, "in_headers"), os.path.join(d, "in_body"),
                        os.path.join(d, "rust/cert.pem"), os.path.join(d, "rust/key.pem"),
                        os.path.join(d, "py/cert.pem")], capture_output=True, text=True)
    theirs = msg.mic.decode() if msg.mic else None
    got = r.stdout.split("MIC: ")[1].split("\n")[0] if "MIC: " in r.stdout else None
    good = r.returncode == 0 and PAYLOAD.decode() in r.stdout and (theirs is None or got.split(",")[0] == theirs.split(",")[0])
    ok &= good
    print(f"py -> erpcraft, {name}: {'OK' if good else 'FAILED'} (their MIC {theirs}, ours {got}) {r.stderr[-300:] if not good else ''}")

# 2. erpcraft sends, pyas2lib opens and answers with an MDN, erpcraft reads it.
for mode in ["both", "all", "sign", "encrypt", "plain"]:
    out = os.path.join(d, "out")
    os.makedirs(out, exist_ok=True)
    r = subprocess.run([tool, "pack", os.path.join(d, "payload.edi"), os.path.join(d, "rust/cert.pem"),
                        os.path.join(d, "rust/key.pem"), os.path.join(d, "py/cert.pem"), out, mode],
                       capture_output=True, text=True)
    our_mic = r.stdout.split("MIC: ")[1].strip()
    headers = open(os.path.join(out, "headers"), "rb").read()
    extra = (b"AS2-From: ERPCRAFT\r\nAS2-To: PYAS2\r\nAS2-Version: 1.2\r\nMessage-ID: <t-" +
             mode.encode() + b"@erpcraft>\r\nDisposition-Notification-To: x@example.com\r\n"
             b"Disposition-Notification-Options: signed-receipt-protocol=optional, pkcs7-signature; "
             b"signed-receipt-micalg=optional, sha256\r\n")
    raw = extra + headers.replace(b"\n", b"\r\n") + b"\r\n" + open(os.path.join(out, "body"), "rb").read()
    msg = Message()
    status, exc, mdn = msg.parse(raw, find_org_cb=lambda h: org,
                                 find_partner_cb=lambda h: partner(sign=mode in ("both","all","sign"), encrypt=mode in ("both","all","encrypt"), mdn_mode="SYNC"))
    good = status == "processed" and msg.payload.get_payload(decode=True) == open(os.path.join(d, "payload.edi"), "rb").read()
    mic_match = msg.mic and msg.mic.decode().split(",")[0] == our_mic.split(",")[0]
    print(f"erpcraft -> py, {mode}: {'OK' if good else 'FAILED'} status={status} exc={exc} "
          f"their MIC {msg.mic} ours {our_mic} match={mic_match}")
    ok &= good and bool(mic_match)
    if mdn is not None:
        with open(os.path.join(d, "mdn_headers"), "w") as f:
            for k, v in mdn.headers.items():
                f.write(f"{k}: {v}\n")
        with open(os.path.join(d, "mdn_body"), "wb") as f:
            f.write(mdn.content)
        r = subprocess.run([tool, "mdn", os.path.join(d, "mdn_headers"), os.path.join(d, "mdn_body"),
                            os.path.join(d, "py/cert.pem")], capture_output=True, text=True)
        signed = mode in ("both", "all", "sign")
        good = r.returncode == 0 and "failure: None" in r.stdout and (our_mic.split(",")[0] in r.stdout or not signed)
        ok &= good
        print(f"  pyas2lib's MDN read by erpcraft: {'OK' if good else 'FAILED'} {r.stdout[-400:] if not good else ''}{r.stderr[-300:]}")

print("ALL OK" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
