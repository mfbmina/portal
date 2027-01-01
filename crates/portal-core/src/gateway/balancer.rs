//! Lock-free per-service load balancing (`round_robin`, `least_requests`, `random`).

use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::gateway::model::{BalancerAlgorithm, ServiceEndpoint, UpstreamBaseUrl};

const MAX_WRR_SCHEDULE_LEN: usize = 4_096;

#[repr(align(64))]
#[derive(Debug, Default)]
struct CachePaddedLoad(AtomicUsize);

#[derive(Debug)]
struct WeightedLoadTarget {
    url: UpstreamBaseUrl,
    weight: u128,
    in_flight: CachePaddedLoad,
}

#[derive(Debug)]
enum RoundRobinSchedule {
    Flat(Box<[usize]>),
    Cumulative { prefix_sums: Box<[u64]>, total: u64 },
}

/// RAII guard that decrements a target's in-flight request counter when dropped.
#[derive(Debug)]
pub struct InFlightGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Selected upstream endpoint and an optional in-flight guard (present for `least_requests`).
#[derive(Debug)]
pub struct SelectedTarget<'a> {
    /// Selected upstream base URL.
    pub url: &'a UpstreamBaseUrl,
    /// Active in-flight guard held until the upstream call completes or is cancelled.
    pub guard: Option<InFlightGuard<'a>>,
}

/// Lock-free, per-service target selector supporting single-target fast path,
/// smooth weighted round-robin, cache-padded least-requests, and thread-local weighted random.
#[derive(Debug)]
pub struct ServiceBalancer(BalancerInner);

#[derive(Debug)]
enum BalancerInner {
    Single(UpstreamBaseUrl),
    RoundRobin {
        targets: Box<[UpstreamBaseUrl]>,
        schedule: RoundRobinSchedule,
        cursor: AtomicUsize,
    },
    LeastRequests {
        targets: Box<[WeightedLoadTarget]>,
        cursor: AtomicUsize,
    },
    Random {
        targets: Box<[UpstreamBaseUrl]>,
        cumulative_weights: Box<[u64]>,
        total_weight: u64,
    },
}

impl ServiceBalancer {
    /// Builds a [`ServiceBalancer`] from a validated non-empty list of endpoints.
    ///
    /// # Panics
    ///
    /// Panics if `endpoints` is empty or any endpoint has weight `0` (callers must validate first).
    #[must_use]
    pub fn new(algorithm: BalancerAlgorithm, endpoints: Vec<ServiceEndpoint>) -> Self {
        assert!(
            !endpoints.is_empty(),
            "ServiceBalancer requires at least one endpoint"
        );
        assert!(
            endpoints.iter().all(|ep| ep.weight > 0),
            "ServiceBalancer requires positive endpoint weights"
        );
        if endpoints.len() == 1 {
            let only = endpoints.into_iter().next().expect("checked non-empty");
            return Self(BalancerInner::Single(only.url));
        }

        match algorithm {
            BalancerAlgorithm::RoundRobin => Self(Self::build_round_robin(endpoints)),
            BalancerAlgorithm::LeastRequests => Self(Self::build_least_requests(endpoints)),
            BalancerAlgorithm::Random => Self(Self::build_random(endpoints)),
        }
    }

    fn build_round_robin(endpoints: Vec<ServiceEndpoint>) -> BalancerInner {
        let mut weights_gcd = endpoints[0].weight;
        for ep in &endpoints[1..] {
            weights_gcd = gcd(weights_gcd, ep.weight);
        }

        let reduced: Vec<usize> = endpoints
            .iter()
            .map(|ep| usize::try_from(ep.weight / weights_gcd).unwrap_or(usize::MAX))
            .collect();
        let total_reduced: Option<usize> = reduced
            .iter()
            .try_fold(0usize, |acc, &w| acc.checked_add(w));

        let schedule = match total_reduced {
            Some(total) if total <= MAX_WRR_SCHEDULE_LEN => {
                RoundRobinSchedule::Flat(build_smooth_wrr_schedule(&reduced, total))
            }
            _ => {
                let (prefix_sums, total) = build_cumulative_weights(&endpoints);
                RoundRobinSchedule::Cumulative { prefix_sums, total }
            }
        };

        let targets: Box<[UpstreamBaseUrl]> = endpoints.into_iter().map(|ep| ep.url).collect();
        BalancerInner::RoundRobin {
            targets,
            schedule,
            cursor: AtomicUsize::new(0),
        }
    }

