//! RevolutController and RevolutSyncService over HTTP, the sidecar stubbed.

use picsou::connectors::revolut;
use picsou::ledger::sidecar::SyncStatus;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{
    admin, answer, app_with_sidecar, assert_left_alone, balances, count, d, keep_by_hand, member,
    n, settle,
};

const URL: &str = "REVOLUT_AUTH_URL";
const IBAN: &str = "FR7630006000011234567890189";
const PHONE: &str = "+33612345678";
const PASSCODE: &str = "123456";

/// Picsou Desktop: the one mode with a Revolut session to come back to.
async fn desktop_app(sidecar: &MockServer) -> picsou::testing::TestApp {
    picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await
}

async fn mount_sync(sidecar: &MockServer, accounts: Value) {
    sidecar.reset().await;
    answer(sidecar, "/sync", json!({ "accounts": accounts })).await;
}

async fn discover(app: &picsou::testing::TestApp, client: &picsou::testing::Client) -> Value {
    let accepted = client.post("/api/revolut/sync").send().await;
    assert_eq!(accepted.status, 202, "{}", accepted.text());
    settle(app).await;
    client.get("/api/revolut/sync/progress").send().await.json()
}

#[tokio::test]
async fn explicit_forget_resets_only_the_callers_python_profile() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, owner) = admin(&app).await;
    Mock::given(method("DELETE"))
        .and(path(format!("/session/{owner}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"cleared":true})))
        .expect(1)
        .mount(&sidecar)
        .await;
    Mock::given(method("POST"))
        .and(path("/remote/forget"))
        .and(body_partial_json(
            json!({ "profileKey": format!("member-{owner}") }),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&sidecar)
        .await;
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
    sidecar.verify().await;
    assert_eq!(sidecar.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn status_and_progress_without_a_session_are_disconnected_and_idle() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;

    assert_eq!(
        client.get("/api/revolut/status").send().await.json(),
        json!({
            "connected": false,
            "webviewLoginSupported": true,
            "remoteLogin": true
        })
    );
    assert_eq!(
        client.get("/api/revolut/sync/progress").send().await.json(),
        json!({ "running": false, "done": false, "discovered": [] })
    );
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
}

#[tokio::test]
async fn discover_then_confirm_persists_selected_subset_parents_first_and_money_box_as_savings() {
    let sidecar = MockServer::start().await;
    // Pocket listed before its parent wallet on purpose.
    mount_sync(
        &sidecar,
        json!([
            {
                "externalId": "pocket-1", "name": "Pocket Holiday", "type": "CHECKING",
                "balance": n("50.00"), "currency": "EUR", "parentExternalId": "wallet-1",
                "transactions": []
            },
            {
                "externalId": "wallet-1", "name": "Revolut EUR", "type": "CHECKING",
                "iban": IBAN, "balance": n("100.00"), "currency": "EUR", "transactions": [
                    { "externalId": "tx-1", "date": "2026-06-01", "description": "Coffee", "amount": n("-3.50") }
                ]
            },
            {
                "externalId": "vault-1", "name": "Voyage", "type": "SAVINGS",
                "balance": n("200.00"), "currency": "EUR", "transactions": []
            },
            {
                "externalId": "skipped-1", "name": "Not Selected", "type": "CHECKING",
                "balance": n("99.00"), "currency": "EUR", "transactions": []
            }
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    let progress = discover(&app, &client).await;
    assert_eq!(progress["running"], false);
    assert_eq!(progress["done"], true);
    assert_eq!(progress["discovered"].as_array().unwrap().len(), 4);
    assert_eq!(progress["discovered"][1]["externalId"], "wallet-1");
    assert_eq!(progress["discovered"][1]["alreadyImported"], false);
    assert_eq!(progress["discovered"][1]["transactionCount"], 1);
    // Discovery writes nothing until confirm.
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 0);

    let confirm = client
        .post("/api/revolut/sync/confirm")
        .json(&json!({
            "selectedExternalIds": ["pocket-1", "wallet-1", "vault-1"],
            "voluntary": true
        }))
        .send()
        .await;
    assert_eq!(confirm.status, 204, "{}", confirm.text());

    // Confirming again with nothing pending fails clearly.
    let again = client
        .post("/api/revolut/sync/confirm")
        .json(&json!({ "selectedExternalIds": ["wallet-1"], "voluntary": false }))
        .send()
        .await;
    assert_eq!(again.status, 422);
    assert!(
        again.json()["detail"]
            .as_str()
            .unwrap()
            .contains("pending import")
    );

    type AccountRow = (i64, String, String, Option<i64>, String);
    let accounts: Vec<AccountRow> = picsou::db::query_as(
        "SELECT id, external_account_id, type::text, parent_account_id, provider \
         FROM account WHERE member_id = $1 ORDER BY external_account_id",
    )
    .bind(member_id)
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(accounts.len(), 3);
    let wallet_id = accounts.iter().find(|a| a.1 == "wallet-1").unwrap().0;
    let pocket = accounts.iter().find(|a| a.1 == "pocket-1").unwrap();
    let vault = accounts.iter().find(|a| a.1 == "vault-1").unwrap();
    assert_eq!(pocket.3, Some(wallet_id));
    assert_eq!(vault.2, "SAVINGS");
    assert_eq!(vault.4, "Revolut");

    // The marker row exists so status shows connected + lastSyncedAt.
    let st = client.get("/api/revolut/status").send().await.json();
    assert_eq!(st["connected"], true);
    assert!(st.get("remembered").is_none());
    assert!(st["lastSyncedAt"].is_string());
}

#[tokio::test]
async fn confirming_a_first_import_back_propagates_the_ledger_into_the_curve() {
    let sidecar = MockServer::start().await;
    // The app clock starts at 2026-01-15: the day of a movement is drawn at its end-of-day balance.
    mount_sync(
        &sidecar,
        json!([{
            "externalId": "wallet-1", "name": "Revolut EUR", "type": "CHECKING",
            "balance": n("100.00"), "currency": "EUR", "transactions": [
                { "externalId": "tx-1", "date": "2026-01-13", "description": "Coffee", "amount": n("-10") }
            ]
        }]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;
    discover(&app, &client).await;

    let confirm = client
        .post("/api/revolut/sync/confirm")
        .json(&json!({ "selectedExternalIds": ["wallet-1"], "voluntary": true }))
        .send()
        .await;
    assert_eq!(confirm.status, 204, "{}", confirm.text());

    let snapshots: Vec<(String, Decimal)> =
        picsou::db::query_as("SELECT date::text, balance FROM balance_snapshot ORDER BY date")
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert_eq!(
        snapshots,
        vec![
            ("2026-01-13".to_owned(), d("100")),
            ("2026-01-15".to_owned(), d("100")),
        ]
    );
}

fn wallet() -> Value {
    json!({"accounts":[{"externalId":"w-1", "name":"Revolut EUR", "type":"CHECKING",
        "balance":n("10"), "currency":"EUR", "transactions":[]}]})
}

/// The member signs in to Revolut in the app's window, keeps the session and imports the wallet.
async fn sign_in_on_desktop(
    app: &picsou::testing::TestApp,
    client: &picsou::testing::Client,
    sidecar: &MockServer,
) {
    sidecar.reset().await;
    answer(sidecar, "/webview/start", json!({"processId":"p-1"})).await;
    Mock::given(method("GET"))
        .and(path("/webview/status/p-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status":"DONE", "sessionState":"synthetic-jar"
        })))
        .mount(sidecar)
        .await;
    answer(sidecar, "/sync", wallet()).await;
    let start = "/api/revolut/webview/start?rememberSession=true";
    assert_eq!(client.post(start).send().await.status, 200);
    let done = client.get("/api/revolut/webview/status/p-1").send().await;
    assert_eq!(done.json()["session"]["sessionSaved"], true);
    settle(app).await;
    let picked = json!({"selectedExternalIds":["w-1"],"voluntary":true});
    let confirm = client.post("/api/revolut/sync/confirm").json(&picked);
    assert_eq!(confirm.send().await.status, 204);
    sidecar.reset().await;
}

#[tokio::test]
async fn a_desktop_the_member_never_signed_in_on_asks_nobody() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, _) = admin(&app).await;
    let failed = discover(&app, &client).await;
    assert_eq!(failed["errorCode"], "LOCAL_SESSION_MISSING");
    assert_eq!(reads(&sidecar).await, 0);
}

#[tokio::test]
async fn an_expired_session_is_asked_once_then_waits_for_the_member() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, id) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    let expired = async || {
        let status = client.get("/api/revolut/status").send().await.json();
        status["expired"].clone()
    };
    let scheduled = async || revolut::resync_reporting(&app.state, id).await.status;

    // An outage says nothing about the session: the next run asks again.
    answer_sync(&sidecar, 502, json!({"error":"UPSTREAM_UNAVAILABLE"})).await;
    assert_eq!(scheduled().await, SyncStatus::Failed);
    assert_eq!(expired().await, Value::Null);

    answer_sync(&sidecar, 401, json!({"error":"SESSION_EXPIRED"})).await;
    assert_eq!(scheduled().await, SyncStatus::NeedsReauth);
    assert_eq!(scheduled().await, SyncStatus::NeedsReauth);
    assert_eq!(reads(&sidecar).await, 1);
    assert_eq!(expired().await, json!(true));
    let events = client.get("/api/sync/history").send().await.json();
    let refused = events.as_array().unwrap().iter();
    let refused = refused.filter(|event| event["code"] == "SESSION_EXPIRED");
    assert_eq!(refused.count(), 1, "{events}");

    sign_in_on_desktop(&app, &client, &sidecar).await;
    assert_eq!(expired().await, Value::Null);
    answer_sync(&sidecar, 200, wallet()).await;
    assert_eq!(scheduled().await, SyncStatus::Synced);
}

async fn reads(sidecar: &MockServer) -> usize {
    let requests = sidecar.received_requests().await.unwrap();
    requests.iter().filter(|r| r.url.path() == "/sync").count()
}

async fn answer_sync(sidecar: &MockServer, status: u16, body: Value) {
    sidecar.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(sidecar)
        .await;
}

#[tokio::test]
async fn a_week_of_scheduled_reads_isolates_bnp_expiry_from_revolut() {
    use super::support::{next_daily_sync, store_session};
    use picsou::ledger::sidecar::SidecarBank;

    let bnp = MockServer::start().await;
    let revolut = MockServer::start().await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, revolut.uri())
        .env("BNP_AUTH_URL", bnp.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, id) = admin(&app).await;
    app.state.jobs.catch_up.tick(Some(&app.state)).await;
    settle(&app).await;
    sign_in_on_desktop(&app, &client, &revolut).await;
    store_session(&app, SidecarBank::Bnp, id, "jar-0").await;

    let mut previous = Value::Null;
    for day in 1..=7 {
        // The two providers fail on different days. Never turn a failed
        // read into a fresh authentication or a new successful import.
        let response = match day {
            2 => ResponseTemplate::new(502).set_body_json(json!({"error":"UPSTREAM_UNAVAILABLE"})),
            7 => ResponseTemplate::new(401).set_body_json(json!({"error":"SESSION_EXPIRED"})),
            _ => ResponseTemplate::new(200).set_body_json(wallet()),
        };
        Mock::given(method("POST"))
            .and(path("/sync"))
            .respond_with(response)
            .mount(&revolut)
            .await;
        if day <= 5 {
            let response = if day == 5 {
                ResponseTemplate::new(401).set_body_json(json!({"detail":"SESSION_EXPIRED"}))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "brand":"bnp", "sessionState":format!("jar-{day}"),
                    "accounts":[{"externalId":"b-1","kind":"CURRENT_ACCOUNT","name":"Current",
                        "currency":"EUR","balance":n("45"),"transactions":[],
                        "positions":[],"snapshotComplete":true}]
                }))
            };
            Mock::given(method("POST"))
                .and(path("/accounts"))
                .respond_with(response)
                .mount(&bnp)
                .await;
        }
        next_daily_sync(&app).await;
        let calls = revolut.received_requests().await.unwrap();
        assert_eq!(calls.len(), 1, "day {day}");
        assert_eq!(
            calls[0].body_json::<Value>().unwrap(),
            json!({"memberId": id.to_string(),"sessionState":"synthetic-jar"})
        );
        let calls = bnp.received_requests().await.unwrap();
        assert_eq!(calls.len(), usize::from(day <= 5), "day {day}");
        if day <= 5 {
            assert_eq!(
                calls[0].body_json::<Value>().unwrap(),
                json!({"sessionState":format!("jar-{}", day-1)})
            );
        }
        let client = app.login_admin().await;
        let status = client.get("/api/bnp/status").send().await.json();
        assert_eq!(status["isActive"], day < 5, "day {day}: {status}");
        if day < 5 {
            assert_eq!(status["syncStatus"], "SUCCESS");
        } else {
            assert_eq!(status["lastSyncError"], "SESSION_EXPIRED");
        }
        let status = client.get("/api/revolut/status").send().await.json();
        let last = &status["lastSyncedAt"];
        assert!(last.is_string());
        assert_eq!(*last == previous, matches!(day, 2 | 7), "day {day}");
        previous = last.clone();
        assert_eq!(count(&app, "SELECT count(*) FROM account").await, 2);
        bnp.reset().await;
        revolut.reset().await;
    }
    let client = app.login_admin().await;
    let banks = client.get("/api/sync/continuity").send().await.json();
    let days = |source: &str| {
        let banks = banks.as_array().unwrap();
        let bank = banks.iter().find(|bank| bank["source"] == source).unwrap();
        assert_eq!(bank["interruptions"], 1, "{source}");
        bank["connections"][0]["days"].clone()
    };
    assert_eq!(
        days("bnp"),
        json!({"synced": 4, "refused": 1, "failed": 0, "idle": 0, "stopped": 0})
    );
    // The day of the sign-in, then a week with an outage and a refusal.
    assert_eq!(
        days("revolut"),
        json!({"synced": 6, "refused": 1, "failed": 1, "idle": 0, "stopped": 0})
    );
}

