-- Set to the same time as `revoked_at` when the budget checker revokes a client.
-- Such a client becomes active again once it is within its budget. If the two
-- differ, someone has revoked it since, possibly with an older control plane.
ALTER TABLE clients
    ADD COLUMN budget_revoked_at TIMESTAMPTZ;
