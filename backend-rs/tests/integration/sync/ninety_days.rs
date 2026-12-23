//! Ninety days of the real daily job for each way a connection lasts (the table in
//! `docs/features/bank-sync.md`), with two members at the same bank. The answers are simulated: they
//! show what Picsou makes of them, not how long a bank keeps a session.
//!
//! A wallet is not here: a public address has no connection that could end.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use picsou::AppState;
use picsou::sync::continuity;
use picsou::sync::enable_banking::requisitions::RequisitionStatus;
use picsou::testing::{Client, TestApp};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::sync::Notify;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::enable_banking::support::{APP_ID, keys, requisition, status_of};
use crate::connectors::support::n;

const DAY: Duration = Duration::from_secs(86_400);
const NAMES: [&str; 2] = ["alice", "robin"];
const ALICE: usize = 0;
const ROBIN: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    /// Enable Banking.
    Consent,
    /// Wise.
    Token,
    /// BNP Paribas: each read returns the state of the next one.
    Renewed,
    /// CORUM: an encrypted login can open a new session unattended.
    SavedLogin,
    /// Revolut on Desktop: the window hands over a session, and each read a newer one.
    DesktopWindow,
    /// Amundi.
    Stored,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Good,
    Down,
    /// The connection drops before any answer.
    Cut,
    /// The session was renewed, then the portfolio could not be read.
    RenewedThenFailed,
    /// Over, but a saved login can open another one.
    Expired,
    /// Over until the member signs in.
    Refused,
}

struct Visitor {
    /// The only access the bank accepts from this member today.
    access: String,
    answer: Answer,
    reads: usize,
    slow: bool,
}

struct Script {
    family: Family,
    day: u32,
    deadline: String,
    visitors: Vec<Visitor>,
    issued: u32,
    signing_in: usize,
    /// Requests with an access the bank had replaced or never gave.
    strangers: Vec<String>,
}

impl Script {
    fn issue(&mut self, who: usize) -> String {
        self.issued += 1;
        let (name, number) = (NAMES[who], self.issued);
        let access = match self.family {
            Family::Token => format!("{number:08x}-4b5a-4978-8796-a5b4c3d2e1f0"),
            Family::Renewed => STANDARD.encode(
                json!({"v": 2, "brand": "bnp", "cookies": [{"name": "S",
                    "domain": "mabanque.bnpparibas", "path": "/", "value": format!("{name}-{number}")}]})
                .to_string(),
            ),
            _ => format!("{name}-{number}"),
        };
        self.visitors[who].access.clone_from(&access);
        access
    }

    fn visitor(&self, request: &Request) -> Option<usize> {
        let sent = request.headers.get("authorization");
        let sent = sent.and_then(|value| value.to_str().ok()).unwrap_or("");
        let body = String::from_utf8_lossy(&request.body);
        self.visitors.iter().position(|visitor| {
            let access = visitor.access.as_str();
            [request.url.path(), sent, &body]
                .iter()
                .any(|part| part.contains(access))
        })
    }

