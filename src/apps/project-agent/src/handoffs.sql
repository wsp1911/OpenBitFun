PRAGMA journal_mode=WAL;
PRAGMA synchronous=FULL;
CREATE TABLE IF NOT EXISTS owner(id INTEGER PRIMARY KEY, target TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS project_inputs(
    delivery TEXT PRIMARY KEY, actor TEXT NOT NULL, can_reply INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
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
