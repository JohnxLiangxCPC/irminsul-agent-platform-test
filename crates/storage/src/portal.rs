//! Website sessions are independent of runtime memory and delegated gateway grants.
use crate::{Error, Identity};
use contracts::catalog::ProjectScope;
use sqlx::{PgPool, Postgres, Transaction, types::Uuid};

type Tx = Transaction<'static, Postgres>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Site {
    Portal,
    Studio,
}

impl Site {
    pub fn name(self) -> &'static str {
        match self {
            Self::Portal => "portal",
            Self::Studio => "studio",
        }
    }
}

pub struct Account {
    pub subject: Uuid,
    pub display_name: String,
    pub identity: Identity,
}

#[derive(Clone)]
pub struct Sessions {
    pool: PgPool,
    site: Site,
    scope: ProjectScope,
}

impl Sessions {
    pub async fn new(pool: PgPool, site: Site, scope: ProjectScope) -> Result<Self, Error> {
        let safe: bool = sqlx::query_scalar(
            "SELECT current_user=session_user AND irminsul.web_site($1)
               AND NOT (rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb OR rolreplication)
               AND NOT pg_has_role(n.nspowner,'MEMBER')
               AND NOT pg_has_role(CASE WHEN $1='portal' THEN 'irminsul_app'::name
                                        ELSE 'irminsul_portal'::name END,'MEMBER')
             FROM pg_roles CROSS JOIN pg_namespace n
             WHERE rolname=current_user AND n.nspname='irminsul'",
        )
        .bind(site.name())
        .fetch_one(&pool)
        .await?;
        if !safe || scope.tenant.trim().is_empty() || scope.project.trim().is_empty() {
            return Err(Error::UnsafeRole);
        }
        Ok(Self { pool, site, scope })
    }

    async fn begin(&self, hash: &[u8]) -> Result<Tx, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "SELECT set_config('irminsul.tenant',$1,true),set_config('irminsul.project',$2,true),
                    set_config('irminsul.session_hash',encode($3,'hex'),true)",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
        Ok(tx)
    }

    async fn account(&self, tx: &mut Tx, subject: Uuid) -> Result<Account, Error> {
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(subject.to_string())
            .execute(&mut **tx)
            .await?;
        let (display_name, actor): (String, Option<String>) = sqlx::query_as(
            "SELECT display_name,studio_actor FROM irminsul.portal_memberships
             WHERE tenant_id=$1 AND project_id=$2 AND site=$3 AND subject_id=$4",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(self.site.name())
        .bind(subject)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::Forbidden)?;
        Ok(Account {
            subject,
            display_name,
            identity: Identity {
                scope: self.scope.clone(),
                actor: actor.unwrap_or_else(|| subject.to_string()),
            },
        })
    }

    async fn permitted(&self, tx: &mut Tx, account: &Account) -> Result<bool, Error> {
        if self.site == Site::Portal {
            return Ok(true);
        }
        let actor = &account.identity.actor;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(actor)
            .execute(&mut **tx)
            .await?;
        let current = sqlx::query_scalar::<_, bool>(
            "SELECT irminsul.has_role('author') OR irminsul.has_role('publisher')
                    OR irminsul.has_role('viewer') OR irminsul.has_role('auditor')",
        )
        .fetch_one(&mut **tx)
        .await?;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(account.subject.to_string())
            .execute(&mut **tx)
            .await?;
        Ok(current)
    }

    async fn event(&self, tx: &mut Tx, account: &Account, action: &str) -> Result<(), Error> {
        let actor = &account.identity.actor;
        sqlx::query("SELECT set_config('irminsul.actor',$1,true)")
            .bind(actor)
            .execute(&mut **tx)
            .await?;
        let id: Uuid = sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(&mut **tx)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO irminsul.audit_events
             (tenant_id,project_id,event_id,actor_id,service,event_type,reason_code,outcome,operation_id)
             VALUES ($1,$2,$3,$4,$5,$6,'session','accepted',$3::uuid::text)",
        )
        .bind(&self.scope.tenant).bind(&self.scope.project).bind(id).bind(actor)
        .bind(self.site.name()).bind(action).execute(&mut **tx).await?;
        let queued = sqlx::query(
            "INSERT INTO irminsul.outbox (tenant_id,project_id,event_id) VALUES ($1,$2,$3)",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(id)
        .execute(&mut **tx)
        .await?;
        if inserted.rows_affected() != 1 || queued.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        Ok(())
    }

    pub async fn reject(&self, reason: &'static str) -> Result<(), Error> {
        sqlx::query("INSERT INTO irminsul.sign_in_failures (site,reason) VALUES ($1,$2)")
            .bind(self.site.name())
            .bind(reason)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The caller supplies only a verified issuer and subject, never email or a provider role.
    pub async fn login(&self, issuer: &str, external: &str, hash: &[u8]) -> Result<(), Error> {
        let mut tx = self.begin(hash).await?;
        sqlx::query(
            "SELECT set_config('irminsul.issuer',$1,true),set_config('irminsul.subject',$2,true)",
        )
        .bind(issuer)
        .bind(external)
        .execute(&mut *tx)
        .await?;
        let subject: Uuid = sqlx::query_scalar(
            "SELECT id FROM irminsul.portal_subjects WHERE issuer=$1 AND external_subject=$2",
        )
        .bind(issuer)
        .bind(external)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Forbidden)?;
        let account = self.account(&mut tx, subject).await?;
        if !self.permitted(&mut tx, &account).await? {
            return Err(Error::Forbidden);
        }
        let inserted = sqlx::query(
            "INSERT INTO irminsul.portal_sessions (tenant_id,project_id,subject_id,site,token_hash)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(subject)
        .bind(self.site.name())
        .bind(hash)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(Error::IncompleteWrite);
        }
        self.event(&mut tx, &account, "login").await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn resolve(&self, hash: &[u8], logout: bool) -> Result<Option<Account>, Error> {
        let mut tx = self.begin(hash).await?;
        let record: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT subject_id, created_at > clock_timestamp()-interval '8 hours'
                           AND last_seen > clock_timestamp()-interval '15 minutes'
             FROM irminsul.portal_sessions WHERE tenant_id=$1 AND project_id=$2
               AND site=$3 AND token_hash=$4 FOR UPDATE",
        )
        .bind(&self.scope.tenant)
        .bind(&self.scope.project)
        .bind(self.site.name())
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((subject, active)) = record else {
            return Ok(None);
        };
        let account = self.account(&mut tx, subject).await?;
        let active = active && self.permitted(&mut tx, &account).await?;
        let query = if logout || !active {
            "DELETE FROM irminsul.portal_sessions WHERE site=$1 AND token_hash=$2"
        } else {
            "UPDATE irminsul.portal_sessions SET last_seen=clock_timestamp() WHERE site=$1 AND token_hash=$2"
        };
        if sqlx::query(query)
            .bind(self.site.name())
            .bind(hash)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            != 1
        {
            return Err(Error::IncompleteWrite);
        }
        if active && logout {
            self.event(&mut tx, &account, "logout").await?;
        }
        tx.commit().await?;
        Ok(active.then_some(account))
    }
}
