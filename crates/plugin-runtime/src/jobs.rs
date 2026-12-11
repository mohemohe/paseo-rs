use boa_engine::job::{GenericJob, Job, JobExecutor, NativeAsyncJob, PromiseJob};
use boa_engine::{Context, JsNativeError, JsResult};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll, Waker};

const MAX_JOBS_PER_PUMP: usize = 10_000;

/// Explicit, bounded FIFO job pump for one thread-confined Boa context.
///
/// Promise jobs are drained in FIFO order. Native async jobs are polled once;
/// a job that is not immediately ready is reported instead of blocking the
/// plugin thread indefinitely. Timeout, interval, and finalization-registry
/// jobs are unsupported by this server runtime and fail explicitly.
#[derive(Default)]
pub struct PluginJobExecutor {
    promise_jobs: RefCell<VecDeque<PromiseJob>>,
    async_jobs: RefCell<VecDeque<NativeAsyncJob>>,
    generic_jobs: RefCell<VecDeque<GenericJob>>,
    unsupported_jobs: RefCell<VecDeque<Job>>,
}

impl PluginJobExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_count(&self) -> usize {
        self.promise_jobs.borrow().len()
            + self.async_jobs.borrow().len()
            + self.generic_jobs.borrow().len()
            + self.unsupported_jobs.borrow().len()
    }

    pub fn clear(&self) {
        self.promise_jobs.borrow_mut().clear();
        self.async_jobs.borrow_mut().clear();
        self.generic_jobs.borrow_mut().clear();
        self.unsupported_jobs.borrow_mut().clear();
    }
}

impl JobExecutor for PluginJobExecutor {
    fn enqueue_job(self: Rc<Self>, job: Job, _context: &mut Context) {
        match job {
            Job::PromiseJob(job) => self.promise_jobs.borrow_mut().push_back(job),
            Job::AsyncJob(job) => self.async_jobs.borrow_mut().push_back(job),
            Job::GenericJob(job) => self.generic_jobs.borrow_mut().push_back(job),
            unsupported => self.unsupported_jobs.borrow_mut().push_back(unsupported),
        }
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        for _ in 0..MAX_JOBS_PER_PUMP {
            let promise_job = self.promise_jobs.borrow_mut().pop_front();
            if let Some(job) = promise_job {
                job.call(context)?;
                continue;
            }
            let generic_job = self.generic_jobs.borrow_mut().pop_front();
            if let Some(job) = generic_job {
                job.call(context)?;
                continue;
            }
            let async_job = self.async_jobs.borrow_mut().pop_front();
            if let Some(job) = async_job {
                run_native_async_job(job, context)?;
                continue;
            }
            let unsupported_job = self.unsupported_jobs.borrow_mut().pop_front();
            if unsupported_job.is_some() {
                self.clear();
                return Err(JsNativeError::typ()
                    .with_message(
                        "timeout, interval, and finalization-registry jobs are unsupported in the plugin server runtime",
                    )
                    .into());
            }
            return Ok(());
        }

        if self.pending_count() == 0 {
            return Ok(());
        }

        self.clear();
        Err(JsNativeError::typ()
            .with_message(format!(
                "plugin job queue did not become idle after {MAX_JOBS_PER_PUMP} jobs"
            ))
            .into())
    }
}

fn run_native_async_job(job: NativeAsyncJob, context: &mut Context) -> JsResult<()> {
    let result = {
        let context_cell = RefCell::new(&mut *context);
        let mut future = job.call(&context_cell);
        let waker = Waker::noop();
        let mut task_context = TaskContext::from_waker(waker);
        match Pin::new(&mut future).poll(&mut task_context) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        }
    };
    match result {
        Some(result) => result.map(|_| ()),
        None => Err(JsNativeError::typ()
            .with_message(
                "native async job is externally pending; no host I/O reactor is available",
            )
            .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_JOBS_PER_PUMP, PluginJobExecutor};
    use boa_engine::job::{GenericJob, Job, JobExecutor};
    use boa_engine::{Context, JsValue};
    use std::cell::Cell;
    use std::rc::Rc;

    fn enqueue_counting_jobs(
        executor: &Rc<PluginJobExecutor>,
        context: &mut Context,
        count: usize,
        ran: &Rc<Cell<usize>>,
    ) {
        let realm = context.realm().clone();
        for _ in 0..count {
            let ran = Rc::clone(ran);
            let job = GenericJob::new(
                move |_| {
                    ran.set(ran.get() + 1);
                    Ok(JsValue::undefined())
                },
                realm.clone(),
            );
            executor.clone().enqueue_job(Job::GenericJob(job), context);
        }
    }

    fn counting_context() -> (Rc<PluginJobExecutor>, Context) {
        let executor = Rc::new(PluginJobExecutor::new());
        let context = Context::builder()
            .job_executor(executor.clone())
            .build()
            .expect("job test context builds");
        (executor, context)
    }

    #[test]
    fn exactly_budgeted_jobs_draining_to_empty_are_success() {
        let (executor, mut context) = counting_context();
        let ran = Rc::new(Cell::new(0));
        enqueue_counting_jobs(&executor, &mut context, MAX_JOBS_PER_PUMP, &ran);

        executor
            .clone()
            .run_jobs(&mut context)
            .expect("exactly budgeted jobs must drain successfully");
        assert_eq!(ran.get(), MAX_JOBS_PER_PUMP);
        assert_eq!(executor.pending_count(), 0);
    }

    #[test]
    fn over_budget_jobs_are_exhaustion_and_remainder_is_cleared() {
        let (executor, mut context) = counting_context();
        let ran = Rc::new(Cell::new(0));
        enqueue_counting_jobs(&executor, &mut context, MAX_JOBS_PER_PUMP + 1, &ran);

        let error = executor
            .clone()
            .run_jobs(&mut context)
            .expect_err("over-budget jobs must be exhaustion");
        assert!(
            error
                .to_string()
                .contains("plugin job queue did not become idle"),
            "unexpected error: {error}"
        );
        assert_eq!(ran.get(), MAX_JOBS_PER_PUMP);
        assert_eq!(executor.pending_count(), 0);
    }
}
