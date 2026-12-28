//! The retry loop: launch, and on a "come back later" answer wait and try again.

use std::time::Duration;

use crate::api::{Api as _, Instance, LaunchDetails};
use oci_request_signer::Client;
use oci_request_signer::{Error, Result};

/// Why an attempt is worth repeating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    /// "Out of host capacity" — the reason this tool exists.
    OutOfCapacity,
    /// HTTP 429.
    Throttled,
    /// Any other 5xx.
    ServerError,
    /// No answer at all. The request may or may not have reached OCI.
    Network,
}

/// Decide whether `error` is worth retrying. `None` means stop.
///
/// The status code does the work: 4xx means the request itself is wrong (bad OCID, auth,
/// `LimitExceeded`) and will be just as wrong next time, while 5xx, 429 and network errors are
/// OCI's side and pass. The one exception is a capacity message on a 4xx, which OCI has used.
pub fn classify(error: &Error) -> Option<RetryReason> {
    match error {
        Error::Transport(_) => Some(RetryReason::Network),
        Error::Api(api) => {
            let message = api.message.to_ascii_lowercase();
            if message.contains("out of host capacity") || message.contains("out of capacity") {
                Some(RetryReason::OutOfCapacity)
            } else if api.status == 429 {
                Some(RetryReason::Throttled)
            } else if api.status >= 500 {
                Some(RetryReason::ServerError)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Something that can launch an instance — the OCI client, or a fake in tests.
pub trait Launcher {
    /// One `LaunchInstance` call.
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance>;

    /// A live A1.Flex instance already in the compartment, if any (fork: duplicate guard).
    fn existing_a1(&self, compartment_id: &str) -> Result<Option<Instance>>;
}

impl Launcher for Client {
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance> {
        self.launch_instance(details, retry_token)
    }

    fn existing_a1(&self, compartment_id: &str) -> Result<Option<Instance>> {
        Ok(self
            .instances(compartment_id)?
            .into_iter()
            .find(Instance::is_live_a1))
    }
}

/// How a hunt ended successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// We launched it.
    Launched(Instance),
    /// A live A1.Flex instance was already there; nothing was launched.
    AlreadyExists(Instance),
}

impl Outcome {
    /// The instance either way.
    pub fn instance(&self) -> &Instance {
        match self {
            Outcome::Launched(i) | Outcome::AlreadyExists(i) => i,
        }
    }
}

/// What to launch and how patiently.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Launch request; its availability domain is overwritten from `availability_domains`.
    pub details: LaunchDetails,
    /// Availability domains to rotate through, one per attempt.
    pub availability_domains: Vec<String>,
    /// Wait between attempts.
    pub interval: Duration,
    /// Give up after this many attempts; `None` keeps going.
    pub max_attempts: Option<u64>,
    /// Run the duplicate guard at least this often (and always after an attempt whose outcome
    /// is unknown: 5xx other than "out of capacity", or a network error). `ZERO` = every attempt.
    pub guard_every: Duration,
}

/// First wait after a 429; doubles per consecutive 429 up to [`THROTTLE_MAX`].
pub const THROTTLE_START: Duration = Duration::from_secs(30);
/// Longest wait after repeated 429s.
pub const THROTTLE_MAX: Duration = Duration::from_secs(600);

/// How long to wait after `error`: the plan's interval, or an exponential back-off (honouring
/// `Retry-After`) while OCI keeps answering 429.
fn next_wait(
    error: &Error,
    reason: RetryReason,
    throttle: &mut Option<Duration>,
    interval: Duration,
) -> Duration {
    if reason == RetryReason::Throttled {
        let backoff = throttle.map_or(THROTTLE_START, |b| (b * 2).min(THROTTLE_MAX));
        *throttle = Some(backoff);
        let retry_after = match error {
            Error::Api(api) => api.retry_after.unwrap_or_default().min(THROTTLE_MAX),
            _ => Duration::ZERO,
        };
        backoff.max(retry_after).max(interval)
    } else {
        *throttle = None;
        interval
    }
}

/// Progress, for the caller to display.
#[derive(Debug)]
pub enum Event<'a> {
    /// The duplicate check could not run; this attempt is skipped (never launch blind).
    GuardFailed {
        /// The error OCI (or the network) gave.
        error: &'a Error,
        /// How long until the next attempt.
        wait: Duration,
    },
    /// About to call `LaunchInstance`.
    Attempt {
        /// 1-based attempt number.
        number: u64,
        /// Availability domain of this attempt.
        availability_domain: &'a str,
    },
    /// The attempt failed but will be retried after `wait`.
    Retrying {
        /// The error OCI (or the network) gave.
        error: &'a Error,
        /// Why it is retryable.
        reason: RetryReason,
        /// How long until the next attempt.
        wait: Duration,
    },
}

/// What the loop needs from the outside world, so tests can run it instantly.
pub trait Environment {
    /// Report progress.
    fn event(&mut self, event: Event<'_>);
    /// Wait between attempts.
    fn sleep(&mut self, duration: Duration);
    /// A fresh `opc-retry-token`.
    fn new_token(&mut self) -> String;
}

/// Launch until it works, a fatal error comes back, or `max_attempts` runs out.
///
/// Fork: before every `LaunchInstance` the compartment is listed. A live A1.Flex instance
/// ends the hunt as [`Outcome::AlreadyExists`], so a lost response, a 5xx that actually
/// created the instance, a restart or a second copy of this program can never produce a
/// second (billable) instance. If the list call fails transiently the attempt is skipped.
pub fn run(launcher: &impl Launcher, plan: &Plan, env: &mut impl Environment) -> Result<Outcome> {
    assert!(
        !plan.availability_domains.is_empty(),
        "a plan needs at least one availability domain"
    );
    let mut details = plan.details.clone();
    let mut ad_index = 0;
    let mut token = env.new_token();
    let mut attempt = 0;
    // Time (sum of waits) since the last clean guard; `None` forces a guard before the next
    // launch.
    let mut since_guard: Option<Duration> = None;
    let mut throttle: Option<Duration> = None;

    loop {
        attempt += 1;

        if since_guard.is_none_or(|t| t >= plan.guard_every) {
            match launcher.existing_a1(&details.compartment_id) {
                Ok(Some(instance)) => return Ok(Outcome::AlreadyExists(instance)),
                Ok(None) => since_guard = Some(Duration::ZERO),
                Err(error) => {
                    let Some(reason) = classify(&error) else {
                        return Err(error);
                    };
                    if plan.max_attempts.is_some_and(|max| attempt >= max) {
                        return Err(error);
                    }
                    let wait = next_wait(&error, reason, &mut throttle, plan.interval);
                    env.event(Event::GuardFailed {
                        error: &error,
                        wait,
                    });
                    env.sleep(wait);
                    continue; // never launch while blind
                }
            }
        }

        details
            .availability_domain
            .clone_from(&plan.availability_domains[ad_index]);
        env.event(Event::Attempt {
            number: attempt,
            availability_domain: &details.availability_domain,
        });

        let error = match launcher.launch(&details, &token) {
            Ok(instance) => return Ok(Outcome::Launched(instance)),
            Err(error) => error,
        };
        let Some(reason) = classify(&error) else {
            return Err(error);
        };
        if plan.max_attempts.is_some_and(|max| attempt >= max) {
            return Err(error);
        }

        // After a network error the launch may have gone through without us hearing back.
        // Resending the identical request with the same token lets OCI hand back that
        // instance instead of creating a second one. Anything else got a definite "no", so
        // move on to the next AD with a new token.
        if reason != RetryReason::Network {
            ad_index = (ad_index + 1) % plan.availability_domains.len();
            token = env.new_token();
        }
        // Unknown outcome (a plain 5xx or no answer): the instance may exist now, so the
        // guard runs before the next launch whatever guard_every says.
        if matches!(reason, RetryReason::ServerError | RetryReason::Network) {
            since_guard = None;
        }

        let wait = next_wait(&error, reason, &mut throttle, plan.interval);
        if let Some(t) = since_guard.as_mut() {
            *t += wait;
        }
        env.event(Event::Retrying {
            error: &error,
            reason,
            wait,
        });
        env.sleep(wait);
    }
}

/// A random `opc-retry-token`.
pub fn random_token() -> String {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};

    use super::*;
    use crate::api::{A1_FLEX, ShapeConfig, SourceDetails, VnicDetails};
    use oci_request_signer::ApiError;

    fn api(status: u16, code: &str, message: &str) -> Error {
        Error::Api(ApiError::new(status, code, message))
    }

    fn capacity() -> Error {
        api(500, "InternalError", "Out of host capacity.")
    }

    fn instance() -> Instance {
        Instance {
            id: "ocid1.instance.oc1..caught".into(),
            display_name: None,
            lifecycle_state: Some("PROVISIONING".into()),
            region: None,
            shape: Some(A1_FLEX.into()),
        }
    }

    /// Replays scripted results and records what it was asked.
    struct FakeLauncher {
        results: RefCell<VecDeque<Result<Instance>>>,
        calls: RefCell<Vec<(String, String)>>,
        /// Scripted guard answers; empty means "no instance" forever.
        guard: RefCell<VecDeque<Result<Option<Instance>>>>,
        guard_calls: RefCell<u32>,
    }

    impl FakeLauncher {
        fn new(results: Vec<Result<Instance>>) -> Self {
            Self {
                results: RefCell::new(results.into()),
                calls: RefCell::default(),
                guard: RefCell::default(),
                guard_calls: RefCell::new(0),
            }
        }

        fn with_guard(self, guard: Vec<Result<Option<Instance>>>) -> Self {
            *self.guard.borrow_mut() = guard.into();
            self
        }
    }

    impl Launcher for FakeLauncher {
        fn launch(&self, details: &LaunchDetails, token: &str) -> Result<Instance> {
            self.calls
                .borrow_mut()
                .push((details.availability_domain.clone(), token.to_owned()));
            self.results
                .borrow_mut()
                .pop_front()
                .expect("unscripted call")
        }

        fn existing_a1(&self, _: &str) -> Result<Option<Instance>> {
            *self.guard_calls.borrow_mut() += 1;
            self.guard.borrow_mut().pop_front().unwrap_or(Ok(None))
        }
    }

    #[derive(Default)]
    struct FakeEnv {
        sleeps: Vec<Duration>,
        tokens: u32,
    }

    impl Environment for FakeEnv {
        fn event(&mut self, _: Event<'_>) {}
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
        }
        fn new_token(&mut self) -> String {
            self.tokens += 1;
            format!("t{}", self.tokens)
        }
    }

    fn plan(ads: &[&str]) -> Plan {
        Plan {
            details: LaunchDetails {
                availability_domain: String::new(),
                compartment_id: "c".into(),
                display_name: "d".into(),
                shape: A1_FLEX.into(),
                shape_config: ShapeConfig {
                    ocpus: 2.0,
                    memory_in_gbs: 12.0,
                },
                source_details: SourceDetails {
                    source_type: "image".into(),
                    image_id: "i".into(),
                    boot_volume_size_in_gbs: None,
                    boot_volume_vpus_per_gb: None,
                },
                create_vnic_details: VnicDetails {
                    subnet_id: "s".into(),
                    assign_public_ip: true,
                },
                metadata: BTreeMap::new(),
            },
            availability_domains: ads.iter().map(|s| s.to_string()).collect(),
            interval: Duration::from_secs(300),
            max_attempts: None,
            guard_every: Duration::ZERO,
        }
    }

    #[test]
    fn classifies_by_status() {
        assert_eq!(classify(&capacity()), Some(RetryReason::OutOfCapacity));
        assert_eq!(
            classify(&api(400, "InvalidParameter", "Out of capacity for shape")),
            Some(RetryReason::OutOfCapacity)
        );
        assert_eq!(
            classify(&api(429, "TooManyRequests", "slow down")),
            Some(RetryReason::Throttled)
        );
        assert_eq!(
            classify(&api(502, "Http502", "<html>")),
            Some(RetryReason::ServerError)
        );
        assert_eq!(
            classify(&Error::Transport("reset".into())),
            Some(RetryReason::Network)
        );
        for fatal in [
            api(400, "LimitExceeded", "standard-a1-core-count"),
            api(401, "NotAuthenticated", "bad signature"),
            api(404, "NotAuthorizedOrNotFound", "nope"),
            api(400, "InvalidParameter", "bad image"),
        ] {
            assert_eq!(classify(&fatal), None, "{fatal}");
        }
    }

    #[test]
    fn retries_capacity_errors_rotating_ads_until_success() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity()), Ok(instance())]);
        let mut env = FakeEnv::default();
        let got = run(&launcher, &plan(&["AD-1", "AD-2"]), &mut env).unwrap();

        assert!(matches!(got, Outcome::Launched(_)));
        assert_eq!(got.instance().id, "ocid1.instance.oc1..caught");
        assert_eq!(
            *launcher.guard_calls.borrow(),
            3,
            "guard runs before every attempt"
        );
        let calls = launcher.calls.borrow();
        let ads: Vec<_> = calls.iter().map(|(ad, _)| ad.as_str()).collect();
        assert_eq!(ads, ["AD-1", "AD-2", "AD-1"]);
        let tokens: Vec<_> = calls.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(tokens, ["t1", "t2", "t3"]);
        assert_eq!(env.sleeps, [Duration::from_secs(300); 2]);
    }

    #[test]
    fn network_errors_resend_the_same_request() {
        let launcher = FakeLauncher::new(vec![
            Err(Error::Transport("timed out".into())),
            Ok(instance()),
        ]);
        run(&launcher, &plan(&["AD-1", "AD-2"]), &mut FakeEnv::default()).unwrap();
        let calls = launcher.calls.borrow();
        assert_eq!(calls[0], calls[1], "same AD and same retry token");
    }

    #[test]
    fn stops_on_fatal_errors() {
        let launcher = FakeLauncher::new(vec![
            Err(capacity()),
            Err(api(400, "LimitExceeded", "too many cores")),
        ]);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &plan(&["AD-1"]), &mut env).unwrap_err();
        assert!(err.to_string().contains("LimitExceeded"));
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn honours_max_attempts() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity())]);
        let mut p = plan(&["AD-1"]);
        p.max_attempts = Some(2);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &p, &mut env).unwrap_err();
        assert!(matches!(err, Error::Api(_)));
        assert_eq!(launcher.calls.borrow().len(), 2);
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn existing_instance_ends_the_hunt_without_launching() {
        let launcher = FakeLauncher::new(vec![]).with_guard(vec![Ok(Some(instance()))]);
        let got = run(&launcher, &plan(&["AD-1"]), &mut FakeEnv::default()).unwrap();
        assert!(matches!(got, Outcome::AlreadyExists(_)));
        assert!(
            launcher.calls.borrow().is_empty(),
            "no LaunchInstance at all"
        );
    }

    #[test]
    fn instance_created_behind_a_5xx_is_found_not_duplicated() {
        // OCI answered 500 but created the instance anyway; the next guard sees it.
        let launcher = FakeLauncher::new(vec![Err(api(500, "InternalError", "oops"))])
            .with_guard(vec![Ok(None), Ok(Some(instance()))]);
        let got = run(&launcher, &plan(&["AD-1"]), &mut FakeEnv::default()).unwrap();
        assert!(matches!(got, Outcome::AlreadyExists(_)));
        assert_eq!(launcher.calls.borrow().len(), 1);
    }

    #[test]
    fn transient_guard_failure_skips_the_attempt() {
        let launcher = FakeLauncher::new(vec![Ok(instance())])
            .with_guard(vec![Err(Error::Transport("reset".into())), Ok(None)]);
        let mut env = FakeEnv::default();
        run(&launcher, &plan(&["AD-1"]), &mut env).unwrap();
        assert_eq!(
            launcher.calls.borrow().len(),
            1,
            "no launch while the guard was blind"
        );
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn fatal_guard_failure_stops() {
        let launcher = FakeLauncher::new(vec![]).with_guard(vec![Err(api(
            401,
            "NotAuthenticated",
            "bad key",
        ))]);
        let err = run(&launcher, &plan(&["AD-1"]), &mut FakeEnv::default()).unwrap_err();
        assert!(err.to_string().contains("NotAuthenticated"));
        assert!(launcher.calls.borrow().is_empty());
    }

    #[test]
    fn fast_interval_guards_once_a_minute_and_after_unknown_outcomes() {
        // 1.5 s interval, 60 s guard cadence: 100 capacity answers, then a plain 500, then ok.
        let mut results: Vec<Result<Instance>> = (0..100).map(|_| Err(capacity())).collect();
        results.push(Err(api(500, "InternalError", "something broke")));
        results.push(Ok(instance()));
        let launcher = FakeLauncher::new(results);
        let mut p = plan(&["AD-1"]);
        p.interval = Duration::from_millis(1500);
        p.guard_every = Duration::from_secs(60);
        run(&launcher, &p, &mut FakeEnv::default()).unwrap();
        // first attempt + every 40 attempts (60 s / 1.5 s) + right after the plain 500
        let guards = *launcher.guard_calls.borrow();
        assert_eq!(guards, 1 + 100 / 40 + 1, "guards: {guards}");
        assert_eq!(launcher.calls.borrow().len(), 102);
    }

    #[test]
    fn throttling_backs_off_exponentially_then_recovers() {
        let throttled = || api(429, "TooManyRequests", "slow down");
        let launcher = FakeLauncher::new(vec![
            Err(throttled()),
            Err(throttled()),
            Err(throttled()),
            Err(capacity()),
            Ok(instance()),
        ]);
        let mut p = plan(&["AD-1"]);
        p.interval = Duration::from_millis(1500);
        let mut env = FakeEnv::default();
        run(&launcher, &p, &mut env).unwrap();
        assert_eq!(
            env.sleeps,
            [
                Duration::from_secs(30),
                Duration::from_secs(60),
                Duration::from_secs(120),
                Duration::from_millis(1500)
            ]
        );
    }

    #[test]
    fn retry_after_is_honoured_and_backoff_is_capped() {
        let mut slow = ApiError::new(429, "TooManyRequests", "slow down");
        slow.retry_after = Some(Duration::from_secs(90));
        let mut results: Vec<Result<Instance>> = vec![Err(Error::Api(slow))];
        results.extend((0..8).map(|_| Err(api(429, "TooManyRequests", "x"))));
        results.push(Ok(instance()));
        let launcher = FakeLauncher::new(results);
        let mut p = plan(&["AD-1"]);
        p.interval = Duration::from_millis(1500);
        let mut env = FakeEnv::default();
        run(&launcher, &p, &mut env).unwrap();
        assert_eq!(env.sleeps[0], Duration::from_secs(90));
        assert_eq!(*env.sleeps.last().unwrap(), THROTTLE_MAX);
        assert!(env.sleeps.iter().all(|s| *s <= THROTTLE_MAX));
    }

    #[test]
    fn random_tokens_differ() {
        let a = random_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_token());
    }
}
