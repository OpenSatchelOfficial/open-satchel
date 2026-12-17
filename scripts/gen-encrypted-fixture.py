#!/usr/bin/env python3
"""Encrypts the made-up sample invoice for the AES-256 tests.

Run scripts/gen-test-fixtures.mjs first. Needs pypdf and cryptography.
Every run gives different bytes (random salts); the tests do not mind.
"""
from pathlib import Path

from pypdf import PdfReader, PdfWriter

root = Path(__file__).resolve().parent.parent
writer = PdfWriter(clone_from=PdfReader(root / "test-files/fidelity/sample-invoice.pdf"))
writer.encrypt("user-pass-123", "owner-pass-456", algorithm="AES-256")
out = root / "test-pdfs/roundtrip/encrypt-test-aes256.pdf"
out.parent.mkdir(parents=True, exist_ok=True)
writer.write(out)
print(out.relative_to(root))
