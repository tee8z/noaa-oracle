// Switch between light and dark and remember the choice. head.js applies
// the saved theme before the page paints.
function syncThemeToggle() {
  var button = document.getElementById("theme-toggle");
  if (!button) return;
  var dark = document.documentElement.getAttribute("data-theme") === "dark";
  button.setAttribute("aria-pressed", dark ? "true" : "false");
}

document.addEventListener("DOMContentLoaded", syncThemeToggle);

document.addEventListener("click", function (event) {
  if (!event.target.closest("#theme-toggle")) return;
  var root = document.documentElement;
  var theme = root.getAttribute("data-theme") === "dark" ? "light" : "dark";
  root.setAttribute("data-theme", theme);
  syncThemeToggle();
  try {
    localStorage.setItem("theme", theme);
  } catch (error) {
    // Storage can be blocked or full; the switch still applies to this page.
  }
});
