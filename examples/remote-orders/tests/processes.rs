// The two services as two processes.
#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use example_orders::features::orders::list::ListOrders;
use hworks::StatusCode;
use hworks::prelude::*;
use hworks::sea_orm::Database;
use hworks::serde_json::{Value, json};
use reqwest::Client;

const KEY: &str = "a-test-key-that-is-32-bytes-long!!";
const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const PATIENCE: Duration = Duration::from_secs(20);

// A folder of its own for the two databases, removed afterwards.
struct Folder(PathBuf);

impl Folder {
    fn new(databases: &str) -> Self {
        let name = format!("remote-orders-{databases}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// A running service, killed when dropped.
struct Service {
    process: Child,
    url: String,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

// Starts a service on a port of its own choosing, which it says when it is ready.
fn start(program: &str, folder: &Path, envs: &[(&str, &str)]) -> Service {
    let mut process = Command::new(program)
        .current_dir(folder)
        .env_clear()
        .env("ADDRESS", "127.0.0.1:0")
        .env("REMOTE_KEY", KEY)
        .envs(envs.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = BufReader::new(process.stderr.take().unwrap());
    let (ready, address) = mpsc::channel();
    // Reads to the end, or a full pipe would stop the service. Shown if the test fails.
    std::thread::spawn(move || {
        for line in log.lines().map_while(Result::ok) {
            eprintln!("{line}");
            if let Some((_, address)) = line.split_once("listening on ") {
                let _ = ready.send(address.to_owned());
            }
        }
    });
    let mut service = Service {
        process,
        url: String::new(),
    };
    let address = address.recv_timeout(PATIENCE).expect("it did not start");
    service.url = format!("http://{address}");
    service
}

async fn place(client: &Client, service: &Service, product: &str) -> (StatusCode, Value) {
    send(client.post(format!("{}/orders", service.url)), product).await
}

async fn send(request: reqwest::RequestBuilder, product: &str) -> (StatusCode, Value) {
    let order = json!({"product": product, "quantity": 1});
    let response = request
        .header("content-type", "application/json")
        .body(order.to_string())
        .timeout(PATIENCE)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (status, hworks::serde_json::from_str(&body).unwrap())
}

// The orders the shop has confirmations of, and how often each arrived, once it has `id`.
async fn confirmation_of(client: &Client, shop: &Service, id: i64) -> i64 {
    let started = Instant::now();
    loop {
        let body = get(client.get(format!("{}/confirmations", shop.url))).await;
        let list = body["confirmations"].as_array().unwrap();
        if let Some(one) = list.iter().find(|one| one["order_id"] == id) {
            return one["deliveries"].as_i64().unwrap();
        }
        assert!(started.elapsed() < PATIENCE, "no confirmation came: {body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn get(request: reqwest::RequestBuilder) -> Value {
    let response = request.timeout(PATIENCE).send().await.unwrap();
    hworks::serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

fn staff() -> Principal {
    Principal::new("s1").role("staff")
}

fn staff_token() -> String {
    let lifetime = Duration::from_secs(60);
    Jwt::hs256(SECRET).issue(&staff(), lifetime).unwrap()
}

// Read with no process running: a `TestApp` runs no job of its own accord.
async fn announced(orders_database: &str, id: i64) -> bool {
    let app = example_orders::app()
        .discover_in(["example-orders"])
        .database(orders_database)
        .jwt(Jwt::hs256(SECRET))
        .remote_server(example_orders::remote(KEY));
    let app = TestApp::new(app).await;
    let list = app.as_user(staff()).call::<ListOrders>(()).await.body();
    let order = list.orders.iter().find(|one| i64::from(one.order_id) == id);
    order.expect("the order was committed").announced
}

// Waits for the orders service to say that it has announced the order.
async fn until_announced(client: &Client, orders: &Service, id: i64) {
    let started = Instant::now();
    loop {
        let request = client.get(format!("{}/orders", orders.url));
        let body = get(request.bearer_auth(staff_token())).await;
        let list = body["orders"].as_array().unwrap();
        if list
            .iter()
            .any(|o| o["order_id"] == id && o["announced"] == true)
        {
            return;
        }
        assert!(started.elapsed() < PATIENCE, "the job did not run: {body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// The databases are the services' own defaults when `None`.
async fn scenario(databases: Option<(String, String)>) {
    let folder = Folder::new(databases.as_ref().map_or("sqlite", |_| "postgres"));
    let (shop_database, orders_database) = match &databases {
        Some((shop, orders)) => (Some(shop.as_str()), orders.clone()),
        None => {
            let file = folder.0.join("orders.db");
            (None, format!("sqlite:{}?mode=rwc", file.display()))
        }
    };
    let start_orders = || {
        let mut envs = vec![("JWT_SECRET", SECRET)];
        if databases.is_some() {
            envs.push(("ORDERS_DATABASE_URL", &orders_database));
        }
        start(env!("CARGO_BIN_EXE_orders-process"), &folder.0, &envs)
    };
    let start_shop = |orders: &Service| {
        let mut envs = vec![("ORDERS_URL", orders.url.as_str())];
        if let Some(database) = shop_database {
            envs.push(("SHOP_DATABASE_URL", database));
        }
        start(env!("CARGO_BIN_EXE_shop-process"), &folder.0, &envs)
    };
    let client = Client::builder().no_proxy().build().unwrap();

    // A command is sent and answered, with its result and with its refusal.
    let mut orders = start_orders();
    let shop = start_shop(&orders);
    let (status, first) = place(&client, &shop, "kettle").await;
    assert_eq!(status, 201, "{first}");
    assert_eq!(first["total_cents"], 2500);
    let (status, refusal) = place(&client, &shop, "anvil").await;
    assert_eq!(status, 409, "{refusal}");
    assert_eq!(refusal["detail"], "only 0 of `anvil` left");
    let first = first["order_id"].as_i64().unwrap();
    assert_eq!(confirmation_of(&client, &shop, first).await, 1);
    drop(shop);

    // The orders service dies between the commit of an order and the run of its job. A look
    // of the job queue can fall in between, so the order is placed again when it did.
    let mut attempts = 0;
    let crashed = loop {
        let request = client
            .post(format!("{}/orders", orders.url))
            .bearer_auth(staff_token());
        let (status, order) = send(request, "kettle").await;
        drop(orders);
        assert_eq!(status, 201, "{order}");
        let id = order["order_id"].as_i64().unwrap();
        if !announced(&orders_database, id).await {
            break id;
        }
        attempts += 1;
        assert!(attempts < 5, "the job always ran before the crash");
        orders = start_orders();
    };

    // The job runs after the restart, and publishes while the shop is still away.
    let orders = start_orders();
    until_announced(&client, &orders, crashed).await;

    let shop = start_shop(&orders);
    assert_eq!(confirmation_of(&client, &shop, crashed).await, 1);
    assert_eq!(confirmation_of(&client, &shop, first).await, 1);
}

#[tokio::test]
async fn two_processes_on_sqlite_with_no_setup() {
    scenario(None).await;
}

#[tokio::test]
#[ignore = "needs HWORKS_TEST_POSTGRES_URL"]
async fn two_processes_on_postgres() {
    let server = std::env::var("HWORKS_TEST_POSTGRES_URL")
        .expect("set HWORKS_TEST_POSTGRES_URL to the URL of the test server");
    let admin = Database::connect(&server).await.unwrap();
    let (base, _) = server.rsplit_once('/').unwrap();
    let names = ["shop", "orders"].map(|app| format!("example_{app}_{}", std::process::id()));
    for name in &names {
        let create = format!("CREATE DATABASE {name}");
        admin.execute_unprepared(&create).await.unwrap();
    }
    let [shop, orders] = names.clone().map(|name| format!("{base}/{name}"));

    // Apart, so that the databases are dropped also when it fails.
    let outcome = tokio::spawn(scenario(Some((shop, orders)))).await;

    for name in &names {
        let drop = format!("DROP DATABASE {name} WITH (FORCE)");
        admin.execute_unprepared(&drop).await.unwrap();
    }
    outcome.unwrap();
}
