//! An authorised savings balance across renewals. The account has no IBAN.
use super::support::{Bank, bank, empty_catalog, no_transactions, requisition, status_of};
use picsou::ledger::sidecar::SyncStatus;
use picsou::sync::enable_banking::{
    requisitions::RequisitionStatus, resync_all_reporting, retry_failed_reporting,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

async fn linked(b: &Bank) -> i64 {
    empty_catalog(&b.server).await;
    no_transactions(&b.server).await;
    requisition(
        &b.app,
        b.member_id,
        "passbooks",
        "Bank::FR::personal",
        RequisitionStatus::Linked,
        None,
    )
    .await
}

async fn session(b: &Bank, status: u16, body: Value) {
    Mock::given(method("GET"))
        .and(path("/sessions/passbooks"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .up_to_n_times(1)
        .expect(1)
        .mount(&b.server)
        .await;
}

async fn savings(b: &Bank, uid: &str, key: &str, amount: &str) {
    // Give each balance its own account label. The stable identity can
    // collide across siblings even when their balances are unambiguous.
    let label = format!("Passbook {uid}");
    for (resource, body) in [
        (
            "details",
            json!({"details":label,"cash_account_type":"SVGS","currency":"EUR","identification_hash":key}),
        ),
        (
            "balances",
            json!({"balances":[{"name":label,"balance_type":"CLBD","balance_amount":{"amount":amount,"currency":"EUR"}}]}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/accounts/{uid}/{resource}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&b.server)
            .await;
    }
}

async fn read(b: &Bank, id: i64, uids: &[&str]) -> Value {
    session(
        b,
        200,
        json!({"status":"AUTHORIZED","accounts":uids,
        "access":{"valid_until":"2026-06-01T10:00:00+02:00"}}),
    )
    .await;
    let r = b.admin.post(&format!("/api/sync/{id}/retry")).send().await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    r.json()
}

/// The provider counts each read against a small daily quota.
#[tokio::test]
async fn a_retry_during_the_daily_sync_reads_the_bank_once() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "first", "stable", "12").await;
    let consent = json!({"status":"AUTHORIZED","accounts":["first"],
        "access":{"valid_until":"2026-06-01T10:00:00+02:00"}});
    Mock::given(method("GET"))
        .and(path("/sessions/passbooks"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(consent)
                .set_delay(std::time::Duration::from_secs(1)),
        )
        .expect(1)
        .mount(&b.server)
        .await;

    let retry = format!("/api/sync/{id}/retry");
    let (daily, retry) = tokio::join!(
        resync_all_reporting(&b.app.state, b.member_id),
        b.admin.post(&retry).send()
    );

    assert_eq!(daily.status, SyncStatus::Synced);
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    assert_eq!(retry.json().as_array().unwrap().len(), 1);
    b.server.verify().await;
}

#[tokio::test]
async fn a_new_uid_preserves_a_passbook_without_an_iban_and_its_history() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "first", "stable", "12").await;
    let first = read(&b, id, &["first"]).await;
    b.app
        .clock
        .advance(std::time::Duration::from_secs(86_400 * 60));
    let admin = b.app.login_admin().await;
    savings(&b, "next", "stable", "42").await;
    session(&b, 200, json!({"status":"AUTHORIZED","accounts":["next"]})).await;
    let result = resync_all_reporting(&b.app.state, b.member_id).await;
    assert_eq!(result.status, SyncStatus::Synced);
    let list = admin.get("/api/accounts").send().await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], first[0]["id"]);
    assert_eq!(
        list[0]["currentBalance"]
            .to_string()
            .parse::<rust_decimal::Decimal>()
            .unwrap(),
        rust_decimal::Decimal::from(42)
    );
    let count: i64 =
        picsou::db::query_scalar("SELECT count(*) FROM balance_snapshot WHERE account_id = $1")
            .bind(first[0]["id"].as_i64().unwrap())
            .fetch_one(&b.app.state.db)
            .await
            .unwrap();
    assert!(count >= 2);
}

#[tokio::test]
async fn the_connection_reports_the_providers_deadline_and_skips_a_spent_consent() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "first", "stable", "12").await;
    read(&b, id, &["first"]).await;
    let before = b.admin.get("/api/sync/status").send().await.json();
    assert_eq!(before[0]["consentValidUntil"], "2026-06-01T08:00:00Z");
    b.app
        .clock
        .advance(std::time::Duration::from_secs(86_400 * 160));
    let admin = b.app.login_admin().await;
    let after = admin.get("/api/sync/status").send().await.json();
    assert_eq!(after[0]["status"], "EXPIRED");
    assert_eq!(after[0]["lastSyncedAt"], before[0]["lastSyncedAt"]);
    assert_eq!(
        resync_all_reporting(&b.app.state, b.member_id).await.status,
        SyncStatus::SkippedNotConnected
    );
    assert_eq!(
        retry_failed_reporting(&b.app.state, b.member_id)
            .await
            .status,
        SyncStatus::SkippedNotConnected
    );
    assert_eq!(
        admin
            .post(&format!("/api/sync/{id}/retry"))
            .send()
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(status_of(&b.app, id).await.0, "EXPIRED");
}

