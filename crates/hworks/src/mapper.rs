pub trait ToEntity<R> {
    type Entity;

    fn to_entity(&self, request: R) -> Self::Entity;
}

pub trait FromEntity<T> {
    type Response;

    #[allow(clippy::wrong_self_convention)]
    fn from_entity(&self, entity: T) -> Self::Response;
}
