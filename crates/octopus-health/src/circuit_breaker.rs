//! Circuit breaker pattern implementation

use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Circuit breaker state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Circuit is closed, requests pass through normally
    Closed,
    /// Circuit is open, all requests fail immediately
    Open,
    /// Circuit is half-open, allowing limited test requests
    HalfOpen,
}

impl std::fmt::Display for CircuitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CircuitState::Closed => write!(f, "closed"),
            CircuitState::Open => write!(f, "open"),
            CircuitState::HalfOpen => write!(f, "half-open"),
        }
    }
}

/// Circuit breaker configuration
#[derive(Debug, Clone)]
pub struct CircuitBreakerConfig {
    /// Failure threshold (0.0 to 1.0) to open the circuit
    pub failure_threshold: f64,
    /// Minimum requests before opening circuit
    pub min_requests: u64,
    /// Duration to stay in open state before transitioning to half-open
    pub open_timeout: Duration,
    /// How many requests a half-open circuit lets through to probe the
    /// instance. Their outcomes close the circuit or open it again. Zero
    /// counts as one.
    pub half_open_max_requests: u32,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 0.5, // 50% error rate
            min_requests: 10,
            open_timeout: Duration::from_secs(30),
            half_open_max_requests: 5,
        }
    }
}

/// What a breaker knows, all of it behind one lock: deciding on a request and
/// moving to another state is one step, so two requests cannot both take the
/// last probe or act on a state the other has just left.
#[derive(Debug)]
struct BreakerData {
    state: CircuitState,
    /// When `state` was entered.
    since: Instant,
    /// Counts state changes. A request admitted before one says nothing about
    /// the state after it, so its outcome is dropped.
    generation: u64,
    successes: u64,
    failures: u64,
    /// Requests admitted since the circuit went half-open, less those that
    /// ended without an outcome.
    probes: u64,
}

impl BreakerData {
    fn enter(&mut self, state: CircuitState) {
        self.state = state;
        self.since = Instant::now();
        self.generation += 1;
        self.probes = 0;
        // An open circuit goes on showing the counts that opened it.
        if state != CircuitState::Open {
            self.successes = 0;
            self.failures = 0;
        }
    }

    fn total(&self) -> u64 {
        self.successes + self.failures
    }

    fn failure_rate(&self) -> f64 {
        match self.total() {
            0 => 0.0,
            total => self.failures as f64 / total as f64,
        }
    }
}

/// Circuit breaker for a single upstream instance
#[derive(Debug)]
struct CircuitBreakerInstance {
    config: CircuitBreakerConfig,
    data: parking_lot::Mutex<BreakerData>,
}

