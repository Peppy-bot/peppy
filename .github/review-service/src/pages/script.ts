// The script of the pages, which the Worker serves at /static/review.js. It
// makes the "Select all" box of a form select each suggestion of that form,
// it does the copy buttons (`copyButton` in src/pages/format.ts), and it
// shows the progress of an apply of suggestions.
//
// A copy button names a CSS selector of `template` elements. The click
// copies the text content of each template that the selector names, in the
// order of the page, with COPY_SEPARATOR between two of them. The button then
// shows "Copied" or "Copy failed" for COPY_FEEDBACK_MILLISECONDS.
//
// A form with the attribute `data-progress` names the element of its
// progress panel. The script sends the form with `fetch` and asks for the
// answer as server-sent events (src/progress.ts). While the service works,
// the panel shows each step that the service started, and then the result.
// The controls of the form stay disabled until the result. After the result,
// the boxes of the applied suggestions stay disabled, also after a later
// apply, so that the user cannot send them again. A browser with no `fetch` or no `TextDecoder` sends the
// form as a page does, and the service answers with a page.
//
// This file imports nothing, so that the test of the script in Node
// (test/page-script.test.mjs) imports it as it is.

export const COPY_SEPARATOR = "\n\n";
export const COPY_FEEDBACK_MILLISECONDS = 2000;
export const PROGRESS_MEDIA_TYPE = "text/event-stream";
export const PROGRESS_TITLE = "Applying the selected suggestions";
export const LOST_ANSWER_TEXT =
  "The connection to the service stopped before the result. The service can have applied suggestions: " +
  "load the page again to see their state.";
export const UNEXPECTED_ANSWER_TEXT = "The service gave no result. Its answer has the HTTP status ";

