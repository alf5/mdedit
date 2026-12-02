#!/usr/bin/env python3
"""Make the signed PDFs the signature tests read, signed by openssl rather
than by mdedit, so checking is tested against an independent signer.

Run from this folder: python3 make.py. Needs openssl. The keys are
throwaway test keys made fresh each run; the PDFs are committed, so the
tests themselves need nothing.
"""
import os
import subprocess
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
HOLE = 8192  # bytes of signature room (hex digits: twice this)


def run(*args):
    subprocess.run(args, check=True, capture_output=True)


def pdf(objects, root=1):
    """A PDF from numbered object bodies (bytes), with a classic xref."""
    out = bytearray(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for i, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % i + body + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f\r\n" % (len(objects) + 1)
    for o in offsets:
        out += b"%010d 00000 n\r\n" % o
    out += b"trailer\n<< /Size %d /Root %d 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (
        len(objects) + 1,
        root,
        xref,
    )
    return bytes(out)


def stream(data, extra=b""):
    return b"<< %s/Length %d >>\nstream\n" % (extra, len(data)) + data + b"\nendstream"


def signed(key, cert, name, certify=None):
    """One page saying "Contract", signed (and certified with P=certify)."""
    content = b"BT /F1 24 Tf 72 700 Td (Contract) Tj ET"
    ref = b""
    if certify:
        ref = (
            b"/Reference [<< /Type /SigRef /TransformMethod /DocMDP "
            b"/TransformParams << /Type /TransformParams /P %d /V /1.2 >> >>]" % certify
        )
    sig = (
        b"<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached "
        b"/ByteRange [0 0000000000 0000000000 0000000000] "
        b"/M (D:20261202162000+10'00') /Reason (I approve this document) "
        b"/Location (Brisbane) " + ref + b" /Contents <" + b"0" * (2 * HOLE) + b"> >>"
    )
    perms = b" /Perms << /DocMDP 7 0 R >>" if certify else b""
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] /SigFlags 3 >>"
        + perms
        + b" >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R "
        b"/Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>",
        stream(content),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Type /Annot /Subtype /Widget /FT /Sig /T (Signature1) /Rect [0 0 0 0] "
        b"/F 132 /P 3 0 R /V 7 0 R >>",
        sig,
    ]
    data = bytearray(pdf(objects))
    # The hole is the hex string itself, brackets included.
    lt = data.index(b"/Contents <" + b"0" * 16) + len(b"/Contents ")
    gt = data.index(b">", lt) + 1
    ranges = b"0 %010d %010d %010d" % (lt, gt, len(data) - gt)
    at = data.index(b"0 0000000000 0000000000 0000000000")
    data[at : at + len(ranges)] = ranges
    with tempfile.TemporaryDirectory() as tmp:
        part = os.path.join(tmp, "signed-part")
        der = os.path.join(tmp, "sig.der")
        with open(part, "wb") as f:
            f.write(bytes(data[:lt]) + bytes(data[gt:]))
        run(
            "openssl", "cms", "-sign", "-binary", "-in", part, "-signer", cert,
            "-inkey", key, "-outform", "DER", "-out", der, "-md", "sha256",
            "-nosmimecap",
        )
        sigbytes = open(der, "rb").read()
    assert len(sigbytes) <= HOLE
    hexsig = sigbytes.hex().upper().encode().ljust(2 * HOLE, b"0")
    data[lt + 1 : gt - 1] = hexsig
    with open(os.path.join(HERE, name), "wb") as f:
        f.write(bytes(data))


def identity(tmp, kind, cn):
    key = os.path.join(tmp, kind + ".key")
    cert = os.path.join(tmp, kind + ".pem")
    if kind == "rsa":
        run("openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", key)
    else:
        run("openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", key)
    run(
        "openssl", "req", "-x509", "-new", "-key", key, "-out", cert, "-days", "3650",
        "-subj", "/CN=%s/O=mdedit tests/emailAddress=signer@example.org" % cn,
        "-addext", "keyUsage=critical,digitalSignature,nonRepudiation",
    )
    return key, cert


with tempfile.TemporaryDirectory() as tmp:
    rsa = identity(tmp, "rsa", "Test Signer")
    ec = identity(tmp, "ec", "Elliptic Signer")
    signed(*rsa, "signed-rsa.pdf")
    signed(*ec, "signed-ec.pdf")
    signed(*rsa, "certified-p1.pdf", certify=1)
    signed(*rsa, "certified-p2.pdf", certify=2)
