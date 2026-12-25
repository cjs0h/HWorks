#![forbid(unsafe_code)]

use hworks::prelude::*;

#[derive(Clone)]
pub struct Prefix(&'static str);

pub struct Record {
    pub id: u32,
    pub name: String,
}

#[request]
pub struct NewUser {
    pub name: String,
}

#[response]
pub struct User {
    pub id: u32,
    pub name: String,
}

#[mapper]
pub struct Users {
    prefix: Prefix,
}

impl ToEntity<NewUser> for Users {
    type Entity = Record;

    fn to_entity(&self, request: NewUser) -> Record {
        Record {
            id: 1,
            name: format!("{}{}", self.prefix.0, request.name),
        }
    }
}

impl FromEntity<Record> for Users {
    type Response = User;

    fn from_entity(&self, record: Record) -> User {
        User {
            id: record.id,
            name: record.name,
        }
    }
}

impl FromEntity<(u32, &str)> for Users {
    type Response = User;

    fn from_entity(&self, (id, name): (u32, &str)) -> User {
        User {
            id,
            name: self.shout(name),
        }
    }
}

impl Users {
    fn shout(&self, name: &str) -> String {
        name.to_uppercase()
    }
}

#[endpoint]
pub struct Create {
    map: Users,
}

impl Endpoint for Create {
    type Request = NewUser;
    type Response = Created<Vec<User>>;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").allow_anonymous();
    }

    async fn handle(&self, req: NewUser) -> Result<Created<Vec<User>>> {
        let record = self.map.to_entity(req);
        Ok(Created(vec![
            self.map.from_entity(record),
            self.map.from_entity((2, "bo")),
        ]))
    }
}

#[tokio::test]
async fn a_mapper_is_built_from_services_and_maps_several_types() {
    let app = TestApp::new(App::new().service(Prefix("dr "))).await;
    let res = app.call::<Create>(NewUser { name: "ann".into() }).await;
    assert_eq!(res.status(), 201);
    let names: Vec<String> = res.body().into_iter().map(|u| u.name).collect();
    assert_eq!(names, ["dr ann", "BO"]);
}
