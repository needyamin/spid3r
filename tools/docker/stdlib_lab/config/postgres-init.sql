-- Spid3r Stdlib Real-Server Lab: PostgreSQL 16 initialization
CREATE TABLE IF NOT EXISTS items (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    amount NUMERIC(30, 6) NOT NULL,
    payload JSONB,
    raw_bytes BYTEA,
    active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

INSERT INTO items (name, amount, payload, raw_bytes, active)
VALUES (
    'precision-check',
    12345678901234567890.123456,
    '{"tag":"baseline","n":42}'::jsonb,
    E'\\x0080ffdeadbeef'::bytea,
    TRUE
);
