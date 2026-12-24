#!/usr/bin/env python3
"""Ed25519 release checksum signing and verification tool for Ratrix.

Uses the stdlib plus the system `openssl` CLI (RFC 8410 Ed25519 `-rawin`) so no
third-party Python packages are required on CI runners.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import os
import pathlib
import subprocess
import sys
import tempfile


SIGNATURE_HEADER = "# ratrix-ed25519-v1"
# RFC 8410 ASN.1 SubjectPublicKeyInfo prefix for a raw 32-byte Ed25519 public key.
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def _run_openssl(args: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["openssl", *args],
        capture_output=True,
        check=False,
    )


def decode_private_key_pem(raw: str) -> bytes:
    """Decode raw PEM or base64-encoded PEM without ever echoing secret material."""
    cleaned = raw.replace("\r\n", "\n").strip()
    if not cleaned:
        raise ValueError("Invalid RELEASE_ED25519_PRIVATE_KEY format (key content redacted)")

    if cleaned.startswith("-----BEGIN PRIVATE KEY-----"):
        pem_bytes = (cleaned + "\n").encode("ascii", errors="strict")
    else:
        compact = "".join(cleaned.split())
        try:
            decoded = base64.b64decode(compact, validate=True)
        except (binascii.Error, ValueError) as exc:
            raise ValueError(
                "Invalid RELEASE_ED25519_PRIVATE_KEY format (key content redacted)"
            ) from exc
        normalized = decoded.replace(b"\r\n", b"\n").strip()
        if not normalized.startswith(b"-----BEGIN PRIVATE KEY-----"):
            raise ValueError(
                "Invalid RELEASE_ED25519_PRIVATE_KEY format (key content redacted)"
            )
        pem_bytes = normalized + b"\n"

    if b"-----END PRIVATE KEY-----" not in pem_bytes:
        raise ValueError("Invalid RELEASE_ED25519_PRIVATE_KEY format (key content redacted)")
    return pem_bytes


def extract_raw_pubkey_from_priv(priv_pem_path: pathlib.Path) -> bytes:
    """Return the raw 32-byte Ed25519 public key derived from a PKCS#8 PEM private key."""
    res = _run_openssl(["pkey", "-in", str(priv_pem_path), "-pubout", "-outform", "DER"])
    if res.returncode != 0:
        raise ValueError("Failed to derive Ed25519 public key from private key (key content redacted)")
    der = res.stdout
    if len(der) != 44 or not der.startswith(ED25519_SPKI_PREFIX):
        raise ValueError("Provided private key is not a valid Ed25519 PKCS#8 key")
    return der[12:]


def build_spki_der_from_raw(raw_pubkey: bytes) -> bytes:
    """Wrap a raw 32-byte Ed25519 public key in an RFC 8410 SPKI DER envelope."""
    if len(raw_pubkey) != 32:
        raise ValueError(f"Expected 32-byte Ed25519 public key, got {len(raw_pubkey)} bytes")
    return ED25519_SPKI_PREFIX + raw_pubkey


def parse_signature_file(sig_text: str) -> bytes:
    """Parse a `# ratrix-ed25519-v1` detached signature file into 64 raw bytes."""
    lines = [line.strip() for line in sig_text.splitlines() if line.strip()]
    if len(lines) != 2 or lines[0] != SIGNATURE_HEADER:
        raise ValueError(f"Invalid signature format: expected header '{SIGNATURE_HEADER}' and one base64 line")
    try:
        sig_bytes = base64.b64decode(lines[1], validate=True)
    except (binascii.Error, ValueError) as exc:
        raise ValueError("Invalid base64 encoding in signature file") from exc
    if len(sig_bytes) != 64:
        raise ValueError(f"Expected 64-byte Ed25519 signature, got {len(sig_bytes)} bytes")
    return sig_bytes