export const SCRIPT = `"use strict";
document.addEventListener("change", function (event) {
  var box = event.target;
  if (!(box instanceof HTMLInputElement) || !box.hasAttribute("data-select-all") || box.form === null) {
    return;
  }
  var suggestions = document.querySelectorAll('input[type="checkbox"][name="finding"]');
  for (var index = 0; index < suggestions.length; index += 1) {
    if (suggestions[index].form === box.form) {
      suggestions[index].checked = box.checked;
    }
  }
});

var copyTimers = new WeakMap();

function copiedText(selector) {
  var parts = [];
  var sources = document.querySelectorAll(selector);
  for (var index = 0; index < sources.length; index += 1) {
    parts.push(sources[index].content.textContent);
  }
  return parts.join(${JSON.stringify(COPY_SEPARATOR)});
}

function showCopyResult(button, text) {
  if (!button.hasAttribute("data-copy-label")) {
    button.setAttribute("data-copy-label", button.textContent);
  }
  button.textContent = text;
  clearTimeout(copyTimers.get(button));
  copyTimers.set(button, setTimeout(function () {
    button.textContent = button.getAttribute("data-copy-label");
  }, ${COPY_FEEDBACK_MILLISECONDS}));
}

document.addEventListener("click", function (event) {
  var target = event.target;
  if (!(target instanceof Element)) {
    return;
  }
  var button = target.closest("button[data-copy-selector]");
  if (button === null) {
    return;
  }
  if (!navigator.clipboard) {
    showCopyResult(button, "Copy failed");
    return;
  }
  var text = copiedText(button.getAttribute("data-copy-selector"));
  navigator.clipboard.writeText(text).then(
    function () { showCopyResult(button, "Copied"); },
    function () { showCopyResult(button, "Copy failed"); }
  );
});
function progressView(panel) {
  panel.textContent = "";
  panel.hidden = false;
  var title = document.createElement("p");
  title.textContent = ${JSON.stringify(PROGRESS_TITLE)};
  var steps = document.createElement("ol");
  steps.className = "progress-steps";
  panel.appendChild(title);
  panel.appendChild(steps);
  var current = null;
  function endStep(state) {
    if (current !== null) {
      current.className = state;
      current = null;
    }
  }
  function notice(style, heading, fill) {
    var box = document.createElement("div");
    box.className = "notice " + style;
    var strong = document.createElement("strong");
    strong.textContent = heading;
    var content = document.createElement("div");
    fill(content);
    box.appendChild(strong);
    box.appendChild(content);
    panel.appendChild(box);
  }
  return {
    step: function (text) {
      endStep("is-done");
      current = document.createElement("li");
      current.className = "is-running";
      current.textContent = text;
      steps.appendChild(current);
    },
    result: function (result) {
      endStep(result.ok ? "is-done" : "is-stopped");
      notice(result.ok ? "notice-ok" : "notice-error", result.title, function (content) {
        content.innerHTML = result.html;
      });
    },
    fail: function (text) {
      endStep("is-stopped");
      notice("notice-error", "No result", function (content) {
        content.textContent = text;
      });
    }
  };
}

// Reads the events of the answer and gives them to the view. Gives the
// result event, or null when the answer ends with no result.
function readProgress(response, view) {
  var type = response.headers.get("Content-Type") || "";
  if (type.indexOf(${JSON.stringify(PROGRESS_MEDIA_TYPE)}) !== 0 || response.body === null) {
    view.fail(${JSON.stringify(UNEXPECTED_ANSWER_TEXT)} + response.status + ".");
    return Promise.resolve(null);
  }
  var reader = response.body.getReader();
  var decoder = new TextDecoder();
  var buffer = "";
  var result = null;
  function readNext() {
    return reader.read().then(function (chunk) {
      buffer += decoder.decode(chunk.value, { stream: !chunk.done });
      var blocks = buffer.split("\\n\\n");
      buffer = blocks.pop();
      for (var index = 0; index < blocks.length; index += 1) {
        if (blocks[index].indexOf("data: ") !== 0) {
          continue;
        }
        var event = JSON.parse(blocks[index].slice(6));
        if (event.type === "step") {
          view.step(event.text);
        } else if (event.type === "result") {
          result = event;
          view.result(event);
        }
      }
      if (!chunk.done) {
        return readNext();
      }
      if (result === null) {
        view.fail(${JSON.stringify(LOST_ANSWER_TEXT)});
      }
      return result;
    });
  }
  return readNext();
}

// The boxes of the suggestions that an apply of this page applied. They stay
// disabled after each later apply too.
var appliedControls = new WeakSet();

function setControlsDisabled(form, isDisabled) {
  for (var index = 0; index < form.elements.length; index += 1) {
    var control = form.elements[index];
    control.disabled = isDisabled || appliedControls.has(control);
  }
}

// Unchecks and disables the box of each applied suggestion.
function lockApplied(form, applied) {
  for (var index = 0; index < form.elements.length; index += 1) {
    var control = form.elements[index];
    if (control.name === "finding" && applied.indexOf(control.value) !== -1) {
      appliedControls.add(control);
      control.checked = false;
      control.disabled = true;
    }
  }
}

function sendWithProgress(form, panel) {
  var body = new URLSearchParams(new FormData(form)).toString();
  setControlsDisabled(form, true);
  var view = progressView(panel);
  fetch(form.getAttribute("action"), {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Accept": ${JSON.stringify(PROGRESS_MEDIA_TYPE)},
      "Content-Type": "application/x-www-form-urlencoded"
    },
    body: body
  })
    .then(function (response) {
      return readProgress(response, view);
    })
    .then(null, function () {
      view.fail(${JSON.stringify(LOST_ANSWER_TEXT)});
      return null;
    })
    .then(function (result) {
      setControlsDisabled(form, false);
      lockApplied(form, result === null ? [] : result.applied);
    });
}

document.addEventListener("submit", function (event) {
  var form = event.target;
  if (!(form instanceof HTMLFormElement) || !form.hasAttribute("data-progress")) {
    return;
  }
  var panel = document.getElementById(form.getAttribute("data-progress"));
  if (panel === null || typeof fetch !== "function" || typeof TextDecoder !== "function") {
    return;
  }
  event.preventDefault();
  sendWithProgress(form, panel);
});
`;