#[tokio::test]
async fn a_quick_sync_asks_once_with_the_saved_session_and_never_signs_in() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, id) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    for (status, error) in [
        (502, "UPSTREAM_UNAVAILABLE"),
        (403, "HUMAN_VERIFICATION_REQUIRED"),
        // A proxy can answer 401 too: only the exact refusal ends the session.
        (401, "UNAUTHORIZED"),
        (401, "SESSION_EXPIRED"),
    ] {
        answer_sync(&sidecar, status, json!({"error":error})).await;
        let failed = discover(&app, &client).await;
        assert!(failed["error"].is_string(), "{error}: {failed}");
        let calls = sidecar.received_requests().await.unwrap();
        assert_eq!(calls.len(), 1, "{error}");
        assert_eq!(
            calls[0].body_json::<Value>().unwrap(),
            json!({"memberId": id.to_string(),"sessionState":"synthetic-jar"}),
            "{error}"
        );
        let status = client.get("/api/revolut/status").send().await.json();
        let ended = error == "SESSION_EXPIRED";
        assert_eq!(status["sessionSaved"], !ended, "{error}");
        assert_eq!(status["expired"] == true, ended, "{error}");
    }
    // The member was told: the daily sync does not ask the bank again.
    let daily = revolut::resync_reporting(&app.state, id).await;
    assert_eq!(daily.status, SyncStatus::NeedsReauth);
    assert_eq!(reads(&sidecar).await, 1);
}