    /// The request that opens each read.
    fn is_read(&self, path: &str) -> bool {
        match self.family {
            Family::Consent => path.starts_with("/sessions/"),
            Family::Token => path.ends_with("/profiles"),
            Family::Renewed => path == "/accounts",
            Family::SavedLogin => path == "/portfolio",
            Family::DesktopWindow => path == "/sync",
            Family::Stored => path == "/positions",
        }
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        // Picsou takes only the exact body for a refusal: a proxy can answer 401 too.
        let refused = match self.family {
            Family::DesktopWindow => json!({"error": "SESSION_EXPIRED"}),
            _ => json!({"detail": "SESSION_EXPIRED"}),
        };
        match (self.family, path) {
            (Family::Consent, "/aspsps") => return ok(json!({"aspsps": []})),
            (Family::Consent, "/auth") => {
                return ok(json!({"authorization_id": "a-1", "url": "https://bank.test/auth"}));
            }
            (Family::Consent, "/sessions") => {
                return ok(json!({"session_id": self.issue(self.signing_in)}));
            }
            (Family::Renewed, "/initiate") => {
                return ok(
                    json!({"processId": "p-1", "expiresInSeconds": 300, "keypad": {
                    "keys": ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"], "columns": 5}}),
                );
            }
            (Family::Renewed, "/keypad") => return ok(json!({"status": "CODE_REQUIRED"})),
            (Family::DesktopWindow, "/webview/start") => return ok(json!({"processId": "p-1"})),
            (Family::DesktopWindow, "/webview/status/p-1") => {
                let session = self.issue(self.signing_in);
                return ok(json!({"status": "DONE", "sessionState": session}));
            }
            (_, "/complete") => return ok(json!({"sessionState": self.issue(self.signing_in)})),
            (Family::SavedLogin, "/initiate") => {
                let body = String::from_utf8_lossy(&request.body);
                let who = NAMES.iter().position(|name| body.contains(name)).unwrap();
                if self.visitors[who].answer == Answer::Refused {
                    return ResponseTemplate::new(401).set_body_json(refused);
                }
                self.visitors[who].answer = Answer::Good;
                return ok(json!({"sessionState": self.issue(who)}));
            }
            _ => {}
        }
        let Some(who) = self.visitor(request) else {
            self.strangers.push(format!("day {}: {path}", self.day));
            return ResponseTemplate::new(500);
        };
        self.visitors[who].reads += usize::from(self.is_read(path));
        match self.visitors[who].answer {
            Answer::Good | Answer::Cut => ok(self.portfolio(who, path)),
            Answer::Down => ResponseTemplate::new(503).set_body_json(
                json!({"detail": "UPSTREAM_UNAVAILABLE", "error": "UPSTREAM_UNAVAILABLE"}),
            ),
            Answer::RenewedThenFailed => ok(
                json!({"sessionState": self.issue(who), "collectionError": "PORTFOLIO_INCOMPLETE"}),
            ),
            Answer::Expired | Answer::Refused if self.family == Family::Consent => {
                ok(json!({"status": "REVOKED", "accounts": []}))
            }
            Answer::Expired | Answer::Refused => ResponseTemplate::new(401).set_body_json(refused),
        }
    }

    /// One account, worth 100 on the first day and one more each day.
    fn portfolio(&mut self, who: usize, path: &str) -> Value {
        let worth = n(&worth(self.day).to_string());
        let id = format!("{}-account", NAMES[who]);
        match self.family {
            Family::Consent if self.is_read(path) => {
                let uid = format!("{}-account", self.visitors[who].access);
                json!({"status": "AUTHORIZED", "accounts": [uid], "aspsp": {"name": "Banque Test"},
                    "access": {"valid_until": self.deadline}})
            }
            Family::Consent if path.ends_with("/details") => {
                json!({"details": "Passbook", "cash_account_type": "SVGS", "currency": "EUR",
                    "identification_hash": id})
            }
            Family::Consent if path.ends_with("/balances") => {
                json!({"balances": [{"name": "Passbook", "balance_type": "CLBD",
                    "balance_amount": {"amount": worth.to_string(), "currency": "EUR"}}]})
            }
            Family::Consent => json!({"transactions": []}),
            Family::Token => json!([]),
            Family::Renewed => {
                json!({"brand": "bnp", "sessionState": self.issue(who), "accounts": [{
                    "externalId": id, "kind": "LIVRET_A", "name": "Livret A", "currency": "EUR",
                    "balance": worth, "transactions": [], "positions": [], "snapshotComplete": true}]})
            }
            Family::SavedLogin => {
                json!({"life": [], "realEstate": {"contractCode": id, "propertyRightType": "FULL",
                    "currency": "EUR", "totalValuationEur": worth, "valuationDate": "2026-01-10",
                    "snapshotComplete": true, "holdings": [{"fundCode": "XL", "label": "CORUM XL",
                        "quantity": n("1"), "withdrawalPrice": worth, "subscriptionPrice": worth,
                        "displayedValueEur": worth, "valuationDate": "2026-01-10"}]}})
            }
            Family::DesktopWindow => {
                json!({"sessionState": self.issue(who), "accounts": [{"externalId": id,
                    "name": "Revolut EUR", "type": "CHECKING", "balance": worth, "currency": "EUR",
                    "transactions": []}]})
            }
            Family::Stored => {
                json!([{"externalId": id, "name": "PEG", "planKind": "PEG", "employer": "ACME",
                    "balanceEur": worth, "snapshotComplete": true, "positions": [{
                        "isin": "FR0010000001", "fundCode": "C1", "label": "Fund", "quantity": n("1"),
                        "unitValue": worth, "valueEur": worth, "pnlEur": null}]}])
            }
        }
    }
}

fn worth(day: u32) -> u32 {
    100 + day
}

#[derive(Clone)]
struct Bank {
    script: Arc<Mutex<Script>>,
    /// A slow read reached the bank.
    reading: Arc<Notify>,
}

impl Bank {
    fn script(&self) -> MutexGuard<'_, Script> {
        self.script.lock().unwrap()
    }

    fn cuts(&self, request: &Request) -> bool {
        let mut script = self.script();
        let Some(who) = script.visitor(request) else {
            return false;
        };
        let cut = script.visitors[who].answer == Answer::Cut;
        script.visitors[who].reads += usize::from(cut);
        cut
    }
}

impl Respond for Bank {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut script = self.script();
        let who = script.visitor(request);
        let answer = script.answer(request);
        if who.is_some_and(|who| script.visitors[who].slow) {
            self.reading.notify_one();
            return answer.set_delay(Duration::from_millis(500));
        }
        answer
    }
}

/// How the report counts a day.
#[derive(Clone, Copy, PartialEq)]
enum Counted {
    Synced,
    Failed,
    Refused,
    Stopped,
}

struct Simulation {
    family: Family,
    app: TestApp,
    bank: Bank,
    ids: [i64; 2],
    /// Enable Banking: the consent of each member.
    consents: [i64; 2],
    /// What the report must say of each connection of each member, oldest first.
    lives: [Vec<BTreeMap<u32, Counted>>; 2],
    worth: [u32; 2],
    _server: MockServer,
}

impl Simulation {
    async fn start(family: Family) -> Self {
        let server = MockServer::start().await;
        let url = match family {
            Family::Consent => "ENABLEBANKING_BASE_URL",
            Family::Token => "WISE_API_URL",
            Family::Renewed => "BNP_AUTH_URL",
            Family::SavedLogin => "CORUM_AUTH_URL",
            Family::DesktopWindow => "REVOLUT_AUTH_URL",
            Family::Stored => "AMUNDI_AUTH_URL",
        };
        let mut app = TestApp::builder().with_admin().env(url, server.uri());
        if family == Family::Consent {
            app = app
                .env("ENABLEBANKING_APPLICATION_ID", APP_ID)
                .env("ENABLEBANKING_PRIVATE_KEY", keys().private_pem.clone())
                .env(
                    "ENABLEBANKING_PRIVATE_KEY_PATH",
                    "/nonexistent/picsou/eb.pem",
                )
                .env(
                    "ENABLEBANKING_REDIRECT_URI",
                    "https://picsou.test/sync/callback",
                );
        }
        if family == Family::DesktopWindow {
            app = app.env("PICSOU_DESKTOP", "true");
        }
        let app = app.spawn().await;
        let mut ids = [0; 2];
        for (who, name) in NAMES.into_iter().enumerate() {
            ids[who] = app.create_member(name, "password-1234").await.1;
        }
        let deadline = app.state.clock.now() + chrono::Days::new(170);
        let bank = Bank {
            script: Arc::new(Mutex::new(Script {
                family,
                day: 0,
                deadline: deadline.to_rfc3339(),
                visitors: ids
                    .iter()
                    .map(|id| Visitor {
                        access: format!("\"memberId\":\"{id}\""),
                        answer: Answer::Good,
                        reads: 0,
                        slow: false,
                    })
                    .collect(),
                issued: 0,
                signing_in: ALICE,
                strangers: Vec::new(),
            })),
            reading: Arc::new(Notify::new()),
        };
        let cuts = bank.clone();
        Mock::given(move |request: &Request| cuts.cuts(request))
            .respond_with_err(|_: &Request| std::io::Error::other("the network dropped"))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(bank.clone())
            .mount(&server)
            .await;
        // A job seen for the first time only takes note of the time.
        continuity::heartbeat(&app.state).await.unwrap();
        app.state.jobs.catch_up.tick(Some(&app.state)).await;
        Self {
            family,
            app,
            bank,
            ids,
            consents: [0; 2],
            lives: [Vec::new(), Vec::new()],
            worth: [0; 2],
            _server: server,
        }
    }