#[tokio::test]
async fn an_explicitly_revoked_session_never_reads_its_old_accounts() {
    let b = bank().await;
    let id = linked(&b).await;
    session(&b, 200, json!({"status":"REVOKED","accounts":["old"]})).await;
    let result = resync_all_reporting(&b.app.state, b.member_id).await;
    assert_eq!(result.status, SyncStatus::Failed);
    assert_eq!(status_of(&b.app, id).await.0, "EXPIRED");
    let events = b.admin.get("/api/sync/history").send().await.json();
    assert_eq!(events[0]["source"], "enable-banking");
    assert_eq!(events[0]["kind"], "failed");
    assert_eq!(events[0]["stage"], "session");
    assert_eq!(events[0]["needsReauth"], true);
    assert!(
        b.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| !r.url.path().starts_with("/accounts/"))
    );
}

#[tokio::test]
async fn each_bank_behind_the_provider_keeps_its_own_observation() {
    let b = bank().await;
    let healthy = linked(&b).await;
    let institution = "Other::FR::personal";
    let status = RequisitionStatus::Linked;
    requisition(&b.app, b.member_id, "second", institution, status, None).await;
    savings(&b, "first", "stable", "12").await;
    session(
        &b,
        200,
        json!({"status":"AUTHORIZED","accounts":["first"],
        "access":{"valid_until":"2026-06-01T10:00:00+02:00"}}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/sessions/second"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status":"REVOKED","accounts":[]})),
        )
        .mount(&b.server)
        .await;
    resync_all_reporting(&b.app.state, b.member_id).await;

    let banks = b.admin.get("/api/sync/continuity").send().await.json();

    let banks = banks.as_array().unwrap();
    assert_eq!(banks.len(), 2, "{banks:?}");
    let refused = banks.iter().find(|bank| bank["interruptions"] == 1);
    let refused = &refused.unwrap()["connections"][0];
    assert_eq!(refused["cause"], "bankRefused");
    let healthy_bank = banks.iter().find(|bank| bank["interruptions"] == 0);
    let healthy_bank = healthy_bank.unwrap();
    assert_eq!(healthy_bank["validUntil"], "2026-06-01T08:00:00Z");
    assert_eq!(healthy_bank["connections"][0]["days"]["synced"], 1);
    let requisitions = b.admin.get("/api/sync/status").send().await.json();
    let named = requisitions.as_array().unwrap().iter();
    let named = named.clone().find(|row| row["id"] == healthy).unwrap();
    assert_eq!(healthy_bank["name"], named["institutionName"]);
}

#[tokio::test]
async fn only_a_structured_session_error_ends_retries() {
    let b = bank().await;
    let id = linked(&b).await;
    let url = format!("/api/sync/{id}/retry");
    session(
        &b,
        503,
        json!({"error":"ASPSP_TIMEOUT","message":"EXPIRED_SESSION"}),
    )
    .await;
    assert_eq!(
        b.admin.post(&url).send().await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(status_of(&b.app, id).await.0, "FAILED");
    session(
        &b,
        401,
        json!({"error":"EXPIRED_SESSION","message":"try again"}),
    )
    .await;
    let response = b.admin.post(&url).send().await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.json()["code"], "ENABLE_BANKING_SESSION_EXPIRED");
    assert_eq!(status_of(&b.app, id).await.0, "EXPIRED");
}

#[tokio::test]
async fn two_passbooks_with_the_same_provider_hash_stay_separate() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "a", "shared", "12").await;
    savings(&b, "b", "shared", "24").await;
    let list = read(&b, id, &["a", "b"]).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_ne!(list[0]["id"], list[1]["id"]);
}

#[tokio::test]
async fn a_rotated_uid_cannot_revive_a_deleted_passbook() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "a", "stable", "12").await;
    savings(&b, "b", "other", "24").await;
    let list = read(&b, id, &["a", "b"]).await;
    let gone = list[0]["id"].as_i64().unwrap();
    let deleted = b
        .admin
        .delete(&format!("/api/accounts/{gone}"))
        .send()
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    savings(&b, "new", "stable", "30").await;
    let refreshed = read(&b, id, &["new", "b"]).await;
    assert_eq!(refreshed.as_array().unwrap().len(), 1);
    assert_eq!(refreshed[0]["id"], list[1]["id"]);
}

#[tokio::test]
async fn reconnecting_after_the_deadline_clears_the_previous_deadline() {
    let b = bank().await;
    let id = linked(&b).await;
    savings(&b, "first", "stable", "12").await;
    let first = read(&b, id, &["first"]).await;
    b.app
        .clock
        .advance(std::time::Duration::from_secs(86_400 * 160));
    let admin = b.app.login_admin().await;
    Mock::given(method("POST"))
        .and(path("/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_id":"replacement","url":"https://bank.test/reconnect"
        })))
        .mount(&b.server)
        .await;
    let start = admin
        .post(&format!("/api/sync/{id}/reconnect"))
        .send()
        .await;
    assert_eq!(start.status, StatusCode::OK);
    let list = admin.get("/api/sync/status").send().await.json();
    assert_eq!(list[0]["status"], "CREATED");
    assert!(list[0].get("consentValidUntil").is_none());
    let nonce = status_of(&b.app, id).await.1.unwrap();
    Mock::given(method("POST"))
        .and(path("/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"session_id":"renewed"})))
        .mount(&b.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/sessions/renewed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"status":"AUTHORIZED","accounts":["new"]})),
        )
        .mount(&b.server)
        .await;
    savings(&b, "new", "stable", "42").await;
    let result = admin
        .post("/api/sync/complete")
        .json(&json!({"state":nonce,"code":"new-code"}))
        .send()
        .await;
    assert_eq!(result.status, StatusCode::OK);
    assert_eq!(result.json()[0]["id"], first[0]["id"]);
}
