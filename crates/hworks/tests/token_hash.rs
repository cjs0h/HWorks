#![forbid(unsafe_code)]
// A sign-in of one's own that finds a session by the hash of its token, on every database.
#![cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use hworks::http::Method;
use hworks::http::header::AUTHORIZATION;
use hworks::prelude::*;
use hworks::{Authenticator, RandomToken, RequestHead, SignInScheme, TokenHash};

#[allow(unused)] // only some of it
mod databases;
use databases::on_every_database;

pub mod session {
    use hworks::TokenHash;
    use hworks::sea_orm;
    use hworks::sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "session")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        #[sea_orm(unique)]
        pub token_hash: TokenHash,
        pub previous: Option<TokenHash>,
        pub caller: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

struct Sessions {
    db: Db,
}

impl Authenticator for Sessions {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Bearer
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key(AUTHORIZATION)
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let sent = head.headers.get(AUTHORIZATION).map(|sent| sent.as_bytes());
        let Some(token) = sent.and_then(|sent| sent.strip_prefix(b"Bearer ")) else {
            return Ok(None);
        };
        let found = session::Entity::find()
            .filter(session::Column::TokenHash.eq(TokenHash::of(token)))
            .one(&self.db)
            .await?;
        Ok(found.map(|session| Principal::new(session.caller)))
    }
}

#[request]
pub struct WhoAmIRequest {
    #[claim("sub")]
    pub caller: String,
}

#[response]
pub struct Caller {
    pub name: String,
}

#[endpoint]
pub struct WhoAmI;

impl Endpoint for WhoAmI {
    type Request = WhoAmIRequest;
    type Response = Caller;

    fn configure(c: &mut Config<Self>) {
        c.get("/whoami");
    }

    async fn handle(&self, req: WhoAmIRequest) -> Result<Caller> {
        Ok(Caller { name: req.caller })
    }
}

async fn a_session_is_found_by_the_hash_of_its_token(url: String) {
    let db = hworks::sea_orm::Database::connect(&url).await.unwrap();
    let app = App::new()
        .without_discovery()
        .database(url)
        .sync_schema("token_hash::session")
        .endpoint::<WhoAmI>()
        .authenticator(Sessions { db: db.clone() });
    let app = TestApp::new(app).await;
    let session = |token: &RandomToken, caller: &str| session::ActiveModel {
        token_hash: Set(token.hash()),
        caller: Set(caller.to_owned()),
        ..Default::default()
    };
    let (ann, bob) = (RandomToken::new(), RandomToken::new());
    let row = session(&ann, "ann").insert(&db).await.unwrap();
    session(&bob, "bob").insert(&db).await.unwrap();

    assert_eq!(row.token_hash, ann.hash());
    assert_eq!(row.previous, None);
    for (token, caller) in [
        (ann.as_str(), Some("ann")),
        (bob.as_str(), Some("bob")),
        (RandomToken::new().as_str(), None),
        // The hash itself is of no use to whoever reads the table.
        (row.token_hash.as_str(), None),
        ("", None),
    ] {
        let sent = app
            .request(Method::GET, "/whoami")
            .header(AUTHORIZATION, format!("Bearer {token}"));
        let res = sent.send().await;
        assert_eq!(res.status(), if caller.is_some() { 200 } else { 401 });
        if let Some(caller) = caller {
            assert!(res.text().contains(caller), "{}", res.text());
        }
    }
    // One token is one session.
    assert!(session(&ann, "eve").insert(&db).await.is_err());
}
on_every_database!(a_session_is_found_by_the_hash_of_its_token);
