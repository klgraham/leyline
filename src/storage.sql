BEGIN IMMEDIATE;

-- A base index names its worktree content catalog by this token.
CREATE TABLE IF NOT EXISTS catalog (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    token TEXT NOT NULL
);
INSERT OR IGNORE INTO catalog VALUES(1,hex(randomblob(16)));

CREATE TABLE IF NOT EXISTS publication (
    revision INTEGER NOT NULL,
    date TEXT NOT NULL,
    changes TEXT NOT NULL
);

-- Each snapshot selects one content version per visible source or manifest.
CREATE TABLE IF NOT EXISTS inputs (
    path TEXT PRIMARY KEY,
    digest TEXT NOT NULL,
    lang TEXT NOT NULL,
    stamp BLOB NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS input_content ON inputs(digest,lang);

CREATE TABLE IF NOT EXISTS contents (
    digest TEXT,
    lang TEXT,
    raw BLOB NOT NULL,
    decoded TEXT,
    decodable INTEGER,
    error TEXT,
    facts BLOB,
    oid1 TEXT,
    oid256 TEXT,
    PRIMARY KEY(digest,lang)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS blobs_sha1 ON contents(oid1,lang);
CREATE INDEX IF NOT EXISTS blobs_sha256 ON contents(oid256,lang);

-- Retain shared content while immutable base indexes refer to it.
CREATE TABLE IF NOT EXISTS base_versions (
    digest TEXT,
    lang TEXT,
    PRIMARY KEY(digest,lang)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS nodes (
    id TEXT PRIMARY KEY,
    data TEXT NOT NULL
) WITHOUT ROWID;

-- Public string IDs survive rebuilds. Integer keys join symbols, edges and call sites.
CREATE TABLE IF NOT EXISTS symbols (
    key INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    file TEXT NOT NULL,
    parent TEXT,
    line INTEGER,
    seq INTEGER,
    edge_ord INTEGER,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS definition_order ON symbols(seq);
CREATE INDEX IF NOT EXISTS members ON symbols(parent,key);
CREATE INDEX IF NOT EXISTS file_symbols ON symbols(file,key);

CREATE TABLE IF NOT EXISTS refs (
    key INTEGER PRIMARY KEY,
    src INTEGER NOT NULL,
    dst INTEGER NOT NULL,
    kind TEXT NOT NULL,
    n INTEGER NOT NULL,
    src_ord INTEGER,
    dst_ord INTEGER
);
CREATE INDEX IF NOT EXISTS incoming ON refs(dst,src_ord,dst_ord,kind);
CREATE INDEX IF NOT EXISTS outgoing ON refs(src,src_ord,dst_ord,kind);
CREATE INDEX IF NOT EXISTS edge_order ON refs(src_ord,dst_ord,kind);

CREATE TABLE IF NOT EXISTS sites (
    edge INTEGER,
    ord INTEGER,
    line INTEGER NOT NULL,
    PRIMARY KEY(edge,ord)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS imports (
    src TEXT,
    dst TEXT,
    data TEXT NOT NULL,
    PRIMARY KEY(src,dst)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS dependents ON imports(dst,src);

CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(name,qual,file,id,kind,content='',detail=none,columnsize=0,tokenize='trigram case_sensitive 1');

-- Go resolution works one package directory at a time.
CREATE TABLE IF NOT EXISTS packages (
    dir TEXT,
    name TEXT,
    regular INTEGER,
    data BLOB,
    PRIMARY KEY(dir,name)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS go_owners (
    path TEXT PRIMARY KEY,
    data BLOB
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS go_groups (
    path TEXT PRIMARY KEY,
    first TEXT
) WITHOUT ROWID;

PRAGMA user_version=1;
COMMIT;
