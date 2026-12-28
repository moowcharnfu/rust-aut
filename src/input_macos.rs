use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use dispatch2::{DispatchQueue, DispatchRetained, DispatchSemaphore, DispatchTime};
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use objc2::rc::autoreleasepool;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};

const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_PENDING: u8 = 0;
const REQUEST_RUNNING: u8 = 1;
const REQUEST_EXPIRED: u8 = 2;
const REQUEST_CLOSED: u8 = 3;

type InputOperation = Box<dyn FnOnce(&mut MainInputInner) -> Result<()> + Send>;

struct InputRequest {
    operation: InputOperation,
    completion: DispatchRetained<DispatchSemaphore>,
    result: mpsc::SyncSender<Result<()>>,
    status: Arc<AtomicU8>,
}

struct MainInputState {
    inner: Mutex<MainInputInner>,
    failed: AtomicBool,
    stop: Arc<AtomicBool>,
}

struct MainInputInner {
    input: Option<Enigo>,
    requests: VecDeque<InputRequest>,
}

impl MainInputInner {
    fn input_mut(&mut self) -> Result<&mut Enigo> {
        self.input
            .as_mut()
            .context("macOS 输入会话未初始化或已关闭")
    }
}

pub struct ReplayInput {
    state: Arc<MainInputState>,
    stop: Arc<AtomicBool>,
    deadline: Instant,
}

impl ReplayInput {
    pub fn new(stop: Arc<AtomicBool>, deadline: Instant) -> Result<Self> {
        let state = Arc::new(MainInputState {
            inner: Mutex::new(MainInputInner {
                input: None,
                requests: VecDeque::new(),
            }),
            failed: AtomicBool::new(false),
            stop: Arc::clone(&stop),
        });
        let session = Self {
            state: Arc::clone(&state),
            stop,
            deadline,
        };
        session.execute(Box::new(|state| {
            state.input = Some(
                Enigo::new(&Settings::default())
                    .context("初始化输入模拟失败；请检查辅助功能权限")?,
            );
            Ok(())
        }))?;
        Ok(session)
    }

    pub fn key(&self, key: Key, direction: Direction) -> Result<()> {
        self.execute(Box::new(move |input| {
            input
                .input_mut()?
                .key(key, direction)
                .map_err(|error| anyhow!("按键模拟失败: {error}"))
        }))
    }

    pub fn raw(&self, key_code: u16, direction: Direction) -> Result<()> {
        self.execute(Box::new(move |input| {
            input
                .input_mut()?
                .raw(key_code, direction)
                .map_err(|error| anyhow!("原始按键模拟失败: {error}"))
        }))
    }

    pub fn text(&self, text: &str) -> Result<()> {
        let text = text.to_owned();
        self.execute(Box::new(move |input| {
            input
                .input_mut()?
                .text(&text)
                .map_err(|error| anyhow!("文本模拟失败: {error}"))
        }))
    }

    pub fn button(&self, button: Button, direction: Direction) -> Result<()> {
        self.execute(Box::new(move |input| {
            input
                .input_mut()?
                .button(button, direction)
                .map_err(|error| anyhow!("鼠标按钮模拟失败: {error}"))
        }))
    }

    pub fn scroll(&self, amount: i32, axis: Axis) -> Result<()> {
        self.execute(Box::new(move |input| {
            input
                .input_mut()?
                .scroll(amount, axis)
                .map_err(|error| anyhow!("滚动模拟失败: {error}"))
        }))
    }

    pub fn warp_cursor(&self, x: i32, y: i32) -> Result<()> {
        self.execute(Box::new(move |_| crate::input::warp_cursor(x, y)))
    }

    fn execute(&self, operation: InputOperation) -> Result<()> {
        if self.stop.load(Ordering::Acquire) {
            bail!("已请求停止输入");
        }
        self.check_progress()?;
        if self.state.failed.load(Ordering::Acquire) {
            bail!("macOS 主线程输入会话已失效");
        }
        if objc2::MainThreadMarker::new().is_some() {
            return self.run_operation(operation);
        }

        let completion = DispatchSemaphore::new(0);
        let (sender, receiver) = mpsc::sync_channel(1);
        let status = Arc::new(AtomicU8::new(REQUEST_PENDING));
        let request = InputRequest {
            operation,
            completion: completion.clone(),
            result: sender,
            status: Arc::clone(&status),
        };
        let mut inner = self
            .state
            .inner
            .lock()
            .map_err(|_| anyhow!("macOS 输入请求锁损坏"))?;
        self.check_progress()?;
        if self.state.failed.load(Ordering::Acquire) {
            bail!("macOS 主线程输入会话已失效");
        }
        let timeout = MAIN_QUEUE_TIMEOUT.min(self.remaining_budget()?);
        let deadline = Instant::now() + timeout;
        inner.requests.push_back(request);
        drop(inner);
        let state = Arc::clone(&self.state);
        DispatchQueue::main().exec_async(move || drain_requests(&state));

        let result = wait_for_completion(&completion, receiver, &status, deadline, &self.stop);
        if result.is_err() {
            self.state.failed.store(true, Ordering::Release);
            // 超时意味着主队列可能已停摆，把清理再投回主队列只会继续滞留。
            // 直接在当前线程释放请求闭包与 Enigo：drain_requests 检查 failed
            // 并在持锁 CAS 后复检 failed，不会再执行残留请求。
            if let Ok(mut inner) = self.state.inner.lock() {
                inner.requests.clear();
                inner.input = None;
            }
        }
        result
    }

