//! MemberSyncService (per-member sync orchestration), T5 route coverage, and Louve's
//! ConnectionLocks verification.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Days;
use picsou::AppState;
use picsou::db::AsDbHandle;
use picsou::ledger::accounts::{self, NewAccount};
use picsou::ledger::locks::LockedConnection;
use picsou::ledger::model::{AccountType, CategoryKind};
use picsou::ledger::sidecar::{SidecarBank, SourceSyncResult, SyncStatus};
use picsou::sync::member_sync::{self, CANONICAL_ORDER, SidecarSources};
use picsou::testing::TestApp;
use regex::Regex;
use rust_decimal::Decimal;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const JAVA_ENDPOINTS: &str = include_str!("../../../scripts/java_endpoints.tsv");

const T5_CONTROLLERS: &[&str] = &[
    "SyncController",
    "CryptoExchangeController",
    "WalletController",
    "IbkrController",
    "SimplefinController",
    "WiseController",
    "LouveController",
    "FinaryApiSyncController",
];

fn normalize_path(path: &str) -> String {
    let var = Regex::new(r"\{[^}]*\}").unwrap();
    var.replace_all(path, "{}").into_owned()
}

#[test]
fn all_t5_controllers_are_fully_covered() {
    let routes = picsou::routes::all();
    let rust: BTreeSet<(String, String)> = routes
        .list()
        .iter()
        .map(|(m, p)| (m.to_string(), normalize_path(p)))
        .collect();

    let expected: Vec<(String, String, String)> = JAVA_ENDPOINTS
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            (
                cols[0].to_owned(),
                normalize_path(cols[1]),
                cols.get(2).copied().unwrap_or_default().to_owned(),
            )
        })
        .filter(|(_, _, controller)| T5_CONTROLLERS.contains(&controller.as_str()))
        .collect();

    assert_eq!(expected.len(), 40);
    for (method, path, controller) in expected {
        assert!(
            rust.contains(&(method.clone(), path.clone())),
            "{controller}: {method} {path} not served"
        );
    }
}

struct RecordingSidecars {
    calls: Mutex<Vec<&'static str>>,
    panic_on: Option<&'static str>,
    degiro_status: SyncStatus,
}

