// Keeps a constant load on your app while degrading the simulated dependency mid-test,
// then restoring it. Results are split by phase: normal / degraded / recovery.
//
//   k6 run -e APP_URL=http://127.0.0.1:9000/api/orders -e MOCK_URL=http://127.0.0.1:8080 k6/degrade.js
//
// Options (all optional):
//   APP_URL   your app's endpoint (the one that calls the dependency). Default: chokepoint itself.
//   MOCK_URL  chokepoint address (for the admin API)
//   RATE      requests per second (default 300)
//   PHASE_S   length of each phase in seconds (default 60 -> 3 minutes total)
//   MODE      patch    (default) this script sends the changes with PATCH /__admin/config
//             timeline this script only starts the timeline in chokepoint's config, so the
//                      changes are defined there. Its step times should match PHASE_S.
import http from 'k6/http';
import { check, sleep } from 'k6';
import exec from 'k6/execution';

const MOCK_URL = __ENV.MOCK_URL || 'http://127.0.0.1:8080';
const APP_URL = __ENV.APP_URL || `${MOCK_URL}/v1/customers/42`;
const RATE = Number(__ENV.RATE || 300);
const PHASE_S = Number(__ENV.PHASE_S || 60);
const PHASES = ['normal', 'degraded', 'recovery'];
const MODE = __ENV.MODE || 'patch';

// Changes sent to chokepoint between phases (PATCH /__admin/config)
const DEGRADE = { capacity: { max_concurrency: 10 }, latency: { dist: 'lognormal', median_ms: 300, p99_ms: 2000 } };
const RESTORE = { capacity: { max_concurrency: 50 }, latency: { dist: 'lognormal', median_ms: 40, p99_ms: 250 } };

// One threshold per phase, so the k6 summary shows each phase separately.
const thresholds = {};
for (const p of PHASES) {
  thresholds[`http_req_duration{phase:${p}}`] = ['p(99)<1000'];
  thresholds[`http_req_failed{phase:${p}}`] = ['rate<0.05'];
  thresholds[`http_reqs{phase:${p}}`] = ['count>=0'];
}

const scenarios = {
  load: {
    executor: 'constant-arrival-rate',
    rate: RATE, timeUnit: '1s',   // offered load stays constant even when responses slow down
    duration: `${PHASE_S * PHASES.length}s`,
    preAllocatedVUs: 200, maxVUs: 3000,
    exec: 'load',
  },
};
if (MODE === 'patch') {
  scenarios.chaos = {
    executor: 'shared-iterations',
    vus: 1, iterations: 1, maxDuration: `${PHASE_S * PHASES.length}s`,
    exec: 'chaos',
  };
}

export const options = {
  scenarios,
  thresholds,
  summaryTrendStats: ['avg', 'p(50)', 'p(95)', 'p(99)', 'max'],
};

export function setup() {
  if (MODE === 'timeline') {
    const r = http.post(`${MOCK_URL}/__admin/timeline/start`, null, { tags: { phase: 'admin' } });
    if (r.status !== 200) {
      throw new Error(`could not start the chokepoint timeline: ${r.status} ${r.body}`);
    }
    console.log(`chokepoint timeline started: ${r.json('total')} steps`);
  }
}

function currentPhase() {
  const elapsed = (Date.now() - exec.scenario.startTime) / 1000;
  return PHASES[Math.min(Math.floor(elapsed / PHASE_S), PHASES.length - 1)];
}

export function load() {
  const res = http.get(APP_URL, { tags: { phase: currentPhase() } });
  check(res, { 'status 2xx': (r) => r.status >= 200 && r.status < 300 });
}

function patch(body) {
  const r = http.patch(`${MOCK_URL}/__admin/config`, JSON.stringify(body),
    { headers: { 'Content-Type': 'application/json' }, tags: { phase: 'admin' } });
  console.log(`mock config patched -> ${r.status} ${JSON.stringify(body)}`);
}

export function chaos() {
  sleep(PHASE_S);
  patch(DEGRADE);
  sleep(PHASE_S);
  patch(RESTORE);
}