    fn run_operation(&self, operation: InputOperation) -> Result<()> {
        self.check_progress()?;
        if self.state.failed.load(Ordering::Acquire) {
            bail!("macOS 主线程输入会话已失效");
        }
        let mut inner = self
            .state
            .inner
            .lock()
            .map_err(|_| anyhow!("macOS 输入请求锁损坏"))?;
        operation(&mut inner)
    }

    #[cfg(test)]
    fn submit_for_test(&self, operation: InputOperation) -> Result<()> {
        self.execute(operation)
    }

    #[cfg(test)]
    fn has_pending_requests(&self) -> bool {
        !self.state.inner.lock().unwrap().requests.is_empty()
    }

    fn check_progress(&self) -> Result<()> {
        if self.stop.load(Ordering::SeqCst) || crate::util::interrupted() {
            bail!("用户中断");
        }
        if Instant::now() >= self.deadline {
            bail!("回放总运行时间超过一小时上限");
        }
        Ok(())
    }

    fn remaining_budget(&self) -> Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("回放总运行时间超过一小时上限");
        }
        Ok(remaining)
    }
}

impl Drop for ReplayInput {
    fn drop(&mut self) {
        // 先在当前线程同步释放：标记 failed 后直接清空请求队列与 Enigo。
        // 这样即使主线程已停摆（超时/panic），资源也能在本线程释放，不依赖
        // 主队列可用性。failed 置位后主队列不会再执行这些请求，接管所有权
        // 是安全的（与 execute 超时路径同款逻辑）。
        self.state.failed.store(true, Ordering::Release);
        if let Ok(mut inner) = self.state.inner.lock() {
            inner.requests.clear();
            inner.input = None;
        }
        // 兜底：若主线程仍可用，再派发一次 close_state 确保完整清理。
        // 同步释放已覆盖主线程停摆场景，此处为冗余安全网，不阻塞 Drop。
        let state = Arc::clone(&self.state);
        DispatchQueue::main().exec_async(move || close_state(&state));
    }
}

