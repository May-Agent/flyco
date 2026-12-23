//! The `CHECK` constraints and the domain enums say the same thing.
//!
//! Every text column holding a domain enum spells its tokens twice: once in
//! the enum, once in the migration's `CHECK (… IN (…))`. Before
//! `#[derive(skyzen::Column)]` the second copy was a comment asking the next
//! reader to keep them equal; [`ColumnEnum::TOKENS`] makes it a fact the
//! build checks.
//!
//! Both directions are covered. Every constrained column below must list
//! exactly its enum's tokens, in declaration order — and every text `CHECK`
//! the migrations contain must be one of the columns below, so adding a
//! constrained column without saying which enum guards it fails here rather
//! than drifting quietly.

use flyco_core::{
    ApprovalState, BudgetId, BudgetSignal, CloudProviderKind, HarnessKind, HostState,
    MachineOrigin, MachineState, ModelProvider, PausedReason, RepoAddedBy, Runtime,
    SessionActivity, SpendKind, StopReason,
};
use skyzen::sql;
use skyzen_services::Db;
use skyzen_services::sql::ColumnEnum;

use crate::testing::MIGRATIONS;

/// The harnesses that can carry a native credential — deliberately
/// narrower than every [`HarnessKind`]: Pi and May run on a session's
/// model account and have no linkable credential of their own.
fn native_harness_tokens() -> Vec<&'static str> {
    HarnessKind::NATIVE.map(|harness| harness.token()).to_vec()
}

/// Every text-valued `CHECK` in the schema, and the enum that owns it.
const CONSTRAINED: &[(&str, &str, &[&str])] = &[
    ("sessions", "harness", HarnessKind::TOKENS),
    ("sessions", "machine_origin", MachineOrigin::TOKENS),
    ("sessions", "activity", SessionActivity::TOKENS),
    ("sessions", "paused_reason", PausedReason::TOKENS),
    ("session_repos", "added_by", RepoAddedBy::TOKENS),
    ("spend_events", "kind", SpendKind::TOKENS),
    ("approvals", "state", ApprovalState::TOKENS),
    ("provider_accounts", "kind", CloudProviderKind::TOKENS),
    // `harness_accounts.harness` is asserted separately — its constraint
    // lists the native credential kinds, not every `HarnessKind`.
    // See `native_harness_tokens` above.
    ("model_accounts", "provider", ModelProvider::TOKENS),
    ("machines", "provider", CloudProviderKind::TOKENS),
    ("machines", "state", MachineState::TOKENS),
    ("machines", "runtime", Runtime::TOKENS),
    ("machines", "stopping_reason", StopReason::TOKENS),
    ("budget_signals", "signal", BudgetSignal::TOKENS),
    ("hosts", "state", HostState::TOKENS),
    (
        "user_storage_objects",
        "category",
        crate::storage_quota::StorageCategory::TOKENS,
    ),
];

/// One `CHECK (<column> IN ('a', 'b'))` found in a migration.
#[derive(Debug, PartialEq, Eq)]
struct Constraint {
    table: String,
    column: String,
    tokens: Vec<String>,
}