    async fn client(&self, who: usize) -> Client {
        self.app.login(NAMES[who], "password-1234").await
    }

    async fn post(&self, client: &Client, path: &str, body: Value) {
        let done = client.post(path).json(&body).send().await;
        assert!(
            (200..300).contains(&done.status.as_u16()),
            "{path}: {}",
            done.text()
        );
        self.app.state.connectors.jobs.wait_idle().await;
    }

    /// The member signs in as the interface does, which runs a first import.
    async fn sign_in(&mut self, who: usize) {
        let client = self.client(who).await;
        {
            let mut script = self.bank.script();
            script.signing_in = who;
            script.visitors[who].answer = Answer::Good;
        }
        match self.family {
            Family::Consent if self.consents[who] == 0 => {
                let session = self.bank.script().issue(who);
                let linked = RequisitionStatus::Linked;
                let institution = "Bank::FR::personal";
                self.consents[who] = requisition(
                    &self.app,
                    self.ids[who],
                    &session,
                    institution,
                    linked,
                    None,
                )
                .await;
                let path = format!("/api/sync/{}/retry", self.consents[who]);
                self.post(&client, &path, json!({})).await;
            }
            Family::Consent => {
                let path = format!("/api/sync/{}/reconnect", self.consents[who]);
                self.post(&client, &path, json!({})).await;
                let state = status_of(&self.app, self.consents[who]).await.1;
                let back = json!({"state": state, "code": "from-the-bank"});
                self.post(&client, "/api/sync/complete", back).await;
            }
            Family::Token => {
                let token = self.bank.script().issue(who);
                self.post(&client, "/api/wise/connect", json!({"token": token}))
                    .await;
            }
            Family::Renewed => {
                let customer = json!({"customerId": "1234567890", "brand": "bnp"});
                self.post(&client, "/api/bnp/auth/initiate", customer).await;
                let keys = json!({"processId": "p-1", "positions": [0, 1, 2, 3, 4, 5]});
                self.post(&client, "/api/bnp/auth/keypad", keys).await;
                let code = json!({"processId": "p-1", "code": "123456"});
                self.post(&client, "/api/bnp/auth/complete", code).await;
            }
            Family::SavedLogin => {
                let login = json!({"login": NAMES[who], "password": "secret", "remember": true});
                self.post(&client, "/api/corum/auth", login).await;
            }
            Family::DesktopWindow => {
                let start = "/api/revolut/webview/start?rememberSession=true";
                self.post(&client, start, json!({})).await;
                let status = client.get("/api/revolut/webview/status/p-1");
                assert_eq!(status.send().await.json()["session"]["sessionSaved"], true);
                self.app.state.connectors.jobs.wait_idle().await;
                let account = format!("{}-account", NAMES[who]);
                let picked = json!({"selectedExternalIds": [account], "voluntary": true});
                self.post(&client, "/api/revolut/sync/confirm", picked)
                    .await;
            }
            Family::Stored => {
                self.post(
                    &client,
                    "/api/amundi/auth/complete",
                    json!({"processId": "p-1"}),
                )
                .await;
            }
        }
        let day = self.bank.script().day;
        self.lives[who].push(BTreeMap::from([(day, Counted::Synced)]));
        self.worth[who] = worth(day);
    }

