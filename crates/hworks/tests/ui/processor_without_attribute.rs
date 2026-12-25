use hworks::prelude::*;

pub struct Audit;

impl<E: Endpoint> PostProcessor<E> for Audit {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        Ok(())
    }
}

fn main() {}
