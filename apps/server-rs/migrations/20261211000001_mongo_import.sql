-- Records the one-time import from MongoDB. Dropped with the importer.
CREATE TABLE mongo_import (
    completed_at timestamptz NOT NULL,
    users        integer NOT NULL,
    settings     integer NOT NULL,
    families     integer NOT NULL,
    tokens       integer NOT NULL
);