#[tokio::test]
async fn a_read_the_member_asked_for_says_when_this_computer_has_no_session_left() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, _) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    answer_sync(&sidecar, 401, json!({"error":"LOCAL_SESSION_MISSING"})).await;
    assert_eq!(
        discover(&app, &client).await["errorCode"],
        "LOCAL_SESSION_MISSING"
    );
    let status = client.get("/api/revolut/status").send().await.json();
    assert_eq!(status["expired"], true, "{status}");

    sign_in_on_desktop(&app, &client, &sidecar).await;
    let status = client.get("/api/revolut/status").send().await.json();
    assert_eq!(status["expired"], Value::Null, "{status}");
}

#[tokio::test]
async fn forgetting_revolut_during_quick_sync_prevents_login_and_confirmation() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, _) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(401)
                .set_body_json(json!({"error":"SESSION_EXPIRED"}))
                .set_delay(std::time::Duration::from_millis(300))
        })
        .expect(1)
        .mount(&sidecar)
        .await;
    let (done, deleted) = tokio::join!(discover(&app, &client), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        client.delete("/api/revolut/session").send().await
    });
    assert_eq!(deleted.status, 204);
    assert_eq!(done["errorCode"], "AUTH_ATTEMPT_EXPIRED");
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({"selectedExternalIds":["w-1"]}))
            .send()
            .await
            .status,
        422
    );
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 0);
}

#[tokio::test]
async fn quick_sync_keeps_the_saved_session_and_forget_discards_the_preview() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, id) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    let stored = || async {
        picsou::db::query_scalar::<String>(
            "SELECT webview_session_enc FROM revolut_session WHERE member_id = $1",
        )
        .bind(id)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
    };
    let original = stored().await;
    let confirm = json!({"selectedExternalIds":["w-1"]});
    mount_sync(&sidecar, wallet()["accounts"].clone()).await;
    let done = discover(&app, &client).await;
    assert_eq!(done["discovered"][0]["alreadyImported"], true);
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&confirm)
            .send()
            .await
            .status,
        204
    );
    assert_eq!(stored().await, original);

    let next = discover(&app, &client).await;
    assert_eq!(next["discovered"][0]["alreadyImported"], true);
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&confirm)
            .send()
            .await
            .status,
        422
    );
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 0);
}

#[tokio::test]
async fn voluntary_confirm_lifts_tombstone_while_non_voluntary_respects_soft_delete() {
    let sidecar = MockServer::start().await;
    mount_sync(
        &sidecar,
        json!([
            { "externalId": "w-del", "name": "Revolut EUR", "type": "CHECKING", "balance": n("50"), "currency": "EUR", "transactions": [] }
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    discover(&app, &client).await;
    client
        .post("/api/revolut/sync/confirm")
        .json(&json!({ "selectedExternalIds": ["w-del"], "voluntary": true }))
        .send()
        .await;
    picsou::db::query("UPDATE account SET deleted_at = now() WHERE member_id = $1")
        .bind(member_id)
        .execute(&app.state.db)
        .await
        .unwrap();

    // Non-voluntary confirm leaves the tombstone alone.
    discover(&app, &client).await;
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({ "selectedExternalIds": ["w-del"], "voluntary": false }))
            .send()
            .await
            .status,
        204
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account WHERE deleted_at IS NULL"
        )
        .await,
        0
    );

    // Voluntary confirm lifts the tombstone and updates the restored account.
    discover(&app, &client).await;
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({ "selectedExternalIds": ["w-del"], "voluntary": true }))
            .send()
            .await
            .status,
        204
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account WHERE deleted_at IS NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn iban_match_adopts_existing_account_keeping_provenance_and_filters_fx_and_transfers() {
    let sidecar = MockServer::start().await;
    mount_sync(
        &sidecar,
        json!([
            {
                "externalId": "rev-a", "name": "Revolut EUR", "type": "CHECKING", "iban": IBAN,
                "balance": n("1500.00"), "currency": "EUR",
                "transactions": [
                    { "externalId": "tx-mirror", "date": "2026-09-20", "description": "To Pocket", "amount": n("-25.00"), "kind": "TRANSFER" },
                    { "externalId": "tx-unpaired", "date": "2026-09-20", "description": "External Transfer", "amount": n("-4.00"), "kind": "TRANSFER" },
                    { "externalId": "tx-fx-btc", "date": "2026-09-20", "description": "Exchanged to EUR", "amount": n("-0.05"), "currency": "BTC" },
                    { "externalId": "tx-fx-implicit", "date": "2026-09-20", "description": "Exchanged to EUR", "amount": n("-50000") },
                    { "externalId": "tx-fx-eur", "date": "2026-09-20", "description": "Exchanged from BTC", "amount": n("3000"), "currency": "EUR" },
                    { "externalId": "tx-coffee", "date": "2026-09-20", "description": "Coffee", "amount": n("-3.50") }
                ]
            },
            {
                "externalId": "rev-b", "name": "Pocket", "type": "CHECKING",
                "balance": n("25.00"), "currency": "EUR",
                "transactions": [
                    { "externalId": "tx-mirror", "date": "2026-09-20", "description": "From Main", "amount": n("25.00"), "kind": "TRANSFER" }
                ]
            }
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    // Seed an existing Enable Banking account with the same IBAN.
    let existing_id: i64 = picsou::db::query_scalar(
        "INSERT INTO account (member_id, name, type, provider, currency, current_balance, iban, external_account_id, is_manual, color, created_at) \
         VALUES ($1, 'Compte Courant', 'CHECKING', 'Enable Banking', 'EUR', 1000, $2, 'eb-uid-1', false, '#6366f1', now()) RETURNING id",
    )
    .bind(member_id)
    .bind(IBAN)
    .fetch_one(&app.state.db)
    .await
    .unwrap();

    discover(&app, &client).await;
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({ "selectedExternalIds": ["rev-a", "rev-b"], "voluntary": false }))
            .send()
            .await
            .status,
        204
    );

    let adopted: (i64, String, String, Decimal) = picsou::db::query_as(
        "SELECT id, external_account_id, provider, current_balance FROM account WHERE id = $1",
    )
    .bind(existing_id)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(adopted.1, "rev-a");
    assert_eq!(adopted.2, "Enable Banking");
    assert_eq!(adopted.3, d("1500.00"));

    // Foreign-currency BTC leg and implicit currency-less foreign leg are both dropped;
    // mirrored transfer pair gets TRANSFER category while unpaired transfer does not.
    let txns: Vec<(String, Option<String>)> = picsou::db::query_as(
        "SELECT t.external_id, c.kind::text FROM \"transaction\" t \
         LEFT JOIN category c ON c.id = t.category_id \
         ORDER BY t.external_id, t.amount",
    )
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        txns,
        vec![
            ("tx-coffee".into(), None),
            ("tx-fx-eur".into(), None),
            ("tx-mirror".into(), Some("TRANSFER".into())),
            ("tx-mirror".into(), Some("TRANSFER".into())),
            ("tx-unpaired".into(), None),
        ]
    );
}

