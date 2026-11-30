// Benchmarks for bench/README.md. Run one with -e TEST=<name>:
//   max       as many GET /plain as possible from 200 connections (15 s)
//   template  as many templated POSTs with variant conditions as possible (15 s)
//   latency   2000 requests/s to a route with a fixed 50 ms latency (20 s)
//   holding   10000 requests/s to a route with a fixed 1 s latency: ~10000 in flight (20 s)
import http from 'k6/http';
import { check } from 'k6';

const BASE = __ENV.BASE || 'http://127.0.0.1:18300';
const TEST = __ENV.TEST || 'max';
const BODY = JSON.stringify({ customer: { name: 'Ali' }, items: [{ sku: 'S1', qty: 3 }], amount: 50 });

const scenarios = {
  max: { executor: 'constant-vus', vus: 200, duration: '15s' },
  template: { executor: 'constant-vus', vus: 200, duration: '15s' },
  latency: { executor: 'constant-arrival-rate', rate: 2000, timeUnit: '1s', duration: '20s', preAllocatedVUs: 300, maxVUs: 1000 },
  holding: { executor: 'constant-arrival-rate', rate: 10000, timeUnit: '1s', duration: '20s', preAllocatedVUs: 12000, maxVUs: 14000 },
};

export const options = {
  scenarios: { [TEST]: scenarios[TEST] },
  summaryTrendStats: ['avg', 'p(50)', 'p(90)', 'p(99)', 'max'],
  discardResponseBodies: true,
};

export default function () {
  let r;
  if (TEST === 'template') {
    r = http.post(`${BASE}/template/${__ITER}`, BODY, { headers: { 'Content-Type': 'application/json', 'X-Request-Id': 'bench' } });
  } else {
    r = http.get(`${BASE}${{ max: '/plain', latency: '/sleep50', holding: '/sleep1000' }[TEST]}`);
  }
  check(r, { ok: (res) => res.status === 200 });
}
