use hworks::prelude::*;

// A request about one account.
pub trait AboutUser {
    fn user_id(&self) -> i32;
}

#[processor]
pub struct SelfOrAdmin;

impl<E: Endpoint> PreProcessor<E> for SelfOrAdmin
where
    E::Request: AboutUser,
{
    async fn run(&self, ctx: &mut PreContext<'_, E>) -> Result<()> {
        let id = ctx.request.user_id().to_string();
        match ctx.principal() {
            Some(caller) if caller.has_role("admin") || caller.id() == id => Ok(()),
            _ => Err(ApiError::forbidden()),
        }
    }
}