#[tokio::test]
async fn sidecar_error_statuses_map_to_their_codes_and_friendly_messages() {
    let cases = [
        (
            403,
            Some("HUMAN_VERIFICATION_REQUIRED"),
            "human verification",
        ),
        (
            424,
            Some("UPSTREAM_FORMAT_CHANGED"),
            "sign in to Revolut again",
        ),
        (
            401,
            Some("SESSION_EXPIRED"),
            "sign in to Revolut again from the Sync page",
        ),
        (408, None, "mobile approval"),
        (409, None, "already running"),
        (503, None, "browser service"),
    ];
    for (status, expected_code, expected_text) in cases {
        let sidecar = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/sync"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "error": "x" })))
            .mount(&sidecar)
            .await;
        let app = app_with_sidecar(URL, &sidecar).await;
        let (client, _) = admin(&app).await;

        let progress = discover(&app, &client).await;
        assert_eq!(progress["done"], true);
        assert_eq!(progress["running"], false);
        assert_eq!(
            progress.get("errorCode").and_then(Value::as_str),
            expected_code,
            "status {status}: {progress}"
        );
        assert!(
            progress["error"].as_str().unwrap().contains(expected_text),
            "status {status}: {progress}"
        );
    }
}

#[tokio::test]
async fn the_scheduled_sync_sends_the_key_and_skips_before_a_first_import() {
    let sidecar = MockServer::start().await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .env("APP_SIDECAR_API_KEY", "test-key")
        .spawn()
        .await;
    let (client, member_id) = admin(&app).await;

    let skipped = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(skipped.status, SyncStatus::SkippedNotConnected);

    sign_in_on_desktop(&app, &client, &sidecar).await;

    // Soft-delete the account; the scheduled sync sends the key and does NOT resurrect it.
    picsou::db::query("UPDATE account SET deleted_at = now() WHERE member_id = $1")
        .bind(member_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    sidecar.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(header("X-Picsou-Sidecar-Key", "test-key"))
        .and(body_partial_json(json!({ "sessionState": "synthetic-jar" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accounts": [
                { "externalId": "w-1", "name": "Revolut EUR", "type": "CHECKING", "balance": n("20"), "currency": "EUR", "transactions": [] }
            ]
        })))
        .expect(1)
        .mount(&sidecar)
        .await;

    let synced = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(synced.status, SyncStatus::Synced);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account WHERE deleted_at IS NULL"
        )
        .await,
        0
    );

    // Challenged 401 maps to SIDECAR_AUTH_FAILED (not SESSION_EXPIRED).
    sidecar.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", "Picsou-Sidecar-Key")
                .set_body_json(json!({ "detail": "UNAUTHORIZED" })),
        )
        .mount(&sidecar)
        .await;
    let auth_err = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(auth_err.status, SyncStatus::Failed);

    // Forget while an unattended read is pending must discard the whole snapshot.
    sidecar.reset().await;
    let in_flight = std::sync::Arc::new(tokio::sync::Notify::new());
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(super::support::DelayedNotify {
            in_flight: in_flight.clone(),
            delay: std::time::Duration::from_millis(300),
            body: json!({"accounts": [{
                "externalId": "late-wallet", "name": "Late", "type": "CHECKING",
                "balance": n("70"), "currency": "EUR", "transactions": []
            }]}),
        })
        .mount(&sidecar)
        .await;
    let (read, forgotten) = tokio::join!(revolut::resync_reporting(&app.state, member_id), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), in_flight.notified())
            .await
            .expect("scheduled read reached sidecar");
        client.delete("/api/revolut/session").send().await
    });
    assert_eq!(forgotten.status, 204);
    assert_eq!(read.status, SyncStatus::Skipped);
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 0);
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 1);
}

/// Both read through the same browser profile: the bank would see it opened twice.
#[tokio::test]
async fn the_daily_sync_leaves_the_browser_to_a_member_choosing_accounts() {
    let sidecar = MockServer::start().await;
    let app = desktop_app(&sidecar).await;
    let (client, member_id) = admin(&app).await;
    sign_in_on_desktop(&app, &client, &sidecar).await;
    let asked = std::sync::Arc::new(tokio::sync::Notify::new());
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(super::support::DelayedNotify {
            in_flight: asked.clone(),
            delay: std::time::Duration::from_secs(1),
            body: json!({ "accounts": wallet()["accounts"] }),
        })
        .expect(1)
        .mount(&sidecar)
        .await;
    let accepted = client.post("/api/revolut/sync").send().await;
    assert_eq!(accepted.status, 202, "{}", accepted.text());
    asked.notified().await;

    let daily = revolut::resync_reporting(&app.state, member_id).await;

    assert_eq!(daily.status, SyncStatus::Queued);
    settle(&app).await;
    sidecar.verify().await;
}

/// A row as an older release left it: credentials remembered.
async fn forge_remembered_row(app: &picsou::testing::TestApp, member_id: i64) {
    let encrypted = app
        .state
        .crypto
        .encrypt(&json!({ "phone": PHONE, "passcode": PASSCODE }).to_string())
        .expect("encrypt");
    let now = app.state.clock.now();
    picsou::db::query("DELETE FROM revolut_session WHERE member_id = $1")
        .bind(member_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    picsou::db::query(
        "INSERT INTO revolut_session (member_id, credentials_enc, remember_credentials, \
         last_synced_at, created_at, updated_at) VALUES ($1, $2, TRUE, $3, $3, $3)",
    )
    .bind(member_id)
    .bind(encrypted)
    .bind(now)
    .execute(&app.state.db)
    .await
    .unwrap();
}

/// On a server a sign-in is interactive and the sidecar serves its snapshot once, right after it.
#[tokio::test]
async fn remote_resync_reporting_asks_a_connected_member_to_sign_in_and_never_calls_the_sidecar() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    let unconnected = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(unconnected.status, SyncStatus::SkippedNotConnected);

    mount_sync(
        &sidecar,
        json!([
            { "externalId": "w-sched", "name": "Revolut EUR", "type": "CHECKING", "balance": n("10"), "currency": "EUR", "transactions": [] }
        ]),
    )
    .await;
    discover(&app, &client).await;
    client
        .post("/api/revolut/sync/confirm")
        .json(&json!({ "selectedExternalIds": ["w-sched"], "voluntary": true }))
        .send()
        .await;
    let calls_before = sidecar.received_requests().await.unwrap().len();

    let connected = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(connected.status, SyncStatus::NeedsReauth);
    assert!(connected.message.contains("Sign in to Revolut"));
    assert_eq!(
        sidecar.received_requests().await.unwrap().len(),
        calls_before,
        "the sidecar serves its harvest once: a scheduled call would only be refused"
    );
}

