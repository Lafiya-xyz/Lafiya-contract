# Lafiya DID Method Specification — `did:pkh:stellar` (pre-alpha)

**Version:** 0.1 (pre-alpha)
**Status:** Draft
**Authors:** Lafiya core team
**Relates to:** [ADR-0013](../adr/0013-did-resolution-for-attesters.md)

---

## 1. Introduction

This document specifies how Lafiya maps Stellar attester addresses to W3C
Decentralised Identifiers (DIDs) and how those DIDs are resolved to DID
Documents.

The chosen method is **`did:pkh`** with the `eip155:stellar` chain namespace,
following the [PKH DID Method specification](https://github.com/w3c-ccg/did-pkh).
This method derives a DID directly from a public-key hash (a Stellar account
address), requiring no additional infrastructure.

> **Scope:** This spec covers attester DIDs only. Patient DIDs are out of scope
> for this document and for the contracts in this repository.

---

## 2. DID Syntax

```
did-pkh-stellar  = "did:pkh:eip155:stellar:" stellar-address
stellar-address  = 56 * base32-char   ; G... strkey, RFC 4648 without padding
```

**Example:**

```
did:pkh:eip155:stellar:GAHJJJKMOKYE4RVPZEWZTKH5FVI4PA3VL7GK2LFNUBSGBKM7SFGNUQ2
```

The network-qualified form `did:lafiya:pkh:<network>:<stellar-address>` (for
example `did:lafiya:pkh:testnet:G...`) names the same document and is preferred,
because it says which registry to query. The legacy form needs the network from
the resolution options.

---

## 3. CRUD Operations

### 3.1 Create

A `did:pkh:stellar` DID is **implicitly created** when the attester's address is
added to the `attester-registry` contract via `add_attester` or
`add_attester_with_info`. No separate DID registration call is required.

The DID is deterministic: given a Stellar address, the DID is
`did:pkh:eip155:stellar:<address>`.

### 3.2 Resolve

Given `did:pkh:eip155:stellar:<address>`, a resolver:

1. Decodes the address and rejects a bad checksum with `invalidDid`.
2. Reads `get_attester_status`, `get_attester_rotation`,
   `get_attester_trust_revoked_after` and `get_identity_key` from the network's
   `attester-registry`.
3. Derives the document from the address (see Section 4).
4. Sets the document metadata from the first matching row:

| On-chain state | `status` | `deactivated` |
|---|---|---|
| Enrolled and suspended | `suspended` | `true` |
| Enrolled and valid now | `active` | `false` |
| Enrolled, outside its validity window | `inactive` | `true` |
| Rotated to another key | `rotated` | `true` |
| Removed (trust-revocation time is set) | `removed` | `true` |
| Never added | error `notFound` | n/a |

**Document metadata:** `versionId` is the Stellar address. `nextVersionId` is the
successor address of a rotated attester; resolve the DID of that address to
follow the history. `identityKey` is the registry's identity key, which stays the
same across rotations. Failures return a `null` document and one of the errors
`invalidDid`, `methodNotSupported`, `notFound` or `internalError`.

### 3.3 Update

There is no explicit update operation for `did:pkh`. The DID and its
`verificationMethod` are bound to the Stellar address and do not change unless
the attester is removed and re-added with a new address (key rotation, see §5).

Attester metadata changes (`update_attester_info`) do not affect the DID
Document.

### 3.4 Deactivate

A DID is **deactivated** when either:
- `attester-registry::is_attester(<address>)` returns `false`
  (attester was never added or has been removed), or
- `attester-registry::get_attester_status(<address>).suspended == true`.

The resolver sets `"deactivated": true` in the DID Document metadata in both
cases. Deactivated DIDs must not be accepted as valid credential issuers by
verifiers.

---

## 4. DID Document

```json
{
  "@context": [
    "https://www.w3.org/ns/did/v1",
    "https://w3id.org/security/suites/ed25519-2020/v1"
  ],
  "id": "did:pkh:eip155:stellar:<stellar-address>",
  "verificationMethod": [
    {
      "id": "did:pkh:eip155:stellar:<stellar-address>#key-1",
      "type": "Ed25519VerificationKey2020",
      "controller": "did:pkh:eip155:stellar:<stellar-address>",
      "publicKeyMultibase": "<multibase-encoded Ed25519 public key>"
    }
  ],
  "assertionMethod": [
    "did:pkh:eip155:stellar:<stellar-address>#key-1"
  ],
  "authentication": [
    "did:pkh:eip155:stellar:<stellar-address>#key-1"
  ]
}
```

**Key derivation from Stellar address:**

A Stellar `G...` address encodes a 32-byte Ed25519 public key. Decoding:

1. Base32-decode (RFC 4648, no padding) the `G...` string → 35 bytes.
2. Byte 0: version byte (`0x30` for account).
3. Bytes 1–32: Ed25519 public key.
4. Bytes 33–34: CRC16 checksum (verified, not included in the key).
5. Prepend the Ed25519 multicodec prefix `0xed01` to bytes 1–32, as
   `Ed25519VerificationKey2020` requires, and multibase-encode the result with
   prefix `z` (base58btc) to produce `publicKeyMultibase` (`z6Mk...`).

---

## 5. Security Considerations

### Key compromise

`did:pkh` binds the DID to the Stellar address. If the attester's Stellar private
key is compromised:

- The attacker can sign VCs as that attester.
- The admin must call `remove_attester(<compromised-address>)` to deactivate the
  DID.
- The attester must generate a new Stellar keypair and be re-added with the new
  address.

This key-rotation gap (the window between compromise and deactivation) is an
accepted risk at pre-alpha scale. See ADR-0013 for the upgrade path to a method
supporting explicit key rotation.

### Suspension vs removal

- **Suspended** attesters have their DID deactivated (resolver returns
  `deactivated: true`) but remain in the registry. Reinstatement reactivates the
  DID.
- **Removed** attesters have their DID permanently deactivated for that address.
  Re-enrollment with the same address re-activates it.

---

## 6. Privacy Considerations

The DID Document contains only:
- The Stellar address (already public in the attester allowlist).
- The Ed25519 public key (derived from the address — also public).
- The `deactivated` flag (derived from on-chain state).

It does **not** contain the attester's real name, employer, license number, or
geographic region. The `license_hash` stored in `attester_info` is a hash of an
off-chain document — it is not included in the DID Document and does not reveal
any personal data.

---

## 7. Conformance

A conformant Lafiya DID resolver MUST:

- Accept DIDs matching `did:lafiya:pkh:<network>:G[A-Z2-7]{55}` and
  `did:pkh:eip155:stellar:G[A-Z2-7]{55}`.
- Query `attester-registry` on the network named by the DID or, for the legacy
  form, by the resolution options.
- Pass every vector in [`vectors/did/`](vectors/did/resolution-vectors.json).
- Return `deactivated: true` for suspended, removed or rotated attesters.
- Return an error document for addresses that have never been added.
- Derive `publicKeyMultibase` from the Stellar address as specified in §4.
- Not include any off-chain metadata (name, employer, license number) in the
  DID Document.

---

## 8. Reference Implementation

`resolveDid` in `packages/verifier-sdk/src/did.ts`.

---

## 9. Test Vectors

[`vectors/did/resolution-vectors.json`](vectors/did/resolution-vectors.json)
covers every state in Section 3.2 and every error, and is run by
`packages/verifier-sdk/test/did.test.ts`.