/// Reads every text-valued `IN` constraint out of the migrations.
///
/// Deliberately a scanner over the statements flyco actually writes rather
/// than a SQL parser: the migrations are the only input, one `CREATE TABLE`
/// per line-block with one column per line, and a parser would be a second
/// dialect to keep correct.
///
/// It does follow the one thing that would otherwise make it read a schema
/// nobody has: SQLite cannot drop a `CHECK`, so changing one means building
/// the table again beside the old, copying the rows, dropping the original
/// and renaming — and a scanner that ignored the drop and the rename would
/// report both the constraint that exists and the one that was replaced.
fn constraints() -> Vec<Constraint> {
    let mut found = Vec::new();
    let mut table = String::new();

    for line in MIGRATIONS.iter().flat_map(|sql| sql.lines()) {
        let trimmed = line.trim();
        // A dropped table takes its constraints with it.
        if let Some(rest) = trimmed.strip_prefix("DROP TABLE ") {
            let dropped = rest.trim().trim_end_matches(';').trim().to_owned();
            found.retain(|constraint: &Constraint| constraint.table != dropped);
            continue;
        }
        // An `ALTER TABLE … ADD COLUMN` names its table too, and a column
        // added later is as constrained as one declared at the start. A
        // rename carries every constraint of the old name to the new one,
        // which is how a rebuilt table ends up owning them.
        if let Some(rest) = trimmed.strip_prefix("ALTER TABLE ") {
            let mut words = rest.split_whitespace();
            let named = words.next().unwrap_or_default().to_owned();
            if (words.next(), words.next()) == (Some("RENAME"), Some("TO")) {
                let renamed = words
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches(';')
                    .to_owned();
                for constraint in &mut found {
                    if constraint.table == named {
                        constraint.table.clone_from(&renamed);
                    }
                }
                table = renamed;
                continue;
            }
            table = named;
        }
        if let Some(rest) = trimmed.strip_prefix("CREATE TABLE ") {
            table = rest
                .trim_start_matches("IF NOT EXISTS ")
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_end_matches('(')
                .to_owned();
            continue;
        }

        let Some(check) = trimmed.split_once("CHECK (").map(|(_, rest)| rest) else {
            continue;
        };
        let Some((column, list)) = check.split_once(" IN (") else {
            continue;
        };
        let Some((list, _)) = list.split_once(')') else {
            continue;
        };
        // `INTEGER … CHECK (enabled IN (0, 1))` is a boolean, not an enum.
        if !list.contains('\'') {
            continue;
        }

        found.push(Constraint {
            table: table.clone(),
            column: column.trim().to_owned(),
            tokens: list
                .split(',')
                .map(|token| token.trim().trim_matches('\'').to_owned())
                .collect(),
        });
    }
    found
}

#[test]
fn every_constrained_column_lists_exactly_its_enum_tokens() {
    let found = constraints();

    for (table, column, tokens) in CONSTRAINED {
        let constraint = found
            .iter()
            .find(|found| found.table == *table && found.column == *column)
            .unwrap_or_else(|| panic!("`{table}.{column}` has no CHECK constraint"));

        assert_eq!(
            constraint.tokens, *tokens,
            "`{table}.{column}` and its enum disagree about what may be stored"
        );
    }

    // `harness_accounts` admits only the kinds a credential exists for —
    // Pi and May run on a linked model account instead, so they stay out.
    let native: Vec<String> = native_harness_tokens()
        .iter()
        .map(|token| (*token).to_owned())
        .collect();
    let constraint = found
        .iter()
        .find(|found| found.table == "harness_accounts" && found.column == "harness")
        .expect("`harness_accounts.harness` has no CHECK constraint");
    assert_eq!(
        constraint.tokens, native,
        "`harness_accounts.harness` and the credential kinds disagree"
    );
}

#[test]
fn no_constrained_column_is_left_unguarded_by_an_enum() {
    for constraint in constraints() {
        assert!(
            CONSTRAINED.iter().any(|(table, column, _)| {
                *table == constraint.table && *column == constraint.column
            }) || (constraint.table == "harness_accounts" && constraint.column == "harness"),
            "`{}.{}` constrains a token set that no enum owns; add it to `CONSTRAINED`",
            constraint.table,
            constraint.column
        );
    }
}

/// The `0045` rebuild keeps what a live database holds: the session row
/// with its `model_account_id`, and every child row under it.
#[skyzen::test]
async fn the_gateway_migration_carries_sessions_and_their_children(db: Db) {
    // Everything but `0045` — a database as it stood before the rebuild.
    let rebuild = MIGRATIONS
        .iter()
        .position(|migration| migration.contains("Pi and May join the harnesses a session may run"))
        .expect("the gateway migration is registered");
    for migration in &MIGRATIONS[..rebuild] {
        for statement in crate::testing::statements(migration) {
            db.query(&statement)
                .execute()
                .await
                .unwrap_or_else(|error| panic!("failed to apply `{statement}`: {error}"));
        }
    }
    let user = crate::testing::seed_user(&db).await;
    let account = flyco_core::ModelAccountId::generate();
    let provider = ModelProvider::OpenAi;
    let credential = "sealed";
    sql!(
        db,
        "INSERT INTO model_accounts \
         (id, user_id, provider, label, credential_enc, linked_at_unix, expires_at_unix) \
         VALUES ({account}, {user.id}, {provider}, 'chatgpt', {credential}, 1, 2)"
    )
    .execute()
    .await
    .expect("seed the model account");
    let session = crate::sessions::create(
        &db,
        u32::MAX,
        crate::sessions::Opening {
            user: user.id,
            title: "rebuild me",
            harness: HarnessKind::ClaudeCode,
            repos: &[crate::sessions::RepoOpening {
                slug: "lexoliu/flyco".parse().expect("a valid slug"),
                branch: "main".parse().expect("a valid branch"),
            }],
            machine_origin: flyco_core::MachineOrigin::Auto,
            budget: flyco_core::BudgetConfig::new(flyco_core::Usd::from_dollars(1))
                .expect("a valid budget"),
            model: &flyco_core::ModelChoice {
                model: "gpt-5.6-terra".to_owned(),
                effort: Some("high".to_owned()),
            },
            permission_mode: None,
            model_account_id: Some(account),
        },
    )
    .await
    .expect("seed a session bound to the account")
    .summary
    .id;
    sql!(
        db,
        "INSERT INTO idempotency_keys (user_id, key, session_id, created_at_unix) \
         VALUES ({user.id}, 'retry-key', {session}, 1)"
    )
    .execute()
    .await
    .expect("seed an idempotency claim");
    sql!(
        db,
        "INSERT INTO approvals (id, session_id, payload, state, created_at_unix) \
         VALUES ('approval-1', {session}, 'p', 'pending', 1)"
    )
    .execute()
    .await
    .expect("seed an approval");

    for statement in crate::testing::statements(MIGRATIONS[rebuild]) {
        db.query(&statement)
            .execute()
            .await
            .unwrap_or_else(|error| panic!("failed to apply `{statement}`: {error}"));
    }

    check_rebuilt_children(&db, &user, session, account).await;
    check_gateway_checks(&db, &user, session, account).await;
}

