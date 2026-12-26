// Copy-to-clipboard for the guide: code blocks, session commands, and a
// "Copy page" button in the page header that copies the page as Markdown.
//
// Auto-augments every `<pre>` block: wraps it in a `.code-wrap` (so the button
// can pin to the visible top-right regardless of the block's horizontal scroll)
// and appends a "Copy" button. One delegated click handler copies the block's
// code text. The page's code is static authored content — no untrusted input.
(function () {
  "use strict";

  // `navigator.clipboard` exists only on HTTPS and localhost, so a plain-HTTP
  // preview falls back to the selection-based copy.
  function writeClipboard(text, done) {
    var legacy = function () {
      var ta = document.createElement("textarea");
      ta.value = text; ta.setAttribute("readonly", ""); ta.style.position = "fixed"; ta.style.top = "-1000px";
      document.body.appendChild(ta); ta.select();
      var ok = false; try { ok = document.execCommand("copy"); } catch (_) { ok = false; }
      document.body.removeChild(ta); done(ok);
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () { done(true); }, legacy);
    } else { legacy(); }
  }

  // ---- The page as Markdown -------------------------------------------------

  var SKIP = /^(SCRIPT|STYLE|TEMPLATE|NAV|FOOTER|BUTTON|SVG)$/i;
  var BLOCK = /^(ADDRESS|ARTICLE|BLOCKQUOTE|DETAILS|DIV|DL|FIGCAPTION|FIGURE|H[1-6]|HEADER|HR|MAIN|OL|P|PRE|SECTION|SUMMARY|TABLE|UL)$/;

  function pageUrl() {
    return "https://darkmux.com" + location.pathname;
  }

  function fence(text, lang) {
    var longest = (text.match(/`{3,}/g) || []).reduce(function (n, t) { return Math.max(n, t.length); }, 2);
    var ticks = new Array(longest + 2).join("`");
    return ticks + (lang || "") + "\n" + text.replace(/\s+$/, "") + "\n" + ticks;
  }

  function inlineAll(node, base) {
    var out = "";
    for (var i = 0; i < node.childNodes.length; i++) out += inline(node.childNodes[i], base);
    return out;
  }

  function wrapped(mark, text) {
    var m = text.match(/^(\s*)([\s\S]*?)(\s*)$/);
    return m[2] ? m[1] + mark + m[2] + mark + m[3] : text;
  }

  function inline(node, base) {
    if (node.nodeType === 3) return node.nodeValue.replace(/\s+/g, " ");
    if (node.nodeType !== 1 || SKIP.test(node.nodeName)) return "";
    switch (node.nodeName) {
      case "BR": return "\n";
      case "IMG": return node.alt ? "(Image: " + node.alt + ")" : "";
      case "CODE":
        var code = node.textContent.replace(/\s+/g, " ");
        return code.indexOf("`") >= 0 ? "`` " + code + " ``" : "`" + code + "`";
      case "STRONG": case "B": return wrapped("**", inlineAll(node, base));
      case "EM": case "I": return wrapped("*", inlineAll(node, base));
      case "A":
        var text = inlineAll(node, base).trim(), href = node.getAttribute("href");
        return href && text ? "[" + text + "](" + new URL(href, base).href + ")" : text;
      default: return inlineAll(node, base);
    }
  }

  function table(node, base) {
    var rows = [];
    node.querySelectorAll("tr").forEach(function (tr) {
      var cells = [].map.call(tr.children, function (c) {
        return blocks(c, base).join(" ").replace(/\s*\n\s*/g, " ").replace(/\|/g, "\\|").trim();
      });
      rows.push("| " + cells.join(" | ") + " |");
      if (rows.length === 1) rows.push("|" + cells.map(function () { return " --- |"; }).join(""));
    });
    return rows.join("\n");
  }

  function list(node, base) {
    var n = 0;
    return [].filter.call(node.children, function (c) { return c.nodeName === "LI"; }).map(function (li) {
      var mark = node.nodeName === "OL" ? ++n + ". " : "- ";
      var pad = new Array(mark.length + 1).join(" ");
      return mark + blocks(li, base).join("\n\n").replace(/\n(?=[^\n])/g, "\n" + pad);
    }).join("\n");
  }

  // A terminal session card: commands and their captured output, one block.
  function session(node) {
    return fence([].map.call(node.querySelectorAll(".cmd-line, .cmd-out"), function (el) {
      return el.classList.contains("cmd-out") ? el.textContent : "$ " + el.querySelector(".cmd").textContent;
    }).join("\n"), "console");
  }

  function figure(node, base) {
    var out = [], svg = node.querySelector("svg"), cap = node.querySelector("figcaption"), img = node.querySelector("img");
    if (svg) {
      var title = svg.querySelector("title"), desc = svg.querySelector("desc");
      out.push("(Diagram: " + [title, desc].filter(Boolean).map(function (e) { return e.textContent.trim(); }).join(". ") + ")");
    }
    if (img) out.push(inline(img, base));
    if (cap) out.push(inlineAll(cap, base).trim());
    return out;
  }

  function block(node, base) {
    var name = node.nodeName;
    if (/^H[1-6]$/.test(name)) return [new Array(+name[1] + 1).join("#") + " " + inlineAll(node, base).trim()];
    if (name === "PRE") return [fence(node.textContent)];
    if (name === "UL" || name === "OL") return [list(node, base)];
    if (name === "TABLE") return [table(node, base)];
    if (name === "FIGURE") return figure(node, base);
    if (node.classList.contains("session")) return [session(node)];
    if (node.classList.contains("toc")) {
      return [[].map.call(node.querySelectorAll("a"), function (a) {
        return "- [" + a.querySelector(".title").textContent.trim() + "](" + new URL(a.getAttribute("href"), base).href + "): " +
          inlineAll(a.querySelector(".desc"), base).trim();
      }).join("\n")];
    }
    var inner = blocks(node, base);
    return node.classList.contains("callout")
      ? [inner.join("\n\n").split("\n").map(function (l) { return l ? "> " + l : ">"; }).join("\n")]
      : inner;
  }

  // Runs of inline content become paragraphs; block children keep their shape.
  function blocks(node, base) {
    var out = [], run = "";
    var flush = function () {
      var text = run.replace(/[ \t]+/g, " ").trim();
      if (text) out.push(text);
      run = "";
    };
    for (var i = 0; i < node.childNodes.length; i++) {
      var c = node.childNodes[i];
      if (c.nodeType === 1 && BLOCK.test(c.nodeName)) { flush(); out = out.concat(block(c, base)); }
      else run += inline(c, base);
    }
    flush();
    return out;
  }

  function pageMarkdown() {
    var url = pageUrl(), body = document.body.cloneNode(true);
    var label = body.querySelector(".page-head .label");
    if (label) label.parentNode.removeChild(label);
    return "Source: " + url + "\n\n" + blocks(body, url).join("\n\n") + "\n";
  }

  // Sits on the header's label line, whose room is reserved in style.css, so
  // adding it moves nothing.
  function addPageButton() {
    var label = document.querySelector(".page-head .label");
    if (!label || label.querySelector(".copy-page")) return;
    var btn = document.createElement("button");
    btn.type = "button";
    btn.className = "copy-page";
    btn.title = "Copy this page as Markdown to paste into your AI agent";
    btn.innerHTML = '<span class="copy-page__rest">Copy page</span><span class="copy-page__done" role="status"></span>';
    btn.addEventListener("click", function () {
      writeClipboard(pageMarkdown(), function (ok) {
        var done = btn.querySelector(".copy-page__done");
        done.textContent = ok ? "Copied" : "Failed";
        btn.classList.add(ok ? "copied" : "failed");
        setTimeout(function () { btn.classList.remove("copied", "failed"); done.textContent = ""; }, 1600);
      });
    });
    label.appendChild(btn);
  }

  function augment() {
    addPageButton();
    var blocks = document.querySelectorAll("pre");
    for (var i = 0; i < blocks.length; i++) {
      var pre = blocks[i];
      // Skip if already wrapped (idempotent — safe to re-run).
      if (pre.parentElement && pre.parentElement.classList.contains("code-wrap")) {
        continue;
      }
      var wrap = document.createElement("div");
      wrap.className = "code-wrap";
      pre.parentNode.insertBefore(wrap, pre);
      wrap.appendChild(pre);

      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "copy-btn";
      btn.textContent = "Copy";
      btn.setAttribute("aria-label", "Copy to clipboard");
      wrap.appendChild(btn);
    }
  }

  function textFor(pre) {
    // The button is a sibling of <pre> (inside .code-wrap), so the <pre>/<code>
    // text never includes the button label.
    var code = pre.querySelector("code");
    var text = (code ? code.textContent : pre.textContent) || "";
    return text.replace(/\s+$/, "");
  }

  // Session-card buttons (icon, `data-copy` carries the exact command):
  // copy it, flip the glyph to a check, and if the clipboard cannot be
  // written (plain HTTP on a named host has no navigator.clipboard) fall
  // back to execCommand, then to selecting the command so Cmd+C works.
  document.addEventListener("click", function (e) {
    var btn = e.target.closest(".session .copy-btn[data-copy]");
    if (!btn) return;
    e.stopImmediatePropagation();
    var cmd = btn.getAttribute("data-copy") || "";
    var done = function (ok) {
      if (ok) {
        btn.classList.add("copied");
        btn.setAttribute("aria-label", "Copied");
        setTimeout(function () { btn.classList.remove("copied"); btn.setAttribute("aria-label", "Copy command"); }, 1200);
        return;
      }
      var cmdEl = btn.parentNode.querySelector(".cmd");
      if (cmdEl && window.getSelection) {
        var range = document.createRange(); range.selectNodeContents(cmdEl);
        var sel = window.getSelection(); sel.removeAllRanges(); sel.addRange(range);
      }
      btn.setAttribute("title", "Press Cmd+C to copy");
    };
    writeClipboard(cmd, done);
  }, true);

  document.addEventListener("click", function (e) {
    var btn = e.target.closest(".copy-btn");
    if (!btn) return;
    var wrap = btn.closest(".code-wrap");
    var pre = wrap ? wrap.querySelector("pre") : null;
    if (!pre) return;

    var reset = function (label, ok) {
      btn.textContent = label;
      btn.classList.toggle("copied", ok);
      setTimeout(function () {
        btn.textContent = "Copy";
        btn.classList.remove("copied");
      }, 1200);
    };

    writeClipboard(textFor(pre), function (ok) { reset(ok ? "Copied" : "Failed", ok); });
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", augment);
  } else {
    augment();
  }
})();