def sign_file(input_path: pathlib.Path, output_sig_path: pathlib.Path, priv_key_raw: str) -> str:
    """Sign `input_path` using Ed25519 rawin, self-verify, write `.sig`, and return pubkey b64."""
    pem_bytes = decode_private_key_pem(priv_key_raw)
    if not input_path.is_file():
        raise ValueError(f"Input file not found: {input_path}")

    with tempfile.TemporaryDirectory() as tmp:
        os.chmod(tmp, 0o700)
        tmp_path = pathlib.Path(tmp)
        priv_path = tmp_path / "priv.pem"
        pub_der_path = tmp_path / "pub.der"
        sig_bin_path = tmp_path / "sig.bin"

        fd = os.open(priv_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.write(fd, pem_bytes)
        finally:
            os.close(fd)

        raw_pubkey = extract_raw_pubkey_from_priv(priv_path)
        pub_der_path.write_bytes(build_spki_der_from_raw(raw_pubkey))

        sign_res = _run_openssl(
            [
                "pkeyutl",
                "-sign",
                "-inkey",
                str(priv_path),
                "-rawin",
                "-in",
                str(input_path),
                "-out",
                str(sig_bin_path),
            ]
        )
        if sign_res.returncode != 0:
            raise ValueError("OpenSSL Ed25519 signing failed (key content redacted)")

        sig_bytes = sig_bin_path.read_bytes()
        if len(sig_bytes) != 64:
            raise ValueError(f"Unexpected Ed25519 signature length: {len(sig_bytes)}")

        verify_res = _run_openssl(
            [
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(pub_der_path),
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                str(input_path),
                "-sigfile",
                str(sig_bin_path),
            ]
        )
        if verify_res.returncode != 0:
            raise ValueError("Self-verification of generated Ed25519 signature failed")

    encoded_sig = base64.b64encode(sig_bytes).decode("ascii")
    output_sig_path.write_text(f"{SIGNATURE_HEADER}\n{encoded_sig}\n", encoding="utf-8", newline="\n")
    return base64.b64encode(raw_pubkey).decode("ascii")


def verify_file(input_path: pathlib.Path, sig_path: pathlib.Path, pubkey_b64: str) -> None:
    """Verify detached `# ratrix-ed25519-v1` signature against a 32-byte base64 public key."""
    if not input_path.is_file():
        raise ValueError(f"Input file not found: {input_path}")
    if not sig_path.is_file():
        raise ValueError(f"Signature file not found: {sig_path}")

    sig_bytes = parse_signature_file(sig_path.read_text(encoding="utf-8"))
    try:
        raw_pubkey = base64.b64decode(pubkey_b64.strip(), validate=True)
    except (binascii.Error, ValueError) as exc:
        raise ValueError("Invalid base64 encoding for public key") from exc
    spki_der = build_spki_der_from_raw(raw_pubkey)

    with tempfile.TemporaryDirectory() as tmp:
        os.chmod(tmp, 0o700)
        tmp_path = pathlib.Path(tmp)
        pub_der_path = tmp_path / "pub.der"
        sig_bin_path = tmp_path / "sig.bin"
        pub_der_path.write_bytes(spki_der)
        sig_bin_path.write_bytes(sig_bytes)

        res = _run_openssl(
            [
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(pub_der_path),
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                str(input_path),
                "-sigfile",
                str(sig_bin_path),
            ]
        )
        if res.returncode != 0:
            raise ValueError("Ed25519 signature verification failed")


def generate_keypair(out_key_path: pathlib.Path) -> str:
    """Generate a 0o600 Ed25519 PKCS#8 PEM private key and return raw pubkey base64."""
    with tempfile.TemporaryDirectory() as tmp:
        os.chmod(tmp, 0o700)
        tmp_key = pathlib.Path(tmp) / "ed25519.pem"
        gen = _run_openssl(["genpkey", "-algorithm", "ED25519", "-out", str(tmp_key)])
        if gen.returncode != 0:
            raise ValueError(f"openssl genpkey failed: {gen.stderr.decode(errors='replace').strip()}")
        raw_pub = extract_raw_pubkey_from_priv(tmp_key)
        pem_bytes = tmp_key.read_bytes()

    out_key_path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(out_key_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, pem_bytes)
    finally:
        os.close(fd)
    return base64.b64encode(raw_pub).decode("ascii")


def run_self_test() -> None:
    passed = 0
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = pathlib.Path(tmp)
        key_a = tmp_path / "key_a.pem"
        key_b = tmp_path / "key_b.pem"
        pub_a = generate_keypair(key_a)
        pub_b = generate_keypair(key_b)
        assert len(base64.b64decode(pub_a)) == 32
        passed += 1

        sums = tmp_path / "SHA256SUMS.txt"
        sums.write_text(f"{'a' * 64}  ratrix-v0.4.7-x86_64-windows-setup.exe\n", encoding="utf-8")
        sig_raw = tmp_path / "raw.sig"
        sig_b64 = tmp_path / "b64.sig"

        # 1. Raw PEM signing + verification
        raw_pem = key_a.read_text(encoding="utf-8")
        derived_pub = sign_file(sums, sig_raw, raw_pem)
        assert derived_pub == pub_a
        verify_file(sums, sig_raw, pub_a)
        passed += 1

        # 2. Base64-encoded CRLF PEM signing + verification
        b64_pem = base64.b64encode(raw_pem.replace("\n", "\r\n").encode("ascii")).decode("ascii")
        derived_pub_b64 = sign_file(sums, sig_b64, b64_pem)
        assert derived_pub_b64 == pub_a
        verify_file(sums, sig_b64, pub_a)
        passed += 1

        # 3. Tampered checksum file fails verification
        tampered_sums = tmp_path / "SHA256SUMS.tampered"
        tampered_sums.write_text(
            f"{'b' * 64}  ratrix-v0.4.7-x86_64-windows-setup.exe\n", encoding="utf-8"
        )
        try:
            verify_file(tampered_sums, sig_raw, pub_a)
            raise AssertionError("Expected failure on tampered SHA256SUMS.txt")
        except ValueError:
            passed += 1

        # 4. Tampered signature fails verification
        sig_bytes = bytearray(parse_signature_file(sig_raw.read_text(encoding="utf-8")))
        sig_bytes[0] ^= 0xFF
        tampered_sig = tmp_path / "tampered.sig"
        tampered_sig.write_text(
            f"{SIGNATURE_HEADER}\n{base64.b64encode(bytes(sig_bytes)).decode('ascii')}\n",
            encoding="utf-8",
        )
        try:
            verify_file(sums, tampered_sig, pub_a)
            raise AssertionError("Expected failure on tampered signature")
        except ValueError:
            passed += 1

        # 5. Wrong public key fails verification
        try:
            verify_file(sums, sig_raw, pub_b)
            raise AssertionError("Expected failure with wrong public key")
        except ValueError:
            passed += 1

        # 6. Invalid key material never leaks secret sentinel
        sentinel = "PRIVATE_KEY_SENTINEL_MUST_NOT_LEAK_99"
        try:
            decode_private_key_pem(sentinel)
            raise AssertionError("Expected ValueError for invalid private key")
        except ValueError as exc:
            assert sentinel not in str(exc), "Private key sentinel leaked in error message"
            passed += 1

    print(f"sign_checksums.py --self-test: ALL PASSED ({passed}/{passed})")


def main() -> int:
    parser = argparse.ArgumentParser(description="Sign and verify Ratrix SHA256SUMS.txt with Ed25519.")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true", help="Run deterministic self-tests.")
    mode.add_argument("--keygen", action="store_true", help="Generate an Ed25519 signing keypair.")
    mode.add_argument("--sign", type=pathlib.Path, help="Sign the specified checksum file.")
    mode.add_argument("--verify", type=pathlib.Path, help="Verify the specified checksum file.")

    parser.add_argument("--out-key", type=pathlib.Path, help="Output private key path for --keygen.")
    parser.add_argument("--out", type=pathlib.Path, help="Output signature path for --sign.")
    parser.add_argument("--sig", type=pathlib.Path, help="Detached signature path for --verify.")
    parser.add_argument("--pubkey-b64", help="Base64 32-byte raw Ed25519 public key for --verify.")
    args = parser.parse_args()

    try:
        if args.self_test:
            run_self_test()
        elif args.keygen:
            if not args.out_key:
                parser.error("--out-key is required with --keygen")
            pub_b64 = generate_keypair(args.out_key)
            print(f"Generated private key: {args.out_key} (mode 0600)")
            print(f"RATRIX_RELEASE_PUBLIC_KEY_B64={pub_b64}")
        elif args.sign:
            if not args.out:
                parser.error("--out is required with --sign")
            priv_raw = os.environ.get("RELEASE_ED25519_PRIVATE_KEY", "")
            pub_b64 = sign_file(args.sign, args.out, priv_raw)
            print(f"Signed and self-verified {args.sign} -> {args.out} (pubkey_b64={pub_b64})")
        elif args.verify:
            if not args.sig or not args.pubkey_b64:
                parser.error("--sig and --pubkey-b64 are required with --verify")
            verify_file(args.verify, args.sig, args.pubkey_b64)
            print(f"Verified Ed25519 signature for {args.verify}")
    except (OSError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
