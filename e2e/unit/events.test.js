const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const script = path.resolve(
  __dirname,
  "../../crates/oracle-web/src/templates/fragments/events/events.js",
);

function load({ hidden = false, activeElement = null, selection = null } = {}) {
  const listeners = {};
  const document = {
    hidden,
    activeElement,
    addEventListener(name, listener) {
      listeners[name] = listener;
    },
    getElementById: () => null,
  };
  const window = {
    getSelection: () => selection,
  };
  vm.runInNewContext(fs.readFileSync(script, "utf8"), { document, window });
  return { listeners, document };
}

function confirmEvent(target) {
  const event = { target, prevented: false };
  event.preventDefault = () => {
    event.prevented = true;
  };
  return event;
}

test("the 30s events refresh pauses while focused, selecting text, or hidden", () => {
  const focused = {};
  const list = {
    id: "events-list",
    contains: (node) => node === focused,
  };

  // Active focus inside #events-list pauses background poll.
  const focusedEnv = load({ activeElement: focused });
  const focusedReq = confirmEvent(list);
  focusedEnv.listeners["htmx:config:request"](focusedReq);
  assert.equal(focusedReq.prevented, true);

  // Non-poll click on pagination link inside #events-list still runs.
  const paginationReq = confirmEvent({ id: "" });
  focusedEnv.listeners["htmx:config:request"](paginationReq);
  assert.equal(paginationReq.prevented, false);

  // Hidden tab pauses background poll.
  const hiddenEnv = load({ hidden: true });
  const hiddenReq = confirmEvent(list);
  hiddenEnv.listeners["htmx:config:request"](hiddenReq);
  assert.equal(hiddenReq.prevented, true);

  // Selected text inside #events-list pauses background poll.
  const selectEnv = load({
    selection: { isCollapsed: false, rangeCount: 1, anchorNode: focused },
  });
  const selectReq = confirmEvent(list);
  selectEnv.listeners["htmx:config:request"](selectReq);
  assert.equal(selectReq.prevented, true);

  // Idle visible list refreshes normally.
  const idleEnv = load();
  const idleReq = confirmEvent(list);
  idleEnv.listeners["htmx:config:request"](idleReq);
  assert.equal(idleReq.prevented, false);

  // In-flight refresh is cancelled before swap if user focuses #events-list.
  focusedEnv.document.getElementById = () => list;
  const swapEvent = confirmEvent(list);
  swapEvent.detail = { ctx: { sourceElement: list } };
  focusedEnv.listeners["htmx:before:swap"](swapEvent);
  assert.equal(swapEvent.prevented, true);
});
