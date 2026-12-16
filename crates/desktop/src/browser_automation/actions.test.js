// The Rust test prepends the actions function.
const assert = require("node:assert/strict");
const window = { innerWidth: 800, innerHeight: 600 };
const document = {};
const getComputedStyle = el => el.style;
class FakeEvent {
  constructor(type, options) { Object.assign(this, options, { type }); }
}
const InputEvent = FakeEvent;
const MouseEvent = FakeEvent, WheelEvent = FakeEvent, DragEvent = FakeEvent, KeyboardEvent = FakeEvent;

const entries = [];
function element(selector, left = 0) {
  return {
    events: [], style: {},
    matches(query) { return query.split(",").includes(selector) || (query === ":disabled" && this.disabled); },
    dispatchEvent(event) {
      if (event.type === "pointerenter" || event.type === "mouseenter") {
        assert.equal(event.bubbles, false);
        entries.push([selector, event.type]);
      } else if (/^(pointer|mouse)(over|move)$/.test(event.type)) {
        assert.equal(event.bubbles, true);
      }
      this.events.push(event.type);
      return event.type !== this.prevent;
    },
    click() { this.events.push("click"); },
    closest() { return null; },
    contains(hit) { return hit === this.child || hit === this; },
    getBoundingClientRect() { return { left, top: 0, width: 20, height: 20 }; },
  };
}