impl RecordingSidecars {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            panic_on: None,
            degiro_status: SyncStatus::Synced,
        }
    }

    fn panicking_on(source: &'static str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            panic_on: Some(source),
            degiro_status: SyncStatus::Synced,
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SidecarSources for RecordingSidecars {
    async fn resync_connector(
        &self,
        _state: &AppState,
        connector: member_sync::Connector,
        _member_id: i64,
    ) -> SourceSyncResult {
        let source = connector.id();
        self.calls.lock().unwrap().push(source);
        if self.panic_on == Some(source) {
            panic!("connector-secret-token-123");
        }
        let status = if source == "degiro" {
            self.degiro_status
        } else {
            SyncStatus::Synced
        };
        SourceSyncResult {
            source: source.to_owned(),
            status,
            message: String::new(),
        }
    }
}

async fn member_id(app: &TestApp) -> i64 {
    picsou::db::query_scalar("SELECT id FROM family_member ORDER BY id LIMIT 1")
        .fetch_one(&app.state.db)
        .await
        .expect("seeded member")
}

#[test]
fn every_sidecar_has_one_source_and_an_explicit_schedule() {
    assert_eq!(
        CANONICAL_ORDER.iter().collect::<HashSet<_>>().len(),
        CANONICAL_ORDER.len()
    );
    for &bank in SidecarBank::ALL {
        let source = bank.source();
        assert_eq!(SidecarBank::from_source(source), Some(bank));
        assert!(CANONICAL_ORDER.contains(&source), "{source}");
    }
}

#[tokio::test]
async fn resync_scheduled_runs_every_connected_source_in_canonical_order() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(RecordingSidecars::new());
    app.state.sync.set_sidecars(sidecars.clone());
    let mid = member_id(&app).await;

    let results = member_sync::resync_scheduled(&app.state, mid).await;

    let sources: Vec<&str> = results.iter().map(|r| r.source.as_str()).collect();
    assert_eq!(sources, CANONICAL_ORDER);
    assert_eq!(results.len(), 30);

    // Revolut precedes Enable Banking; Louve is last.
    assert_eq!(results[0].source, "revolut");
    assert_eq!(results[1].source, "enable-banking");
    assert_eq!(results[2].source, "enable-banking-retry");
    assert_eq!(results[16].source, "degiro");
    assert_eq!(results[16].status, SyncStatus::Synced);
    assert_eq!(results[28].source, "sofidy");
    assert_eq!(results[29].source, "louve");

    assert_eq!(
        sidecars.calls(),
        vec![
            "revolut",
            "trade-republic",
            "bourso",
            "bourse-direct",
            "amundi",
            "fortuneo",
            "amex",
            "degiro",
            "cmes",
            "cic",
            "corum",
            "natixis",
            "linxea",
            "caisse-epargne",
            "banque-populaire",
            "lbp",
            "bnp",
            "bricks",
            "premiere-brique",
            "sofidy",
        ]
    );

    // Unconnected T5 connectors report SkippedNotConnected.
    for t5_source in [
        "enable-banking",
        "enable-banking-retry",
        "ibkr",
        "simplefin",
        "wise",
        "yomoni",
        "crypto-exchanges",
        "wallets",
        "finary",
        "louve",
    ] {
        let entry = results
            .iter()
            .find(|r| r.source == t5_source)
            .unwrap_or_else(|| panic!("missing {t5_source}"));
        assert_eq!(
            entry.status,
            SyncStatus::SkippedNotConnected,
            "unexpected status for unconnected {t5_source}: {entry:?}"
        );
    }
    assert_eq!(
        results
            .iter()
            .find(|r| r.source == "wallets")
            .unwrap()
            .message,
        "No wallets"
    );
    assert_eq!(
        results
            .iter()
            .find(|r| r.source == "finary")
            .unwrap()
            .message,
        "No connected Finary session"
    );
}

#[tokio::test]
async fn resync_for_user_includes_degiro_and_filters_in_canonical_order() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(RecordingSidecars::new());
    app.state.sync.set_sidecars(sidecars.clone());
    let mid = member_id(&app).await;

    let full = member_sync::resync_for_user(&app.state, mid, None).await;
    assert_eq!(full.len(), 30);
    let degiro = full.iter().find(|r| r.source == "degiro").unwrap();
    assert_eq!(degiro.status, SyncStatus::Synced);
    assert!(sidecars.calls().contains(&"degiro"));

    sidecars.calls.lock().unwrap().clear();
    let filter: HashSet<String> = ["louve", "amundi", "revolut", "unknown-source"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let subset = member_sync::resync_for_user(&app.state, mid, Some(&filter)).await;
    let subset_sources: Vec<&str> = subset.iter().map(|r| r.source.as_str()).collect();
    assert_eq!(subset_sources, vec!["revolut", "amundi", "louve"]);
    assert_eq!(sidecars.calls(), vec!["revolut", "amundi"]);
}

#[tokio::test]
async fn panicking_source_returns_generic_failure_and_does_not_stop_next_sources() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(RecordingSidecars::panicking_on("bourso"));
    app.state.sync.set_sidecars(sidecars.clone());
    let mid = member_id(&app).await;

    let filter: HashSet<String> = ["bourso", "bourse-direct", "amundi"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let results = member_sync::resync_for_user(&app.state, mid, Some(&filter)).await;

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].source, "bourso");
    assert_eq!(results[0].status, SyncStatus::Failed);
    assert_eq!(results[0].message, "Unexpected sync error");
    assert!(!results[0].message.contains("connector-secret-token-123"));
    let events = app
        .login_admin()
        .await
        .get("/api/sync/history")
        .send()
        .await
        .json();
    assert_eq!(events[0]["source"], "bourso");
    assert_eq!(events[0]["kind"], "failed");
    assert_eq!(events[0]["code"], "INTERNAL_ERROR");
    assert!(!events.to_string().contains("connector-secret"));
    assert_eq!(results[1].source, "bourse-direct");
    assert_eq!(results[1].status, SyncStatus::Synced);
    assert_eq!(results[2].source, "amundi");
    assert_eq!(results[2].status, SyncStatus::Synced);
}

