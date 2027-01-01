use crate::ChannelError;
use crate::proxy::channel::{Job, JobResult};
use crate::proxy::output::LogRow;
use jiff::Timestamp;
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::Sender;
use std::thread;

/// A job that ended, as its thread reports it.
pub(crate) struct JobDone {
    pub(crate) input_id: u64,
    pub(crate) ended_at: Timestamp,
    /// What came of it, or the payload it panicked with.
    pub(crate) result: Result<Result<JobResult, ChannelError>, Box<dyn Any + Send>>,
}

impl std::fmt::Debug for JobDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobDone")
            .field("input_id", &self.input_id)
            .field("ended_at", &self.ended_at)
            .finish_non_exhaustive()
    }
}

/// A finished input whose results can be logged.
pub(super) struct Finished {
    pub(super) input_id: u64,
    pub(super) channel: String,
    pub(super) ended_at: Timestamp,
    pub(super) result: JobResult,
}

struct Entry {
    input_id: u64,
    channel: String,
    done: Option<(Timestamp, JobResult)>,
}

/// The inputs whose jobs are running, and finished ones held until every earlier input of their
/// effect has finished, so that each effect's results are logged in input order.
#[derive(Default)]
pub(super) struct Running {
    /// The effect of each input still running.
    effects: HashMap<u64, String>,
    /// Each effect's inputs that aren't logged yet, oldest first.
    queues: HashMap<String, VecDeque<Entry>>,
    /// How many inputs each channel has running.
    channels: HashMap<String, usize>,
}

impl Running {
    /// Runs `job` on its own thread, which reports to `tx` when it ends.
    pub(super) fn start(
        &mut self,
        input_id: u64,
        effect: &str,
        channel: &str,
        job: Job,
        tx: Sender<LogRow>,
    ) -> Result<(), ChannelError> {
        thread::Builder::new()
            .name(format!("rngo-{channel}-{input_id}"))
            .spawn(move || {
                let result = panic::catch_unwind(AssertUnwindSafe(job));
                let _ = tx.send(LogRow::Job(JobDone {
                    input_id,
                    ended_at: Timestamp::now(),
                    result,
                }));
            })
            .map_err(|source| ChannelError::spawn(channel, source))?;

        self.effects.insert(input_id, effect.to_string());
        self.queues
            .entry(effect.to_string())
            .or_default()
            .push_back(Entry {
                input_id,
                channel: channel.to_string(),
                done: None,
            });
        *self.channels.entry(channel.to_string()).or_default() += 1;
        Ok(())
    }

    /// Notes that input `input_id` finished, and returns the results that can now be logged.
    pub(super) fn finish(
        &mut self,
        input_id: u64,
        ended_at: Timestamp,
        result: JobResult,
    ) -> Vec<Finished> {
        let mut ready = vec![];
        let Some(effect) = self.effects.remove(&input_id) else {
            return ready;
        };
        let Some(queue) = self.queues.get_mut(&effect) else {
            return ready;
        };
        if let Some(entry) = queue.iter_mut().find(|entry| entry.input_id == input_id) {
            entry.done = Some((ended_at, result));
            if let Some(count) = self.channels.get_mut(&entry.channel) {
                *count -= 1;
            }
        }
        while let Some(entry) = queue.pop_front() {
            let Some((ended_at, result)) = entry.done else {
                queue.push_front(entry);
                break;
            };
            ready.push(Finished {
                input_id: entry.input_id,
                channel: entry.channel,
                ended_at,
                result,
            });
        }
        if queue.is_empty() {
            self.queues.remove(&effect);
        }
        ready
    }

    pub(super) fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    pub(super) fn has_input(&self, input_id: u64) -> bool {
        self.effects.contains_key(&input_id)
    }

    /// Whether any input of `effect` is running.
    pub(super) fn has_effect(&self, effect: &str) -> bool {
        self.queues.contains_key(effect)
    }

    /// How many of `channel`'s inputs are running.
    pub(super) fn on_channel(&self, channel: &str) -> usize {
        self.channels.get(channel).copied().unwrap_or(0)
    }
}