/// What `0045` carried: the session row's account selection, its model,
/// and each child row the rebuild was meant to keep.
async fn check_rebuilt_children(
    db: &Db,
    user: &flyco_core::CurrentUser,
    session: flyco_core::SessionId,
    account: flyco_core::ModelAccountId,
) {
    let detail = crate::sessions::find(db, user.id, session)
        .await
        .expect("the session survives the rebuild");
    assert_eq!(detail.summary.model_account_id, Some(account));
    assert_eq!(detail.summary.model.model, "gpt-5.6-terra");
    assert_eq!(detail.summary.repos[0].slug.to_string(), "lexoliu/flyco");
    let approvals: u32 = sql!(
        db,
        "SELECT COUNT(*) FROM approvals WHERE session_id = {session}"
    )
    .fetch_scalar()
    .await
    .expect("count approvals");
    assert_eq!(approvals, 1);
    let repos: u32 = sql!(
        db,
        "SELECT COUNT(*) FROM session_repos WHERE session_id = {session}"
    )
    .fetch_scalar()
    .await
    .expect("count repos");
    assert_eq!(repos, 1);
    let keys: u32 = sql!(
        db,
        "SELECT COUNT(*) FROM idempotency_keys WHERE session_id = {session}"
    )
    .fetch_scalar()
    .await
    .expect("count idempotency keys");
    assert_eq!(keys, 1);
}

/// The CHECK side of `0045`: `sessions.harness` accepts the gateway kinds
/// while `harness_accounts` keeps refusing them.
async fn check_gateway_checks(
    db: &Db,
    user: &flyco_core::CurrentUser,
    session: flyco_core::SessionId,
    account: flyco_core::ModelAccountId,
) {
    // The database answers what it was asked to keep consistent.
    let dangling: u32 = sql!(db, "SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_scalar()
        .await
        .expect("run the foreign key check");
    assert_eq!(dangling, 0, "the rebuild left dangling references");

    let pi = HarnessKind::Pi;
    let budget_id: BudgetId = sql!(db, "SELECT budget_id FROM sessions WHERE id = {session}")
        .fetch_scalar()
        .await
        .expect("read the session's budget");
    let created: Result<u64, _> = sql!(
        db,
        "INSERT INTO sessions \
         (id, user_id, harness, state, budget_id, created_at_unix, \
          last_active_unix, computer_use, model_account_id) \
         VALUES ('pi-session', {user.id}, {pi}, 'archived', {budget_id}, \
                 1, 1, 0, {account})"
    )
    .execute()
    .await
    .map(|result| result.rows_written);
    assert_eq!(created.expect("a pi session is a legal row"), 1);
    let native_pi = sql!(
        db,
        "INSERT INTO harness_accounts \
         (id, user_id, harness, label, credential_enc, linked_at_unix) \
         VALUES ('pi-account', {user.id}, {pi}, 'x', 'x', 1)"
    )
    .execute()
    .await;
    assert!(
        native_pi.is_err(),
        "harness_accounts still refuses a gateway harness"
    );
}
