// The tests of the script of the pages (src/pages/script.ts), for the test
// runner of Node. The runtime of the Worker tests cannot run the text of a
// script, so this test runs it in a context of `node:vm` with a fake of the
// few DOM calls that it makes. The fake clock holds each timer until the test
// runs it, and each answer of `fetch` is a stream that the test writes event
// by event: no test waits for a time.

import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import {
  COPY_FEEDBACK_MILLISECONDS,
  COPY_SEPARATOR,
  LOST_ANSWER_TEXT,
  PROGRESS_MEDIA_TYPE,
  PROGRESS_TITLE,
  SCRIPT,
  UNEXPECTED_ANSWER_TEXT,
} from "../src/pages/script.ts";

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

// An element that the script makes, or the progress panel of a form.
class FakeBox {
  constructor(tagName) {
    this.tagName = tagName;
    this.children = [];
    this.className = "";
    this.hidden = false;
    this.innerHTML = "";
    this.text = "";
  }

  get textContent() {
    return this.text;
  }

  set textContent(value) {
    this.text = value;
    this.children = [];
  }

  appendChild(child) {
    this.children.push(child);
    return child;
  }
}

class FakeForm extends FakeElement {
  constructor(attributes, elements) {
    super("FORM", attributes);
    this.elements = elements;
  }
}

// The form data of the controls that a browser sends: each enabled control
// with a name, and a box only when it is checked.
class FakeFormData {
  constructor(form) {
    this.entries = form.elements
      .filter((control) => control.name !== "" && !control.disabled && (control.type !== "checkbox" || control.checked))
      .map((control) => [control.name, control.value]);
  }

  [Symbol.iterator]() {
    return this.entries[Symbol.iterator]();
  }
}

function control({ type = "checkbox", name = "", value = "", checked = false } = {}) {
  return { type, name, value, checked, disabled: false };
}

const APPLY_ACTION = "/sets/set-x-0123456789ab/pulls/peppy/12/apply-suggestions";
const PANEL_ID = "progress-apply-peppy-12";

function applyForm(elements) {
  return new FakeForm({ action: APPLY_ACTION, "data-progress": PANEL_ID }, elements);
}

// An answer of server-sent events that the test writes.
function eventStream() {
  let controller;
  const stream = new ReadableStream({
    start(streamController) {
      controller = streamController;
    },
  });
  const encoder = new TextEncoder();
  return {
    response: new Response(stream, { status: 200, headers: { "Content-Type": `${PROGRESS_MEDIA_TYPE}; charset=utf-8` } }),
    sendText(text) {
      controller.enqueue(encoder.encode(text));
    },
    send(event) {
      controller.enqueue(encoder.encode(`data: ${JSON.stringify(event)}\n\n`));
    },
    close() {
      controller.close();
    },
  };
}

// The text and the state of each step of the panel.
function stepsOf(panel) {
  return panel.children[1].children.map((step) => [step.textContent, step.className]);
}

// The class, the title and the content of the result of the panel.
function noticeOf(panel) {
  const notice = panel.children[2];
  if (notice === undefined) {
    return null;
  }
  const [title, content] = notice.children;
  return { style: notice.className, title: title.textContent, html: content.innerHTML, text: content.textContent };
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
function loadScript({ selections = {}, clipboard = "accepts", elements = {}, fetch } = {}) {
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
      getElementById(id) {
        return elements[id] ?? null;
      },
      createElement(tagName) {
        return new FakeBox(tagName.toUpperCase());
      },
    },
    navigator,
    Element: FakeElement,
    HTMLInputElement: FakeInput,
    HTMLFormElement: FakeForm,
    FormData: FakeFormData,
    URLSearchParams,
    TextDecoder,
    ...(fetch === undefined ? {} : { fetch }),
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
    submit: (target) => {
      const event = {
        target,
        defaultPrevented: false,
        preventDefault() {
          this.defaultPrevented = true;
        },
      };
      listeners.submit(event);
      return event;
    },
  };
}

