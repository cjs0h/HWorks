use std::pin::pin;
use std::time::{Duration, Instant};

use argon2::password_hash::PasswordHasher;
use argon2::{Algorithm, Argon2, Params, Version};
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use tokio::time::sleep;

use super::passwords::every_slot;
use super::{PasswordHash, UserEntity, Users};
use crate::app::App;
use crate::database::Db;
use crate::testing::TestApp;

mod user {
    use sea_orm::entity::prelude::*;

    use super::PasswordHash;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "user")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        #[sea_orm(unique)]
        pub email: String,
        pub password_hash: Option<PasswordHash>,
        pub role: String,
        pub disabled: bool,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

impl UserEntity for user::Entity {
    const EMAIL: user::Column = user::Column::Email;
    const PASSWORD_HASH: user::Column = user::Column::PasswordHash;
    const ROLE: user::Column = user::Column::Role;
    const DISABLED: user::Column = user::Column::Disabled;
}

async fn start() -> (TestApp, Users<user::Entity>) {
    let app = App::new()
        .without_discovery()
        .database("sqlite::memory:")
        .sync_schema("hworks::users::tests::user");
    let app = TestApp::new(app).await;
    let users = Users::<user::Entity>::from_services(app.services()).unwrap();
    (app, users)
}

async fn account(users: &Users<user::Entity>, email: &str) -> user::Model {
    let row = user::ActiveModel {
        email: ActiveValue::Set(email.to_owned()),
        role: ActiveValue::Set("user".to_owned()),
        ..Default::default()
    };
    users.create(row, "correct horse".to_owned()).await.unwrap()
}

// Signing in to an address that has no account, to one without a password or to one that is
// disabled takes the time a wrong password takes.
#[tokio::test]
async fn every_address_is_checked_like_one_with_a_wrong_password() {
    let (app, users) = start().await;
    account(&users, "ann@example.com").await;
    let off = account(&users, "off@example.com").await;
    users.disable(&off).await.unwrap();
    account(&users, "none@example.com").await;
    user::Entity::update_many()
        .col_expr(user::Column::PasswordHash, Expr::value(None::<String>))
        .filter(user::Column::Email.eq("none@example.com"))
        .exec(&app.service::<Db>())
        .await
        .unwrap();

    let slots = every_slot().await;
    for email in ["ann", "eve", "off", "none"].map(|name| format!("{name}@example.com")) {
        let mut verified = pin!(users.verify(&email, "a wrong password".to_owned()));
        tokio::select! {
            _ = &mut verified => panic!("{email} was answered without a password check"),
            () = sleep(Duration::from_millis(500)) => {}
        }
    }
    drop(slots);

    for email in ["eve", "off", "none"].map(|name| format!("{name}@example.com")) {
        let verified = users.verify(&email, "correct horse".to_owned()).await;
        assert!(verified.unwrap().is_none(), "{email}");
    }
}

// What an attacker can time: a wrong password for an imported hash of little cost, and the right
// one of a disabled account, are answered no sooner than an address that has no account.
#[tokio::test]
async fn a_hash_of_little_cost_gives_no_address_away() {
    let (app, users) = start().await;
    account(&users, "ann@example.com").await;
    let off = account(&users, "off@example.com").await;
    users.disable(&off).await.unwrap();
    let params = Params::new(1024, 1, 1, None).unwrap();
    let little = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(b"correct horse")
        .unwrap();
    let bcrypt = "$2b$04$abcdefghijklmnopqrstuujydOTSfIH/d5oUHpsygqV5X9xJLQc6e";
    for little in [little.to_string(), bcrypt.to_owned()] {
        user::Entity::update_many()
            .col_expr(
                user::Column::PasswordHash,
                Expr::value(PasswordHash::from_existing(little)),
            )
            .exec(&app.service::<Db>())
            .await
            .unwrap();
        no_address_is_answered_sooner(&users).await;
    }
}

async fn no_address_is_answered_sooner(users: &Users<user::Entity>) {
    let cases = [
        ("eve@example.com", "a wrong password"),
        ("ann@example.com", "a wrong password"),
        ("off@example.com", "correct horse"),
    ];
    let mut quickest = [Duration::MAX; 3];
    // In turns, so that other tests slow each of them alike.
    for _ in 0..3 {
        for ((email, password), quickest) in cases.iter().zip(&mut quickest) {
            let started = Instant::now();
            let found = users.verify(email, (*password).to_owned()).await.unwrap();
            assert!(found.is_none(), "{email}");
            *quickest = started.elapsed().min(*quickest);
        }
    }
    let [unknown, wrong, disabled] = quickest;
    assert!(
        wrong >= unknown / 2 && disabled >= unknown / 2,
        "{quickest:?}"
    );
}
