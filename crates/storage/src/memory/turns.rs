use super::*;

#[derive(sqlx::FromRow)]
struct Encrypted {
    run_id: Uuid,
    sources: Vec<Uuid>,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

impl Sessions<'_> {
    pub(super) async fn read(
        &self,
        tx: &mut ScopedTx,
        s: &Scope,
        grant: &Grant,
        limit: Budget,
    ) -> Result<Vec<Turn>> {
        if !grant.running {
            return Err(Failure::Denied);
        }
        if grant.busy {
            return Err(Failure::Busy);
        }
        // A revoked or missing source also excludes every answer derived from it.
        let rows: Vec<Encrypted> = sqlx::query_as(
            "SELECT run_id,sources,nonce,ciphertext FROM irminsul.memory_turns m
             WHERE tenant_id=$1 AND project_id=$2 AND session_id=$3 AND generation=$4
               AND NOT EXISTS (
                 SELECT FROM unnest(array_append(m.sources,m.run_id)) src WHERE NOT EXISTS (
                   SELECT FROM irminsul.memory_bindings b
                   WHERE (b.tenant_id,b.project_id,b.session_id,b.generation,b.run_id)=
                         (m.tenant_id,m.project_id,m.session_id,m.generation,src)
                     AND b.revoked_at IS NULL AND b.valid_until>clock_timestamp()
                 )
               )
             ORDER BY ordinal DESC LIMIT $5",
        )
        .bind(&s.project.tenant)
        .bind(&s.project.project)
        .bind(s.session)
        .bind(s.generation)
        .bind(grant.max_turns)
        .fetch_all(&mut *tx.tx)
        .await
        .map_err(outage)?;
        let history = rows
            .into_iter()
            .map(|row| {
                self.key
                    .open(s, row.run_id, row.sources, row.nonce, row.ciphertext)
            })
            .collect::<Result<Vec<_>>>()?;
        let turns = limit.select(
            Limits {
                turns: grant.max_turns as usize,
                context_tokens: grant.max_tokens as usize,
            },
            history,
        )?;
        // A shorter context, a new lease or another writer must never clear
        // earlier inputs to this same run.
        let dependencies = sources(&grant.dependencies, &turns)?;
        let updated = sqlx::query(
            "WITH acquired AS (
               UPDATE irminsul.memory_sessions s SET writer=r.id,epoch=r.lease_epoch,
                  lease_until=least(r.lease_until,s.expires_at),last_active=clock_timestamp()
               FROM irminsul.runs r
               WHERE s.tenant_id=$1 AND s.project_id=$2 AND s.id=$3 AND s.generation=$4
                 AND (r.tenant_id,r.project_id,r.id)=(s.tenant_id,s.project_id,$5)
                 AND r.lease_until>clock_timestamp() AND s.expires_at>clock_timestamp()
                 AND s.last_active+make_interval(secs=>s.idle_seconds)>clock_timestamp()
                 AND EXISTS (SELECT FROM irminsul.memory_bindings b
                     WHERE (b.tenant_id,b.project_id,b.run_id)=($1,$2,$5)
                       AND b.revoked_at IS NULL AND b.valid_until>clock_timestamp())
               RETURNING s.tenant_id,s.project_id,s.writer
             )
             UPDATE irminsul.memory_bindings b SET dependencies=$6 FROM acquired a
             WHERE (b.tenant_id,b.project_id,b.run_id)=(a.tenant_id,a.project_id,a.writer)",
        )
        .bind(&s.project.tenant)
        .bind(&s.project.project)
        .bind(s.session)
        .bind(s.generation)
        .bind(s.run)
        .bind(dependencies)
        .execute(&mut *tx.tx)
        .await
        .map_err(outage)?;
        if updated.rows_affected() != 1 {
            return Err(Failure::Denied);
        }
        Ok(turns)
    }

    pub(super) async fn write(
        &self,
        tx: &mut ScopedTx,
        s: &Scope,
        grant: &Grant,
        pair: &Pair,
    ) -> Result<Append> {
        if !grant.completed {
            return Err(Failure::Denied);
        }
        // Compare to the committed user and final checkpoints, never to tool
        // payloads, a draft, or a caller-supplied completion flag.
        let matched: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM irminsul.checkpoints c
                WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3 AND ordinal=0 AND payload=$4
            ) AND $5=(SELECT payload FROM irminsul.checkpoints
                WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3 AND ordinal>0
                ORDER BY ordinal DESC LIMIT 1) IS TRUE",
        )
        .bind(&s.project.tenant)
        .bind(&s.project.project)
        .bind(s.run)
        .bind(&pair.user)
        .bind(&pair.answer)
        .fetch_one(&mut *tx.tx)
        .await
        .map_err(outage)?;
        if !matched {
            return Err(Failure::Denied);
        }
        let replay: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM irminsul.memory_turns
             WHERE tenant_id=$1 AND project_id=$2 AND run_id=$3 AND session_id=$4 AND generation=$5)"
        ).bind(&s.project.tenant).bind(&s.project.project).bind(s.run).bind(s.session).bind(s.generation)
            .fetch_one(&mut *tx.tx).await.map_err(outage)?;
        if replay {
            return Ok(Append::Replayed);
        }
        if !grant.owns {
            return Err(Failure::Denied);
        }
        let redacted = (self.review)(pair).filter(|p| {
            !p.user.trim().is_empty()
                && !p.answer.trim().is_empty()
                && p.user.len() <= 4096
                && p.answer.len() <= 4096
        });
        let status = if let Some(text) = redacted {
            let (nonce, bytes) = self.key.seal(s, &text, &grant.dependencies)?;
            let added = sqlx::query(
                "INSERT INTO irminsul.memory_turns
                 (tenant_id,project_id,session_id,generation,run_id,sources,nonce,ciphertext)
                 SELECT $1,$2,$3,$4,$5,$6,$7,$8
                 WHERE NOT EXISTS (
                   SELECT FROM unnest(array_append($6::uuid[],$5)) src WHERE NOT EXISTS (
                      SELECT FROM irminsul.memory_bindings b WHERE
                       (b.tenant_id,b.project_id,b.session_id,b.generation,b.run_id)=($1,$2,$3,$4,src)
                       AND b.revoked_at IS NULL AND b.valid_until>clock_timestamp()
                   )
                 )"
            ).bind(&s.project.tenant).bind(&s.project.project).bind(s.session).bind(s.generation)
                .bind(s.run).bind(&grant.dependencies).bind(nonce.as_slice()).bind(bytes)
                .execute(&mut *tx.tx).await.map_err(outage)?;
            if added.rows_affected() != 1 {
                return Err(Failure::Denied);
            }
            Append::Stored
        } else {
            Append::Skipped
        };
        let released = sqlx::query(
            "UPDATE irminsul.memory_sessions SET writer=NULL,epoch=NULL,lease_until=NULL,
             last_active=clock_timestamp()
             WHERE tenant_id=$1 AND project_id=$2 AND id=$3 AND generation=$4
               AND writer=$5 AND epoch=$6 AND lease_until>clock_timestamp()",
        )
        .bind(&s.project.tenant)
        .bind(&s.project.project)
        .bind(s.session)
        .bind(s.generation)
        .bind(s.run)
        .bind(s.lease_epoch)
        .execute(&mut *tx.tx)
        .await
        .map_err(outage)?;
        if released.rows_affected() != 1 {
            return Err(Failure::Unavailable);
        }
        Ok(status)
    }
}
