const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const app = readFileSync(path.join(__dirname, "../ui/app.js"), "utf8");

class Element {
  children = [];

  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = children; }
  addEventListener() {}

  get textContent() {
    return this.children.map((child) => child instanceof Element ? child.textContent : child).join("");
  }
  set textContent(value) { this.replaceChildren(value); }
}

function evidenceTab() {
  const elements = new Map();
  const element = (id) => {
    if (!elements.has(id)) elements.set(id, new Element());
    return elements.get(id);
  };
  const context = vm.createContext({
    location: { hash: "" },
    Node: Element,
    document: {
      getElementById: element,
      createElement: () => new Element(),
      querySelectorAll: () => [],
    },
  });
  vm.runInContext(app, context);
  const state = vm.runInContext("state", context);
  const addEntry = (id) => {
    const entry = { id, args: ["explain", "C:/private"] };
    const row = { removed: false, parentElement: { remove() { row.removed = true; } } };
    state.entries.set(id, { entry, row });
    return { entry, row };
  };
  return { context, state, element, addEntry };
}

test("journal polling removes cleared rows and the open evidence payload", async () => {
  const { context, state, element, addEntry } = evidenceTab();
  const kept = addEntry("ev-retained");
  const opened = addEntry("ev-deleted");
  state.selected = { entry: opened.entry, answer: { data: { path: "C:/private" } } };
  state.lastEntry = opened.entry.id;
  state.summaries = [opened];
  const detail = element("evidence-content");
  detail.append("C:/private", '{"sensitive":"journal response"}');

  context.api = async (url, args) => {
    assert.equal(url, "/api/journal");
    assert.equal(args[0][0], "limit");
    assert.equal(args[0][1], 500);
    return { data: { entries: [kept.entry] } };
  };
  await context.updateTimeline();
  assert.equal(opened.row.removed, true);
  assert.equal(kept.row.removed, false);
  assert.equal(state.entries.size, 1);
  assert.equal(state.summaries.length, 0);
  assert.equal(state.selected, null);
  assert.equal(state.evidenceRequest, 1);
  assert.equal(detail.textContent, "이 근거 기록은 삭제되었습니다.");

  context.api = async () => ({ data: { entries: [] } });
  await context.updateTimeline();
  assert.equal(kept.row.removed, true);
  assert.equal(state.entries.size, 0);
  assert.equal(state.lastEntry, null);
  assert.equal(element("entry-count").textContent, "");
  assert.equal(detail.textContent, "이 근거 기록은 삭제되었습니다.");
});

test("a missing open record clears the detail and a network error preserves it", async () => {
  const { context, state, element, addEntry } = evidenceTab();
  const opened = addEntry("ev-deleted");
  state.selected = { entry: opened.entry, answer: {} };
  const detail = element("evidence-content");
  detail.append("C:/private");

  context.api = async () => { throw new Error("Offline"); };
  await context.refreshEvidence();
  assert.equal(detail.textContent, "C:/private");

  context.api = async () => { throw Object.assign(new Error("Missing"), { code: "NOT_FOUND" }); };
  await context.refreshEvidence();
  assert.equal(state.selected, null);
  assert.equal(detail.textContent, "이 근거 기록은 삭제되었습니다.");
});