#[tokio::test]
async fn after_import_pairs_internal_transfers_even_when_a_source_fails() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(RecordingSidecars::panicking_on("bourso"));
    app.state.sync.set_sidecars(sidecars);
    let mid = member_id(&app).await;
    let now = app.state.clock.now();
    let today = app.state.clock.today();

    let mut new_a = NewAccount::new(mid, "Checking A", AccountType::Checking);
    new_a.is_manual = false;
    let checking_a = accounts::insert(&app.state.db, &new_a, now).await.unwrap();
    let mut new_b = NewAccount::new(mid, "Checking B", AccountType::Checking);
    new_b.is_manual = false;
    let checking_b = accounts::insert(&app.state.db, &new_b, now).await.unwrap();

    let tx_date = today - Days::new(2);
    for (account_id, amount, ext_id) in [
        (checking_a.id, Decimal::new(-25000, 2), "out-1"),
        (checking_b.id, Decimal::new(25000, 2), "in-1"),
    ] {
        picsou::db::query(
            "INSERT INTO transaction (account_id, date, description, amount, native_currency, \
             external_id, is_manual, budget_neutral, category_manual, created_at) \
             VALUES ($1, $2, 'Transfer', $3, 'EUR', $4, false, false, false, $5)",
        )
        .bind(account_id)
        .bind(tx_date)
        .bind(amount)
        .bind(ext_id)
        .bind(now)
        .execute(&app.state.db)
        .await
        .unwrap();
    }

    let filter: HashSet<String> = ["bourso", "wise"].into_iter().map(str::to_owned).collect();
    let results = member_sync::resync_for_user(&app.state, mid, Some(&filter)).await;
    assert_eq!(results[0].status, SyncStatus::Failed);
    assert_eq!(results[1].status, SyncStatus::SkippedNotConnected);

    let paired_kinds: Vec<String> = picsou::db::query_scalar(
        "SELECT c.kind::text FROM transaction t JOIN category c ON c.id = t.category_id \
         WHERE t.account_id IN ($1, $2) ORDER BY t.account_id",
    )
    .bind(checking_a.id)
    .bind(checking_b.id)
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        paired_kinds,
        vec![
            CategoryKind::Transfer.as_str(),
            CategoryKind::Transfer.as_str()
        ]
    );
}

#[tokio::test]
async fn connected_wise_syncs_through_member_sync() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/profiles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "type": "PERSONAL"}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v4/profiles/1/balances"))
        .and(query_param("types", "SAVINGS"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 42,
                "currency": "EUR",
                "type": "SAVINGS",
                "name": "Emergency",
                "investmentState": "NOT_INVESTED",
                "amount": {"value": 1500.00, "currency": "EUR"},
                "totalWorth": {"value": 1500.00, "currency": "EUR"},
                "visible": true,
                "primary": false
            }
        ])))
        .mount(&server)
        .await;

    let app = TestApp::builder()
        .env("WISE_API_URL", server.uri())
        .with_admin()
        .spawn()
        .await;
    let (_, mid) = app.create_member("alice", "password-1234").await;
    let client = app.login("alice", "password-1234").await;
    let connect = client
        .post("/api/wise/connect")
        .json(&json!({"token": "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0"}))
        .send()
        .await;
    assert_eq!(connect.status, reqwest::StatusCode::OK);

    let filter: HashSet<String> = ["wise".to_owned()].into_iter().collect();
    let results = member_sync::resync_for_user(&app.state, mid, Some(&filter)).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].source, "wise");
    assert_eq!(results[0].status, SyncStatus::Synced);

    let balance: Decimal = picsou::db::query_scalar(
        "SELECT current_balance FROM account WHERE member_id = $1 AND external_account_id = 'wise_jar_42'",
    )
    .bind(mid)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(balance, Decimal::new(150000, 2));
}