    fn next_day(&self) -> u32 {
        self.app.clock.advance(DAY);
        let mut script = self.bank.script();
        script.day += 1;
        script.day
    }

    async fn daily_job(state: &AppState) {
        continuity::heartbeat(state).await.unwrap();
        // The second tick finds nothing left to do.
        for _ in 0..2 {
            state.jobs.catch_up.tick(Some(state)).await;
            state.connectors.jobs.wait_idle().await;
        }
    }

    /// One day of the daily job, on `state`, with what the bank answers each member.
    async fn run(&mut self, state: &AppState, answers: [Answer; 2]) {
        let day = {
            let mut script = self.bank.script();
            for (visitor, answer) in script.visitors.iter_mut().zip(answers) {
                visitor.answer = answer;
                visitor.reads = 0;
            }
            script.day
        };
        Self::daily_job(state).await;
        for (who, answer) in answers.into_iter().enumerate() {
            let reads = self.bank.script().visitors[who].reads;
            let life = self.lives[who].last_mut().unwrap();
            let over = life.values().any(|counted| *counted == Counted::Refused);
            let (expected, counted) = match answer {
                Answer::Good => (1..=1, Counted::Synced),
                // A first read lost on the way is asked again once.
                Answer::Down | Answer::Cut => (1..=2, Counted::Failed),
                Answer::RenewedThenFailed => (1..=1, Counted::Failed),
                Answer::Expired => (2..=2, Counted::Synced),
                Answer::Refused => (1..=1, Counted::Refused),
            };
            let expected = if over { 0..=0 } else { expected };
            assert!(
                expected.contains(&reads),
                "day {day}: {} was read {reads} times for {answer:?}",
                NAMES[who]
            );
            if !over {
                life.insert(day, counted);
            }
            if counted == Counted::Synced {
                self.worth[who] = worth(day);
            }
        }
        let script = self.bank.script();
        assert!(script.strangers.is_empty(), "{:?}", script.strangers);
    }

