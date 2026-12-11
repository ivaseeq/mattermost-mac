const { readFileSync } = require("node:fs");
const { runInNewContext } = require("node:vm");
const { resolve } = require("node:path");
const { test } = require("node:test");
const assert = require("node:assert/strict");

const script = readFileSync(resolve(__dirname, "../launcher/launcher.js"), "utf8");

function launcher(invoke) {
  const button = { disabled: false };
  const status = { textContent: "" };
  const handlers = {};
  const input = {
    value: "", focused: false,
    focus() { this.focused = true; },
    addEventListener(name, callback) { handlers[name] = callback; },
  };
  const form = {
    querySelector() { return button; },
    addEventListener(name, callback) { handlers[name] = callback; },
  };
  const providers = { value: "", addEventListener(_name, cb) { handlers.editProviders = cb; } };
  const elements = { "#identity-providers": providers, "#workspace-form": form, "#status": status, "#server-address": input };
  runInNewContext(script, {
    document: { querySelector: (key) => elements[key] },
    launcherText: { empty: "Enter your workspace address.", opening: "Opening…", open: "Open workspace", failed: "Couldn’t open the workspace." },
    window: { __TAURI__: { core: { invoke } } },
  });
  return {
    input, button, status, providers,
    editProviders(value) { providers.value = value; handlers.editProviders(); },
    change() { handlers.change(); },
    edit(value) { input.value = value; handlers.input(); },
    submit() { return handlers.submit({ preventDefault() {} }); },
  };
}

test("a delayed remembered address preserves a deliberate edit, including clearing the field", async () => {
  let finish;
  const pending = new Promise((resolve) => { finish = resolve; });
  const view = launcher(() => pending);
  view.edit("https://other.example");
  view.edit("");
  finish("https://saved.example");
  await new Promise(setImmediate);
  assert.equal(view.input.value, "");
});

test("only one open request runs at once, a failed request can be corrected", async () => {
  const opens = [];
  let rejectFirst;
  const view = launcher((command, args) => {
    if (command === "remembered_workspace") return Promise.resolve(null);
    if (command === "remembered_identity_providers") return Promise.resolve([]);
    assert.equal(command, "open_workspace");
    opens.push(args.address);
    if (opens.length === 1) return new Promise((_, reject) => { rejectFirst = reject; });
    return Promise.resolve();
  });
  view.edit(" http://wrong.example ");
  const first = view.submit();
  await view.submit();
  await new Promise(setImmediate);
  rejectFirst("Use HTTPS for remote workspaces.");
  await first;
  assert.equal(view.status.textContent, "Use HTTPS for remote workspaces.");
  assert.equal(view.input.focused, true);
  assert.equal(view.button.disabled, false);
  view.edit("https://chat.example/company");
  await view.submit();
  assert.deepEqual(opens, ["http://wrong.example", "https://chat.example/company"]);
  assert.equal(view.status.textContent, "");
});

test("changing workspace clears prior trust and ignores a late origin list", async () => {
  let finishOld;
  let opened;
  const view = launcher((command, args) => {
    if (command === "remembered_workspace") return Promise.resolve(null);
    if (command === "remembered_identity_providers") {
      if (args.address === "https://first.example") return new Promise((resolve) => { finishOld = resolve; });
      return Promise.resolve(["https://second-login.example"]);
    }
    opened = [...args.identityProviders];
    return Promise.resolve();
  });
  view.edit("https://first.example");
  view.change();
  view.edit("https://second.example");
  view.change();
  finishOld(["https://first-login.example"]);
  await new Promise(setImmediate);
  assert.equal(view.providers.value, "https://second-login.example");
  view.editProviders("");
  await view.submit();
  assert.deepEqual(opened, []);
});
