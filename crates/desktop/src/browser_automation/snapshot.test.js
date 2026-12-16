// Run with the snapshot function prepended by the Rust test.
const assert = require("node:assert/strict");

class Element {
  constructor(tagName, textContent) {
    this.tagName = tagName;
    this.textContent = textContent;
    this.childNodes = [];
    this.isConnected = true;
  }
  getAttribute() { return null; }
  hasAttribute() { return false; }
  closest() { return null; }
  getBoundingClientRect() { return { width: 20, height: 20 }; }
}
const HTMLElement = Element;
const Node = { TEXT_NODE: 3 };
const window = { getComputedStyle: () => ({ opacity: 1 }) };
const location = { href: "https://example.com/form" };
const button = new Element("button", "Save changes");
const text = { nodeType: Node.TEXT_NODE, textContent: "Connected as Maya" };
const document = {
  title: "Fixture",
  body: { childNodes: [new Element("h1", "Settings"), text, button, { nodeType: 8 }] },
};

(async () => {
  const runtime = { refs: new Map() };
  // Hierarchical ARIA YAML fixture from Paseo snapshot-engine.test.ts.
  assert.deepEqual(await snapshot({}, runtime), {
    url: location.href,
    title: "Fixture",
    format: "aria-yaml",
    snapshot: [
      '- document "Fixture"',
      '  - heading "Settings" [level=1]',
      '  - text: "Connected as Maya"',
      '  - button "Save changes" [ref=@e1]',
    ].join("\n"),
    truncated: false,
    stats: { nodeCount: 4, refCount: 1, textLength: 119, iframeCount: 0, maxDepth: 1 },
  });
  assert.equal(runtime.refs.get("@e1"), button);
  assert.equal(runtime.fingerprintMatches("@e1", button), true);
  button.textContent = "Delete";
  assert.equal(runtime.fingerprintMatches("@e1", button), false);

  document.body.childNodes = [{ ...text, textContent: "A".repeat(81_000) }];
  const capped = await snapshot({}, runtime);
  assert.equal(runtime.refs.size, 0);
  assert.equal(capped.truncated, true);
  assert.ok(capped.stats.textLength <= 80_000);
  assert.ok(capped.snapshot.endsWith('- text: "Snapshot truncated."'));

  document.body.childNodes = Array.from({ length: 501 }, () => new Element("button", "Save"));
  const many = await snapshot({}, runtime);
  assert.equal(many.stats.refCount, 500);
  assert.ok(many.snapshot.includes("[ref=@e500]"));
  assert.equal(many.truncated, true);
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
