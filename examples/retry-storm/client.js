// The "app" under test: it gets 150 requests/s and calls the dependency for each,
// with a 300 ms timeout and a retry policy chosen by POLICY:
//   naive  up to 3 retries, immediately
//   tuned  1 retry, after an exponential backoff with full jitter
// Run through run.py, which also records the dependency's state.
import http from 'k6/http';
import { sleep } from 'k6';
import { Rate } from 'k6/metrics';

const POLICY = __ENV.POLICY || 'naive';
const DEP = __ENV.DEP || 'http://127.0.0.1:18200';
const RATE = Number(__ENV.RATE || 150);
const DURATION = __ENV.DURATION || '60s';

const success = new Rate('logical_success');

export const options = {
  scenarios: {
    app: {
      executor: 'constant-arrival-rate',
      rate: RATE, timeUnit: '1s', duration: DURATION,
      preAllocatedVUs: 500, maxVUs: 5000,
    },
  },
  summaryTrendStats: ['p(50)', 'p(99)'],
};

export function setup() {
  const r = http.post(`${DEP}/__admin/timeline/start`);
  if (r.status !== 200) throw new Error(`timeline start failed: ${r.status}`);
}

export default function () {
  const retries = POLICY === 'naive' ? 3 : 1;
  for (let attempt = 0; attempt <= retries; attempt++) {
    const r = http.get(`${DEP}/v1/orders/${__ITER}`, { timeout: '300ms', tags: { attempt: String(attempt) } });
    if (r.status >= 200 && r.status < 300) {
      success.add(true);
      return;
    }
    if (attempt < retries && POLICY === 'tuned') {
      sleep(Math.random() * 0.2 * 2 ** (attempt + 1)); // full jitter: 0-400 ms, then 0-800 ms
    }
  }
  success.add(false);
}
