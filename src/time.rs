//! Sleep and timeout utilities that work natively (via tokio) and in the browser.

#[cfg(not(wasm_browser))]
pub use std::time::SystemTime;

#[cfg(not(wasm_browser))]
pub use tokio::time::{
    error::Elapsed, interval, interval_at, sleep, sleep_until, timeout, Duration, Instant,
    Interval, MissedTickBehavior, Sleep, Timeout,
};
#[cfg(wasm_browser)]
pub use wasm::{
    error::Elapsed, interval, interval_at, sleep, sleep_until, timeout, Duration, Instant,
    Interval, MissedTickBehavior, Sleep, SystemTime, Timeout,
};

#[cfg(wasm_browser)]
mod wasm {
    use std::{
        future::{Future, IntoFuture},
        pin::Pin,
        sync::{
            atomic::{AtomicBool, Ordering::Relaxed},
            Arc,
        },
        task::{Context, Poll},
    };

    use futures_util::task::AtomicWaker;
    use send_wrapper::SendWrapper;
    use wasm_bindgen::{closure::Closure, prelude::wasm_bindgen, JsCast, JsValue};
    pub use web_time::{Duration, Instant, SystemTime};

    /// Future that will wake up once its deadline is reached.
    #[derive(Debug)]
    pub struct Sleep {
        deadline: Instant,
        triggered: Option<Flag>,
        timer: Option<Timer>,
    }

    /// An armed browser timeout that reuses one closure across resets.
    #[derive(Debug)]
    struct Timer {
        closure: Closure<dyn FnMut()>,
        timeout_id: SendWrapper<JsValue>,
        /// The deadline this timer is armed to fire at.
        fire_at: Instant,
    }

    impl Timer {
        fn new(triggered: &Flag, deadline: Instant) -> Self {
            let closure = Closure::new({
                let triggered = triggered.clone();
                move || triggered.signal()
            });
            let timeout_id = arm_timeout(&closure, deadline);
            Self {
                closure,
                timeout_id: SendWrapper::new(timeout_id),
                fire_at: deadline,
            }
        }