#[tokio::test]
async fn a_row_an_older_release_left_with_remembered_credentials_is_asked_to_sign_in_too() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (_, member_id) = admin(&app).await;
    forge_remembered_row(&app, member_id).await;

    let connected = revolut::resync_reporting(&app.state, member_id).await;
    assert_eq!(connected.status, SyncStatus::NeedsReauth);
    assert!(sidecar.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn sync_takes_an_absent_or_empty_body_and_asks_the_sidecar_for_the_member_alone() {
    let sidecar = MockServer::start().await;
    mount_sync(&sidecar, json!([])).await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    assert_eq!(client.post("/api/revolut/sync").send().await.status, 202);
    settle(&app).await;
    let empty = client
        .post("/api/revolut/sync")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(empty.status, 202, "{}", empty.text());
    settle(&app).await;

    let calls: Vec<Value> = sidecar
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/sync")
        .map(|request| request.body_json().unwrap())
        .collect();
    assert_eq!(calls.len(), 2);
    for body in calls {
        assert_eq!(body, json!({ "memberId": member_id.to_string() }));
    }
}

const FORGET_CREDENTIALS_PG: &str =
    include_str!("../../../migrations/V178__revolut_forget_stored_credentials.sql");
const FORGET_CREDENTIALS_SQLITE: &str =
    include_str!("../../../src/db/sqlite/migrations/V25__revolut_forget_stored_credentials.sql");

#[tokio::test]
async fn the_forget_credentials_migration_clears_every_remembered_row_and_keeps_the_row() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (_, member_id) = admin(&app).await;
    let (_, other_id) = member(&app, "other-forgotten").await;
    forge_remembered_row(&app, member_id).await;
    forge_remembered_row(&app, other_id).await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM revolut_session WHERE remember_credentials AND credentials_enc IS NOT NULL"
        )
        .await,
        2
    );

    let script = if picsou::testing::is_sqlite_test_db() {
        FORGET_CREDENTIALS_SQLITE
    } else {
        FORGET_CREDENTIALS_PG
    };
    picsou::db::query(script)
        .execute(&app.state.db)
        .await
        .expect("migration");

    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 2);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM revolut_session WHERE remember_credentials OR credentials_enc IS NOT NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn rate_limit_stops_the_sixth_sync_and_members_are_isolated() {
    let sidecar = MockServer::start().await;
    mount_sync(&sidecar, json!([])).await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;
    let (other, _) = member(&app, "dominique").await;

    // 5 attempts allowed per IP; sixth is 429.
    for _ in 0..5 {
        let res = client.post("/api/revolut/sync").send().await;
        assert_eq!(res.status, 202);
        settle(&app).await;
    }
    let limited = client.post("/api/revolut/sync").send().await;
    assert_eq!(limited.status, 429);

    // Other member's progress and status remain untouched.
    assert_eq!(
        other.get("/api/revolut/sync/progress").send().await.json()["done"],
        false
    );
    assert_eq!(
        other.get("/api/revolut/status").send().await.json()["connected"],
        false
    );
}

#[tokio::test]
async fn desktop_restores_only_the_opted_in_session_and_rotates_it_after_a_restart() {
    let bridge = MockServer::start().await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, bridge.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, id) = admin(&app).await;
    let (other, _) = member(&app, "second-member").await;
    answer(&bridge, "/webview/start", json!({"processId":"first"})).await;
    Mock::given(method("GET"))
        .and(path("/webview/status/first"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status":"DONE", "sessionState":"synthetic-first"
        })))
        .mount(&bridge)
        .await;
    answer(&bridge, "/sync", wallet()).await;
    assert_eq!(
        client
            .post("/api/revolut/webview/start?rememberSession=true")
            .send()
            .await
            .status,
        200
    );
    let done = client.get("/api/revolut/webview/status/first").send().await;
    assert_eq!(done.status, 200);
    assert!(!done.text().contains("synthetic-first"));
    assert_eq!(done.json()["session"]["sessionSaved"], true);
    settle(&app).await;
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({"selectedExternalIds":["w-1"]}))
            .send()
            .await
            .status,
        204
    );

    // A cold bridge has no profile of its own. Only the encrypted session
    // from the confirmed login can satisfy this request.
    bridge.reset().await;
    let mut rotated = wallet();
    rotated["sessionState"] = json!("synthetic-next");
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(body_partial_json(json!({
            "memberId":id.to_string(),"sessionState":"synthetic-first"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(rotated))
        .expect(1)
        .mount(&bridge)
        .await;
    assert!(discover(&app, &other).await["error"].is_string());
    assert_eq!(
        revolut::resync_reporting(&app.state, id).await.status,
        SyncStatus::Synced
    );
    bridge.verify().await;
    bridge.reset().await;
    let saved = picsou::db::query_scalar::<String>(
        "SELECT webview_session_enc FROM revolut_session WHERE member_id = $1",
    )
    .bind(id)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert!(!saved.contains("synthetic"));
    assert!(
        app.state
            .crypto
            .decrypt(&saved)
            .unwrap()
            .contains("synthetic-next")
    );
    // A verified rotation can precede a failed collection. Retain the
    // replacement without incrementing the successful import count.
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(body_partial_json(json!({"sessionState":"synthetic-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sessionState":"synthetic-after-failure", "collectionError":"UPSTREAM_UNAVAILABLE"
        })))
        .expect(1)
        .mount(&bridge)
        .await;
    assert_eq!(
        revolut::resync_reporting(&app.state, id).await.status,
        SyncStatus::Failed
    );
    bridge.verify().await;
    bridge.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(body_partial_json(
            json!({"sessionState":"synthetic-after-failure"}),
        ))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error":"SESSION_EXPIRED"})))
        .expect(1)
        .mount(&bridge)
        .await;
    assert_eq!(
        discover(&app, &client).await["errorCode"],
        "SESSION_EXPIRED"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM revolut_session WHERE webview_session_enc IS NOT NULL"
        )
        .await,
        0
    );
    let history = client.get("/api/sync/history").send().await;
    assert_eq!(history.status, 200);
    assert!(!history.text().contains("synthetic"));
    let events = history.json();
    assert_eq!(events[0]["source"], "revolut");
    assert_eq!(events[0]["code"], "SESSION_EXPIRED");
    assert_eq!(events[0]["needsReauth"], true);
    assert_eq!(events[1]["stage"], "collection");
    assert_eq!(events[1]["code"], "UPSTREAM_UNAVAILABLE");
    assert_eq!(events[1]["needsReauth"], false);
    assert_eq!(events[2]["kind"], "renewed");
    assert_eq!(events[3]["kind"], "synced");
    assert_eq!(events[4]["kind"], "renewed");
    assert_eq!(events[5]["kind"], "synced");
    assert_eq!(events[6]["kind"], "signedIn");
    assert_eq!(events[0]["startedAt"], events[6]["at"]);
    assert!(events[0]["startedAt"].is_string());
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 1);

    // The member saw the refusal: the daily sync asks nobody until they sign in.
    answer_sync(&bridge, 401, json!({"error":"LOCAL_SESSION_MISSING"})).await;
    let daily = revolut::resync_reporting(&app.state, id).await;
    assert_eq!(daily.status, SyncStatus::NeedsReauth);
    assert_eq!(reads(&bridge).await, 0);
    let status = client.get("/api/revolut/status").send().await.json();
    assert_eq!(status["expired"], true);
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 0);
}

