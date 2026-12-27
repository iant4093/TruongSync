-- A verified local edit survives completion of the per-backup GPS updates.
CREATE TABLE IF NOT EXISTS gps_copies (
    path TEXT PRIMARY KEY,
    original_md5 TEXT NOT NULL,
    tagged_md5 TEXT NOT NULL
);
