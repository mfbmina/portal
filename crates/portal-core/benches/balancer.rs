//! Microbenchmarks for `portal_core::gateway::balancer::ServiceBalancer`.

use std::hint::black_box;
use std::sync::{Arc, Barrier};
use std::time::Instant;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use portal_core::gateway::balancer::ServiceBalancer;
use portal_core::gateway::model::{BalancerAlgorithm, ServiceEndpoint, UpstreamBaseUrl};

const ALGORITHMS: [(&str, BalancerAlgorithm); 3] = [
    ("round_robin", BalancerAlgorithm::RoundRobin),
    ("least_requests", BalancerAlgorithm::LeastRequests),
    ("random", BalancerAlgorithm::Random),
];

fn make_uniform_endpoints(count: usize) -> Vec<ServiceEndpoint> {
    make_endpoints(count, |_| 100)
}

fn make_skewed_endpoints(count: usize) -> Vec<ServiceEndpoint> {
    make_endpoints(count, |idx| if idx == 0 { 300 } else { 100 })
}

fn make_endpoints(count: usize, weight_fn: impl Fn(usize) -> u32) -> Vec<ServiceEndpoint> {
    (0..count)
        .map(|i| {
            let url = UpstreamBaseUrl::parse(&format!("http://10.0.0.{}:8080", (i % 250) + 1))
                .expect("valid test url");
            ServiceEndpoint::new(url, weight_fn(i)).expect("valid weight")
        })
        .collect()
}

fn bench_single_threaded(c: &mut Criterion) {
    let mut group = c.benchmark_group("balancer_select_single_thread");

    let single = ServiceBalancer::new(BalancerAlgorithm::RoundRobin, make_uniform_endpoints(1));
    group.bench_function("single_target_fast_path", |b| {
        b.iter(|| {
            let selected = single.select();
            black_box(selected.url.as_str());
        });
    });

    for (alg_name, alg) in ALGORITHMS {
        for count in [3usize, 10, 50] {
            let balancer = ServiceBalancer::new(alg, make_skewed_endpoints(count));
            group.bench_with_input(
                BenchmarkId::new(alg_name, count),
                &balancer,
                |b, balancer| {
                    b.iter(|| {
                        let selected = balancer.select();
                        black_box(selected.url.as_str());
                    });
                },
            );
        }
    }

    group.finish();
}

fn bench_contended_4_threads(c: &mut Criterion) {
    let mut group = c.benchmark_group("balancer_select_4_threads");

    for (alg_name, alg) in ALGORITHMS {
        let balancer = Arc::new(ServiceBalancer::new(alg, make_skewed_endpoints(8)));
        group.bench_with_input(BenchmarkId::new(alg_name, 8), &balancer, |b, balancer| {
            b.iter_custom(|iters| {
                let threads = 4usize;
                let start_barrier = Arc::new(Barrier::new(threads + 1));
                let end_barrier = Arc::new(Barrier::new(threads + 1));
                std::thread::scope(|s| {
                    for _ in 0..threads {
                        let bal = Arc::clone(balancer);
                        let start = Arc::clone(&start_barrier);
                        let end = Arc::clone(&end_barrier);
                        s.spawn(move || {
                            start.wait();
                            for _ in 0..iters {
                                let selected = bal.select();
                                black_box(selected.url.as_str());
                            }
                            end.wait();
                        });
                    }
                    start_barrier.wait();
                    let started = Instant::now();
                    end_barrier.wait();
                    started.elapsed()
                })
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_single_threaded, bench_contended_4_threads);
criterion_main!(benches);
