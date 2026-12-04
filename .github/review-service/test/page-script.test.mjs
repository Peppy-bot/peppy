// The tests of the script of the pages (src/pages/script.ts), for the test
// runner of Node. The runtime of the Worker tests cannot run the text of a
// script, so this test runs it in a context of `node:vm` with a fake of the
// few DOM calls that it makes. The fake clock holds each timer until the test
// runs it: no test waits for a time.

import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import { COPY_FEEDBACK_MILLISECONDS, COPY_SEPARATOR, SCRIPT } from "../src/pages/script.ts";

class FakeElement {
  constructor(tagName, attributes = {}) {
    this.tagName = tagName;
    this.attributes = new Map(Object.entries(attributes));
    this.textContent = "";
  }

  hasAttribute(name) {
    return this.attributes.has(name);
  }

  getAttribute(name) {
    return this.attributes.get(name) ?? null;
  }

  setAttribute(name, value) {
    this.attributes.set(name, String(value));
  }

  // The script asks for the copy button that holds the target of a click.
  closest(selector) {
    assert.equal(selector, "button[data-copy-selector]");
    return this.tagName === "BUTTON" && this.hasAttribute("data-copy-selector") ? this : null;
  }
}

class FakeInput extends FakeElement {
  constructor(attributes, form) {
    super("INPUT", attributes);
    this.form = form;
    this.checked = false;
  }
}

function template(text) {
  const element = new FakeElement("TEMPLATE");
  element.content = { textContent: text };
  return element;
}

function copyButton(label, selector) {
  const button = new FakeElement("BUTTON", { "data-copy-selector": selector });
  button.textContent = label;
  return button;
}

// Runs the script with a document whose `querySelectorAll` gives the
// elements of `selections` for each selector.
function loadScript({ selections = {}, clipboard = "accepts" } = {}) {
  const listeners = {};
  const copied = [];
  const timers = new Map();
  let nextTimer = 1;
  const navigator = {};
  if (clipboard !== "absent") {
    navigator.clipboard = {
      writeText(text) {
        copied.push(text);
        return clipboard === "accepts" ? Promise.resolve() : Promise.reject(new Error("refused"));
      },
    };
  }
  const context = vm.createContext({
    document: {
      addEventListener(type, listener) {
        listeners[type] = listener;
      },
      querySelectorAll(selector) {
        return selections[selector] ?? [];
      },
    },
    navigator,
    Element: FakeElement,
    HTMLInputElement: FakeInput,
    setTimeout(callback, delay) {
      const id = nextTimer;
      nextTimer += 1;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
  });
  vm.runInContext(SCRIPT, context);
  return {
    copied,
    timers,
    click: (target) => listeners.click({ target }),
    change: (target) => listeners.change({ target }),
  };
}

// Lets the promise of the clipboard settle. It waits for no time.
function settle() {
  return new Promise((resolve) => setImmediate(resolve));
}

test("a copy button copies the content of each template that its selector names, in order, with the separator", async () => {
  const selector = "#findings .comment-card > template.finding-markdown";
  const page = loadScript({ selections: { [selector]: [template("### first"), template("### second")] } });
  const button = copyButton("Copy all open findings", selector);

  page.click(button);
  await settle();

  assert.deepEqual(page.copied, [`### first${COPY_SEPARATOR}### second`]);
  assert.equal(button.textContent, "Copied");
  const [timer] = page.timers.values();
  assert.equal(timer.delay, COPY_FEEDBACK_MILLISECONDS);
  timer.callback();
  assert.equal(button.textContent, "Copy all open findings");
});

test("a copy button copies the text of an element that is not a template", async () => {
  const token = new FakeElement("CODE");
  token.textContent = "ocr_token";
  const page = loadScript({ selections: { "#new-token": [token] } });

  page.click(copyButton("Copy the token", "#new-token"));
  await settle();

  assert.deepEqual(page.copied, ["ocr_token"]);
});

test("a second click starts the time of the feedback again and keeps the label of the button", async () => {
  const page = loadScript({ selections: { "#a": [template("text")] } });
  const button = copyButton("Copy", "#a");

  page.click(button);
  await settle();
  page.click(button);
  await settle();

  assert.equal(page.timers.size, 1);
  assert.equal(button.textContent, "Copied");
  [...page.timers.values()][0].callback();
  assert.equal(button.textContent, "Copy");
});

test("a copy button tells when the browser refuses the copy, or has no clipboard", async () => {
  const refused = loadScript({ selections: { "#a": [template("text")] }, clipboard: "refuses" });
  const refusedButton = copyButton("Copy", "#a");
  refused.click(refusedButton);
  await settle();

  const absent = loadScript({ selections: { "#a": [template("text")] }, clipboard: "absent" });
  const absentButton = copyButton("Copy", "#a");
  absent.click(absentButton);

  assert.equal(refusedButton.textContent, "Copy failed");
  assert.equal(absentButton.textContent, "Copy failed");
  assert.deepEqual(absent.copied, []);
});

test("a click outside a copy button copies nothing", async () => {
  const page = loadScript();

  page.click(new FakeElement("A"));
  page.click({ nodeType: 3 });
  await settle();

  assert.deepEqual(page.copied, []);
});

test("the Select all box selects each suggestion of its form, and no suggestion of another form", () => {
  const form = {};
  const otherForm = {};
  const box = new FakeInput({ "data-select-all": "" }, form);
  const ofForm = new FakeInput({ name: "finding" }, form);
  const ofOtherForm = new FakeInput({ name: "finding" }, otherForm);
  const page = loadScript({ selections: { 'input[type="checkbox"][name="finding"]': [ofForm, ofOtherForm] } });

  box.checked = true;
  page.change(box);

  assert.equal(ofForm.checked, true);
  assert.equal(ofOtherForm.checked, false);
});
