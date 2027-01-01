import http from "k6/http";
import { check, sleep } from "k6";

const BASE_URL = __ENV.TARGET_URL || "http://portal:8000";
const RATE = Number(__ENV.RATE || 2000);
const DURATION = __ENV.DURATION || "5m";

export const options = {
  scenarios: {
    steady_proxy: {
      executor: "constant-arrival-rate",
      rate: RATE,
      timeUnit: "1s",
      duration: DURATION,
      preAllocatedVUs: 100,
      maxVUs: 500,
      exec: "proxyTraffic",
    },
    readiness_probe: {
      executor: "constant-vus",
      vus: 1,
      duration: DURATION,
      exec: "probeHealth",
    },
  },
  thresholds: {
    "http_req_failed{scenario:steady_proxy}": ["rate<0.001"],
    "http_req_duration{scenario:steady_proxy}": ["p(99)<50"],
    "http_req_failed{scenario:readiness_probe}": ["rate==0"],
  },
};

export function proxyTraffic() {
  const res = http.get(`${BASE_URL}/echo`);
  check(res, {
    "proxy 200": (r) => r.status === 200,
  });
}

export function probeHealth() {
  const res = http.get(`${BASE_URL}/readyz`);
  check(res, {
    "readyz 200": (r) => r.status === 200,
  });
  sleep(1);
}