#[tokio::test]
async fn desktop_reconnecting_without_consent_revokes_the_previous_grant() {
    let bridge = MockServer::start().await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, bridge.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;
    for (attempt, consent) in [("first", true), ("second", false), ("last", true)] {
        bridge.reset().await;
        Mock::given(method("POST"))
            .and(path("/webview/start"))
            .and(body_partial_json(json!({"rememberSession":consent})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"processId":attempt})))
            .expect(1)
            .mount(&bridge)
            .await;
        let status_path = format!("/webview/status/{attempt}");
        // Even a bridge that always returns a session cannot override an opt-out.
        Mock::given(method("GET"))
            .and(path(&status_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status":"DONE", "sessionState":"synthetic-profile"
            })))
            .mount(&bridge)
            .await;
        answer(&bridge, "/sync", wallet()).await;
        let start = if consent {
            "/api/revolut/webview/start?rememberSession=true"
        } else {
            "/api/revolut/webview/start"
        };
        assert_eq!(client.post(start).send().await.status, 200);
        let status = client
            .get(&format!("/api/revolut{status_path}"))
            .send()
            .await;
        assert_eq!(status.json()["session"]["sessionSaved"], consent);
        settle(&app).await;
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM revolut_session WHERE webview_session_enc IS NOT NULL"
            )
            .await,
            i64::from(consent)
        );
        if !consent {
            bridge.reset().await;
            Mock::given(method("POST"))
                .and(path("/sync"))
                .respond_with(
                    ResponseTemplate::new(401)
                        .set_body_json(json!({"error":"LOCAL_SESSION_MISSING"})),
                )
                .mount(&bridge)
                .await;
            assert_eq!(
                discover(&app, &client).await["errorCode"],
                "LOCAL_SESSION_MISSING"
            );
            let calls = bridge.received_requests().await.unwrap();
            assert!(
                calls[0]
                    .body_json::<Value>()
                    .unwrap()
                    .get("sessionState")
                    .is_none()
            );
        }
    }

    // A verified rotation that arrives after Forget cannot restore the row.
    bridge.reset().await;
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(body_partial_json(
            json!({"sessionState":"synthetic-profile"}),
        ))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "sessionState":"late-rotation", "collectionError":"UPSTREAM_UNAVAILABLE"
                }))
                .set_delay(std::time::Duration::from_millis(300))
        })
        .expect(1)
        .mount(&bridge)
        .await;
    let (result, deleted) = tokio::join!(discover(&app, &client), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        client.delete("/api/revolut/session").send().await
    });
    assert_eq!(deleted.status, 204);
    assert_eq!(result["errorCode"], "AUTH_ATTEMPT_EXPIRED");
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 0);
}

#[tokio::test]
async fn webview_endpoints_need_a_sidecar_and_drive_full_sync_on_desktop() {
    // A native (in-process) sidecar and not Desktop: no interactive login, so status omits
    // webviewLoginSupported and the routes 404.
    let sidecar = MockServer::start().await;
    let web_app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, "native")
        .spawn()
        .await;
    let (web_client, _) = admin(&web_app).await;
    let web_st = web_client.get("/api/revolut/status").send().await.json();
    assert!(web_st.get("webviewLoginSupported").is_none());
    assert_eq!(
        web_client
            .post("/api/revolut/webview/start")
            .send()
            .await
            .status,
        404
    );

    // Desktop mode (PICSOU_DESKTOP=true): status advertises webviewLoginSupported = true.
    let desktop_app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, member_id) = admin(&desktop_app).await;
    let (other, _) = member(&desktop_app, "other-revolut").await;
    assert_eq!(
        client.get("/api/revolut/status").send().await.json()["webviewLoginSupported"],
        true
    );

    answer(
        &sidecar,
        "/webview/start",
        json!({ "processId": "wv-revo-1", "status": "WAITING_LOGIN" }),
    )
    .await;
    let started = client.post("/api/revolut/webview/start").send().await;
    assert_eq!(started.status, 200, "{}", started.text());
    assert_eq!(started.header("cache-control"), Some("no-store"));
    assert_eq!(started.json()["processId"], "wv-revo-1");

    // Another member cannot poll or cancel the attempt.
    assert_eq!(
        other
            .get("/api/revolut/webview/status/wv-revo-1")
            .send()
            .await
            .json()["code"],
        "AUTH_ATTEMPT_EXPIRED"
    );
    assert_eq!(
        other
            .post("/api/revolut/webview/cancel/wv-revo-1")
            .send()
            .await
            .json()["cancelled"],
        false
    );

    Mock::given(method("GET"))
        .and(path("/webview/status/wv-revo-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "status": "WAITING_LOGIN" })),
        )
        .up_to_n_times(1)
        .mount(&sidecar)
        .await;
    assert_eq!(
        client
            .get("/api/revolut/webview/status/wv-revo-1")
            .send()
            .await
            .json()["status"],
        "WAITING_LOGIN"
    );

    Mock::given(method("GET"))
        .and(path("/webview/status/wv-revo-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "status": "DONE" })))
        .mount(&sidecar)
        .await;
    answer(
        &sidecar,
        "/sync",
        json!({
            "accounts": [{
                "externalId": "wallet-wv",
                "name": "Revolut",
                "type": "CHECKING",
                "iban": IBAN,
                "balance": n("150.00"),
                "currency": "EUR",
                "transactions": []
            }]
        }),
    )
    .await;

    let done = client
        .get("/api/revolut/webview/status/wv-revo-1")
        .send()
        .await;
    assert_eq!(done.status, 200, "{}", done.text());
    let done_json = done.json();
    assert_eq!(done_json["status"], "SYNCING");
    assert_eq!(done_json["session"]["connected"], true);
    assert_eq!(done_json["session"]["webviewLoginSupported"], true);
    assert_eq!(done_json["session"]["sessionSaved"], false);

    settle(&desktop_app).await;
    let progress = client.get("/api/revolut/sync/progress").send().await.json();
    assert_eq!(progress["done"], true);
    assert_eq!(progress["discovered"].as_array().unwrap().len(), 1);
    assert_eq!(progress["discovered"][0]["externalId"], "wallet-wv");

    // A login marker alone is not consent to import an unconfirmed discovery.
    assert_eq!(
        revolut::resync_reporting(&desktop_app.state, member_id)
            .await
            .status,
        SyncStatus::SkippedNotConnected
    );

    // Confirming persists the discovered account.
    let confirm = client
        .post("/api/revolut/sync/confirm")
        .json(&json!({
            "selectedExternalIds": ["wallet-wv"],
            "voluntary": false
        }))
        .send()
        .await;
    assert_eq!(confirm.status, 204, "{}", confirm.text());
    assert_eq!(count(&desktop_app, "SELECT count(*) FROM account").await, 1);

    // A session the member did not keep lives in the app's window: Picsou has nothing to send.
    sidecar.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(body_json(json!({ "memberId": member_id.to_string() })))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&sidecar)
        .await;
    assert_eq!(
        revolut::resync_reporting(&desktop_app.state, member_id)
            .await
            .status,
        SyncStatus::NeedsReauth
    );
    sidecar.verify().await;

    // Cancel flow removes pending login and calls bridge cancel.
    sidecar.reset().await;
    answer(
        &sidecar,
        "/webview/start",
        json!({ "processId": "wv-revo-2", "status": "WAITING_LOGIN" }),
    )
    .await;
    answer(
        &sidecar,
        "/webview/cancel/wv-revo-2",
        json!({ "cancelled": true }),
    )
    .await;
    assert_eq!(
        client
            .post("/api/revolut/webview/start")
            .send()
            .await
            .status,
        200
    );
    let cancelled = client
        .post("/api/revolut/webview/cancel/wv-revo-2")
        .send()
        .await;
    assert_eq!(cancelled.status, 200);
    assert_eq!(cancelled.json()["cancelled"], true);
    assert_eq!(
        client
            .get("/api/revolut/webview/status/wv-revo-2")
            .send()
            .await
            .json()["code"],
        "AUTH_ATTEMPT_EXPIRED"
    );

    // Disconnect in Desktop mode clears the Desktop WebView bridge's in-memory session.
    sidecar.reset().await;
    let member_id: i64 =
        picsou::db::query_scalar("SELECT member_id FROM app_user WHERE username = 'admin'")
            .fetch_one(&desktop_app.state.db)
            .await
            .unwrap();
    Mock::given(method("DELETE"))
        .and(path(format!("/session/{member_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cleared": true })))
        .expect(1)
        .mount(&sidecar)
        .await;
    let disconnected = client.delete("/api/revolut/session").send().await;
    assert_eq!(disconnected.status, 204, "{}", disconnected.text());
    sidecar.verify().await;
}

