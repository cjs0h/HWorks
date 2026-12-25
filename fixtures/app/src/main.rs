#![forbid(unsafe_code)]

use fixture_alpha as _;
use fixture_beta as _;
use hworks::prelude::*;

#[endpoint]
struct Health;

impl Endpoint for Health {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/health").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn app() -> App {
    App::new().jwt(Jwt::hs256(
        Env("FIXTURE_JWT_SECRET").or("a-secret-only-for-the-fixture-application"),
    ))
}

#[tokio::main]
async fn main() -> Result<(), hworks::StartupError> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("serve") => app().serve("127.0.0.1:0").await,
        _ => {
            let crates: Vec<String> = std::env::args().skip(2).collect();
            let app = if crates.is_empty() {
                app()
            } else {
                app().discover_in(crates)
            };
            let assembled = app.assemble();
            for endpoint in assembled.model().endpoints() {
                println!(
                    "{} {} {} {}",
                    endpoint.method, endpoint.path, endpoint.crate_name, endpoint.name
                );
            }
            Ok(())
        }
    }
}
