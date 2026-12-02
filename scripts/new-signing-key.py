#!/usr/bin/env python3
"""Prints a new Stellar keypair for BLOCRA_SIGNING_SECRET.

The secret seed (S...) goes in the backend's BLOCRA_SIGNING_SECRET and
nowhere else. The public key (G...) is what reports are verified against:
publish it (blocra-cli's defaults.json, the website) so anyone can check
BlocRA's reports. Needs only Python 3 and the `cryptography` package for
the public key; without it, only the seed is printed and the backend shows
the public key at /api/attestation/key.
"""
import base64
import os
import struct


def crc16_xmodem(data: bytes) -> int:
    crc = 0
    for byte in data:
        crc ^= byte << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) if crc & 0x8000 else crc << 1
            crc &= 0xFFFF
    return crc


def strkey(version: int, payload: bytes) -> str:
    body = bytes([version]) + payload
    return base64.b32encode(body + struct.pack("<H", crc16_xmodem(body))).decode()


seed = os.urandom(32)
print("BLOCRA_SIGNING_SECRET=" + strkey(18 << 3, seed))
try:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

    public = Ed25519PrivateKey.from_private_bytes(seed).public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
    print("Public key (share this): " + strkey(6 << 3, public))
except ImportError:
    print("Public key: shown at /api/attestation/key once the backend runs with this secret.")
