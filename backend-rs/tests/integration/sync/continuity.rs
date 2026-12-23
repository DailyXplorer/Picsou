//! How long a connection lasts, with a token provider and simulated answers: they show what Picsou
//! makes of an answer, not how long a bank keeps a session.

use std::time::Duration;

use picsou::ledger::sidecar::SyncStatus;
use picsou::sync::{continuity, wise};
use picsou::testing::{Client, TestApp};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const DAY: Duration = Duration::from_secs(86_400);

struct Wise {
    app: TestApp,
    server: MockServer,
    member: i64,
}

impl Wise {
    async fn connected() -> Self {
        let server = MockServer::start().await;
        let app = TestApp::builder()
            .env("WISE_API_URL", server.uri())
            .with_admin()
            .spawn()
            .await;
        let (_, member) = app.create_member("alice", "password-1234").await;
        let wise = Self {
            app,
            server,
            member,
        };
        wise.answer(200).await;
        continuity::heartbeat(&wise.app.state).await.unwrap();
        wise.connect().await;
        wise
    }

    async fn client(&self) -> Client {
        self.app.login("alice", "password-1234").await
    }

    async fn connect(&self) {
        let token = json!({ "token": "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0" });
        let client = self.client().await;
        let connect = client.post("/api/wise/connect").json(&token).send().await;
        assert_eq!(connect.status, 200, "{}", connect.text());
    }

    /// No profile, so a good read has no jar to import.
    async fn answer(&self, status: u16) {
        self.server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!([])))
            .mount(&self.server)
            .await;
    }

    async fn sync(&self) {
        continuity::heartbeat(&self.app.state).await.unwrap();
        wise::resync_reporting(&self.app.state, self.member).await;
    }

    async fn observed(&self) -> Value {
        let client = self.client().await;
        client.get("/api/sync/continuity").send().await.json()
    }
}

#[tokio::test]
async fn a_click_during_the_daily_sync_asks_the_bank_once() {
    let wise = Wise::connected().await;
    wise.app.clock.advance(DAY);
    let client = wise.client().await;
    wise.server.reset().await;
    let slow = ResponseTemplate::new(200).set_body_json(json!([]));
    Mock::given(method("GET"))
        .respond_with(slow.set_delay(Duration::from_secs(1)))
        .expect(1)
        .mount(&wise.server)
        .await;

    let (daily, click) = tokio::join!(
        wise::resync_reporting(&wise.app.state, wise.member),
        client.post("/api/wise/sync").send()
    );

    assert_eq!(daily.status, SyncStatus::Synced);
    assert_eq!(click.status, 200, "{}", click.text());
    wise.server.verify().await;
}

#[tokio::test]
async fn ninety_days_tell_a_stopped_picsou_an_outage_and_a_refusal_apart() {
    let wise = Wise::connected().await;
    let start = wise.app.state.clock.now();
    for day in 1..=90 {
        wise.app.clock.advance(DAY);
        match day {
            30..=32 => continue,
            60 => {
                continuity::heartbeat(&wise.app.state).await.unwrap();
                continue;
            }
            50 => wise.answer(503).await,
            51 => wise.answer(200).await,
            90 => wise.answer(401).await,
            _ => {}
        }
        wise.sync().await;
    }

    let banks = wise.observed().await;

    assert_eq!(banks[0]["source"], "wise");
    assert_eq!(banks[0]["observedDays"], 88);
    assert_eq!(banks[0]["interruptions"], 1);
    let life = &banks[0]["connections"][0];
    assert_eq!(
        life["days"],
        json!({"synced": 85, "refused": 1, "failed": 1, "idle": 1, "stopped": 3})
    );
    assert_eq!(life["longestStreak"], 30);
    assert_eq!(life["signedInAt"], json!(start));
    assert_eq!(life["syncedAt"], json!(start + chrono::Days::new(89)));
    assert_eq!(life["interruptedAt"], json!(start + chrono::Days::new(90)));
    // Here Picsou only runs for an instant each day, so it was off since the last good read.
    assert_eq!(life["stoppedMinutes"], 24 * 60);

    // The days spent waiting for the member are no days without a bank.
    wise.app.clock.advance(DAY * 5);
    wise.answer(200).await;
    wise.connect().await;
    let banks = wise.observed().await;
    assert_eq!(banks[0]["observedDays"], 89);
    assert_eq!(banks[0]["interruptions"], 1);
    assert_eq!(banks[0]["connections"][1]["endedBy"], "signIn");
    let newest = &banks[0]["connections"][0];
    assert!(newest.get("endedAt").is_none() && newest.get("interruptedAt").is_none());
}

