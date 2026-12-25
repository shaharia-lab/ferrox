-- The start of a client's first budget period. Later periods are counted from it,
-- here and in the gateway, which gets it in the JWT in whole seconds.
ALTER TABLE clients
    ADD COLUMN budget_anchor_at TIMESTAMPTZ;

UPDATE clients
SET budget_reset_at  = date_trunc('second', budget_reset_at),
    budget_anchor_at = date_trunc('second', budget_reset_at)
WHERE budget_reset_at IS NOT NULL;