    /// The report agrees with what happened, and each account holds its last good value.
    async fn check(&self) {
        for who in [ALICE, ROBIN] {
            let (day, name) = (self.bank.script().day, NAMES[who]);
            let banks = self.report(who).await;
            let reported: Vec<Value> = banks
                .iter()
                .flat_map(|bank| bank["connections"].as_array().unwrap())
                .map(|life| life["days"].clone())
                .collect();
            let count = |life: &BTreeMap<u32, Counted>, wanted| {
                life.values().filter(|counted| **counted == wanted).count()
            };
            let expected: Vec<Value> = self.lives[who]
                .iter()
                .rev()
                .map(|life| {
                    json!({"synced": count(life, Counted::Synced), "failed": count(life, Counted::Failed),
                        "refused": count(life, Counted::Refused), "stopped": count(life, Counted::Stopped),
                        "idle": 0})
                })
                .collect();
            assert_eq!(reported, expected, "day {day}, {name}");
            let interruptions: u64 = banks
                .iter()
                .map(|bank| bank["interruptions"].as_u64().unwrap())
                .sum();
            let refusals: usize = self.lives[who]
                .iter()
                .map(|life| count(life, Counted::Refused))
                .sum();
            assert_eq!(interruptions, refusals as u64, "day {day}, {name}");
            self.check_worth(who).await;
        }
    }

    async fn report(&self, who: usize) -> Vec<Value> {
        let client = self.client(who).await;
        let report = client.get("/api/sync/continuity").send().await.json();
        report.as_array().unwrap().clone()
    }

