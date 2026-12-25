use hworks::prelude::*;

#[command(stream = u32)]
struct Numbers;

fn queue(jobs: Jobs) {
    drop(jobs.enqueue(Numbers));
}

fn main() {}