fn wait_for_completion(
    completion: &DispatchSemaphore,
    receiver: mpsc::Receiver<Result<()>>,
    status: &AtomicU8,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<()> {
    // 分片等待：try_acquire 无法被外部打断，整段 5s 阻塞期间收不到停止信号会
    // 让停止请求在窗口内失效；按 100ms 切片并逐片检查 stop / interrupted。
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let slice = remaining.min(Duration::from_millis(100));
        let slice_time =
            DispatchTime::try_from(slice).map_err(|_| anyhow!("macOS 主线程输入等待时间溢出"))?;
        if completion.try_acquire(slice_time).is_ok() {
            return receiver.recv().context("macOS 主线程输入结果丢失")?;
        }
        if stop.load(Ordering::Acquire) || crate::util::interrupted() {
            if status
                .compare_exchange(
                    REQUEST_PENDING,
                    REQUEST_EXPIRED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Err(anyhow!("已请求停止输入"));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    // 排队等待期间收到停止请求：请求作废，worker 立即返回，不再等主线程。
    if stop.load(Ordering::Acquire)
        && status
            .compare_exchange(
                REQUEST_PENDING,
                REQUEST_EXPIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        return Err(anyhow!("已请求停止输入"));
    }
    match status.compare_exchange(
        REQUEST_PENDING,
        REQUEST_EXPIRED,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => Err(anyhow!("等待 macOS 主线程输入超时")),
        Err(REQUEST_RUNNING) => {
            // 主队列已取出请求并开始执行，结果只能等主队列回传；但 recv()
            // 无超时会在主队列卡死时永久阻塞。分片等待并检查 stop：主队列
            // 停止后会丢弃结果并关闭通道，Disconnected 转为错误返回。
            loop {
                if stop.load(Ordering::Acquire) {
                    bail!("已请求停止输入");
                }
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(result) => return result,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        bail!("macOS 主线程已开始输入，但结果丢失")
                    }
                }
            }
        }
        Err(_) => Err(anyhow!("macOS 主线程输入会话已关闭")),
    }
}

fn drain_requests(state: &Arc<MainInputState>) {
    loop {
        if state.stop.load(Ordering::Acquire) {
            close_state(state);
            return;
        }
        if state.failed.load(Ordering::Acquire) {
            close_state(state);
            return;
        }
        let request = match state.inner.lock() {
            Ok(mut inner) => inner.requests.pop_front(),
            Err(_) => {
                state.failed.store(true, Ordering::Release);
                return;
            }
        };
        let Some(request) = request else {
            return;
        };
        if request.status.load(Ordering::Acquire) != REQUEST_PENDING {
            request.completion.signal();
            continue;
        }
        let result = autoreleasepool(|_| {
            let mut inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return Err(anyhow!("macOS 输入请求锁损坏")),
            };
            if request
                .status
                .compare_exchange(
                    REQUEST_PENDING,
                    REQUEST_RUNNING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return Ok(());
            }
            // CAS 成功后 worker 仍可能并发超时置 failed 并释放 inner.input，
            // 持锁复检 failed，保证绝不在 input=None 或已失效会话上执行输入。
            if state.failed.load(Ordering::Acquire) {
                return Err(anyhow!("macOS 主线程输入会话已失效"));
            }
            // 闭包 panic 若逃出主队列回调会让 worker 永远等不到信号量；
            // 就地捕获转为 Err，由下方失败路径置 failed 并通知等待方。
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (request.operation)(&mut inner)
            }))
            .unwrap_or_else(|_| Err(anyhow!("macOS 主线程输入闭包 panic")))
        });
        if result.is_err() {
            state.failed.store(true, Ordering::Release);
            if let Ok(mut inner) = state.inner.lock() {
                inner.input = None;
            }
        }
        let _ = request.result.send(result);
        request.completion.signal();
    }
}