(async () => {
  const source = element("button"), target = element("div", 100);
  const icon = source.child = element("span"), inner = target.child = element("span");
  icon.parentElement = source;
  inner.parentElement = element("strong");
  inner.parentElement.parentElement = target;
  target.parentElement = element("body");
  document.documentElement = target.parentElement.parentElement = element("html");
  document.elementFromPoint = x => x < 100 ? icon : inner;
  const run = (cmd, args) => actions(cmd, args, id => ({ source, target })[id], assert.fail);
  const prepare = (cmd, args) => actions(cmd, args, id => ({ source, target })[id], assert.fail, true);
  for (const command of ["click", "hover"]) {
    assert.deepEqual(await prepare(command, { ref: "source" }), { ref: "source", x: 10, y: 10 });
  }
  assert.deepEqual(await prepare("drag", { sourceRef: "source", targetRef: "target" }),
    { sourceRef: "source", targetRef: "target", sourceX: 10, sourceY: 10, targetX: 110, targetY: 10 });
  for (const el of [icon, inner, source, target]) assert.deepEqual(el.events, []);
  await run("click", { ref: "source" });
  assert.equal(icon.events.filter(type => type === "click").length, 1);
  assert.deepEqual(source.events, ["pointerenter", "mouseenter"]);
  entries.length = 0;
  await run("hover", { ref: "target" });
  assert.deepEqual(entries, ["html", "body", "div", "strong", "span"].flatMap(selector =>
    [[selector, "pointerenter"], [selector, "mouseenter"]]));
  assert.deepEqual(inner.events, ["pointerover", "mouseover", "pointerenter", "mouseenter", "pointermove", "mousemove"]);

  const replies = [], listeners = new Map();
  window.ipc = { postMessage(body) { replies.push(JSON.parse(body)); } };
  window.addEventListener = (type, listener) => listeners.set(type, listener);
  window.removeEventListener = (type, listener) => {
    assert.equal(listeners.get(type), listener);
    listeners.delete(type);
  };
  init();
  const runtime = window.__PASEO_BROWSER_AUTOMATION__;
  runtime.refs.set("@e1", target);
  target.isConnected = true;
  runtime.fingerprintMatches = () => true;
  const trusted = { isTrusted: true, clientX: 110, clientY: 10, composedPath: () => [inner, target] };
  for (const type of ["pointermove", "mousemove", null]) {
    inner.events = [];
    await prepareHover();
    assert.deepEqual(replies.pop().result, { ref: "@e1", x: 110, y: 10 });
    const moved = listeners.get("pointermove");
    moved({ ...trusted, isTrusted: false });
    moved({ ...trusted, composedPath: () => [icon, source] });
    moved({ ...trusted, clientX: 500 });
    assert.deepEqual(replies, []);
    // The host can have queued a fallback before the move IPC arrives.
    const fallback = fallbackHover();
    if (type) {
      listeners.get(type)(trusted);
      const ack = replies.pop();
      assert.equal(ack.callId, "move");
      assert.equal(ack.hoverDelivered, true);
    }
    await fallback;
    assert.deepEqual(replies.pop().result, { ref: "@e1", x: 110, y: 10 });
    assert.deepEqual(inner.events, type ? [] :
      ["pointerover", "mouseover", "pointerenter", "mouseenter", "pointermove", "mousemove"]);
    assert.ok(!listeners.has("pointermove") && !listeners.has("mousemove"));
  }
  await run("drag", { sourceRef: "source", targetRef: "target" });
  assert.ok(icon.events.includes("dragstart"));
  assert.ok(inner.events.includes("drop"));

  const field = document.activeElement = element("input");
  field.type = "text";
  field.value = "abc";
  field.focus = options => { assert.equal(options.preventScroll, true); document.activeElement = field; };
  field.getRootNode = () => document;
  let caret;
  field.setSelectionRange = (...args) => { caret = args; };
  document.activeElement = null;
  field.child = icon;
  const typed = await actions("type", { ref: "field", text: "!" }, () => field, assert.fail, true);
  assert.deepEqual(typed, { ref: "field", x: 10, y: 10 });
  assert.deepEqual(caret, [3, 3]);
  assert.equal(field.value, "abc");
  assert.deepEqual(await prepare("keypress", { key: "Enter" }), { key: "Enter" });
  assert.deepEqual(field.events, []);
  const buttons = [];
  const form = field.form = {
    elements: [field], getRootNode: () => ({ querySelectorAll: () => buttons }),
    requestSubmit() { field.events.push("submit"); },
  };
  const press = key => run("keypress", { key });
  await press("Enter");
  assert.ok(field.events.includes("submit"));
  field.events = [];
  form.elements.push(field);
  await press("Enter");
  assert.ok(!field.events.includes("submit"));
  const submitter = element("input[type=image]");
  submitter.form = form;
  const first = Object.assign(element("button"), { form, disabled: true });
  buttons.push(element("button"), first, submitter);
  form.elements.pop();
  await press("Enter");
  assert.deepEqual(first.events, []);
  assert.deepEqual(submitter.events, []);
  assert.ok(!field.events.includes("submit"));
  buttons.splice(1, 1);
  await press("Enter");
  field.prevent = "keydown";
  await press("Enter");
  assert.deepEqual(submitter.events, ["click"]);

  for (const control of ["button", "input[type=checkbox]", "input[type=radio]", "summary", "[role=button]"]) {
    const active = document.activeElement = element(control);
    await press("Space");
    assert.deepEqual(active.events, ["keydown", "keypress", "keyup", "click"]);
    active.prevent = "keyup";
    await press("Space");
    assert.equal(active.events.at(-1), "keyup");
  }

  const input = document.activeElement = element("input");
  input.ownerDocument = document;
  input.value = "";
  await press("𠮷");
  assert.equal(input.value, "𠮷");
  await press("Shift+𐐨");
  assert.equal(input.value, "𠮷𐐀");
  await press("ab");
  assert.equal(input.value, "𠮷𐐀");

  const scrolls = [];
  document.elementFromPoint = (x, y) => {
    assert.deepEqual([x, y], [400, 300]);
    return inner;
  };
  inner.parentElement = {
    style: { overflowY: "auto" }, scrollHeight: 200, clientHeight: 100,
    scrollBy: (...delta) => scrolls.push(["panel", ...delta]),
  };
  document.scrollingElement = { scrollBy: (...delta) => scrolls.push(["page", ...delta]) };
  await run("scroll", { deltaX: 0, deltaY: 40 });
  assert.equal(inner.events.at(-1), "wheel");
  await run("scroll", { deltaX: 30, deltaY: 0 });
  inner.prevent = "wheel";
  await run("scroll", { deltaX: 0, deltaY: 40 });
  assert.deepEqual(scrolls, [["panel", 0, 40], ["page", 30, 0]]);
})().catch(error => { console.error(error); process.exitCode = 1; });