impl CircuitBreakerInstance {
    /// Create a new circuit breaker instance
    fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            data: parking_lot::Mutex::new(BreakerData {
                state: CircuitState::Closed,
                since: Instant::now(),
                generation: 0,
                successes: 0,
                failures: 0,
                probes: 0,
            }),
        }
    }

    /// Get the current state
    fn state(&self) -> CircuitState {
        self.data.lock().state
    }

    /// How many probes decide a half-open circuit. At least one, or it could
    /// never leave that state.
    fn max_probes(&self) -> u64 {
        u64::from(self.config.half_open_max_requests).max(1)
    }

    fn admits(&self, data: &BreakerData) -> bool {
        match data.state {
            CircuitState::Closed => true,
            CircuitState::Open => data.since.elapsed() >= self.config.open_timeout,
            CircuitState::HalfOpen => data.probes < self.max_probes(),
        }
    }

    /// Whether a request would be admitted now. Changes nothing.
    fn is_available(&self) -> bool {
        self.admits(&self.data.lock())
    }

    /// Admit a request, taking a probe if the circuit is half-open (or goes
    /// half-open now). Returns the generation it was admitted in.
    fn acquire(&self) -> Option<u64> {
        let mut data = self.data.lock();
        if !self.admits(&data) {
            return None;
        }
        if data.state == CircuitState::Open {
            data.enter(CircuitState::HalfOpen);
            info!("Circuit breaker transitioned to HALF-OPEN");
        }
        if data.state == CircuitState::HalfOpen {
            data.probes += 1;
        }
        Some(data.generation)
    }

    /// Give back a probe whose request ended without an outcome.
    fn release(&self, generation: u64) {
        let mut data = self.data.lock();
        if data.generation == generation {
            data.probes = data.probes.saturating_sub(1);
        }
    }

    /// Record an outcome. `generation` is that of the request's admission,
    /// `None` for one recorded without.
    fn record(&self, success: bool, generation: Option<u64>) {
        let mut data = self.data.lock();
        if generation.is_some_and(|g| g != data.generation) {
            return;
        }
        if success {
            data.successes += 1;
        } else {
            data.failures += 1;
        }
        let (state, failures, total) = (data.state, data.failures, data.total());
        let threshold = self.config.failure_threshold;
        match state {
            CircuitState::Closed => {
                if !success && total >= self.config.min_requests && data.failure_rate() >= threshold
                {
                    data.enter(CircuitState::Open);
                    warn!("Circuit breaker transitioned to OPEN");
                }
            }
            CircuitState::HalfOpen => {
                // The probes alone decide, and as soon as those still out can
                // no longer change the answer: one slow request must not keep
                // a recovered instance refused.
                // `min_requests` is for a closed circuit: a half-open one lets
                // fewer requests than that through and would wait forever.
                let probes = self.max_probes();
                if !success && failures as f64 / probes as f64 >= threshold {
                    data.enter(CircuitState::Open);
                    warn!("Circuit breaker transitioned back to OPEN");
                } else if total >= probes
                    || (failures + probes - total) as f64 / (probes as f64) < threshold
                {
                    data.enter(CircuitState::Closed);
                    info!("Circuit breaker transitioned to CLOSED");
                }
            }
            CircuitState::Open => {}
        }
        drop(data);

        if success {
            debug!(state = %state, total, "Circuit breaker recorded success");
        } else {
            warn!(state = %state, failures, total, "Circuit breaker recorded failure");
        }
    }

    /// Reset the circuit breaker
    fn reset(&self) {
        self.data.lock().enter(CircuitState::Closed);
        info!("Circuit breaker reset");
    }

    /// Get current metrics
    fn metrics(&self) -> CircuitBreakerMetrics {
        let data = self.data.lock();
        CircuitBreakerMetrics {
            state: data.state,
            success_count: data.successes,
            failure_count: data.failures,
            total_count: data.total(),
            failure_rate: data.failure_rate(),
        }
    }
}

/// Leave to send one request to an instance, from
/// [`CircuitBreaker::try_acquire`].
///
/// Say how the request went with [`success`](Self::success) or
/// [`failure`](Self::failure). Dropping the permit instead, because the client
/// left or the request was never sent, records nothing and gives a half-open
/// circuit its probe back.
#[derive(Debug)]
#[must_use = "dropping a permit gives it back"]
pub struct CircuitBreakerPermit {
    instance: Arc<CircuitBreakerInstance>,
    generation: u64,
    settled: bool,
}

impl CircuitBreakerPermit {
    /// The instance served the request.
    pub fn success(self) {
        self.settle(true);
    }

    /// The instance failed the request.
    pub fn failure(self) {
        self.settle(false);
    }

    fn settle(mut self, success: bool) {
        self.settled = true;
        self.instance.record(success, Some(self.generation));
    }
}

impl Drop for CircuitBreakerPermit {
    fn drop(&mut self) {
        if !self.settled {
            self.instance.release(self.generation);
        }
    }
}

/// Circuit breaker metrics
#[derive(Debug, Clone)]
pub struct CircuitBreakerMetrics {
    /// Current state
    pub state: CircuitState,
    /// Number of successful requests
    pub success_count: u64,
    /// Number of failed requests
    pub failure_count: u64,
    /// Total number of requests
    pub total_count: u64,
    /// Failure rate (0.0 to 1.0)
    pub failure_rate: f64,
}

/// Circuit breaker manager for multiple upstream instances
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    instances: Arc<DashMap<String, Arc<CircuitBreakerInstance>>>,
}

