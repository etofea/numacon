CREATE TABLE IF NOT EXISTS notices (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    type        TEXT NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    photo       TEXT,
    publish     TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);