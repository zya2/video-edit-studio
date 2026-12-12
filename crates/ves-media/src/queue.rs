//! Sequential export queue (UI-independent).
//!
//! The engine is generic over the job runner so its ordering,
//! progress, failure and cancellation semantics are unit-testable
//! without ffmpeg; [`run_export_queue`] wires it to real MP4 exports.
//! Jobs run strictly one at a time, in order. A failed job does not
//! stop the queue (the next job still runs); cancelling stops the
//! current job and marks every remaining job cancelled without
//! starting it.

use crate::export::{export_mp4, ExportOptions, ExportReport};
use crate::tools::FfmpegTools;
use crate::MediaError;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ves_core::Project;

/// Lifecycle state of one queued job.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Pending,
    Running,
    Done,
    Failed(String),
    Cancelled,
}

/// Events emitted while the queue runs, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum QueueEvent {
    Started { index: usize },
    Progress { index: usize, fraction: f64 },
    Finished { index: usize, state: JobState },
}

/// Runs `jobs` sequentially through `runner`. The runner receives
/// the job and a progress callback (0.0..=1.0) and returns `Ok(())`
/// or an error message; returning the exact message
/// [`MediaError::Cancelled`]'s display text is not required —
/// cancellation is driven by the shared `cancel` flag: when it is
/// set, the current job is expected to abort (the export runner
/// does), and no further jobs start. Returns the final state of
/// every job, in order.
pub fn run_queue<T>(
    jobs: &[T],
    cancel: &AtomicBool,
    runner: &mut dyn FnMut(&T, &AtomicBool, &mut dyn FnMut(f64)) -> Result<(), String>,
    on_event: &mut dyn FnMut(QueueEvent),
) -> Vec<JobState> {
    let mut states = vec![JobState::Pending; jobs.len()];
    for (index, job) in jobs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            states[index] = JobState::Cancelled;
            on_event(QueueEvent::Finished {
                index,
                state: JobState::Cancelled,
            });
            continue;
        }
        states[index] = JobState::Running;
        on_event(QueueEvent::Started { index });
        let result = runner(job, cancel, &mut |fraction| {
            on_event(QueueEvent::Progress { index, fraction });
        });
        let state = match result {
            Ok(()) => JobState::Done,
            Err(_) if cancel.load(Ordering::Relaxed) => JobState::Cancelled,
            Err(message) => JobState::Failed(message),
        };
        states[index] = state.clone();
        on_event(QueueEvent::Finished { index, state });
    }
    states
}

/// One queued MP4 export: a project snapshot plus its destination
/// and options. The snapshot is taken by the caller so editing can
/// continue while the queue runs.
#[derive(Debug, Clone)]
pub struct ExportJob {
    pub project: Project,
    pub out_path: PathBuf,
    pub options: ExportOptions,
}

/// Outcome of one queued export.
#[derive(Debug, Clone)]
pub struct ExportJobOutcome {
    pub state: JobState,
    /// Present when the job finished successfully.
    pub report: Option<ExportReport>,
}

/// Runs export jobs sequentially. Each job's own
/// `options.cancel` is replaced by the shared queue `cancel` flag,
/// so one cancel button stops the current export and the rest of
/// the queue. Progress/events are reported through `on_event`.
pub fn run_export_queue(
    tools: &FfmpegTools,
    jobs: &[ExportJob],
    cancel: &Arc<AtomicBool>,
    on_event: &mut dyn FnMut(QueueEvent),
) -> Vec<ExportJobOutcome> {
    let mut reports: Vec<Option<ExportReport>> = vec![None; jobs.len()];
    let mut index_counter = 0usize;
    let states = run_queue(
        jobs,
        cancel,
        &mut |job, _cancel, progress| {
            let index = index_counter;
            index_counter += 1;
            let mut options = job.options.clone();
            options.cancel = Some(Arc::clone(cancel));
            match export_mp4(tools, &job.project, &job.out_path, &options, progress) {
                Ok(report) => {
                    reports[index] = Some(report);
                    Ok(())
                }
                Err(MediaError::Cancelled) => Err(MediaError::Cancelled.to_string()),
                Err(e) => Err(e.to_string()),
            }
        },
        on_event,
    );
    states
        .into_iter()
        .zip(reports)
        .map(|(state, report)| ExportJobOutcome { state, report })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn queue_runs_sequentially_with_progress_and_failure_continues() {
        let order = RefCell::new(Vec::new());
        let events = RefCell::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let states = run_queue(
            &["a", "b", "c"],
            &cancel,
            &mut |job, _cancel, progress| {
                order.borrow_mut().push(*job);
                progress(0.5);
                progress(1.0);
                if *job == "b" {
                    Err("boom".to_string())
                } else {
                    Ok(())
                }
            },
            &mut |event| events.borrow_mut().push(event),
        );
        assert_eq!(*order.borrow(), vec!["a", "b", "c"]);
        assert_eq!(
            states,
            vec![
                JobState::Done,
                JobState::Failed("boom".to_string()),
                JobState::Done
            ]
        );
        let events = events.borrow();
        assert_eq!(events.first(), Some(&QueueEvent::Started { index: 0 }));
        assert!(events.contains(&QueueEvent::Progress {
            index: 1,
            fraction: 0.5
        }));
        assert_eq!(
            events.last(),
            Some(&QueueEvent::Finished {
                index: 2,
                state: JobState::Done
            })
        );
    }

    #[test]
    fn queue_cancel_stops_current_and_skips_rest() {
        let cancel = AtomicBool::new(false);
        let started = RefCell::new(Vec::new());
        let states = run_queue(
            &[1, 2, 3],
            &cancel,
            &mut |job, cancel, _progress| {
                started.borrow_mut().push(*job);
                if *job == 1 {
                    cancel.store(true, Ordering::Relaxed);
                    return Err("cancelled".to_string());
                }
                Ok(())
            },
            &mut |_| {},
        );
        assert_eq!(*started.borrow(), vec![1]);
        assert_eq!(
            states,
            vec![
                JobState::Cancelled,
                JobState::Cancelled,
                JobState::Cancelled
            ]
        );
    }
}
