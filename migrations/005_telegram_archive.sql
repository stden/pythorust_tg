-- A side-by-side rebuild keeps the original unscoped tables intact.
-- Do not infer the owning account or peer type from legacy numeric IDs.
CREATE TABLE IF NOT EXISTS telegram_chats_v2 (
    account_id BIGINT NOT NULL,
    id BIGINT NOT NULL,
    title VARCHAR(255) NOT NULL,
    username VARCHAR(255),
    chat_type VARCHAR(50) NOT NULL,
    members_count INT,
    unread_count INT,
    last_message_date DATETIME,
    is_verified BOOLEAN,
    is_restricted BOOLEAN,
    is_creator BOOLEAN,
    is_admin BOOLEAN,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    PRIMARY KEY (account_id, id),
    INDEX idx_chat_type (chat_type),
    INDEX idx_username (username)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS telegram_messages_v2 (
    account_id BIGINT NOT NULL,
    chat_id BIGINT NOT NULL,
    id BIGINT NOT NULL,
    chat_title VARCHAR(255) NOT NULL,
    sender_id BIGINT,
    sender_name VARCHAR(255),
    message_text TEXT,
    date DATETIME NOT NULL,
    reply_to_msg_id BIGINT,
    forward_from_id BIGINT,
    views INT,
    forwards INT,
    reactions_count INT,
    reactions_json TEXT,
    media_type VARCHAR(50),
    source_version BIGINT NOT NULL,
    observed_at BIGINT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (account_id, chat_id, id),
    INDEX idx_engagement (reactions_count, date, account_id, chat_id, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