#[tokio::test]
async fn louve_connection_lock_uses_member_row_lock() {
    let app = TestApp::with_admin().await;
    let mid = member_id(&app).await;

    let mut tx = app.state.db.begin().await.unwrap();
    app.state
        .ledger
        .connection_locks
        .lock_member_for_account_deletion(&mut tx.as_handle(), LockedConnection::Louve, mid)
        .await
        .expect("locks existing member row");
    tx.commit().await.unwrap();

    let mut tx = app.state.db.begin().await.unwrap();
    let err = app
        .state
        .ledger
        .connection_locks
        .lock_member_for_account_deletion(&mut tx.as_handle(), LockedConnection::Louve, 999_999)
        .await
        .expect_err("unknown member must fail");
    assert!(matches!(err, picsou::error::AppError::NotFound(_)));
}

#[tokio::test]
async fn wallets_database_error_reports_failed_instead_of_no_wallets() {
    let app = TestApp::with_admin().await;
    let mid = member_id(&app).await;
    picsou::db::query("DROP TABLE wallet_address")
        .execute(&app.state.db)
        .await
        .unwrap();

    let filter: HashSet<String> = ["wallets".to_owned()].into_iter().collect();
    let results = member_sync::resync_for_user(&app.state, mid, Some(&filter)).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].source, "wallets");
    assert_eq!(results[0].status, SyncStatus::Failed);
    assert_eq!(results[0].message, "Unexpected sync error");
}

#[tokio::test]
async fn a_failing_history_sweep_never_fails_the_sync() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(RecordingSidecars::panicking_on("degiro"));
    app.state.sync.set_sidecars(sidecars);
    // A member id with no family_member row: the sweep's member lock fails with NotFound.
    let ghost = 424_242_i64;
    assert!(
        picsou::ledger::reconstruct::reconstruct_member_accounts(&app.state, ghost)
            .await
            .is_err(),
        "the sweep itself can fail"
    );

    let filter: HashSet<String> = ["bourso".to_owned()].into_iter().collect();
    let results = member_sync::resync_for_user(&app.state, ghost, Some(&filter)).await;
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].status,
        SyncStatus::Synced,
        "a failed history sweep is logged and never changes the sync result"
    );
}

/// Holds Revolut until told, like a bank whose page takes minutes.
struct SlowRevolut {
    banks: RecordingSidecars,
    ready: tokio::sync::Notify,
}

#[async_trait]
impl SidecarSources for SlowRevolut {
    async fn resync_connector(
        &self,
        state: &AppState,
        connector: member_sync::Connector,
        member_id: i64,
    ) -> SourceSyncResult {
        if connector == member_sync::Connector::Revolut {
            self.ready.notified().await;
        }
        self.banks
            .resync_connector(state, connector, member_id)
            .await
    }
}