    async fn check_worth(&self, who: usize) {
        let held: Vec<Decimal> =
            picsou::db::query_scalar("SELECT current_balance FROM account WHERE member_id = $1")
                .bind(self.ids[who])
                .fetch_all(&self.app.state.db)
                .await
                .unwrap();
        // The Wise answers list no jar.
        let expected: Vec<Decimal> = (self.family != Family::Token)
            .then(|| self.worth[who].into())
            .into_iter()
            .collect();
        assert_eq!(held, expected, "{}", NAMES[who]);
    }

    /// Robin disconnects while the bank is still answering the daily read.
    async fn disconnect_while_reading(&mut self) {
        self.next_day();
        let client = self.client(ROBIN).await;
        let reading = {
            let mut script = self.bank.script();
            script.visitors[ROBIN].slow = true;
            self.bank.reading.clone()
        };
        let state = self.app.state.clone();
        let daily = tokio::spawn(async move { Self::daily_job(&state).await });
        reading.notified().await;
        let path = match self.family {
            Family::Consent => format!("/api/sync/{}", self.consents[ROBIN]),
            Family::Token => "/api/wise/connection".to_owned(),
            Family::Renewed => "/api/bnp/session".to_owned(),
            Family::SavedLogin => "/api/corum/session".to_owned(),
            Family::DesktopWindow => "/api/revolut/session".to_owned(),
            Family::Stored => "/api/amundi/session".to_owned(),
        };
        let gone = client.delete(&path).send().await;
        assert!(
            (200..300).contains(&gone.status.as_u16()),
            "{}",
            gone.text()
        );
        daily.await.unwrap();
        self.check_worth(ROBIN).await;

        self.next_day();
        self.bank.script().visitors[ROBIN].reads = 0;
        Self::daily_job(&self.app.state).await;
        assert_eq!(
            self.bank.script().visitors[ROBIN].reads,
            0,
            "the late answer brought the connection back"
        );
        let banks = self.report(ROBIN).await;
        assert_eq!(banks[0]["connections"][0]["endedBy"], "removed");
        assert_eq!(banks[0]["interruptions"], 0);
    }
}

async fn ninety_days(family: Family) {
    use Answer::*;

    let mut bank = Simulation::start(family).await;
    bank.sign_in(ALICE).await;
    bank.sign_in(ROBIN).await;
    for _ in 1..=90 {
        let day = bank.next_day();
        // The computer sleeps for three days. The next one runs a single sync.
        if (20..=22).contains(&day) {
            for lives in &mut bank.lives {
                lives.last_mut().unwrap().insert(day, Counted::Stopped);
            }
            continue;
        }
        let answers = match day {
            5 => [Down, Down],
            8 => [Cut, Cut],
            12 if matches!(family, Family::Renewed | Family::DesktopWindow) => {
                [RenewedThenFailed, Good]
            }
            45 if family == Family::SavedLogin => [Expired, Good],
            60..=65 => [Refused, Good],
            _ => [Good, Good],
        };
        // A restart keeps nothing but the database.
        let state = match day {
            40 => bank.app.other_instance(),
            _ => bank.app.state.clone(),
        };
        bank.run(&state, answers).await;
        if day == 65 {
            bank.sign_in(ALICE).await;
        }
        if matches!(day, 7 | 30 | 90) {
            bank.check().await;
        }
    }
    bank.disconnect_while_reading().await;
}

#[tokio::test]
async fn a_consent_lasts_until_the_bank_ends_it() {
    ninety_days(Family::Consent).await;
}

#[tokio::test]
async fn a_token_lasts_until_it_is_refused() {
    ninety_days(Family::Token).await;
}

#[tokio::test]
async fn a_renewed_session_is_followed_from_read_to_read() {
    ninety_days(Family::Renewed).await;
}

#[tokio::test]
async fn a_saved_login_reopens_an_expired_session_unattended() {
    ninety_days(Family::SavedLogin).await;
}

#[tokio::test]
async fn a_browser_profile_is_read_without_signing_in() {
    ninety_days(Family::DesktopWindow).await;
}

#[tokio::test]
async fn a_stored_session_is_read_as_it_is() {
    ninety_days(Family::Stored).await;
}
