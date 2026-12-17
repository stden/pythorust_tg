#!/usr/bin/env bash
# Run from a Linux host with disposable local databases. See docs/testing.md.
set -euo pipefail
cd "$(dirname "$0")/.."

: "${TEST_NEO4J_URI:?Set TEST_NEO4J_URI to a disposable local Bolt server}"
: "${TEST_QDRANT_URL:?Set TEST_QDRANT_URL to a disposable local Qdrant gRPC server}"
for tool in cargo-llvm-cov mariadbd mariadb-install-db; do
    if ! command -v "$tool" >/dev/null; then
        echo "Missing required program $tool" >&2
        exit 1
    fi
done

# The first run starts a fresh profile. Subsequent runs merge the paths
# exercised when vector search is available, then when all stores are available.
(
    unset TEST_NEO4J_URI TEST_QDRANT_URL
    TEST_MARIADB=0 cargo llvm-cov --locked --lib
)
(
    unset TEST_NEO4J_URI
    cargo llvm-cov --locked --lib --no-clean -- test_qdrant_message_search_and_chat_deletion
)
TEST_MARIADB=1 cargo llvm-cov --locked --lib --no-clean \
    --fail-uncovered-lines 0 --fail-uncovered-functions 0
