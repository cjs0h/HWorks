use std::any::{TypeId, type_name};

use futures_util::future::join_all;
use futures_util::stream::{self, StreamExt};

use super::{Job, JobId, Jobs, json_error, lock};
use crate::bus::Command;
use crate::services::Tasks;
use crate::testing::TestApp;

// More due jobs than a test queues, and few enough for any store.
const EVERY: usize = 100_000;

// With owned arguments, so that the future of `run_jobs` can be spawned.
async fn run_one(jobs: Jobs, queue: &'static str, job: Job, tasks: Tasks) {
    let answered = "the job store answers";
    // As a worker does: a claim that ended with nothing stored is a failed try.
    if let Some(owner) = job.owner.clone() {
        return jobs.lapsed(&job, &owner, &tasks).await.expect(answered);
    }
    let started = jobs.start(queue, job, &tasks).await;
    if let Some(run) = started.expect(answered) {
        let _ = run.await;
    }
}

impl TestApp {
    pub fn jobs(&self) -> Jobs {
        self.services().get().expect("every application has jobs")
    }

    // The commands of type `C` queued so far, in order. One queued in a transaction counts once
    // that has committed.
    pub async fn queued<C: Command>(&self) -> Vec<C> {
        let jobs = self.jobs();
        let queued = jobs.core.queued.as_ref().expect("a TestApp keeps records");
        let of_type: Vec<(Option<JobId>, String)> = lock(queued)
            .iter()
            .filter(|queued| queued.command == TypeId::of::<C>())
            .map(|queued| (queued.in_transaction, queued.payload.clone()))
            .collect();
        let mut commands = Vec::new();
        for (in_transaction, payload) in of_type {
            if let Some(id) = in_transaction {
                let job = jobs.core.store.get(id).await;
                if job.expect("the job store answers").is_none() {
                    continue;
                }
            }
            let command = serde_json::from_str(&payload).unwrap_or_else(|error| {
                let (name, why) = (type_name::<C>(), json_error(&error));
                panic!("a `{name}` cannot be read back: {why}")
            });
            commands.push(command);
        }
        commands
    }

    // Runs every job that is due now, and returns when those have finished. A job that is queued,
    // or queued again, during the call waits for the next one; here a failed job is due again at
    // once.
    pub async fn run_jobs(&self) {
        let jobs = self.jobs();
        let tasks = self.running.tasks();
        let answered = "the job store answers";
        jobs.expire().await.expect(answered);
        let mut queues = Vec::new();
        for name in jobs.bus.sendable() {
            let due = jobs.core.store.due(name, EVERY).await;
            queues.push((name, due.expect(answered)));
        }
        let queues = queues.into_iter().map(|(name, due)| {
            let limit = jobs.core.concurrency(name);
            let runs = due
                .into_iter()
                .map(|job| run_one(jobs.clone(), name, job, tasks.clone()));
            stream::iter(runs)
                .buffer_unordered(limit)
                .collect::<Vec<()>>()
        });
        join_all(queues).await;
    }
}
