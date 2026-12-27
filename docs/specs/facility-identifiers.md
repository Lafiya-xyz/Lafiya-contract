# Facility identifiers

How national facility codes (for example Nigeria's HFR codes) map to on-chain ids. The
contract accepts only normalized input. `lafiya-cli` and verifier SDK users
normalize first, with helpers that must agree with the
[test vectors](https://github.com/Lafiya-xyz/Lafiya-contract/blob/main/docs/specs/vectors/facility-code-vectors.json).

## 1. Normalization

Apply to the jurisdiction, issuing authority and facility code, in this order:

1. Apply Unicode NFKC.
2. Remove ASCII whitespace (U+0009 to U+000D and U+0020).
3. Reject the value if any non-ASCII character remains. This comes before uppercasing,
   because uppercasing `ß` yields the ASCII string `SS`.
4. Uppercase `a` to `z`.
5. Facility code only: remove every leading `CC-`, where `CC` is the jurisdiction's
   country. The country is hashed separately.
6. Reject the value unless it matches:

| Field | Pattern | Length |
|---|---|---|
| Jurisdiction | `[A-Z]{2}(-[A-Z0-9]{1,3})?` (ISO 3166-1 or 3166-2) | 2 to 6 |
| Issuing authority | `[A-Z0-9]+([-/][A-Z0-9]+)*` | 1 to 64 |
| Facility code | `[A-Z0-9]+([-/][A-Z0-9]+)*` | 1 to 64 |

**Leading zeros are significant.** `LA-001` and `LA-1` are different codes. National
registers issue fixed-width codes, so removing zeros could merge two real facilities.
Enter the code exactly as the register prints it.

## 2. Hashes

`DOMAIN` is the ASCII string `lafiya.facility.v1`; `||` is concatenation; `0x00` and `0x01`
are single bytes. Normalized fields never contain either byte, so the encodings are
unambiguous.

```text
external_code_hash = SHA-256(DOMAIN || 0x01 || country || 0x00 || facility_code)
facility_id        = SHA-256(DOMAIN || 0x00 || jurisdiction || 0x00 || issuing_authority || 0x00 || facility_code)
```

`country` is the first two characters of the jurisdiction. The same national code given
under `NG` and `NG-LA` therefore has one external code hash, but two facility ids.

## 3. On-chain enforcement

`enroll_facility`, `hash_external_code` and `derive_facility_id` do not normalize:

- Input that is not in normalized form, including a leading `CC-` in a facility code,
  fails with `NotNormalized`. Input over the length limit fails with `InputTooLong`.
- `enroll_facility` fails with `FacilityAlreadyEnrolled` if the external code hash or
  facility id is already enrolled. A code is therefore unique per country, even across
  issuing authorities. If two authorities in one country issue the same code, prefix the
  code with the authority, for example `FMOH/001`.
- A deactivated facility keeps its code. Reactivate it instead of enrolling it again.