#[tokio::test]
async fn webview_status_poll_racing_a_disconnect_returns_expired_not_syncing() {
    let sidecar = MockServer::start().await;
    answer(
        &sidecar,
        "/webview/start",
        json!({ "processId": "wv-revo-disconnect", "status": "WAITING_LOGIN" }),
    )
    .await;
    let in_flight = std::sync::Arc::new(tokio::sync::Notify::new());
    Mock::given(method("GET"))
        .and(path("/webview/status/wv-revo-disconnect"))
        .respond_with(super::support::DelayedNotify {
            in_flight: in_flight.clone(),
            delay: std::time::Duration::from_millis(300),
            body: json!({ "status": "DONE" }),
        })
        .mount(&sidecar)
        .await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;

    assert_eq!(
        client
            .post("/api/revolut/webview/start")
            .send()
            .await
            .status,
        200
    );

    let (polled, disconnected) = tokio::join!(
        client
            .get("/api/revolut/webview/status/wv-revo-disconnect")
            .send(),
        async {
            tokio::time::timeout(std::time::Duration::from_secs(5), in_flight.notified())
                .await
                .expect("status poll reached bridge");
            client.delete("/api/revolut/session").send().await
        }
    );

    assert_eq!(disconnected.status, 204, "{}", disconnected.text());
    assert_eq!(polled.status, 422, "{}", polled.text());
    assert_eq!(polled.json()["code"], "AUTH_ATTEMPT_EXPIRED");
    assert_eq!(
        client.get("/api/revolut/status").send().await.json()["connected"],
        false
    );
}

