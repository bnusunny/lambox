// Copy buttons and the quick-start terminal demo. The page works without this file.
(function () {
  "use strict";
  var reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  // Copy buttons: the text to copy is the data-copy attribute, or the sibling <pre>'s text.
  document.querySelectorAll("button.copy").forEach(function (b) {
    if (!navigator.clipboard) return;
    b.hidden = false;
    b.addEventListener("click", function () {
      var text = b.getAttribute("data-copy");
      if (text === null) {
        var pre = b.parentNode.querySelector("pre");
        text = pre ? pre.getAttribute("data-copy") || pre.textContent : "";
      }
      navigator.clipboard.writeText(text).then(function () {
        var old = b.textContent;
        b.textContent = "Copied";
        setTimeout(function () { b.textContent = old; }, 1500);
      }, function () { b.textContent = "Press Ctrl+C"; });
    });
  });

  // Terminal demo: types the quick-start commands once, then stops. Pause/Play and Replay control it.
  var term = document.getElementById("demo");
  if (!term) return;
  var pre = term.querySelector("pre");
  var btn = term.querySelector("button");
  var lines = Array.prototype.slice.call(pre.querySelectorAll(".l"));
  var full = lines.map(function (l) { return l.innerHTML; });
  var texts = lines.map(function (l) { return l.textContent; });
  var li = 0, ci = 0, timer = null, paused = false;
  var caret = '<span class="caret" aria-hidden="true"></span>';

  // The accessible name always matches the visible text.
  function setBtn(t) { btn.textContent = t; btn.setAttribute("aria-label", t + " the demo"); }
  function showAll() {
    lines.forEach(function (l, i) { l.innerHTML = full[i]; l.hidden = false; });
    term.classList.add("done");
    setBtn("Replay");
  }
  function render() {
    lines.forEach(function (l, i) {
      if (i < li) { l.innerHTML = full[i]; l.hidden = false; }
      else if (i === li) { l.hidden = false; l.innerHTML = partial(i, ci) + caret; }
      else { l.hidden = true; }
    });
  }
  // Show the first n characters of line i, keeping its markup (spans for prompt and comment).
  function partial(i, n) {
    var tmp = document.createElement("div");
    tmp.innerHTML = full[i];
    var left = n;
    (function walk(node) {
      Array.prototype.slice.call(node.childNodes).forEach(function (c) {
        if (c.nodeType === 3) {
          if (left <= 0) c.nodeValue = "";
          else if (c.nodeValue.length > left) { c.nodeValue = c.nodeValue.slice(0, left); left = 0; }
          else left -= c.nodeValue.length;
        } else walk(c);
      });
    })(tmp);
    return tmp.innerHTML;
  }
  function tick() {
    if (paused) return;
    if (li >= lines.length) { render(); showAll(); return; }
    ci += 2;
    if (ci >= texts[li].length) { li++; ci = 0; render(); timer = setTimeout(tick, 380); return; }
    render();
    timer = setTimeout(tick, 22);
  }
  function start() {
    clearTimeout(timer);
    paused = false; li = 0; ci = 0;
    term.classList.remove("done", "paused");
    setBtn("Pause");
    tick();
  }
  btn.hidden = false;
  btn.addEventListener("click", function () {
    if (term.classList.contains("done")) { start(); return; }
    if (paused) {
      paused = false; term.classList.remove("paused"); setBtn("Pause"); tick();
    } else {
      paused = true; clearTimeout(timer); term.classList.add("paused"); setBtn("Play");
    }
  });
  if (reduce) showAll(); else start();
})();