impl CircuitBreaker {
    /// Create a new circuit breaker manager
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            instances: Arc::new(DashMap::new()),
        }
    }

    /// Create with default configuration
    pub fn default_config() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }

    /// Get or create circuit breaker for an instance
    fn get_or_create(&self, instance_id: &str) -> Arc<CircuitBreakerInstance> {
        self.instances
            .entry(instance_id.to_string())
            .or_insert_with(|| Arc::new(CircuitBreakerInstance::new(self.config.clone())))
            .clone()
    }

    /// Ask to send a request to an instance. `None` means its circuit refuses.
    ///
    /// The check and the admission are one step. On a half-open circuit the
    /// permit is one of the few probes, held until it is settled or dropped.
    pub fn try_acquire(&self, instance_id: &str) -> Option<CircuitBreakerPermit> {
        let instance = self.get_or_create(instance_id);
        let generation = instance.acquire()?;
        Some(CircuitBreakerPermit {
            instance,
            generation,
            settled: false,
        })
    }

    /// Whether [`try_acquire`](Self::try_acquire) would admit a request to an
    /// instance now. Changes nothing and promises nothing: another request
    /// may take the last probe in between.
    pub fn is_available(&self, instance_id: &str) -> bool {
        self.instances
            .get(instance_id)
            .is_none_or(|inst| inst.is_available())
    }

    /// Check if a request to an instance should be allowed
    ///
    /// Every allowed request needs a [`record_success`](Self::record_success)
    /// or [`record_failure`](Self::record_failure): on a half-open circuit it
    /// took a probe, which nothing else gives back. Prefer
    /// [`try_acquire`](Self::try_acquire), whose permit does so by itself.
    pub fn allow_request(&self, instance_id: &str) -> bool {
        self.get_or_create(instance_id).acquire().is_some()
    }

    /// Record a successful request
    pub fn record_success(&self, instance_id: &str) {
        let instance = self.get_or_create(instance_id);
        instance.record(true, None);
    }

    /// Record a failed request
    pub fn record_failure(&self, instance_id: &str) {
        let instance = self.get_or_create(instance_id);
        instance.record(false, None);
    }

    /// Get the state of a circuit breaker
    pub fn get_state(&self, instance_id: &str) -> CircuitState {
        self.instances
            .get(instance_id)
            .map(|inst| inst.state())
            .unwrap_or(CircuitState::Closed)
    }

    /// Get metrics for an instance
    pub fn get_metrics(&self, instance_id: &str) -> Option<CircuitBreakerMetrics> {
        self.instances.get(instance_id).map(|inst| inst.metrics())
    }

    /// Get metrics for all instances
    pub fn get_all_metrics(&self) -> Vec<(String, CircuitBreakerMetrics)> {
        self.instances
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().metrics()))
            .collect()
    }

    /// Reset a circuit breaker
    pub fn reset(&self, instance_id: &str) {
        if let Some(instance) = self.instances.get(instance_id) {
            instance.reset();
        }
    }

    /// Reset all circuit breakers
    pub fn reset_all(&self) {
        for entry in self.instances.iter() {
            entry.value().reset();
        }
        info!("All circuit breakers reset");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn test_circuit_breaker_closed_to_open() {
        let config = CircuitBreakerConfig {
            failure_threshold: 0.5,
            min_requests: 5,
            open_timeout: Duration::from_secs(1),
            half_open_max_requests: 3,
        };

        let breaker = CircuitBreaker::new(config);
        let instance_id = "test-instance";

        // Initially closed
        assert_eq!(breaker.get_state(instance_id), CircuitState::Closed);
        assert!(breaker.allow_request(instance_id));

        // Record requests to reach threshold
        breaker.record_success(instance_id);
        breaker.record_success(instance_id);
        breaker.record_failure(instance_id);
        breaker.record_failure(instance_id);
        breaker.record_failure(instance_id);

        // Should transition to open (3/5 = 60% failure rate > 50% threshold)
        assert_eq!(breaker.get_state(instance_id), CircuitState::Open);
        assert!(!breaker.allow_request(instance_id));
    }

    #[test]
    fn test_circuit_breaker_open_to_half_open() {
        let config = CircuitBreakerConfig {
            failure_threshold: 0.5,
            min_requests: 5,
            open_timeout: Duration::from_millis(100),
            half_open_max_requests: 3,
        };

        let breaker = CircuitBreaker::new(config);
        let instance_id = "test-instance";

        // Force open state
        for _ in 0..5 {
            breaker.record_failure(instance_id);
        }
        assert_eq!(breaker.get_state(instance_id), CircuitState::Open);

        // Wait for open timeout
        sleep(Duration::from_millis(150));

        // Should allow request and transition to half-open
        assert!(breaker.allow_request(instance_id));
        assert_eq!(breaker.get_state(instance_id), CircuitState::HalfOpen);
    }

    #[test]
    fn test_circuit_breaker_half_open_to_closed() {
        let config = CircuitBreakerConfig {
            failure_threshold: 0.5,
            min_requests: 3,
            open_timeout: Duration::from_millis(100),
            half_open_max_requests: 3,
        };

        let breaker = CircuitBreaker::new(config);
        let instance_id = "test-instance";

        // Force open state
        for _ in 0..5 {
            breaker.record_failure(instance_id);
        }

        // Wait and transition to half-open
        sleep(Duration::from_millis(150));
        breaker.allow_request(instance_id);
        assert_eq!(breaker.get_state(instance_id), CircuitState::HalfOpen);

        // Record successes in half-open
        for _ in 0..3 {
            breaker.record_success(instance_id);
        }

        // Should transition back to closed
        assert_eq!(breaker.get_state(instance_id), CircuitState::Closed);
    }

    #[test]
    fn test_circuit_breaker_metrics() {
        let breaker = CircuitBreaker::default_config();
        let instance_id = "test-instance";

        breaker.record_success(instance_id);
        breaker.record_success(instance_id);
        breaker.record_failure(instance_id);

        let metrics = breaker.get_metrics(instance_id).unwrap();
        assert_eq!(metrics.success_count, 2);
        assert_eq!(metrics.failure_count, 1);
        assert_eq!(metrics.total_count, 3);
        assert_eq!(metrics.failure_rate, 1.0 / 3.0);
    }

    #[test]
    fn test_circuit_breaker_reset() {
        let breaker = CircuitBreaker::default_config();
        let instance_id = "test-instance";

        breaker.record_failure(instance_id);
        breaker.record_failure(instance_id);

        breaker.reset(instance_id);

        let metrics = breaker.get_metrics(instance_id).unwrap();
        assert_eq!(metrics.total_count, 0);
        assert_eq!(breaker.get_state(instance_id), CircuitState::Closed);
    }

    const ID: &str = "instance";

    /// A breaker of 5 probes that opens at half of 10 requests, already open
    /// and past its timeout: the next request makes it half-open.
    fn due() -> CircuitBreaker {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            open_timeout: Duration::from_millis(20),
            ..CircuitBreakerConfig::default()
        });
        open(&breaker);
        sleep(Duration::from_millis(25));
        breaker
    }

    fn open(breaker: &CircuitBreaker) {
        for _ in 0..10 {
            breaker.record_failure(ID);
        }
        assert_eq!(breaker.get_state(ID), CircuitState::Open);
    }

    fn take(breaker: &CircuitBreaker, count: usize) -> Vec<CircuitBreakerPermit> {
        let permits: Vec<_> = (0..count).map_while(|_| breaker.try_acquire(ID)).collect();
        assert_eq!(permits.len(), count);
        permits
    }

    #[test]
    fn availability_changes_nothing() {
        let breaker = CircuitBreaker::default_config();
        assert!(breaker.is_available(ID), "never seen");
        assert!(breaker.get_metrics(ID).is_none(), "and still not");
        open(&breaker);
        assert!(!breaker.is_available(ID));
        assert!(breaker.try_acquire(ID).is_none());

        let breaker = due();
        for _ in 0..10 {
            assert!(breaker.is_available(ID));
        }
        assert_eq!(breaker.get_state(ID), CircuitState::Open);
        let probes = take(&breaker, 5);
        assert!(!breaker.is_available(ID));
        drop(probes);
        assert!(breaker.is_available(ID));
    }

    #[test]
    fn an_open_circuit_keeps_the_counts_that_opened_it() {
        let breaker = CircuitBreaker::default_config();
        open(&breaker);
        assert_eq!(breaker.get_metrics(ID).unwrap().failure_count, 10);
        breaker.record_success(ID);
        assert_eq!(breaker.get_metrics(ID).unwrap().total_count, 11);
        assert_eq!(breaker.get_state(ID), CircuitState::Open);
        breaker.reset_all();
        let metrics = breaker.get_all_metrics().remove(0).1;
        assert_eq!((metrics.total_count, metrics.failure_rate), (0, 0.0));
    }

    /// Fewer probes than `min_requests` used to leave the circuit half-open,
    /// refusing everything, for good.
    #[test]
    fn failed_probes_open_the_circuit_again_and_later_ones_can_close_it() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            open_timeout: Duration::from_millis(200),
            ..CircuitBreakerConfig::default()
        });
        open(&breaker);
        sleep(Duration::from_millis(210));
        for round in 0..3 {
            for probe in take(&breaker, 3) {
                assert_eq!(breaker.get_state(ID), CircuitState::HalfOpen, "{round}");
                probe.failure();
            }
            assert_eq!(breaker.get_state(ID), CircuitState::Open, "{round}");
            assert!(!breaker.is_available(ID), "waits again, {round}");
            sleep(Duration::from_millis(210));
        }
        take(&breaker, 5)
            .into_iter()
            .for_each(CircuitBreakerPermit::success);
        assert_eq!(breaker.get_state(ID), CircuitState::Closed);
    }

    /// Whatever order the probes end in, the last one decides.
    #[test]
    fn a_mix_of_probe_outcomes_always_decides() {
        for outcomes in 0..32_u32 {
            let breaker = due();
            for (i, probe) in take(&breaker, 5).into_iter().enumerate() {
                if outcomes >> i & 1 == 1 {
                    probe.failure();
                } else {
                    probe.success();
                }
            }
            let want = if outcomes.count_ones() >= 3 {
                CircuitState::Open
            } else {
                CircuitState::Closed
            };
            assert_eq!(breaker.get_state(ID), want, "{outcomes:05b}");
        }
    }

    /// Two of five probes hang. Whatever they turn out to be, three successes
    /// are enough, and the hanging ones are then of an earlier state.
    #[test]
    fn slow_probes_do_not_hold_up_a_certain_answer() {
        let breaker = due();
        let mut probes = take(&breaker, 5);
        let slow = probes.split_off(3);
        for probe in probes {
            assert_eq!(breaker.get_state(ID), CircuitState::HalfOpen);
            probe.success();
        }
        assert_eq!(breaker.get_state(ID), CircuitState::Closed);
        slow.into_iter().for_each(CircuitBreakerPermit::failure);
        assert_eq!(breaker.get_metrics(ID).unwrap().total_count, 0);
    }

    #[test]
    fn a_dropped_probe_is_given_back() {
        let breaker = due();
        for _ in 0..20 {
            drop(take(&breaker, 5));
        }
        let probes = take(&breaker, 5);
        assert!(breaker.try_acquire(ID).is_none());
        assert_eq!(breaker.get_state(ID), CircuitState::HalfOpen);
        probes.into_iter().for_each(CircuitBreakerPermit::success);
        assert_eq!(breaker.get_state(ID), CircuitState::Closed);
    }

    /// Requests sent before the circuit opened end while it is half-open:
    /// they are no probes, so they neither count nor give one back.
    #[test]
    fn outcomes_from_an_earlier_state_are_ignored() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            open_timeout: Duration::from_millis(20),
            ..CircuitBreakerConfig::default()
        });
        let mut old = take(&breaker, 12);
        open(&breaker);
        sleep(Duration::from_millis(25));
        let probes = take(&breaker, 5);

        old.pop().unwrap().success();
        drop(old.pop());
        old.into_iter().for_each(CircuitBreakerPermit::failure);
        assert_eq!(breaker.get_state(ID), CircuitState::HalfOpen);
        assert_eq!(breaker.get_metrics(ID).unwrap().total_count, 0);
        assert!(!breaker.is_available(ID), "no probe was given back");

        breaker.reset(ID);
        probes.into_iter().for_each(CircuitBreakerPermit::failure);
        assert_eq!(breaker.get_metrics(ID).unwrap().total_count, 0);
    }

    #[test]
    fn no_probes_configured_means_one() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            open_timeout: Duration::ZERO,
            half_open_max_requests: 0,
            ..CircuitBreakerConfig::default()
        });
        open(&breaker);
        drop(breaker.try_acquire(ID).unwrap());
        let probe = breaker.try_acquire(ID).expect("given back");
        assert!(breaker.try_acquire(ID).is_none());
        probe.failure();
        assert_eq!(breaker.get_state(ID), CircuitState::Open);
        breaker.try_acquire(ID).unwrap().success();
        assert_eq!(breaker.get_state(ID), CircuitState::Closed);
    }

    /// Threads that all find the timeout over get the configured probes
    /// between them, not one each.
    #[test]
    fn racing_threads_share_the_probes() {
        for _ in 0..1000 {
            let breaker = CircuitBreaker::new(CircuitBreakerConfig {
                open_timeout: Duration::ZERO,
                ..CircuitBreakerConfig::default()
            });
            open(&breaker);
            let barrier = std::sync::Barrier::new(16);
            let permits: Vec<_> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..16)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            breaker.try_acquire(ID)
                        })
                    })
                    .collect();
                threads
                    .into_iter()
                    .filter_map(|t| t.join().unwrap())
                    .collect()
            });
            assert_eq!(permits.len(), 5);
        }
    }

    #[test]
    fn test_circuit_state_display() {
        assert_eq!(format!("{}", CircuitState::Closed), "closed");
        assert_eq!(format!("{}", CircuitState::Open), "open");
        assert_eq!(format!("{}", CircuitState::HalfOpen), "half-open");
    }
}
