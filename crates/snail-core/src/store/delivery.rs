use super::*;

pub struct ScheduledSend {
    pub id: i64,
    pub subject: String,
    pub at: i64,
}

impl Store {
    /// Commit the queued delivery before removing the editable draft, in one transaction.
    pub fn enqueue_delivery(
        &self,
        account: i64,
        raw_hash: &str,
        draft: Option<(i64, &str)>,
        at: Option<i64>,
        subject: &str,
        now: i64,
    ) -> Result<()> {
        anyhow::ensure!(
            at.is_none_or(|at| at > now),
            "Choose a future delivery time."
        );
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let old = if let Some((id, hash)) = draft {
                tx.query_row("SELECT COALESCE(d.private,0),d.encryption FROM message m LEFT JOIN draft_replica d ON d.message_id=m.id
                    WHERE m.id=?1 AND m.account_id=?2 AND m.raw_hash=?3", params![id,account,hash],
                    |row| Ok((row.get::<_,bool>(0)?,row.get::<_,Option<String>>(1)?)))
                    .optional()?.map(|(private,mode)| (id,hash,private,mode))
            } else { None };
            let payload = serde_json::json!({"raw_hash": raw_hash, "subject": subject,
                "draft_hash": old.as_ref().map(|(_,hash,_,_)|hash),
                "private": old.as_ref().is_some_and(|(_,_,private,_)| *private),
                "encryption": old.as_ref().and_then(|(_,_,_,mode)|mode.as_deref())});
            tx.execute(
                "INSERT INTO pending_op
                 (account_id,target_kind,operation,payload_json,idempotency_key,created_at,updated_at,not_before)
                 VALUES (?1,'message','send',?2,?3,?4,?4,?5)
                 ON CONFLICT(idempotency_key) DO UPDATE SET state='pending',attempts=0,last_error=NULL,
                 updated_at=excluded.updated_at,payload_json=excluded.payload_json
                 WHERE pending_op.state='cancelled'",
                params![account, payload.to_string(), format!("compose:{account}:{raw_hash}:{}", at.unwrap_or_default()), now, at],
            )?;
            if let Some((id, _, _, _)) = old {
                tx.execute("DELETE FROM message WHERE id=?1 AND account_id=?2", params![id, account])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn claim_send(&self, id: i64, now: i64) -> Result<bool> {
        self.with_db(|conn| {
            Ok(conn.execute(
                "UPDATE pending_op SET state='sending',updated_at=?2
             WHERE id=?1 AND operation='send' AND state IN ('pending','failed') AND
                (not_before IS NULL OR not_before <= ?2)",
                params![id, now],
            )? == 1)
        })
    }

    pub fn release_send_claim(&self, id: i64, previous_state: &str) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE pending_op SET state=?2 WHERE id=?1 AND state='sending'",
                params![id, previous_state],
            )?;
            Ok(())
        })
    }

    /// Don't automatically send again if the app stopped before it could record a result.
    pub fn mark_interrupted_sends(&self, account: Option<i64>, now: i64) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE pending_op SET state='dead',updated_at=?2,
              last_error='Delivery was interrupted. Check Sent before retrying.'
              WHERE operation='send' AND state='sending' AND updated_at <= ?2-1800
                AND (?1 IS NULL OR account_id=?1)",
                params![account, now],
            )?;
            Ok(())
        })
    }

    pub fn due_sends(&self, account: Option<i64>, limit: u32, now: i64) -> Result<Vec<OpRow>> {
        self.with_db(|conn| {
            let mut query = conn.prepare(
                "SELECT id, account_id, target_kind, target_id, operation, payload_json,
                        idempotency_key, attempts, state, last_error
                 FROM pending_op
                 WHERE operation='send' AND state IN ('pending','failed')
                   AND (?1 IS NULL OR account_id=?1)
                   AND (not_before IS NULL OR (not_before <= ?2 AND (state='pending' OR updated_at <= ?2-30)))
                 ORDER BY COALESCE(not_before,created_at),id LIMIT ?3",
            )?;
            let rows = query.query_map(params![account, now, limit], |row| {
                Ok(OpRow {
                    id: row.get(0)?, account_id: row.get(1)?, target_kind: row.get(2)?,
                    target_id: row.get(3)?, operation: row.get(4)?, payload_json: row.get(5)?,
                    idempotency_key: row.get(6)?, attempts: row.get(7)?, state: row.get(8)?,
                    last_error: row.get(9)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn due_scheduled_send_accounts(&self, now: i64) -> Result<Vec<i64>> {
        self.with_db(|conn| {
            let mut query = conn.prepare(
                "SELECT DISTINCT account_id FROM pending_op WHERE operation='send'
                 AND not_before <= ?1 AND (state='pending' OR (state='failed' AND updated_at <= ?1-30))",
            )?;
            let rows = query.query_map([now], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn scheduled_sends(&self) -> Result<Vec<ScheduledSend>> {
        self.with_db(|conn| {
            let mut query = conn.prepare(
                "SELECT id, json_extract(payload_json,'$.subject'), not_before
                 FROM pending_op WHERE operation='send' AND state='pending' AND not_before IS NOT NULL
                 ORDER BY not_before,id",
            )?;
            let rows = query.query_map([], |row| Ok(ScheduledSend {
                id: row.get(0)?,
                subject: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                at: row.get(2)?,
            }))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn cancel_scheduled_send(&self, id: i64, now: i64) -> Result<bool> {
        let (account, payload) = match self.with_db(|conn| {
            Ok(conn
                .query_row(
                    "SELECT account_id,payload_json FROM pending_op
                WHERE id=?1 AND operation='send' AND state='pending' AND not_before IS NOT NULL",
                    [id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?)
        })? {
            Some(item) => item,
            None => return Ok(false),
        };
        let payload: serde_json::Value = serde_json::from_str(&payload)?;
        let hash = payload["draft_hash"]
            .as_str()
            .or(payload["raw_hash"].as_str())
            .context("The scheduled message has no draft data")?;
        let raw = self
            .cache()
            .get(hash)?
            .context("The scheduled draft is missing from the cache")?;
        let parsed = crate::mime::parse_raw(&raw)?;
        let mailbox = match self.mailbox_by_kind(account, "drafts")? {
            Some((id, _)) => id,
            None => self.ensure_mailbox(account, "Drafts", "drafts")?,
        };
        self.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            if tx.execute("UPDATE pending_op SET state='cancelled',updated_at=?2
                WHERE id=?1 AND operation='send' AND state='pending' AND not_before IS NOT NULL",
                params![id,now])? != 1 { return Ok(false); }
            let message = super::drafts::put_draft(&tx, account, mailbox, None, hash, &parsed, now)?;
            tx.execute("INSERT INTO draft_replica(account_id,message_id,private,changed_at,encryption) VALUES (?1,?2,?3,?4,?5)",
                params![account,message,payload["private"].as_bool().unwrap_or(false),now,payload["encryption"].as_str()])?;
            tx.commit()?;
            Ok(true)
        })
    }
}
