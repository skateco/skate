CREATE TABLE namespace_policy (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    revision TEXT NOT NULL,
    pending INTEGER NOT NULL CHECK (pending IN (0, 1)),
    pending_name TEXT
);
