import { readFileSync } from "node:fs";
import { Keypair } from "@stellar/stellar-sdk";
import { describe, expect, it } from "vitest";
import {
  DISPUTE_DOMAIN_V2,
  disputeMessageV2,
  disputePreimageV2,
  verifyDisputeSignatureV2,
} from "../src/dispute.js";
import { toHex } from "../src/commitment.js";

interface Vector {
  name: string;
  network_id_hex: string;
  contract: string;
  record_hash_hex: string;
  signer: string;
  signer_key_hex: string;
  nonce: string;
  expires_at: string;
  preimage_hex: string;
  message_hex: string;
}

const doc: { domain: string; vectors: Vector[] } = JSON.parse(
  readFileSync(
    new URL("../../../docs/specs/vectors/dispute-v2-vectors.json", import.meta.url),
    "utf8",
  ),
);

const hex = (s: string) => Uint8Array.from(Buffer.from(s, "hex"));
const sameBytes = (a: Uint8Array, b: Uint8Array) =>
  a.length === b.length && a.every((byte, i) => byte === b[i]);

describe("dispute signature v2 vectors", () => {
  it("uses the shared domain tag", () => {
    expect(doc.domain).toBe(DISPUTE_DOMAIN_V2);
  });

  for (const v of doc.vectors) {
    it(v.name, async () => {
      const input = {
        networkId: hex(v.network_id_hex),
        contract: v.contract,
        recordHash: hex(v.record_hash_hex),
        signer: v.signer,
        signerKey: hex(v.signer_key_hex),
        nonce: BigInt(v.nonce),
        expiresAt: BigInt(v.expires_at),
      };
      expect(toHex(disputePreimageV2(input))).toBe(v.preimage_hex);
      expect(toHex(await disputeMessageV2(input))).toBe(v.message_hex);
    });
  }

  for (const v of doc.vectors) {
    it(`verifies a valid signature for ${v.name}`, async () => {
      const keypair = Keypair.random();
      const input = {
        networkId: hex(v.network_id_hex),
        contract: v.contract,
        recordHash: hex(v.record_hash_hex),
        signer: keypair.publicKey(),
        signerKey: new Uint8Array(keypair.rawPublicKey()),
        nonce: BigInt(v.nonce),
        expiresAt: BigInt(v.expires_at),
      };
      const message = await disputeMessageV2(input);
      const result = await verifyDisputeSignatureV2({
        ...input,
        signature: new Uint8Array(keypair.sign(message)),
        now: 0n,
        authorizeSigner: (signer, role, key) =>
          signer === input.signer && role === "patient" && sameBytes(key, input.signerKey),
      });
      expect(result).toMatchObject({ valid: true, signer: input.signer, role: "patient" });
    });
  }

  async function signedInput() {
    const vector = doc.vectors[0];
    const keypair = Keypair.random();
    const input = {
      networkId: hex(vector.network_id_hex),
      contract: vector.contract,
      recordHash: hex(vector.record_hash_hex),
      signer: keypair.publicKey(),
      signerKey: new Uint8Array(keypair.rawPublicKey()),
      nonce: 22n,
      expiresAt: 1_700_000_000n,
    };
    const signature = new Uint8Array(keypair.sign(await disputeMessageV2(input)));
    const authorizeSigner = (signer: string, role: "patient", key: Uint8Array) =>
      signer === input.signer && role === "patient" && sameBytes(key, input.signerKey);
    return { input, keypair, signature, authorizeSigner };
  }

  it("rejects forged signatures and signatures for changed message fields", async () => {
    const { input, signature, authorizeSigner } = await signedInput();
    const forged = signature.slice();
    forged[0] ^= 0x01;
    await expect(
      verifyDisputeSignatureV2({ ...input, signature: forged, now: 1_699_999_999n, authorizeSigner }),
    ).resolves.toMatchObject({ valid: false, code: "invalid_signature" });

    await expect(
      verifyDisputeSignatureV2({
        ...input,
        recordHash: new Uint8Array(32).fill(0),
        signature,
        now: 1_699_999_999n,
        authorizeSigner,
      }),
    ).resolves.toMatchObject({ valid: false, code: "invalid_signature" });
  });

  it("rejects signatures made with a different domain tag", async () => {
    const { input, keypair, authorizeSigner } = await signedInput();
    const preimage = disputePreimageV2(input);
    preimage.set(new TextEncoder().encode("lafiya.attestation.dispute.v1"), 0);
    const wrongDomainMessage = new Uint8Array(await crypto.subtle.digest("SHA-256", preimage));
    const signature = new Uint8Array(keypair.sign(wrongDomainMessage));
    await expect(
      verifyDisputeSignatureV2({
        ...input,
        signature,
        now: 1_699_999_999n,
        authorizeSigner,
      }),
    ).resolves.toMatchObject({ valid: false, code: "invalid_signature" });
  });

  it("rejects expired, malformed, and unauthorized dispute signatures", async () => {
    const { input, signature, authorizeSigner } = await signedInput();
    await expect(
      verifyDisputeSignatureV2({
        ...input,
        signature,
        now: input.expiresAt + 1n,
        authorizeSigner,
      }),
    ).resolves.toMatchObject({ valid: false, code: "expired" });

    await expect(
      verifyDisputeSignatureV2({
        ...input,
        signature: signature.slice(0, 63),
        now: 1_699_999_999n,
        authorizeSigner,
      }),
    ).resolves.toMatchObject({ valid: false, code: "malformed" });

    await expect(
      verifyDisputeSignatureV2({
        ...input,
        signerKey: new Uint8Array(31),
        signature,
        now: 1_699_999_999n,
        authorizeSigner,
      }),
    ).resolves.toMatchObject({ valid: false, code: "malformed" });

    await expect(
      verifyDisputeSignatureV2({
        ...input,
        signature,
        now: 1_699_999_999n,
        authorizeSigner: () => false,
      }),
    ).resolves.toMatchObject({ valid: false, code: "unauthorized" });
  });
});
