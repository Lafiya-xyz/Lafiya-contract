# LRC-2 — Selective-Disclosure Record Commitment

- **Status:** Normative
- **Version:** 2 (`0x02`)
- **Related:** ADR-0023 (`docs/adr/0023-lrc2-selective-disclosure.md`), LRC-1 (`docs/adr/0008-record-commitment-canonicalization.md`)
- **Reference implementations:** `crates/lafiya-commitment/src/lrc2.rs` (Rust),
  `crates/lafiya-commitment/reference-ts/lrc2.ts` (TypeScript),
  `crates/lafiya-commitment/reference-py/lrc2.py` (Python)
- **Test vectors:** `crates/lafiya-commitment/vectors/lrc2-test-vectors.json`

## 1. Scope

LRC-2 extends LRC-1 with per-field salts and an independent leaf hash per
field, so a holder can disclose an arbitrary subset of fields and a verifier
can check those fields against the attested 32-byte root without learning
anything about the undisclosed fields beyond their leaf hashes.

The on-chain slot is unchanged: the root is a 32-byte value stored via
`attest(attester, root)`. The version byte `0x02` is carried by the
application layer (e.g. the QR payload) and is **not** mixed into the root.

## 2. Notation

- `||` — byte concatenation.
- `u8(n)` — one byte, unsigned.
- `u32be(n)` — four bytes, unsigned, big-endian.
- `SHA-256(x)` — 32-byte digest of `x`.
- `hex(x)` — lowercase hexadecimal, two characters per byte.
- All integers are unsigned unless stated otherwise.

## 3. Field encoding (`encode_lrc1`)

A single field is encoded exactly as in LRC-1 (normative reference: the LRC-1
specification). The tag byte is followed by the value:

| Tag  | Kind   | Encoding                                              |
|------|--------|-------------------------------------------------------|
| 0x00 | Absent | tag only                                              |
| 0x01 | Null   | tag only                                              |
| 0x10 | Text   | `u32be(len)` + UTF-8 bytes (callers MUST supply NFC)  |
| 0x11 | Int64  | 8-byte big-endian two's-complement signed integer     |
| 0x12 | Bool   | one byte: `0x00` false, `0x01` true                   |
| 0x13 | Bytes  | `u32be(len)` + raw bytes                              |

`encode_lrc1(field_i)` is the encoding of the single field `field_i` in
isolation (not the concatenation of the record).

## 4. Domain tags

Domain-separation tags are ASCII byte strings, used verbatim with no length
prefix and no terminator:

```
DOMAIN_LEAF = "lafiya:lrc2:leaf"   (16 bytes)
DOMAIN_ROOT = "lafiya:lrc2:root"   (16 bytes)
```

## 5. Leaf hash

For field index `i` (`0 <= i <= 255`), 32-byte salt `salt_i`, and field value
`field_i`:

```
leaf_i = SHA-256( DOMAIN_LEAF || u8(i) || salt_i[32] || encode_lrc1(field_i) )
```

- `i` is the zero-based schema position of the field, encoded as one byte.
- `salt_i` is exactly 32 bytes, generated uniformly at random at record
  creation time and kept secret by the holder.
- The index byte prevents two fields with equal values from colliding even if
  their salts were equal.

## 6. Root commitment

Given `n` fields (`1 <= n <= 256`) with leaves in ascending schema order:

```
root = SHA-256( DOMAIN_ROOT || leaf_0 || leaf_1 || ... || leaf_{n-1} )
```

Leaves are concatenated in schema order; they are **not** sorted. The root is
the 32-byte value attested on-chain.

## 7. Disclosure package

A disclosure package consists of:

- `root` — the attested 32-byte commitment;
- `disclosures` — a set of `(index, salt, field)` tuples, one per disclosed
  field, with distinct indices;
- `undisclosed_leaves` — the raw 32-byte leaf hashes of the undisclosed
  fields, in ascending index order.

### 7.1 Verification

A verifier MUST:

1. Reject if `len(disclosures) + len(undisclosed_leaves) == 0` or `> 256`.
2. Reject if any two disclosures share an index.
3. Recompute `leaf = make_leaf(index, salt, field)` for each disclosure.
4. Assign the undisclosed leaves to the indices in `0..total` not present in
   the disclosed set, in ascending order; reject if the counts do not match.
5. Recompute `root' = make_root(leaves in ascending index order)`.
6. Accept iff `root' == root` (constant-time comparison).

The verifier MUST additionally confirm that `root` carries a valid on-chain
attestation via `attestation-registry.get_attestation`.

## 8. ABNF

```abnf
lrc2-leaf   = domain-leaf index salt field-encoding
domain-leaf = %s"lafiya:lrc2:leaf"
domain-root = %s"lafiya:lrc2:root"
index       = OCTET
salt        = 32OCTET
root        = SHA-256( domain-root 1*256leaf )

field-encoding = absent / null / text / int64 / bool / bytes
absent         = %x00
null           = %x01
text           = %x10 u32be *OCTET
int64          = %x11 8OCTET
bool           = %x12 (%x00 / %x01)
bytes          = %x13 u32be *OCTET
u32be          = 4OCTET
```

## 9. CBOR representation (informative)

Where a disclosure package is serialized as CBOR (RFC 8949), it uses a
definite-length map with the following keys:

```
{
  "v":   2,                       ; uint, LRC-2 version
  "root": h'<32 bytes>',          ; bstr
  "d": [                          ; array of disclosed entries
    { "i": <uint>, "s": h'<32>', "f": <field> }
  ],
  "u": [ h'<32 bytes>', ... ]     ; undisclosed leaves, ascending index
}
```

Field values in `"f"` use the LRC-1 tag byte as a CBOR byte string of the
`encode_lrc1` output, so the byte-level encoding is identical to section 3.

## 10. Test vectors

`crates/lafiya-commitment/vectors/lrc2-test-vectors.json` contains positive
vectors (`fields`, `salts_hex`, `leaves_hex`, `root_hex`) and negative vectors
(`negative_vectors`) that MUST be rejected by a conforming verifier. The
vectors are generated from the Rust implementation and verified in the Rust,
TypeScript, and Python test suites.