#[tokio::test]
async fn sync_all_joins_the_daily_round_and_shows_the_banks_already_read() {
    let app = TestApp::with_admin().await;
    let sidecars = Arc::new(SlowRevolut {
        banks: RecordingSidecars::new(),
        ready: tokio::sync::Notify::new(),
    });
    app.state.sync.set_sidecars(sidecars.clone());
    let mid = member_id(&app).await;
    let client = app.login_admin().await;
    let progress = async || client.get("/api/sync/all").send().await.json();
    assert_eq!(progress().await, json!(null));

    let state = app.state.clone();
    let daily = tokio::spawn(async move { member_sync::resync_scheduled(&state, mid).await });
    let started = client.post("/api/sync/all").send().await;
    assert_eq!(started.status, 202, "{}", started.text());
    assert_eq!(started.json()["running"], true);

    let outcome = |round: &serde_json::Value, source: &str| -> Vec<serde_json::Value> {
        let steps = round["steps"].as_array().unwrap().iter();
        steps
            .filter(|step| step["source"] == source)
            .map(|step| step["outcome"].clone())
            .collect()
    };
    let mut round = progress().await;
    for _ in 0..200 {
        if outcome(&round, "louve") != [json!(null)] {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        round = progress().await;
    }
    // The other banks did not wait. Enable Banking does: Revolut has to own its IBANs first.
    assert_eq!(outcome(&round, "sofidy"), [json!("SYNCED")]);
    assert_eq!(outcome(&round, "louve"), [json!("SKIPPED_NOT_CONNECTED")]);
    assert_eq!(outcome(&round, "revolut"), [json!(null)]);
    assert_eq!(
        outcome(&round, "enable-banking"),
        [json!(null), json!(null)]
    );
    assert_eq!(round["running"], true);

    app.create_member("bob", "password-1234").await;
    let bob = app.login("bob", "password-1234").await;
    assert_eq!(
        bob.get("/api/sync/all").send().await.json(),
        json!(null),
        "another member's round stays private"
    );

    sidecars.ready.notify_one();
    let results = daily.await.unwrap();
    let sources: Vec<&str> = results.iter().map(|r| r.source.as_str()).collect();
    assert_eq!(sources, CANONICAL_ORDER);
    let calls = sidecars.banks.calls();
    let asked: HashSet<_> = calls.iter().collect();
    assert_eq!(
        asked.len(),
        calls.len(),
        "a bank was asked twice: {calls:?}"
    );
    let round = progress().await;
    assert_eq!(round["running"], false);
    let steps = round["steps"].as_array().unwrap();
    assert!(steps.iter().all(|step| step["outcome"].is_string()));

    // Once it ended, the next click starts a new one.
    sidecars.ready.notify_one();
    assert_eq!(client.post("/api/sync/all").send().await.status, 202);
    member_sync::resync_scheduled(&app.state, mid).await;
    assert_eq!(sidecars.banks.calls().len(), 2 * calls.len());
}

#[tokio::test]
async fn sync_all_has_its_own_limit() {
    let app = TestApp::with_admin().await;
    let client = app.login_admin().await;
    for _ in 0..5 {
        assert_eq!(client.post("/api/sync/all").send().await.status, 202);
    }
    assert_eq!(client.post("/api/sync/all").send().await.status, 429);
}

#[tokio::test]
async fn manual_sync_uses_the_schedule_and_its_reauthentication_policy() {
    let app = TestApp::with_admin().await;
    let plan = app
        .login_admin()
        .await
        .get("/api/sync/plan")
        .send()
        .await
        .json();
    let steps = plan.as_array().unwrap();
    let sources: Vec<_> = steps
        .iter()
        .map(|step| step["source"].as_str().unwrap())
        .collect();
    let expected: Vec<_> = CANONICAL_ORDER
        .iter()
        .copied()
        .filter(|id| !matches!(*id, "enable-banking-retry" | "finary"))
        .collect();
    assert_eq!(sources, expected);
    assert_eq!(sources.len(), sources.iter().collect::<BTreeSet<_>>().len());
    for step in steps {
        let codes = step["signInCodes"].as_array().unwrap();
        assert!(!codes.contains(&json!("UPSTREAM_UNAVAILABLE")));
        let required = match step["source"].as_str().unwrap() {
            "enable-banking" => "ENABLE_BANKING_SESSION_EXPIRED",
            "revolut" => "LOCAL_SESSION_MISSING",
            "yomoni" => "REAUTH_REQUIRED",
            "wallets" | "crypto-exchanges" => continue,
            _ => "SESSION_EXPIRED",
        };
        assert!(codes.contains(&json!(required)), "{step}");
    }
}