    fn build_least_requests(endpoints: Vec<ServiceEndpoint>) -> BalancerInner {
        let targets: Box<[WeightedLoadTarget]> = endpoints
            .into_iter()
            .map(|ep| WeightedLoadTarget {
                url: ep.url,
                weight: u128::from(ep.weight),
                in_flight: CachePaddedLoad::default(),
            })
            .collect();
        BalancerInner::LeastRequests {
            targets,
            cursor: AtomicUsize::new(0),
        }
    }

    fn build_random(endpoints: Vec<ServiceEndpoint>) -> BalancerInner {
        let (cumulative_weights, total_weight) = build_cumulative_weights(&endpoints);
        let targets: Box<[UpstreamBaseUrl]> = endpoints.into_iter().map(|ep| ep.url).collect();
        BalancerInner::Random {
            targets,
            cumulative_weights,
            total_weight,
        }
    }

    /// Selects an upstream target according to the configured balancing algorithm.
    #[must_use]
    pub fn select(&self) -> SelectedTarget<'_> {
        match &self.0 {
            BalancerInner::Single(url) => SelectedTarget { url, guard: None },
            BalancerInner::RoundRobin {
                targets,
                schedule,
                cursor,
            } => {
                let tick = cursor.fetch_add(1, Ordering::Relaxed);
                let idx = match schedule {
                    RoundRobinSchedule::Flat(entries) => entries[tick % entries.len()],
                    RoundRobinSchedule::Cumulative { prefix_sums, total } => {
                        let slot = (tick as u64) % *total;
                        prefix_sums.partition_point(|&cum| cum <= slot)
                    }
                };
                SelectedTarget {
                    url: &targets[idx],
                    guard: None,
                }
            }
            BalancerInner::LeastRequests { targets, cursor } => {
                let n = targets.len();
                let start = cursor.fetch_add(1, Ordering::Relaxed) % n;
                let mut best_idx = start;
                let mut best_load = targets[start].in_flight.0.load(Ordering::Relaxed) as u128;
                let mut best_weight = targets[start].weight;

                for offset in 1..n {
                    let idx = (start + offset) % n;
                    let load = targets[idx].in_flight.0.load(Ordering::Relaxed) as u128;
                    let weight = targets[idx].weight;
                    if load * best_weight < best_load * weight {
                        best_idx = idx;
                        best_load = load;
                        best_weight = weight;
                    }
                }

                targets[best_idx]
                    .in_flight
                    .0
                    .fetch_add(1, Ordering::Relaxed);
                SelectedTarget {
                    url: &targets[best_idx].url,
                    guard: Some(InFlightGuard {
                        counter: &targets[best_idx].in_flight.0,
                    }),
                }
            }
            BalancerInner::Random {
                targets,
                cumulative_weights,
                total_weight,
            } => {
                let slot = next_thread_random_u64() % *total_weight;
                let idx = cumulative_weights.partition_point(|&cum| cum <= slot);
                SelectedTarget {
                    url: &targets[idx],
                    guard: None,
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight_counts(&self) -> Option<Vec<usize>> {
        match &self.0 {
            BalancerInner::LeastRequests { targets, .. } => Some(
                targets
                    .iter()
                    .map(|t| t.in_flight.0.load(Ordering::Relaxed))
                    .collect(),
            ),
            _ => None,
        }
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn build_cumulative_weights(endpoints: &[ServiceEndpoint]) -> (Box<[u64]>, u64) {
    let mut cumulative = Vec::with_capacity(endpoints.len());
    let mut total = 0u64;
    for ep in endpoints {
        total += u64::from(ep.weight);
        cumulative.push(total);
    }
    (cumulative.into_boxed_slice(), total)
}

fn build_smooth_wrr_schedule(weights: &[usize], total: usize) -> Box<[usize]> {
    let total_signed =
        i64::try_from(total).expect("schedule length bounded by MAX_WRR_SCHEDULE_LEN");
    let mut current = vec![0i64; weights.len()];
    let mut schedule = Vec::with_capacity(total);

    for _ in 0..total {
        let mut best_idx = 0usize;
        let mut best_weight = i64::MIN;
        for (idx, &w) in weights.iter().enumerate() {
            let w_signed = i64::try_from(w).expect("bounded by schedule total");
            current[idx] += w_signed;
            if current[idx] > best_weight {
                best_weight = current[idx];
                best_idx = idx;
            }
        }
        current[best_idx] -= total_signed;
        schedule.push(best_idx);
    }

    schedule.into_boxed_slice()
}

fn next_thread_random_u64() -> u64 {
    static SEED_SEQ: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static STATE: Cell<u64> = const { Cell::new(0) };
    }

    STATE.with(|cell| {
        let mut x = cell.get();
        if x == 0 {
            let seq = SEED_SEQ.fetch_add(1, Ordering::Relaxed);
            let hashed = RandomState::new().hash_one(seq);
            x = hashed.max(1);
        }
        // xorshift64*
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        cell.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::model::{BalancerAlgorithm, ServiceEndpoint, UpstreamBaseUrl};

    fn endpoints(specs: &[(&str, u32)]) -> Vec<ServiceEndpoint> {
        specs
            .iter()
            .map(|(url, weight)| {
                ServiceEndpoint::new(UpstreamBaseUrl::parse(url).unwrap(), *weight).unwrap()
            })
            .collect()
    }

    #[test]
    fn single_target_fast_path_returns_sole_endpoint_without_guard() {
        let balancer = ServiceBalancer::new(
            BalancerAlgorithm::LeastRequests,
            endpoints(&[("http://127.0.0.1:9001", 100)]),
        );
        let selected = balancer.select();
        assert_eq!(selected.url.as_str(), "http://127.0.0.1:9001");
        assert!(selected.guard.is_none());
    }

    #[test]
    fn round_robin_distributes_smoothly_by_gcd_reduced_weights() {
        let balancer = ServiceBalancer::new(
            BalancerAlgorithm::RoundRobin,
            endpoints(&[
                ("http://127.0.0.1:9001", 200),
                ("http://127.0.0.1:9002", 100),
            ]),
        );
        let picks: Vec<String> = (0..6)
            .map(|_| balancer.select().url.as_str().to_owned())
            .collect();
        // Smooth WRR for [2, 1] produces [0, 1, 0] per cycle (not [0, 0, 1]).
        assert_eq!(
            picks,
            vec![
                "http://127.0.0.1:9001",
                "http://127.0.0.1:9002",
                "http://127.0.0.1:9001",
                "http://127.0.0.1:9001",
                "http://127.0.0.1:9002",
                "http://127.0.0.1:9001",
            ]
        );
    }

    #[test]
    fn round_robin_falls_back_to_cumulative_weights_when_schedule_exceeds_cap() {
        let balancer = ServiceBalancer::new(
            BalancerAlgorithm::RoundRobin,
            endpoints(&[
                ("http://127.0.0.1:9001", 60_000),
                ("http://127.0.0.1:9002", 30_001),
            ]),
        );
        let mut counts = [0usize; 2];
        for _ in 0..90_001 {
            match balancer.select().url.as_str() {
                "http://127.0.0.1:9001" => counts[0] += 1,
                "http://127.0.0.1:9002" => counts[1] += 1,
                other => panic!("unexpected url {other}"),
            }
        }
        assert_eq!(counts, [60_000, 30_001]);
    }

    #[test]
    fn least_requests_tracks_in_flight_guards_with_weights_and_releases_on_drop() {
        let balancer = ServiceBalancer::new(
            BalancerAlgorithm::LeastRequests,
            endpoints(&[
                ("http://127.0.0.1:9001", 200),
                ("http://127.0.0.1:9002", 100),
            ]),
        );

        // First request picks one target; hold it in-flight.
        let g1 = balancer.select();
        let first_url = g1.url.as_str().to_owned();
        assert!(g1.guard.is_some());

        // Second request must pick the other target (0 in-flight).
        let g2 = balancer.select();
        let second_url = g2.url.as_str().to_owned();
        assert_ne!(first_url, second_url);

        // With 1 in-flight each, 9001 (weight 200) has lower load/weight (1/200 < 1/100),
        // so the third request must prefer 9001.
        let g3 = balancer.select();
        assert_eq!(g3.url.as_str(), "http://127.0.0.1:9001");

        // Drop all guards and verify in-flight counts return to 0.
        drop((g1, g2, g3));
        assert_eq!(balancer.in_flight_counts(), Some(vec![0, 0]));
    }

    #[test]
    fn random_distributes_proportionally_to_weights() {
        let balancer = ServiceBalancer::new(
            BalancerAlgorithm::Random,
            endpoints(&[
                ("http://127.0.0.1:9001", 300),
                ("http://127.0.0.1:9002", 100),
            ]),
        );
        let mut counts = [0usize; 2];
        for _ in 0..4_000 {
            match balancer.select().url.as_str() {
                "http://127.0.0.1:9001" => counts[0] += 1,
                "http://127.0.0.1:9002" => counts[1] += 1,
                other => panic!("unexpected url {other}"),
            }
        }
        // Expected ~3000 vs ~1000 (75% / 25%). Allow generous bounds to avoid flakiness.
        assert!(counts[0] > 2_700 && counts[0] < 3_300, "counts={counts:?}");
        assert!(counts[1] > 700 && counts[1] < 1_300, "counts={counts:?}");
    }
}
