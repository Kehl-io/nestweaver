//! Durable catch-up requests for local worktrees in one writable graph store.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::path::{Path, PathBuf};

/// A claim captures the newest request at dispatch time. The worker obtains
/// source contents from the authorized worktree when it prepares the update.
#[derive(Clone, Debug)]
pub struct LocalIndexClaim {
    pub repo_uid: String,
    pub instance_id: String,
    pub root: PathBuf,
    pub generation: i64,
    token: String,
    binding_generation: i64,
}

/// One queue per writable store. The daemon that owns the graph's writer
/// authority also owns startup recovery of this queue. Claims do not expire on
/// a wall-clock timeout, since preparation may legitimately take a long time.
pub struct LocalIndexQueue {
    conn: Connection,
}

#[derive(Debug, Eq, PartialEq, serde::Serialize)]
pub struct LocalIndexQueueDepth {
    /// Work still to claim, including one follow-up when inputs advanced
    /// during a running claim. Delayed retries remain visible here.
    pub pending: i64,
    /// Active preparation slots, including a revoked claim still exiting.
    pub running: i64,
}

impl LocalIndexQueue {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS local_index_jobs (
                 repo_uid             TEXT PRIMARY KEY NOT NULL,
                 instance_id          TEXT NOT NULL,
                 root                 TEXT NOT NULL,
                 desired_generation   INTEGER NOT NULL DEFAULT 1,
                 completed_generation INTEGER NOT NULL DEFAULT 0,
                 request_order        INTEGER NOT NULL DEFAULT 0,
                 claim_token          TEXT,
                 claim_generation     INTEGER,
                 binding_generation   INTEGER NOT NULL DEFAULT 0,
                 retry_count          INTEGER NOT NULL DEFAULT 0,
                 retry_after          INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS local_index_queue_identity (
                 singleton        INTEGER PRIMARY KEY CHECK (singleton = 1),
                 publication_uuid TEXT NOT NULL
             );",
        )?;
        Ok(Self { conn })
    }

    /// Bind operational work to the graph's publication slot before recovery.
    /// A restored or rebuilt graph may occupy the same path and contain the
    /// same repository UID, so absolute path and logical instance alone are
    /// insufficient. Jobs from a previous slot are discarded atomically.
    pub fn bind_publication(&self, publication_uuid: &str) -> rusqlite::Result<usize> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT publication_uuid FROM local_index_queue_identity WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let discarded = if previous.as_deref() == Some(publication_uuid) {
            0
        } else {
            let discarded = tx.execute("DELETE FROM local_index_jobs", [])?;
            tx.execute(
                "INSERT INTO local_index_queue_identity (singleton, publication_uuid) VALUES (1, ?1)
                 ON CONFLICT(singleton) DO UPDATE SET publication_uuid = excluded.publication_uuid",
                params![publication_uuid],
            )?;
            discarded
        };
        tx.commit()?;
        Ok(discarded)
    }

    /// Enqueue against a root already checked by the daemon's repository
    /// authority. Notifications merge into the pending generation, including
    /// a single follow-up generation while a worker holds an older claim.
    pub fn enqueue(&self, repo_uid: &str, instance_id: &str, root: &Path) -> rusqlite::Result<()> {
        let root = root
            .to_str()
            .ok_or_else(|| rusqlite::Error::InvalidPath(root.to_owned()))?;
        // A changed binding fences the old claim without letting the next
        // worker take its slot before the old worker leaves preparation.
        self.conn.execute(
            "INSERT INTO local_index_jobs (repo_uid, instance_id, root, request_order)
             VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(request_order), 0) + 1 FROM local_index_jobs))
             ON CONFLICT(repo_uid) DO UPDATE SET
                 instance_id = excluded.instance_id,
                 root = excluded.root,
                 binding_generation = binding_generation +
                     (instance_id != excluded.instance_id OR root != excluded.root),
                 desired_generation = desired_generation + 1,
                 request_order = excluded.request_order,
                 retry_count = 0,
                 retry_after = 0
             WHERE instance_id != excluded.instance_id OR root != excluded.root
                OR desired_generation <= MAX(completed_generation, COALESCE(claim_generation, 0))",
            params![repo_uid, instance_id, root],
        )?;
        Ok(())
    }

    /// Reset claims on daemon startup while holding the graph writer authority.
    /// A previous owner may have committed the graph before acknowledging its
    /// claim. The new worker prepares against the live graph on retry.
    pub fn recover_interrupted(&self) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE local_index_jobs SET claim_token = NULL, claim_generation = NULL,
                                         retry_after = 0
             WHERE claim_token IS NOT NULL",
            [],
        )
    }

    pub fn has_pending(&self, repo_uid: &str) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM local_index_jobs WHERE repo_uid = ?1
                            AND desired_generation > completed_generation)",
            params![repo_uid],
            |row| row.get(0),
        )
    }

    pub fn depth(&self) -> rusqlite::Result<LocalIndexQueueDepth> {
        self.conn.query_row(
            "SELECT COUNT(CASE WHEN desired_generation > MAX(completed_generation,
                                                        COALESCE(claim_generation, 0)) THEN 1 END),
                    COUNT(claim_token)
             FROM local_index_jobs",
            [],
            |row| {
                Ok(LocalIndexQueueDepth {
                    pending: row.get(0)?,
                    running: row.get(1)?,
                })
            },
        )
    }

    /// Claim one job across the entire store, even if more than one connection
    /// is polling. Hosts may run multiple writable stores independently.
    pub fn claim_next(&self) -> rusqlite::Result<Option<LocalIndexClaim>> {
        let token = uuid::Uuid::new_v4().to_string();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let claim = tx
            .query_row(
                "UPDATE local_index_jobs SET claim_token = ?1,
                                         claim_generation = desired_generation
             WHERE repo_uid = (
                 SELECT repo_uid FROM local_index_jobs
                 WHERE desired_generation > completed_generation AND retry_after <= unixepoch()
                   AND NOT EXISTS (SELECT 1 FROM local_index_jobs WHERE claim_token IS NOT NULL)
                 ORDER BY request_order, repo_uid
                 LIMIT 1
             )
             RETURNING repo_uid, instance_id, root, claim_generation, binding_generation",
                params![token],
                |row| {
                    Ok(LocalIndexClaim {
                        repo_uid: row.get(0)?,
                        instance_id: row.get(1)?,
                        root: PathBuf::from(row.get::<_, String>(2)?),
                        generation: row.get(3)?,
                        token: token.clone(),
                        binding_generation: row.get(4)?,
                    })
                },
            )
            .optional()?;
        tx.commit()?;
        Ok(claim)
    }

    /// Check claim ownership and its physical binding at the publication
    /// boundary. New input for the same binding queues a follow-up and does
    /// not itself invalidate a still-consistent prepared snapshot.
    pub fn is_current(&self, claim: &LocalIndexClaim) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM local_index_jobs WHERE repo_uid = ?1
                            AND claim_token = ?2 AND binding_generation = ?3)",
            params![claim.repo_uid, claim.token, claim.binding_generation],
            |row| row.get(0),
        )
    }

    /// An immediate retry may hold the dispatch slot only while this claim
    /// is current and no newer request is waiting.
    pub fn can_retry_inline(&self, claim: &LocalIndexClaim) -> rusqlite::Result<bool> {
        Ok(self.is_current(claim)? && self.depth()?.pending == 0)
    }

    /// One statement relinquishes the claim and records the last completed
    /// generation. An update received during the claim remains pending even
    /// if the daemon stops immediately after this statement. Failed work
    /// remains pending with bounded backoff, unless fresher input is waiting.
    pub fn finish(&self, claim: &LocalIndexClaim, published: bool) -> rusqlite::Result<bool> {
        let changed = self.conn.execute(
            "UPDATE local_index_jobs SET
                 completed_generation = CASE WHEN ?3 THEN MAX(completed_generation, claim_generation)
                                             ELSE completed_generation END,
                 retry_after = CASE WHEN ?3 OR desired_generation > claim_generation THEN 0
                                    ELSE unixepoch() + (1 << retry_count) END,
                 retry_count = CASE WHEN ?3 OR desired_generation > claim_generation THEN 0
                                    ELSE MIN(retry_count + 1, 6) END,
                 claim_token = NULL,
                 claim_generation = NULL
             WHERE repo_uid = ?1 AND claim_token = ?2",
            params![claim.repo_uid, claim.token, published],
        )?;
        Ok(changed != 0)
    }

    /// Revoke the registered repository's work under the graph mutation gate.
    /// An active worker remains in the store's single dispatch slot until it
    /// exits preparation, and its claim no longer permits publication.
    pub fn cancel(&self, repo_uid: &str) -> rusqlite::Result<bool> {
        self.conn
            .execute(
                "UPDATE local_index_jobs SET desired_generation = desired_generation + 1,
                                             completed_generation = desired_generation + 1,
                                             binding_generation = binding_generation + 1,
                                             retry_count = 0, retry_after = 0
                 WHERE repo_uid = ?1",
                params![repo_uid],
            )
            .map(|n| n != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_notifications_survive_completion_and_reopen_as_one_followup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktree");
        let path = dir.path().join("queue.sqlite");
        let queue = LocalIndexQueue::open(&path).unwrap();
        queue.enqueue("repo", "brain", &root).unwrap();
        queue.enqueue("repo", "brain", &root).unwrap();
        let first = queue.claim_next().unwrap().unwrap();
        assert_eq!(first.generation, 1);
        assert_eq!(first.instance_id, "brain");
        assert_eq!(first.root, root);
        assert_eq!(
            queue.depth().unwrap(),
            LocalIndexQueueDepth {
                pending: 0,
                running: 1
            }
        );

        let other = LocalIndexQueue::open(&path).unwrap();
        for _ in 0..4 {
            other.enqueue("repo", "brain", &root).unwrap();
        }
        assert!(other.has_pending("repo").unwrap());
        assert_eq!(
            other.depth().unwrap(),
            LocalIndexQueueDepth {
                pending: 1,
                running: 1
            }
        );
        assert!(other.claim_next().unwrap().is_none());
        assert!(other.is_current(&first).unwrap());
        assert!(queue.finish(&first, true).unwrap());
        assert_eq!(
            queue.depth().unwrap(),
            LocalIndexQueueDepth {
                pending: 1,
                running: 0
            }
        );
        drop(queue);
        drop(other);

        let queue = LocalIndexQueue::open(&path).unwrap();
        assert_eq!(queue.recover_interrupted().unwrap(), 0);
        let next = queue.claim_next().unwrap().unwrap();
        assert_eq!(next.generation, 2);
        assert!(!queue.finish(&first, true).unwrap());
        assert!(queue.finish(&next, true).unwrap());
        assert!(!queue.has_pending("repo").unwrap());
        assert!(queue.claim_next().unwrap().is_none());
    }

    #[test]
    fn interrupted_preparation_is_reclaimed_and_the_old_claim_is_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.sqlite");
        let queue = LocalIndexQueue::open(&path).unwrap();
        queue.enqueue("repo", "brain", dir.path()).unwrap();
        let interrupted = queue.claim_next().unwrap().unwrap();
        drop(queue);

        let queue = LocalIndexQueue::open(&path).unwrap();
        assert_eq!(queue.recover_interrupted().unwrap(), 1);
        let resumed = queue.claim_next().unwrap().unwrap();
        assert_eq!(resumed.generation, interrupted.generation);
        assert!(!queue.is_current(&interrupted).unwrap());
        assert!(!queue.finish(&interrupted, true).unwrap());
        assert!(queue.is_current(&resumed).unwrap());
        assert!(queue.finish(&resumed, true).unwrap());
    }

    #[test]
    fn queue_survives_restart_but_does_not_carry_jobs_to_a_replacement_graph() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.sqlite");
        let queue = LocalIndexQueue::open(&path).unwrap();
        assert_eq!(queue.bind_publication("first").unwrap(), 0);
        queue.enqueue("repo", "brain", dir.path()).unwrap();
        let first = queue.claim_next().unwrap().unwrap();
        drop(queue);

        let queue = LocalIndexQueue::open(&path).unwrap();
        assert_eq!(queue.bind_publication("first").unwrap(), 0);
        assert_eq!(queue.recover_interrupted().unwrap(), 1);
        assert!(queue.has_pending("repo").unwrap());
        assert_eq!(queue.bind_publication("second").unwrap(), 1);
        assert_eq!(queue.recover_interrupted().unwrap(), 0);
        assert!(queue.claim_next().unwrap().is_none());
        queue.enqueue("repo", "brain", dir.path()).unwrap();
        assert!(!queue.is_current(&first).unwrap());
        assert!(queue.claim_next().unwrap().is_some());
    }

    #[test]
    fn removed_or_rebound_root_loses_publication_authority_until_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktree");
        let moved = dir.path().join("moved");
        let queue = LocalIndexQueue::open(&dir.path().join("queue.sqlite")).unwrap();
        queue.enqueue("repo", "brain", &root).unwrap();
        let old = queue.claim_next().unwrap().unwrap();

        queue.enqueue("repo", "brain", &moved).unwrap();
        queue.enqueue("repo", "brain", &root).unwrap();
        assert!(
            !queue.is_current(&old).unwrap(),
            "a binding ABA must be fenced"
        );
        assert!(queue.cancel("repo").unwrap());
        assert!(!queue.has_pending("repo").unwrap());
        queue.enqueue("repo", "brain", &root).unwrap();
        queue.enqueue("other", "brain", &moved).unwrap();
        assert!(
            queue.claim_next().unwrap().is_none(),
            "one preparation slot"
        );
        assert!(!queue.is_current(&old).unwrap());
        assert!(queue.finish(&old, false).unwrap());
        let refreshed = queue.claim_next().unwrap().unwrap();
        assert!(queue.is_current(&refreshed).unwrap());
        assert!(!queue.finish(&old, true).unwrap());
    }

    #[test]
    fn pending_jobs_are_fifo_and_retries_do_not_block_ready_work() {
        let dir = tempfile::tempdir().unwrap();
        let queue = LocalIndexQueue::open(&dir.path().join("queue.sqlite")).unwrap();
        // Lexicographic and enqueue order disagree.
        queue.enqueue("retry", "brain", dir.path()).unwrap();
        queue.enqueue("prior", "brain", dir.path()).unwrap();
        let failed = queue.claim_next().unwrap().unwrap();
        assert_eq!(failed.repo_uid, "retry");
        queue.finish(&failed, false).unwrap();
        queue.conn.execute(
            "UPDATE local_index_jobs SET retry_after = unixepoch() + 60 WHERE repo_uid = 'retry'",
            [],
        ).unwrap();
        queue.enqueue("retry", "brain", dir.path()).unwrap();
        let other = queue.claim_next().unwrap().unwrap();
        assert_eq!(other.repo_uid, "prior");
        queue.finish(&other, true).unwrap();
        assert!(queue.claim_next().unwrap().is_none());

        queue
            .conn
            .execute(
                "UPDATE local_index_jobs SET retry_after = 0 WHERE repo_uid = 'retry'",
                [],
            )
            .unwrap();
        let resumed = queue.claim_next().unwrap().unwrap();
        assert_eq!(resumed.repo_uid, "retry");
        assert_eq!(resumed.generation, failed.generation);
    }
}
