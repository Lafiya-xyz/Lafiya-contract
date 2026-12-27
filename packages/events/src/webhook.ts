import { createHmac, timingSafeEqual } from "node:crypto";

export function webhookSignature(secret: string | Buffer, timestamp: number, body: string | Buffer): string {
  const digest = createHmac("sha256", secret).update(`${timestamp}.${body}`).digest("hex");
  return `t=${timestamp},v1=${digest}`;
}
export function verifyWebhookSignature(header: string, secrets: readonly (string | Buffer)[], body: string | Buffer, now = Math.floor(Date.now() / 1000), toleranceSeconds = 300): boolean {
  const fields = Object.fromEntries(header.split(",").map(part => part.split("=", 2))) as Record<string, string>;
  const timestamp = Number(fields.t); if (!Number.isSafeInteger(timestamp) || Math.abs(now - timestamp) > toleranceSeconds || !fields.v1) return false;
  return secrets.some(secret => { const expected = webhookSignature(secret, timestamp, body).split("v1=")[1]; const a = Buffer.from(expected, "hex"); const b = Buffer.from(fields.v1, "hex"); return a.length === b.length && timingSafeEqual(a, b); });
}
