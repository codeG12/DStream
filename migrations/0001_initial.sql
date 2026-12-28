-- DStream initial schema (single source of truth for SQLx DAL models)

CREATE TABLE IF NOT EXISTS connectors (
    connector_id   SERIAL PRIMARY KEY,
    connector_name VARCHAR(255) NOT NULL UNIQUE,
    connector_type VARCHAR(20)  NOT NULL CHECK (connector_type IN ('tap', 'target')),
    config         JSONB        NOT NULL DEFAULT '{}'::jsonb,
    is_active      BOOLEAN      NOT NULL DEFAULT TRUE,
    created_at     TIMESTAMP    NOT NULL DEFAULT NOW(),
    updated_at     TIMESTAMP    NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS streams (
    stream_id           SERIAL PRIMARY KEY,
    stream_name         VARCHAR(255) NOT NULL,
    source_connector_id INT          NOT NULL REFERENCES connectors(connector_id) ON DELETE RESTRICT,
    target_connector_id INT          NOT NULL REFERENCES connectors(connector_id) ON DELETE RESTRICT,
    is_active           BOOLEAN      NOT NULL DEFAULT TRUE,
    last_sync_status    VARCHAR(50),
    last_sync_at        TIMESTAMP,
    created_at          TIMESTAMP    NOT NULL DEFAULT NOW(),
    updated_at          TIMESTAMP    NOT NULL DEFAULT NOW(),
    UNIQUE (stream_name, source_connector_id, target_connector_id)
);

CREATE TABLE IF NOT EXISTS catalog (
    catalog_id         SERIAL PRIMARY KEY,
    connector_id       INT          NOT NULL REFERENCES connectors(connector_id) ON DELETE CASCADE,
    table_name         VARCHAR(255) NOT NULL,
    schema_name        VARCHAR(255),
    table_schema       JSONB        NOT NULL DEFAULT '{}'::jsonb,
    key_properties     JSONB,
    replication_method VARCHAR(50),
    replication_key    VARCHAR(255),
    is_selected        BOOLEAN      NOT NULL DEFAULT FALSE,
    created_at         TIMESTAMP    NOT NULL DEFAULT NOW(),
    updated_at         TIMESTAMP    NOT NULL DEFAULT NOW(),
    UNIQUE (connector_id, table_name, schema_name)
);

CREATE TABLE IF NOT EXISTS stream_configuration (
    id                 SERIAL PRIMARY KEY,
    stream_id          INT         NOT NULL REFERENCES streams(stream_id) ON DELETE CASCADE,
    catalog_item_id    INT         NOT NULL REFERENCES catalog(catalog_id) ON DELETE CASCADE,
    is_selected        BOOLEAN     NOT NULL DEFAULT TRUE,
    replication_method VARCHAR(50) NOT NULL DEFAULT 'FULL_TABLE',
    replication_key    VARCHAR(255),
    UNIQUE (stream_id, catalog_item_id)
);

CREATE TABLE IF NOT EXISTS state (
    stream_id       INT          NOT NULL REFERENCES streams(stream_id) ON DELETE CASCADE,
    table_name      VARCHAR(255) NOT NULL,
    bookmark_column VARCHAR(255),
    bookmark_value  VARCHAR(500),
    bookmark_type   VARCHAR(50),
    records_synced  BIGINT       NOT NULL DEFAULT 0,
    last_sync_at    TIMESTAMP,
    updated_at      TIMESTAMP    NOT NULL DEFAULT NOW(),
    PRIMARY KEY (stream_id, table_name)
);

CREATE INDEX IF NOT EXISTS idx_streams_source_connector ON streams(source_connector_id);
CREATE INDEX IF NOT EXISTS idx_streams_target_connector ON streams(target_connector_id);
CREATE INDEX IF NOT EXISTS idx_catalog_connector        ON catalog(connector_id);
CREATE INDEX IF NOT EXISTS idx_stream_config_stream     ON stream_configuration(stream_id);
