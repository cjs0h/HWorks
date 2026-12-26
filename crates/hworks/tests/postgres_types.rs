// The types of PostgreSQL that come with a feature of their own, in a request and an answer.

#![cfg(all(
    feature = "postgres",
    feature = "ipnetwork",
    feature = "mac_address",
    feature = "pgvector"
))]

use hworks::TestApp;
use hworks::http::Method;
use hworks::ipnetwork::IpNetwork;
use hworks::mac_address::MacAddress;
use hworks::prelude::*;
use hworks::sea_orm::entity::prelude::PgVector;
use hworks::serde_json::{Value, json};

#[dto]
struct Host {
    #[schemars(with = "String")]
    net: IpNetwork,
    #[schemars(with = "Option<String>")]
    mac: Option<MacAddress>,
    #[schemars(with = "Vec<f32>")]
    about: PgVector,
}

#[request]
struct AddHostRequest {
    #[validate(nested)]
    host: Host,
}

#[response]
struct Added {
    host: Host,
}

#[endpoint]
struct AddHost;

impl Endpoint for AddHost {
    type Request = AddHostRequest;
    type Response = Added;

    fn configure(c: &mut Config<Self>) {
        c.post("/hosts").allow_anonymous();
    }

    async fn handle(&self, req: AddHostRequest) -> Result<Added> {
        Ok(Added { host: req.host })
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<AddHost>()
        .openapi("Hosts", "1.0.0")
}

#[tokio::test]
async fn the_types_of_postgres_go_through_an_endpoint_as_json() {
    let app = TestApp::new(app()).await;
    let host = json!({
        "net": "10.1.0.0/16", "mac": "02:00:5E:10:00:01", "about": [0.5, -1.0, 2.0],
    });
    let sent = async |host: &Value| {
        let request = app.request(Method::POST, "/hosts");
        request.json(&json!({ "host": host })).send().await
    };

    let response = sent(&host).await;
    assert_eq!(response.status(), 200, "{}", response.text());
    assert_eq!(response.json(), json!({ "host": host }));

    for (field, wrong) in [
        ("net", json!("10.1.0.0/33")),
        ("mac", json!("02:00")),
        ("about", json!(["a"])),
    ] {
        let mut host = host.clone();
        host[field] = wrong;
        let response = sent(&host).await;
        assert_eq!(response.status(), 400, "{field}: {}", response.text());
    }
}
