import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const code = readFileSync(new URL("./push-worker.js", import.meta.url), "utf8");
const origin = "https://maestro.example";
const path = "/decisions/example.yaml/ask%20one";
const tag = "QNbDSt4BWcfLF4uxjwq8NTdh";

function harness(windows = []) {
  const notifications = [];
  const opened = [];
  const listeners = new Map();
  new Function("self", code)({
    location: { origin },
    registration: { showNotification: async (...args) => { notifications.push(args); } },
    clients: {
      matchAll: async () => windows,
      openWindow: async (url) => { opened.push(url); },
    },
    addEventListener: (type, listener) => listeners.set(type, listener),
  });
  const fire = (type, event) => {
    let work;
    listeners.get(type)({ ...event, waitUntil: (promise) => { work = promise; } });
    return work;
  };
  return { fire, notifications, opened };
}

test("foreground push keeps lock-screen copy generic and click reuses the open window", async () => {
  const calls = [];
  const app = {
    url: origin + "/today",
    navigate: async (url) => {
      calls.push(url);
      return { focus: async () => { calls.push("focus"); } };
    },
  };
  const { fire, notifications, opened } = harness([app]);
  await fire("push", { data: { json: () => ({ path, tag, title: "Private ask title" }) } });
  assert.deepEqual(notifications, [[
    "Maestro", { body: "A decision needs your attention.", tag, data: { path } }
  ]]);
  await fire("notificationclick", { notification: { data: { path }, close: () => {} } });
  assert.deepEqual(calls, [origin + path, "focus"]);
  assert.deepEqual(opened, []);
});

test("closed app opens the exact decision on click and rejects non-decision links", async () => {
  const { fire, notifications, opened } = harness();
  await fire("push", { data: { json: () => ({ path, tag }) } });
  assert.equal(notifications.length, 1);
  for (const candidate of ["//other.example/decisions/l/ask", "/decisions/l/..", "/decisions/l/ask?x=1", path]) {
    await fire("notificationclick", { notification: { data: { path: candidate }, close: () => {} } });
  }
  assert.deepEqual(opened, [origin + path]);
});
