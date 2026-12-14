CREATE TABLE tombstones (
    resource_type VARCHAR(255) NOT NULL,
    namespace VARCHAR(255) NOT NULL,
    name VARCHAR(255) NOT NULL,
    generation INTEGER NOT NULL,
    deleted_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    deleted_by VARCHAR(255) NOT NULL DEFAULT '',
    PRIMARY KEY (resource_type, namespace, name)
);
