// Small progressive enhancements. Every page also works without this file.
(function () {
  "use strict";

  document.addEventListener("click", function (event) {
    var button = event.target.closest("[data-copy]");
    if (!button) return;
    var field = document.querySelector(button.getAttribute("data-copy"));
    if (!field) return;
    var done = function () {
      var label = button.textContent;
      button.textContent = button.getAttribute("data-copied") || "Copied";
      setTimeout(function () { button.textContent = label; }, 1600);
    };
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(field.value).then(done);
    } else {
      field.select();
      document.execCommand("copy");
      done();
    }
  });

  document.addEventListener("change", function (event) {
    var field = event.target;
    if (!field.matches("[data-autosubmit]")) return;
    // A choice that needs more input, such as a custom interval, waits for its button.
    if (field.value === field.getAttribute("data-autosubmit-skip")) {
      var next = field.form.querySelector("input:not([type=hidden])");
      if (next) next.focus();
      return;
    }
    field.form.submit();
  });

  document.addEventListener("submit", function (event) {
    var message = event.target.getAttribute("data-confirm");
    if (message && !window.confirm(message)) event.preventDefault();
  });

  // The live part of the status page replaces itself every few seconds; keep the place in the
  // log so that reading older lines is not interrupted.
  var logScroll = null;
  document.addEventListener("htmx:beforeSwap", function (event) {
    if (event.detail.target.id !== "live") return;
    var log = event.detail.target.querySelector(".log");
    logScroll = log ? log.scrollTop : null;
  });
  document.addEventListener("htmx:afterSettle", function () {
    if (logScroll === null) return;
    var log = document.querySelector("#live .log");
    if (log) log.scrollTop = logScroll;
    logScroll = null;
  });
})();