// A page with the panel of an apply form, whose `fetch` gives the answers
// in order and records each call.
function applyPage(answers) {
  const panel = new FakeBox("DIV");
  panel.hidden = true;
  const calls = [];
  const page = loadScript({
    elements: { [PANEL_ID]: panel },
    fetch(url, init) {
      calls.push(JSON.parse(JSON.stringify({ url, init })));
      return answers.shift();
    },
  });
  return { page, panel, calls };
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

test("an apply form sends its selection with fetch, shows each step when it comes, then the result", async () => {
  const answer = eventStream();
  const { page, panel, calls } = applyPage([Promise.resolve(answer.response)]);
  const selectAll = control();
  const button = control({ type: "submit" });
  const applied = control({ name: "finding", value: "f_a", checked: true });
  const refused = control({ name: "finding", value: "f_b", checked: true });
  const notSelected = control({ name: "finding", value: "f_c" });
  const form = applyForm([selectAll, button, applied, refused, notSelected]);

  const event = page.submit(form);

  assert.equal(event.defaultPrevented, true);
  assert.deepEqual(calls, [
    {
      url: APPLY_ACTION,
      init: {
        method: "POST",
        credentials: "same-origin",
        headers: { Accept: PROGRESS_MEDIA_TYPE, "Content-Type": "application/x-www-form-urlencoded" },
        body: "finding=f_a&finding=f_b",
      },
    },
  ]);
  assert.deepEqual(form.elements.map((element) => element.disabled), [true, true, true, true, true]);
  assert.equal(panel.hidden, false);
  assert.equal(panel.children[0].textContent, PROGRESS_TITLE);

  answer.send({ type: "step", text: "Check your write access to the repository" });
  await settle();
  assert.deepEqual(stepsOf(panel), [["Check your write access to the repository", "is-running"]]);

  answer.send({ type: "step", text: "Write the commit" });
  await settle();
  assert.deepEqual(stepsOf(panel), [
    ["Check your write access to the repository", "is-done"],
    ["Write the commit", "is-running"],
  ]);
  assert.equal(noticeOf(panel), null);

  answer.send({ type: "result", ok: true, title: "Suggestions applied", html: "<p>The commit</p>", applied: ["f_a"] });
  answer.close();
  await settle();

  assert.deepEqual(stepsOf(panel), [
    ["Check your write access to the repository", "is-done"],
    ["Write the commit", "is-done"],
  ]);
  assert.deepEqual(noticeOf(panel), { style: "notice notice-ok", title: "Suggestions applied", html: "<p>The commit</p>", text: "" });
  assert.deepEqual(
    form.elements.map((element) => [element.disabled, element.checked]),
    [
      [false, false],
      [false, false],
      [true, false],
      [false, true],
      [false, false],
    ],
  );
});

test("a refusal stops the last step, shows the result as an error, and keeps the selection", async () => {
  const answer = eventStream();
  const { page, panel } = applyPage([Promise.resolve(answer.response)]);
  const box = control({ name: "finding", value: "f_a", checked: true });
  const form = applyForm([control({ type: "submit" }), box]);

  page.submit(form);
  answer.send({ type: "step", text: "Compare the lines" });
  answer.send({ type: "result", ok: false, title: "No suggestion applied", html: "<ul><li>A</li></ul>", applied: [] });
  answer.close();
  await settle();

  assert.deepEqual(stepsOf(panel), [["Compare the lines", "is-stopped"]]);
  assert.deepEqual(noticeOf(panel), {
    style: "notice notice-error",
    title: "No suggestion applied",
    html: "<ul><li>A</li></ul>",
    text: "",
  });
  assert.deepEqual([box.disabled, box.checked], [false, true]);
});

test("a second apply starts with an empty panel", async () => {
  const first = eventStream();
  const second = eventStream();
  const { page, panel } = applyPage([Promise.resolve(first.response), Promise.resolve(second.response)]);
  const form = applyForm([control({ name: "finding", value: "f_a", checked: true })]);
  page.submit(form);
  first.send({ type: "step", text: "Write the commit" });
  first.send({ type: "result", ok: false, title: "GitHub fault", html: "<p>fault</p>", applied: [] });
  first.close();
  await settle();

  page.submit(form);
  await settle();

  assert.equal(panel.children.length, 2);
  assert.deepEqual(stepsOf(panel), []);
});

test("the box of an applied suggestion stays disabled after a later apply, and Select all does not send it", async () => {
  const first = eventStream();
  const second = eventStream();
  const third = eventStream();
  const { page, calls } = applyPage([
    Promise.resolve(first.response),
    Promise.resolve(second.response),
    Promise.resolve(third.response),
  ]);
  const selectAll = new FakeInput({ "data-select-all": "" }, null);
  const applied = control({ name: "finding", value: "f_a", checked: true });
  const other = control({ name: "finding", value: "f_b" });
  const form = applyForm([applied, other]);
  selectAll.form = form;
  page.submit(form);
  first.send({ type: "result", ok: true, title: "Suggestions applied", html: "<p>applied</p>", applied: ["f_a"] });
  first.close();
  await settle();

  other.checked = true;
  page.submit(form);
  second.send({ type: "step", text: "Write the commit" });
  second.close();
  await settle();

  assert.deepEqual([applied.disabled, applied.checked], [true, false]);
  assert.equal(other.disabled, false);

  const withSelection = loadScript({ selections: { 'input[type="checkbox"][name="finding"]': [applied, other] } });
  selectAll.checked = true;
  withSelection.change(selectAll);
  page.submit(form);

  assert.deepEqual(
    calls.map((call) => call.init.body),
    ["finding=f_a", "finding=f_b", "finding=f_b"],
  );
});

test("an event that comes in two parts shows when it is whole", async () => {
  const answer = eventStream();
  const { page, panel } = applyPage([Promise.resolve(answer.response)]);
  page.submit(applyForm([control({ name: "finding", value: "f_a", checked: true })]));
  const text = `data: ${JSON.stringify({ type: "step", text: "Write the commit" })}\n\n`;

  answer.sendText(text.slice(0, 20));
  await settle();
  assert.deepEqual(stepsOf(panel), []);

  answer.sendText(text.slice(20));
  await settle();
  assert.deepEqual(stepsOf(panel), [["Write the commit", "is-running"]]);
});

test("an answer that ends with no result tells that the connection stopped, and enables the controls", async () => {
  const answer = eventStream();
  const { page, panel } = applyPage([Promise.resolve(answer.response)]);
  const box = control({ name: "finding", value: "f_a", checked: true });
  page.submit(applyForm([box]));

  answer.send({ type: "step", text: "Move the branch to the commit" });
  answer.close();
  await settle();

  assert.deepEqual(stepsOf(panel), [["Move the branch to the commit", "is-stopped"]]);
  assert.deepEqual(noticeOf(panel), { style: "notice notice-error", title: "No result", html: "", text: LOST_ANSWER_TEXT });
  assert.deepEqual([box.disabled, box.checked], [false, true]);
});

test("a fetch that fails tells that the connection stopped", async () => {
  const { page, panel } = applyPage([Promise.reject(new TypeError("Failed to fetch"))]);
  const box = control({ name: "finding", value: "f_a", checked: true });
  page.submit(applyForm([box]));
  await settle();

  assert.deepEqual(stepsOf(panel), []);
  assert.equal(noticeOf(panel).text, LOST_ANSWER_TEXT);
  assert.equal(box.disabled, false);
});

test("an answer that is not events tells its HTTP status", async () => {
  const answer = new Response("The service had an internal fault.", { status: 500, headers: { "Content-Type": "text/plain" } });
  const { page, panel } = applyPage([Promise.resolve(answer)]);
  page.submit(applyForm([control({ name: "finding", value: "f_a", checked: true })]));
  await settle();

  assert.deepEqual(noticeOf(panel), {
    style: "notice notice-error",
    title: "No result",
    html: "",
    text: `${UNEXPECTED_ANSWER_TEXT}500.`,
  });
});

test("a form with no progress panel, or a browser with no fetch, sends the form as a page does", () => {
  const { page } = applyPage([]);
  const noPanelAttribute = new FakeForm({ action: APPLY_ACTION }, []);
  const unknownPanel = new FakeForm({ action: APPLY_ACTION, "data-progress": "progress-other" }, []);
  const panel = new FakeBox("DIV");
  const noFetch = loadScript({ elements: { [PANEL_ID]: panel } });

  assert.equal(page.submit(noPanelAttribute).defaultPrevented, false);
  assert.equal(page.submit(unknownPanel).defaultPrevented, false);
  assert.equal(page.submit(new FakeElement("DIV")).defaultPrevented, false);
  assert.equal(noFetch.submit(applyForm([])).defaultPrevented, false);
  assert.deepEqual(panel.children, []);
});
