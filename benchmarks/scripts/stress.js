import http from "k6/http";
import { check } from "k6";

const BASE_URL = __ENV.TARGET_URL || "http://portal:8000";
const MODE = __ENV.STRESS_MODE || "ramp";

const scenarios = {
  ramp: {
    step_ramp: {
      executor: "ramping-arrival-rate",
      startRate: 1000,
      timeUnit: "1s",
      preAllocatedVUs: 200,
      maxVUs: 2000,
      stages: [
        { target: 2000, duration: "30s" },
        { target: 5000, duration: "30s" },
        { target: 10000, duration: "30s" },
        { target: 15000, duration: "30s" },
        { target: 20000, duration: "30s" },
        { target: 2000, duration: "30s" }, // recovery phase
      ],
      exec: "hitEcho",
    },
  },
  shed: {
    // Default max_concurrent_requests is 1024; 1500 VUs against a 300ms upstream forces 503 load shedding.
    load_shedding: {
      executor: "constant-vus",
      vus: Number(__ENV.SHED_VUS || 1300),
      duration: __ENV.DURATION || "20s",
      exec: "hitSlow",
    },
  },
  timeout: {
    // Default upstream_timeout_ms is 15000; 16000ms delay triggers 504 gateway_timeout.
    upstream_timeout: {
      executor: "per-vu-iterations",
      vus: 5,
      iterations: 1,
      exec: "hitTimeout",
    },
  },
};

export const options = {
  scenarios: scenarios[MODE] || scenarios.ramp,
};

export function hitEcho() {
  const res = http.get(`${BASE_URL}/echo`);
  check(res, {
    "status 200 or 503": (r) => r.status === 200 || r.status === 503,
  });
}

export function hitSlow() {
  const res = http.get(`${BASE_URL}/slow?ms=300`);
  check(res, {
    "200 completed": (r) => r.status === 200,
    "503 load-shed": (r) => r.status === 503,
  });
}

export function hitTimeout() {
  const res = http.get(`${BASE_URL}/slow?ms=16000`, { timeout: "20s" });
  check(res, {
    "504 gateway_timeout": (r) => r.status === 504,
  });
}
