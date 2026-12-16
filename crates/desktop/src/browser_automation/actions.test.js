// The Rust test prepends the actions function.
const assert = require("node:assert/strict");
const window = { innerWidth: 800, innerHeight: 600 };
const document = {};
const getComputedStyle = el => el.style;
class FakeEvent {
  constructor(type, options) { Object.assign(this, options, { type }); }
}
const MouseEvent = FakeEvent, WheelEvent = FakeEvent, DragEvent = FakeEvent, KeyboardEvent = FakeEvent;

function element(selector, left = 0) {
  return {
    events: [], style: {},
    matches(query) { return query.split(",").includes(selector) || (query === ":disabled" && this.disabled); },
    dispatchEvent(event) {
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
  document.elementFromPoint = x => x < 100 ? icon : inner;
  const run = (cmd, args) => actions(cmd, args, id => ({ source, target })[id], assert.fail);
  await run("click", { ref: "source" });
  assert.equal(icon.events.filter(type => type === "click").length, 1);
  assert.deepEqual(source.events, []);
  await run("hover", { ref: "target" });
  assert.ok(inner.events.includes("mousemove"));
  await run("drag", { sourceRef: "source", targetRef: "target" });
  assert.ok(icon.events.includes("dragstart"));
  assert.ok(inner.events.includes("drop"));

  const field = document.activeElement = element("input");
  field.type = "text";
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
  buttons.push(element("button"), { form, disabled: true, matches: () => true }, submitter);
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
