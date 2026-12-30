//! A trusted operator keeps the current deletion ledger outside the backup
//! being restored. Import it while the restored project is still offline.
use super::*;
use contracts::catalog::ProjectScope;

#[derive(sqlx::FromRow)]
struct Marker {
    session_id: Uuid,
    generation: i64,
    action: String,
    receipt: Uuid,
    requested: f64,
}

/// Opaque, content-free snapshot from the authoritative project. The recovery
/// caller must quiesce writes before capture and supply a separate target.
pub struct Ledger {
    project: ProjectScope,
    markers: Vec<Marker>,
    revoked: Vec<Uuid>,
    disabled: Vec<Uuid>,
}

impl Sessions<'_> {
    pub async fn ledger(&self) -> Result<Ledger> {
        let mut tx = self.begin().await?;
        let p = &self.service.scope;
        let markers = sqlx::query_as(
            "SELECT session_id,generation,action,receipt,extract(epoch FROM requested_at)::float8 AS requested
             FROM irminsul.deletion_markers WHERE tenant_id=$1 AND project_id=$2 ORDER BY session_id,generation"
        ).bind(&p.tenant).bind(&p.project).fetch_all(&mut *tx.tx).await.map_err(outage)?;
        let disabled = sqlx::query_scalar(
            "SELECT id FROM irminsul.memory_sessions WHERE tenant_id=$1 AND project_id=$2 AND NOT access_current",
        ).bind(&p.tenant).bind(&p.project).fetch_all(&mut *tx.tx).await.map_err(outage)?;
        let revoked = sqlx::query_scalar(
            "SELECT run_id FROM irminsul.memory_bindings WHERE tenant_id=$1 AND project_id=$2
             AND (revoked_at IS NOT NULL OR valid_until<=clock_timestamp())",
        )
        .bind(&p.tenant)
        .bind(&p.project)
        .fetch_all(&mut *tx.tx)
        .await
        .map_err(outage)?;
        tx.commit().await.map_err(outage)?;
        Ok(Ledger {
            project: p.clone(),
            markers,
            revoked,
            disabled,
        })
    }

    /// Receipts from another copy do not prove this copy was erased. Reopen
    /// every applicable marker and remove the restored payloads atomically.
    pub async fn reconcile_restore(&self, ledger: &Ledger) -> Result<usize> {
        if ledger.project != self.service.scope {
            return Err(Failure::Denied);
        }
        let mut tx = self.begin().await?;
        let p = &ledger.project;
        sqlx::query(
            "UPDATE irminsul.memory_sessions SET author_grant=NULL
             WHERE tenant_id=$1 AND project_id=$2 AND id=ANY($3) AND access_current",
        )
        .bind(&p.tenant)
        .bind(&p.project)
        .bind(&ledger.disabled)
        .execute(&mut *tx.tx)
        .await
        .map_err(outage)?;
        for m in &ledger.markers {
            let found: Option<Uuid> = sqlx::query_scalar(
                "UPDATE irminsul.memory_sessions SET generation=greatest(generation,$4+1::bigint),
                 revoked_at=CASE WHEN $5='memory_reset' THEN revoked_at ELSE coalesce(revoked_at,clock_timestamp()) END,
                 writer=NULL,epoch=NULL,lease_until=NULL
                 WHERE tenant_id=$1 AND project_id=$2 AND id=$3 RETURNING audit_ref"
            ).bind(&p.tenant).bind(&p.project).bind(m.session_id).bind(m.generation).bind(&m.action)
              .fetch_optional(&mut *tx.tx).await.map_err(outage)?;
            if found.is_none() {
                continue;
            }
            let written = sqlx::query(
                "INSERT INTO irminsul.deletion_markers AS d
                  (tenant_id,project_id,session_id,generation,action,receipt,requested_at)
                 VALUES ($1,$2,$3,$4,$5,$6,to_timestamp($7))
                 ON CONFLICT (tenant_id,project_id,session_id,generation)
                 DO UPDATE SET erased_at=NULL WHERE d.receipt=excluded.receipt AND d.action=excluded.action"
            ).bind(&p.tenant).bind(&p.project).bind(m.session_id).bind(m.generation).bind(&m.action)
              .bind(m.receipt).bind(m.requested).execute(&mut *tx.tx).await.map_err(outage)?;
            if written.rows_affected() != 1 {
                return Err(Failure::Unavailable);
            }
        }
        sqlx::query(
            "UPDATE irminsul.memory_bindings SET revoked_at=clock_timestamp()
             WHERE tenant_id=$1 AND project_id=$2 AND run_id=ANY($3) AND revoked_at IS NULL",
        )
        .bind(&p.tenant)
        .bind(&p.project)
        .bind(&ledger.revoked)
        .execute(&mut *tx.tx)
        .await
        .map_err(outage)?;
        let count = erase(&mut tx, true).await?;
        tx.commit().await.map_err(outage)?;
        Ok(count)
    }

    /// Process up to 100 pending receipts. Run after each expiry sweep.
    pub async fn erase_batch(&self) -> Result<usize> {
        let mut tx = self.begin().await?;
        let count = erase(&mut tx, false).await?;
        tx.commit().await.map_err(outage)?;
        Ok(count)
    }
}

async fn erase(tx: &mut ScopedTx, restore: bool) -> Result<usize> {
    let p = tx.identity.scope.clone();
    sqlx::query("SELECT set_config('irminsul.cleanup','on',true)")
        .execute(&mut *tx.tx)
        .await
        .map_err(outage)?;
    let rows:Vec<(Uuid,i64,Uuid)>=sqlx::query_as(
        "SELECT d.session_id,d.generation,s.audit_ref FROM irminsul.deletion_markers d
         JOIN irminsul.memory_sessions s ON (s.tenant_id,s.project_id,s.id)=(d.tenant_id,d.project_id,d.session_id)
         WHERE d.tenant_id=$1 AND d.project_id=$2 AND d.erased_at IS NULL AND s.generation>d.generation
         ORDER BY d.requested_at LIMIT $3 FOR UPDATE OF d"
    ).bind(&p.tenant).bind(&p.project).bind((!restore).then_some(100_i64))
      .fetch_all(&mut *tx.tx).await.map_err(outage)?;
    for &(session, generation, reference) in &rows {
        for sql in [
            "DELETE FROM irminsul.memory_turns
             WHERE tenant_id=$1 AND project_id=$2 AND session_id=$3 AND generation=$4",
            "DELETE FROM irminsul.checkpoints c USING irminsul.memory_bindings b
             WHERE (c.tenant_id,c.project_id,c.run_id)=(b.tenant_id,b.project_id,b.run_id)
               AND b.tenant_id=$1 AND b.project_id=$2 AND b.session_id=$3 AND b.generation=$4",
            "UPDATE irminsul.memory_bindings SET dependencies='{}'
             WHERE tenant_id=$1 AND project_id=$2 AND session_id=$3 AND generation=$4",
            "UPDATE irminsul.deletion_markers SET erased_at=clock_timestamp()
             WHERE tenant_id=$1 AND project_id=$2 AND session_id=$3 AND generation=$4",
        ] {
            sqlx::query(sql)
                .bind(&p.tenant)
                .bind(&p.project)
                .bind(session)
                .bind(generation)
                .execute(&mut *tx.tx)
                .await
                .map_err(outage)?;
        }
        audit(
            tx,
            Evidence {
                kind: "memory_erased",
                reason: if restore { "restore" } else { "cleanup" },
                outcome: "erased",
                count: 0,
                grant: None,
                reference: Some(reference),
                run: None,
            },
        )
        .await?;
    }
    Ok(rows.len())
}
