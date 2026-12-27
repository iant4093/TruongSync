-- A restored sidecar is not a fresh edit for another backup of the same library.
CREATE TABLE IF NOT EXISTS restored_sidecars (
    path TEXT PRIMARY KEY,
    md5_hash TEXT NOT NULL
);
