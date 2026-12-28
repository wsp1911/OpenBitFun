PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;
CREATE TABLE IF NOT EXISTS owner(id INTEGER PRIMARY KEY, target TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS agent_inputs(
    delivery TEXT PRIMARY KEY, actor TEXT NOT NULL, can_reply INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS source_snapshots(
    delivery TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS reports(
    delivery TEXT NOT NULL, report TEXT NOT NULL, body TEXT NOT NULL,
    ticket INTEGER, outbox TEXT UNIQUE, abandoned INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(delivery,report));
CREATE INDEX IF NOT EXISTS ticket_reports ON reports(ticket) WHERE ticket IS NOT NULL;
CREATE INDEX IF NOT EXISTS pending_reports ON reports(abandoned) WHERE outbox IS NULL;
CREATE TABLE IF NOT EXISTS ordinary(
    delivery TEXT PRIMARY KEY, target TEXT NOT NULL, body TEXT NOT NULL,
    can_reply INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'queued');
CREATE INDEX IF NOT EXISTS session_jobs ON ordinary(state,target);
CREATE TABLE IF NOT EXISTS sources(
    connection TEXT PRIMARY KEY, identity TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS messages(
    seq INTEGER PRIMARY KEY, delivery TEXT NOT NULL, role TEXT NOT NULL,
    body TEXT NOT NULL, origin TEXT, ticket INTEGER, UNIQUE(delivery,role));
CREATE INDEX IF NOT EXISTS messages_by_origin ON messages(origin,seq) WHERE origin IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS on_report AFTER INSERT ON reports WHEN NEW.report <> 'session'
BEGIN
    UPDATE messages SET ticket=NEW.ticket WHERE delivery=NEW.delivery AND NEW.ticket IS NOT NULL;
    INSERT OR IGNORE INTO messages(delivery,role,body,ticket)
        VALUES(NEW.delivery,'main/' || NEW.report,NEW.body,NEW.ticket);
END;
CREATE TABLE IF NOT EXISTS deliveries(
    ticket INTEGER NOT NULL, revision INTEGER NOT NULL, digest TEXT NOT NULL UNIQUE,
    repository TEXT NOT NULL, slug TEXT NOT NULL, branch TEXT NOT NULL, sha TEXT NOT NULL, number INTEGER,
    url TEXT, PRIMARY KEY(ticket,revision), UNIQUE(repository,number));
CREATE TABLE IF NOT EXISTS github_cursors(scope TEXT PRIMARY KEY, cursor TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS worker_branches(
    ticket INTEGER NOT NULL, generation INTEGER NOT NULL, slug TEXT NOT NULL,
    branch TEXT NOT NULL, started INTEGER NOT NULL, PRIMARY KEY(ticket,generation));
CREATE TABLE IF NOT EXISTS pull_watches(
    repository TEXT NOT NULL, number INTEGER NOT NULL, checkpoint TEXT NOT NULL,
    PRIMARY KEY(repository,number));

-- Each explicit account change starts a new set of GitHub discussions.
-- Keep previous receipts visible without watching them under another identity.
CREATE TABLE IF NOT EXISTS github_switches(
    id INTEGER PRIMARY KEY, previous TEXT NOT NULL, current TEXT NOT NULL, switched_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS archived_deliveries(
    ticket INTEGER NOT NULL, revision INTEGER NOT NULL, switch_id INTEGER NOT NULL,
    PRIMARY KEY(ticket,revision));
CREATE VIEW IF NOT EXISTS active_deliveries AS
    SELECT d.* FROM deliveries d WHERE NOT EXISTS (
        SELECT 1 FROM archived_deliveries a WHERE a.ticket=d.ticket AND a.revision=d.revision
    );