#[tokio::test]
async fn start_webview_racing_a_disconnect_cancels_the_opened_bank_window() {
    let sidecar = MockServer::start().await;
    let in_flight = std::sync::Arc::new(tokio::sync::Notify::new());
    Mock::given(method("POST"))
        .and(path("/webview/start"))
        .respond_with(super::support::DelayedNotify {
            in_flight: in_flight.clone(),
            delay: std::time::Duration::from_millis(300),
            body: json!({ "processId": "wv-revo-race-cancel", "status": "WAITING_LOGIN" }),
        })
        .mount(&sidecar)
        .await;
    Mock::given(method("POST"))
        .and(path("/webview/cancel/wv-revo-race-cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cancelled": true })))
        .expect(1)
        .mount(&sidecar)
        .await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;

    let (started, disconnected) =
        tokio::join!(client.post("/api/revolut/webview/start").send(), async {
            tokio::time::timeout(std::time::Duration::from_secs(5), in_flight.notified())
                .await
                .expect("start_webview reached bridge");
            client.delete("/api/revolut/session").send().await
        });

    assert_eq!(disconnected.status, 204, "{}", disconnected.text());
    assert_eq!(started.status, 422, "{}", started.text());
    assert_eq!(started.json()["code"], "AUTH_ATTEMPT_EXPIRED");
    sidecar.verify().await;

    // Disconnecting while a WebView login is already pending also cancels it on the bridge.
    sidecar.reset().await;
    answer(
        &sidecar,
        "/webview/start",
        json!({ "processId": "wv-revo-open-cancel", "status": "WAITING_LOGIN" }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/webview/cancel/wv-revo-open-cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cancelled": true })))
        .expect(1)
        .mount(&sidecar)
        .await;
    assert_eq!(
        client
            .post("/api/revolut/webview/start")
            .send()
            .await
            .status,
        200
    );
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
    sidecar.verify().await;
}

#[tokio::test]
async fn desktop_status_is_disconnected_after_forget_even_with_imported_wallets() {
    let sidecar = MockServer::start().await;
    answer(
        &sidecar,
        "/webview/start",
        json!({ "processId": "wv-revo-forget", "status": "WAITING_LOGIN" }),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/webview/status/wv-revo-forget"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "status": "DONE" })))
        .mount(&sidecar)
        .await;
    answer(
        &sidecar,
        "/sync",
        json!({
            "accounts": [{
                "externalId": "wallet-forget",
                "name": "Revolut",
                "type": "CHECKING",
                "iban": IBAN,
                "balance": n("150.00"),
                "currency": "EUR",
                "transactions": []
            }]
        }),
    )
    .await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("PICSOU_DESKTOP", "true")
        .spawn()
        .await;
    let (client, member_id) = admin(&app).await;

    assert_eq!(
        client
            .post("/api/revolut/webview/start")
            .send()
            .await
            .status,
        200
    );
    assert_eq!(
        client
            .get("/api/revolut/webview/status/wv-revo-forget")
            .send()
            .await
            .status,
        200
    );
    settle(&app).await;
    assert_eq!(
        client
            .post("/api/revolut/sync/confirm")
            .json(&json!({
                "selectedExternalIds": ["wallet-forget"],
                "voluntary": false
            }))
            .send()
            .await
            .status,
        204
    );
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 1);
    let before = client.get("/api/revolut/status").send().await.json();
    assert_eq!(before["connected"], true);
    assert_eq!(before["webviewLoginSupported"], true);

    Mock::given(method("DELETE"))
        .and(path(format!("/session/{member_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "cleared": true })))
        .mount(&sidecar)
        .await;
    assert_eq!(
        client.delete("/api/revolut/session").send().await.status,
        204
    );
    // Imported wallets stay, but Desktop status must drop back to disconnected.
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 1);
    let after = client.get("/api/revolut/status").send().await.json();
    assert_eq!(
        after,
        json!({
            "connected": false,
            "sessionSaved": false,
            "webviewLoginSupported": true
        })
    );
}

/// Totals leave a pocket out because its wallet carries the sum, which a converted wallet does not.
#[tokio::test]
async fn the_pockets_of_a_wallet_the_member_keeps_by_hand_count_on_their_own() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;
    let import = async |pockets: &[&str], with_wallet: bool| {
        let mut answer = vec![json!({
            "externalId": "wallet-1", "name": "Revolut EUR", "type": "CHECKING", "iban": IBAN,
            "balance": n("100.00"), "currency": "EUR", "transactions": []
        })];
        answer.extend(pockets.iter().map(|id| {
            json!({
                "externalId": id, "name": id, "type": "CHECKING", "balance": n("50.00"),
                "currency": "EUR", "parentExternalId": "wallet-1", "transactions": []
            })
        }));
        // The wallet comes first.
        let ids: Vec<_> = answer
            .iter()
            .skip(usize::from(!with_wallet))
            .map(|a| a["externalId"].clone())
            .collect();
        mount_sync(&sidecar, Value::Array(answer)).await;
        discover(&app, &client).await;
        let confirmed = client
            .post("/api/revolut/sync/confirm")
            .json(&json!({ "selectedExternalIds": ids, "voluntary": false }))
            .send()
            .await;
        assert_eq!(confirmed.status, 204, "{}", confirmed.text());
    };
    let nested = async || {
        count(
            &app,
            "SELECT count(*) FROM account WHERE parent_account_id IS NOT NULL",
        )
        .await
    };
    import(&["pocket-1"], true).await;
    assert_eq!(nested().await, 1);
    keep_by_hand(&app, &client, "wallet-1").await;

    // Left unticked, as an account now kept by hand may be.
    import(&["pocket-1"], false).await;
    assert_eq!(nested().await, 0);
    import(&["pocket-1", "pocket-2"], true).await;

    assert_eq!(nested().await, 0);
    assert_eq!(
        balances(&app).await,
        vec![
            ("pocket-1".into(), d("50")),
            ("pocket-2".into(), d("50")),
            ("wallet-1".into(), d("7")),
        ]
    );
}

#[tokio::test]
async fn a_wallet_the_member_keeps_by_hand_neither_changes_nor_stands_for_one_of_the_same_iban() {
    let wallet = |id: &str, currency: &str, balance: &str| {
        json!({
            "externalId": id, "name": format!("Revolut {currency}"), "type": "CHECKING", "iban": IBAN,
            "balance": n(balance), "currency": currency,
            "transactions": [
                { "externalId": format!("tx-{id}"), "date": "2026-09-20", "description": "Coffee",
                  "amount": n("-3.50"), "currency": currency }
            ]
        })
    };
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;
    let import = async |eur: &str| {
        mount_sync(
            &sidecar,
            json!([
                wallet("rev-usd", "USD", "40.00"),
                wallet("rev-eur", "EUR", eur)
            ]),
        )
        .await;
        discover(&app, &client).await;
        let confirmed = client
            .post("/api/revolut/sync/confirm")
            .json(&json!({
                "selectedExternalIds": ["rev-usd", "rev-eur"], "voluntary": false
            }))
            .send()
            .await;
        assert_eq!(confirmed.status, 204, "{}", confirmed.text());
    };
    import("1500.00").await;
    // A peer loan is in EUR and keeps the IBAN its wallet shares with the EUR one.
    keep_by_hand(&app, &client, "rev-usd").await;

    import("1600.00").await;

    assert_left_alone(&app, "rev-usd").await;
    assert_eq!(
        balances(&app).await,
        vec![("rev-eur".into(), d("1600")), ("rev-usd".into(), d("7")),]
    );

    // The EUR wallet as Enable Banking brought it, under an id of its own: still found behind the
    // older account kept by hand that shares its IBAN, not duplicated.
    picsou::db::query(
        "UPDATE account SET external_account_id = 'uid-eur' WHERE external_account_id = 'rev-eur'",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    import("1700.00").await;
    assert_left_alone(&app, "rev-usd").await;
    let mut amounts: Vec<Decimal> = balances(&app).await.into_iter().map(|b| b.1).collect();
    amounts.sort();
    assert_eq!(amounts, vec![d("7"), d("1700")]);
}

#[tokio::test]
async fn an_older_client_sending_the_former_login_fields_stores_nothing() {
    let sidecar = MockServer::start().await;
    mount_sync(
        &sidecar,
        json!([
            { "externalId": "w-old", "name": "Revolut EUR", "type": "CHECKING", "balance": n("10"), "currency": "EUR", "transactions": [] }
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;

    let accepted = client
        .post("/api/revolut/sync")
        .json(&json!({ "phoneNumber": PHONE, "passcode": PASSCODE }))
        .send()
        .await;
    assert_eq!(accepted.status, 202, "{}", accepted.text());
    settle(&app).await;
    let sent: Vec<Value> = sidecar
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/sync")
        .map(|request| request.body_json().unwrap())
        .collect();
    assert_eq!(sent, vec![json!({ "memberId": member_id.to_string() })]);

    let confirmed = client
        .post("/api/revolut/sync/confirm")
        .json(&json!({ "selectedExternalIds": ["w-old"], "remember": true, "voluntary": true }))
        .send()
        .await;
    assert_eq!(confirmed.status, 204, "{}", confirmed.text());
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM revolut_session WHERE credentials_enc IS NOT NULL OR remember_credentials"
        )
        .await,
        0
    );
    assert_eq!(count(&app, "SELECT count(*) FROM revolut_session").await, 1);
}

#[tokio::test]
async fn sync_sends_the_sidecar_key_and_reports_a_refused_key_as_such() {
    let sidecar = MockServer::start().await;
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, sidecar.uri())
        .env("APP_SIDECAR_API_KEY", "test-key")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .and(header("X-Picsou-Sidecar-Key", "test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "accounts": [] })))
        .expect(1)
        .mount(&sidecar)
        .await;
    assert_eq!(discover(&app, &client).await["done"], true);
    sidecar.verify().await;

    sidecar.reset().await;
    Mock::given(method("POST"))
        .and(path("/sync"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", "Picsou-Sidecar-Key")
                .set_body_json(json!({ "detail": "UNAUTHORIZED" })),
        )
        .mount(&sidecar)
        .await;
    let refused = discover(&app, &client).await;
    assert_eq!(refused["done"], true, "{refused}");
    assert_eq!(refused["errorCode"], "SIDECAR_UNAUTHORIZED", "{refused}");
}

#[tokio::test]
async fn sync_without_a_revolut_login_on_this_install_never_calls_out() {
    let app = picsou::testing::TestApp::builder()
        .with_admin()
        .env(URL, "native")
        .spawn()
        .await;
    let (client, _) = admin(&app).await;

    let progress = discover(&app, &client).await;
    assert_eq!(progress["done"], true, "{progress}");
    assert_eq!(
        progress["error"], "Revolut sign-in is not available on this install.",
        "{progress}"
    );
}
