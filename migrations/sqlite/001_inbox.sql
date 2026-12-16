-- Local, per-installation spool. Apply before opening either transport.
CREATE TABLE IF NOT EXISTS positions (
    scope TEXT NOT NULL, chat INTEGER NOT NULL, position INTEGER NOT NULL,
    PRIMARY KEY (scope,chat)
);
CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY,
    scope TEXT NOT NULL,
    event TEXT NOT NULL,
    chat INTEGER NOT NULL,
    message INTEGER NOT NULL,
    payload TEXT NOT NULL,
    response TEXT,
    state TEXT NOT NULL CHECK(state IN
      ('pending','processing','retry','sending','completed','failed','unknown','skipped')),
    reason TEXT,
    owner TEXT,
    available INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE(scope,event)
);
CREATE INDEX IF NOT EXISTS due ON jobs(scope,state,available);
CREATE INDEX IF NOT EXISTS ordered ON jobs(scope,chat,id)
    WHERE state NOT IN ('completed','skipped','failed');
CREATE TABLE IF NOT EXISTS actions (
    job INTEGER REFERENCES jobs(id) NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    remote TEXT,
    PRIMARY KEY(job,kind)
);
CREATE TABLE IF NOT EXISTS activations (
    scope TEXT PRIMARY KEY, started INTEGER NOT NULL DEFAULT (unixepoch())
);