        /// Re-arms the timeout for `deadline`, reusing the existing closure.
        fn arm(&mut self, deadline: Instant) {
            if self.timeout_id.valid() {
                clear_timeout(self.timeout_id.as_ref().clone()).ok();
            }
            let timeout_id = arm_timeout(&self.closure, deadline);
            self.timeout_id = SendWrapper::new(timeout_id);
            self.fire_at = deadline;
        }
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            if self.timeout_id.valid() {
                clear_timeout(self.timeout_id.as_ref().clone()).ok();
            }
        }
    }

    fn arm_timeout(closure: &Closure<dyn FnMut()>, deadline: Instant) -> JsValue {
        let delay = timeout_millis(deadline.saturating_duration_since(Instant::now()));
        let callback = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
        set_timeout(callback, delay).expect("missing setTimeout function on globalThis")
    }

    /// Rounds `duration` up to whole milliseconds and clamps it to the maximum
    /// delay supported by `setTimeout`.
    fn timeout_millis(duration: Duration) -> i32 {
        let mut millis = duration.as_millis();
        if duration.subsec_nanos() % 1_000_000 != 0 {
            millis += 1;
        }
        millis.min(i32::MAX as u128) as i32
    }

    /// Sleeps for given duration
    pub fn sleep(duration: Duration) -> Sleep {
        // javascript can't handle setTimeout durations as big as rust, so we
        // can't rely on `now.checked_add` to overflow.
        if duration > Duration::from_secs(60 * 60 * 24 * 365 * 10) {
            return sleep_forever();
        }
        let now = Instant::now();
        if let Some(deadline) = now.checked_add(duration) {
            sleep_impl(deadline)
        } else {
            sleep_forever()
        }
    }

    /// Sleeps until given deadline
    pub fn sleep_until(deadline: Instant) -> Sleep {
        sleep_impl(deadline)
    }

    fn sleep_impl(deadline: Instant) -> Sleep {
        let triggered = Flag::new();
        let timer = Timer::new(&triggered, deadline);
        Sleep {
            deadline,
            triggered: Some(triggered),
            timer: Some(timer),
        }
    }

    fn sleep_forever() -> Sleep {
        // fake a deadline that's far in the future (10 years)
        let deadline = Instant::now() + Duration::from_secs(60 * 60 * 24 * 365 * 10);
        Sleep {
            triggered: None,
            deadline,
            timer: None,
        }
    }

    impl Future for Sleep {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            if let Some(triggered) = this.triggered.as_ref() {
                if triggered.has_triggered() {
                    if Instant::now() >= this.deadline {
                        return Poll::Ready(());
                    }

                    // The timeout fired before the deadline, either because an
                    // earlier timeout was kept across resets or because of timer
                    // rounding. Clear the signal and re-arm for the remainder.
                    triggered.clear();
                    if let Some(timer) = this.timer.as_mut() {
                        timer.arm(this.deadline);
                    }
                }
            }

            match this.triggered.as_mut() {
                Some(triggered) => Pin::new(triggered).poll_signaled(cx),
                None => Poll::Pending,
            }
        }
    }

    impl Drop for Sleep {
        fn drop(&mut self) {
            // Dropping the timer clears the timeout and frees the closure.
            self.timer = None;
        }
    }

    impl Sleep {
        /// Returns the instant at which the sleep is scheduled to wake up
        pub fn deadline(&self) -> Instant {
            self.deadline
        }

        /// Returns whether the sleep has reached its deadline
        /// (and the scheduler has handled the sleep's timer).
        pub fn is_elapsed(&self) -> bool {
            self.triggered
                .as_ref()
                .is_some_and(|triggered| triggered.has_triggered())
                && Instant::now() >= self.deadline
        }

        /// Resets this sleep's deadline to given instant.
        ///
        /// Also works with sleeps that have already reached their deadline
        /// in the past.
        pub fn reset(mut self: Pin<&mut Self>, deadline: Instant) {
            let this = self.as_mut().get_mut();

            // Keep an armed timeout if it will fire no later than the new
            // deadline. Only an earlier deadline replaces the timeout.
            let has_armed_timeout = this
                .triggered
                .as_ref()
                .is_some_and(|triggered| !triggered.has_triggered());
            if has_armed_timeout
                && this
                    .timer
                    .as_ref()
                    .is_some_and(|timer| timer.fire_at <= deadline)
            {
                this.deadline = deadline;
                return;
            }

            if let Some(triggered) = this.triggered.as_ref() {
                // A previously fired timeout must not immediately wake the
                // sleep after it has been reset to a new deadline.
                triggered.clear();
            }

            match this.timer.as_mut() {
                Some(timer) => {
                    // Reuse the existing closure and replace the timeout.
                    timer.arm(deadline);
                }
                None => {
                    let triggered = Flag::new();
                    let timer = Timer::new(&triggered, deadline);
                    this.triggered = Some(triggered);
                    this.timer = Some(timer);
                }
            }

            this.deadline = deadline;
        }

        /// Resets this sleep to never wake up again (unless reset to a different timeout).
        fn reset_forever(mut self: Pin<&mut Self>) {
            let this = self.as_mut().get_mut();
            this.deadline = Instant::now() + Duration::from_secs(60 * 60 * 24 * 365 * 10);
            this.triggered = None;
            // Dropping the timer clears the timeout and frees the closure.
            this.timer = None;
        }
    }

    /// Future that either resolves to [`error::Elapsed`] if the timeout
    /// is hit first. Otherwise, it resolves to `Ok` of the wrapped future.
    #[derive(Debug)]
    #[pin_project::pin_project]
    pub struct Timeout<T> {
        #[pin]
        future: T,
        #[pin]
        sleep: Sleep,
    }

    /// Error structs for time utilities (wasm mirror for `tokio::time::error`).
    pub mod error {
        /// Error when a timeout is elapsed.
        #[derive(Debug, derive_more::Display)]
        #[display("deadline has elapsed")]
        pub struct Elapsed;

        impl std::error::Error for Elapsed {}
    }

    /// Timeout of a function in wasm.
    pub fn timeout<F>(duration: Duration, future: F) -> Timeout<F::IntoFuture>
    where
        F: IntoFuture,
    {
        Timeout {
            future: future.into_future(),
            sleep: sleep(duration),
        }
    }

    impl<T: Future> Future for Timeout<T> {
        type Output = Result<T::Output, error::Elapsed>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.project();

            if let Poll::Ready(result) = this.future.poll(cx) {
                return Poll::Ready(Ok(result));
            }

            if let Poll::Ready(()) = this.sleep.poll(cx) {
                return Poll::Ready(Err(error::Elapsed));
            }

            Poll::Pending
        }
    }

    impl<T> Timeout<T> {
        /// Returns a reference of the wrapped future.
        pub fn get_ref(&self) -> &T {
            &self.future
        }

        /// Returns a mutable reference to the wrapped future.
        pub fn get_mut(&mut self) -> &mut T {
            &mut self.future
        }

        /// Returns the wrapped future and throws away and cancels the
        /// associated timeout.
        pub fn into_inner(self) -> T {
            self.future
        }
    }

    /// Defines the behavior of an [`Interval`] when it misses a tick.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum MissedTickBehavior {
        /// Ticks as fast as possible until caught up.
        #[default]
        Burst,

        /// Tick at multiples of `period` from when [`Interval::tick`] was called, rather than
        /// from `start`.
        Delay,

        /// Skips missed ticks and tick on the next multiple of `period` from
        /// `start`.
        Skip,
    }

    impl MissedTickBehavior {
        /// If a tick is missed, this method is called to determine when the next tick should happen.
        fn next_timeout(&self, timeout: Instant, now: Instant, period: Duration) -> Instant {
            match self {
                Self::Burst => timeout + period,
                Self::Delay => now + period,
                Self::Skip => {
                    now + period
                    - Duration::from_nanos(
                        ((now - timeout).as_nanos() % period.as_nanos())
                            .try_into()
                            // This operation is practically guaranteed not to
                            // fail, as in order for it to fail, `period` would
                            // have to be longer than `now - timeout`, and both
                            // would have to be longer than 584 years.
                            //
                            // If it did fail, there's not a good way to pass
                            // the error along to the user, so we just panic.
                            .expect(
                                "too much time has elapsed since the interval was supposed to tick",
                            ),
                    )
                }
            }
        }
    }

    /// Interval returned by [`interval`] and [`interval_at`].
    #[derive(Debug)]
    pub struct Interval {
        delay: Pin<Box<Sleep>>,
        period: Duration,
        missed_tick_behavior: MissedTickBehavior,
    }

    /// Creates new [`Interval`] that yields with interval of `period`. The first
    /// tick completes immediately. The default [`MissedTickBehavior`] is
    /// [`Burst`](MissedTickBehavior::Burst), but this can be configured
    /// by calling [`set_missed_tick_behavior`](Interval::set_missed_tick_behavior).
    ///
    /// An interval will tick indefinitely. At any time, the [`Interval`] value can
    /// be dropped. This cancels the interval.
    ///
    /// This function is equivalent to
    /// [`interval_at(Instant::now(), period)`](interval_at).
    pub fn interval(period: Duration) -> Interval {
        assert!(period > Duration::new(0, 0), "`period` must be non-zero.");

        interval_at(Instant::now(), period)
    }

    /// Creates new [`Interval`] that yields with interval of `period` with the
    /// first tick completing at `start`. The default [`MissedTickBehavior`] is
    /// [`Burst`](MissedTickBehavior::Burst), but this can be configured
    /// by calling [`set_missed_tick_behavior`](Interval::set_missed_tick_behavior).
    ///
    /// An interval will tick indefinitely. At any time, the [`Interval`] value can
    /// be dropped. This cancels the interval.
    #[track_caller]
    pub fn interval_at(start: Instant, period: Duration) -> Interval {
        assert!(period > Duration::new(0, 0), "`period` must be non-zero.");

        let delay = Box::pin(sleep_until(start));

        Interval {
            delay,
            period,
            missed_tick_behavior: MissedTickBehavior::default(),
        }
    }

    impl Interval {
        /// Completes when the next instant in the interval has been reached.
        pub async fn tick(&mut self) -> Instant {
            futures_lite::future::poll_fn(|cx| self.poll_tick(cx)).await
        }

        /// Polls for the next instant in the interval to be reached.
        pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
            // Wait for the delay to be done
            futures_lite::ready!(Pin::new(&mut self.delay).poll(cx));

            // Get the time when we were scheduled to tick
            let timeout = self.delay.deadline();

            let now = Instant::now();

            // If a tick was not missed, and thus we are being called before the
            // next tick is due, just schedule the next tick normally, one `period`
            // after `timeout`
            //
            // However, if a tick took excessively long and we are now behind,
            // schedule the next tick according to how the user specified with
            // `MissedTickBehavior`
            let next = if now > timeout + Duration::from_millis(5) {
                Some(
                    self.missed_tick_behavior
                        .next_timeout(timeout, now, self.period),
                )
            } else {
                timeout.checked_add(self.period)
            };

            if let Some(next) = next {
                self.delay.as_mut().reset(next);
            } else {
                self.delay.as_mut().reset_forever()
            }

            // Return the time when we were scheduled to tick
            Poll::Ready(timeout)
        }

        /// Resets the interval to complete one period after the current time.
        pub fn reset(&mut self) {
            self.delay.as_mut().reset(Instant::now() + self.period);
        }

        /// Resets the interval immediately.
        pub fn reset_immediately(&mut self) {
            self.delay.as_mut().reset(Instant::now());
        }

        /// Resets the interval after the specified [`std::time::Duration`].
        pub fn reset_after(&mut self, after: Duration) {
            self.delay.as_mut().reset(Instant::now() + after);
        }

        /// Resets the interval to a [`crate::time::Instant`] deadline.
        pub fn reset_at(&mut self, deadline: Instant) {
            self.delay.as_mut().reset(deadline);
        }

        /// Returns the [`MissedTickBehavior`] strategy currently being used.
        pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
            self.missed_tick_behavior
        }

        /// Sets the [`MissedTickBehavior`] strategy that should be used.
        pub fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
            self.missed_tick_behavior = behavior;
        }

        /// Returns the period of the interval.
        pub fn period(&self) -> Duration {
            self.period
        }
    }

    // Private impls

    #[derive(Clone, Debug)]
    struct Flag(Arc<Inner>);

    #[derive(Debug)]
    struct Inner {
        waker: AtomicWaker,
        set: AtomicBool,
    }

    impl Flag {
        fn new() -> Self {
            Self(Arc::new(Inner {
                waker: AtomicWaker::new(),
                set: AtomicBool::new(false),
            }))
        }

        fn has_triggered(&self) -> bool {
            self.0.set.load(Relaxed)
        }

        fn signal(&self) {
            self.0.set.store(true, Relaxed);
            self.0.waker.wake();
        }

        fn clear(&self) {
            self.0.set.store(false, Relaxed);
        }

        fn poll_signaled(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            // quick check to avoid registration if already done.
            if self.0.set.load(Relaxed) {
                return Poll::Ready(());
            }

            self.0.waker.register(cx.waker());

            // Need to check condition **after** `register` to avoid a race
            // condition that would result in lost notifications.
            if self.0.set.load(Relaxed) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    // Wasm-bindgen stuff

    #[wasm_bindgen]
    extern "C" {
        type GlobalScope;

        #[wasm_bindgen(catch, method, js_name = "setTimeout")]
        fn set_timeout_with_callback_and_timeout_and_arguments_0(
            this: &GlobalScope,
            handler: js_sys::Function,
            timeout: i32,
        ) -> Result<JsValue, JsValue>;

        #[wasm_bindgen(catch, method, js_name = "clearTimeout")]
        fn clear_timeout_with_handle(
            this: &GlobalScope,
            timeout_id: JsValue,
        ) -> Result<(), JsValue>;
    }

    fn set_timeout(handler: js_sys::Function, timeout: i32) -> Result<JsValue, JsValue> {
        let global_this = js_sys::global();
        let global_scope = global_this.unchecked_ref::<GlobalScope>();
        global_scope.set_timeout_with_callback_and_timeout_and_arguments_0(handler, timeout)
    }

    fn clear_timeout(timeout_id: JsValue) -> Result<(), JsValue> {
        let global_this = js_sys::global();
        let global_scope = global_this.unchecked_ref::<GlobalScope>();
        global_scope.clear_timeout_with_handle(timeout_id)
    }

    #[cfg(test)]
    mod tests {
        use wasm_bindgen_test::wasm_bindgen_test;

        use super::*;

        fn poll_once<F: Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
            let waker = std::task::Waker::noop();
            let mut cx = Context::from_waker(waker);
            fut.as_mut().poll(&mut cx)
        }

        #[wasm_bindgen_test]
        fn reset_reuses_callback_and_drop_releases_it() {
            let mut sleep = Box::pin(sleep(Duration::from_secs(60)));
            let callback = sleep
                .timer
                .as_ref()
                .expect("sleep initially has a timer")
                .closure
                .as_ref()
                .clone();

            for i in 0..1000 {
                sleep
                    .as_mut()
                    .reset(Instant::now() + Duration::from_secs(120 + i));
                let current = sleep
                    .timer
                    .as_ref()
                    .expect("sleep still has a timer")
                    .closure
                    .as_ref();
                assert_eq!(current, &callback);
            }

            // Force a timeout replacement too: fire the callback, then reset to
            // an earlier deadline. The closure must still be the same one.
            let js_callback: &js_sys::Function = callback.unchecked_ref();
            js_callback
                .call0(&JsValue::UNDEFINED)
                .expect("callback is alive before drop");
            sleep
                .as_mut()
                .reset(Instant::now() + Duration::from_secs(30));
            assert_eq!(sleep.timer.as_ref().unwrap().closure.as_ref(), &callback);
            sleep
                .as_mut()
                .reset(Instant::now() + Duration::from_secs(5));
            assert_eq!(sleep.timer.as_ref().unwrap().closure.as_ref(), &callback);

            drop(sleep);

            assert!(js_callback.call0(&JsValue::UNDEFINED).is_err());
        }

        #[wasm_bindgen_test]
        async fn deadlines_and_rearming_remain_observable() {
            let mut sleep = Box::pin(sleep(Duration::from_millis(20)));
            let initial_deadline = sleep.deadline();
            assert!(!sleep.is_elapsed());

            // Extending the deadline keeps the already armed timeout. When that
            // timeout fires early, the sleep stays pending and re-arms for the
            // remainder instead of completing.
            let later_deadline = Instant::now() + Duration::from_millis(300);
            assert!(later_deadline > initial_deadline);
            sleep.as_mut().reset(later_deadline);
            assert_eq!(sleep.deadline(), later_deadline);

            crate::time::sleep(Duration::from_millis(60)).await;
            assert!(!sleep.is_elapsed());
            assert!(matches!(poll_once(sleep.as_mut()), Poll::Pending));

            // Awaiting now completes at the later deadline after re-arming.
            sleep.as_mut().await;
            assert_eq!(sleep.deadline(), later_deadline);
            assert!(sleep.is_elapsed());

            // An earlier deadline replaces the timeout and elapses normally.
            let earlier_deadline = Instant::now() + Duration::from_millis(10);
            sleep.as_mut().reset(earlier_deadline);
            assert_eq!(sleep.deadline(), earlier_deadline);
            assert!(!sleep.is_elapsed());
            sleep.as_mut().await;
            assert!(sleep.is_elapsed());

            // reset_forever disarms the timeout and moves the deadline far out.
            sleep.as_mut().reset_forever();
            assert!(sleep.triggered.is_none());
            assert!(sleep.timer.is_none());
            assert!(
                sleep.deadline() > Instant::now() + Duration::from_secs(60 * 60 * 24 * 365 * 5)
            );
            assert!(!sleep.is_elapsed());
            assert!(matches!(poll_once(sleep.as_mut()), Poll::Pending));

            // Re-arming after reset_forever works again.
            let rearm_deadline = Instant::now() + Duration::from_millis(10);
            sleep.as_mut().reset(rearm_deadline);
            assert_eq!(sleep.deadline(), rearm_deadline);
            assert!(sleep.timer.is_some());
            assert!(!sleep.is_elapsed());
            sleep.as_mut().await;
            assert!(sleep.is_elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    // TODO(matheus23): Write some tests for `sleep`, `sleep_until`, `timeout` and `Sleep::reset`
}
