#!/usr/bin/env python3
"""Generate the consent-token and status-list vectors in docs/specs/vectors.

Specs: docs/specs/consent-token-v1.md, docs/specs/status-list-integrity.md.
Synthetic inputs only. Stdlib only. Run: python3 scripts/gen_registry_vectors.py
"""
import hashlib
import json
import struct

from gen_dispute_vectors import OUT, PUBNET, TESTNET, account, contract

CONSENT_DOMAIN = b"lafiya-consent-token-v1"


def sha(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def consent(name, network=TESTNET, cid=bytes(range(32)), attester=bytes([0x11] * 32),
            record=bytes([0xAB] * 32), nonce=bytes([0x22] * 32),
            expires_at=1_700_000_000, attestation_expires_at=1_710_000_000):
    c_str, c_xdr = contract(cid)
    a_str, a_xdr = account(attester)
    preimage = (CONSENT_DOMAIN + sha(network.encode()) + c_xdr + record + a_xdr + nonce
                + struct.pack(">QQ", expires_at, attestation_expires_at))
    return {
        "name": name,
        "network_passphrase": network,
        "contract": c_str,
        "record_hash_hex": record.hex(),
        "attester": a_str,
        "nonce_hex": nonce.hex(),
        "expires_at": str(expires_at),
        "attestation_expires_at": str(attestation_expires_at),
        "preimage_hex": preimage.hex(),
        "digest_hex": sha(preimage).hex(),
    }


def status_list(name, segments):
    level = commitments = [sha(struct.pack(">I", i) + s) for i, s in enumerate(segments)]
    while len(level) > 1:
        level = [sha(b"\x01" + b"".join(level[i:i + 2])) if i + 1 < len(level) else level[i]
                 for i in range(0, len(level), 2)]
    return {
        "name": name,
        "segments_hex": [s.hex() for s in segments],
        "commitments_hex": [c.hex() for c in commitments],
        "root_hex": level[0].hex(),
    }


def write(name, doc):
    path = OUT.with_name(name)
    path.write_text(json.dumps(doc, indent=2) + "\n")
    print(f"wrote {path}")


def main() -> None:
    write("consent-token-v1-vectors.json", {
        "domain": CONSENT_DOMAIN.decode(),
        "vectors": [
            consent("testnet-basic"),
            consent("other-network", network=PUBNET),
            consent("other-contract", cid=bytes([0xFF] * 32)),
            consent("other-attester", attester=bytes([0x33] * 32)),
            consent("other-nonce", nonce=bytes([0x44] * 32)),
        ],
    })
    write("status-list-vectors.json", {
        "vectors": [
            status_list("one-segment", [b"\x00\x01"]),
            status_list("two-segments", [b"\x00\x01", b"\xff"]),
            status_list("three-segments-unpaired", [b"\x00\x01", b"\xff", b""]),
            status_list("five-segments", [bytes([i]) * 4 for i in range(5)]),
        ],
    })


if __name__ == "__main__":
    main()
