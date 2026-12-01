// The script of the pages, which the Worker serves at /static/review.js. It
// makes the "Select all" box of a form select each suggestion of that form.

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
`;
