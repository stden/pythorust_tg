-- Additive MySQL side tables. Legacy messages cannot be attributed to a
-- chat or Telegram account from a display name and user alone.
CREATE TABLE IF NOT EXISTS bot_conversations (
    account_id BIGINT NOT NULL,
    chat_id BIGINT NOT NULL,
    user_id BIGINT NOT NULL,
    session_id BIGINT NULL,
    PRIMARY KEY (account_id, chat_id, user_id)
) ENGINE=InnoDB;

CREATE TABLE IF NOT EXISTS bot_history_keys (
    account_id BIGINT NOT NULL,
    chat_id BIGINT NOT NULL,
    message_id BIGINT NOT NULL,
    user_id BIGINT NOT NULL,
    session_id BIGINT NOT NULL,
    row_id BIGINT NOT NULL,
    model VARCHAR(128) NULL,
    prompt_sha256 BINARY(32) NULL,
    PRIMARY KEY (account_id, chat_id, message_id),
    UNIQUE KEY history_row (row_id),
    KEY context_order (account_id, chat_id, user_id, session_id, row_id)
) ENGINE=InnoDB;
