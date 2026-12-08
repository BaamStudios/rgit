// SPDX-License-Identifier: MIT
// rgit website: tabs, copy buttons, metric switch, bar reveal. No dependencies.
// The page is complete without this file; it only adds interaction.
(function () {
  "use strict";
  document.documentElement.classList.add("js");

  // ---- tabs (WAI-ARIA tabs pattern, arrow keys move focus and selection)
  document.querySelectorAll("[data-tabs]").forEach(function (root) {
    var tabs = Array.prototype.slice.call(root.querySelectorAll(':scope > .tablist > [role="tab"]'));
    function select(tab, focus) {
      tabs.forEach(function (t) {
        var on = t === tab;
        t.setAttribute("aria-selected", on ? "true" : "false");
        t.tabIndex = on ? 0 : -1;
        var panel = document.getElementById(t.getAttribute("aria-controls"));
        if (panel) {
          panel.hidden = !on;
          if (on) reveal(panel);
        }
      });
      if (focus) tab.focus();
    }
    tabs.forEach(function (tab, i) {
      tab.addEventListener("click", function () { select(tab, false); });
      tab.addEventListener("keydown", function (e) {
        var next = null;
        if (e.key === "ArrowRight") next = tabs[(i + 1) % tabs.length];
        else if (e.key === "ArrowLeft") next = tabs[(i - 1 + tabs.length) % tabs.length];
        else if (e.key === "Home") next = tabs[0];
        else if (e.key === "End") next = tabs[tabs.length - 1];
        if (next) { e.preventDefault(); select(next, true); }
      });
    });
  });

  // ---- copy buttons on command boxes
  var ICON_COPY = '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V6a2 2 0 012-2h9"/></svg>';
  var ICON_DONE = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12.5l4.500 4.500L19 7.500"/></svg>';
  document.querySelectorAll("pre[data-copy]").forEach(function (pre) {
    if (!navigator.clipboard) return;
    var btn = document.createElement("button");
    btn.type = "button";
    btn.className = "copy";
    var raw = pre.getAttribute("data-copy") === "raw";
    var label = raw ? "Copy code" : "Copy commands";
    btn.setAttribute("aria-label", label);
    btn.innerHTML = ICON_COPY;
    btn.addEventListener("click", function () {
      // Commands are copied without the prompt signs and without trailing comments, code as it is.
      var code = pre.querySelector("code").innerText;
      var text = raw ? code.replace(/\n$/, "") : code.split("\n").map(function (line) {
        return line.replace(/^\$\s+/, "").replace(/\s+#\s.*$/, "");
      }).join("\n").trim();
      navigator.clipboard.writeText(text).then(function () {
        btn.classList.add("done");
        btn.innerHTML = ICON_DONE;
        btn.setAttribute("aria-label", "Copied");
        setTimeout(function () {
          btn.classList.remove("done");
          btn.innerHTML = ICON_COPY;
          btn.setAttribute("aria-label", label);
        }, 1600);
      });
    });
    (pre.closest(".code") || pre).appendChild(btn);
  });

  // ---- docs: the menu starts closed on small screens, the table of contents follows the reading position
  var menu = document.querySelector("[data-docs-menu]");
  if (menu && window.matchMedia && window.matchMedia("(max-width: 900px)").matches) menu.open = false;
  var tocLinks = Array.prototype.slice.call(document.querySelectorAll(".docs-toc a"));
  if (tocLinks.length && "IntersectionObserver" in window) {
    var heads = tocLinks.map(function (a) { return document.getElementById(decodeURIComponent(a.hash.slice(1))); });
    var visible = new Set();
    var spy = new IntersectionObserver(function (entries) {
      entries.forEach(function (e) { if (e.isIntersecting) visible.add(e.target); else visible.delete(e.target); });
      var current = null;
      for (var k = 0; k < heads.length; k++) {
        if (!heads[k]) continue;
        if (heads[k].getBoundingClientRect().top < window.innerHeight * 0.3) current = k;
      }
      tocLinks.forEach(function (a, k) { a.classList.toggle("on", k === current); });
    }, { rootMargin: "-80px 0px -60% 0px" });
    heads.forEach(function (h) { if (h) spy.observe(h); });
  }

  // ---- wall time / peak memory switch
  document.querySelectorAll(".bench").forEach(function (bench) {
    var buttons = bench.querySelectorAll("[data-metric-btn]");
    buttons.forEach(function (btn) {
      btn.addEventListener("click", function () {
        bench.setAttribute("data-metric", btn.getAttribute("data-metric-btn"));
        buttons.forEach(function (b) { b.setAttribute("aria-pressed", b === btn ? "true" : "false"); });
        bench.querySelectorAll(".tabpanel:not([hidden]) .reveal").forEach(function (el) {
          el.classList.remove("in");
          void el.offsetWidth;
          el.classList.add("in");
        });
      });
    });
  });

  // ---- bars grow when they scroll into view
  var groups = document.querySelectorAll(".hero-bars, .bench-row");
  groups.forEach(function (el) { el.classList.add("reveal"); });
  function reveal(scope) {
    scope.querySelectorAll(".reveal").forEach(function (el) {
      if (observer) observer.observe(el); else el.classList.add("in");
    });
  }
  var observer = null;
  if ("IntersectionObserver" in window) {
    observer = new IntersectionObserver(function (entries) {
      entries.forEach(function (entry) {
        if (entry.isIntersecting) {
          entry.target.classList.add("in");
          observer.unobserve(entry.target);
        }
      });
    }, { rootMargin: "0px 0px -8% 0px" });
    groups.forEach(function (el) { observer.observe(el); });
  } else {
    groups.forEach(function (el) { el.classList.add("in"); });
  }
})();
