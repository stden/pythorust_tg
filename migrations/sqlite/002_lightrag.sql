-- A single committed row is a complete document version with all its chunks.
CREATE TABLE IF NOT EXISTS rag_manifest (
    id INTEGER PRIMARY KEY CHECK(id=1),
    space TEXT NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS rag_documents (
    document_key TEXT PRIMARY KEY NOT NULL,
    source_version INTEGER NOT NULL,
    content_hash TEXT NOT NULL,
    chunks TEXT NOT NULL
);
