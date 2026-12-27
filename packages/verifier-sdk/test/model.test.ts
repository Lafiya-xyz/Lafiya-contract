import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import {
  evaluateModel,
  MODEL_VERDICTS,
  MODEL_VERSION,
  verdictOf,
  type ModelInput,
  type Verdict,
} from "../src/index.js";

const table = JSON.parse(
  readFileSync(new URL("../../../docs/specs/verification-model.json", import.meta.url), "utf8"),
) as {
  model_version: string;
  verdicts: string[];
  default_input: ModelInput;
  cases: { id: string; input: Partial<ModelInput>; verdict: string; qualifier?: string }[];
};

describe("verification model truth table", () => {
  it("implements the current model version and verdict set", () => {
    expect(MODEL_VERSION).toBe(table.model_version);
    expect([...MODEL_VERDICTS]).toEqual(table.verdicts);
  });

  it.each(table.cases)("$id", (c) => {
    const result = evaluateModel({ ...table.default_input, ...c.input });
    expect(result.verdict).toBe(c.verdict);
    expect(result.qualifier).toBe(c.qualifier ?? null);
  });
});

const vectors = JSON.parse(
  readFileSync(
    new URL("../../../docs/specs/vectors/verification-vectors.json", import.meta.url),
    "utf8",
  ),
) as {
  model_version: string;
  model: {
    inputs: { name: keyof ModelInput; values: (string | number | boolean)[] }[];
    rules: { verdict: string; reason: string }[];
    expected: string;
  };
};

/** Every input combination with the rule that decides it. */
function* rows(): Generator<{ input: ModelInput; rule: { verdict: string; reason: string } }> {
  const { inputs, rules, expected } = vectors.model;
  for (let row = 0; row < expected.length; row++) {
    const input: Record<string, unknown> = { ...table.default_input };
    // The first input varies slowest: decode the row from the last.
    let rest = row;
    for (const { name, values } of [...inputs].reverse()) {
      input[name] = values[rest % values.length];
      rest = Math.floor(rest / values.length);
    }
    yield {
      input: input as unknown as ModelInput,
      rule: rules[parseInt(expected.charAt(row), 36)]!,
    };
  }
}

/** The reason codes `LafiyaVerifier.verifyCard` collects for a model input. */
function reasonCodes(i: ModelInput): Verdict[] {
  // Checks that stop verification before anything else is known.
  if (!i.network_matches) return ["untrusted_contract"];
  if (i.attestation_read !== "ok") return ["unavailable"];
  const codes: Verdict[] = [];
  if (!i.attestation_found) codes.push("not_found");
  if (i.revoked || i.status_list_state === "Invalid") codes.push("revoked");
  // The remaining reads only matter for an attestation that is still standing.
  if (codes.length > 0) return codes;
  if (
    i.attester_status_read !== "ok" ||
    i.status_list_state === "Stale" ||
    i.status_list_state === "Unavailable"
  ) {
    return ["unavailable"];
  }
  // Pushed in reverse precedence so that only `verdictOf` can order them.
  if (i.distinct_attesters < i.quorum_required) codes.push("quorum_not_met");
  if (i.disputed) codes.push("disputed");
  if (i.superseded) codes.push("superseded");
  if (i.attester_status === "suspended") codes.push("attester_suspended");
  if (i.age_exceeds_policy) codes.push("expired");
  if (i.facility_untrusted) codes.push("facility_untrusted");
  if (i.attester_status === "removed") codes.push("attester_removed");
  return codes;
}

const SDK_VERDICT: Record<string, Verdict> = {
  WrongNetwork: "untrusted_contract",
  Indeterminate: "unavailable",
  NotFound: "not_found",
  Revoked: "revoked",
  AttesterRemoved: "attester_removed",
  FacilityUntrusted: "facility_untrusted",
  Expired: "expired",
  AttesterSuspended: "attester_suspended",
  Superseded: "superseded",
  Disputed: "disputed",
  QuorumNotMet: "quorum_not_met",
  Verified: "verified",
};

describe("exhaustive precedence vectors", () => {
  it("evaluateModel agrees on every input combination", () => {
    expect(vectors.model_version).toBe(MODEL_VERSION);
    const mismatch = [...rows()].find(({ input, rule }) => {
      const got = evaluateModel(input);
      return got.verdict !== rule.verdict || got.reason !== rule.reason;
    });
    expect(mismatch).toBeUndefined();
  });

  it("verdictOf orders SDK reasons as the model does", () => {
    const mismatch = [...rows()].find(({ input, rule }) => {
      // The SDK does not read compromise windows, so it has no such verdict.
      if (rule.verdict === "AttesterCompromised") return false;
      const reasons = reasonCodes(input).map((code) => ({ code, message: "" }));
      return verdictOf(reasons) !== SDK_VERDICT[rule.verdict];
    });
    expect(mismatch).toBeUndefined();
  });
});
