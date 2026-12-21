//! Threads of the layer's own for what the console's audio coprocessors do
//! for the title: Opus packets (`super::apu`) and reverb blocks
//! (`super::dsp`).
//!
//! Both were computed where the title queued them, on its mixer's thread,
//! which has a block to fill every 5 to 10 ms: heavy Opus/reverb bursts
//! cause late mixes heard as stutter. The title polls for the results of
//! both, so they may come later, as from the console's hardware.
//!
//! A stream's work always goes to the same thread, in the order queued.
//!
//! After VODKA by skuza and its contributors (github.com/skuza-oss/vodka,
//! GPL-3.0), its `apu/workers.rs`: larpcity/larp #3858.

use std::sync::mpsc::{Sender, channel};

/// The threads of one kind of work.
pub(super) struct Workers<J>(Vec<Sender<J>>);

impl<J: Send + 'static> Workers<J> {
    /// `count` threads named after `name`, each running `run` on its jobs.
    /// (One the host refuses is left out; with none, [`Workers::send`]
    /// gives every job back.)
    pub(super) fn new(name: &'static str, count: usize, run: fn(J)) -> Workers<J> {
        let threads: Vec<Sender<J>> = (0..count)
            .filter_map(|i| {
                let (send, jobs) = channel::<J>();
                std::thread::Builder::new()
                    .name(format!("larp-{name}-{i}"))
                    .spawn(move || {
                        super::placement::audio_helper();
                        while let Ok(job) = jobs.recv() {
                            run(job);
                        }
                    })
                    .inspect_err(|e| {
                        tracing::warn!(error = %e, name, "audio: a helper thread could not be started")
                    })
                    .ok()
                    .map(|_| send)
            })
            .collect();
        tracing::info!(
            name,
            threads = threads.len(),
            "audio: computed on threads of its own, off the title's mixer"
        );
        Workers(threads)
    }

    /// Queues `job` of `stream`; back if no thread takes it, for the caller
    /// to run itself.
    pub(super) fn send(&self, stream: usize, job: J) -> Result<(), J> {
        match self.0.len() {
            0 => Err(job),
            n => self.0[stream % n].send(job).map_err(|e| e.0),
        }
    }
}

/// The threads for Opus packets and for reverb blocks on this PC.
pub(super) fn counts() -> (usize, usize) {
    counts_of(std::thread::available_parallelism().map_or(4, |n| n.get()))
}

fn counts_of(processors: usize) -> (usize, usize) {
    ((processors / 4).clamp(1, 4), (processors / 16).clamp(1, 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_threads_follow_the_processors() {
        assert_eq!(
            [2, 8, 16, 24, 32].map(counts_of),
            [(1, 1), (2, 1), (4, 1), (4, 1), (4, 2)]
        );
    }

    #[test]
    fn with_no_thread_the_job_comes_back() {
        assert_eq!(Workers::<u32>::new("none", 0, |_| ()).send(3, 7), Err(7));
    }
}
