// The script of the pages, which the Worker serves at /static/review.js. It
// makes the "Select all" box of a form select each suggestion of that form,
// and it does the copy buttons (`copyButton` in src/pages/format.ts).
//
// A copy button names a CSS selector. The click copies the text of each
// element that the selector names, in the order of the page, with
// COPY_SEPARATOR between two of them: the text content of a `template`, or
// the text of another element. The button then shows "Copied" or
// "Copy failed" for COPY_FEEDBACK_MILLISECONDS.
//
// This file imports nothing, so that the test of the script in Node
// (test/page-script.test.mjs) imports it as it is.

export const COPY_SEPARATOR = "\n\n";
export const COPY_FEEDBACK_MILLISECONDS = 2000;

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
    var source = sources[index];
    parts.push(source.tagName === "TEMPLATE" ? source.content.textContent : source.textContent);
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
`;
