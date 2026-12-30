use super::{app_pool, principal};
use crate::{Error, Identity, drafts::DraftStore};
use contracts::catalog::{Catalog, CatalogTool, Effect, ModelCapability};
use definition::{CompileError, Policy};
use sqlx::PgPool;

const YAML: &str = include_str!("../../../../spec/fixtures/pr-summarizer.yaml");

fn actor(name: &str) -> Identity {
    principal("north", "review", name)
}

pub(super) fn catalog() -> Catalog {
    Catalog {
        scope: actor("alice").scope,
        connection_ref: "sandbox".into(),
        models: vec![ModelCapability {
            alias: "review-fast".into(),
            tool_calling: true,
            max_output_tokens: 1024,
        }],
        tools: vec![CatalogTool {
            namespace: "engineering".into(),
            name: "github__read_pr".into(),
            target_id: "private-target".into(),
            effect: Some(Effect::Read),
            schema_digest: Some([1; 32]),
        }],
    }
}

async fn fixture(owner: &PgPool) -> Result<PgPool, Error> {
    sqlx::raw_sql(include_str!("identities.sql"))
        .execute(owner)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO irminsul.project_roles VALUES
            ('north', 'review', 'other-author', 'author'),
            ('north', 'review', 'reader', 'auditor'),
            ('south', 'review', 'alice', 'author');",
    )
    .execute(owner)
    .await?;
    Ok(app_pool(owner).await)
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn concurrent_edit_has_one_winner_and_a_redacted_history(owner: PgPool) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let second = app_pool(&owner).await;
    let alice = DraftStore {
        pool: &app,
        identity: &actor("alice"),
    };
    let other = DraftStore {
        pool: &second,
        identity: &actor("other-author"),
    };
    let first = alice.create("create", YAML).await?;
    assert_eq!(first.revision, 1);
    let left = YAML.replace("Summarize", "First change");
    let right = YAML.replace("Summarize", "Second change");
    let race = tokio::join!(alice.update(first, &left), other.update(first, &right));
    let (second, winner, text) = match race {
        (Ok(head), Err(Error::StaleRevision)) => (head, "alice", "First change"),
        (Err(Error::StaleRevision), Ok(head)) => (head, "other-author", "Second change"),
        _ => panic!("expected exactly one successful conditional edit"),
    };
    assert_eq!(second.revision, 2);
    let draft = alice.read(first.agent_id).await?;
    assert_eq!(draft.head, second);
    assert!(
        draft.definition["spec"]["instructions"]
            .as_str()
            .unwrap()
            .starts_with(text)
    );
    assert!(matches!(
        alice.delete(first).await,
        Err(Error::StaleRevision)
    ));
    assert!(matches!(
        alice
            .freeze("f", first, &catalog(), &Policy::default())
            .await,
        Err(Error::StaleRevision)
    ));
    let reader = DraftStore {
        pool: &app,
        identity: &actor("reader"),
    };
    assert!(matches!(
        reader.read(first.agent_id).await,
        Err(Error::Forbidden)
    ));
    let history = reader.history(first.agent_id).await?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].changed_fields, ["instructions"]);
    assert_eq!(history[1].actor_id, winner);
    assert_eq!(history[1].revision, 2);
    let serialized = serde_json::to_string(&history).unwrap();
    for private in [
        "Summarize",
        "First change",
        "Second change",
        "review-fast",
        "github__read_pr",
    ] {
        assert!(!serialized.contains(private));
    }
    let joined: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.draft_changes
         JOIN irminsul.audit_events USING (tenant_id, project_id, event_id)
         JOIN irminsul.outbox USING (tenant_id, project_id, event_id)",
    )
    .fetch_one(&owner)
    .await?;
    assert_eq!(joined, 2);
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn frozen_version_survives_edit_deletion_and_recreation(owner: PgPool) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let alice = DraftStore {
        pool: &app,
        identity: &actor("alice"),
    };
    let publisher = DraftStore {
        pool: &app,
        identity: &actor("pat"),
    };
    let draft = alice.create("key", YAML).await?;
    let catalog = catalog();
    let policy = Policy::default();
    let original = alice.freeze("key", draft, &catalog, &policy).await?;
    let (snapshot, _) = definition::compile(YAML, &catalog.scope, &catalog, &policy)?;
    let expected = serde_json::to_string(snapshot.definition()).unwrap();
    assert_eq!(original.version, 1);
    assert_eq!(original.digest, snapshot.digest());
    let edited = YAML.replace("Summarize", "Review");
    let next = alice.update(draft, &edited).await?;
    let updated = alice.freeze("second", next, &catalog, &policy).await?;
    assert_eq!(updated.version, 2);
    assert_ne!(updated.digest, original.digest);
    assert_ne!(updated.version_id, original.version_id);
    assert_eq!(alice.create("key", YAML).await?, draft);
    assert_eq!(
        alice.freeze("key", draft, &catalog, &policy).await?,
        original
    );
    assert!(matches!(
        alice.freeze("key", next, &catalog, &policy).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        alice.create("key", &edited).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        alice.create("duplicate", YAML).await,
        Err(Error::Conflict)
    ));
    alice.delete(next).await?;
    assert!(matches!(
        alice.read(draft.agent_id).await,
        Err(Error::NotFound)
    ));
    let erased: bool = sqlx::query_scalar(
        "SELECT definition = '{}'::jsonb AND deleted_at IS NOT NULL FROM irminsul.drafts",
    )
    .fetch_one(&owner)
    .await?;
    assert!(erased);
    let frozen = publisher.version(original.version_id).await?;
    assert_eq!(frozen.reference, original);
    assert_eq!(frozen.content.get(), expected);
    assert!(!expected.contains("private-target") && !expected.contains("sandbox"));
    let recreated = alice.create("recreate", &edited).await?;
    assert_eq!(recreated.agent_id, draft.agent_id);
    assert_eq!(recreated.revision, 4);
    assert!(matches!(
        alice.update(draft, YAML).await,
        Err(Error::StaleRevision)
    ));
    let history = alice.history(draft.agent_id).await?;
    assert_eq!(
        history
            .iter()
            .map(|c| c.action.as_str())
            .collect::<Vec<_>>(),
        [
            "draft_created",
            "version_frozen",
            "draft_updated",
            "version_frozen",
            "draft_deleted",
            "draft_created"
        ]
    );
    assert_eq!(history[1].version_id, Some(original.version_id));
    assert_eq!(
        alice.version(original.version_id).await?.content.get(),
        expected
    );
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn validate_at_save_and_check_current_authority_at_freeze(
    owner: PgPool,
) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let alice = DraftStore {
        pool: &app,
        identity: &actor("alice"),
    };
    let bob = DraftStore {
        pool: &app,
        identity: &actor("bob"),
    };
    assert!(matches!(
        bob.create("create", YAML).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        alice.create("", YAML).await,
        Err(Error::InvalidKey)
    ));
    assert!(matches!(
        alice
            .create("create", &YAML.replace("Summarize", "password=example"))
            .await,
        Err(Error::Definition(CompileError::SensitiveContent))
    ));
    let draft = alice.create("create", YAML).await?;
    assert!(matches!(
        alice
            .update(draft, &YAML.replace("pr-summarizer", "renamed"))
            .await,
        Err(Error::Conflict)
    ));
    let policy = Policy::default();
    let mut unauthorized = catalog();
    unauthorized.scope.tenant = "south".into();
    assert!(matches!(
        alice.freeze("freeze", draft, &unauthorized, &policy).await,
        Err(Error::Definition(CompileError::InvalidScope))
    ));
    let mut missing = catalog();
    missing.tools.clear();
    assert!(matches!(
        alice.freeze("freeze", draft, &missing, &policy).await,
        Err(Error::Definition(CompileError::ToolUnavailable))
    ));
    let version = alice.freeze("freeze", draft, &catalog(), &policy).await?;
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id = 'alice'")
        .execute(&owner)
        .await?;
    assert!(matches!(
        alice.freeze("revoked", draft, &catalog(), &policy).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        bob.version(version.version_id).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        bob.history(draft.agent_id).await,
        Err(Error::NotFound)
    ));
    for who in [
        principal("south", "review", "alice"),
        principal("north", "other", "alice"),
    ] {
        let other = DraftStore {
            pool: &app,
            identity: &who,
        };
        assert!(matches!(
            other.read(draft.agent_id).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            other.update(draft, YAML).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            other.version(version.version_id).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            other.history(draft.agent_id).await,
            Err(Error::NotFound)
        ));
        assert_ne!(other.create("create", YAML).await?.agent_id, draft.agent_id);
    }
    assert_eq!(alice.history(draft.agent_id).await?.len(), 2);
    Ok(())
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn failed_evidence_rolls_back_and_corrupt_content_is_rejected(
    owner: PgPool,
) -> Result<(), Error> {
    let app = fixture(&owner).await?;
    let alice = DraftStore {
        pool: &app,
        identity: &actor("alice"),
    };
    let head = alice.create("create", YAML).await?;
    sqlx::query(
        "REVOKE INSERT (tenant_id, project_id, event_id) ON irminsul.outbox FROM irminsul_app",
    )
    .execute(&owner)
    .await?;
    assert!(matches!(
        alice
            .update(head, &YAML.replace("Summarize", "Review"))
            .await,
        Err(Error::Database(_))
    ));
    assert!(matches!(
        alice
            .freeze("freeze", head, &catalog(), &Policy::default())
            .await,
        Err(Error::Database(_))
    ));
    assert_eq!(alice.read(head.agent_id).await?.head, head);
    assert_eq!(alice.history(head.agent_id).await?.len(), 1);
    sqlx::query(
        "GRANT INSERT (tenant_id, project_id, event_id) ON irminsul.outbox TO irminsul_app",
    )
    .execute(&owner)
    .await?;
    let version = alice
        .freeze("freeze", head, &catalog(), &Policy::default())
        .await?;
    assert_eq!(version.version, 1);
    // Simulate a damaged backup as the isolated migration owner.
    sqlx::query("UPDATE irminsul.versions SET content = '{}'")
        .execute(&owner)
        .await?;
    assert!(matches!(
        alice.version(version.version_id).await,
        Err(Error::CorruptVersion)
    ));
    Ok(())
}
