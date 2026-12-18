// Skip the 30-second events list refresh while the reader has keyboard focus
// or a text selection inside #events-list, or while the tab is hidden.
function eventsListBusy(list) {
  if (!list) return false;
  if (document.hidden) return true;
  if (document.activeElement && list.contains && list.contains(document.activeElement)) {
    return true;
  }
  var sel = typeof window !== "undefined" && window.getSelection ? window.getSelection() : null;
  if (sel && !sel.isCollapsed && sel.rangeCount > 0 && list.contains) {
    var node = sel.anchorNode;
    if (node && list.contains(node)) return true;
  }
  return false;
}

document.addEventListener("htmx:config:request", function (event) {
  var list = event.target;
  if (list && list.id === "events-list" && eventsListBusy(list)) {
    event.preventDefault();
  }
});

document.addEventListener("htmx:before:swap", function (event) {
  var ctx = event.detail && event.detail.ctx;
  if (!ctx || !ctx.sourceElement || ctx.sourceElement.id !== "events-list") return;
  var list = document.getElementById("events-list");
  if (eventsListBusy(list)) event.preventDefault();
});