#[tokio::test]
async fn a_removed_connection_is_not_an_interruption() {
    let wise = Wise::connected().await;
    let client = wise.client().await;
    let removed = client.delete("/api/wise/connection").send().await;
    assert_eq!(removed.status, 204, "{}", removed.text());

    let banks = wise.observed().await;

    assert_eq!(banks[0]["interruptions"], 0);
    let life = &banks[0]["connections"][0];
    assert_eq!(life["endedBy"], "removed");

    // A failed sign-in after it starts nothing.
    wise.answer(401).await;
    let token = json!({ "token": "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0" });
    client.post("/api/wise/connect").json(&token).send().await;
    let banks = wise.observed().await;
    assert_eq!(banks[0]["connections"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_refusal_the_bank_takes_back_leaves_no_interruption() {
    let wise = Wise::connected().await;
    wise.answer(401).await;
    wise.app.clock.advance(DAY);
    wise.sync().await;
    assert_eq!(wise.observed().await[0]["interruptions"], 1);

    // The member asks again by hand and the same token works.
    wise.answer(200).await;
    wise.app.clock.advance(DAY);
    let client = wise.client().await;
    let again = client.post("/api/wise/sync").send().await;
    assert_eq!(again.status, 200, "{}", again.text());

    let banks = wise.observed().await;
    assert_eq!(banks[0]["interruptions"], 0);
    let life = &banks[0]["connections"][0];
    assert!(life.get("code").is_none() && life.get("stoppedMinutes").is_none());
    assert_eq!(life["days"]["synced"], 2);
    assert_eq!(life["days"]["refused"], 1);
}

#[tokio::test]
async fn observations_belong_to_one_member_and_are_erased_with_the_history() {
    let wise = Wise::connected().await;
    let admin = wise.app.login_admin().await;
    let path = "/api/sync/continuity";
    assert_eq!(admin.get(path).send().await.json(), json!([]));
    assert_eq!(
        wise.app.client().get(path).send().await.status,
        401,
        "no observation without a sign-in"
    );
    admin.delete("/api/sync/history").send().await;
    assert_eq!(wise.observed().await.as_array().unwrap().len(), 1);

    let client = wise.client().await;
    let erased = client.delete("/api/sync/history").send().await;

    assert_eq!(erased.status, 204);
    assert_eq!(wise.observed().await, json!([]));
    let status = client.get("/api/wise/status").send().await.json();
    assert_eq!(status["connected"], true);
    let runs: i64 = picsou::db::query_scalar("SELECT count(*) FROM app_run")
        .fetch_one(&wise.app.state.db)
        .await
        .unwrap();
    assert_eq!(runs, 0, "nobody is observed any more");

    // The next sync observes again, from a sign-in it no longer knows.
    wise.app.clock.advance(DAY);
    wise.sync().await;
    let banks = wise.observed().await;
    assert!(
        banks[0]["connections"][0].get("signedInAt").is_none(),
        "{banks}"
    );
}

#[tokio::test]
async fn an_ended_connection_is_forgotten_after_the_retention() {
    let wise = Wise::connected().await;
    let client = wise.client().await;
    client.delete("/api/wise/connection").send().await;
    assert_eq!(wise.observed().await.as_array().unwrap().len(), 1);

    wise.app.clock.advance(DAY * 199);
    continuity::forget_old(&wise.app.state).await.unwrap();
    assert_eq!(wise.observed().await.as_array().unwrap().len(), 1);
    wise.app.clock.advance(DAY * 2);
    continuity::forget_old(&wise.app.state).await.unwrap();

    assert_eq!(wise.observed().await, json!([]));
}

#[tokio::test]
async fn a_short_restart_continues_the_run_and_a_sleep_ends_it() {
    let app = TestApp::with_admin().await;
    let runs = async || -> i64 {
        picsou::db::query_scalar("SELECT count(*) FROM app_run")
            .fetch_one(&app.state.db)
            .await
            .unwrap()
    };
    for _ in 0..3 {
        continuity::heartbeat(&app.state).await.unwrap();
        app.clock.advance(Duration::from_secs(5 * 60));
    }
    assert_eq!(runs().await, 1);
    app.clock.advance(Duration::from_secs(60 * 60));
    continuity::heartbeat(&app.state).await.unwrap();
    assert_eq!(runs().await, 2);
}
