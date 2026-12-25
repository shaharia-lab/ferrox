-- Partners whose own JWTs can be exchanged for a Ferrox token, each linked to the
-- client whose limits and budget apply.
CREATE TABLE federated_issuers (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name             TEXT NOT NULL UNIQUE,
    issuer           TEXT NOT NULL UNIQUE,
    jwks_uri         TEXT NOT NULL,
    audience         TEXT NOT NULL,
    algorithms       TEXT[] NOT NULL CHECK (cardinality(algorithms) > 0),
    -- Exact values, or a prefix that ends in `*`. No default: with a shared identity
    -- provider, the subject is all that tells a partner from a stranger.
    allowed_subjects TEXT[] NOT NULL CHECK (cardinality(allowed_subjects) > 0),
    client_id        UUID NOT NULL REFERENCES clients(id),
    enabled          BOOLEAN NOT NULL DEFAULT true,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