fn close_state(state: &Arc<MainInputState>) {
    if let Ok(mut inner) = state.inner.lock() {
        for request in inner.requests.drain(..) {
            let _ = request.status.compare_exchange(
                REQUEST_PENDING,
                REQUEST_CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        autoreleasepool(|_| inner.input.take());
    }
}

pub fn run_with_main_queue<T>(action: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T>
where
    T: Send + 'static,
{
    if objc2::MainThreadMarker::new().is_none() {
        return action();
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let completed = DispatchSemaphore::new(0);
    let worker_completed = completed.clone();
    std::thread::spawn(move || {
        let outcome = action();
        let _ = sender.send(outcome);
        worker_completed.signal();
    });
    let run_loop = NSRunLoop::mainRunLoop();
    loop {
        if completed.try_acquire(DispatchTime::NOW).is_ok() {
            break;
        }
        let limit = NSDate::dateWithTimeIntervalSinceNow(0.05);
        run_loop.runMode_beforeDate(unsafe { NSDefaultRunLoopMode }, &limit);
    }
    receiver.recv().context("CLI 回放任务未返回结果")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::TrySendError;

    fn test_state() -> Arc<MainInputState> {
        Arc::new(MainInputState {
            inner: Mutex::new(MainInputInner {
                input: None,
                requests: VecDeque::new(),
            }),
            failed: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    fn test_request(operation: InputOperation) -> (InputRequest, mpsc::Receiver<Result<()>>) {
        let (sender, receiver) = mpsc::sync_channel(1);
        (
            InputRequest {
                operation,
                completion: DispatchSemaphore::new(0),
                result: sender,
                status: Arc::new(AtomicU8::new(REQUEST_PENDING)),
            },
            receiver,
        )
    }

    #[test]
    fn requests_execute_in_submission_order() {
        let state = test_state();
        let executed = Arc::new(Mutex::new(Vec::new()));
        for number in 0..3 {
            let executed = Arc::clone(&executed);
            let (request, receiver) = test_request(Box::new(move |_| {
                executed.lock().unwrap().push(number);
                Ok(())
            }));
            state.inner.lock().unwrap().requests.push_back(request);
            assert!(receiver.try_recv().is_err());
        }
        drain_requests(&state);
        assert_eq!(*executed.lock().unwrap(), vec![0, 1, 2]);
        assert!(state.inner.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn running_request_is_not_cancelled_after_timeout() {
        let completion = DispatchSemaphore::new(0);
        let (sender, receiver) = mpsc::sync_channel(1);
        let status = Arc::new(AtomicU8::new(REQUEST_RUNNING));
        let worker_completion = completion.clone();
        let worker_status = Arc::clone(&status);
        let worker = std::thread::spawn(move || {
            wait_for_completion(
                &worker_completion,
                receiver,
                &worker_status,
                Instant::now(),
                &AtomicBool::new(false),
            )
        });
        sender.send(Ok(())).unwrap();
        completion.signal();
        worker.join().unwrap().unwrap();
        assert_eq!(status.load(Ordering::Acquire), REQUEST_RUNNING);
    }

    #[test]
    fn pending_request_expires_without_execution() {
        let completion = DispatchSemaphore::new(0);
        let (sender, receiver) = mpsc::sync_channel(1);
        let status = AtomicU8::new(REQUEST_PENDING);
        let error = wait_for_completion(
            &completion,
            receiver,
            &status,
            Instant::now(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("超时"));
        assert_eq!(status.load(Ordering::Acquire), REQUEST_EXPIRED);
        assert!(matches!(
            sender.try_send(Ok(())),
            Err(TrySendError::Disconnected(_))
        ));
    }

    #[test]
    fn expired_request_is_not_executed() {
        let state = test_state();
        let (request, receiver) =
            test_request(Box::new(|_| panic!("expired request must not execute")));
        request.status.store(REQUEST_EXPIRED, Ordering::Release);
        let completion = request.completion.clone();
        state.inner.lock().unwrap().requests.push_back(request);
        drain_requests(&state);
        assert!(receiver.try_recv().is_err());
        assert!(completion.try_acquire(DispatchTime::NOW).is_ok());
        assert!(state.inner.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn stopped_session_rejects_input_before_dispatch() {
        let stop = Arc::new(AtomicBool::new(true));
        let session = ReplayInput {
            state: test_state(),
            stop,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let error = session
            .submit_for_test(Box::new(|_| panic!("stopped request must not execute")))
            .unwrap_err();
        assert!(error.to_string().contains("停止"));
        assert!(session.state.inner.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn failed_session_skips_already_queued_requests() {
        let state = test_state();
        let (request, receiver) = test_request(Box::new(|_| panic!("failed state must skip")));
        state.inner.lock().unwrap().requests.push_back(request);
        state.failed.store(true, Ordering::Release);
        drain_requests(&state);
        assert!(receiver.try_recv().is_err());
        assert!(state.inner.lock().unwrap().requests.is_empty());
        assert!(state.inner.lock().unwrap().input.is_none());
    }

    #[test]
    fn closed_input_returns_error_instead_of_panicking() {
        let state = test_state();
        let mut inner = state.inner.lock().unwrap();
        assert!(inner.input_mut().is_err());
    }

    #[test]
    fn close_state_releases_input_and_pending_requests() {
        let state = test_state();
        let (request, receiver) = test_request(Box::new(|_| Ok(())));
        let status = Arc::clone(&request.status);
        state.inner.lock().unwrap().requests.push_back(request);
        close_state(&state);
        let inner = state.inner.lock().unwrap();
        assert!(inner.input.is_none());
        assert!(inner.requests.is_empty());
        drop(inner);
        assert!(receiver.try_recv().is_err());
        assert_eq!(status.load(Ordering::Acquire), REQUEST_CLOSED);
    }

    #[test]
    fn failed_session_rejects_later_requests() {
        let state = test_state();
        state.failed.store(true, Ordering::Release);
        let session = ReplayInput {
            state,
            stop: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let error = session
            .submit_for_test(Box::new(|_| panic!("failed session must not execute")))
            .unwrap_err();
        assert!(error.to_string().contains("已失效"));
        assert!(!session.has_pending_requests());
    }

    #[test]
    fn stop_request_cancels_pending_drain_and_rejects_new_input() {
        let state = test_state();
        state.stop.store(false, Ordering::SeqCst);
        let (request, receiver) = test_request(Box::new(|_| panic!("must not run after stop")));
        state.inner.lock().unwrap().requests.push_back(request);
        state.stop.store(true, Ordering::SeqCst);
        drain_requests(&state);
        assert!(state.inner.lock().unwrap().requests.is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn stop_request_flips_pending_wait_into_error() {
        let stop = Arc::new(AtomicBool::new(true));
        let completion = DispatchSemaphore::new(0);
        let (sender, receiver) = mpsc::sync_channel(1);
        let status = AtomicU8::new(REQUEST_PENDING);
        let error =
            wait_for_completion(&completion, receiver, &status, Instant::now(), &stop).unwrap_err();
        assert!(error.to_string().contains("停止"));
        assert_eq!(status.load(Ordering::Acquire), REQUEST_EXPIRED);
        assert!(matches!(
            sender.try_send(Ok(())),
            Err(TrySendError::Disconnected(_))
        ));
    }
}
