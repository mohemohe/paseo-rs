// The Rust test prepends the generated upload script as run().
const assert = require("node:assert/strict");
const replies = [], document = {};
const window = { addEventListener() {}, ipc: { postMessage(s) { replies.push(JSON.parse(s)); } } };
class DataTransfer {
  files = [];
  items = { add: file => this.files.push(file) };
}
class File {
  constructor([bytes], name, { type }) { Object.assign(this, { bytes, name, type }); }
}
(async () => {
  await run();
  assert.equal(replies.pop().error.code, "browser_stale_ref");
  const runtime = window.__PASEO_BROWSER_AUTOMATION__;
  const events = [];
  const input = {
    localName: "input", type: "text", isConnected: true,
    dispatchEvent(event) { events.push([event.type, event.bubbles, this.files.length]); },
  };
  runtime.refs.set("@e1", input);
  runtime.fingerprintMatches = () => true;
  await run();
  assert.equal(replies.pop().error.code, "browser_unsupported");
  assert.equal(input.files, undefined);
  input.type = "file";
  await run();
  assert.equal(replies.pop().ok, true);
  assert.deepEqual(input.files.map(file => [file.name, file.type, [...file.bytes]]), [
    ["a.png", "image/png", [0, 255]], ["b", "", [65]]
  ]);
  assert.deepEqual(events, [["input", true, 2], ["change", true, 2]]);
})().catch(error => { console.error(error); process.exitCode = 1; });
