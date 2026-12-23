-- Last attester-set commitment verified against the chain, per registry
-- (ADR 0017). Reconciliation resumes folding events after `ledger`.
CREATE TABLE attester_set_commitments (
    contract_id  TEXT PRIMARY KEY,
    commitment   TEXT NOT NULL,
    mutation_seq BIGINT NOT NULL,
    ledger       BIGINT NOT NULL,
    verified_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
